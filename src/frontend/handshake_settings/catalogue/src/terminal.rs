//! For `handshake_terminal_panel`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use handshake_settings_registry::{Field, Kind, Place, Setting};
use handshake_settings_values::Settings;
use handshake_terminal_panel::appearance::{Appearance, CursorShape, Theme};
use handshake_terminal_panel::input::PasteWarning;
use handshake_terminal_panel::profiles::{installed, Profile, ProfileSettings, Shell};
use handshake_terminal_panel::Settings as Terminal;
use serde::Deserialize;
use serde_json::{json, Value};

pub(crate) const STARTS: &str = "It starts a program.";
const TERMINAL: &str = "handshake_terminal_panel: Terminals::set_settings";

/// The fields that say which program is started.
pub(crate) fn program_fields() -> Vec<Field> {
    vec![
        Field {
            name: "path",
            explanation: "The program with its folder, or several of which the first one on this computer counts. ${env:NAME} is a variable of Windows.",
            kind: Kind::Either(vec![Kind::Text, Kind::list(Kind::Text)]),
            required: true,
        },
        Field { name: "args", explanation: "What the program is started with.", kind: Kind::list(Kind::Text), required: false },
    ]
}

fn profile_kind() -> Kind {
    let field = |name, explanation, kind| Field { name, explanation, kind, required: false };
    let looks = || {
        vec![
            field("env", "Variables that the shell gets.", Kind::Private(Box::new(Kind::table(Kind::Text)))),
            field("icon", "The name of its icon.", Kind::Text),
            field("color", "The colour of its icon.", Kind::Text),
        ]
    };
    let mut own = program_fields();
    own.extend(looks());
    let mut found = vec![
        Field { name: "source", explanation: "A shell that Handshake found itself, by its name.", kind: Kind::Text, required: true },
        field("args", "What the shell is started with.", Kind::list(Kind::Text)),
    ];
    found.extend(looks());
    Kind::Either(vec![Kind::Record(own), Kind::Record(found)])
}

pub fn settings() -> Vec<Setting> {
    let new = |key, kind, start, name, explanation| Setting::new(key, Place::Terminal, kind, start, name, explanation, TERMINAL);
    let start = Terminal::default();
    let looks = start.appearance;
    // The nearest short number, not the long one that the smaller form of it stands for.
    let short = |number: f32| json!((f64::from(number) * 100.0).round() / 100.0);
    vec![
        new(
            "terminal.integrated.defaultProfile.windows",
            Kind::or_nothing(Kind::Text),
            json!(null),
            "Shell of a new terminal",
            "By its name. Without one Handshake chooses the shell.",
        )
        .danger(STARTS),
        new(
            "terminal.integrated.profiles.windows",
            Kind::table(profile_kind()),
            json!({}),
            "Your own shells",
            "By name, besides the shells that Handshake finds itself. One with the same name takes the place of a found one.",
        )
        .danger(STARTS)
        .other_words("profile"),
        new(
            "terminal.integrated.shellIntegration.enabled",
            Kind::OnOff,
            json!(start.profiles.marks_commands),
            "Shells mark their commands",
            "Handshake sees where each command starts and ends, and how it ended. It counts for new terminals.",
        )
        .other_words("shell integration decorations exit code"),
        new(
            "terminal.integrated.fontFamily",
            Kind::Text,
            json!(looks.font_family),
            "Terminal font",
            "Without one it is the font of the code editor.",
        ),
        new(
            "terminal.integrated.fontSize",
            Kind::Number { least: 6.0, most: 100.0 },
            short(looks.font_size),
            "Terminal font size",
            "In pixels.",
        ),
        new(
            "terminal.integrated.lineHeight",
            Kind::Number { least: 1.0, most: 5.0 },
            short(looks.line_height),
            "Terminal line height",
            "In parts of the height of the font.",
        ),
        new(
            "terminal.integrated.letterSpacing",
            Kind::Number { least: -5.0, most: 50.0 },
            short(looks.letter_spacing),
            "Terminal letter spacing",
            "Extra space between the letters, in pixels.",
        ),
        new(
            "terminal.integrated.fontLigatures.enabled",
            Kind::OnOff,
            json!(looks.ligatures),
            "Terminal ligatures",
            "Signs such as => become one sign when the font has it.",
        ),
        new(
            "terminal.integrated.cursorStyle",
            Kind::Choice(&[("block", "A block"), ("underline", "A line under the letter"), ("line", "A line before the letter")]),
            json!(match looks.cursor {
                CursorShape::Block => "block",
                CursorShape::Underline => "underline",
                CursorShape::Bar => "line",
            }),
            "Terminal cursor",
            "Until a program asks for another one.",
        ),
        new(
            "terminal.integrated.cursorBlinking",
            Kind::OnOff,
            json!(looks.cursor_blinks),
            "Terminal cursor blinks",
            "Until a program asks for something else.",
        ),
        new(
            "terminal.integrated.drawBoldTextInBrightColors",
            Kind::OnOff,
            json!(looks.bold_is_bright),
            "Bold text in bright colours",
            "Bold text in one of the first eight colours gets the bright form of it.",
        ),
        new(
            "terminal.integrated.minimumContrastRatio",
            Kind::Number { least: 1.0, most: 21.0 },
            short(looks.minimum_contrast),
            "Least contrast in the terminal",
            "Text gets at least this contrast with its background. 1 leaves the colours as they are, 21 is black and white.",
        )
        .advanced(),
        new(
            "terminal.integrated.scrollback",
            Kind::Whole { least: 0, most: 1_000_000 },
            json!(start.scrollback),
            "Lines that the terminal keeps",
            "How far you can scroll back.",
        ),
        new(
            "terminal.integrated.copyOnSelection",
            Kind::OnOff,
            json!(start.copy_on_select),
            "Copy selected text",
            "Selecting text in the terminal copies it.",
        ),
        new(
            "terminal.integrated.enableMultiLinePasteWarning",
            Kind::Choice(&[
                ("auto", "Unless the program takes the text as one piece"),
                ("always", "Always"),
                ("never", "Never"),
            ]),
            json!("auto"),
            "Ask before pasting several lines",
            "A shell runs each line as soon as it arrives.",
        )
        .danger("It can switch off a warning."),
        new(
            "handshake.terminal.programsMayCopy",
            Kind::OnOff,
            json!(start.programs_may_copy),
            "Programs may copy",
            "A program in the terminal may put text on the clipboard. It can never read the clipboard.",
        )
        .danger("It gives programs access to your clipboard."),
    ]
}

