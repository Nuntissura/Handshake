//! From what the person chose to a running program.

use std::sync::Arc;

use handshake_code_documents::Actor;
use handshake_code_editor_debug_adapter::{adapters_for, find, prepare, Session, StartRequest, ADAPTERS};
use handshake_code_editor_run_tasks::{
    build_file, debug_file, fill, project_python, questions, run_file, Answers, CargoBuild, Configuration, Hidden, Input,
    InputKind, LaunchFile, Place, Plan, Question, TaskRun, TasksFile,
};
use serde_json::Value;
use zeroize::Zeroize;

use crate::asks::{running_programs, Answer, Ask};
use crate::programs::{default_build, places, Inner, What};

/// An empty error: the person said no, which needs no message.
const NOT_WANTED: String = String::new();

pub(crate) async fn start(inner: &Arc<Inner>, what: What, debug: bool, by: Actor) -> Result<(), String> {
    let done = started(inner, what, debug, by).await;
    done.or_else(|why| if why == NOT_WANTED { Ok(()) } else { Err(why) })
}

async fn started(inner: &Arc<Inner>, what: What, debug: bool, by: Actor) -> Result<(), String> {
    if !inner.ask_trust().await {
        return Err(NOT_WANTED);
    }
    inner.save_all(by).await?;
    let (mut tasks, launch) = inner.read_files().await;
    let builds = inner.data.join("builds");
    match what {
        What::Task(label) => drop(run_task(inner, Plan::new(&label, &tasks.tasks)?, &tasks).await?),
        What::File(file) if !debug => {
            let plan = run_file(&file, &inner.project, project_python(&inner.project).as_deref(), &builds)?;
            run_task(inner, plan, &tasks).await?;
        }
        What::File(file) => {
            let configuration = debug_file(&file, &inner.project, &builds)?;
            // For C and C++ the configuration names this task.
            if configuration.pre_task.is_some() {
                tasks.add_found(vec![build_file(&file, &inner.project, &builds)?]);
            }
            debug_one(inner, &configuration, &[], &tasks, true, None).await?;
        }
        What::Configuration(name) => {
            if let Some(compound) = launch.compounds.iter().find(|one| one.name == name) {
                let members = launch.members(compound)?;
                if let Some(label) = &compound.pre_task {
                    before(inner, label, &tasks).await?;
                }
                let together = compound.stop_all.then(next_number);
                for member in members {
                    debug_one(inner, member, &launch.inputs, &tasks, debug, together).await?;
                }
            } else {
                let one = named(&launch, &name)?;
                debug_one(inner, one, &launch.inputs, &tasks, debug, None).await?;
            }
        }
    }
    Ok(())
}

fn named<'a>(launch: &'a LaunchFile, name: &str) -> Result<&'a Configuration, String> {
    let found = launch.configurations.iter().find(|one| one.name == name);
    found.ok_or_else(|| format!("launch.json has no {name} any more"))
}

/// For the sessions of a compound that end together.
fn next_number() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NUMBER: AtomicU64 = AtomicU64::new(1);
    NUMBER.fetch_add(1, Ordering::Relaxed)
}

fn place(inner: &Inner, tasks: &TasksFile) -> Place {
    let name = inner.project.file_name().unwrap_or_default().to_string_lossy().into_owned();
    Place {
        folder: inner.project.clone(),
        folders: vec![(name, inner.project.clone())],
        file: None,
        line: None,
        column: None,
        selected_text: None,
        default_build_task: default_build(tasks),
    }
}

async fn run_task(inner: &Inner, plan: Plan, tasks: &TasksFile) -> Result<Arc<TaskRun>, String> {
    let answers = ask_all(inner, plan.questions(&tasks.inputs)?).await?;
    let plan = plan.fill(&place(inner, tasks), &answers.real, &answers.shown)?;
    drop(answers);
    Ok(inner.tasks.start(plan, &inner.project))
}

/// Runs a task that must be done first. When it fails, the person decides.
async fn before(inner: &Inner, label: &str, tasks: &TasksFile) -> Result<(), String> {
    let run = run_task(inner, Plan::new(label, &tasks.tasks)?, tasks).await?;
    let Err(why) = run.ready().await else { return Ok(()) };
    match inner.asks.ask(Ask::StartAnyway(why)).await {
        Answer::Yes => Ok(()),
        Answer::No | Answer::Text(_) => Err(NOT_WANTED),
    }
}

