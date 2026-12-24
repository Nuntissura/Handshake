//! MT-196: the chat format that a GGUF file carries, for a llama.cpp chat. A chat model answers badly without it: it
//! rambles, does not stop, or writes both sides. The template of the file is run by minijinja; when that fails,
//! llama.cpp's fixed format for such a template is written; else the plain text that the model got before.
//!
//! A template comes with a file from anywhere. It runs with limits on its length, on its steps (which also pay for
//! every byte that it writes or holds) and on recursion, on a thread with a large stack, so that a faulty one ends
//! with an error. It runs when a model is read for a profile, loaded or asked, never when a folder is listed.
//!
//! Known limit: a template that puts a namespace inside itself and then writes it out overflows the stack and ends the
//! backend. minijinja has no guard against that, and it assigns only to a namespace of its own type.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use minijinja::syntax::SyntaxConfig;
use minijinja::value::{from_args, Value, ValueKind};
use minijinja::{context, Environment, Error, ErrorKind, State};

use super::types::PromptTurn;
use super::ModelId;

/// Steps of one rendering; each also pays for 64 bytes of text. A long chat needs a small part of them.
const FUEL: u64 = 300_000;
/// Far above the largest template of a real model file (18 kB).
const MOST_TEMPLATE_BYTES: usize = 64 * 1024;
/// minijinja walks a nested value or a long expression level by level: room for the deepest that the two limits above
/// allow. The memory is only reserved until it is used.
const STACK_BYTES: usize = 256 * 1024 * 1024;

/// The template of a model file with the tokens that it refers to.
#[derive(Default)]
pub(crate) struct ChatTemplate {
    pub(crate) source: String,
    pub(crate) bos_token: String,
    pub(crate) eos_token: String,
    /// The tokenizer puts the start token in front by itself, so the one that the template writes is taken away.
    pub(crate) tokenizer_adds_bos: bool,
}

/// What writes the conversation for a model.
#[derive(Clone, Copy)]
enum Way {
    Template,
    LlamaCpp,
    Plain,
}

impl Way {
    /// For the profile page.
    fn line(self) -> &'static str {
        match self {
            Way::Template => "the chat template of the model file",
            Way::LlamaCpp => "llama.cpp's fixed format for this template, because the template itself cannot be run",
            Way::Plain => "plain text, because the chat template of this file cannot be run",
        }
    }
}

impl ChatTemplate {
    /// Which way writes a chat of this model. Tried with an earlier turn, which many templates treat on its own.
    fn way(&self) -> Way {
        let earlier = [PromptTurn { prompt: "probe".into(), answer: "probe".into() }];
        match self.run(&earlier, "probe") {
            Ok(_) => Way::Template,
            Err(error) => {
                tracing::warn!(%error, "the chat template of the model file cannot be run");
                self.without_template()
            }
        }
    }

    fn without_template(&self) -> Way {
        match apply_llama_cpp(&self.source, &[], "probe") {
            Some(_) => Way::LlamaCpp,
            None => Way::Plain,
        }
    }

    /// Runs the template on a thread of its own, with the stack that a deep value or expression needs.
    fn run(&self, turns: &[PromptTurn], prompt: &str) -> Result<String, Error> {
        let failed = |why: &'static str| Error::new(ErrorKind::InvalidOperation, why);
        if self.source.len() > MOST_TEMPLATE_BYTES {
            return Err(failed("the template is too long"));
        }
        std::thread::scope(|scope| -> Result<String, Error> {
            std::thread::Builder::new().name("chat-template".into()).stack_size(STACK_BYTES)
                .spawn_scoped(scope, || self.render_here(turns, prompt))
                .map_err(|_| failed("no thread for the template"))?
                .join().unwrap_or_else(|_| Err(failed("running the template failed unexpectedly")))
        })
    }

    fn render_here(&self, turns: &[PromptTurn], prompt: &str) -> Result<String, Error> {
        let mut environment = Environment::new();
        // As Hugging Face runs chat templates.
        environment.set_syntax(SyntaxConfig::builder().trim_blocks(true).lstrip_blocks(true).build()?);
        environment.set_fuel(Some(FUEL));
        environment.set_unknown_method_callback(python_method);
        environment.add_function("raise_exception", |message: String| -> Result<Value, Error> {
            Err(Error::new(ErrorKind::InvalidOperation, message))
        });
        let said = |role: &str, content: &str| context!(role => role, content => content);
        let mut messages = Vec::new();
        for turn in turns {
            messages.push(said("user", &turn.prompt));
            messages.push(said("assistant", &turn.answer));
        }
        messages.push(said("user", prompt));
        // No thinking where the template has that switch: the thoughts would show as part of the answer.
        let mut text = environment.template_from_str(&self.source)?.render(context!(
            messages => messages.into_iter().collect::<Value>(),
            bos_token => self.bos_token.as_str(),
            eos_token => self.eos_token.as_str(),
            add_generation_prompt => true,
            enable_thinking => false,
        ))?;
        if self.tokenizer_adds_bos && !self.bos_token.is_empty() && text.starts_with(&self.bos_token) {
            text.replace_range(..self.bos_token.len(), "");
        }
        Ok(text)
    }
}

