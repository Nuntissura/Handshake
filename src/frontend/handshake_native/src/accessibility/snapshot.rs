//! The egui host's view of the MT-215 semantic snapshot port: the snapshot types and their collection live in
//! `semantic_snapshot`, shared with the Vulkan shell. egui's `accesskit` is the same crate the port uses.

pub use semantic_snapshot::*;

#[cfg(test)]
use egui::accesskit;

#[cfg(test)]
mod ui_tree_tests {
    use super::*;

    /// Build a `TreeUpdate` with `root` plus `child_count` direct children of the root, optionally
    /// giving the root extra deeply-nested structure. Each node carries a Button role + Click action so
    /// actions/serialization paths are exercised.
    fn node(role: accesskit::Role) -> accesskit::Node {
        accesskit::Node::new(role)
    }

    /// A small explicit tree: root(Window) -> tabbar(TabList, author "tabbar") -> tab(Tab, author "tab")
    /// and a sibling button(Button, author "btn", Click + bounds). Proves declared-order nesting,
    /// author_id vs synthetic id, actions, bounds, and round-trip — all on a controlled input.
    #[test]
    fn builds_nested_tree_with_actions_bounds_and_ids() {
        let mut update = accesskit::TreeUpdate {
            nodes: Vec::new(),
            tree: Some(accesskit::Tree::new(accesskit::NodeId(1))),
            focus: accesskit::NodeId(1),
        };
        let mut root = node(accesskit::Role::Window);
        root.set_children([accesskit::NodeId(2), accesskit::NodeId(4)]);
        update.nodes.push((accesskit::NodeId(1), root));

        let mut tabbar = node(accesskit::Role::TabList);
        tabbar.set_author_id("tabbar".to_owned());
        tabbar.set_children([accesskit::NodeId(3)]);
        update.nodes.push((accesskit::NodeId(2), tabbar));

        let mut tab = node(accesskit::Role::Tab);
        tab.set_author_id("tab".to_owned());
        tab.set_label("First".to_owned());
        update.nodes.push((accesskit::NodeId(3), tab));

        let mut btn = node(accesskit::Role::Button);
        btn.set_author_id("btn".to_owned());
        btn.add_action(accesskit::Action::Click);
        btn.set_bounds(accesskit::Rect {
            x0: 10.0,
            y0: 20.0,
            x1: 40.0,
            y1: 60.0,
        });
        update.nodes.push((accesskit::NodeId(4), btn));

        let snap = collect_ui_tree_snapshot(&update);
        assert_eq!(snap.widget_count, 4, "root + tabbar + tab + button");
        // Root is anonymous -> synthetic id, not empty.
        assert_eq!(snap.root.id, "node:1");
        assert_eq!(snap.root.author_id, None);
        // Declared order preserved: tabbar first, button second.
        assert_eq!(snap.root.children.len(), 2);
        assert_eq!(snap.root.children[0].author_id.as_deref(), Some("tabbar"));
        assert_eq!(snap.root.children[1].author_id.as_deref(), Some("btn"));
        // Tab is nested under the tabbar.
        let tabbar = &snap.root.children[0];
        assert_eq!(tabbar.children.len(), 1);
        assert_eq!(tabbar.children[0].author_id.as_deref(), Some("tab"));
        assert_eq!(tabbar.children[0].label.as_deref(), Some("First"));
        // Button carries Click and finite bounds.
        let btn = &snap.root.children[1];
        assert!(btn.actions.iter().any(|a| a == "Click"));
        let b = btn.bounds.expect("button has bounds");
        assert_eq!((b.x, b.y, b.w, b.h), (10.0, 20.0, 30.0, 40.0));
        // Round-trips losslessly.
        let restored: UiTreeSnapshot = serde_json::from_str(&snap.to_json()).unwrap();
        assert_eq!(restored, snap);
    }

    /// Non-finite bounds are dropped (so JSON round-trips) rather than serialized as `null` f32.
    #[test]
    fn non_finite_bounds_are_dropped() {
        let mut update = accesskit::TreeUpdate {
            nodes: Vec::new(),
            tree: Some(accesskit::Tree::new(accesskit::NodeId(1))),
            focus: accesskit::NodeId(1),
        };
        let mut root = node(accesskit::Role::Window);
        root.set_bounds(accesskit::Rect {
            x0: f64::NAN,
            y0: 0.0,
            x1: 10.0,
            y1: 10.0,
        });
        update.nodes.push((accesskit::NodeId(1), root));
        let snap = collect_ui_tree_snapshot(&update);
        assert_eq!(snap.root.bounds, None, "NaN bounds dropped");
        // Round-trips (would fail if NaN serialized to null and back to f32).
        let restored: UiTreeSnapshot = serde_json::from_str(&snap.to_json()).unwrap();
        assert_eq!(restored, snap);
    }

