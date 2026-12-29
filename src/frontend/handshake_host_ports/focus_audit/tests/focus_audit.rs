//! No Rust source of the desktop frontend takes the Operator's focus or cursor or injects input, outside the declared
//! allow-list below. Comments and string literals are not code; a use of a name is.

use std::collections::BTreeSet;
use std::fs;
use focus_audit::{compact_calls, frontend, rust_files};

#[allow(dead_code)]
#[path = "../../../handshake_shell/window/tests/source/mod.rs"]
mod source;

use source::{code_only, lines_with};

const BANNED: &[&str] = &[
    "SetForegroundWindow",
    "BringWindowToTop",
    "SetActiveWindow",
    "SwitchToThisWindow",
    "AllowSetForegroundWindow",
    "LockSetForegroundWindow",
    "SetFocus",
    "AttachThreadInput",
    "keybd_event",
    "mouse_event",
    "SendInput",
    "InjectTouchInput",
    "InjectSyntheticPointerInput",
    "SetCursorPos",
    "SetPhysicalCursorPos",
    "ClipCursor",
    "set_cursor_position",
    "set_cursor_grab",
    "with_active(true)",
    "with_focused(true)",
    "SwitchDesktop",
    // The window library's and egui's calls that do the same.
    "focus_window",
    "request_user_attention",
    "ViewportCommand::Focus",
];

/// Each exception names a file, identifier, exact occurrence count and reason.
const ALLOWED: &[(&str, &str, usize, &str)] = &[
    (
        "handshake_native/tests/test_focus_audit_live.rs",
        "SendInput", 2,
        "the live audit sends its own marked keystroke to show that its hook is running",
    ),
    (
        "handshake_shell/accessibility/tests/uia_client.rs",
        "SetFocus", 2,
        "a UI Automation client asks a window that cannot be activated, on a private desktop",
    ),
    (
        "handshake_native/src/app.rs",
        "ViewportCommand::Focus", 1,
        "brings a popped-out pane forward on the Operator's own click, never on a model's",
    ),
];

/// A missing root invalidates the audit.
const ROOTS: &[&str] = &[
    "handshake_host_ports/focus_audit/src/",
    "handshake_host_ports/focus_audit/tests/",
    "handshake_shell/window/src/",
    "handshake_shell/window/tests/",
    "handshake_shell/shell/src/",
    "handshake_shell/shell/tests/",
    "handshake_host_ports/mcp_wire/src/",
    "handshake_host_ports/mcp_wire/tests/",
    "handshake_shell_gate/src/",
    "handshake_shell_gate/tests/",
    "handshake_native/src/",
    "handshake_native/tests/",
    "handshake_native_composition_tests/tests/",
];

#[test]
fn no_frontend_source_takes_focus_or_injects_input() {
    let frontend = frontend();
    let mut files = Vec::new();
    rust_files(&frontend, &mut files);
    files.sort();
    let scanned = files.len();
    let mut seen_roots = BTreeSet::<&str>::new();
    let mut used = BTreeSet::new();
    let mut found = Vec::new();
    for file in files {
        let path = file
            .strip_prefix(&frontend)
            .expect("below the frontend folder")
            .to_string_lossy()
            .replace('\\', "/");
        seen_roots.extend(ROOTS.iter().copied().filter(|root| path.starts_with(*root)));
        let code = code_only(&fs::read_to_string(&file).expect("readable Rust source"));
        let compact = compact_calls(&code);
        for &word in BANNED {
            let compound = word.contains([':', '(']);
            let input = if compound { &compact } else { &code };
            if !input.contains(word) {
                continue;
            }
            let lines = lines_with(input, word);
            if lines.is_empty() {
                continue;
            }
            if let Some((index, (_, _, count, _))) = ALLOWED.iter().enumerate()
                .find(|(_, (file, name, _, _))| *file == path && *name == word)
            {
                assert_eq!(input.matches(word).count(), *count, "{path}: review every {word} use");
                used.insert(index);
            } else if compound {
                found.push(format!("{path}: {word}"));
            } else {
                found.push(format!("{path}: {word} at lines {lines:?}"));
            }
        }
    }
    eprintln!("HP215_FOCUS files={scanned} roots={seen_roots:?} exceptions={used:?} findings={found:?}");
    assert_eq!(seen_roots.len(), ROOTS.len(), "roots scanned: {seen_roots:?}");
    assert!(found.is_empty(), "outside the allow-list:\n{}", found.join("\n"));
    assert_eq!(used.len(), ALLOWED.len(), "an allow-list entry is no longer used: remove it");
}

#[test]
fn the_audit_sees_code_and_only_code() {
    let spaced = compact_calls(&code_only("ViewportCommand ::\n Focus; with_active /* gap */ ( true )"));
    for word in ["ViewportCommand::Focus", "with_active(true)"] {
        assert_eq!(lines_with(&spaced, word), [1]);
    }
    for &word in BANNED {
        assert_eq!(lines_with(&code_only(&format!("unsafe {{ {word}(window) }};")), word), [1], "{word}");
        assert!(lines_with(&code_only(&format!("// {word}(window)\nlet name = \"{word}\";")), word).is_empty());
    }
}
