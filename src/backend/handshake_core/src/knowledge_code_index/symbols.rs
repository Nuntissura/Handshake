//! WP-KERNEL-009 MT-098/099/100 Rust/TypeScript/JavaScript symbol extractors.
//!
//! Master Spec anchor: 2.3.13.11 KnowledgeEntity ("a typed symbol ... detected
//! from one or more spans") + KnowledgeSpan ("a byte, text, AST, ... range
//! anchored to a KnowledgeSource ... the minimum citeable evidence unit").
//!
//! These extractors consume the typed AST node stream from
//! [`super::parser::ParsedTree`] (MT-097) and produce [`ExtractedSymbol`]
//! records: pure data, no DB. The orchestrator ([`super::engine`]) turns each
//! symbol into an `ast`-kind span + a `symbol`-kind entity through the storage
//! layer.
//!
//! Symbol kind coverage (per MT contracts):
//! * Rust (MT-098): fn, struct, enum, trait, impl, mod, const/static, type
//!   alias, macro; plus `#[test]`/`#[cfg(test)]` function detection.
//! * TypeScript (MT-099): function, class, interface, type alias, enum, exported
//!   const, React component / hook heuristics, JSX is handled by the TSX grammar.
//! * JavaScript (MT-100): function, class, exported const/function, method.
//!
//! The stable `entity_key` for a code symbol is
//! `{language}:{relative_path}#{symbol_path}` where `symbol_path` is the
//! dotted scope (e.g. `Beta::render` / `MyClass.method`). That key is stable
//! across re-index runs (it never includes byte offsets or run ids), so the
//! entity upsert (MT-053) keeps `entity_id` stable and the deterministic
//! relationship_id derivation (MT-054) can hash it.

use serde::{Deserialize, Serialize};

use super::parser::{AstNode, CodeLanguage, ParsedTree};

/// The kind of a detected code symbol. Maps to a `symbol` KnowledgeEntity with
/// this value carried in `detection_provenance.symbol_kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolKind {
    Function,
    Method,
    Struct,
    Enum,
    Trait,
    Impl,
    Module,
    Constant,
    TypeAlias,
    Macro,
    Class,
    Interface,
    Component,
    Hook,
    Test,
}

impl SymbolKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Function => "function",
            Self::Method => "method",
            Self::Struct => "struct",
            Self::Enum => "enum",
            Self::Trait => "trait",
            Self::Impl => "impl",
            Self::Module => "module",
            Self::Constant => "constant",
            Self::TypeAlias => "type_alias",
            Self::Macro => "macro",
            Self::Class => "class",
            Self::Interface => "interface",
            Self::Component => "component",
            Self::Hook => "hook",
            Self::Test => "test",
        }
    }
}

/// One extracted symbol. Pure data; the engine maps it to span + entity rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedSymbol {
    pub kind: SymbolKind,
    /// Simple identifier, e.g. `render`.
    pub name: String,
    /// Dotted scope path, e.g. `Beta::render` (Rust) or `MyClass.method` (TS).
    pub symbol_path: String,
    /// AST node kind that produced this symbol (provenance), e.g.
    /// `function_item`.
    pub node_kind: String,
    /// Byte range `[start, end)` of the whole symbol definition in source.
    pub start_byte: usize,
    pub end_byte: usize,
    /// 1-based inclusive line range.
    pub start_line: u32,
    pub end_line: u32,
    /// Whether the Tree-sitter subtree for this symbol carried a syntax error.
    pub has_error: bool,
    /// MT-098/099/100 collision discriminator. Distinguishes two symbols that
    /// share the same `symbol_path` but are genuinely distinct entities the
    /// upsert must NOT merge: a trait-impl method vs an inherent method of the
    /// same name (`as Trait`), declaration-merging kinds (interface vs class vs
    /// function `Foo`), and overload/duplicate signatures (an ordinal). `None`
    /// when the `{lang}:{path}#{symbol_path}` key is already unique.
    pub disambiguator: Option<String>,
}

