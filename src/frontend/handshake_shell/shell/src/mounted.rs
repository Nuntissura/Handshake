//! The parts of the product window, in their order: the first two that stand beside others are shown at the start, the
//! rest when asked for (Ctrl+F6, or another part's `show` or `open`). Each part adds its one line here and its crate to
//! this crate's Cargo.toml.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use handshake_app_pages::{AppPages, StartPages};
use handshake_app_state_debug_export::App as Program;
use handshake_app_state_settings_host::{SettingsHost, Shared};
use handshake_backend_loom::LoomBackend;
use handshake_code_editor_files::recovery_dir;
use handshake_code_choices::Chosen;
use handshake_code_debug_screen::AccountTrust;
use handshake_code_language::{Home, Languages};
use handshake_backend_editor_store::Words;
use handshake_code_assist_view::CodeHelp;
use handshake_code_search::{Rules, SearchRules};
use handshake_compare_screen::{Comparisons, Sources};
use handshake_explorer_screen::Signs;
use handshake_kept_saves::Saves;
use handshake_messages::{Messages, Weight};
use handshake_page_view::Page;
use handshake_settings_registry::Place;
use handshake_settings_pages::{JsonPage, MediaPage, ProfilesPage, ProposalsPage};
use handshake_settings_view::{Bring, DependenciesPage, Entry};
use handshake_shell_app::{Act, App};
use handshake_shell_backend::{Backend, Event};
use handshake_shell_part::{Part, WindowKeeper};
use handshake_shell_parts::MenuSource;
use handshake_shortcuts::Shortcuts;
use handshake_source_control_host::{Access, BackendHost, Given};
use handshake_source_control_screen::Choices;
use handshake_terminal_part::Door;
use handshake_text_part::OpenFiles;
use handshake_workbench_pages::Workbench;

use crate::following::{FileViews, SharedOwner, Waker, THIS_COMPUTER};

/// The parts that are lists and fit in the narrow side of the window.
pub(crate) const LISTS: [&str; 10] = [
    handshake_explorer_screen::PART,
    handshake_note_links_screen::ID,
    handshake_note_links_screen::OUTLINE,
    handshake_note_search::ID,
    handshake_remarks_view::LIST,
    handshake_source_control_screen::PART,
    "outline",
    "references",
    "search",
    "todos",
];

/// The parts, and what the window itself needs of them.
pub(crate) struct Mounted {
    pub(crate) parts: Vec<Box<dyn Part>>,
    /// With the settings of the person and the shortcuts of the window.
    pub(crate) pages: AppPages,
    pub(crate) menus: MenuSource,
    pub(crate) messages: Rc<RefCell<Messages>>,
    pub(crate) languages: Languages,
    /// Snippets, file paths and spelling.
    pub(crate) typing: CodeHelp,
    /// The file tree, the compare view and the history of saves, for the settings.
    pub(crate) file_views: FileViews,
    /// The links of the notes, and the folder with their files.
    pub(crate) note_links: handshake_note_links_screen::Desk,
}

