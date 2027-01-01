//! AC213-1: no egui and no wgpu in the gate, and one place that makes a Vulkan instance and a Vulkan device. Read from
//! what cargo resolves for x64 Windows and from the sources of every package it builds in.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;

use serde_json::Value;

use crate::Part;

const FORBIDDEN: [&str; 17] = [
    "egui", "eframe", "egui-winit", "egui-wgpu", "egui_tiles", "epaint", "ecolor", "emath", "egui_kittest", "kumihimo-egui",
    "cabinet-egui", "cabinet-peak-egui", "handshake_context_menu_egui", "wgpu", "wgpu-core", "wgpu-hal", "glow",
];
/// The functions themselves, by name, in any package; and as `ash` has them, in the packages that use `ash`.
const BY_NAME: [&str; 2] = ["vkCreateInstance\"", "vkCreateDevice\""];
const BY_ASH: [&str; 2] = [".create_instance(", ".create_device("];

fn scan(folder: &Path, makes: &[&str], skip: &dyn Fn(&Path) -> bool, found: &mut BTreeSet<String>) {
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            scan(&path, makes, skip, found);
        } else if path.extension().is_some_and(|kind| kind == "rs") && !skip(&path) {
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            for line in text.lines().filter(|line| !line.trim_start().starts_with("//")) {
                if let Some(makes) = makes.iter().find(|makes| line.contains(**makes)) {
                    found.insert(format!("{} {makes}", path.display().to_string().replace('\\', "/")));
                }
            }
        }
    }
}

pub fn parts() -> Vec<Part> {
    let asked = Command::new(env!("CARGO"))
        .args(["metadata", "--format-version", "1", "--locked", "--offline", "--filter-platform", "x86_64-pc-windows-msvc"])
        .args(["--manifest-path", concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml")])
        .output()
        .expect("cargo metadata");
    let all: Value = serde_json::from_slice(&asked.stdout).expect("cargo's answer");
    let list = |value: &Value| value.as_array().cloned().unwrap_or_default();
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let packages: BTreeMap<String, Value> = list(&all["packages"]).into_iter().map(|p| (text(&p["id"]), p)).collect();
    let nodes: BTreeMap<String, Value> = list(&all["resolve"]["nodes"]).into_iter().map(|n| (text(&n["id"]), n)).collect();
    let (mut closure, mut next) = (BTreeSet::new(), vec![text(&all["resolve"]["root"])]);
    while let Some(id) = next.pop() {
        if closure.insert(id.clone()) {
            for dep in list(&nodes[&id]["deps"]) {
                if list(&dep["dep_kinds"]).iter().any(|kind| kind["kind"].is_null()) {
                    next.push(text(&dep["pkg"]));
                }
            }
        }
    }
    let names: BTreeSet<String> = closure.iter().map(|id| text(&packages[id]["name"])).collect();
    let bad: Vec<&str> = FORBIDDEN.into_iter().filter(|name| names.contains(*name)).collect();
    let real = names.contains("handshake-vulkan-renderer") && names.contains("kumihimo-vulkan");
    let mut found = BTreeSet::new();
    for id in &closure {
        let (package, name) = (&packages[id], text(&packages[id]["name"]));
        // `ash` declares every Vulkan function and calls none.
        if name == "ash" {
            continue;
        }
        let manifest = text(&package["manifest_path"]);
        let own = name == "kumihimo-vulkan" && !list(&nodes[id]["features"]).iter().any(|f| f == "owner");
        let skip = |path: &Path| own && path.ends_with("src/owner.rs");
        let uses_ash = list(&nodes[id]["deps"]).iter().any(|dep| dep["name"] == "ash");
        let makes: Vec<&str> = BY_NAME.into_iter().chain(BY_ASH.into_iter().filter(|_| uses_ash)).collect();
        scan(&Path::new(&manifest).with_file_name("src"), &makes, &skip, &mut found);
    }
    let owner = |line: &String| line.contains("handshake_native/vulkan-renderer/src/vulkan/open.rs");
    let one = found.len() == 2 && found.iter().all(owner);
    vec![
        Part(1, real && bad.is_empty(), "no egui and no wgpu".into(), format!("{} packages, forbidden: {bad:?}", names.len())),
        Part(1, one, "only the owner makes an instance and a device".into(), format!("{found:?}")),
    ]
}
