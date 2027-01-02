//! Derived data of a note: block tree, links, tags, properties, block ids, tasks, callouts.
//! Everything here is computed from the exact text and can be thrown away and rebuilt.
//! Each top-level block is a `Seg` whose offsets are relative to its own start, so an edit
//! elsewhere never touches it. `Derived::edit` reparses only the changed window.
use pulldown_cmark::{BrokenLink, CodeBlockKind, CowStr, Event, LinkType, Options, Parser, Tag};
use serde::Serialize;
use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum K { Front, Para, Heading(u8), Quote, Callout, Code, Html, List(bool), Item, Foot, Table, THead, TRow, TCell, Rule }

#[derive(Serialize, Clone, Debug, PartialEq, Eq, Hash)]
pub struct Node { pub k: K, pub depth: u8, pub start: u32, pub end: u32 }

#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum I { Wiki, Embed, MdLink, MdImage, Url, Tag, BlockId, FootRef, FootDef, InlineFoot, Task, Callout, Prop, BadProps, Comment, Highlight, Math,
    /// Marks in the text, each with its signs; they may lie inside each other.
    Strong, Emphasis, Strike, Code, InlineHtml,
    /// The backslash before an escaped character.
    Escape,
    /// The language after the fence of a code block; `a` is the language.
    CodeInfo }

#[derive(Serialize, Clone, Debug, PartialEq, Eq, Hash)]
pub struct Item { pub k: I, pub start: u32, pub end: u32, pub a: String, pub b: String }

#[derive(Serialize, Clone, Debug, PartialEq, Eq, Hash)]
pub struct Seg { pub len: u32, pub nodes: Arc<Vec<Node>>, pub items: Arc<Vec<Item>>, pub defs: Arc<Vec<(String, String)>>, pub cin: bool, pub cout: bool,
    /// Lies completely inside a %% comment that began earlier; `items` stay as they are and do not count.
    pub hidden: bool }
impl Seg { pub fn items(&self) -> &[Item] { if self.hidden { &[] } else { &self.items } } }

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Derived { pub segs: Vec<Arc<Seg>>, pub defs: HashMap<String, String>, pub len: usize }

#[derive(Debug, Clone, Copy, Default)]
pub struct EditStat { pub parsed: usize, pub full: bool, pub first: usize, pub removed: usize, pub added: usize }

fn opts() -> Options {
    Options::ENABLE_TABLES | Options::ENABLE_FOOTNOTES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS | Options::ENABLE_MATH
}
fn norm(l: &str) -> String { l.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase() }

/// Length of the properties block at the start of the note (0 when there is none).
pub fn front_len(t: &str) -> usize {
    let b = t.strip_prefix('\u{feff}').unwrap_or(t);
    let bom = t.len() - b.len();
    let first = b.split_inclusive('\n').next().unwrap_or("");
    if !first.ends_with('\n') || first.trim_end() != "---" { return 0; }
    let mut at = bom + first.len();
    for l in b[first.len()..].split_inclusive('\n') {
        at += l.len();
        if l.trim_end() == "---" { return at; }
    }
    0
}

