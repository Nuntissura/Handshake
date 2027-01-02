//! Lays the terminals out and draws them.

use std::time::{Duration, Instant};

use handshake_shell_part::{MotionPreference, PartFrame};
use handshake_terminal_panel::appearance::{Rgb, Theme};
use handshake_terminal_panel::handover::{Holder, Phase};
use handshake_terminal_panel::profiles::Shell;
use handshake_terminal_panel::screen::Notice;
use handshake_terminal_panel::suggest::Kind;
use handshake_terminal_panel::{ModelStatus, Status, TerminalId};
use handshake_terminal_view::{Grid, Scene, draw};
use kumihimo_ui::design::MetricToken as M;
use kumihimo_ui::geom::{Rect, Rgba8};
use kumihimo_ui::icons;
use kumihimo_ui::tokens::ColorToken;
use kumihimo_ui::tree::PanelInputs;

use crate::bar::{self, Chrome, EMPTY_PAD, Lines, OFFER_ROW, OFFER_WIDTH, Offer, Pane, STRIP_PAD, Strip, Tab};
use crate::terminal::{Shown, TerminalPart};

/// The least height of a line under a terminal, and the room above and below its words.
const STRIP: f32 = 30.0;
const STRIP_ROOM: f32 = 12.0;
const BLINK: Duration = Duration::from_millis(530);

/// The colour that a person or a profile gave a terminal: a name as in VS Code, or `#rrggbb`.
fn color_of(name: &str, theme: &Theme) -> Option<Rgb> {
    if let Some(hex) = name.strip_prefix('#').filter(|hex| hex.len() == 6) {
        let number = u32::from_str_radix(hex, 16).ok()?;
        return Some(Rgb((number >> 16) as u8, (number >> 8) as u8, number as u8));
    }
    let name = name.strip_prefix("terminal.ansi").unwrap_or(name).to_lowercase();
    let (name, bright) = name.strip_prefix("bright").map_or((name.as_str(), 0), |name| (name, 8));
    let names = ["black", "red", "green", "yellow", "blue", "magenta", "cyan", "white"];
    names.iter().position(|known| *known == name).map(|at| theme.basic[at + bright])
}

/// The letters and the colour of a shell until the person gives it others.
fn look_of(shell: Shell) -> (&'static str, &'static str) {
    match shell {
        Shell::PowerShell => ("PS", "brightblue"),
        Shell::Cmd => (">_", "white"),
        Shell::Bash => ("$", "green"),
        Shell::Wsl => ("~$", "yellow"),
        Shell::Other => (">", "cyan"),
    }
}

/// What a line under the terminal says, when there is something to say.
fn strip_of(status: &Status) -> Option<(String, bool, Option<(&'static str, &'static str)>)> {
    if let Some(problem) = &status.problem {
        return Some((problem.clone(), true, status.model.is_none().then_some(("restart", "Start again"))));
    }
    if let Some(code) = status.exit_code {
        let ended = format!("The shell ended with code {code}. Enter starts it again.");
        return Some((ended, false, Some(("restart", "Start again"))));
    }
    if let Some(ModelStatus { model, phase, holder, rights }) = &status.model {
        let may = rights.take_over && *holder == Holder::Model;
        return Some(match phase {
            Phase::Watching => match holder {
                Holder::Person(name) => (format!("{name} types in the terminal of {model}."), false, None),
                _ => (format!("{model} works here. You watch."), false, may.then_some(("take", "Take over"))),
            },
            Phase::Taking => (format!("Taking over from {model}."), false, None),
            Phase::Holding => (format!("You type in the terminal of {model}."), false, Some(("give", "Give back"))),
            Phase::Returning => (format!("Giving the terminal back to {model}."), false, None),
        });
    }
    if !status.started {
        return Some(("The shell starts.".to_owned(), false, None));
    }
    status.skipped.then(|| ("Part of the output came too fast and is not shown.".to_owned(), false, None))
}

fn kind_name(kind: Kind) -> &'static str {
    match kind {
        Kind::Earlier => "typed before",
        Kind::Program => "program",
        Kind::Folder => "folder",
        Kind::File => "file",
    }
}

fn empty_lines(words: String, frame: &mut PartFrame<'_>) -> Lines {
    let width = frame.area().w() - 2.0 * EMPTY_PAD;
    Lines::new(words, width, ColorToken::TextSecondary, frame.text, frame.design)
}

