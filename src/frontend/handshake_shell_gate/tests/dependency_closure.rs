use std::fs::File;
use std::io::Read;
use std::path::Path;

const LOCKFILE: &str = include_str!("../Cargo.lock");
const RENDERER: &str = "handshake-vulkan-renderer";
const RENDERER_PATH: &str = "../handshake_native/vulkan-renderer";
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
    let renderer = format!("{RENDERER} v0.1.0 ({})", root.join(RENDERER_PATH).display());
    let serde = "1:serde_json v1.0.151";
    for invalid in [
        serde.to_owned(),
        format!("1:{renderer}"),
        format!("{serde}\n2:{renderer}"),
        format!("{serde}\n1:{renderer}\n1:{renderer}"),
        format!("{serde}\n1:{renderer}\n{serde}"),
        format!("{serde}\n1:{RENDERER} v0.1.0 ({})", root.display()),
        format!(
            "{serde}\n1:{RENDERER} v0.0.0 ({})",
            root.join(RENDERER_PATH).display()
        ),
        format!("{serde}\n1:{renderer}\n2:itoa v1.0.18 ({})", root.display()),
    ] {
        assert!(check_closure(&format!("{root_line}\n{invalid}"), root).is_err());
    }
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
    assert!(
        closure.len() <= 65_536,
        "captured cargo tree exceeds 64 KiB"
    );
    check_closure(&closure, root).expect("verify the locked x64 normal dependency closure");
}

fn check_closure(tree: &str, root: &Path) -> Result<(), String> {
    let mut previous_depth = None;
    let mut direct_renderer = false;
    let mut direct_serde = false;
    for line in tree.lines() {
        let (depth, package) = line
            .split_once(':')
            .ok_or("expected depth-prefixed cargo tree output")?;
        let depth: usize = depth.trim().parse().map_err(|_| "invalid tree depth")?;
        let mut fields = package.trim().splitn(3, ' ');
        let name = fields
            .next()
            .filter(|name| !name.is_empty())
            .ok_or("missing package")?;
        let version = fields
            .next()
            .and_then(|version| version.strip_prefix('v'))
            .filter(|version| !version.is_empty())
            .ok_or("missing package version")?;
        let source = fields.next();

        if previous_depth.is_none() {
            if depth != 0
                || name != env!("CARGO_PKG_NAME")
                || version != env!("CARGO_PKG_VERSION")
                || !matches_local_path(source, root)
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
            if name == RENDERER {
                if depth != 1
                    || direct_renderer
                    || !matches_local_path(source, &root.join(RENDERER_PATH))
                    || !is_locked_package(name, version, false)
                {
                    return Err("dependency does not match the locked renderer path".into());
                }
                direct_renderer = true;
            } else {
                if source.is_some() || !is_locked_package(name, version, true) {
                    return Err("dependency does not match a locked registry package".into());
                }
                if depth == 1 {
                    if name != "serde_json" || direct_serde {
                        return Err("unexpected direct registry dependency".into());
                    }
                    direct_serde = true;
                }
            }
        }
        previous_depth = Some(depth);
    }

    if !direct_renderer || !direct_serde {
        return Err("missing direct renderer or serde_json dependency".into());
    }
    Ok(())
}

fn matches_local_path(source: Option<&str>, expected: &Path) -> bool {
    let Some(path) = source.and_then(|source| source.strip_prefix('(')?.strip_suffix(')')) else {
        return false;
    };
    expected.canonicalize().is_ok_and(|expected| {
        Path::new(path)
            .canonicalize()
            .is_ok_and(|actual| actual == expected)
    })
}

fn is_locked_package(name: &str, version: &str, registry: bool) -> bool {
    let name_line = format!("name = \"{name}\"");
    let version_line = format!("version = \"{version}\"");
    LOCKFILE.split("[[package]]").skip(1).any(|package| {
        let mut lines = package.trim_start().lines();
        if lines.next() != Some(name_line.as_str()) || lines.next() != Some(version_line.as_str()) {
            return false;
        }
        let source = lines.next();
        if registry {
            source == Some("source = \"registry+https://github.com/rust-lang/crates.io-index\"")
        } else {
            !source.is_some_and(|line| line.starts_with("source = "))
        }
    })
}
