//! Keys and mouse over the terminals themselves.

use std::time::{Duration, Instant};

use handshake_shell_input::{LogicalKey, NamedKey};
use handshake_shell_part::{CursorShape, PartContext, PartFrame, WHEEL_LINE, kumihimo::controls};
use handshake_shell_window::PointerButton;
use handshake_terminal_panel::input::{Button, Key, Mods, MouseEvent};
use handshake_terminal_panel::screen::{Place, Progress};
use handshake_terminal_panel::{LinkHere, Pointer, TerminalId};
use handshake_terminal_view::{Spot, line_at_bar};
use kumihimo_ui::geom::Point;

use crate::deed::{Asks, Deed};
use crate::sheet::{Item, Sheet};
use crate::terminal::{Shown, TerminalPart};

/// How far from the edge between two panes it can be grabbed.
const EDGE: f32 = 4.0;
/// Selecting beyond the first or last line scrolls this often.
const SCROLL: Duration = Duration::from_millis(50);

/// What the pointer holds while a button is down.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) enum Hold {
    #[default]
    Nothing,
    /// The lines of a terminal, last at this point.
    Lines { terminal: TerminalId, button: Button, clicks: u8, at: Point, mods: Mods },
    ScrollBar(TerminalId),
    /// The edge to the right of a pane, last at this x.
    Edge { terminal: TerminalId, x: f32 },
}

pub(crate) fn mods_of(mods: controls::Mods) -> Mods {
    Mods { shift: mods.shift, alt: mods.alt, ctrl: mods.command }
}

fn button_of(button: PointerButton) -> Option<Button> {
    match button {
        PointerButton::Primary => Some(Button::Left),
        PointerButton::Secondary => Some(Button::Right),
        PointerButton::Middle => Some(Button::Middle),
        _ => None,
    }
}

/// A key that is not text.
fn key_of(key: Option<controls::Key>, exact: &LogicalKey, mods: Mods) -> Option<Key> {
    let Some(key) = key else {
        return matches!(exact, LogicalKey::Named(NamedKey::Insert)).then_some(Key::Insert);
    };
    Some(match key {
        controls::Key::Up => Key::Up,
        controls::Key::Down => Key::Down,
        controls::Key::Left => Key::Left,
        controls::Key::Right => Key::Right,
        controls::Key::Home => Key::Home,
        controls::Key::End => Key::End,
        controls::Key::PageUp => Key::PageUp,
        controls::Key::PageDown => Key::PageDown,
        controls::Key::Enter => Key::Enter,
        controls::Key::Escape => Key::Escape,
        controls::Key::Tab => Key::Tab,
        controls::Key::Backspace => Key::Backspace,
        controls::Key::Delete => Key::Delete,
        controls::Key::F(number) => Key::Function(number),
        // Without Ctrl or Alt it arrives as text.
        controls::Key::Space if mods.ctrl && !mods.alt => Key::Char(' '),
        controls::Key::Char(ch) if mods.ctrl != mods.alt => Key::Char(ch),
        _ => return None,
    })
}

impl TerminalPart {
    pub(crate) fn key(
        &mut self,
        key: Option<controls::Key>,
        exact: &LogicalKey,
        held: controls::Mods,
        context: &mut PartContext<'_>,
    ) {
        let (front, mods) = (self.terminals.tabs().active(), mods_of(held));
        if held == controls::Mods::NONE && self.key_for_suggestions(key) {
            return;
        }
        if key == Some(controls::Key::Menu) {
            self.link = None;
            self.done(Deed::Ask(Asks::Menu), context);
            return;
        }
        let Some(front) = front else {
            if key == Some(controls::Key::Enter) && self.signed_in() && self.project.is_some() {
                self.done(Deed::New(None), context);
            }
            return;
        };
        let status = self.terminals.status(front);
        if status.is_some_and(|status| status.exit_code.is_some() && status.model.is_none()) {
            if key == Some(controls::Key::Enter) {
                self.done(Deed::Restart(front), context);
            }
            return;
        }
        if let Some(key) = key_of(key, exact, mods) {
            self.terminals.key(front, key, mods);
        }
    }

    fn key_for_suggestions(&mut self, key: Option<controls::Key>) -> bool {
        let Some(suggestions) = self.suggestions.as_mut() else {
            return false;
        };
        match key {
            Some(controls::Key::Escape) => self.suggestions = None,
            _ if suggestions.shown.is_empty() => return false,
            Some(controls::Key::Up) => suggestions.step(true),
            Some(controls::Key::Down) => suggestions.step(false),
            Some(controls::Key::Tab | controls::Key::Enter) => {
                let at = suggestions.at;
                self.take_suggestion(at);
            }
            _ => return false,
        }
        true
    }

    pub(crate) fn take_suggestion(&mut self, at: usize) {
        if let Some(suggestions) = self.suggestions.take() {
            if let Some(chosen) = suggestions.shown.get(at) {
                self.terminals.text(suggestions.terminal, &chosen.keys);
            }
        }
    }

