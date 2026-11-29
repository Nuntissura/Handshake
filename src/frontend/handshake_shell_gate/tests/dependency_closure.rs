use std::fs::File;
use std::io::Read;
use std::path::Path;

const LOCKFILE: &str = include_str!("../Cargo.lock");
const BANNED: &[&str] = &[
    "egui",
    "eframe",
    "egui-winit",
    "egui-wgpu",
    "egui_tiles",
    "epaint",
    "ecolor",
    "emath",
    "egui_kittest",
    "kumihimo-egui",
    "cabinet-egui",
    "cabinet-peak-egui",
    "handshake_context_menu_egui",
    "wgpu",
    "wgpu-core",
    "wgpu-hal",
    "glow",
];

#[test]
fn locked_normal_dependency_closure_excludes_toolkits() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let root_line = format!(
        "0:{} v{} ({})",
        env!("CARGO_PKG_NAME"),
        env!("CARGO_PKG_VERSION"),
        root.display()
    );

    assert!(check_closure("", root).is_err());
    assert!(check_closure("0:foreign-package v0.1.0", root).is_err());
    assert!(check_closure(&root_line, root).is_err());
    assert!(check_closure(&format!("{root_line}\ninvalid"), root).is_err());
    for name in BANNED {
        for (depth, prefix) in [(1, ""), (2, "1:serde_json v1.0.151\n")] {
            assert_eq!(
                check_closure(&format!("{root_line}\n{prefix}{depth}:{name} v0.1.0"), root),
                Err(format!("banned crate in normal dependency closure: {name}"))
            );
        }
    }

    let artifact = std::env::var_os("HSK_SHELL_GATE_CLOSURE")
        .expect("point HSK_SHELL_GATE_CLOSURE to the successful locked x64 cargo tree output");
    let mut closure = String::new();
    File::open(artifact)
        .expect("open the captured cargo tree")
        .take(65_537)
        .read_to_string(&mut closure)
        .expect("read the UTF-8 cargo tree");
    assert!(closure.len() <= 65_536, "captured cargo tree exceeds 64 KiB");
    check_closure(&closure, root).expect("verify S1's locked x64 normal dependency closure");
}

fn check_closure(tree: &str, root: &Path) -> Result<(), String> {
    let mut previous_depth = None;
    let mut direct = None;
    for line in tree.lines() {
        let (depth, package) = line
            .split_once(':')
            .ok_or("expected depth-prefixed cargo tree output")?;
        let depth: usize = depth.trim().parse().map_err(|_| "invalid tree depth")?;
        let mut fields = package.trim().splitn(3, ' ');
        let name = fields.next().filter(|name| !name.is_empty()).ok_or("missing package")?;
        let version = fields
            .next()
            .and_then(|version| version.strip_prefix('v'))
            .filter(|version| !version.is_empty())
            .ok_or("missing package version")?;
        let source = fields.next();

        if previous_depth.is_none() {
            let path = source
                .and_then(|source| source.strip_prefix('('))
                .and_then(|source| source.strip_suffix(')'))
                .ok_or("missing local package path")?;
            if depth != 0
                || name != env!("CARGO_PKG_NAME")
                || version != env!("CARGO_PKG_VERSION")
                || Path::new(path).canonicalize().map_err(|_| "invalid tree root path")?
                    != root.canonicalize().map_err(|_| "invalid manifest directory")?
            {
                return Err("tree root does not match this gate package".into());
            }
        } else {
            if depth == 0 || previous_depth.is_some_and(|previous| depth - 1 > previous) {
                return Err("invalid dependency nesting".into());
            }
            if BANNED.contains(&name) {
                return Err(format!("banned crate in normal dependency closure: {name}"));
            }
            if source.is_some() || !is_locked_registry_package(name, version) {
                return Err("dependency does not match a locked registry package".into());
            }
            if depth == 1 && (name != "serde_json" || direct.replace(name).is_some()) {
                return Err("unexpected direct dependency for S1".into());
            }
        }
        previous_depth = Some(depth);
    }

    if direct.is_none() {
        return Err("missing direct serde_json dependency".into());
    }
    Ok(())
}

fn is_locked_registry_package(name: &str, version: &str) -> bool {
    let name_line = format!("name = \"{name}\"");
    let version_line = format!("version = \"{version}\"");
    LOCKFILE.split("[[package]]").skip(1).any(|package| {
        let mut lines = package.trim_start().lines();
        lines.next() == Some(name_line.as_str())
            && lines.next() == Some(version_line.as_str())
            && lines.next() == Some("source = \"registry+https://github.com/rust-lang/crates.io-index\"")
    })
}
