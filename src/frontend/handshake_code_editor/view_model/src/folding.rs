//! Folding for every language: brackets, indent, comments, imports, `#region` marks, the headings of Markdown, and
//! ranges that the person made. Folds and made ranges keep their lines while the text changes.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::ops::RangeInclusive;

use handshake_code_editor_highlight::{Language, Quiet, QuietKind};
use handshake_code_structure::folding::{FoldRegion, FoldSet};
use tree_sitter::Tree;

const LABEL_LENGTH: usize = 80;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FoldKind {
    Code,
    Comment,
    Imports,
    /// Between `#region` and `#endregion`.
    Marker,
    /// Made by the person.
    Manual,
}

#[derive(Clone, Copy, Debug)]
struct Region {
    start: usize,
    end: usize,
    kind: FoldKind,
}

impl Region {
    fn holds(&self, other: &Region) -> bool {
        self.start <= other.start && other.end <= self.end
    }

    fn crosses(&self, other: &Region) -> bool {
        self.start <= other.end
            && other.start <= self.end
            && !self.holds(other)
            && !other.holds(self)
    }
}

/// The folds of one document.
#[derive(Clone, Debug, Default)]
pub struct Folds {
    /// What the host draws. Changing a fold here directly is fine.
    pub set: FoldSet,
    /// The kind of each region of `set`.
    kinds: Vec<FoldKind>,
    manual: Vec<Region>,
    /// A hash of each line that the regions were made for.
    lines: Vec<u64>,
}

impl Folds {
    /// The text changed. `tree` is the syntax tree of exactly `text`, if there is one.
    pub fn update(&mut self, text: &str, language: &Language, tree: Option<&Tree>) {
        let lines: Vec<&str> = text.split('\n').collect();
        let hashes: Vec<u64> = lines.iter().map(|line| hash(line)).collect();
        let moved = Moved::between(&self.lines, &hashes);
        let folded: Vec<usize> = self
            .set
            .folded_regions()
            .filter_map(|region| moved.line(region.start_line))
            .collect();
        self.manual = self
            .manual
            .iter()
            .filter_map(|region| {
                let (start, end) = (moved.line(region.start)?, moved.end(region.end));
                (end > start).then_some(Region {
                    start,
                    end,
                    ..*region
                })
            })
            .collect();
        self.lines = hashes;

        let quiet = language.quiet_parts(text, 0, tree);
        let mut found = self.manual.clone();
        let source = Source::new(text, &lines, &quiet, language);
        found.extend(source.markers());
        found.extend(source.comments());
        found.extend(source.imports());
        found.extend(source.brackets());
        found.extend(source.indents());
        found.extend(source.headings());
        let regions = nested(found);
        self.kinds = regions.iter().map(|region| region.kind).collect();
        let regions = regions.iter().map(|region| FoldRegion {
            start_line: region.start,
            end_line: region.end,
            folded: folded.contains(&region.start),
            label: label(lines[region.start]),
        });
        self.set = FoldSet::from_regions(regions.collect());
    }

    /// Until the next [`Self::update`]: behind `line` there are `by` more lines now, or fewer. So what is folded stays
    /// hidden at its place while that update is still being made.
    pub fn lines_moved(&mut self, line: usize, by: isize) {
        let behind = (line + 1).min(self.lines.len());
        match usize::try_from(by) {
            Ok(more) => drop(
                self.lines
                    .splice(behind..behind, std::iter::repeat_n(0, more)),
            ),
            Err(_) => {
                let end = (behind + by.unsigned_abs()).min(self.lines.len());
                self.lines.drain(behind..end);
            }
        }
        let moved = |at: usize| match at > line {
            true => at.saturating_add_signed(by).max(line),
            false => at,
        };
        let mut regions = std::mem::take(&mut self.set.regions);
        for region in &mut regions {
            region.start_line = moved(region.start_line);
            region.end_line = moved(region.end_line);
        }
        for region in &mut self.manual {
            region.start = moved(region.start);
            region.end = moved(region.end);
        }
        self.set = FoldSet::from_regions(regions);
    }

