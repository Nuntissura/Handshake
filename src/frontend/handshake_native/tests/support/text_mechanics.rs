use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const REVISION: &str = "cd2acf846766b3af8ab36b2538369c269047ea28";

fn checked(command: &mut Command) -> Vec<u8> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let output = command
        .stdin(Stdio::null())
        .output()
        .expect("run source check");
    assert!(
        output.status.success(),
        "{command:?} failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

pub(super) fn source_dir() -> PathBuf {
    let host = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut cargo = Command::new(env!("CARGO"));
    cargo
        .current_dir(host)
        .args(["metadata", "--format-version", "1", "--locked", "--offline"])
        .arg("--manifest-path")
        .arg(host.join("Cargo.toml"));
    #[cfg(all(windows, target_arch = "x86_64"))]
    cargo.args(["--filter-platform", "x86_64-pc-windows-msvc"]);
    #[cfg(all(windows, target_arch = "aarch64"))]
    cargo.args(["--filter-platform", "aarch64-pc-windows-msvc"]);
    let graph: Value = serde_json::from_slice(&checked(&mut cargo)).expect("Cargo metadata");
    let resolve = &graph["resolve"];
    let root = resolve["root"].as_str().expect("native package id");
    let native = resolve["nodes"]
        .as_array()
        .expect("resolved nodes")
        .iter()
        .find(|node| node["id"] == root)
        .expect("native dependency graph");
    let mut direct = native["deps"]
        .as_array()
        .expect("direct dependencies")
        .iter()
        .filter(|dep| dep["name"] == "handshake_text_mechanics");
    let id = direct.next().expect("missing text mechanics dependency")["pkg"]
        .as_str()
        .expect("text mechanics package id");
    assert!(
        direct.next().is_none(),
        "ambiguous text mechanics dependency"
    );
    let package = graph["packages"]
        .as_array()
        .expect("packages")
        .iter()
        .find(|pkg| pkg["id"] == id)
        .expect("resolved text mechanics package");
    assert_eq!(package["name"], "handshake_text_mechanics");
    assert_eq!(
        package["source"],
        format!("git+https://github.com/Nuntissura/assets.git?rev={REVISION}#{REVISION}")
    );
    let manifest = Path::new(
        package["manifest_path"]
            .as_str()
            .expect("dependency manifest"),
    );
    let dir = manifest.parent().expect("text mechanics directory");
    assert!(manifest.ends_with("handshake_text_mechanics/Cargo.toml"));
    let head = checked(
        Command::new("git")
            .current_dir(dir)
            .args(["rev-parse", "HEAD"]),
    );
    assert_eq!(String::from_utf8_lossy(&head).trim(), REVISION);
    checked(Command::new("git").current_dir(dir).args([
        "diff",
        "--quiet",
        "--no-ext-diff",
        REVISION,
        "--",
        "Cargo.toml",
        "src/lib.rs",
        "src/line_ops.rs",
        "src/render_decorations.rs",
        "src/word_wrap.rs",
    ]));
    dir.join("src")
}
