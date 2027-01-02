//! What the window gives the part and asks of it.

use std::time::Instant;

use handshake_shell_accessibility::accesskit::Action;
use handshake_shell_input::{CaretPlace, LogicalRect};
use handshake_shell_part::kumihimo::composition::CompositionEvent;
use handshake_shell_part::shortcuts::{Command, Context};
use handshake_shell_part::{
    Closing, OpenTarget, Part, PartAction, PartContext, PartFrame, PartInput, PartText, PartTree, PartWaker, node_key,
};
use handshake_shell_window::{Origin, PointerButton};
use handshake_terminal_panel::TerminalId;
use kumihimo_ui::geom::Rect;
use serde_json::Value as Json;

use crate::deed::{Asks, Deed};
use crate::pane::{Hold, mods_of};
use crate::sheet::Sheet;
use crate::terminal::TerminalPart;

fn by_person(origin: Origin) -> bool {
    !matches!(origin, Origin::ModelAction(_))
}

impl TerminalPart {
    /// A button, a tab or a suggestion was clicked, or an assistive tool asked for it.
    fn pressed(&mut self, id: &str, context: &mut PartContext<'_>) {
        let Some(name) = id.strip_prefix("terminal.") else {
            return;
        };
        let numbered = name.rsplit_once('-').and_then(|(name, number)| Some((name, number.parse().ok()?)));
        let (name, number): (&str, u64) = numbered.unwrap_or((name, 0));
        let terminal = TerminalId(number);
        let deed = match name {
            "new" | "first" => Deed::New(None),
            "shells" => Deed::Ask(Asks::Shells),
            "split" => Deed::Split,
            "find" => Deed::Ask(Asks::Find),
            "list" => Deed::Ask(Asks::Terminals),
            "menu" => {
                self.link = None;
                Deed::Ask(Asks::Menu)
            }
            "tab" | "pane" => Deed::Show(terminal),
            "close" => Deed::Close { terminal, sure: false },
            "restart" => Deed::Restart(terminal),
            "take" => Deed::TakeOver(terminal),
            "give" => Deed::GiveBack(terminal),
            "above" => {
                self.terminals.with_screen(terminal, |screen| {
                    if let Some(line) = screen.command_above_view().and_then(|command| command.line()) {
                        screen.show_from(line);
                    }
                });
                return;
            }
            "suggestion" => {
                self.take_suggestion(number as usize);
                return;
            }
            _ => return,
        };
        self.done(deed, context);
    }

    /// The pointer while a sheet is open. True: it was for the sheet.
    fn pointer_for_sheet(&mut self, input: &PartInput<'_>, context: &mut PartContext<'_>) -> bool {
        let Some(sheet) = &mut self.sheet else {
            return false;
        };
        match input {
            PartInput::PointerDown { at, .. } if !sheet.contains(*at) => {
                if sheet.is_find() {
                    self.sheet_has_keys = false;
                    return false;
                }
                self.close_sheet();
                true
            }
            PartInput::PointerDown { .. } => {
                self.sheet_has_keys = true;
                sheet.input(input, context);
                true
            }
            PartInput::PointerUp { at, .. } | PartInput::PointerMoved { at, .. } if self.hold == Hold::Nothing => {
                sheet.input(input, context);
                !sheet.is_find() || sheet.contains(*at)
            }
            PartInput::Wheel { at, .. } if sheet.contains(*at) || !sheet.is_find() => {
                sheet.input(input, context);
                true
            }
            _ => false,
        }
    }