    fn region(&self, index: usize) -> Region {
        let region = &self.set.regions[index];
        Region {
            start: region.start_line,
            end: region.end_line,
            kind: self.kinds.get(index).copied().unwrap_or(FoldKind::Code),
        }
    }

    /// The regions around `line`, the innermost last.
    fn around(&self, line: usize) -> Vec<usize> {
        (0..self.set.regions.len())
            .take_while(|&index| self.set.regions[index].start_line <= line)
            .filter(|&index| line <= self.set.regions[index].end_line)
            .collect()
    }

    /// Folds or unfolds every region that `chosen` says. Returns whether anything changed.
    fn set_where(&mut self, folded: bool, chosen: impl Fn(usize, &Region) -> bool) -> bool {
        let starts: Vec<usize> = (0..self.set.regions.len())
            .map(|index| (index, self.region(index)))
            .filter(|(index, region)| chosen(*index, region))
            .map(|(_, region)| region.start)
            .collect();
        let mut changed = false;
        for start in starts {
            changed |= self.set.set_folded(start, folded);
        }
        changed
    }

    /// Folds the innermost open region around `line`, or unfolds the innermost folded one.
    pub fn fold_at(&mut self, line: usize, folded: bool) -> bool {
        let around = self.around(line);
        let target = around
            .into_iter()
            .rev()
            .find(|&index| self.set.regions[index].folded != folded);
        target.is_some_and(|target| self.set_where(folded, |index, _| index == target))
    }

    /// The innermost region around `line` and everything in it.
    pub fn fold_recursively(&mut self, line: usize, folded: bool) -> bool {
        let Some(outer) = self.around(line).last().map(|&index| self.region(index)) else {
            return false;
        };
        self.set_where(folded, |_, region| outer.holds(region))
    }

    pub fn fold_all(&mut self, folded: bool) -> bool {
        self.set.set_all_folded(folded)
    }

    /// Folds the regions at `level`, where 1 is the outermost, except those around the lines of the cursors.
    pub fn fold_level(&mut self, level: usize, cursor_lines: &[usize]) -> bool {
        let mut ends: Vec<usize> = Vec::new();
        let mut at_level = Vec::with_capacity(self.set.regions.len());
        for region in &self.set.regions {
            while ends.pop_if(|end| *end < region.start_line).is_some() {}
            ends.push(region.end_line);
            at_level.push(ends.len() == level);
        }
        let open = |region: &Region| {
            let lines = region.start..=region.end;
            cursor_lines.iter().any(|line| lines.contains(line))
        };
        self.set_where(true, |index, region| at_level[index] && !open(region))
    }

    /// Everything but the innermost region around `line`, what is in it and what it is in.
    pub fn fold_all_except(&mut self, line: usize, folded: bool) -> bool {
        let Some(kept) = self.around(line).last().map(|&index| self.region(index)) else {
            return self.fold_all(folded);
        };
        self.set_where(folded, |_, region| {
            !kept.holds(region) && !region.holds(&kept)
        })
    }

    /// All comments, all imports, all marked regions or all made ranges.
    pub fn fold_kind(&mut self, kind: FoldKind, folded: bool) -> bool {
        self.set_where(folded, |_, region| region.kind == kind)
    }

    /// The first line of the region around `line`, or of the next one outwards when `line` is that line.
    pub fn parent_line(&self, line: usize) -> Option<usize> {
        let around = self.around(line);
        let starts = around
            .into_iter()
            .map(|index| self.set.regions[index].start_line);
        starts.filter(|start| *start < line).last()
    }

    /// The first line of the next or previous region that is not deeper than the one at `line`.
    pub fn next_line(&self, line: usize, forward: bool) -> Option<usize> {
        let inner = self.around(line).last().map(|&index| self.region(index));
        let inside =
            |region: &Region| inner.is_some_and(|inner| inner.start == line && inner.holds(region));
        let mut regions = (0..self.set.regions.len())
            .map(|index| self.region(index))
            .filter(|region| !inside(region));
        if forward {
            regions.find(|region| region.start > line)
        } else {
            regions.take_while(|region| region.start < line).last()
        }
        .map(|region| region.start)
    }