/// Parses `text[w]`. `w.start` must be a top-level block boundary. Returns segments covering the window.
fn parse_window(text: &str, w: Range<usize>, global: &HashMap<String, String>, mut comment: bool) -> Vec<Seg> {
    let mut out = Vec::new();
    let mut base = w.start;
    if base == 0 {
        let f = front_len(text);
        if f > 0 && f <= w.end { out.push(front_seg(&text[..f], comment)); base = f; }
        else if text.starts_with('\u{feff}') { base = 3; } // a byte order mark is no text; it stays in the first segment
    }
    let bom = if w.start == 0 && base == 3 && out.is_empty() { 3u32 } else { 0 };
    let src = &text[base..w.end];
    if src.is_empty() { if bom > 0 { out.push(Seg { len: bom, nodes: Default::default(), items: Default::default(), defs: Default::default(), cin: comment, cout: comment, hidden: false }); } return out; }
    let bytes = src.as_bytes();
    let cb = |l: BrokenLink| -> Option<(CowStr, CowStr)> {
        if global.is_empty() { return None; }
        global.get(&norm(&l.reference)).map(|u| (CowStr::from(u.clone()), CowStr::from("")))
    };
    let parser = Parser::new_with_broken_link_callback(src, opts(), Some(cb));
    let mut defs: Vec<(usize, String, String)> = parser.reference_definitions().iter()
        .map(|(l, d)| (d.span.start, norm(l), d.dest.to_string())).collect();
    defs.sort();
    let mut starts: Vec<usize> = Vec::new();
    let mut nodes: Vec<(usize, Node)> = Vec::new(); // (top-level block, node)
    let mut items: Vec<Item> = Vec::new();
    let mut opaque: Vec<Range<usize>> = Vec::new();
    let mut depth = 0usize;
    let mut bdepth = 0u8;
    for (ev, r) in parser.into_offset_iter() {
        if depth == 0 && !matches!(ev, Event::End(_)) {
            let ls = bytes[..r.start].iter().rposition(|&b| b == b'\n' || b == b'\r').map_or(0, |p| p + 1);
            starts.push(ls);
        }
        // pulldown-cmark places padded cells of a short table row after the table; keep them with their block
        let owner = starts.len() - 1;
        let mut node = |k: K, d: u8, r: &Range<usize>| nodes.push((owner, Node { k, depth: d, start: r.start as u32, end: r.end as u32 }));
        match ev {
            Event::Start(tag) => {
                depth += 1;
                let k = match &tag {
                    Tag::Paragraph => Some(K::Para),
                    Tag::Heading { level, .. } => Some(K::Heading(*level as u8)),
                    Tag::BlockQuote(_) => {
                        let rest = src[r.start..r.end].trim_start_matches([' ', '>']);
                        match callout(rest) {
                            Some((ty, title)) => { items.push(Item { k: I::Callout, start: r.start as u32, end: r.end as u32, a: ty, b: title }); Some(K::Callout) }
                            None => Some(K::Quote),
                        }
                    }
                    Tag::CodeBlock(kind) => {
                        if let CodeBlockKind::Fenced(_) = kind {
                            let line = src[r.start..r.end].lines().next().unwrap_or("");
                            let info = line.trim_start_matches(['`', '~']).trim_start_matches([' ', '\t']);
                            let word = info.split([' ', '\t']).next().unwrap_or("");
                            if !word.is_empty() { let at = (r.start + line.len() - info.len()) as u32; items.push(Item { k: I::CodeInfo, start: at, end: at + word.len() as u32, a: word.into(), b: String::new() }); }
                        }
                        opaque.push(r.clone()); Some(K::Code)
                    }
                    Tag::Strong | Tag::Emphasis | Tag::Strikethrough => {
                        let k = match tag { Tag::Strong => I::Strong, Tag::Emphasis => I::Emphasis, _ => I::Strike };
                        items.push(Item { k, start: r.start as u32, end: r.end as u32, a: String::new(), b: String::new() });
                        None
                    }
                    Tag::HtmlBlock => { opaque.push(r.clone()); Some(K::Html) }
                    Tag::List(n) => Some(K::List(n.is_some())),
                    Tag::Item => {
                        if let Some(c) = task(&src[r.start..r.end]) { items.push(Item { k: I::Task, start: r.start as u32, end: r.end as u32, a: c.to_string(), b: String::new() }); }
                        Some(K::Item)
                    }
                    Tag::FootnoteDefinition(l) => { items.push(Item { k: I::FootDef, start: r.start as u32, end: r.end as u32, a: l.to_string(), b: String::new() }); Some(K::Foot) }
                    Tag::Table(_) => Some(K::Table),
                    Tag::TableHead => Some(K::THead),
                    Tag::TableRow => Some(K::TRow),
                    Tag::TableCell => Some(K::TCell),
                    Tag::Link { link_type, dest_url, .. } | Tag::Image { link_type, dest_url, .. } => {
                        let k = if matches!(tag, Tag::Image { .. }) { I::MdImage } else if matches!(link_type, LinkType::Autolink | LinkType::Email) { I::Url } else { I::MdLink };
                        items.push(Item { k, start: r.start as u32, end: r.end as u32, a: dest_url.to_string(), b: String::new() });
                        None
                    }
                    _ => None,
                };
                if let Some(k) = k { node(k, bdepth, &r); bdepth += 1; }
            }
            Event::End(t) => {
                depth -= 1;
                use pulldown_cmark::TagEnd as T;
                if !matches!(t, T::Emphasis | T::Strong | T::Strikethrough | T::Link | T::Image | T::Superscript | T::Subscript) { bdepth = bdepth.saturating_sub(1); }
            }
            Event::Rule => node(K::Rule, bdepth, &r),
            Event::Code(_) | Event::InlineHtml(_) => {
                let k = if matches!(ev, Event::Code(_)) { I::Code } else { I::InlineHtml };
                items.push(Item { k, start: r.start as u32, end: r.end as u32, a: String::new(), b: String::new() }); opaque.push(r)
            }
            Event::InlineMath(_) | Event::DisplayMath(_) => { items.push(Item { k: I::Math, start: r.start as u32, end: r.end as u32, a: String::new(), b: String::new() }); opaque.push(r) }
            _ => {}
        }
    }
    if starts.is_empty() { starts.push(0); }
    starts[0] = 0;
    debug_assert!(starts.windows(2).all(|w| w[0] < w[1]));
    opaque.sort_by_key(|r| r.start);
    // Split everything over the segments.
    let (mut ni, mut ii, mut di, mut oi) = (0, 0, 0, 0);
    items.sort_by_key(|i| i.start);
    for (s, &st) in starts.iter().enumerate() {
        let en = starts.get(s + 1).copied().unwrap_or(src.len());
        let (mut snodes, mut sdefs) = (Vec::<Node>::new(), Vec::new());
        let hidden_all = comment && !src[st..en].contains("%%");
        while ni < nodes.len() && nodes[ni].0 <= s {
            let mut n = nodes[ni].1.clone();
            n.start = n.start.min(en as u32); n.end = n.end.max(n.start);
            if matches!(n.k, K::List(_) | K::Item) { while n.start < n.end && matches!(src.as_bytes()[n.start as usize], b' ' | b'\t' | b'\n' | b'\r') { n.start += 1; } } // a nested one is reported from the line end before it
            n.start -= st as u32;
            n.end = (trim_end(src, st + n.start as usize, (n.end as usize).min(en)) - st) as u32;
            snodes.push(n); ni += 1;
        }
        // a list may be reported as running into link definitions behind it, depending on what follows
        for x in 0..snodes.len() {
            if matches!(snodes[x].k, K::List(_)) { let d = snodes[x].depth; if let Some(e) = snodes[x + 1..].iter().take_while(|n| n.depth > d).map(|n| n.end).max() { snodes[x].end = e; } }
        }
        let mut md = Vec::new();
        while ii < items.len() && (items[ii].start as usize) < en {
            let mut i = items[ii].clone();
            i.start -= st as u32;
            i.end = (trim_end(src, st + i.start as usize, (i.end as usize).min(en)) - st) as u32;
            md.push(i); ii += 1;
        }
        while di < defs.len() && defs[di].0 < en { sdefs.push((defs[di].1.clone(), defs[di].2.clone())); di += 1; }
        let o0 = oi;
        while oi < opaque.len() && opaque[oi].start < en { oi += 1; }
        let op: Vec<Range<usize>> = opaque[o0..oi].iter().map(|r| r.start - st..r.end.min(en) - st).collect();
        let (mut scanned, hidden, cout) = scan(&src[st..en], &op, comment && !hidden_all);
        block_ids(&src[st..en], &snodes, &op, &mut scanned);
        scanned.extend(md);
        if !hidden.is_empty() {
            scanned.retain(|i| i.k == I::Comment || !hidden.iter().any(|h| h.start <= i.start as usize && (i.start as usize) < h.end));
        }
        scanned.sort_by(|a, b| (a.start, a.end, a.k as u8).cmp(&(b.start, b.end, b.k as u8)));
        let cout = if hidden_all { true } else { cout };
        let mut len = (en - st) as u32;
        if s == 0 && bom > 0 {
            len += bom;
            for n in &mut snodes { n.start += bom; n.end += bom; }
            for i in &mut scanned { i.start += bom; i.end += bom; }
        }
        out.push(Seg { len, nodes: Arc::new(snodes), items: Arc::new(scanned), defs: Arc::new(sdefs), cin: comment, cout, hidden: hidden_all });
        comment = cout;
    }
    out
}