/// One path, or several of which the first one on this computer counts.
#[derive(Deserialize)]
#[serde(untagged)]
pub(crate) enum Paths {
    One(String),
    Several(Vec<String>),
}

#[derive(Deserialize)]
pub(crate) struct Program {
    pub path: Paths,
    pub args: Option<Vec<String>>,
}

/// With `${env:NAME}` filled in; `None` when a variable is not there.
fn filled(path: &str) -> Option<PathBuf> {
    let mut parts = path.split("${env:");
    let mut whole = parts.next()?.to_owned();
    for part in parts {
        let (name, rest) = part.split_once('}')?;
        whole.push_str(&std::env::var(name).ok()?);
        whole.push_str(rest);
    }
    Some(PathBuf::from(whole))
}

/// The program on this computer. A path without a folder would depend on where Handshake runs, so that is none.
pub(crate) fn program(paths: &Paths) -> Option<PathBuf> {
    let paths = match paths {
        Paths::One(path) => std::slice::from_ref(path),
        Paths::Several(paths) => paths,
    };
    paths.iter().filter_map(|path| filled(path)).find(|path| path.is_absolute() && path.is_file())
}

fn shell_of(program: &Path) -> Shell {
    let name = program.file_stem().map(|name| name.to_string_lossy().to_lowercase());
    match name.as_deref() {
        Some("pwsh" | "powershell") => Shell::PowerShell,
        Some("cmd") => Shell::Cmd,
        Some("bash") => Shell::Bash,
        Some("wsl") => Shell::Wsl,
        _ => Shell::Other,
    }
}

#[derive(Deserialize)]
struct OwnProfile {
    path: Option<Paths>,
    source: Option<String>,
    args: Option<Vec<String>>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    icon: Option<String>,
    color: Option<String>,
}

/// The settings of the terminal, and a sentence for every own shell that is not on this computer. The colours are those
/// of the app.
pub fn terminal(settings: &Settings, theme: Theme) -> Result<(Terminal, Vec<String>), String> {
    let own: BTreeMap<String, OwnProfile> = settings.get("terminal.integrated.profiles.windows", None)?;
    let found = if own.values().any(|profile| profile.source.is_some()) { installed() } else { Vec::new() };
    let (mut profiles, mut missing) = (Vec::new(), Vec::new());
    for (name, own) in own {
        let base = match (&own.path, &own.source) {
            (Some(path), _) => program(path).map(|program| (shell_of(&program), program, Vec::new())),
            (None, Some(source)) => {
                let found = found.iter().find(|profile| profile.name == *source);
                found.map(|profile| (profile.shell, profile.program.clone(), profile.args.clone()))
            }
            (None, None) => None,
        };
        let Some((shell, program, args)) = base else {
            missing.push(format!("The program of the shell \"{name}\" is not on this computer."));
            continue;
        };
        profiles.push(Profile {
            name,
            shell,
            program,
            args: own.args.unwrap_or(args),
            env: own.env.into_iter().collect(),
            icon: own.icon,
            color: own.color,
            marks_commands: true,
        });
    }
    let get = |key: &str| settings.get::<Value>(&format!("terminal.integrated.{key}"), None);
    let number = |key: &str| settings.get::<f32>(&format!("terminal.integrated.{key}"), None);
    let on = |key: &str| settings.get::<bool>(&format!("terminal.integrated.{key}"), None);
    let appearance = Appearance {
        font_family: settings.get("terminal.integrated.fontFamily", None)?,
        font_size: number("fontSize")?,
        line_height: number("lineHeight")?,
        letter_spacing: number("letterSpacing")?,
        ligatures: on("fontLigatures.enabled")?,
        cursor: match get("cursorStyle")?.as_str() {
            Some("underline") => CursorShape::Underline,
            Some("line") => CursorShape::Bar,
            _ => CursorShape::Block,
        },
        cursor_blinks: on("cursorBlinking")?,
        bold_is_bright: on("drawBoldTextInBrightColors")?,
        minimum_contrast: number("minimumContrastRatio")?,
        theme,
    };
    let terminal = Terminal {
        profiles: ProfileSettings {
            profiles,
            default: settings.get("terminal.integrated.defaultProfile.windows", None)?,
            marks_commands: on("shellIntegration.enabled")?,
        },
        appearance,
        scrollback: settings.get("terminal.integrated.scrollback", None)?,
        copy_on_select: on("copyOnSelection")?,
        paste_warning: match get("enableMultiLinePasteWarning")?.as_str() {
            Some("always") => PasteWarning::Always,
            Some("never") => PasteWarning::Never,
            _ => PasteWarning::Auto,
        },
        programs_may_copy: settings.get("handshake.terminal.programsMayCopy", None)?,
    };
    Ok((terminal, missing))
}