    /// Makes a fold of `lines` and closes it. Call [`Self::update`] with the same text afterwards: made ranges
    /// take their place among the others there. `false` for a single line or for one that crosses another made one.
    pub fn make(&mut self, lines: RangeInclusive<usize>) -> bool {
        let region = Region {
            start: *lines.start(),
            end: *lines.end(),
            kind: FoldKind::Manual,
        };
        let crosses = self.manual.iter().any(|held| held.crosses(&region));
        if region.end <= region.start || region.end >= self.lines.len() || crosses {
            return false;
        }
        self.manual.retain(|held| held.start != region.start);
        self.manual.push(region);
        let mut regions = self.set.regions.clone();
        regions.retain(|held| held.start_line != region.start);
        let index = regions.partition_point(|held| held.start_line < region.start);
        regions.insert(
            index,
            FoldRegion {
                start_line: region.start,
                end_line: region.end,
                folded: true,
                label: String::new(),
            },
        );
        self.set = FoldSet::from_regions(regions);
        true
    }

    /// Takes the made ranges that touch `lines` away. Call [`Self::update`] afterwards.
    pub fn remove_made(&mut self, lines: RangeInclusive<usize>) -> bool {
        let before = self.manual.len();
        self.manual
            .retain(|held| held.end < *lines.start() || held.start > *lines.end());
        self.manual.len() != before
    }
}

fn hash(line: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    line.hash(&mut hasher);
    hasher.finish()
}

fn label(line: &str) -> String {
    let text: String = line.trim_end().chars().take(LABEL_LENGTH).collect();
    format!("{text} …")
}

/// Which lines of the old text are which lines of the new one: those before and those behind the changed stretch.
struct Moved {
    before: usize,
    behind: usize,
    old: usize,
    new: usize,
}

impl Moved {
    fn between(old: &[u64], new: &[u64]) -> Self {
        let same = |(a, b): &(&u64, &u64)| a == b;
        let before = old.iter().zip(new).take_while(same).count();
        let (old_rest, new_rest) = (&old[before..], &new[before..]);
        let behind = old_rest.iter().rev().zip(new_rest.iter().rev());
        Self {
            before,
            behind: behind.take_while(same).count(),
            old: old.len(),
            new: new.len(),
        }
    }

    /// `None` when the line is gone.
    fn line(&self, line: usize) -> Option<usize> {
        if line < self.before || self.old == self.new {
            Some(line)
        } else if line >= self.old - self.behind {
            Some(line + self.new - self.old)
        } else {
            // The first changed line is still that line when only its text changed.
            (line == self.before && self.new - self.behind > line).then_some(line)
        }
    }

    /// For the last line of a range: what was put in before its end belongs to it.
    fn end(&self, line: usize) -> usize {
        self.line(line)
            .unwrap_or_else(|| (self.new - self.behind).saturating_sub(1))
    }
}

/// The regions in order, one per first line, and none that crosses another. Made ranges count most, then marks.
fn nested(mut found: Vec<Region>) -> Vec<Region> {
    found.retain(|region| region.end > region.start);
    let first = |region: &Region| match region.kind {
        FoldKind::Manual => 0,
        FoldKind::Marker => 1,
        _ => 2,
    };
    found.sort_by_key(|region| (region.start, first(region), std::cmp::Reverse(region.end)));
    found.dedup_by_key(|region| region.start);
    let firm: Vec<Region> = found
        .iter()
        .filter(|region| first(region) < 2)
        .copied()
        .collect();
    found.retain(|region| {
        let weaker = |held: &&Region| first(held) < first(region);
        !firm.iter().filter(weaker).any(|held| held.crosses(region))
    });
    let mut open: Vec<Region> = Vec::new();
    found.retain(|region| {
        while open.pop_if(|held| held.end < region.start).is_some() {}
        if open.last().is_some_and(|held| held.crosses(region)) {
            return false;
        }
        open.push(*region);
        true
    });
    found
}

struct Source<'a> {
    text: &'a str,
    lines: &'a [&'a str],
    /// The byte where each line starts.
    starts: Vec<usize>,
    quiet: &'a [Quiet],
    language: &'a Language,
}