    #[test]
    fn secret_input_value_and_generic_mutation_are_redacted() {
        let mut update = accesskit::TreeUpdate {
            nodes: Vec::new(),
            tree: Some(accesskit::Tree::new(accesskit::NodeId(1))),
            focus: accesskit::NodeId(2),
        };
        let mut root = node(accesskit::Role::Window);
        root.set_children([accesskit::NodeId(2)]);
        update.nodes.push((accesskit::NodeId(1), root));

        let canary = "argus-secret-canary-never-project";
        let mut secret = node(accesskit::Role::TextInput);
        secret.set_author_id("settings.cloud.byok.openai.key".to_owned());
        secret.set_value(canary.to_owned());
        secret.add_action(accesskit::Action::SetValue);
        update.nodes.push((accesskit::NodeId(2), secret));

        let snapshot = collect_ui_tree_snapshot(&update);
        let secret = snapshot
            .find_by_author_id("settings.cloud.byok.openai.key")
            .expect("secret input remains inspectable by stable author_id");
        assert_eq!(secret.value, None);
        assert!(!secret.actions.iter().any(|action| action == "SetValue"));
        assert!(!snapshot.to_json().contains(canary));
        assert!(is_sensitive_author_id("settings.cloud.byok.anthropic.key"));
        assert!(!is_sensitive_author_id("settings.cloud.byok.openai.save"));
    }

    #[test]
    fn account_password_keeps_private_set_value_without_projecting_value() {
        let mut root = node(accesskit::Role::Window);
        root.set_children([accesskit::NodeId(2)]);
        let mut password = node(accesskit::Role::PasswordInput);
        password.set_author_id("account.password".to_owned());
        password.set_value("account-password-projection-canary".to_owned());
        password.add_action(accesskit::Action::SetValue);
        let update = accesskit::TreeUpdate {
            nodes: vec![(accesskit::NodeId(1), root), (accesskit::NodeId(2), password)],
            tree: Some(accesskit::Tree::new(accesskit::NodeId(1))),
            focus: accesskit::NodeId(2),
        };
        let snapshot = collect_ui_tree_snapshot(&update);
        let password = snapshot.find_by_author_id("account.password").unwrap();
        assert!(is_sensitive_author_id("account.password"));
        assert!(!is_sensitive_author_id("account.name"));
        assert_eq!(password.value, None);
        assert!(password.actions.iter().any(|action| action == "SetValue"));
        assert!(!snapshot.to_json().contains("account-password-projection-canary"));
    }

    /// The node cap bounds output and appends a single visible overflow marker (no silent truncation,
    /// no stack overflow). A flat root with more than `MAX_SNAPSHOT_NODES` children is truncated.
    #[test]
    fn node_cap_truncates_with_visible_marker() {
        let mut update = accesskit::TreeUpdate {
            nodes: Vec::new(),
            tree: Some(accesskit::Tree::new(accesskit::NodeId(1))),
            focus: accesskit::NodeId(1),
        };
        let total_children = MAX_SNAPSHOT_NODES + 50;
        let mut root = node(accesskit::Role::Window);
        let child_ids: Vec<accesskit::NodeId> = (2..(2 + total_children as u64))
            .map(accesskit::NodeId)
            .collect();
        root.set_children(child_ids.clone());
        update.nodes.push((accesskit::NodeId(1), root));
        for id in &child_ids {
            update.nodes.push((*id, node(accesskit::Role::Button)));
        }

        let snap = collect_ui_tree_snapshot(&update);
        // Total nodes are bounded by the cap + the one synthetic overflow marker.
        assert!(
            snap.widget_count <= MAX_SNAPSHOT_NODES + 1,
            "widget_count {} must be bounded by the cap+marker",
            snap.widget_count
        );
        // Exactly one visible overflow marker was appended.
        let markers = snap
            .iter_nodes()
            .filter(|n| n.id == "snapshot:overflow")
            .count();
        assert_eq!(markers, 1, "one overflow marker appended");
    }

    /// A malformed update whose children form a cycle terminates (cycle guard) and never duplicates a
    /// node. root -> a -> b -> a (cycle back to a).
    #[test]
    fn cyclic_update_terminates_without_duplication() {
        let mut update = accesskit::TreeUpdate {
            nodes: Vec::new(),
            tree: Some(accesskit::Tree::new(accesskit::NodeId(1))),
            focus: accesskit::NodeId(1),
        };
        let mut root = node(accesskit::Role::Window);
        root.set_children([accesskit::NodeId(2)]);
        update.nodes.push((accesskit::NodeId(1), root));
        let mut a = node(accesskit::Role::Group);
        a.set_author_id("a".to_owned());
        a.set_children([accesskit::NodeId(3)]);
        update.nodes.push((accesskit::NodeId(2), a));
        let mut b = node(accesskit::Role::Group);
        b.set_author_id("b".to_owned());
        b.set_children([accesskit::NodeId(2)]); // cycle back to a
        update.nodes.push((accesskit::NodeId(3), b));

        let snap = collect_ui_tree_snapshot(&update);
        // root + a + b, each exactly once (the cycle edge is not re-expanded).
        assert_eq!(snap.widget_count, 3);
        assert_eq!(
            snap.iter_nodes()
                .filter(|n| n.author_id.as_deref() == Some("a"))
                .count(),
            1,
            "node 'a' appears exactly once despite the cycle"
        );
    }

    /// An empty update yields a degenerate but valid, round-trippable snapshot (no panic).
    #[test]
    fn empty_update_yields_valid_snapshot() {
        let update = accesskit::TreeUpdate {
            nodes: Vec::new(),
            tree: None,
            focus: accesskit::NodeId(0),
        };
        let snap = collect_ui_tree_snapshot(&update);
        assert_eq!(snap.widget_count, 1);
        let restored: UiTreeSnapshot = serde_json::from_str(&snap.to_json()).unwrap();
        assert_eq!(restored, snap);
    }
}
