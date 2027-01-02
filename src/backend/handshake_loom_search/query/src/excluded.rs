use crate::term::{Kind, Term};

/// The list of excluded notes: folders and notes by path, or patterns between slashes. It is the same for search, graph
/// and suggestions.
#[derive(Clone, Debug, Default)]
pub struct Excluded {
    paths: Vec<String>,
    patterns: Vec<Term>,
}

impl Excluded {
    /// # Errors
    ///
    /// What the person is told: a pattern that cannot be read. A list with such a pattern must not count as empty.
    pub fn read<S: AsRef<str>>(list: impl IntoIterator<Item = S>) -> Result<Self, String> {
        let mut all = Self::default();
        for one in list {
            let one = one.as_ref().trim();
            let pattern = one.strip_prefix('/').and_then(|one| one.strip_suffix('/')).filter(|pattern| !pattern.is_empty());
            if let Some(pattern) = pattern {
                all.patterns.push(Term::new(pattern.to_owned(), Kind::Pattern, false)?);
            } else {
                let path = one.replace('\\', "/").trim_matches('/').to_lowercase();
                all.paths.extend((!path.is_empty()).then_some(path));
            }
        }
        Ok(all)
    }

    /// `path` is `folder/title.md`.
    pub fn has(&self, path: &str) -> bool {
        let small = path.to_lowercase();
        let in_path = |excluded: &String| {
            let rest = small.strip_prefix(excluded.as_str());
            rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/') || rest == ".md")
        };
        self.paths.iter().any(in_path) || self.patterns.iter().any(|pattern| pattern.is_in(path))
    }
}