/// The runtime of `backend` does the work of the parts that is not done on the window's thread. `files` are the open
/// files and folders of the whole window, and `owner` whose they are. The error is a mistake in the code of Handshake.
pub(crate) fn parts(
    backend: &Rc<Backend>,
    app: &Rc<App>,
    files: &OpenFiles,
    terminals: &Door,
    owner: &SharedOwner,
    waker: &Waker,
) -> Result<Mounted, String> {
    let runtime = backend.runtime();
    // One of each for the whole window.
    let settings: Shared = Rc::new(RefCell::new(SettingsHost::new(runtime.clone(), waker.wake())?));
    let trust = AccountTrust::new(files.clone());
    let messages = Rc::<RefCell<Messages>>::default();
    let languages = Languages::new(Home {
        files: files.clone(),
        trust: trust.clone(),
        runtime: runtime.clone(),
        messages: Rc::clone(&messages),
        wake: waker.wake(),
    });
    let pages = AppPages {
        settings: Rc::clone(&settings),
        shortcuts: Rc::new(RefCell::new(Shortcuts::new([]))),
        runtime: runtime.clone(),
        backend: backend.address().to_owned(),
        opened: {
            let files = files.clone();
            Rc::new(move || files.folders())
        },
        events: Rc::default(),
        watching: Rc::default(),
        app: Program::new(env!("CARGO_PKG_VERSION"), if cfg!(debug_assertions) { "debug" } else { "release" }),
        start_note: Rc::default(),
    };
    let person = Rc::clone(backend);
    let workbench = Workbench {
        settings: Rc::clone(&settings),
        shortcuts: Rc::clone(&pages.shortcuts),
        place: Rc::default(),
        recent: Rc::new(move || Some(recovery_dir(&person.account()?.account_id)?.join("recent-commands.json"))),
        messages: Rc::clone(&messages),
        output: Rc::default(),
    };
    let asked = Rc::clone(&settings);
    let menus = MenuSource {
        bar: Rc::new(move || asked.borrow().options().menu_bar),
        place: Rc::clone(&workbench.place),
    };
    let found_again = languages.clone();
    let inside = files.clone();
    let dependencies = DependenciesPage::new(
        runtime.clone(),
        Box::new(move || inside.folders()),
        Box::new(move || found_again.look_again()),
    );
    let own: Vec<(Place, Box<dyn Page>)> = vec![
        (Place::Notes, Box::new(MediaPage::new(Rc::clone(&settings), Some(Arc::new(handshake_note_media::move_files))))),
        (Place::Dependencies, Box::new(dependencies)),
        (Place::Shortcuts, pages.shortcuts()),
        (Place::UpdatesAndSafety, pages.health()),
    ];
    let entry = |id, title, page| Entry { id, title, level: 0, page };
    let more = vec![
        entry("settings.profiles", "Profiles", Box::new(ProfilesPage::new(Rc::clone(&settings))) as Box<dyn Page>),
        entry("settings.work-profiles", "Work profiles", pages.work_profiles()),
        entry("settings.proposals", "Proposals of models", Box::new(ProposalsPage::new(Rc::clone(&settings)))),
        entry("settings.windows", "Opening from Windows", handshake_code_arrivals::page()),
        entry("settings.json", "Settings as JSON", Box::new(JsonPage::new(Rc::clone(&settings)))),
    ];
    let bring = bring(backend, app, files, trust.clone(), &pages);
    let source_control = BackendHost::new(source_control(backend, app, files, owner, &settings), runtime.clone());
    let (source_control, margin) = handshake_source_control_screen::part(Box::new(source_control));
    let (seen, chosen) = (Rc::clone(app), Rc::clone(&settings));
    let in_front = handshake_note_part::InFront::default();
    let (seen_by_links, asked) = (Rc::clone(app), Rc::clone(&settings));
    let told = Rc::clone(&messages);
    let note_links = handshake_note_links_screen::Desk::new(handshake_note_links_screen::Given {
        backend: Rc::clone(backend),
        workspace: Box::new(move || seen_by_links.seen().workspace.clone()),
        choices: Rc::new(move || {
            let options = asked.borrow().options();
            handshake_note_links_screen::Choices { style: options.note_links, excluded: options.excluded_notes.clone() }
        }),
        in_front: in_front.clone(),
        say: Box::new(move |text| {
            told.borrow_mut().say(Weight::Info, "Links", text, Vec::new(), Instant::now());
        }),
        wake: waker.wake(),
    });
    let asked = Rc::clone(&settings);
    note_links.keeps_media_in(Box::new(move || asked.borrow().options().media_folder.clone()));
    let notes = handshake_note_part::Given {
        workspace: Box::new(move || seen.seen().workspace.clone()),
        choices: Box::new(move || {
            let options = chosen.borrow().options();
            handshake_note_part::Choices { view: options.note_view, callouts: options.callout_types.clone(), options: options.note_options }
        }),
        in_front: in_front.clone(),
        links: Some(note_links.links()),
        shortcuts: Rc::clone(&pages.shortcuts),
    };
    let (seen, asked) = (Rc::clone(app), Rc::clone(&settings));
    let quick_notes = handshake_search_card::Given {
        backend: Rc::clone(backend),
        workspace: Box::new(move || seen.seen().workspace.clone()),
        choices: Box::new(move || {
            let options = asked.borrow().options();
            handshake_note_part::Choices { view: options.note_view, callouts: options.callout_types.clone(), options: options.note_options }
        }),
        links: Some(note_links.links()),
        shortcuts: Rc::clone(&pages.shortcuts),
    };
    let (seen, asked) = (Rc::clone(app), Rc::clone(&settings));
    let note_search = handshake_note_search::Given {
        workspace: Box::new(move || seen.seen().workspace.clone()),
        selected: Box::new(move || in_front.selected_words()),
        excluded: Box::new(move || asked.borrow().options().excluded_notes.clone()),
    };
    let chosen = || Box::new(Chosen { settings: Rc::clone(&settings), languages: languages.clone() });
    let places = handshake_code_places::Places::new(languages.clone());
    let remarks = {
        let (seen, asked, opened, moves) = (Rc::clone(app), Rc::clone(&settings), files.clone(), Cell::new(0));
        handshake_remarks_view::Remarks::new(handshake_remarks_view::Given {
            backend: Rc::clone(backend),
            workspace: Box::new(move || seen.seen().workspace.clone()),
            choices: Box::new(move || asked.borrow().options().remarks.clone()),
            moved: Box::new(move || {
                let mut at = moves.get();
                let moved = opened.moves_since(&mut at);
                moves.set(at);
                moved
            }),
        })
    };
    let threads = remarks.clone();
    let authors = handshake_source_control_screen::Authors::new(margin.clone());
    let given = handshake_text_part::Given {
        choices: Some(chosen()),
        format: Some(chosen()),
        path_above: Some(Box::new(places.clone())),
        authors: Some(Box::new(move |file, document, line| {
            let (text, revision) = document.text();
            match authors.of_line(file, revision, || text.to_string(), line as u32) {
                handshake_source_control_screen::Author::Nobody => handshake_text_part::LineAuthor::Nobody,
                handshake_source_control_screen::Author::Later(after) => handshake_text_part::LineAuthor::Later(after),
                handshake_source_control_screen::Author::Says(says) => handshake_text_part::LineAuthor::Says(says),
            }
        })),
        inset: Some(Box::new(move |document, seen| {
            Some(threads.inset(document, seen)?.map(|inset| (inset.line, inset.part)))
        })),
        ..Default::default()
    };
    let asked = Rc::clone(&settings);
    let rules: Rules = Rc::new(move || {
        let options = asked.borrow().options();
        SearchRules {
            hidden: options.hidden_from_search.clone(),
            other_encoding: options.other_encoding,
            tags: options.todo.clone(),
            choices: options.search.clone(),
        }
    });
    let wake = waker.wake();
    let typing = CodeHelp::new(files.clone(), runtime.clone(), Rc::clone(&settings), move || wake());
    let words = |address: &str, account: &Arc<_>| Words::new(address, Some(Arc::clone(account)));
    typing.set_account(backend.account().map(|account| words(backend.address(), &account)));
    let (helped, address) = (typing.clone(), backend.address().to_owned());
    backend.follow(move |event| {
        if let Event::Account(account) = event {
            helped.set_account(account.as_ref().map(|account| words(&address, account)));
        }
    });
    let file_views = file_views(backend, files, waker);
    let (signs, comparisons) = (file_views.signs.clone(), file_views.comparisons.clone());
    let sources = Sources { saves: file_views.saves.clone(), git: margin };
    let views = typing.clone();
    let signs_of_remarks = remarks.clone();
    let assist: handshake_text_part::MakeAssist = Box::new(move || {
        Box::new(handshake_text_view_session::Several::new(vec![Box::new(views.view()), signs_of_remarks.assist(None)]))
    });
    let tagged = Rc::clone(app);
    let mut parts = vec![
        handshake_explorer_screen::part(files.clone(), signs),
        handshake_text_part::part_with(files.clone(), assist, given),
        remarks.list(),
        handshake_code_tools::insert_snippet(typing.snippet_target()),
        handshake_note_part::part(notes),
        handshake_note_search::part(note_search),
        handshake_note_links_screen::part(&note_links),
        handshake_note_links_screen::outline(&note_links),
        handshake_terminal_part::part(runtime.clone(), handshake_terminal_part::Settings::default(), terminals),
        source_control,
        handshake_compare_screen::part(files.clone(), comparisons, sources),
        handshake_code_search::search_view(files.clone(), Rc::clone(&rules)),
        handshake_code_search::todo_list(files.clone(), Rc::clone(&rules)),
        handshake_code_search::quick_search(files.clone(), rules),
        handshake_search_card::part(vec![
            Box::new(handshake_code_tools::FindFiles::new(files.clone())),
            handshake_workbench_pages::commands(&workbench),
            handshake_workbench_pages::settings(&workbench),
            handshake_workbench_pages::plug_ins(&workbench),
            Box::new(handshake_note_names_source::NoteNames::new(note_links.source().finder)),
            Box::new(handshake_note_names_source::Tags::new(
                note_links.source().finder,
                Rc::clone(backend),
                Box::new(move || tagged.seen().workspace.clone()),
            )),
            handshake_code_places::symbols(&places),
        ], quick_notes)?,
        handshake_code_debug_screen::part(files.clone(), trust, runtime.clone()),
        handshake_shell_account::part(backend, app),
        handshake_settings_view::part(Rc::clone(&settings), own, more, bring),
        pages.notices(),
        handshake_help_page::help(backend.address(), runtime.clone()),
    ];
    parts.extend(handshake_code_language::parts(&languages));
    parts.extend(handshake_code_places::parts(&places));
    parts.extend(handshake_workbench_pages::parts(&workbench));
    Ok(Mounted { parts, pages, menus, messages, languages, typing, file_views, note_links })
}