/// The discriminator delimiter in an entity_key. The nav layer strips anything
/// from this char onward before parsing the simple name / path, so the
/// discriminator makes the key unique WITHOUT changing how a symbol is looked up
/// by name or path. Chosen as `~` (not `#`/`:`/`.`/`::`) so it never clashes
/// with a path separator.
pub const KEY_DISCRIMINATOR: char = '~';

impl ExtractedSymbol {
    /// Stable, collision-resistant entity key for this symbol within a file.
    /// Shape: `{lang}:{path}#{symbol_path}` plus, when a discriminator is
    /// present, `~{discriminator}` so two distinct symbols sharing a
    /// `symbol_path` (trait vs inherent method, declaration-merging kinds,
    /// overloads) get DISTINCT keys and never merge in the entity upsert.
    pub fn entity_key(&self, language: CodeLanguage, relative_path: &str) -> String {
        match &self.disambiguator {
            Some(disc) => format!(
                "{}:{}#{}{KEY_DISCRIMINATOR}{}",
                language.as_str(),
                relative_path,
                self.symbol_path,
                disc
            ),
            None => format!(
                "{}:{}#{}",
                language.as_str(),
                relative_path,
                self.symbol_path
            ),
        }
    }
}

/// Assign overload/duplicate discriminators: any two symbols that would produce
/// the SAME base key (same language+path+symbol_path+kind-tag) get an ordinal
/// (`#0`, `#1`, ...) appended to their discriminator in stable document order,
/// so duplicate signatures never collapse to one entity. Symbols already unique
/// keep whatever disambiguator they carry (the kind/trait tag).
fn assign_collision_ordinals(symbols: &mut [ExtractedSymbol]) {
    use std::collections::HashMap;
    // Group indices by their current (symbol_path, disambiguator) identity.
    let mut groups: HashMap<(String, Option<String>), Vec<usize>> = HashMap::new();
    for (i, s) in symbols.iter().enumerate() {
        groups
            .entry((s.symbol_path.clone(), s.disambiguator.clone()))
            .or_default()
            .push(i);
    }
    for indices in groups.values() {
        if indices.len() < 2 {
            continue; // already unique
        }
        // Stable order: by start byte (document order).
        let mut ordered = indices.clone();
        ordered.sort_by_key(|&i| symbols[i].start_byte);
        for (ordinal, &i) in ordered.iter().enumerate() {
            let suffix = format!("dup{ordinal}");
            symbols[i].disambiguator = Some(match symbols[i].disambiguator.take() {
                Some(existing) => format!("{existing}.{suffix}"),
                None => suffix,
            });
        }
    }
}

/// Extract symbols from a parsed tree for the tree's language. Dispatches to
/// the per-language extractor. Deterministic; ordered by start byte.
pub fn extract_symbols(tree: &ParsedTree, source: &str) -> Vec<ExtractedSymbol> {
    let mut symbols = match tree.language {
        CodeLanguage::Rust => extract_rust(tree, source),
        CodeLanguage::TypeScript | CodeLanguage::Tsx => extract_typescript(tree, source),
        CodeLanguage::JavaScript => extract_javascript(tree, source),
    };
    // MT-098/099/100: any remaining same-base-key duplicates (overloads, two
    // impl blocks, repeated declarators) get a stable ordinal so the upsert
    // never silently merges distinct symbols.
    assign_collision_ordinals(&mut symbols);
    symbols.sort_by(|a, b| {
        a.start_byte
            .cmp(&b.start_byte)
            .then(a.symbol_path.cmp(&b.symbol_path))
    });
    symbols
}

// ---------------------------------------------------------------------------
// Shared helpers over the node stream.
// ---------------------------------------------------------------------------

/// The name (`name` field) of a declaration node, falling back to the first
/// `type_identifier`/`identifier` child.
fn decl_name<'a>(tree: &ParsedTree, node: &AstNode, source: &'a str) -> Option<&'a str> {
    if let Some(name) = tree.child_field_text(node.index, "name", source) {
        return Some(name);
    }
    // Fallback: first identifier-ish child.
    tree.children_of(node.index)
        .find(|c| {
            matches!(
                c.kind.as_str(),
                "identifier" | "type_identifier" | "property_identifier"
            )
        })
        .and_then(|c| tree.node_text(c, source))
}

