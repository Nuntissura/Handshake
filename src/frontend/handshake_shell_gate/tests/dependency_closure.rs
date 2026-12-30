use std::collections::BTreeSet;
use std::fs::File;
use std::io::Read;
use std::path::Path;

const LOCKFILE: &str = include_str!("../Cargo.lock");
const RENDERER: &str = "handshake-vulkan-renderer";
const SURFACE: &str = "handshake_shell_surface";
const WINDOW: &str = "handshake_shell_window";
const SERDE_JSON: &str = "serde_json";
const ASH: &str = "ash";
const KUMIHIMO_UI: &str = "kumihimo-ui";
const KUMIHIMO_VULKAN: &str = "kumihimo-vulkan";
const KUMIHIMO_GUI: &str = "kumihimo-gui";
const PORT: &str = "hsk-studio-render-gpu-port";
const ASSETS: &str = "https://handshake-portal.com/git/kk-292617b031e44c67b6c2164f464e9fd7/software-assets.git";
const STUDIO: &str = "1f697d29003cf31be066325d31bf322dd467de55";
const KUMIHIMO: &str = "2b2648da1c1a552cecc45f57d839856bd9c28a8c";

// Every path occurs once in the normal tree captured with --no-dedupe.
const PINNED_PATHS: &[(&[&str], &str, &str)] = &[
    (&[RENDERER, PORT], "0.1.0", STUDIO),
    (&[SURFACE, RENDERER, PORT], "0.1.0", STUDIO),
    (&[KUMIHIMO_UI], "0.3.0", KUMIHIMO),
    (&[KUMIHIMO_VULKAN], "0.4.0", KUMIHIMO),
    (&[KUMIHIMO_VULKAN, KUMIHIMO_UI], "0.3.0", KUMIHIMO),
    (&[KUMIHIMO_VULKAN, KUMIHIMO_GUI], "0.1.0", KUMIHIMO),
    (
        &[KUMIHIMO_VULKAN, KUMIHIMO_GUI, KUMIHIMO_UI],
        "0.3.0",
        KUMIHIMO,
    ),
];
const LOCAL_PACKAGES: &[(&str, &str)] = &[
    (RENDERER, "../handshake_native/vulkan-renderer"),
    (SURFACE, "../handshake_shell/surface"),
    (WINDOW, "../handshake_shell/window"),
];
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
    let local =
        |(name, path)| -> String { format!("{name} v0.1.0 ({})", root.join(path).display()) };
    let renderer = local(LOCAL_PACKAGES[0]);
    let surface = local(LOCAL_PACKAGES[1]);
    let window = local(LOCAL_PACKAGES[2]);
    let serde = "1:serde_json v1.0.151";
    let ash = "1:ash v0.38.0+1.3.281";
    let port = format!("{PORT} v0.1.0 {}", tree_source(STUDIO));
    let ui = format!("{KUMIHIMO_UI} v0.3.0 {}", tree_source(KUMIHIMO));
    let gui = format!("{KUMIHIMO_GUI} v0.1.0 {}", tree_source(KUMIHIMO));
    let vulkan = format!("{KUMIHIMO_VULKAN} v0.4.0 {}", tree_source(KUMIHIMO));
    let others = format!("{ash}\n1:{ui}\n1:{vulkan}\n2:{gui}\n3:{ui}\n2:{ui}\n{serde}");
    let allowed = format!(
        "1:{renderer}\n2:{port}\n1:{window}\n1:{surface}\n2:{renderer}\n3:{port}\n2:{window}\n{others}"
    );
    assert!(check_closure(&format!("{root_line}\n{allowed}"), root).is_ok());
    for invalid in [
        allowed.replacen(&format!("1:{renderer}\n"), "", 1),
        allowed.replacen(&format!("2:{window}\n"), "", 1),
        format!("{allowed}\n1:{renderer}"),
        format!("{allowed}\n{serde}"),
        format!(
            "1:{surface}\n2:{renderer}\n2:{window}\n1:{window}\n2:{renderer}\n1:{renderer}\n{others}"
        ),
        format!(
            "1:{renderer}\n1:{window}\n1:{surface}\n2:{surface}\n2:{renderer}\n2:{window}\n{others}"
        ),
        allowed.replacen(&window, &format!("{WINDOW} v0.1.0 ({})", root.display()), 1),
        allowed.replacen(&window, &window.replace("v0.1.0", "v0.0.0"), 1),
        format!("{allowed}\n2:itoa v1.0.18 ({})", root.display()),
        allowed.replacen(&format!("1:{vulkan}\n2:{gui}\n3:{ui}\n2:{ui}\n"), "", 1),
        allowed.replacen(&format!("2:{port}\n"), "", 1),
        allowed.replacen(&format!("2:{port}"), &format!("2:{port}\n2:{port}"), 1),
        allowed.replacen(&format!("2:{port}"), &format!("2:{port}\n3:itoa v1.0.18"), 1),
        allowed.replacen(&format!("3:{port}\n"), "", 1),
        allowed.replacen(&format!("2:{gui}\n3:{ui}\n"), "", 1),
        allowed.replacen(&format!("3:{ui}\n"), "", 1),
        allowed.replacen(&format!("2:{ui}\n"), "", 1),
        allowed.replacen(&ui, &ui.replace("v0.3.0", "v0.1.0"), 1),
        allowed.replacen(&tree_source(KUMIHIMO), &tree_source(STUDIO), 1),
        allowed.replacen(&tree_source(STUDIO), &tree_source(KUMIHIMO), 1),
        format!("{allowed}\n1:{port}"),
        format!("{allowed}\n2:{gui}"),
        format!("{allowed}\n2:{port}"),
        format!("{allowed}\n2:{vulkan}"),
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
    let mut ancestry: Vec<&str> = Vec::new();
    let mut direct = BTreeSet::new();
    let mut surface_children = BTreeSet::new();
    let mut missing = PINNED_PATHS.to_vec();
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

        if ancestry.is_empty() {
            if depth != 0
                || name != env!("CARGO_PKG_NAME")
                || version != env!("CARGO_PKG_VERSION")
                || !matches_local_path(source, root)
            {
                return Err("tree root does not match this gate package".into());
            }
        } else {
            if depth == 0 || depth > ancestry.len() {
                return Err("invalid dependency nesting".into());
            }
            if BANNED.contains(&name) {
                return Err(format!("banned crate in normal dependency closure: {name}"));
            }
            if let Some((_, path)) = LOCAL_PACKAGES.iter().find(|(package, _)| *package == name) {
                if !matches_local_path(source, &root.join(path))
                    || !is_locked_package(name, version, false)
                {
                    return Err(format!("dependency does not match the locked path: {name}"));
                }
                if depth != 1
                    && !(depth == 2
                        && ancestry[1] == SURFACE
                        && matches!(name, RENDERER | WINDOW)
                        && surface_children.insert(name))
                {
                    return Err(format!("unexpected local dependency edge: {name}"));
                }
            } else if matches!(name, PORT | KUMIHIMO_UI | KUMIHIMO_GUI | KUMIHIMO_VULKAN) {
                let mut path = ancestry[1..depth].to_vec();
                path.push(name);
                let index = missing
                    .iter()
                    .position(|(names, _, _)| *names == path.as_slice())
                    .ok_or_else(|| format!("unexpected or duplicate asset path: {path:?}"))?;
                let (_, expected, revision) = missing.swap_remove(index);
                if version != expected
                    || source != Some(tree_source(revision).as_str())
                    || !is_locked_asset(name, version, revision)
                {
                    return Err(format!("wrong pinned dependency: {name}"));
                }
            } else {
                match ancestry[depth - 1] {
                    PORT | KUMIHIMO_UI | KUMIHIMO_GUI => {
                        return Err(format!("unexpected registry child: {name}"));
                    }
                    KUMIHIMO_VULKAN if name != ASH => {
                        return Err(format!("unexpected Vulkan dependency: {name}"));
                    }
                    _ => {}
                }
                if source.is_some() || !is_locked_package(name, version, true) {
                    return Err("dependency does not match a locked registry package".into());
                }
                if depth == 1 && !matches!(name, SERDE_JSON | ASH) {
                    return Err(format!("unexpected direct registry dependency: {name}"));
                }
            }
            if depth == 1 && !direct.insert(name) {
                return Err(format!("duplicate direct dependency: {name}"));
            }
        }
        ancestry.truncate(depth);
        ancestry.push(name);
    }

    if !missing.is_empty() {
        return Err(format!("missing pinned dependencies: {missing:?}"));
    }
    if direct
        != BTreeSet::from([
            RENDERER,
            SURFACE,
            WINDOW,
            SERDE_JSON,
            ASH,
            KUMIHIMO_UI,
            KUMIHIMO_VULKAN,
        ])
        || surface_children != BTreeSet::from([RENDERER, WINDOW])
    {
        return Err("missing direct dependency or canonical surface dependency".into());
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

fn tree_source(revision: &str) -> String {
    format!("({ASSETS}?rev={revision}#{})", &revision[..8])
}

fn is_locked_asset(name: &str, version: &str, revision: &str) -> bool {
    let locked = [
        format!("name = \"{name}\""),
        format!("version = \"{version}\""),
        format!("source = \"git+{ASSETS}?rev={revision}#{revision}\""),
    ];
    LOCKFILE
        .split("[[package]]")
        .skip(1)
        .any(|package| package.trim_start().lines().take(3).eq(&locked))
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