    pub(crate) fn text(&mut self, text: &str) {
        if let Some(front) = self.terminals.tabs().active() {
            let ended = self.terminals.status(front).is_some_and(|status| status.exit_code.is_some());
            if !ended && !self.terminals.text(front, text) {
                self.said = Some("A model types in this terminal. Take it over to type here.".to_owned());
            }
        }
    }

    fn shown_at(&self, at: Point) -> Option<&Shown> {
        self.shown.iter().find(|shown| shown.grid.area.contains(at))
    }

    fn shown(&self, terminal: TerminalId) -> Option<&Shown> {
        self.shown.iter().find(|shown| shown.terminal == terminal)
    }

    /// The pane to the left of the edge at this point.
    fn edge_at(&self, at: Point) -> Option<TerminalId> {
        let near = |shown: &&Shown| {
            let area = shown.grid.area;
            (at.x - area.x1).abs() <= EDGE && (area.y0..area.y1).contains(&at.y)
        };
        let last = self.shown.last()?.terminal;
        self.shown.iter().find(near).map(|shown| shown.terminal).filter(|terminal| *terminal != last)
    }

    fn place(&self, terminal: TerminalId, spot: Spot) -> Option<Place> {
        let line = self.terminals.with_screen(terminal, |screen| screen.view_top() + spot.row as u64)?;
        Some(Place { line, column: spot.column })
    }

    fn link_at(&self, at: Point) -> Option<(TerminalId, LinkHere)> {
        let shown = self.shown_at(at)?;
        let place = self.place(shown.terminal, shown.grid.spot(at))?;
        Some((shown.terminal, self.terminals.link_at(shown.terminal, place)?))
    }

    /// A button went down over the lines or the edge between two panes.
    pub(crate) fn press(
        &mut self,
        at: Point,
        button: PointerButton,
        clicks: u32,
        mods: Mods,
        context: &mut PartContext<'_>,
    ) {
        if button == PointerButton::Primary {
            if let Some(terminal) = self.edge_at(at) {
                self.hold = Hold::Edge { terminal, x: at.x };
                return;
            }
        }
        let Some((terminal, grid)) = self.shown_at(at).map(|shown| (shown.terminal, shown.grid)) else {
            return;
        };
        self.terminals.arrange(|tabs| {
            tabs.activate(terminal);
        });
        let modes = self.terminals.with_screen(terminal, |screen| screen.modes()).unwrap_or_default();
        let for_program = modes.mouse_clicks && !mods.shift;
        match button {
            PointerButton::Primary if grid.on_bar(at) && self.scroll_to_bar(terminal, at) => {
                self.hold = Hold::ScrollBar(terminal);
                return;
            }
            PointerButton::Primary if grid.on_marks(at) && !modes.alternate_screen => {
                if let Some(sheet) = self.command_menu(terminal, grid.spot(at)) {
                    self.open_sheet(sheet);
                    return;
                }
            }
            PointerButton::Primary if mods.ctrl => {
                if let Some((_, link)) = self.link_at(at) {
                    self.done(Deed::Follow(link.goal), context);
                    return;
                }
            }
            PointerButton::Secondary if !for_program => {
                self.link = self.link_at(at);
                self.done(Deed::Ask(Asks::Menu), context);
                return;
            }
            _ => {}
        }
        if let Some(button) = button_of(button) {
            let clicks = clicks.min(3) as u8;
            self.hold = Hold::Lines { terminal, button, clicks, at, mods };
            self.point(terminal, MouseEvent::Press(button), at, clicks, mods);
        }
    }

    fn point(
        &mut self,
        terminal: TerminalId,
        event: MouseEvent,
        at: Point,
        clicks: u8,
        mods: Mods,
    ) -> Option<String> {
        let Spot { row, column, right_half } = self.shown(terminal)?.grid.spot(at);
        self.terminals.pointer(terminal, Pointer { event, row, column, right_half, clicks, mods })
    }

    fn scroll_to_bar(&self, terminal: TerminalId, at: Point) -> bool {
        let Some(grid) = self.shown(terminal).map(|shown| shown.grid) else {
            return false;
        };
        let went = self.terminals.with_screen(terminal, |screen| {
            let line = line_at_bar(screen, &grid, at.y);
            line.map(|line| screen.show_from(line)).is_some()
        });
        went == Some(true)
    }

    pub(crate) fn moved(&mut self, at: Point, mods: Mods, context: &mut PartContext<'_>) {
        match self.hold {
            Hold::Edge { terminal, x } => {
                let width = self.size.0.max(1.0);
                self.terminals.arrange(|tabs| tabs.drag_edge(terminal, (at.x - x) / width));
                self.hold = Hold::Edge { terminal, x: at.x };
                context.cursor(CursorShape::ResizeColumns);
                context.redraw();
            }
            Hold::ScrollBar(terminal) => {
                self.scroll_to_bar(terminal, at);
                context.redraw();
            }
            Hold::Lines { terminal, button, clicks, at: before, .. } => {
                self.hold = Hold::Lines { terminal, button, clicks, at, mods };
                if self.another_cell(terminal, before, at) {
                    self.point(terminal, MouseEvent::Move(Some(button)), at, clicks, mods);
                }
                context.redraw();
            }
            Hold::Nothing => self.hovered(at, mods, context),
        }
    }