/// Build the dotted scope path of a node by walking parent declaration nodes
/// that contribute a named scope.
fn scope_path(
    tree: &ParsedTree,
    node: &AstNode,
    source: &str,
    name: &str,
    separator: &str,
    scope_kinds: &[&str],
) -> String {
    let mut prefix: Vec<String> = Vec::new();
    let mut current = node.parent;
    while let Some(idx) = current {
        let parent = &tree.nodes[idx];
        if scope_kinds.contains(&parent.kind.as_str()) {
            if let Some(pname) = scope_name_for(tree, parent, source) {
                prefix.push(pname.to_string());
            }
        }
        current = parent.parent;
    }
    prefix.reverse();
    if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{}{separator}{name}", prefix.join(separator))
    }
}

/// The scope-contributing name of a container node (impl target type, struct
/// name, class name, module name).
fn scope_name_for<'a>(tree: &ParsedTree, node: &AstNode, source: &'a str) -> Option<&'a str> {
    match node.kind.as_str() {
        // Rust `impl Foo` / `impl Trait for Foo`: use the `type` field (the
        // implementing type), which is the navigable scope.
        "impl_item" => tree
            .child_field_text(node.index, "type", source)
            .or_else(|| decl_name(tree, node, source)),
        _ => decl_name(tree, node, source),
    }
}

// ---------------------------------------------------------------------------
// MT-098 Rust.
// ---------------------------------------------------------------------------

const RUST_SCOPE_KINDS: &[&str] = &["impl_item", "mod_item", "trait_item"];

fn extract_rust(tree: &ParsedTree, source: &str) -> Vec<ExtractedSymbol> {
    let mut out = Vec::new();
    for node in &tree.nodes {
        let kind = match node.kind.as_str() {
            "function_item" => {
                // Distinguish a #[test] function and methods inside impls.
                if rust_has_test_attribute(tree, node, source) {
                    SymbolKind::Test
                } else if rust_is_in_impl_or_trait(tree, node) {
                    SymbolKind::Method
                } else {
                    SymbolKind::Function
                }
            }
            "struct_item" => SymbolKind::Struct,
            "enum_item" => SymbolKind::Enum,
            "trait_item" => SymbolKind::Trait,
            "impl_item" => SymbolKind::Impl,
            "mod_item" => SymbolKind::Module,
            "const_item" | "static_item" => SymbolKind::Constant,
            "type_item" => SymbolKind::TypeAlias,
            "macro_definition" => SymbolKind::Macro,
            _ => continue,
        };

        let name = match kind {
            SymbolKind::Impl => scope_name_for(tree, node, source).map(|s| s.to_string()),
            _ => decl_name(tree, node, source).map(|s| s.to_string()),
        };
        let Some(name) = name else { continue };
        if name.trim().is_empty() {
            continue;
        }

        // An `impl Type` block names the SAME identifier as its `struct Type`;
        // give the impl a distinct path (`impl Type`) so the two never collide
        // on `entity_key` and merge in the upsert. Methods inside still scope
        // under the bare type (`Type::method`) via `scope_name_for`.
        let path_name = if kind == SymbolKind::Impl {
            format!("impl {name}")
        } else {
            name.clone()
        };
        let symbol_path = scope_path(tree, node, source, &path_name, "::", RUST_SCOPE_KINDS);

        // MT-098 disambiguation:
        // * an impl entity carries its trait so `impl A` (inherent) and
        //   `impl Trait for A` are distinct keys, and `impl T1 for A` !=
        //   `impl T2 for A`.
        // * a METHOD inside a trait-impl carries that trait so an inherent
        //   `A::run` and a trait `A::run` (from `impl Trait for A`) do not merge.
        let disambiguator = match kind {
            SymbolKind::Impl => rust_impl_trait_name(tree, node, source)
                .map(|t| format!("as:{t}"))
                .or(Some("inherent".to_string())),
            SymbolKind::Method => {
                rust_enclosing_impl_trait(tree, node, source).map(|t| format!("as:{t}"))
            }
            _ => None,
        };

        out.push(ExtractedSymbol {
            kind,
            name,
            symbol_path,
            node_kind: node.kind.clone(),
            start_byte: node.start_byte,
            end_byte: node.end_byte,
            start_line: node.start_line,
            end_line: node.end_line,
            has_error: node.has_error,
            disambiguator,
        });
    }
    out
}