impl<'a> Source<'a> {
    fn new(
        text: &'a str,
        lines: &'a [&'a str],
        quiet: &'a [Quiet],
        language: &'a Language,
    ) -> Self {
        let mut at = 0;
        let starts = lines
            .iter()
            .map(|line| {
                let start = at;
                at += line.len() + 1;
                start
            })
            .collect();
        Self {
            text,
            lines,
            starts,
            quiet,
            language,
        }
    }

    fn line_of(&self, at: usize) -> usize {
        self.starts.partition_point(|start| *start <= at) - 1
    }

    /// Whether the line starts in a string or comment from above.
    fn goes_on(&self, line: usize) -> bool {
        let start = self.starts[line];
        let next = self.quiet.partition_point(|part| part.range.start < start);
        self.quiet[..next]
            .last()
            .is_some_and(|part| part.carets.contains(&start))
    }

    /// The line of `at`, or the one before it when nothing but a closing mark stands there.
    fn last_inside(&self, at: usize) -> usize {
        let line = self.line_of(at);
        let first_on_line = self.text[self.starts[line]..at].trim().is_empty();
        line.saturating_sub(usize::from(first_on_line))
    }

    fn brackets(&self) -> Vec<Region> {
        let mut regions = Vec::new();
        let mut open: Vec<(char, usize)> = Vec::new();
        let mut quiet = self.quiet.iter().peekable();
        for (at, character) in self.text.char_indices() {
            if !matches!(character, '(' | '[' | '{' | ')' | ']' | '}') {
                continue;
            }
            while quiet.next_if(|part| part.range.end <= at).is_some() {}
            if quiet.peek().is_some_and(|part| part.range.start <= at) {
                continue;
            }
            let opener = match character {
                ')' => '(',
                ']' => '[',
                '}' => '{',
                _ => {
                    open.push((character, at));
                    continue;
                }
            };
            // A bracket that nothing closes is passed over.
            if let Some(depth) = open.iter().rposition(|(held, _)| *held == opener) {
                regions.push(Region {
                    start: self.line_of(open[depth].1),
                    end: self.last_inside(at),
                    kind: FoldKind::Code,
                });
                open.truncate(depth);
            }
        }
        regions
    }

    /// Each line with deeper lines below it.
    fn indents(&self) -> Vec<Region> {
        let mut regions = Vec::new();
        let mut open: Vec<(usize, usize)> = Vec::new();
        let mut last = 0;
        for (line, text) in self.lines.iter().enumerate() {
            if text.trim().is_empty() {
                continue;
            }
            if self.goes_on(line) {
                last = line;
                continue;
            }
            let indent = text.len() - text.trim_start().len();
            let indent = text[..indent]
                .chars()
                .map(|c| if c == '\t' { 4 } else { 1 })
                .sum::<usize>();
            while let Some((_, start)) = open.pop_if(|(held, _)| *held >= indent) {
                regions.push(Region {
                    start,
                    end: last,
                    kind: FoldKind::Code,
                });
            }
            open.push((indent, line));
            last = line;
        }
        regions.extend(open.into_iter().map(|(_, start)| Region {
            start,
            end: last,
            kind: FoldKind::Code,
        }));
        regions
    }

    /// Runs of lines that `fits` says, as regions of `kind`.
    fn runs(&self, kind: FoldKind, fits: impl Fn(usize) -> bool) -> Vec<Region> {
        let mut regions: Vec<Region> = Vec::new();
        let mut running = false;
        for line in 0..self.lines.len() {
            let here = fits(line);
            match regions.last_mut().filter(|_| running && here) {
                Some(run) => run.end = line,
                None if here => regions.push(Region {
                    start: line,
                    end: line,
                    kind,
                }),
                None => {}
            }
            running = here;
        }
        regions
    }

    fn comments(&self) -> Vec<Region> {
        let blocks = self
            .quiet
            .iter()
            .filter(|part| part.kind == QuietKind::BlockComment);
        let mut regions: Vec<Region> = blocks
            .map(|part| Region {
                start: self.line_of(part.range.start),
                end: self.line_of(part.range.end.saturating_sub(1).max(part.range.start)),
                kind: FoldKind::Comment,
            })
            .collect();
        let whole_line: Vec<usize> = self
            .quiet
            .iter()
            .filter(|part| part.kind == QuietKind::LineComment)
            .filter_map(|part| {
                let line = self.line_of(part.range.start);
                let before = &self.text[self.starts[line]..part.range.start];
                (before.trim().is_empty() && mark(self.lines[line], self.language).is_none())
                    .then_some(line)
            })
            .collect();
        regions.extend(self.runs(FoldKind::Comment, |line| {
            whole_line.binary_search(&line).is_ok()
        }));
        regions
    }

    fn imports(&self) -> Vec<Region> {
        const STARTS: [&str; 6] = ["import ", "use ", "pub use ", "using ", "#include", "from "];
        self.runs(FoldKind::Imports, |line| {
            !self.goes_on(line)
                && STARTS
                    .iter()
                    .any(|start| self.lines[line].starts_with(start))
        })
    }

    fn markers(&self) -> Vec<Region> {
        let mut regions = Vec::new();
        let mut open = Vec::new();
        for (line, text) in self.lines.iter().enumerate() {
            match mark(text, self.language) {
                Some(true) => open.push(line),
                Some(false) => regions.extend(open.pop().map(|start| Region {
                    start,
                    end: line,
                    kind: FoldKind::Marker,
                })),
                None => {}
            }
        }
        regions
    }

    /// In Markdown, a heading with everything up to the next one that is not below it.
    fn headings(&self) -> Vec<Region> {
        let mut regions = Vec::new();
        if self.language.id != "markdown" {
            return regions;
        }
        let mut open: Vec<(usize, usize)> = Vec::new();
        let mut fence: Option<&str> = None;
        let mut last = 0;
        for (line, text) in self.lines.iter().enumerate() {
            let content = text.trim_start();
            if let Some(mark) = ["```", "~~~"]
                .into_iter()
                .find(|mark| content.starts_with(mark))
            {
                fence = match fence {
                    None => Some(mark),
                    Some(held) if held == mark => None,
                    held => held,
                };
            }
            let level = content.len() - content.trim_start_matches('#').len();
            let heading = fence.is_none()
                && (1..=6).contains(&level)
                && content[level..].starts_with([' ', '\t']);
            if heading {
                while let Some((_, start)) = open.pop_if(|(held, _)| *held >= level) {
                    regions.push(Region {
                        start,
                        end: last,
                        kind: FoldKind::Code,
                    });
                }
                open.push((level, line));
            }
            if !content.is_empty() {
                last = line;
            }
        }
        regions.extend(open.into_iter().map(|(_, start)| Region {
            start,
            end: last,
            kind: FoldKind::Code,
        }));
        regions
    }
}