impl TerminalPart {
    pub(crate) fn draw_all(&mut self, frame: &mut PartFrame<'_>) {
        self.take_orders();
        self.take_notices();
        self.focused = frame.focused;
        self.tell_focus();
        let area = frame.area();
        let bar = Rect::xywh(0.0, 0.0, area.w(), frame.design.metric(M::SizeFrameTabStripH));
        let mut below = Rect::new(0.0, bar.y1, area.x1, area.y1.max(bar.y1 + 1.0));
        let said = self.said.clone().map(|said| {
            let width = below.w() - 2.0 * STRIP_PAD;
            let said = Lines::new(said, width, ColorToken::TextPrimary, frame.text, frame.design);
            let height = STRIP.max(said.height + STRIP_ROOM);
            let strip = Rect::new(0.0, (below.y1 - height).max(below.y0), below.x1, below.y1);
            below.y1 = strip.y0;
            (strip, said)
        });
        let look = self.terminals.settings().appearance.clone();
        let mut chrome = Chrome {
            bar,
            tabs: self.faces(),
            panes: Vec::new(),
            strips: Vec::new(),
            offer: None,
            empty: None,
            said,
            sheet: self.sheet.as_ref().filter(|sheet| sheet.is_private()).map(|sheet| sheet.title.clone()),
        };
        if self.terminals.tabs().is_empty() {
            let (words, opens) = match (self.signed_in(), &self.project) {
                (false, _) => ("Sign in to use the terminal.", false),
                (true, None) => ("Open a project to use the terminal in its folder.", false),
                (true, Some(_)) => ("No terminal is open.", true),
            };
            chrome.empty = Some((empty_lines(words.to_owned(), frame), opens));
        }
        self.scroll_while_selecting(frame);
        self.shown.clear();
        let cell = self.glyphs.cell(frame.text, &look, frame.scale);
        if let (Ok(cell), Some(tab)) = (&cell, self.terminals.tabs().all().get(self.terminals.tabs().active_index())) {
            let front = tab.active_pane().terminal;
            let mut x = below.x0;
            let places: Vec<(TerminalId, Rect)> = tab
                .panes
                .iter()
                .map(|pane| {
                    let end = (x + pane.part * below.w()).round().min(below.x1);
                    let place = Rect::new(x, below.y0, end.max(x + 1.0), below.y1);
                    x = end;
                    (pane.terminal, place)
                })
                .collect();
            for (terminal, place) in places {
                let Some(status) = self.terminals.status(terminal) else {
                    continue;
                };
                let mut lines = place;
                if let Some((text, bad, button)) = strip_of(&status) {
                    let beside = button.map_or(0.0, |(_, name)| bar::button_width(name, frame.text, frame.design) + 8.0);
                    let width = place.w() - 2.0 * STRIP_PAD - beside;
                    let color = if bad { ColorToken::StatusError } else { ColorToken::TextSecondary };
                    let text = Lines::new(text, width, color, frame.text, frame.design);
                    lines.y1 = (lines.y1 - STRIP.max(text.height + STRIP_ROOM)).max(lines.y0 + 1.0);
                    let area = Rect::new(place.x0, lines.y1, place.x1, place.y1);
                    chrome.strips.push(Strip { area, terminal, text, button });
                }
                let grid = Grid::new(lines, *cell, frame.scale);
                self.terminals.resize(terminal, grid.rows, grid.columns, grid.cell_pixels());
                let keys = frame.focused && terminal == front && !self.sheet_has_keys;
                let (lit, next) = self.blink(terminal, keys, frame.motion);
                if let Some(next) = next {
                    frame.again = Some(frame.again.map_or(next, |again| again.min(next)));
                }
                let hits = self.terminals.hits(terminal).0;
                let (glyphs, composing) = (&mut self.glyphs, if terminal == front { self.composing.as_str() } else { "" });
                let link = self.link.as_ref().filter(|link| link.0 == terminal).map(|link| (link.1.from, link.1.to));
                let drawn = self.terminals.with_screen(terminal, |screen| {
                    let above = screen.command_above_view().filter(|_| !screen.modes().alternate_screen);
                    let above = above.and_then(|command| command.text.clone()).filter(|_| grid.rows > 6);
                    let scene =
                        Scene { look: &look, screen, grid, focused: keys, cursor_lit: lit, hits, link, composing };
                    (draw(&scene, frame.text, glyphs, frame.list), above)
                });
                let Some((cursor, above)) = drawn else {
                    continue;
                };
                let strip = Rect::new(lines.x0, lines.y0, lines.x1 - 12.0, lines.y0 + cell.height + 6.0);
                chrome.panes.push(Pane {
                    area: lines,
                    terminal,
                    name: status.name,
                    above: above.map(|text| (strip, text.split_whitespace().collect::<Vec<_>>().join(" "))),
                });
                self.shown.push(Shown { terminal, grid, cursor });
            }
        }
        if let Err(problem) = cell {
            let words = format!("The font of the terminal cannot be used: {problem:?}");
            chrome.empty = Some((empty_lines(words, frame), false));
        }
        chrome.offer = self.offer(area);
        self.revision += 1;
        let mut interaction = self.interaction.clone();
        let front = self.terminals.tabs().active().filter(|_| frame.focused && !self.sheet_has_keys);
        interaction.focused = front.map(|TerminalId(number)| format!("terminal.pane-{number}"));
        interaction.focus_visible = false;
        let inputs = PanelInputs {
            state_rev: self.revision,
            ui: &interaction,
            viewport: area,
            scale: frame.scale,
            design: frame.design,
            author_ids: None,
        };
        let built = self.panel.update_with(inputs, frame.text, |b| bar::build(b, &chrome));
        // Only an id that is used twice or badly written is refused; then the last good drawing stays.
        debug_assert!(built.is_ok(), "terminal: {built:?}");
        frame.list.items.extend_from_slice(&self.panel.display_list().items);
        if let Some(sheet) = &mut self.sheet {
            sheet.draw(Rect::new(0.0, bar.y1, area.x1, area.y1), frame.focused && self.sheet_has_keys, frame);
        }
    }

