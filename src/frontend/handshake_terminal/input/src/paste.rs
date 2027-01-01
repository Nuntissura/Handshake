use handshake_terminal_screen::Modes;
use serde::{Deserialize, Serialize};

/// When to ask before several lines are pasted. A shell runs each line as soon as it arrives.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PasteWarning {
    /// Unless the program takes the pasted text as one piece.
    #[default]
    Auto,
    Always,
    Never,
}

pub fn asks_first(text: &str, warning: PasteWarning, modes: Modes) -> bool {
    text.trim_end_matches(['\r', '\n']).contains(['\r', '\n'])
        && match warning {
            PasteWarning::Auto => !modes.bracketed_paste,
            PasteWarning::Always => true,
            PasteWarning::Never => false,
        }
}

/// Text from the clipboard as the program gets it. Control characters are left out, so that the text can neither
/// press keys nor end the paste by itself.
pub fn paste(text: &str, modes: Modes) -> String {
    let typed: String = text
        .replace("\r\n", "\r")
        .replace('\n', "\r")
        .chars()
        .filter(|ch| !ch.is_control() || matches!(ch, '\r' | '\t'))
        .collect();
    if modes.bracketed_paste {
        format!("\x1b[200~{typed}\x1b[201~")
    } else {
        typed
    }
}