/// The trait name of an `impl_item` (the `trait` field), or `None` for an
/// inherent impl. For `impl Foo for Bar` the `trait` field is `Foo`.
fn rust_impl_trait_name<'a>(
    tree: &ParsedTree,
    impl_node: &AstNode,
    source: &'a str,
) -> Option<&'a str> {
    tree.child_field_text(impl_node.index, "trait", source)
}

/// Walk up from a method node to its enclosing `impl_item` and return that
/// impl's trait name, if the impl is a trait impl. `None` for an inherent impl
/// method or a free function.
fn rust_enclosing_impl_trait<'a>(
    tree: &ParsedTree,
    node: &AstNode,
    source: &'a str,
) -> Option<&'a str> {
    let mut current = node.parent;
    while let Some(idx) = current {
        let parent = &tree.nodes[idx];
        if parent.kind == "impl_item" {
            return rust_impl_trait_name(tree, parent, source);
        }
        current = parent.parent;
    }
    None
}

/// True when the function node is preceded by a `#[test]` or
/// `#[tokio::test]`-style attribute, or sits in a `#[cfg(test)]` module.
fn rust_has_test_attribute(tree: &ParsedTree, node: &AstNode, source: &str) -> bool {
    // Attribute items are siblings preceding the function in Tree-sitter Rust.
    let siblings: Vec<&AstNode> = match node.parent {
        Some(p) => tree.children_of(p).collect(),
        None => tree.nodes.iter().filter(|n| n.parent.is_none()).collect(),
    };
    let pos = siblings.iter().position(|n| n.index == node.index);
    if let Some(pos) = pos {
        for prev in siblings[..pos].iter().rev() {
            match prev.kind.as_str() {
                "attribute_item" => {
                    if let Some(text) = tree.node_text(prev, source) {
                        if text.contains("test") {
                            return true;
                        }
                    }
                }
                // Stop scanning once we hit a non-attribute sibling.
                _ => break,
            }
        }
    }
    false
}

fn rust_is_in_impl_or_trait(tree: &ParsedTree, node: &AstNode) -> bool {
    let mut current = node.parent;
    while let Some(idx) = current {
        let parent = &tree.nodes[idx];
        match parent.kind.as_str() {
            "impl_item" | "trait_item" => return true,
            _ => {}
        }
        current = parent.parent;
    }
    false
}

// ---------------------------------------------------------------------------
// MT-099 TypeScript / TSX.
// ---------------------------------------------------------------------------

const TS_SCOPE_KINDS: &[&str] = &["class_declaration", "internal_module", "module"];