/// The Python methods that chat templates call and that minijinja leaves to its caller.
fn python_method(state: &mut State, value: &Value, method: &str, args: &[Value]) -> Result<Value, Error> {
    if let Some(text) = value.as_str() {
        match method {
            "strip" | "lstrip" | "rstrip" => {
                let (characters,): (Option<&str>,) = from_args(args)?;
                let cut = |c: char| characters.map_or_else(|| c.is_whitespace(), |set| set.contains(c));
                return Ok(Value::from(match method {
                    "strip" => text.trim_matches(cut),
                    "lstrip" => text.trim_start_matches(cut),
                    _ => text.trim_end_matches(cut),
                }));
            }
            "split" => {
                let (separator, most): (Option<&str>, Option<usize>) = from_args(args)?;
                return Ok(match separator.filter(|separator| !separator.is_empty()) {
                    Some(separator) => {
                        let pieces = most.map_or(usize::MAX, |most| most.saturating_add(1));
                        text.splitn(pieces, separator).map(Value::from).collect()
                    }
                    None => text.split_whitespace().map(Value::from).collect(),
                });
            }
            "startswith" | "endswith" => {
                let (part,): (&str,) = from_args(args)?;
                let found = if method == "startswith" { text.starts_with(part) } else { text.ends_with(part) };
                return Ok(Value::from(found));
            }
            "lower" | "title" | "upper" => return state.apply_filter(method, std::slice::from_ref(value)),
            "replace" => return state.apply_filter("replace", &[std::slice::from_ref(value), args].concat()),
            _ => {}
        }
    } else if value.kind() == ValueKind::Map {
        match method {
            "items" => return state.apply_filter("items", std::slice::from_ref(value)),
            "get" => {
                let (key, otherwise): (Value, Option<Value>) = from_args(args)?;
                let found = value.get_item(&key)?;
                return Ok(if found.is_undefined() { otherwise.unwrap_or_else(|| Value::from(())) } else { found });
            }
            _ => {}
        }
    }
    Err(Error::from(ErrorKind::UnknownMethod))
}

/// The template of one loaded model.
struct Loaded {
    content_sha256: String,
    template: ChatTemplate,
    /// Off from the first chat in which the template fails: the later turns and chats are then all written alike.
    by_template: AtomicBool,
}

fn templates() -> MutexGuard<'static, HashMap<ModelId, Arc<Loaded>>> {
    static TEMPLATES: OnceLock<Mutex<HashMap<ModelId, Arc<Loaded>>>> = OnceLock::new();
    TEMPLATES.get_or_init(Mutex::default).lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The way of each model file that was loaded since the start, by the digest of the file.
fn ways() -> MutexGuard<'static, HashMap<String, Way>> {
    static WAYS: OnceLock<Mutex<HashMap<String, Way>>> = OnceLock::new();
    WAYS.get_or_init(Mutex::default).lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// What the loaded models do, for the profile page: `(digest, line)`.
pub(crate) fn lines_of_loaded() -> Vec<(String, String)> {
    ways().iter().map(|(digest, way)| (digest.clone(), way.line().to_owned())).collect()
}

/// Keeps the template of a loaded model for as long as the model is loaded.
pub(crate) struct LoadedTemplate(ModelId);

impl Drop for LoadedTemplate {
    fn drop(&mut self) {
        templates().remove(&self.0);
    }
}

/// `None` when neither the template nor llama.cpp's format for it can write a conversation.
pub(crate) fn register(id: ModelId, content_sha256: &str, template: ChatTemplate) -> Option<LoadedTemplate> {
    let way = template.way();
    ways().insert(content_sha256.to_owned(), way);
    let by_template = match way {
        Way::Template => true,
        Way::LlamaCpp => false,
        Way::Plain => return None,
    };
    let loaded = Loaded {
        content_sha256: content_sha256.to_owned(), template, by_template: AtomicBool::new(by_template),
    };
    templates().insert(id, Arc::new(loaded));
    Some(LoadedTemplate(id))
}

/// The conversation in the format of the loaded model, up to where its answer begins. `None`: this model takes plain
/// text.
pub(crate) fn render(id: ModelId, turns: &[PromptTurn], prompt: &str) -> Option<String> {
    let loaded = templates().get(&id).cloned()?;
    if loaded.by_template.load(Ordering::Relaxed) {
        match loaded.template.run(turns, prompt) {
            Ok(text) => return Some(text),
            Err(error) => {
                tracing::warn!(%error, "the chat template of the model file failed in a chat");
                loaded.by_template.store(false, Ordering::Relaxed);
                ways().insert(loaded.content_sha256.clone(), loaded.template.without_template());
            }
        }
    }
    apply_llama_cpp(&loaded.template.source, turns, prompt)
}

/// What a llama.cpp profile of a file with this template sends.
pub(crate) fn describe(source: Option<&str>) -> &'static str {
    match source {
        None => "plain text, because the model file has no chat template",
        Some(source) => ChatTemplate { source: source.to_owned(), ..ChatTemplate::default() }.way().line(),
    }
}

