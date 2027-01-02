//! That nothing of a person reaches the health page or the debug file, and that only a person saves it.

use std::collections::BTreeMap;
use std::fs;

use handshake_app_state_background::{Health, HealthInfo};
use handshake_app_state_debug_export::{App, DebugFile, NotWritten, Setting};
use handshake_app_state_health::{read_log, Input, Page, Program, Recent, Wrong, LOG_FILE};
use serde_json::json;

const SECRET: &str = "sk-Secret";

#[test]
fn only_allowed_fields_reach_the_file() {
    let folder = std::env::temp_dir().join(format!("hs-health-{}", std::process::id()));
    fs::create_dir_all(folder.join("logs")).unwrap();
    let line = |target: &str, message: &str| {
        json!({
            "timestamp": "2027-01-02T00:45:56.123456Z", "level": "ERROR", "target": target,
            "filename": format!("C:\\Users\\{SECRET}\\src\\mod.rs"), "line_number": 7,
            "fields": { "message": message, "error": SECRET, "title": SECRET }, "span": { "name": SECRET }, SECRET: SECRET
        })
        .to_string()
    };
    let filler = format!("{}\n", line("old", SECRET)).repeat(2000);
    let lines = [line("handshake_core", "db check error"), line("handshake_core::api", SECRET), SECRET.to_owned()];
    fs::write(folder.join(LOG_FILE), filler + &lines.join("\n")).unwrap();
    let log = read_log(&folder, 3).unwrap();
    assert_eq!((log.lines.len(), log.messages_left_out, log.not_read), (2, 1, 1));
    assert_eq!(log.lines[0].message, Some("db check error"));
    assert_eq!(log.lines[1].place.as_deref(), Some("mod.rs:7"));

    let recent = Recent::read(&json!([
        { "timestamp": "2027-01-02T00:45:56Z", "event_type": "debug_bundle_export", "actor": "operator", "actor_id": SECRET, "payload": { "text": SECRET } },
        { "timestamp": "2027-01-02T00:45:56Z", "event_type": format!("{SECRET}1 2"), "actor": "operator" },
    ]));
    assert_eq!((recent.events.len(), recent.not_shown), (1, 1));

    let program = Program {
        id: "git", name: "Git", needed_for: &[], expected: true, wrong: Wrong::Missing, advice: Some("Download it."),
    };
    let info = HealthInfo { status: SECRET.into(), database: SECRET.into(), migration: Some(4) };
    for health in [Health::Failed(SECRET.into()), Health::Answers(info)] {
        let page = Page::new(Input {
            health: &health, programs: Some(vec![program.clone(), Program { expected: false, ..program.clone() }]), recent: Some(recent.clone()), log: Some(log.clone()), watching: None,
        });
        assert!(!page.healthy() && page.programs[0].name == "Git" && page.programs.len() == 1);
        let settings = BTreeMap::from([("reduce_motion", Setting::Switch(true)), ("theme", Setting::Word("dark"))]);
        let file = DebugFile::new(App::new("1.0.0", "test"), &page, &settings, 1);
        assert!(!file.text().contains("Secret"), "{}", file.text());
        assert!(file.text().contains("left_out") && file.left_out().iter().any(|text| text.contains("1 messages")));

        let place = folder.join("debug.json");
        fs::write(&place, "before").unwrap();
        assert!(matches!(file.save(&place, true), Err(NotWritten::ByModel)));
        assert_eq!(fs::read_to_string(&place).unwrap(), "before");
        file.save(&place, false).unwrap();
        assert_eq!(fs::read_to_string(&place).unwrap(), file.text());
        assert!(matches!(file.save(&folder.join("gone/debug.json"), false), Err(NotWritten::Disk(_))));
    }
    fs::remove_dir_all(&folder).unwrap();
}