fn extract_typescript(tree: &ParsedTree, source: &str) -> Vec<ExtractedSymbol> {
    let mut out = Vec::new();
    for node in &tree.nodes {
        if let Some((name, symbol_path)) = ts_js_test_case_symbol_path(tree, node, source) {
            out.push(ExtractedSymbol {
                kind: SymbolKind::Test,
                name,
                symbol_path,
                node_kind: node.kind.clone(),
                start_byte: node.start_byte,
                end_byte: node.end_byte,
                start_line: node.start_line,
                end_line: node.end_line,
                has_error: node.has_error,
                disambiguator: Some("test".to_string()),
            });
            continue;
        }
        // A node may yield MULTIPLE symbols (a multi-declarator const), so the
        // extractor returns a Vec.
        let symbols: Vec<(SymbolKind, String)> = match node.kind.as_str() {
            "function_declaration" | "generator_function_declaration" => {
                decl_name(tree, node, source)
                    .map(|name| vec![(ts_function_kind(name), name.to_string())])
                    .unwrap_or_default()
            }
            "class_declaration" | "abstract_class_declaration" => decl_name(tree, node, source)
                .map(|n| vec![(SymbolKind::Class, n.to_string())])
                .unwrap_or_default(),
            "interface_declaration" => decl_name(tree, node, source)
                .map(|n| vec![(SymbolKind::Interface, n.to_string())])
                .unwrap_or_default(),
            "type_alias_declaration" => decl_name(tree, node, source)
                .map(|n| vec![(SymbolKind::TypeAlias, n.to_string())])
                .unwrap_or_default(),
            "enum_declaration" => decl_name(tree, node, source)
                .map(|n| vec![(SymbolKind::Enum, n.to_string())])
                .unwrap_or_default(),
            "method_definition" => method_name(tree, node, source)
                .map(|n| vec![(SymbolKind::Method, n.to_string())])
                .unwrap_or_default(),
            "lexical_declaration" | "variable_declaration" => {
                // ALL declarators: `const a = () => {}, b = () => {}` yields BOTH
                // a and b; a non-function `const MAX = 10` yields a Constant.
                ts_const_bindings(tree, node, source)
            }
            _ => Vec::new(),
        };

        for (kind, name) in symbols {
            if name.trim().is_empty() {
                continue;
            }
            let symbol_path = scope_path(tree, node, source, &name, ".", TS_SCOPE_KINDS);
            out.push(ExtractedSymbol {
                kind,
                name,
                symbol_path,
                node_kind: node.kind.clone(),
                start_byte: node.start_byte,
                end_byte: node.end_byte,
                start_line: node.start_line,
                end_line: node.end_line,
                has_error: node.has_error,
                // MT-099: declaration merging - `interface Foo`, `class Foo`,
                // `function Foo`, `namespace Foo` legally coexist and must NOT
                // merge into one entity. The kind tag keeps their keys distinct.
                disambiguator: Some(ts_js_kind_tag(kind).to_string()),
            });
        }
    }
    out
}

/// A short, stable kind tag used as a TS/JS entity-key disambiguator so
/// declaration-merging same-name decls (interface/class/function/namespace) get
/// distinct keys. Methods keep a tag too (harmless; they are class-scoped).
fn ts_js_kind_tag(kind: SymbolKind) -> &'static str {
    match kind {
        SymbolKind::Class => "class",
        SymbolKind::Interface => "interface",
        SymbolKind::Enum => "enum",
        SymbolKind::TypeAlias => "type",
        SymbolKind::Method => "method",
        SymbolKind::Component => "component",
        SymbolKind::Hook => "hook",
        SymbolKind::Constant => "const",
        SymbolKind::Test => "test",
        // Function/Module and any other share the `value` namespace.
        _ => "value",
    }
}

/// React heuristics: PascalCase => Component, `use` prefix => Hook.
fn ts_function_kind(name: &str) -> SymbolKind {
    if is_hook_name(name) {
        SymbolKind::Hook
    } else if is_component_name(name) {
        SymbolKind::Component
    } else {
        SymbolKind::Function
    }
}

fn is_hook_name(name: &str) -> bool {
    name.len() > 3
        && name.starts_with("use")
        && name[3..]
            .chars()
            .next()
            .map(|c| c.is_ascii_uppercase())
            .unwrap_or(false)
}

fn is_component_name(name: &str) -> bool {
    name.chars()
        .next()
        .map(|c| c.is_ascii_uppercase())
        .unwrap_or(false)
}

fn method_name<'a>(tree: &ParsedTree, node: &AstNode, source: &'a str) -> Option<&'a str> {
    tree.child_field_text(node.index, "name", source)
        .or_else(|| {
            tree.children_of(node.index)
                .find(|c| matches!(c.kind.as_str(), "property_identifier" | "identifier"))
                .and_then(|c| tree.node_text(c, source))
        })
}

