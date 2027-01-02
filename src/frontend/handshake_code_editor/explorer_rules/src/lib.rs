//! Which files the explorer hides, and which it shows under another file.

use std::collections::{BTreeSet, HashMap, HashSet};

use handshake_code_editor_file_patterns::Patterns;

/// The setting `files.exclude` of VS Code.
#[derive(Debug, Clone, Default)]
pub struct Hidden {
    always: Patterns,
    /// Hidden only while the file with the second name is beside it.
    beside: Vec<(Patterns, String)>,
}

/// The name without its last ending, and that ending.
fn parts(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(at) if at > 0 => (&name[..at], &name[at + 1..]),
        _ => (name, ""),
    }
}

impl Hidden {
    /// Patterns such as `**/*.js`, each with what may follow as `when`: `$(basename).ts`.
    pub fn new<'a>(rules: impl IntoIterator<Item = (&'a str, Option<&'a str>)>) -> Result<Self, String> {
        let (mut always, mut beside) = (Vec::new(), Vec::new());
        for (pattern, when) in rules {
            match when {
                None => always.push(pattern),
                Some(when) => beside.push((Patterns::whole([pattern])?, when.to_owned())),
            }
        }
        Ok(Self { always: Patterns::whole(always)?, beside })
    }

    /// `path` is the path inside the folder, with `/`. `is_beside` says whether a file with this name is in the
    /// same folder.
    pub fn hides(&self, path: &str, is_beside: impl Fn(&str) -> bool) -> bool {
        let name = path.rsplit('/').next().unwrap_or(path);
        self.always.matches(path)
            || self.beside.iter().any(|(pattern, when)| {
                pattern.matches(path) && is_beside(&when.replace("$(basename)", parts(name).0))
            })
    }
}

/// The rules with which VS Code starts (`explorer.fileNesting.patterns`).
pub const STANDARD_NESTING: &[(&str, &str)] = &[
    ("*.ts", "${capture}.js"),
    ("*.js", "${capture}.js.map, ${capture}.min.js, ${capture}.d.ts"),
    ("*.jsx", "${capture}.js"),
    ("*.tsx", "${capture}.ts"),
    ("tsconfig.json", "tsconfig.*.json"),
    ("package.json", "package-lock.json, yarn.lock, pnpm-lock.yaml, bun.lockb, bun.lock"),
];

/// The setting `explorer.fileNesting.patterns` of VS Code.
#[derive(Debug, Clone, Default)]
pub struct Nesting(Vec<(String, Vec<String>)>);

/// A file with the files that are shown under it, as places in the list of names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Nest {
    pub file: usize,
    pub under: Vec<usize>,
}

/// What the one `*` of a pattern stands for in a name; empty without a `*`.
fn capture<'n>(pattern: &str, name: &'n str) -> Option<&'n str> {
    match pattern.split_once('*') {
        None => (pattern == name).then_some(""),
        Some((start, end)) => name.strip_prefix(start)?.strip_suffix(end),
    }
}

impl Nesting {
    /// The pattern of a file, and with commas between them those of the files under it, which may name
    /// `${capture}`, `${basename}`, `${extname}` and `${dirname}`. A pattern can have one `*`.
    pub fn new<'a>(rules: impl IntoIterator<Item = (&'a str, &'a str)>) -> Result<Self, String> {
        let mut nesting = Vec::new();
        for (file, under) in rules {
            let (file, under) = (file.trim(), under.split(',').map(str::trim).filter(|part| !part.is_empty()));
            let under: Vec<&str> = under.collect();
            if let Some(wrong) = under.iter().chain([&file]).find(|pattern| pattern.matches('*').count() > 1) {
                return Err(format!("The pattern \u{201c}{wrong}\u{201d} can have only one *."));
            }
            nesting.push((file.to_owned(), under.into_iter().map(str::to_owned).collect()));
        }
        Ok(Self(nesting))
    }

    /// Puts the files of one folder under each other. `folder` is the name of that folder. A file that fits under
    /// a nested file comes under the one at the top; one that fits under several is under each of them.
    pub fn nest(&self, folder: &str, names: &[impl AsRef<str>]) -> Vec<Nest> {
        // The files that want a name, or a pattern with a `*`, under them.
        let mut by_name: HashMap<String, Vec<usize>> = HashMap::new();
        let mut by_pattern: Vec<(String, usize)> = Vec::new();
        for (index, name) in names.iter().enumerate() {
            let name = name.as_ref();
            let (base, ending) = parts(name);
            for (file, under) in &self.0 {
                let Some(captured) = capture(file, name) else { continue };
                for pattern in under {
                    let wanted = pattern
                        .replace("${capture}", captured)
                        .replace("${basename}", base)
                        .replace("${extname}", ending)
                        .replace("${dirname}", folder);
                    if pattern.contains('*') {
                        by_pattern.push((wanted, index));
                    } else {
                        by_name.entry(wanted).or_default().push(index);
                    }
                }
            }
        }
        let above: Vec<Vec<usize>> = names
            .iter()
            .enumerate()
            .map(|(index, name)| {
                let name = name.as_ref();
                let patterns = by_pattern.iter().filter(|(pattern, _)| capture(pattern, name).is_some());
                let mut above: Vec<usize> = patterns.map(|(_, file)| *file).collect();
                above.extend(by_name.get(name).into_iter().flatten());
                above.retain(|file| *file != index);
                above
            })
            .collect();
        let mut under = vec![BTreeSet::new(); names.len()];
        let mut is_top = vec![false; names.len()];
        for index in 0..names.len() {
            let (mut tops, mut seen, mut open) = (Vec::new(), HashSet::from([index]), vec![index]);
            while let Some(file) = open.pop() {
                if above[file].is_empty() {
                    tops.push(file);
                }
                open.extend(above[file].iter().filter(|above| seen.insert(**above)));
            }
            // Files that only want each other under them stay where they are.
            if tops.is_empty() {
                tops.push(index);
            }
            for top in tops {
                is_top[top] = true;
                if top != index {
                    under[top].insert(index);
                }
            }
        }
        under
            .into_iter()
            .enumerate()
            .filter(|(file, _)| is_top[*file])
            .map(|(file, under)| Nest { file, under: under.into_iter().collect() })
            .collect()
    }
}