    fn take_input(&mut self, input: &PartInput<'_>, context: &mut PartContext<'_>) {
        let pointer = matches!(
            input,
            PartInput::PointerMoved { .. }
                | PartInput::PointerDown { .. }
                | PartInput::PointerUp { .. }
                | PartInput::Wheel { .. }
        );
        if pointer && self.pointer_for_sheet(input, context) {
            return;
        }
        if matches!(input, PartInput::Key { .. } | PartInput::Text(_) | PartInput::Compose { .. }) {
            self.said = None;
            self.typed_at = Instant::now();
            if self.sheet_has_keys {
                if self.sheet.as_mut().is_some_and(|sheet| !sheet.input(input, context)) {
                    self.close_sheet();
                }
                return;
            }
        }
        match input {
            PartInput::Focus(focused) => {
                self.focused = *focused;
                if !focused {
                    self.suggestions = None;
                    self.interaction.pressed = None;
                    self.hold = Hold::Nothing;
                }
            }
            PartInput::Key { key, mods, exact, .. } => self.key(*key, &exact.logical, *mods, context),
            PartInput::Text(text) => self.text(text),
            PartInput::Compose { change, .. } => match change {
                CompositionEvent::Preedit { text, .. } => self.composing.clone_from(text),
                CompositionEvent::Commit(text) => {
                    self.composing.clear();
                    self.text(text);
                }
                _ => self.composing.clear(),
            },
            PartInput::PointerMoved { at, mods } => self.moved(*at, mods_of(*mods), context),
            PartInput::PointerLeft => {
                self.pointer = None;
                let (hovered, link) = (self.interaction.hovered.take(), self.link.take());
                if hovered.is_some() || link.is_some() {
                    context.redraw();
                }
            }
            PartInput::PointerDown { at, button, clicks, mods } => {
                self.interaction.pointer_down(self.panel.tree(), *at);
                let pressed = self.interaction.pressed.as_deref();
                let on_lines = pressed.is_none_or(|id| id.starts_with("terminal.pane-"));
                if on_lines || *button != PointerButton::Primary {
                    self.interaction.pressed = None;
                    self.suggestions = None;
                    self.press(*at, *button, *clicks, mods_of(*mods), context);
                }
            }
            PartInput::PointerUp { at, button, mods } => {
                let copied = self.released(*at, *button, mods_of(*mods));
                self.copy(copied, context);
                if *button == PointerButton::Primary {
                    if let Some(id) = self.interaction.pointer_up(self.panel.tree(), *at) {
                        self.pressed(&id, context);
                    }
                }
            }
            PartInput::Wheel { at, y, mods, .. } => self.wheel(*at, *y, mods_of(*mods)),
            PartInput::Files { at, paths } => {
                let under = self.shown.iter().find(|shown| shown.grid.area.contains(*at));
                let under = under.map(|shown| shown.terminal).or_else(|| self.terminals.tabs().active());
                if let Some(terminal) = under {
                    self.done(Deed::Show(terminal), context);
                    let problem = match self.terminals.drop_files(terminal, paths) {
                        Ok(true) => None,
                        Ok(false) => Some("The file names cannot be typed in this terminal."),
                        Err(_) => Some("This shell has no safe way to write the name of one of the files."),
                    };
                    self.said = problem.map(str::to_owned);
                }
            }
            _ => {}
        }
    }
}