/// The history of saves follows who is signed in, and what it still holds is stored before the session ends.
fn file_views(backend: &Backend, files: &OpenFiles, waker: &Waker) -> FileViews {
    let wake = waker.wake();
    let saves = Saves::new(files, THIS_COMPUTER, backend.runtime().clone(), move || wake());
    saves.set_account(backend.address(), backend.account().as_ref());
    let (followed, address) = (saves.clone(), backend.address().to_owned());
    backend.follow(move |event| {
        if let Event::Account(account) = event {
            followed.set_account(&address, account.as_ref());
        }
    });
    let stored = saves.clone();
    backend.store_first(move || {
        let (done, ended) = mpsc::channel();
        let saves = stored.clone();
        // It waits for the backend, and the window goes on meanwhile.
        std::thread::spawn(move || {
            let _ = saves.finish(Duration::from_secs(2));
            let _ = done.send(());
        });
        ended
    });
    FileViews { signs: Signs::default(), comparisons: Comparisons::default(), saves }
}

/// Around the keeper of the layout: what the person chose to see first. The pages to choose from add themselves here as
/// soon as they are parts of the window.
pub(crate) fn at_start(
    pages: &AppPages,
    messages: &Rc<RefCell<Messages>>,
    keeper: Box<dyn WindowKeeper>,
    opened_with_file: bool,
) -> Box<dyn WindowKeeper> {
    let messages = Rc::clone(messages);
    let say = move |text| {
        messages.borrow_mut().say(Weight::Info, "Start", text, Vec::new(), Instant::now());
    };
    pages.at_start(keeper, StartPages { pages: Vec::new(), notes: Some("notes"), opened_with_file, say: Box::new(say) })
}