async fn debug_one(
    inner: &Arc<Inner>,
    configuration: &Configuration,
    inputs: &[Input],
    tasks: &TasksFile,
    debug: bool,
    end_with: Option<u64>,
) -> Result<(), String> {
    let fields = Value::Object(configuration.fields.clone());
    let answers = ask_all(inner, questions(&fields, inputs)?).await?;
    let filled = |answers: &Answers| match fill(&fields, &place(inner, tasks), answers)? {
        Value::Object(fields) => Configuration::from_fields(fields),
        _ => Err(format!("{} cannot be read", configuration.name)),
    };
    // What people read comes from the one with dots for the hidden answers.
    let shown = filled(&answers.shown)?;
    let mut configuration = filled(&answers.real)?;
    let hidden = answers.hidden();
    drop(answers);
    if let Some(label) = &shown.pre_task {
        before(inner, label, tasks).await?;
    }
    if let (Some(shown), Some(build)) = (CargoBuild::of(&shown)?, CargoBuild::of(&configuration)?) {
        let run = inner.tasks.start(build.plan(shown, hidden.clone())?, &inner.project);
        run.ready().await?;
        build.finish(&run, &mut configuration)?;
    }
    let kind = configuration.kind.clone();
    let (places, python) = (places(&inner.project), project_python(&inner.project));
    let found = adapters_for(&kind).find_map(|adapter| find(adapter, &places, &inner.project, python.as_deref()));
    let found = found.ok_or_else(|| missing(&kind))?;
    let (endpoint, fields) = prepare(&found, configuration.fields, &inner.project).map_err(|why| hidden.cover(&why).into_owned())?;
    let session = inner.debugger.start(StartRequest {
        name: shown.name,
        adapter: kind,
        attach: configuration.attach,
        configuration: fields,
        hidden,
        endpoint,
        project: inner.project.clone(),
        without_debugging: !debug,
        end_with,
    });
    if let Some(label) = shown.post_task {
        after(inner, session, Plan::new(&label, &tasks.tasks)?, tasks.clone());
    }
    Ok(())
}

fn missing(kind: &str) -> String {
    let names: Vec<_> = adapters_for(kind).map(|adapter| adapter.name).collect();
    if names.is_empty() {
        let known: Vec<_> = ADAPTERS.iter().flat_map(|adapter| adapter.types.iter().copied()).collect();
        return format!("There is no debugger for the type {kind}. These types are known: {}.", known.join(", "));
    }
    format!("This needs {}, which is not on this computer. Install it in the settings under Dependencies.", names.join(" or "))
}

/// Runs a task once the session has ended.
fn after(inner: &Arc<Inner>, session: Arc<Session>, task: Plan, tasks: TasksFile) {
    let mut changes = inner.debugger.changes();
    let runtime = inner.runtime.clone();
    // Not to keep the debugger alive for a session that goes on.
    let inner = Arc::downgrade(inner);
    runtime.spawn(async move {
        while !session.has_ended() {
            if changes.changed().await.is_err() {
                return;
            }
        }
        let Some(inner) = inner.upgrade() else { return };
        if let Err(why) = run_task(&inner, task, &tasks).await {
            if why != NOT_WANTED {
                inner.asks.tell(why);
            }
        }
    });
}

/// The answers of the person. The real ones are wiped once they are filled in.
#[derive(Default)]
struct Given {
    real: Answers,
    /// With dots for the hidden ones.
    shown: Answers,
}

impl Given {
    fn add(&mut self, key: String, text: String, hidden: bool) {
        self.shown.insert(key.clone(), if hidden { Hidden::DOTS.to_owned() } else { text.clone() });
        self.real.insert(key, text);
    }

    fn hidden(&self) -> Hidden {
        let hidden = self.real.iter().filter(|(key, text)| self.shown.get(*key) != Some(*text));
        Hidden::new(hidden.map(|(_, text)| text.as_str()))
    }
}

impl Drop for Given {
    fn drop(&mut self) {
        self.real.values_mut().for_each(Zeroize::zeroize);
    }
}

async fn ask_all(inner: &Inner, all: Vec<Question>) -> Result<Given, String> {
    let mut answers = Given::default();
    for question in all {
        let key = question.key();
        let ask = match question {
            Question::Input(Input { kind: InputKind::Text { description, default, password }, id }) => Ask::Text {
                question: if description.is_empty() { id } else { description },
                start: default.unwrap_or_default(),
                hidden: password,
            },
            Question::Input(Input { kind: InputKind::Choice { description, mut options, default }, id }) => {
                // The usual one first.
                options.sort_by_key(|option| Some(&option.value) != default.as_ref());
                let options = options.into_iter().map(|option| (option.label, option.value)).collect();
                Ask::Choice { question: if description.is_empty() { id } else { description }, options }
            }
            Question::Input(Input { kind: InputKind::Command { command, .. }, .. }) => by_command(&command).await?,
            Question::Command { name, .. } => by_command(&name).await?,
            Question::Setting(name) => {
                Ask::Text { question: format!("The value of the setting {name}"), start: String::new(), hidden: false }
            }
        };
        let hidden = matches!(ask, Ask::Text { hidden: true, .. });
        match inner.asks.ask(ask).await {
            Answer::Text(text) => answers.add(key, text, hidden),
            Answer::Yes | Answer::No => return Err(NOT_WANTED),
        }
    }
    Ok(answers)
}

async fn by_command(name: &str) -> Result<Ask, String> {
    let short = name.rsplit('.').next().unwrap_or(name);
    if !["pickprocess", "pickmyprocess", "picknativeprocess"].contains(&short.to_lowercase().as_str()) {
        return Err(format!("This needs the command {name} of an extension, which Handshake does not have."));
    }
    let options = tokio::task::spawn_blocking(running_programs).await.unwrap_or_default();
    Ok(Ask::Choice { question: "Which program?".to_owned(), options })
}
