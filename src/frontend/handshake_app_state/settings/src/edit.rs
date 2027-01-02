//! What the person changes in the settings. [`Settings::edit`] keeps it and has it stored; the host only takes
//! over what it returns.

use std::time::Instant;

use crate::model::{
    EditorPrefs, SettingsViewMode, SyntaxPalette, WorkspaceTheme, APP_KEYBINDING_ACTIONS,
};
use crate::preferences::*;
use crate::saving::Settings;

const EDITOR_PREFS: [&str; 13] = [
    PREF_EDITOR_FONT_SIZE,
    PREF_EDITOR_TAB_SIZE,
    PREF_EDITOR_INSERT_SPACES,
    PREF_EDITOR_WORD_WRAP,
    PREF_EDITOR_WORD_WRAP_COLUMN,
    PREF_EDITOR_RENDER_WHITESPACE,
    PREF_EDITOR_MINIMAP_ENABLED,
    PREF_EDITOR_STICKY_SCROLL,
    PREF_EDITOR_LINE_NUMBERS,
    PREF_EDITOR_LINE_HEIGHT,
    PREF_EDITOR_BRACKET_MATCHING,
    PREF_EDITOR_INDENT_GUIDES,
    PREF_EDITOR_READING_MODE_DEFAULT,
];
const SYNTAX_PALETTE: [&str; 2] = [PREF_EDITOR_SYNTAX_PALETTE_MODE, PREF_EDITOR_SYNTAX_CUSTOM_COLORS];

#[derive(Clone, Debug, PartialEq)]
pub enum Edit {
    Theme(WorkspaceTheme),
    ReduceMotion(bool),
    ViewMode(SettingsViewMode),
    /// The IANA name of the time zone in which the calendar shows its days.
    CalendarZone(String),
    /// The chord must be normalized and free.
    Chord { action_id: String, chord: String },
    ChordReset { action_id: String },
    BoardOnLaunch(bool),
    LaneDiagnosticsOnLaunch(bool),
    ChatOnLaunch(bool),
    ResourceSampling(bool),
    /// `key` is one of [`crate::model::SWARM_LIMITS`]; `None` takes the limit away.
    SwarmLimit { key: &'static str, value: Option<u64> },
    ModelSessions(usize),
    /// How many actions of models one screen frame takes. The host keeps it within its bounds.
    ActionsPerFrame(usize),
    EditorPrefs(EditorPrefs),
    EditorPrefsReset,
    SyntaxPalette(SyntaxPalette),
    SyntaxPaletteReset,
    /// The host has checked the chord against its list of editor actions.
    EditorChord { action_id: String, chord: String },
    EditorChordReset { action_id: String },
}

/// What the running app takes over at once. The values are in [`Settings::current`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TakeOver {
    Theme,
    Motion,
    CalendarZone,
    ModelSessions(usize),
    ActionsPerFrame(usize),
    EditorPrefs,
    SyntaxPalette,
    EditorChords,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Edited {
    /// It was so already, or it cannot be.
    Unchanged,
    /// It is stored, and nothing else has to be done.
    Stored,
    TakeOver(TakeOver),
}

impl Settings {
    pub fn edit(&mut self, now: Instant, edit: Edit) -> Edited {
        let current = &mut self.current;
        let take_over = match edit {
            Edit::Theme(theme) => {
                current.theme = theme;
                Some(TakeOver::Theme)
            }
            Edit::ReduceMotion(reduce) if current.reduce_motion == reduce => return Edited::Unchanged,
            Edit::ReduceMotion(reduce) => {
                current.reduce_motion = reduce;
                Some(TakeOver::Motion)
            }
            Edit::ViewMode(mode) => {
                current.view_mode = mode;
                None
            }
            Edit::CalendarZone(zone) => {
                if zone == current.calendar_view_tzid || zone.parse::<chrono_tz::Tz>().is_err() {
                    return Edited::Unchanged;
                }
                current.calendar_view_tzid = zone;
                Some(TakeOver::CalendarZone)
            }
            Edit::Chord { action_id, chord } => {
                current.set_chord(&action_id, chord);
                None
            }
            Edit::ChordReset { action_id } => {
                let Some(action) = APP_KEYBINDING_ACTIONS.iter().find(|action| action.id == action_id) else {
                    return Edited::Unchanged;
                };
                current.set_chord(&action_id, action.default_chord.to_owned());
                None
            }
            Edit::BoardOnLaunch(open) => {
                current.swarm_board_default_open = open;
                None
            }
            Edit::LaneDiagnosticsOnLaunch(open) => {
                current.swarm_lane_diagnostics_default_open = open;
                None
            }
            Edit::ChatOnLaunch(open) => {
                current.operator_chat_default_open = open;
                None
            }
            Edit::ResourceSampling(on) => {
                current.resource_sampling_enabled = on;
                None
            }
            Edit::SwarmLimit { key, value } => {
                current.set_swarm_limit(key, value);
                None
            }
            Edit::ModelSessions(wanted) => {
                let wanted = wanted.max(1);
                current.swarm_model_sessions_max_concurrent = Some(wanted);
                Some(TakeOver::ModelSessions(wanted))
            }
            Edit::ActionsPerFrame(limit) => {
                current.swarm_max_actions_per_frame = Some(limit);
                Some(TakeOver::ActionsPerFrame(limit))
            }
            edit => return self.edit_preference(edit),
        };
        self.changed(now);
        take_over.map_or(Edited::Stored, Edited::TakeOver)
    }

    /// The choices of the editors are records of their own and not part of the settings document.
    fn edit_preference(&mut self, edit: Edit) -> Edited {
        Edited::TakeOver(match edit {
            Edit::EditorPrefs(prefs) => {
                let before = std::mem::replace(&mut self.current.editor_prefs, prefs);
                self.write_editor_prefs(&before);
                TakeOver::EditorPrefs
            }
            Edit::EditorPrefsReset => {
                self.current.editor_prefs = EditorPrefs::default();
                self.reset(&EDITOR_PREFS);
                TakeOver::EditorPrefs
            }
            Edit::SyntaxPalette(palette) => {
                let before = std::mem::replace(&mut self.current.syntax_palette, palette);
                self.write_syntax_palette(&before);
                TakeOver::SyntaxPalette
            }
            Edit::SyntaxPaletteReset => {
                self.current.syntax_palette = SyntaxPalette::default();
                self.reset(&SYNTAX_PALETTE);
                TakeOver::SyntaxPalette
            }
            Edit::EditorChord { action_id, chord } => {
                self.current.set_editor_chord(&action_id, chord);
                self.write_editor_chords();
                TakeOver::EditorChords
            }
            Edit::EditorChordReset { action_id } => {
                if !self.current.clear_editor_chord(&action_id) {
                    return Edited::Unchanged;
                }
                self.write_editor_chords();
                TakeOver::EditorChords
            }
            _ => return Edited::Unchanged,
        })
    }

    fn reset(&mut self, preferences: &[&str]) {
        for id in preferences {
            self.write(PreferenceWriteKind::Reset { preference_id: (*id).to_owned() });
        }
    }

    /// The chords of all editor actions are one preference.
    fn write_editor_chords(&mut self) {
        let value = keybinding_overrides_value(&self.current);
        let preference_id = PREF_EDITOR_KEYBINDING_OVERRIDES.to_owned();
        self.write(PreferenceWriteKind::Set { preference_id, value });
    }
}