    fn take_notices(&mut self) {
        let front = self.terminals.tabs().active().filter(|_| self.focused);
        let all: Vec<_> = self.terminals.tabs().terminals().collect();
        for terminal in all {
            for notice in self.terminals.take_notices(terminal) {
                match notice {
                    Notice::Bell if front != Some(terminal) => drop(self.bells.insert(terminal)),
                    Notice::Bell => {}
                    Notice::Copy(text) => self.to_copy = Some(text),
                }
            }
        }
        if let Some(front) = front {
            self.bells.remove(&front);
        }
    }

    fn faces(&self) -> Vec<Tab> {
        let theme = &self.terminals.settings().appearance.theme;
        let tabs = self.terminals.tabs();
        let face = |(at, tab): (usize, &handshake_terminal_panel::Tab<TerminalId>)| {
            let terminal = tab.active_pane().terminal;
            let status = self.terminals.status(terminal)?;
            let (letters, color) = look_of(status.shell);
            let Rgb(r, g, b) = status
                .color
                .as_deref()
                .and_then(|name| color_of(name, theme))
                .or_else(|| color_of(color, theme))
                .unwrap_or(theme.foreground);
            let icon = status.icon.as_deref().and_then(|name| icons::ui(name).or_else(|| icons::tool(name)));
            let name = match tab.panes.len() {
                1 => status.name,
                count => format!("{} ({count})", status.name),
            };
            let (dot, state) = if tab.panes.iter().any(|pane| self.bells.contains(&pane.terminal)) {
                (Some(ColorToken::StatusWarning), "a program rang")
            } else if status.busy {
                (Some(ColorToken::StatusInfo), "a command runs")
            } else if status.exit_code.is_some() || status.problem.is_some() {
                (Some(ColorToken::StatusError), "ended")
            } else if status.last_exit.is_some_and(|code| code != 0) {
                (Some(ColorToken::StatusError), "the last command failed")
            } else {
                (None, "ready")
            };
            let color = Rgba8 { r, g, b, a: 255 };
            Some(Tab { terminal, name, icon, letters, color, active: at == tabs.active_index(), dot, state })
        };
        tabs.all().iter().enumerate().filter_map(face).collect()
    }

    /// Whether the cursor is lit now, and after how long that changes.
    fn blink(&self, terminal: TerminalId, keys: bool, motion: MotionPreference) -> (bool, Option<Duration>) {
        let blinks = self.terminals.with_screen(terminal, |screen| {
            let cursor = screen.cursor();
            cursor.visible && cursor.blinks
        });
        if !keys || blinks != Some(true) || motion != MotionPreference::Normal {
            return (true, None);
        }
        let since = Instant::now().duration_since(self.typed_at).as_millis();
        let half = BLINK.as_millis();
        (since / half % 2 == 0, Some(Duration::from_millis((half - since % half) as u64)))
    }

    fn offer(&mut self, area: Rect) -> Option<Offer> {
        let suggestions = self.suggestions.as_mut()?;
        let shown = self.shown.iter().find(|shown| shown.terminal == suggestions.terminal);
        let goes_on = self.terminals.tabs().active() == Some(suggestions.terminal)
            && shown.is_some()
            && suggestions.update(&self.terminals, &self.runtime, &self.programs, &self.door);
        if !goes_on {
            self.suggestions = None;
            return None;
        }
        let cursor = shown?.cursor;
        if suggestions.shown.is_empty() {
            return None;
        }
        let (width, height) = (OFFER_WIDTH.min(area.w()), suggestions.shown.len() as f32 * OFFER_ROW);
        let y = if cursor.y1 + height + 2.0 <= area.y1 { cursor.y1 + 2.0 } else { (cursor.y0 - height - 2.0).max(0.0) };
        let x = cursor.x0.min(area.x1 - width).max(0.0);
        let rows = suggestions.shown.iter().map(|one| (one.text.clone(), kind_name(one.kind))).collect();
        Some(Offer { area: Rect::xywh(x, y, width, height), rows, at: suggestions.at })
    }
}
