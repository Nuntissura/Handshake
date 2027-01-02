//! The found notes as text, to paste elsewhere.

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum Link {
    #[default]
    None,
    Wiki,
    Markdown,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum Before {
    #[default]
    Nothing,
    Dash,
    Number,
}

pub const LINKS: [(Link, &str); 3] =
    [(Link::None, "Only the name"), (Link::Wiki, "As [[link]]"), (Link::Markdown, "As [link](link.md)")];
pub const BEFORES: [(Before, &str); 3] =
    [(Before::Nothing, "Nothing before it"), (Before::Dash, "- before it"), (Before::Number, "1. before it")];

#[derive(Clone, Copy, Default)]
pub struct Form {
    pub folder: bool,
    pub link: Link,
    pub before: Before,
}

impl Form {
    /// A line for each note. `paths` are `folder/title.md`.
    pub fn text(self, paths: &[String]) -> String {
        let line = |(at, path): (usize, &String)| {
            let before = match self.before {
                Before::Nothing => String::new(),
                Before::Dash => "- ".to_owned(),
                Before::Number => format!("{}. ", at + 1),
            };
            before + &self.one(path) + "\n"
        };
        paths.iter().enumerate().map(line).collect()
    }

    fn one(self, path: &str) -> String {
        let bare = path.strip_suffix(".md").unwrap_or(path);
        let title = bare.rsplit('/').next().unwrap_or(bare);
        let shown = if self.folder { bare } else { title };
        match self.link {
            Link::None => shown.to_owned(),
            Link::Wiki if shown == title => format!("[[{title}]]"),
            Link::Wiki => format!("[[{bare}|{title}]]"),
            Link::Markdown => {
                let address = if self.folder { path.to_owned() } else { format!("{title}.md") };
                let address = address.replace('%', "%25").replace(' ', "%20").replace('(', "%28").replace(')', "%29");
                format!("[{title}]({address})")
            }
        }
    }
}
