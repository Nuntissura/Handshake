//! MT-196: the chat format that a GGUF file carries, for a llama.cpp chat. A chat model answers badly without it: it
//! rambles, does not stop, or writes both sides. A file without one, or with one that llama.cpp's template engine
//! cannot apply, gets the plain text that it got before.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, OnceLock};

use super::types::PromptTurn;
use super::ModelId;

fn templates() -> MutexGuard<'static, HashMap<ModelId, String>> {
    static TEMPLATES: OnceLock<Mutex<HashMap<ModelId, String>>> = OnceLock::new();
    TEMPLATES.get_or_init(Mutex::default).lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Keeps the template of a loaded model for as long as the model is loaded.
pub(crate) struct LoadedTemplate(ModelId);

impl Drop for LoadedTemplate {
    fn drop(&mut self) {
        templates().remove(&self.0);
    }
}

/// `None` when llama.cpp cannot apply the template.
pub(crate) fn register(id: ModelId, template: String) -> Option<LoadedTemplate> {
    apply(&template, &[], "probe")?;
    templates().insert(id, template);
    Some(LoadedTemplate(id))
}

/// The conversation in the format of the loaded model, up to where its answer begins. `None`: this model takes plain
/// text.
pub(crate) fn render(id: ModelId, turns: &[PromptTurn], prompt: &str) -> Option<String> {
    let template = templates().get(&id).cloned()?;
    apply(&template, turns, prompt)
}

/// What a llama.cpp profile of a file with this template sends.
pub(crate) fn describe(template: Option<&str>) -> &'static str {
    match template {
        None => "plain text, because the model file has no chat template",
        Some(template) if apply(template, &[], "probe").is_none() => {
            "plain text, because llama.cpp cannot apply the chat template of this file"
        }
        Some(_) => "the format that llama.cpp knows for the chat template of the model file",
    }
}

#[cfg(feature = "llama-cpp-runtime-engine")]
fn apply(template: &str, turns: &[PromptTurn], prompt: &str) -> Option<String> {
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
fn apply(_: &str, _: &[PromptTurn], _: &str) -> Option<String> {
    None
}
