//! Merging two changed versions of a file with the version that both started from.

use std::ops::Range;

use handshake_git::{
    lines::{changed_blocks, join, split, Block},
    Change, Conflict, TextState, Version,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegionKind {
    /// No side changed it.
    Same,
    OnlyCurrent,
    OnlyIncoming,
    /// Both sides made the same change.
    BothSame,
    Conflict,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Choice {
    Current,
    Incoming,
    CurrentThenIncoming,
    IncomingThenCurrent,
    Base,
    /// What the person typed.
    Text(String),
}

/// A part of the file, with its lines in all three versions, counted from 0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Region {
    pub kind: RegionKind,
    pub base: Range<usize>,
    pub current: Range<usize>,
    pub incoming: Range<usize>,
    /// `None` only for a conflict that is still open.
    pub choice: Option<Choice>,
}

/// One side deleted the file or is no text. Then only a whole side can be taken, with `Risk::TakeSide`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WholeSideOnly;

pub struct Merge {
    path: String,
    seen: String,
    pub current_name: String,
    pub incoming_name: String,
    base: String,
    current: String,
    incoming: String,
    pub regions: Vec<Region>,
}

impl Merge {
    pub fn new(conflict: Conflict) -> Result<Self, WholeSideOnly> {
        let text = |version: Version, may_miss: bool| match version.state {
            TextState::Text => Ok(version.text),
            TextState::Absent if may_miss => Ok(String::new()),
            _ => Err(WholeSideOnly),
        };
        // Both sides can have added the file; then there is no base.
        let (base, current) = (text(conflict.base, true)?, text(conflict.current, false)?);
        let incoming = text(conflict.incoming, false)?;
        Ok(Self {
            regions: regions(&base, &current, &incoming),
            path: conflict.path,
            seen: conflict.seen,
            current_name: conflict.current_name,
            incoming_name: conflict.incoming_name,
            base,
            current,
            incoming,
        })
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    pub fn current(&self) -> &str {
        &self.current
    }

    pub fn incoming(&self) -> &str {
        &self.incoming
    }

    /// Conflicts without a choice.
    pub fn open(&self) -> usize {
        self.regions.iter().filter(|region| region.choice.is_none()).count()
    }

    /// Any changed region can be chosen again, also one that was no conflict.
    pub fn choose(&mut self, region: usize, choice: Choice) {
        if let Some(region) = self.regions.get_mut(region).filter(|region| region.kind != RegionKind::Same) {
            region.choice = Some(choice);
        }
    }

    /// Open the conflict again.
    pub fn take_back(&mut self, region: usize) {
        if let Some(region) = self.regions.get_mut(region).filter(|region| region.kind == RegionKind::Conflict) {
            region.choice = None;
        }
    }

    /// The text that a region gives to the result. For an open conflict it is the base.
    pub fn text_of(&self, region: &Region) -> String {
        let (base, current, incoming) = self.lines();
        let parts: Vec<&[u8]> = match &region.choice {
            Some(Choice::Text(text)) => return text.clone(),
            Some(Choice::Current) => current[region.current.clone()].to_vec(),
            Some(Choice::Incoming) => incoming[region.incoming.clone()].to_vec(),
            Some(Choice::CurrentThenIncoming) => {
                [&current[region.current.clone()], &incoming[region.incoming.clone()]].concat()
            }
            Some(Choice::IncomingThenCurrent) => {
                [&incoming[region.incoming.clone()], &current[region.current.clone()]].concat()
            }
            Some(Choice::Base) | None => base[region.base.clone()].to_vec(),
        };
        String::from_utf8_lossy(&join(parts, self.line_end())).into_owned()
    }

    /// The merged file, or how many conflicts are still open.
    pub fn result(&self) -> Result<String, usize> {
        match self.open() {
            0 => {
                let texts: Vec<String> = self.regions.iter().map(|region| self.text_of(region)).collect();
                let parts = texts.iter().map(String::as_bytes).filter(|text| !text.is_empty());
                Ok(String::from_utf8_lossy(&join(parts, self.line_end())).into_owned())
            }
            open => Err(open),
        }
    }

    /// The request that writes the result and resolves the file.
    pub fn resolve(&self) -> Result<Change, usize> {
        Ok(Change::Resolve { path: self.path.clone(), text: self.result()?, seen: self.seen.clone() })
    }

    fn lines(&self) -> (Vec<&[u8]>, Vec<&[u8]>, Vec<&[u8]>) {
        (split(self.base.as_bytes()), split(self.current.as_bytes()), split(self.incoming.as_bytes()))
    }

    fn line_end(&self) -> &'static [u8] {
        if self.current.contains("\r\n") { b"\r\n" } else { b"\n" }
    }
}

fn regions(base: &str, current: &str, incoming: &str) -> Vec<Region> {
    let (base, current, incoming) = (split(base.as_bytes()), split(current.as_bytes()), split(incoming.as_bytes()));
    let (ours, theirs) = (changed_blocks(&base, &current), changed_blocks(&base, &incoming));
    let (mut ours, mut theirs) = (ours.into_iter().peekable(), theirs.into_iter().peekable());
    let mut regions = Vec::new();
    // The first line of each version that is in no region yet.
    let (mut at, mut at_current, mut at_incoming) = (0, 0, 0);
    loop {
        let starts = [ours.peek(), theirs.peek()].into_iter().flatten().map(|block| block.old.start);
        let Some(start) = starts.min() else { break };
        let mut end = start;
        let (mut mine, mut other): (Vec<Block>, Vec<Block>) = (Vec::new(), Vec::new());
        // Changes that overlap or touch belong together, as in Git.
        loop {
            if let Some(block) = ours.next_if(|block| block.old.start <= end) {
                end = end.max(block.old.end);
                mine.push(block);
            } else if let Some(block) = theirs.next_if(|block| block.old.start <= end) {
                end = end.max(block.old.end);
                other.push(block);
            } else {
                break;
            }
        }
        let same = start - at;
        if same > 0 {
            regions.push(Region {
                kind: RegionKind::Same,
                base: at..start,
                current: at_current..at_current + same,
                incoming: at_incoming..at_incoming + same,
                choice: Some(Choice::Base),
            });
        }
        // The same stretch in a side: as long as in the base, plus what its own changes added or removed.
        let stretch = |from: usize, blocks: &[Block]| {
            let added: usize = blocks.iter().map(|block| block.new.len()).sum();
            let removed: usize = blocks.iter().map(|block| block.old.len()).sum();
            from..from + (end - start) + added - removed
        };
        let in_current = stretch(at_current + same, &mine);
        let in_incoming = stretch(at_incoming + same, &other);
        let (kind, choice) = if other.is_empty() {
            (RegionKind::OnlyCurrent, Some(Choice::Current))
        } else if mine.is_empty() {
            (RegionKind::OnlyIncoming, Some(Choice::Incoming))
        } else if current[in_current.clone()] == incoming[in_incoming.clone()] {
            (RegionKind::BothSame, Some(Choice::Current))
        } else {
            (RegionKind::Conflict, None)
        };
        (at, at_current, at_incoming) = (end, in_current.end, in_incoming.end);
        regions.push(Region { kind, base: start..end, current: in_current, incoming: in_incoming, choice });
    }
    if at < base.len() {
        regions.push(Region {
            kind: RegionKind::Same,
            base: at..base.len(),
            current: at_current..current.len(),
            incoming: at_incoming..incoming.len(),
            choice: Some(Choice::Base),
        });
    }
    regions
}