fn trim_end(s: &str, a: usize, b: usize) -> usize {
    let by = s.as_bytes();
    let mut e = b;
    while e > a && matches!(by[e - 1], b' ' | b'\n' | b'\r' | b'\t') { e -= 1; }
    e
}
fn callout(s: &str) -> Option<(String, String)> {
    let s = s.strip_prefix("[!")?;
    let line = s.lines().next()?;
    let e = line.find(']')?;
    if e == 0 { return None; }
    Some((line[..e].to_lowercase(), line[e + 1..].trim_start_matches(['+', '-']).trim().to_string()))
}
fn task(s: &str) -> Option<char> {
    let t = s.trim_start_matches([' ', '\t', '\n', '\r', '>']).trim_start_matches(|c: char| c.is_ascii_digit());
    let t = t.strip_prefix(['-', '*', '+', '.', ')'])?.trim_start_matches([' ', '\t']);
    let mut c = t.strip_prefix('[')?.chars();
    let x = c.next()?;
    (x != '\n' && c.next()? == ']' && matches!(c.next(), Some(' ' | '\t'))).then_some(x)
}
fn tag_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '-' | '/')
        || (!c.is_ascii() && !c.is_whitespace() && !('\u{2000}'..='\u{206f}').contains(&c) && !('\u{3000}'..='\u{303f}').contains(&c) && !('\u{ff00}'..='\u{ff0f}').contains(&c) && c != '\u{feff}' && c != '\u{a0}')
}

