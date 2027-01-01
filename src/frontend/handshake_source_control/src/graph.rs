//! The commit graph: in which lane each commit stands and which lines run past it.

use handshake_git::{Commit, GraphPage, State};

/// A line between two lanes, in the upper or the lower half of a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Segment {
    pub from: usize,
    pub to: usize,
    /// Counts up for every new line; the screen takes it from its palette, round and round.
    pub color: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphRow {
    /// The lane of the commit.
    pub lane: usize,
    pub color: usize,
    /// From the row above to the middle of this one.
    pub above: Vec<Segment>,
    /// From the middle to the row below.
    pub below: Vec<Segment>,
}

impl GraphRow {
    /// How many lanes the row needs.
    pub fn width(&self) -> usize {
        let ends = self.above.iter().chain(&self.below).flat_map(|segment| [segment.from, segment.to]);
        ends.chain([self.lane]).max().unwrap_or_default() + 1
    }
}

struct Lane {
    /// The commit that the line goes down to.
    wants: String,
    color: usize,
}

/// The open lanes below the last row, so that the next page goes on where this one ended.
#[derive(Default)]
pub struct Lanes {
    open: Vec<Option<Lane>>,
    colors: usize,
}

impl Lanes {
    fn free(&mut self) -> usize {
        self.open.iter().position(Option::is_none).unwrap_or_else(|| {
            self.open.push(None);
            self.open.len() - 1
        })
    }

    fn new_color(&mut self) -> usize {
        self.colors += 1;
        self.colors - 1
    }

    /// Commits come newest first, and every commit before its parents.
    pub fn add(&mut self, id: &str, parents: &[String]) -> GraphRow {
        let waiting = self.open.iter().position(|lane| lane.as_ref().is_some_and(|lane| lane.wants == id));
        let mut above = Vec::new();
        let (lane, color) = match waiting {
            Some(lane) => (lane, self.open[lane].as_ref().map_or(0, |lane| lane.color)),
            None => (self.free(), self.new_color()),
        };
        for (at, open) in self.open.iter_mut().enumerate() {
            let Some(line) = open else { continue };
            let here = line.wants == id;
            above.push(Segment { from: at, to: if here { lane } else { at }, color: line.color });
            if here {
                *open = None;
            }
        }
        let mut below: Vec<Segment> = (0..self.open.len())
            .filter_map(|at| self.open[at].as_ref().map(|line| Segment { from: at, to: at, color: line.color }))
            .collect();
        for (place, parent) in parents.iter().enumerate() {
            let there = self.open.iter().position(|lane| lane.as_ref().is_some_and(|lane| lane.wants == *parent));
            let (to, color) = match there {
                // The own line goes straight on; it joins the other one at the parent.
                _ if place == 0 => {
                    self.open[lane] = Some(Lane { wants: parent.clone(), color });
                    (lane, color)
                }
                Some(to) => (to, self.open[to].as_ref().map_or(color, |lane| lane.color)),
                None => {
                    let (to, color) = (self.free(), self.new_color());
                    self.open[to] = Some(Lane { wants: parent.clone(), color });
                    (to, color)
                }
            };
            below.push(Segment { from: lane, to, color });
        }
        while self.open.last().is_some_and(Option::is_none) {
            self.open.pop();
        }
        GraphRow { lane, color, above, below }
    }
}

/// Whether a commit still has to travel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Travel {
    /// Only here; a push sends it.
    Outgoing,
    /// Only on the remote; a pull takes it.
    Incoming,
}

/// The part of the graph that was read.
#[derive(Default)]
pub struct Graph {
    pub commits: Vec<Commit>,
    pub rows: Vec<GraphRow>,
    pub more: bool,
    /// Only these branches; all when empty.
    pub only: Vec<String>,
    seen: Option<String>,
    lanes: Lanes,
}

impl Graph {
    /// For the next page: how many commits are here and the value of the first page.
    pub(crate) fn next_page(&self) -> (usize, Option<String>) {
        (self.commits.len(), self.seen.clone())
    }

    pub fn is_read(&self) -> bool {
        self.seen.is_some()
    }

    pub(crate) fn add(&mut self, page: GraphPage, first: bool) {
        if first {
            self.commits.clear();
            self.rows.clear();
            self.lanes = Lanes::default();
        }
        for commit in page.commits {
            self.rows.push(self.lanes.add(&commit.id, &commit.parents));
            self.commits.push(commit);
        }
        self.more = page.more;
        self.seen = Some(page.seen);
    }

    pub fn travel(id: &str, state: &State) -> Option<Travel> {
        let among = |ids: &[String]| ids.iter().any(|other| other == id);
        if among(&state.outgoing) {
            Some(Travel::Outgoing)
        } else if among(&state.incoming) {
            Some(Travel::Incoming)
        } else {
            None
        }
    }
}
