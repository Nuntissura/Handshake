//! Who changed each line last.

use std::collections::HashMap;

use crate::{names, run::{How, READING}, Blame, BlameCommit, BlamePart, Error, Repository};

impl Repository {
    pub(crate) fn blame(&self, path: &str, commit: Option<&str>, text: Option<&str>) -> Result<Blame, Error> {
        let path = names::inside(path)?;
        let mut args = vec!["blame", "--porcelain"];
        if let Some(commit) = commit {
            args.push(names::id(commit)?);
        } else if text.is_some() {
            args.extend(["--contents", "-"]);
        }
        args.extend(["--", &path]);
        let input = text.filter(|_| commit.is_none()).map(str::as_bytes);
        let output = self.git(How { input, ..READING }, &args)?;
        if !output.worked() {
            return Err(output.failure());
        }
        Ok(read(path, &output.stdout))
    }
}

fn read(path: String, answer: &[u8]) -> Blame {
    let mut blame = Blame { path, commits: Vec::new(), parts: Vec::new() };
    let mut places: HashMap<Vec<u8>, usize> = HashMap::new();
    let mut at = 0;
    for line in answer.split(|byte| *byte == b'\n') {
        // The line of the file itself starts with a tab.
        if line.first() == Some(&b'\t') {
            continue;
        }
        let (word, rest) = match line.iter().position(|byte| *byte == b' ') {
            Some(end) => (&line[..end], String::from_utf8_lossy(&line[end + 1..])),
            None => (line, "".into()),
        };
        if word.len() >= 40 && word.iter().all(u8::is_ascii_hexdigit) {
            at = *places.entry(word.to_vec()).or_insert_with(|| {
                let committed = word.iter().any(|byte| *byte != b'0');
                blame.commits.push(BlameCommit {
                    id: committed.then(|| String::from_utf8_lossy(word).into_owned()),
                    author: String::new(),
                    mail: String::new(),
                    time: 0,
                    subject: String::new(),
                    path: blame.path.clone(),
                    previous: None,
                });
                blame.commits.len() - 1
            });
            let mut numbers = rest.split(' ').map(|number| number.parse::<u32>().unwrap_or_default());
            let (first_there, first) = (numbers.next().unwrap_or_default(), numbers.next().unwrap_or_default());
            // Only the first line of a part has the count.
            if let Some(count) = numbers.next() {
                blame.parts.push(BlamePart { first, count, first_there, commit: at });
            }
            continue;
        }
        let Some(commit) = blame.commits.get_mut(at) else { continue };
        match word {
            b"filename" => commit.path = rest.into_owned(),
            b"previous" => commit.previous = rest.split_once(' ').map(|(id, path)| (id.to_owned(), path.to_owned())),
            _ if commit.id.is_none() => {}
            b"author" => commit.author = rest.into_owned(),
            b"author-mail" => commit.mail = rest.trim_matches(['<', '>']).to_owned(),
            b"author-time" => commit.time = rest.parse().unwrap_or_default(),
            b"summary" => commit.subject = rest.into_owned(),
            _ => {}
        }
    }
    blame
}