/// Our scanner for what pulldown-cmark does not know: wikilinks, embeds, tags, `%%` comments,
/// highlights and footnote references. Code, HTML and maths are skipped.
fn scan(s: &str, opaque: &[Range<usize>], mut comment: bool) -> (Vec<Item>, Vec<Range<usize>>, bool) {
    let b = s.as_bytes();
    let (mut items, mut hidden) = (Vec::new(), Vec::new());
    let mut c0 = 0usize;
    let mut hl: Option<usize> = None;
    let (mut i, mut o) = (0usize, 0usize);
    let it = |k, a: usize, e: usize, x: &str, y: &str| Item { k, start: a as u32, end: e as u32, a: x.into(), b: y.into() };
    while i < b.len() {
        while o < opaque.len() && opaque[o].end <= i { o += 1; }
        if o < opaque.len() && opaque[o].start <= i { i = opaque[o].end; continue; }
        match b[i] {
            b'\\' => {
                if !comment && b.get(i + 1).is_some_and(u8::is_ascii_punctuation) { items.push(it(I::Escape, i, i + 1, "", "")); }
                i += 2; continue;
            }
            b'\n' => { if b.get(i + 1).map_or(true, |c| *c == b'\n' || *c == b'\r') { hl = None; } }
            b'%' if b.get(i + 1) == Some(&b'%') => {
                if comment { hidden.push(c0..i + 2); items.push(it(I::Comment, c0, i + 2, "", "")); } else { c0 = i; }
                comment = !comment; i += 2; continue;
            }
            _ if comment => {}
            b'[' if b.get(i + 1) == Some(&b'[') => {
                let eol = b[i..].iter().position(|&c| c == b'\n').map_or(b.len(), |p| i + p);
                if let Some(e) = s[i + 2..eol].find("]]") {
                    let inner = &s[i + 2..i + 2 + e];
                    if !inner.trim().is_empty() && !inner.contains("[[") {
                        let (t, alias) = match inner.find('|') { Some(p) => (inner[..p].trim_end_matches('\\'), &inner[p + 1..]), None => (inner, "") };
                        let emb = i > 0 && b[i - 1] == b'!';
                        items.push(it(if emb { I::Embed } else { I::Wiki }, i - emb as usize, i + 4 + e, t.trim(), alias));
                        i += 4 + e; continue;
                    }
                }
            }
            b'^' if b.get(i + 1) == Some(&b'[') => { // the text in it is scanned too, it may hold links
                let eol = b[i..].iter().position(|&c| c == b'\n').map_or(b.len(), |p| i + p);
                let (mut d, mut e) = (0, 0);
                for (k, c) in b[i + 1..eol].iter().enumerate() { match c { b'[' => d += 1, b']' => { d -= 1; if d == 0 { e = k; break; } } _ => {} } }
                if e > 1 { items.push(it(I::InlineFoot, i, i + 2 + e, &s[i + 2..i + 1 + e], "")); i += 2; continue; }
            }
            b'[' if b.get(i + 1) == Some(&b'^') => {
                let eol = b[i..].iter().position(|&c| c == b'\n').map_or(b.len(), |p| i + p);
                if let Some(e) = s[i + 2..eol].find(']') {
                    let l = &s[i + 2..i + 2 + e];
                    if e > 0 && !l.contains([' ', '\t', '[']) && b.get(i + 3 + e) != Some(&b':') { items.push(it(I::FootRef, i, i + 3 + e, l, "")); i += 3 + e; continue; }
                }
            }
            b'#' if i == 0 || s[..i].chars().next_back().map_or(true, |c| c.is_whitespace() || c == '>') => {
                let e = s[i + 1..].char_indices().find(|(_, c)| !tag_char(*c)).map_or(s.len(), |(p, _)| i + 1 + p);
                let t = &s[i + 1..e];
                if t.chars().any(|c| !c.is_ascii_digit() && c != '/' ) { items.push(it(I::Tag, i, e, t, "")); i = e; continue; }
            }
            b'=' if b.get(i + 1) == Some(&b'=') => {
                match hl.take() { Some(a) if i > a + 2 => items.push(it(I::Highlight, a, i + 2, "", "")), _ => hl = Some(i) }
                i += 2; continue;
            }
            _ => {}
        }
        i += 1;
    }
    if comment { hidden.push(c0..s.len()); }
    (items, hidden, comment)
}