/// Who is signed in, the open workspace, its folder and whether that is trusted, for the settings and the health page.
fn bring(backend: &Rc<Backend>, app: &Rc<App>, files: &OpenFiles, trust: AccountTrust, pages: &AppPages) -> Bring {
    // An ended session is no log out: then the settings of the person stay until the next sign-in.
    let left = Rc::new(Cell::new(false));
    let (leaving, stored) = (Rc::clone(&left), Rc::clone(&pages.settings));
    backend.store_first(move || {
        leaving.set(true);
        stored.borrow_mut().store_now()
    });
    let (backend, app, files, events) = (Rc::clone(backend), Rc::clone(app), files.clone(), Rc::clone(&pages.events));
    let (mut account, mut open) = (None, None);
    Box::new(move |settings| {
        let (now, workspace) = (backend.account(), app.seen().workspace.clone());
        let same = match (&account, &now) {
            (Some(before), Some(now)) => Arc::ptr_eq(before, now),
            (None, None) => true,
            _ => false,
        };
        if !same {
            match &now {
                Some(account) => {
                    left.set(false);
                    settings.signed_in(backend.address(), Arc::clone(account), Instant::now());
                }
                None if left.take() => settings.signed_out(),
                None => {}
            }
        }
        if !same || workspace != open {
            *events.borrow_mut() = access(&backend, &app);
            account = now;
            open.clone_from(&workspace);
        }
        settings.set_workspace(workspace);
        settings.set_folder(files.folders().into_iter().next());
        settings.set_trust(trust.now());
    })
}

/// The open workspace with the sign-in of the person.
fn access(backend: &Backend, app: &App) -> Option<Access> {
    let account = backend.account()?;
    let workspace = app.seen().workspace.clone()?;
    Some((Arc::new(LoomBackend::new(backend.address(), Some(account))), workspace))
}

fn source_control(
    backend: &Rc<Backend>,
    app: &Rc<App>,
    files: &OpenFiles,
    owner: &SharedOwner,
    settings: &Shared,
) -> Given {
    let asked = (Rc::clone(backend), Rc::clone(app));
    let (client, state, owner, opened) = (Rc::clone(backend), Rc::clone(app), Rc::clone(owner), files.clone());
    let (unsaved, settings) = (files.clone(), Rc::clone(settings));
    Given {
        access: Box::new(move || access(&asked.0, &asked.1)),
        opened: Box::new(move || {
            // Only the folders that belong to this account and workspace.
            let now = (client.account()?.account_id.clone(), state.seen().workspace.clone()?);
            let same = owner.borrow().as_ref().and_then(Option::as_ref) == Some(&now);
            same.then(|| opened.folders())
        }),
        unsaved: Box::new(move || {
            unsaved.files().into_iter().filter(|file| file.unsaved).filter_map(|file| file.path).collect()
        }),
        choices: Box::new(move || {
            let options = settings.borrow().options();
            Choices { fetch_every: options.fetch_every, pull: options.sync_how }
        }),
    }
}

/// The workspaces, settings and layout follow who is signed in, and are stored before the session ends.
pub(crate) fn connect(backend: &Backend, app: &Rc<App>) {
    let follower = Rc::clone(app);
    backend.follow(move |event| {
        follower.act(match event {
            Event::Account(account) => Act::Account(account.clone()),
            Event::Reach { down } => Act::Backend { down: *down },
            Event::WorkspaceCreated => Act::ReadWorkspaces,
        });
    });
    let stored = Rc::clone(app);
    backend.store_first(move || stored.store_now());
}
