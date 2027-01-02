//! The parts of the Debug Adapter Protocol that are used here. Lines and columns on the wire start at 1.

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

/// What the debugger can do. A screen hides what is not there.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Capabilities {
    pub supports_configuration_done_request: bool,
    pub supports_function_breakpoints: bool,
    pub supports_conditional_breakpoints: bool,
    pub supports_hit_conditional_breakpoints: bool,
    pub supports_log_points: bool,
    pub supports_data_breakpoints: bool,
    pub supports_exception_filter_options: bool,
    pub supports_exception_info_request: bool,
    pub supports_breakpoint_locations_request: bool,
    pub supports_evaluate_for_hovers: bool,
    pub supports_clipboard_context: bool,
    pub supports_completions_request: bool,
    pub supports_set_variable: bool,
    pub supports_set_expression: bool,
    pub supports_step_back: bool,
    pub supports_restart_frame: bool,
    pub supports_restart_request: bool,
    pub supports_terminate_request: bool,
    pub support_terminate_debuggee: bool,
    pub supports_delayed_stack_trace_loading: bool,
    pub supports_loaded_sources_request: bool,
    pub supports_goto_targets_request: bool,
    pub supports_step_in_targets_request: bool,
    /// Steps of one machine instruction.
    pub supports_stepping_granularity: bool,
    pub supports_modules_request: bool,
    pub supports_read_memory_request: bool,
    pub supports_write_memory_request: bool,
    pub supports_disassemble_request: bool,
    pub supports_instruction_breakpoints: bool,
    #[serde(deserialize_with = "or_default")]
    pub exception_breakpoint_filters: Vec<ExceptionFilterInfo>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExceptionFilterInfo {
    pub filter: String,
    pub label: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub default: bool,
    #[serde(default)]
    pub supports_condition: bool,
}