/// Inspect a `const/let/var X = ...` declaration and return a symbol for EVERY
/// declarator (MT-099/100: `const a = () => {}, b = () => {}` yields BOTH a and
/// b). A function-valued binding becomes a function/component/hook symbol; any
/// other binding becomes a `Constant` so config-like top-level values are
/// navigable too. Document order.
fn ts_const_bindings(tree: &ParsedTree, node: &AstNode, source: &str) -> Vec<(SymbolKind, String)> {
    let mut out = Vec::new();
    for declarator in tree.children_of(node.index) {
        if declarator.kind != "variable_declarator" {
            continue;
        }
        let name = tree
            .child_field_text(declarator.index, "name", source)
            .or_else(|| {
                tree.children_of(declarator.index)
                    .find(|c| c.kind == "identifier")
                    .and_then(|c| tree.node_text(c, source))
            });
        let Some(name) = name else { continue };
        if name.trim().is_empty() {
            continue;
        }
        // Is the value an arrow / function expression?
        let is_fn = tree.children_of(declarator.index).any(|c| {
            matches!(
                c.kind.as_str(),
                "arrow_function" | "function" | "function_expression"
            )
        });
        if is_fn {
            out.push((ts_function_kind(name), name.to_string()));
        } else {
            out.push((SymbolKind::Constant, name.to_string()));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// MT-100 JavaScript.
// ---------------------------------------------------------------------------

const JS_SCOPE_KINDS: &[&str] = &["class_declaration"];

fn extract_javascript(tree: &ParsedTree, source: &str) -> Vec<ExtractedSymbol> {
    let mut out = Vec::new();
    for node in &tree.nodes {
        if let Some((name, symbol_path)) = ts_js_test_case_symbol_path(tree, node, source) {
            out.push(ExtractedSymbol {
                kind: SymbolKind::Test,
                name,
                symbol_path,
                node_kind: node.kind.clone(),
                start_byte: node.start_byte,
                end_byte: node.end_byte,
                start_line: node.start_line,
                end_line: node.end_line,
                has_error: node.has_error,
                disambiguator: Some("test".to_string()),
            });
            continue;
        }
        let symbols: Vec<(SymbolKind, String)> = match node.kind.as_str() {
            "function_declaration" | "generator_function_declaration" => {
                decl_name(tree, node, source)
                    .map(|name| vec![(ts_function_kind(name), name.to_string())])
                    .unwrap_or_default()
            }
            "class_declaration" => decl_name(tree, node, source)
                .map(|n| vec![(SymbolKind::Class, n.to_string())])
                .unwrap_or_default(),
            "method_definition" => method_name(tree, node, source)
                .map(|n| vec![(SymbolKind::Method, n.to_string())])
                .unwrap_or_default(),
            "lexical_declaration" | "variable_declaration" => ts_const_bindings(tree, node, source),
            _ => Vec::new(),
        };
        for (kind, name) in symbols {
            if name.trim().is_empty() {
                continue;
            }
            let symbol_path = scope_path(tree, node, source, &name, ".", JS_SCOPE_KINDS);
            out.push(ExtractedSymbol {
                kind,
                name,
                symbol_path,
                node_kind: node.kind.clone(),
                start_byte: node.start_byte,
                end_byte: node.end_byte,
                start_line: node.start_line,
                end_line: node.end_line,
                has_error: node.has_error,
                // MT-100: a `class Foo` and a `function Foo`/`const Foo` must not
                // merge - the kind tag keeps their keys distinct.
                disambiguator: Some(ts_js_kind_tag(kind).to_string()),
            });
        }
    }
    out
}

fn ts_js_test_case_symbol_path(
    tree: &ParsedTree,
    node: &AstNode,
    source: &str,
) -> Option<(String, String)> {
    if node.kind != "call_expression" {
        return None;
    }
    let runner = ts_js_runner_call(tree, node, source)?;
    if runner.name != "it" && runner.name != "test" {
        return None;
    }
    if matches!(
        runner.modifier,
        Some(TsJsRunnerModifier::Skip | TsJsRunnerModifier::Todo)
    ) {
        return None;
    }
    let case_title = first_direct_call_string_arg(tree, node, source)?;
    let mut suites = Vec::new();
    let mut current = node.parent;
    while let Some(parent_index) = current {
        let parent = &tree.nodes[parent_index];
        if parent.kind == "call_expression" {
            let runner = ts_js_runner_call(tree, parent, source);
            if matches!(
                runner.map(|call| call.modifier),
                Some(Some(TsJsRunnerModifier::Skip | TsJsRunnerModifier::Todo))
            ) {
                return None;
            }
            if runner.map(|call| call.name) == Some("describe") {
                let title = first_direct_call_string_arg(tree, parent, source)?;
                suites.push(title);
            }
        }
        current = parent.parent;
    }
    suites.reverse();

    let mut path = Vec::with_capacity(suites.len() + 2);
    path.push("test".to_string());
    path.extend(suites);
    path.push(case_title.clone());
    Some((case_title, path.join(".")))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TsJsRunnerModifier {
    Only,
    Skip,
    Todo,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TsJsRunnerCall {
    name: &'static str,
    modifier: Option<TsJsRunnerModifier>,
}

fn ts_js_runner_call(tree: &ParsedTree, call: &AstNode, source: &str) -> Option<TsJsRunnerCall> {
    let callee = tree
        .children_of(call.index)
        .find(|c| c.field_name.as_deref() == Some("function"))
        .or_else(|| tree.children_of(call.index).next())?;
    match callee.kind.as_str() {
        "identifier" => runner_name(tree.node_text(callee, source)?).map(|name| TsJsRunnerCall {
            name,
            modifier: None,
        }),
        "member_expression" | "field_expression" => {
            let ids: Vec<&str> = tree
                .children_of(callee.index)
                .filter(|c| {
                    matches!(
                        c.kind.as_str(),
                        "identifier" | "property_identifier" | "field_identifier"
                    )
                })
                .filter_map(|c| tree.node_text(c, source))
                .collect();
            if ids.len() != 2 {
                return None;
            }
            let name = runner_name(ids[0])?;
            let modifier = runner_modifier(ids[1])?;
            Some(TsJsRunnerCall {
                name,
                modifier: Some(modifier),
            })
        }
        _ => None,
    }
}

fn runner_name(value: &str) -> Option<&'static str> {
    match value {
        "describe" => Some("describe"),
        "it" => Some("it"),
        "test" => Some("test"),
        _ => None,
    }
}

fn runner_modifier(value: &str) -> Option<TsJsRunnerModifier> {
    match value {
        "only" => Some(TsJsRunnerModifier::Only),
        "skip" => Some(TsJsRunnerModifier::Skip),
        "todo" => Some(TsJsRunnerModifier::Todo),
        _ => None,
    }
}

fn first_direct_call_string_arg(tree: &ParsedTree, call: &AstNode, source: &str) -> Option<String> {
    let args = tree
        .children_of(call.index)
        .find(|c| c.kind == "arguments")?;
    tree.children_of(args.index)
        .filter(|n| n.start_byte >= args.start_byte && n.end_byte <= args.end_byte)
        .min_by_key(|n| n.start_byte)
        .filter(|n| matches!(n.kind.as_str(), "string" | "template_string"))
        .and_then(|n| tree.node_text(n, source))
        .and_then(normalize_test_title)
}

fn normalize_test_title(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let unquoted = if trimmed.len() >= 2 {
        let first = trimmed.chars().next()?;
        let last = trimmed.chars().last()?;
        if matches!(first, '"' | '\'' | '`') && first == last {
            &trimmed[first.len_utf8()..trimmed.len() - last.len_utf8()]
        } else {
            trimmed
        }
    } else {
        trimmed
    };
    let mut out = String::new();
    let mut pending_space = false;
    for ch in unquoted.chars() {
        if ch.is_alphanumeric() || ch == '_' || ch == '-' {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            out.push(ch);
        } else {
            pending_space = true;
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}