impl Part for TerminalPart {
    fn id(&self) -> &'static str {
        crate::ID
    }

    fn title(&self) -> String {
        "Terminal".to_owned()
    }

    fn started(&mut self, waker: PartWaker) {
        self.door.started(waker);
    }

    fn woken(&mut self, _: &mut PartContext<'_>) {
        // Also while it is hidden: shells have to end when the person signs out.
        self.take_orders();
    }

    fn backend_changed(&mut self, context: &mut PartContext<'_>) {
        self.follow_sign_in(context.backend);
        self.take_orders();
    }

    fn draw(&mut self, frame: &mut PartFrame<'_>) {
        self.size = frame.size;
        self.draw_all(frame);
    }

    fn input(&mut self, input: &PartInput<'_>, context: &mut PartContext<'_>) {
        if !by_person(context.origin) {
            return;
        }
        if matches!(input, PartInput::Key { .. } | PartInput::PointerDown { .. }) {
            let text = self.to_copy.take();
            self.copy(text, context);
        }
        self.take_input(input, context);
        self.take_from_sheet(context);
        self.tell_focus();
    }

    fn text_focus(&self) -> Option<PartText> {
        if let Some(sheet) = self.sheet.as_ref().filter(|_| self.sheet_has_keys) {
            return sheet.text_focus();
        }
        let TerminalId(number) = self.terminals.tabs().active()?;
        let shown = self.shown.iter().find(|shown| shown.terminal == TerminalId(number))?;
        let rect = |rect: Rect| LogicalRect {
            x: rect.x0.into(),
            y: rect.y0.into(),
            width: rect.w().into(),
            height: rect.h().into(),
        };
        let area = shown.grid.area;
        // The caret is given where it is shown, so as content that is scrolled by the place of the pane.
        let (scroll_x, scroll_y) = (area.x0.into(), area.y0.into());
        let caret = CaretPlace { viewport: rect(area), caret: rect(shown.cursor), scroll_x, scroll_y };
        Some(PartText { field: node_key(&format!("terminal.pane-{number}")), accepts_ime: true, caret })
    }

    fn accessibility(&self, tree: &mut PartTree) {
        tree.panel(&self.panel.semantic(2_000));
        if let Some(sheet) = &self.sheet {
            sheet.accessibility(tree);
        }
    }

    fn action(&mut self, action: &PartAction<'_>, context: &mut PartContext<'_>) {
        if !by_person(context.origin) {
            return;
        }
        if self.sheet.as_mut().is_some_and(|sheet| sheet.action(action, context)) {
            self.take_from_sheet(context);
            return;
        }
        let tree = self.panel.tree();
        let mut ids = tree.preorder().into_iter().map(|id| &tree.get(id).author_id).filter(|id| !id.is_empty());
        let id = ids.find(|id| action.is_for(id)).cloned();
        if let Some(id) = id.filter(|_| matches!(action.action, Action::Click | Action::Focus)) {
            self.pressed(&id, context);
        }
    }

    fn runs(&self) -> &[&'static str] {
        &[
            "toggle_terminal",
            "new_terminal",
            "new_terminal_with_profile",
            "split_terminal",
            "close_terminal",
            "rename_terminal",
            "next_terminal",
            "previous_terminal",
            "next_terminal_pane",
            "previous_terminal_pane",
            "copy_in_terminal",
            "paste_in_terminal",
            "terminal_select_all",
            "find_in_terminal",
            "terminal_scroll_up",
            "terminal_scroll_down",
            "terminal_previous_command",
            "terminal_next_command",
            "run_recent_command",
            "go_to_recent_folder",
            "terminal_suggestions",
            "open_outside_terminal",
        ]
    }

    /// A new terminal in this folder. Only for the person, as everything that starts a shell here.
    fn open(&mut self, target: &OpenTarget, context: &mut PartContext<'_>) -> bool {
        let OpenTarget::Terminal { folder } = target else { return false };
        if !by_person(context.origin) {
            return false;
        }
        self.said = None;
        TerminalPart::open(self, None, Some(folder.clone()));
        true
    }

    fn key_context(&self) -> Context {
        if self.sheet_has_keys {
            let find = self.sheet.as_ref().is_some_and(Sheet::is_find);
            return Context::of(if find { &["findInputFocussed", "inputFocus"] } else { &["inQuickOpen", "inputFocus"] });
        }
        let tabs = self.terminals.tabs();
        let mut names = vec!["terminalFocus"];
        if tabs.all().get(tabs.active_index()).is_some_and(|tab| tab.panes.len() > 1) {
            names.push("terminalSplitPaneActive");
        }
        let selected = |front| self.terminals.with_screen(front, |screen| screen.selected().is_some());
        if tabs.active().and_then(selected) == Some(true) {
            names.push("terminalTextSelected");
        }
        Context::of(&names)
    }

    fn run(&mut self, command: &'static Command, _: Option<&Json>, context: &mut PartContext<'_>) -> bool {
        if !by_person(context.origin) {
            return false;
        }
        let front = self.terminals.tabs().active();
        let full_screen = |front| self.terminals.with_screen(front, |screen| screen.modes().alternate_screen);
        let full_screen = front.and_then(full_screen) == Some(true);
        let deed = match (command.name, front) {
            ("toggle_terminal", _) => Deed::Nothing,
            ("new_terminal", _) => Deed::New(None),
            ("new_terminal_with_profile", _) => Deed::Ask(Asks::Shells),
            ("open_outside_terminal", _) => Deed::Ask(Asks::OutsideShells),
            (_, None) => return false,
            ("split_terminal", _) => Deed::Split,
            ("close_terminal", Some(terminal)) => Deed::Close { terminal, sure: false },
            ("rename_terminal", _) => Deed::Ask(Asks::Name),
            ("next_terminal", _) => Deed::NextTab { back: false },
            ("previous_terminal", _) => Deed::NextTab { back: true },
            ("next_terminal_pane", _) => Deed::NextPane { back: false },
            ("previous_terminal_pane", _) => Deed::NextPane { back: true },
            ("copy_in_terminal", _) => Deed::Copy,
            ("paste_in_terminal", _) => Deed::Paste,
            ("terminal_select_all", _) => Deed::SelectAll,
            ("run_recent_command", _) => Deed::Ask(Asks::RecentCommands),
            ("go_to_recent_folder", _) => Deed::Ask(Asks::RecentFolders),
            // A program over the whole screen has its own use for these keys.
            _ if full_screen => return false,
            ("find_in_terminal", _) => Deed::Ask(Asks::Find),
            ("terminal_scroll_up", _) => Deed::ScrollPage { back: true },
            ("terminal_scroll_down", _) => Deed::ScrollPage { back: false },
            ("terminal_previous_command", _) => Deed::JumpToCommand { back: true },
            ("terminal_next_command", _) => Deed::JumpToCommand { back: false },
            ("terminal_suggestions", Some(front)) if self.terminals.suggestions(front).is_some() => Deed::Suggest,
            _ => return false,
        };
        (self.said, self.typed_at) = (None, Instant::now());
        if !self.focused {
            context.show(crate::ID);
        }
        self.done(deed, context);
        self.take_from_sheet(context);
        self.tell_focus();
        true
    }

    fn closing(&mut self) -> Closing {
        self.close_asked()
    }
}
