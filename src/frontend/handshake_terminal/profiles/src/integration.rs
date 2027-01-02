//! Makes a shell mark its prompt, the typed line, the output and the folder, in the way of VS Code (OSC 633).
//!
//! Nothing is written to the person's own shell files: cmd, bash and WSL take it from the environment, PowerShell from
//! its start command. In PowerShell the lines themselves are reported by the backend, which also records them.

use crate::{Launch, Shell};

/// The prompt reports how the last command ended, and the reading of a line is followed by the start of its output.
const POWERSHELL: &str = "try { \
$global:HandshakePrompt = $function:prompt; \
function global:prompt { \
$ok = $?; $native = $global:LASTEXITCODE; $mark = [string][char]27 + ']633;'; $end = [string][char]7; \
$last = Get-History -Count 1; \
$code = if ($ok) { 0 } elseif ($native) { $native } else { 1 }; \
$done = if ($last -and $last.Id -ne $global:HandshakeLast) { $mark + 'D;' + $code + $end } else { $mark + 'D' + $end }; \
$global:HandshakeLast = if ($last) { $last.Id } else { -1 }; \
$where = if ($PWD.Provider.Name -eq 'FileSystem') { $mark + 'P;Cwd=' + $PWD.ProviderPath.Replace('\\', '\\\\').Replace(';', '\\x3b') + $end } else { '' }; \
$global:LASTEXITCODE = $native; \
$text = & $global:HandshakePrompt; \
$done + $where + $mark + 'A' + $end + $text + $mark + 'B' + $end }; \
if (Test-Path Function:\\PSConsoleHostReadLine) { \
$global:HandshakeReadLine = $function:PSConsoleHostReadLine; \
function global:PSConsoleHostReadLine { \
$line = & $global:HandshakeReadLine; \
[Console]::Write([string][char]27 + ']633;C' + [char]7); \
$line } } } catch {}";

/// cmd knows no end of a command and no exit code in its prompt. `$E\` ends a mark.
const CMD: &str = r"$E]633;D$E\$E]9;9;$P$E\$E]633;A$E\$P$G$E]633;B$E\";

/// The end of the prompt is marked in PS1, as often as another script sets that anew. There it also notes the number
/// that the next line gets in the history. The first time it takes the secret of the backend, with which the lines are
/// reported, out of the environment: the programs of this shell do not get it.
const BASH: &str = r#"__hs_exit=$?; unset __hs_next; if [ -n "${HANDSHAKE_TERMINAL_MARK:-}" ]; then __hs_mark=$HANDSHAKE_TERMINAL_MARK; unset HANDSHAKE_TERMINAL_MARK; fi; printf '\e]633;D;%s\a\e]7;file://localhost%s\a\e]633;A\a' "$__hs_exit" "${PWD//%/%25}"; case $PS1 in *'633;B'*) ;; *) PS1=$PS1'\[\e]633;B\a\]${BASH:$((__hs_next=\!,0)):0}' ;; esac"#;

/// Written between reading a line and running it. The line is reported from the history, if it was added there: a line
/// that was loaded from the history file or kept out of the history has a lower number.
const BASH_OUTPUT: &str = r#"$(__hs_last=$(HISTTIMEFORMAT= history 1); if [ -n "${__hs_next:-}" ] && [[ $__hs_last =~ ^\ *([0-9]+)[*\ ]\ (.*)$ ]] && [ "${BASH_REMATCH[1]}" -ge "$__hs_next" ]; then printf '\\033]633;E;%s;%s\\007' "$(printf '%s' "${BASH_REMATCH[2]}" | base64 | tr -d '\\r\\n')" "${__hs_mark:-}"; fi)\e]633;C\a"#;

pub fn add(shell: Shell, launch: &mut Launch) {
    let mut set = |name: &str, value: &str| {
        // What the person set themselves stays.
        if !launch.env.iter().any(|(held, _)| held.eq_ignore_ascii_case(name)) {
            launch.env.push((name.to_owned(), value.to_owned()));
        }
    };
    match shell {
        Shell::PowerShell => launch.startup = Some(POWERSHELL.to_owned()),
        Shell::Cmd => set("PROMPT", CMD),
        Shell::Bash | Shell::Wsl => {
            set("PROMPT_COMMAND", BASH);
            set("PS0", BASH_OUTPUT);
            if shell == Shell::Wsl {
                let held = std::env::var("WSLENV").unwrap_or_default();
                let names = ["PROMPT_COMMAND/u", "PS0/u", "HANDSHAKE_TERMINAL_MARK/u"].join(":");
                set("WSLENV", &if held.is_empty() { names } else { format!("{held}:{names}") });
            }
        }
        Shell::Other => {}
    }
}
