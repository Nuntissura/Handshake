//! An export holds no passwords or keys, and an import starts nothing without a yes.

use handshake_settings_catalogue::registry;
use handshake_settings_values::{export, import, Profile};

#[test]
fn no_password_or_key_leaves_in_an_export() {
    let settings = r#"{
        // my password is hunter2-comment
        "terminal.integrated.profiles.windows": {
            "Work": { "path": "C:\\tools\\sh.exe", "env": { "PLAIN": "hunter2-env" } },
            "Args": { "path": "C:\\tools\\sh.exe", "args": ["--password=hunter2-args", "-NoLogo"] },
            "Address": { "path": "C:\\tools\\sh.exe", "args": ["https://me:hunter2-address@example.com/"] },
            "Random": { "path": "C:\\tools\\sh.exe", "args": ["9f8a7b6c5d4e3f2a1b0c9d8e7f6a5b4c3d2e1f00"] }
        },
        "emmet.variables": { "apiToken": "hunter2-named", "lang": "nl" },
        "handshake.spelling.words": ["ghp_abcdefghijklmnop1234", "gezellig"],
        "someone.elses.setting": "hunter2-unknown",
        "editor.tabSize": "hunter2-wrong",
        "[rust]": { "editor.tabSize": 2 }
    }"#;
    let registry = registry().unwrap();
    let sent = export(&registry, &Profile { name: "Work".to_owned(), settings: settings.to_owned() }).unwrap();
    for secret in ["hunter2", "ghp_", "9f8a7b6c"] {
        assert!(!sent.text.contains(secret), "{secret} in {}", sent.text);
        assert!(!sent.left_out.iter().any(|left| left.what.contains(secret) || left.why.contains(secret)));
    }
    for kept in ["gezellig", "-NoLogo", "\"lang\": \"nl\"", "[rust]"] {
        assert!(sent.text.contains(kept), "{kept} not in {}", sent.text);
    }

    let asked = import(&registry, &sent.text, "", false).unwrap();
    assert_eq!(asked.asks.len(), 1);
    assert!(!asked.profile.settings.contains("sh.exe"));
    let agreed = import(&registry, &sent.text, "", true).unwrap();
    assert!(agreed.asks.is_empty() && agreed.profile.settings.contains("sh.exe"));
}
