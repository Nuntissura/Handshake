//! Survey of the author ids the host already uses (AC215-7), run through the published Kumihimo policy port.

use std::collections::BTreeSet;
use std::path::Path;

use author_ids::ComposedIds;
use kumihimo_ui::geom::{Rect, Scale};
use kumihimo_ui::semantic::AuthorIdPolicy;
use kumihimo_ui::text::{BoxText, Text};
use kumihimo_ui::tokens::Theme;
use kumihimo_ui::tree::{BuildError, Interaction, Node, Panel, PolicyBuildError, Role};

struct HostIds;

impl AuthorIdPolicy for HostIds {
    fn valid_author_id(&self, id: &str) -> bool {
        author_ids::validate(id).is_ok()
    }
    fn stable_id(&self, id: &str) -> String {
        author_ids::stable_id(id).to_owned()
    }
    fn node_key(&self, id: &str) -> u64 {
        author_ids::node_key(id)
    }
    fn collision_key(&self, _: &str, stable_id: &str, _: u64) -> String {
        stable_id.to_owned()
    }
}

struct Survey {
    declarations: usize,
    ids: BTreeSet<String>,
}

/// Collects `const *AUTHOR*: &str = "..."` values (prefixes included) and literal `set_author_id("...")`
/// arguments. Ids built at run time are outside a source survey.
fn collect(dir: &Path, survey: &mut Survey) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect(&path, survey);
        } else if path.extension().is_some_and(|e| e == "rs") {
            let source = std::fs::read_to_string(&path).unwrap();
            for (at, _) in source.match_indices("const ") {
                let Some(id) = author_constant(&source[at + "const ".len()..]) else {
                    continue;
                };
                survey.declarations += 1;
                survey.ids.insert(id.to_owned());
            }
            for (at, call) in source.match_indices("set_author_id(\"") {
                let rest = &source[at + call.len()..];
                survey
                    .ids
                    .insert(rest[..rest.find('"').unwrap()].to_owned());
            }
        }
    }
}

fn author_constant(declaration: &str) -> Option<&str> {
    let (name, rest) = declaration.split_once(':')?;
    let is_name = name
        .bytes()
        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
    if !is_name || !name.contains("AUTHOR") {
        return None;
    }
    let rest = rest.trim_start().strip_prefix('&')?;
    let rest = rest.strip_prefix("'static ").unwrap_or(rest);
    let rest = rest.strip_prefix("str")?.trim_start().strip_prefix('=')?;
    let rest = rest.trim_start().strip_prefix('"')?;
    Some(&rest[..rest.find('"')?])
}

fn survey() -> Survey {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../handshake_native/src");
    let mut survey = Survey {
        declarations: 0,
        ids: BTreeSet::new(),
    };
    collect(&root, &mut survey);
    survey
}

fn build(ids: &[&str]) -> Result<Panel, PolicyBuildError> {
    let mut panel = Panel::default();
    panel.update_with_author_ids(
        1,
        &Interaction::default(),
        Rect::xywh(0.0, 0.0, 400.0, 400.0),
        Scale::ONE,
        Theme::Dark,
        &mut Text::new(Box::new(BoxText)),
        &HostIds,
        1,
        |builder| {
            for id in ids {
                builder.leaf(Node::new(*id, Role::Group));
            }
        },
    )?;
    Ok(panel)
}

#[test]
fn every_existing_id_is_accepted_unchanged() {
    let survey = survey();
    let refused_by_default = survey
        .ids
        .iter()
        .filter(|id| !kumihimo_ui::semantic::valid_author_id(id))
        .count();
    println!(
        "AUTHOR_ID_SURVEY declarations={} distinct_ids={} refused_by_kumihimo_default={refused_by_default}",
        survey.declarations,
        survey.ids.len()
    );
    // The 2026-11-30 survey counted 850 declarations. A much smaller count means the scan broke.
    assert!(survey.declarations >= 800, "{}", survey.declarations);
    assert!(refused_by_default > 0);

    let mut composed = ComposedIds::new();
    for id in &survey.ids {
        composed.insert(id).unwrap();
    }

    let ids: Vec<&str> = survey.ids.iter().map(String::as_str).collect();
    let semantic = build(&ids).unwrap().semantic(usize::MAX);
    assert_eq!(semantic.nodes, ids.len());
    for node in &semantic.roots {
        assert_eq!(node.id, node.author_id);
        assert_eq!(
            composed.author_id(node.node_id),
            Some(node.author_id.as_str())
        );
    }
}

#[test]
fn ids_that_differ_only_in_separator_stay_distinct() {
    build(&["command-palette.search", "command-palette-search"]).unwrap();
}

#[test]
fn a_duplicate_is_refused_by_the_ui_layer_too() {
    assert_eq!(
        build(&["pane.close", "pane.close"]).err(),
        Some(PolicyBuildError::Build(BuildError::DuplicateId(
            "pane.close".into()
        )))
    );
}
