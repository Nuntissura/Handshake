use std::time::{Duration, Instant};

use handshake_app_state_settings::model::{EditorPrefs, WorkspaceTheme};
use handshake_app_state_settings::preferences::PreferenceWriteKind;
use handshake_app_state_settings::{Answer, Edit, Edited, Request, Settings, TakeOver, SAVE_DELAY};

/// Settings of a workspace whose document was read.
fn read(now: Instant) -> Settings {
    let mut settings = Settings::default();
    let asked = settings.update(now, "one", true, Vec::new());
    let generation = match &asked.requests[0] {
        Request::Load { generation, .. } => *generation,
        other => panic!("{other:?}"),
    };
    let answer = Answer::Loaded { workspace: "one".into(), generation, result: Ok(None) };
    settings.update(now, "one", true, vec![answer]);
    settings
}

#[test]
fn a_changed_setting_is_saved_after_the_delay() {
    let now = Instant::now();
    let mut settings = read(now);
    let other = match settings.current.theme {
        WorkspaceTheme::Dark => WorkspaceTheme::Light,
        _ => WorkspaceTheme::Dark,
    };
    assert_eq!(settings.edit(now, Edit::Theme(other)), Edited::TakeOver(TakeOver::Theme));
    assert!(settings.update(now, "one", true, Vec::new()).requests.iter().all(|r| !matches!(r, Request::Save { .. })));
    let later = settings.update(now + SAVE_DELAY + Duration::from_millis(1), "one", true, Vec::new());
    assert!(later.requests.iter().any(|r| matches!(r, Request::Save { settings, .. } if settings.theme == other)));
}

#[test]
fn what_changes_nothing_or_cannot_be_is_not_taken() {
    let now = Instant::now();
    let mut settings = read(now);
    let same = settings.current.reduce_motion;
    assert_eq!(settings.edit(now, Edit::ReduceMotion(same)), Edited::Unchanged);
    assert_eq!(settings.edit(now, Edit::CalendarZone("Nowhere/Land".into())), Edited::Unchanged);
    assert_eq!(settings.edit(now, Edit::ChordReset { action_id: "no.such.action".into() }), Edited::Unchanged);
}

#[test]
fn an_editor_preference_is_written_by_itself() {
    let now = Instant::now();
    let mut settings = read(now);
    let answer = Answer::PreferencesRead { workspace: "one".into(), result: Ok(Vec::new()) };
    settings.update(now, "one", true, vec![answer]);
    let prefs = EditorPrefs { tab_size: settings.current.editor_prefs.tab_size + 1, ..settings.current.editor_prefs };
    assert_eq!(settings.edit(now, Edit::EditorPrefs(prefs)), Edited::TakeOver(TakeOver::EditorPrefs));
    let sent = settings.update(now, "one", true, Vec::new()).requests;
    assert!(matches!(&sent[..], [Request::Preference(write)] if matches!(write.kind, PreferenceWriteKind::Set { .. })));
}