/// `^id` at the end of a paragraph, heading or list item, or alone on a line after a block.
fn block_ids(s: &str, nodes: &[Node], opaque: &[Range<usize>], out: &mut Vec<Item>) {
    let mut last = u32::MAX;
    for (ix, n) in nodes.iter().enumerate() {
        if !matches!(n.k, K::Para | K::Heading(_) | K::Item) { continue; }
        let mut e = n.end as usize;
        if n.k == K::Item { if let Some(c) = nodes[ix + 1..].iter().take_while(|c| c.depth > n.depth).find(|c| !matches!(c.k, K::Para)) { e = e.min(c.start as usize); } }
        let t = s[n.start as usize..e].trim_end_matches([' ', '\n', '\r', '\t', '>']);
        let p = match t.rfind('^') { Some(p) => p, None => continue };
        let id = &t[p + 1..];
        if id.is_empty() || !id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-') { continue; }
        if p > 0 && !t[..p].ends_with([' ', '\n', '\r', '\t']) { continue; }
        let at = n.start + p as u32;
        if at == last || opaque.iter().any(|o| o.contains(&(at as usize))) { continue; }
        last = at;
        out.push(Item { k: I::BlockId, start: at, end: at + 1 + id.len() as u32, a: id.into(), b: String::new() });
    }
}