#[cfg(feature = "llama-cpp-runtime-engine")]
fn apply_llama_cpp(template: &str, turns: &[PromptTurn], prompt: &str) -> Option<String> {
    use std::ffi::{c_char, CStr, CString};

    let template = CString::new(template).ok()?;
    let mut said: Vec<(&CStr, CString)> = Vec::new();
    for turn in turns {
        said.push((c"user", CString::new(turn.prompt.as_str()).ok()?));
        said.push((c"assistant", CString::new(turn.answer.as_str()).ok()?));
    }
    said.push((c"user", CString::new(prompt).ok()?));
    let messages: Vec<llama_cpp_sys_2::llama_chat_message> = said
        .iter()
        .map(|(role, content)| llama_cpp_sys_2::llama_chat_message { role: role.as_ptr(), content: content.as_ptr() })
        .collect();
    // SAFETY: the template and every message are NUL-terminated strings that outlive the calls, and llama.cpp writes
    // at most `length` bytes. It returns the length of the whole text, or a negative number for a template that it
    // does not know.
    let write = |buffer: *mut c_char, length: i32| unsafe {
        llama_cpp_sys_2::llama_chat_apply_template(
            template.as_ptr(), messages.as_ptr(), messages.len(), true, buffer, length,
        )
    };
    let length = write(std::ptr::null_mut(), 0);
    let mut text = vec![0_u8; usize::try_from(length).ok()?];
    if write(text.as_mut_ptr().cast(), length) != length {
        return None;
    }
    String::from_utf8(text).ok()
}

#[cfg(not(feature = "llama-cpp-runtime-engine"))]
fn apply_llama_cpp(_: &str, _: &[PromptTurn], _: &str) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The expected texts follow the templates of four model files; a template that runs without end must be an error.
    #[test]
    fn mt196_templates_of_real_models_render_and_runaway_ones_end_in_an_error() {
        let template = |source: &str| ChatTemplate {
            source: source.replace("\r\n", "\n"),
            bos_token: "<bos>".into(),
            eos_token: "</s>".into(),
            tokenizer_adds_bos: true,
        };
        let turns = [PromptTurn { prompt: "Hello".into(), answer: "Hi.".into() }];
        let render = |source: &str| template(source).run(&turns, "Who are you?").unwrap();

        assert_eq!(render(include_str!("chat_template_fixtures/gemma4.jinja")),
            "<|turn>user\nHello<turn|>\n<|turn>model\nHi.<turn|>\n<|turn>user\nWho are you?<turn|>\n\
             <|turn>model\n<|channel>thought\n<channel|>");
        assert_eq!(render(include_str!("chat_template_fixtures/qwen3_8.jinja")),
            "<|im_start|>user\nHello<|im_end|>\n<|im_start|>assistant\n<think>\n\n</think>\n\nHi.<|im_end|>\n\
             <|im_start|>user\nWho are you?<|im_end|>\n<|im_start|>assistant\n<think>\n\n</think>\n\n");
        let nanbeige = render(include_str!("chat_template_fixtures/nanbeige4_1.jinja"));
        assert!(nanbeige.starts_with("<|im_start|>system\n") && nanbeige.ends_with(
            "<|im_start|>user\nHello<|im_end|>\n<|im_start|>assistant\nHi.<|im_end|>\n\
             <|im_start|>user\nWho are you?<|im_end|>\n<|im_start|>assistant\n"), "{nanbeige:?}");
        assert_eq!(render(include_str!("chat_template_fixtures/llama3.jinja")),
            "<|start_header_id|>system<|end_header_id|>\n\nCutting Knowledge Date: December 2023\n\
             Today Date: 26 July 2024\n\n<|eot_id|><|start_header_id|>user<|end_header_id|>\n\nHello<|eot_id|>\
             <|start_header_id|>assistant<|end_header_id|>\n\nHi.<|eot_id|><|start_header_id|>user<|end_header_id|>\n\n\
             Who are you?<|eot_id|><|start_header_id|>assistant<|end_header_id|>\n\n");

        for runaway in [
            "{% set ns = namespace(x=[]) %}{% for i in range(100000) %}{% set ns.x = [ns.x] %}{% endfor %}",
            "{% macro again() %}{{ again() }}{% endmacro %}{{ again() }}",
            "{% for a in range(100000) %}{% for b in range(100000) %}{% endfor %}{% endfor %}",
            "{% set ns = namespace(text='ab') %}{% for i in range(64) %}{% set ns.text = ns.text ~ ns.text %}{% endfor %}",
        ] {
            assert!(template(runaway).run(&[], "Hello").is_err(), "{runaway}");
        }
        // As long an expression as the length limit lets through must not end the process, whatever it yields.
        let _ = template(&format!("{{{{ 1{} }}}}", "+1".repeat(30_000))).run(&[], "Hello");
        assert!(template(&" ".repeat(MOST_TEMPLATE_BYTES + 1)).run(&[], "Hello").is_err());
    }
}
