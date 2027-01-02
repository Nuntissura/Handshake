//! No change is lost when two devices save, and nothing goes from one person to another.

use std::sync::Arc;
use std::time::{Duration, Instant};

use handshake_settings_catalogue::registry;
use handshake_settings_saving::{Answer, Failure, Request, Saving};
use handshake_settings_values::{Account, Change, Settings, Target, FIRST_PROFILE};
use serde_json::{json, Value};

fn set(key: &str, value: Value) -> Change {
    Change::Set { target: Target::Profile(FIRST_PROFILE.to_owned()), key: key.to_owned(), language: None, value }
}

struct Device {
    saving: Saving,
    settings: Settings,
    now: Instant,
}

impl Device {
    fn new(person: &str) -> Self {
        let mut settings = Settings::new(Arc::new(registry().unwrap()), Account::default());
        let mut saving = Saving::default();
        saving.set_person(Some(person), &mut settings);
        Self { saving, settings, now: Instant::now() }
    }

    fn next(&mut self, answers: Vec<Answer>) -> Option<Request> {
        self.saving.update(self.now, answers, &mut self.settings);
        self.now += Duration::from_secs(1);
        self.saving.update(self.now, Vec::new(), &mut self.settings).requests.pop()
    }

    fn load(&mut self, document: Value, revision: u64) -> Option<Request> {
        let request = self.saving.update(self.now, Vec::new(), &mut self.settings).requests.pop();
        let Some(Request::Load { session }) = request else { panic!("{request:?}") };
        self.next(vec![Answer::Loaded { session, result: Ok((document, revision)) }])
    }

    fn change(&mut self, change: Change) -> Result<(), String> {
        self.saving.change(change, &mut self.settings, self.now)
    }
}

#[test]
fn a_change_of_another_device_stays() {
    let mut other = Account::default();
    other.apply(&set("editor.insertSpaces", json!(false))).unwrap();

    let mut here = Device::new("one");
    assert!(here.change(set("editor.tabSize", json!(2))).is_err(), "nothing is changed before it is loaded");
    here.load(Value::Null, 0);
    here.change(set("editor.tabSize", json!(2))).unwrap();
    let Some(Request::Save { session, revision: 0, .. }) = here.next(Vec::new()) else { panic!("no save") };
    here.change(set("editor.autoIndent", json!("keep"))).unwrap();
    let changed = vec![Answer::Saved { session, result: Err(Failure::Changed) }];
    assert_eq!(here.saving.update(here.now, changed, &mut here.settings).requests, [Request::Load { session }]);
    let save = here.next(vec![Answer::Loaded { session, result: Ok((other.kept(), 5)) }]);
    let Some(Request::Save { document, revision: 5, .. }) = save else { panic!("{save:?}") };
    let saved = Account::read(&document).unwrap();
    let text = saved.text(&Target::Profile(FIRST_PROFILE.to_owned()));
    assert!(["editor.insertSpaces", "editor.tabSize", "editor.autoIndent"].iter().all(|key| text.contains(key)), "{text}");
    here.next(vec![Answer::Saved { session, result: Ok(6) }]);
    assert!(!here.saving.has_unsaved());
}

#[test]
fn nothing_goes_to_another_person() {
    let mut here = Device::new("one");
    here.load(Value::Null, 0);
    here.change(set("editor.tabSize", json!(2))).unwrap();
    let Some(Request::Save { session, .. }) = here.next(Vec::new()) else { panic!("no save") };
    here.saving.set_person(Some("two"), &mut here.settings);
    assert_eq!(here.settings.get::<u64>("editor.tabSize", None), Ok(4));
    let request = here.saving.update(here.now, vec![Answer::Saved { session, result: Ok(1) }], &mut here.settings).requests;
    assert!(matches!(request[..], [Request::Load { session: new }] if new != session));
    assert!(!here.saving.is_loaded() && !here.saving.has_unsaved());
}

#[test]
fn a_document_of_a_newer_version_is_not_written_over() {
    let mut here = Device::new("one");
    assert_eq!(here.load(json!({ "schema": "hsk.account_settings@9" }), 3), None);
    assert!(here.change(set("editor.tabSize", json!(2))).is_err());
    assert!(here.saving.problem().is_some());
}
