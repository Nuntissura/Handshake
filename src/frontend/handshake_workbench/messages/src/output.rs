use std::collections::VecDeque;

/// Older lines of a program are dropped.
const MOST_LINES: usize = 10_000;
/// A longer line is cut off.
const LONGEST: usize = 4_000;

/// What one program wrote.
#[derive(Debug, Default)]
pub struct Channel {
    pub name: String,
    lines: VecDeque<String>,
    /// The last line has no end yet.
    is_open: bool,
    /// Goes up with every change.
    revision: u64,
}

impl Channel {
    pub fn len(&self) -> usize {
        self.lines.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    pub fn line(&self, at: usize) -> Option<&str> {
        self.lines.get(at).map(String::as_str)
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Everything, to copy.
    pub fn text(&self) -> String {
        self.lines.iter().map(|line| format!("{line}\n")).collect()
    }

    fn write(&mut self, text: &str) {
        self.revision += 1;
        for part in text.split_inclusive('\n') {
            let ends = part.ends_with('\n');
            let part = part.trim_end_matches(['\n', '\r']);
            if !self.is_open {
                self.lines.push_back(String::new());
            }
            if let Some(line) = self.lines.back_mut() {
                let room = LONGEST.saturating_sub(line.chars().count());
                line.extend(part.chars().take(room));
            }
            self.is_open = !ends;
        }
        let over = self.lines.len().saturating_sub(MOST_LINES);
        self.lines.drain(..over);
    }
}

/// The output of every program, each in its own list.
#[derive(Debug, Default)]
pub struct Output(Vec<Channel>);

impl Output {
    /// Adds to the output of this program. The text can begin and end in the middle of a line.
    pub fn write(&mut self, program: &str, text: &str) {
        let at = self.0.iter().position(|channel| channel.name == program).unwrap_or_else(|| {
            self.0.push(Channel { name: program.to_owned(), ..Channel::default() });
            self.0.len() - 1
        });
        self.0[at].write(text);
    }

    /// In the order in which they first wrote something.
    pub fn channels(&self) -> &[Channel] {
        &self.0
    }

    /// What was written for a person who left.
    pub fn forget_all(&mut self) {
        self.0.clear();
    }

    pub fn clear(&mut self, program: &str) {
        if let Some(channel) = self.0.iter_mut().find(|channel| channel.name == program) {
            channel.lines.clear();
            channel.is_open = false;
            channel.revision += 1;
        }
    }
}