/// Whether `line` is a `#region` mark (`true`) or a `#endregion` mark (`false`). In a comment the `#` can be left
/// out, and C and C++ write `#pragma region`.
fn mark(line: &str, language: &Language) -> Option<bool> {
    let line = line.trim_start();
    let block = language.comments.block.map(|(open, _)| open);
    let marks = language.comments.line.iter().copied().chain(block);
    let inside = marks
        .filter_map(|mark| line.strip_prefix(mark))
        .min_by_key(|rest| rest.len());
    let text = inside.unwrap_or(line).trim_start();
    let (hash, text) = match text.strip_prefix('#') {
        Some(rest) => (true, rest.trim_start()),
        None => (false, text),
    };
    if !hash && inside.is_none() {
        return None;
    }
    let text = text.strip_prefix("pragma ").unwrap_or(text).trim_start();
    let end = text
        .find(|c: char| !c.is_alphanumeric())
        .unwrap_or(text.len());
    let word = &text[..end];
    if word.eq_ignore_ascii_case("region") {
        Some(true)
    } else if word.eq_ignore_ascii_case("endregion") {
        Some(false)
    } else {
        // Visual Basic writes `#End Region`.
        let two =
            word.eq_ignore_ascii_case("end") && text[end..].trim().eq_ignore_ascii_case("region");
        two.then_some(false)
    }
}