fn front_seg(s: &str, comment: bool) -> Seg {
    let end = s.len() as u32;
    let (mut items, mut from) = (Vec::new(), 0usize);
    let body: String = s.trim_start_matches('\u{feff}').lines().skip(1).collect::<Vec<_>>().split_last().map(|(_, r)| r.join("\n")).unwrap_or_default();
    match yaml_rust2::YamlLoader::load_from_str(&body) {
        Ok(d) => match d.first() {
            Some(yaml_rust2::Yaml::Hash(h)) => for (k, v) in h {
                front_links(s, v, &mut from, &mut items);
                items.push(Item { k: I::Prop, start: 0, end, a: yj(k).as_str().map(str::to_string).unwrap_or_else(|| yj(k).to_string()), b: yj(v).to_string() });
            },
            None | Some(yaml_rust2::Yaml::Null) => {}
            _ => items.push(Item { k: I::BadProps, start: 0, end, a: String::new(), b: String::new() }),
        },
        Err(_) => items.push(Item { k: I::BadProps, start: 0, end, a: String::new(), b: String::new() }),
    }
    items.sort_by(|a, b| (a.start, a.end, a.k as u8).cmp(&(b.start, b.end, b.k as u8)));
    Seg { len: end, nodes: Arc::new(vec![Node { k: K::Front, depth: 0, start: 0, end }]), items: Arc::new(items), defs: Default::default(), cin: comment, cout: comment, hidden: false }
}
/// Links in the text values of properties (they need quotes there, otherwise YAML reads a list), with their place.
fn front_links(s: &str, v: &yaml_rust2::Yaml, from: &mut usize, out: &mut Vec<Item>) {
    match v {
        yaml_rust2::Yaml::Array(a) => for v in a { front_links(s, v, from, out); },
        yaml_rust2::Yaml::String(x) => {
            let mut r = x.as_str();
            while let Some(a) = r.find("[[") { let Some(e) = r[a..].find("]]") else { break }; let whole = &r[a..a + e + 2]; r = &r[a + e + 2..];
                let Some(p) = s[*from..].find(whole) else { continue }; let p = *from + p; *from = p + whole.len();
                let inner = &whole[2..whole.len() - 2]; if inner.trim().is_empty() { continue; }
                let (t, alias) = inner.split_once('|').unwrap_or((inner, ""));
                out.push(Item { k: I::Wiki, start: p as u32, end: (p + whole.len()) as u32, a: t.trim().into(), b: alias.into() }); }
        }
        _ => {}
    }
}
fn yj(y: &yaml_rust2::Yaml) -> serde_json::Value {
    use yaml_rust2::Yaml::*;
    match y {
        Real(s) | String(s) => s.clone().into(), Integer(i) => (*i).into(), Boolean(b) => (*b).into(),
        Array(a) => a.iter().map(yj).collect::<Vec<_>>().into(),
        Hash(h) => serde_json::Value::Object(h.iter().map(|(k, v)| (yj(k).to_string(), yj(v))).collect()),
        _ => serde_json::Value::Null,
    }
}