/// A source file, or a text that only the debugger has: then `source_reference` is above zero.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Source {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_reference: Option<i64>,
    /// `deemphasize` marks a source that a person usually does not want to see.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub presentation_hint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// Data of the adapter that goes back to it unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adapter_data: Option<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WireBreakpoint {
    pub id: Option<i64>,
    #[serde(default)]
    pub verified: bool,
    pub message: Option<String>,
    pub line: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct WireBreakpoints {
    #[serde(deserialize_with = "or_default")]
    pub breakpoints: Vec<WireBreakpoint>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct WireThread {
    pub id: i64,
    pub name: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct WireThreads {
    pub threads: Vec<WireThread>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WireFrame {
    pub id: i64,
    pub name: String,
    pub source: Option<Source>,
    #[serde(default)]
    pub line: i64,
    #[serde(default)]
    pub column: i64,
    pub end_line: Option<i64>,
    pub end_column: Option<i64>,
    pub can_restart: Option<bool>,
    pub instruction_pointer_reference: Option<String>,
    pub presentation_hint: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct WireStack {
    pub stack_frames: Vec<WireFrame>,
    pub total_frames: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WireScope {
    pub name: String,
    pub variables_reference: i64,
    #[serde(default)]
    pub expensive: bool,
    pub named_variables: Option<i64>,
    pub indexed_variables: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct WireScopes {
    pub scopes: Vec<WireScope>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct WireHint {
    pub kind: Option<String>,
    #[serde(deserialize_with = "or_default")]
    pub attributes: Vec<String>,
    pub lazy: bool,
}

/// A variable, and also the answer to `evaluate`, `setVariable` and `setExpression`, which name their text differently.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct WireValue {
    pub name: String,
    #[serde(alias = "result")]
    pub value: String,
    #[serde(rename = "type")]
    pub type_name: Option<String>,
    #[serde(deserialize_with = "or_default")]
    pub presentation_hint: WireHint,
    pub evaluate_name: Option<String>,
    pub memory_reference: Option<String>,
    #[serde(deserialize_with = "or_default")]
    pub variables_reference: i64,
    pub named_variables: Option<i64>,
    pub indexed_variables: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct WireVariables {
    pub variables: Vec<WireValue>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct WireStopped {
    pub reason: String,
    pub description: Option<String>,
    pub thread_id: Option<i64>,
    pub preserve_focus_hint: bool,
    pub text: Option<String>,
    pub all_threads_stopped: bool,
    #[serde(deserialize_with = "or_default")]
    pub hit_breakpoint_ids: Vec<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct WireOutput {
    pub category: Option<String>,
    pub output: String,
    pub group: Option<String>,
    #[serde(deserialize_with = "or_default")]
    pub variables_reference: i64,
    pub source: Option<Source>,
    pub line: Option<i64>,
}

/// An answer on "can I watch the memory of this variable?".
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WireDataInfo {
    pub data_id: Option<String>,
    #[serde(default)]
    pub description: String,
    #[serde(default, deserialize_with = "or_default")]
    pub access_types: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ExceptionInfo {
    pub exception_id: String,
    pub description: Option<String>,
    /// `never`, `always`, `unhandled` or `userUnhandled`.
    pub break_mode: String,
    pub details: Option<ExceptionDetails>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ExceptionDetails {
    pub message: Option<String>,
    pub type_name: Option<String>,
    pub stack_trace: Option<String>,
}

/// A place to go to: a line to jump to, or a call to step into.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Target {
    pub(crate) id: i64,
    /// What a person chooses by.
    pub label: String,
}

/// A program file or a library that the program loaded.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Module {
    /// Stays the same as long as it is loaded.
    #[serde(deserialize_with = "number_or_text")]
    pub id: String,
    pub name: String,
    pub path: Option<String>,
    pub version: Option<String>,
    /// Whether there are symbols, in the words of the debugger.
    pub symbol_status: Option<String>,
    pub symbol_file_path: Option<String>,
    pub address_range: Option<String>,
    pub is_optimized: Option<bool>,
    pub is_user_code: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct WireModules {
    pub modules: Vec<Module>,
    pub total_modules: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct WireMemory {
    pub address: String,
    #[serde(deserialize_with = "or_default")]
    pub unreadable_bytes: usize,
    #[serde(deserialize_with = "or_default")]
    pub data: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WireInstruction {
    pub address: String,
    pub instruction_bytes: Option<String>,
    pub instruction: String,
    pub symbol: Option<String>,
    pub location: Option<Source>,
    pub line: Option<i64>,
    pub presentation_hint: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct WireInstructions {
    pub instructions: Vec<WireInstruction>,
}

/// A suggestion for the debug console.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Completion {
    pub label: String,
    /// What to insert, when it is not the label.
    pub text: Option<String>,
    pub detail: Option<String>,
    /// Where the replaced text starts, counted as the debugger does, and how long it is.
    pub start: Option<i64>,
    pub length: Option<i64>,
}

/// Adapters send `null` where they mean nothing.
fn or_default<'de, D: Deserializer<'de>, T: Deserialize<'de> + Default>(value: D) -> Result<T, D::Error> {
    Ok(Option::deserialize(value)?.unwrap_or_default())
}

fn number_or_text<'de, D: Deserializer<'de>>(value: D) -> Result<String, D::Error> {
    let value = Value::deserialize(value)?;
    Ok(value.as_str().map_or_else(|| value.to_string(), str::to_owned))
}

/// An address of the protocol: hexadecimal with `0x`, or else decimal.
pub(crate) fn address(text: &str) -> Option<u64> {
    match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        Some(digits) => u64::from_str_radix(digits, 16).ok(),
        None => text.parse().ok(),
    }
}

/// The message in a refused answer: `{placeholders}` in `body.error.format`, or the short `message`.
pub(crate) fn error_text(response: &Value) -> String {
    let error = &response["body"]["error"];
    if let Some(format) = error["format"].as_str().filter(|text| !text.is_empty()) {
        let mut text = format.to_owned();
        if let Some(variables) = error["variables"].as_object() {
            for (name, value) in variables {
                let value = value.as_str().map_or_else(|| value.to_string(), str::to_owned);
                text = text.replace(&format!("{{{name}}}"), &value);
            }
        }
        return text;
    }
    response["message"].as_str().unwrap_or("the debugger refused this").to_owned()
}