    fn another_cell(&self, terminal: TerminalId, before: Point, at: Point) -> bool {
        self.shown(terminal).is_some_and(|shown| shown.grid.spot(before) != shown.grid.spot(at))
    }

    fn hovered(&mut self, at: Point, mods: Mods, context: &mut PartContext<'_>) {
        if self.interaction.pointer_move(self.panel.tree(), at) {
            context.redraw();
        }
        let over_lines = self.interaction.hovered.as_deref().is_some_and(|id| id.starts_with("terminal.pane-"));
        let before = self.pointer.replace(at);
        if self.edge_at(at).is_some() {
            context.cursor(CursorShape::ResizeColumns);
            return;
        }
        let under = self.shown_at(at).filter(|_| over_lines).map(|shown| (shown.terminal, shown.grid));
        let Some((terminal, grid)) = under else {
            if self.link.take().is_some() {
                context.redraw();
            }
            return;
        };
        let changed = before.is_none_or(|before| self.another_cell(terminal, before, at));
        if changed && self.terminals.tabs().active() == Some(terminal) {
            self.point(terminal, MouseEvent::Move(None), at, 0, mods);
        }
        // A link is looked up only with Ctrl, because that asks Windows whether the file is there.
        if !mods.ctrl {
            if self.link.take().is_some() {
                context.redraw();
            }
        } else if changed || self.link.is_none() {
            let link = self.link_at(at);
            if link != self.link {
                self.link = link;
                context.redraw();
            }
        }
        context.cursor(if self.link.is_some() {
            CursorShape::Hand
        } else if grid.on_bar(at) || grid.on_marks(at) {
            CursorShape::Arrow
        } else {
            CursorShape::Text
        });
    }

    /// The button is up. Gives text for the clipboard when the settings copy what is selected.
    pub(crate) fn released(&mut self, at: Point, button: PointerButton, mods: Mods) -> Option<String> {
        if let Hold::Lines { terminal, button: held, clicks, .. } = self.hold {
            if button_of(button) != Some(held) {
                return None;
            }
            self.hold = Hold::Nothing;
            return self.point(terminal, MouseEvent::Release(held), at, clicks, mods);
        }
        self.hold = Hold::Nothing;
        None
    }

    pub(crate) fn wheel(&mut self, at: Point, y: f32, mods: Mods) {
        let Some((terminal, grid)) = self.shown_at(at).map(|shown| (shown.terminal, shown.grid)) else {
            return;
        };
        // What is less than a line is kept for the next turn.
        self.turned += y / WHEEL_LINE;
        let lines = self.turned.trunc();
        self.turned -= lines;
        if lines != 0.0 {
            let spot = grid.spot(at);
            self.terminals.wheel(terminal, lines as i64, spot.row, spot.column, mods);
        }
    }

    /// While the pointer is held above or below the lines, the selection goes on.
    pub(crate) fn scroll_while_selecting(&mut self, frame: &mut PartFrame<'_>) {
        let Hold::Lines { terminal, button: Button::Left, clicks, at, mods } = self.hold else {
            return;
        };
        let Some(area) = self.shown(terminal).map(|shown| shown.grid.area) else {
            return;
        };
        let back = at.y < area.y0;
        if !back && at.y < area.y1 {
            return;
        }
        frame.again = Some(SCROLL);
        if self.scrolled_at.is_none_or(|before| before.elapsed() >= SCROLL) {
            self.scrolled_at = Some(Instant::now());
            let selecting = self.terminals.with_screen(terminal, |screen| {
                let selecting = screen.selected().is_some();
                if selecting {
                    screen.scroll(if back { -2 } else { 2 });
                }
                selecting
            });
            if selecting == Some(true) {
                self.point(terminal, MouseEvent::Move(Some(Button::Left)), at, clicks, mods);
            }
        }
    }

    /// What can be done with the command whose mark was clicked.
    fn command_menu(&self, terminal: TerminalId, spot: Spot) -> Option<Sheet> {
        let line = self.place(terminal, spot)?.line;
        let (id, text, progress, exit) = self.terminals.with_screen(terminal, |screen| {
            let command = screen.commands().find(|command| command.line() == Some(line))?;
            Some((command.id, command.text.clone(), command.progress, command.exit))
        })??;
        let title = match (progress, exit) {
            (Progress::Typing, _) => return None,
            (Progress::Running, _) => "This command runs".to_owned(),
            (_, Some(code)) => format!("This command ended with code {code}"),
            _ => "This command".to_owned(),
        };
        let mut items = Vec::new();
        if let Some(text) = text {
            items.push(Item::new("Run it again", "", Deed::RunAgain(terminal, id)));
            items.push(Item::new("Copy the command", "", Deed::CopyText(text)));
        }
        items.push(Item::new("Copy its output", "", Deed::CopyOutput(terminal, id)));
        Some(Sheet::choose(&title, items))
    }
}