impl Derived {
    pub fn full(text: &str) -> Self {
        let segs: Vec<Arc<Seg>> = parse_window(text, 0..text.len(), &HashMap::new(), false).into_iter().map(Arc::new).collect();
        let mut d = Derived { segs, defs: HashMap::new(), len: text.len() };
        for s in &d.segs { for (l, u) in s.defs.iter() { d.defs.entry(l.clone()).or_insert_with(|| u.clone()); } }
        d
    }
    /// `text` is the text AFTER replacing `del` bytes at `pos` by `ins` bytes.
    pub fn edit(&mut self, text: &str, pos: usize, del: usize, ins: usize) -> EditStat {
        let old_len = self.len;
        debug_assert_eq!(old_len - del + ins, text.len());
        let full = |me: &mut Self, parsed: usize| { let n = me.segs.len(); *me = Derived::full(text); EditStat { parsed: parsed + text.len(), full: true, first: 0, removed: n, added: me.segs.len() } };
        if self.segs.is_empty() || text.is_empty() { return full(self, 0); }
        let was = if self.segs[0].nodes.first().is_some_and(|n| n.k == K::Front) { self.segs[0].len as usize } else { 0 };
        let expect = if was == 0 { 0 } else if pos < was { (was + ins).saturating_sub(del) } else { was };
        if front_len(text) != expect { return full(self, 0); } // the closing --- moved, came or went, maybe far below
        // segment holding `pos`, and the one holding the end of the deleted range (old coordinates)
        let (mut i, mut at) = (0usize, 0usize);
        let mut back = [0usize; 2];
        while i + 1 < self.segs.len() && at + (self.segs[i].len as usize) < pos + 1 { back = [back[1], at]; at += self.segs[i].len as usize; i += 1; }
        let s_idx = i.saturating_sub(2);
        let s_off = match i - s_idx { 2 => back[0], 1 => back[1], _ => at };
        // a properties block may appear, grow or vanish through an edit near the top
        let (s_idx, s_off) = if s_idx <= 1 { (0, 0) } else { (s_idx, s_off) };
        let (mut j, mut jend) = (i, at + self.segs[i].len as usize);
        while j + 1 < self.segs.len() && jend < pos + del + 1 { j += 1; jend += self.segs[j].len as usize; }
        let new_edit_end = pos + ins;
        let mut want = 2usize;
        let mut parsed = 0;
        loop {
            let (mut k, mut kend) = (j, jend);
            let mut extra = 0;
            while k + 1 < self.segs.len() && (extra < want || kend - jend < want * 64) { k += 1; kend += self.segs[k].len as usize; extra += 1; }
            let eof = k + 1 == self.segs.len();
            let wend = if eof { text.len() } else { kend - del + ins };
            parsed += wend - s_off;
            let new = parse_window(text, s_off..wend, &self.defs, self.segs[s_idx].cin);
            // where do the new boundaries meet the old ones again?
            let (mut cut, mut old_cut) = (None, self.segs.len());
            if !eof {
                let mut p = s_off; let (mut oi, mut op) = (j + 1, jend);
                for (ni, seg) in new.iter().enumerate() {
                    if ni + 1 == new.len() { break; } // the last one may continue after the window
                    if p > new_edit_end && ni > 0 {
                        while oi <= k && op - del + ins < p { op += self.segs[oi].len as usize; oi += 1; }
                        if oi <= k && op - del + ins == p { cut = Some(ni); old_cut = oi; break; }
                    }
                    p += seg.len as usize;
                }
                if cut.is_none() {
                    want *= 8;
                    if want > 4000 { return full(self, parsed); }
                    continue;
                }
            }
            let take = cut.unwrap_or(new.len());
            let defs_new = new[..take].iter().flat_map(|s| s.defs.iter());
            let defs_old = self.segs[s_idx..old_cut].iter().flat_map(|s| s.defs.iter());
            if !defs_new.eq(defs_old) { return full(self, parsed); }
            let mut add: Vec<Arc<Seg>> = new.into_iter().take(take).map(Arc::new).collect();
            // unchanged segments keep their allocation, so a caller can diff by pointer
            for (a, o) in add.iter_mut().zip(&self.segs[s_idx..old_cut]) { if **a == **o { *a = o.clone(); } else { break; } }
            let mut cout = add.last().map_or(self.segs[s_idx].cin, |s| s.cout);
            let (added, removed) = (add.len(), old_cut - s_idx);
            self.segs.splice(s_idx..old_cut, add);
            self.len = text.len();
            // an opened or closed %% comment changes what follows until both sides agree again
            let mut x = s_idx + added;
            if x < self.segs.len() && self.segs[x].cin != cout {
                let mut off: usize = self.segs[..x].iter().map(|s| s.len as usize).sum();
                while x < self.segs.len() && self.segs[x].cin != cout {
                    let l = self.segs[x].len as usize;
                    if !text[off..off + l].contains("%%") { let n = Arc::make_mut(&mut self.segs[x]); (n.cin, n.cout, n.hidden) = (cout, cout, cout); off += l; x += 1; continue; }
                    let mut r = parse_window(text, off..off + l, &self.defs, cout);
                    parsed += l;
                    if r.len() != 1 || r[0].len as usize != l { return full(self, parsed); }
                    cout = r[0].cout;
                    self.segs[x] = Arc::new(r.pop().unwrap());
                    off += l; x += 1;
                }
                let n = x - s_idx;
                return EditStat { parsed, full: false, first: s_idx, removed: n - added + removed, added: n };
            }
            return EditStat { parsed, full: false, first: s_idx, removed, added };
        }
    }
    pub fn count(&self, k: I) -> usize { self.segs.iter().flat_map(|s| s.items()).filter(|i| i.k == k).count() }
    pub fn of(&self, k: I) -> Vec<&Item> { self.segs.iter().flat_map(|s| s.items()).filter(|i| i.k == k).collect() }
}
