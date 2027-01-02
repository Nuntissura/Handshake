//! The part of the window, with its two pages.

use std::cell::RefCell;
use std::rc::Rc;

use handshake_page_view::{Act, Actor, Block, Page, PageView};
use handshake_shell_part::kumihimo::controls::Key;
use handshake_shell_part::kumihimo::geom::Rect;
use handshake_shell_part::shortcuts::{Command, Context};
use handshake_shell_part::{Part, PartAction, PartContext, PartFrame, PartInput, PartText, PartTree, PartWaker};

use crate::host::Host;
use crate::margin::Margin;
use crate::screen::{button, id, only_person, Screen, Tab};
use crate::{changes, conflict, difference, history, new, refs};

/// For `PartContext::show`.
pub const PART: &str = "source-control";
const SHOW: &str = "show_source_control";
/// Narrower than this, the second page stands under the first.
const WIDE: f32 = 860.0;

/// The part, and what the code editor asks.
pub fn part(host: Box<dyn Host>) -> (Box<dyn Part>, Margin) {
    let screen = Rc::new(RefCell::new(Screen::new(host)));
    let first = PageView::new("source-control.changes-view", "Changes", Box::new(ChangesPage(screen.clone())));
    let second = PageView::new("source-control.detail-view", "Details", Box::new(DetailPage(screen.clone())));
    let margin = Margin(screen.clone());
    let views = [first.beside_another(), second.beside_another()];
    (Box::new(SourceControlPart { screen, views, at: 0, holds: None }), margin)
}

struct ChangesPage(Rc<RefCell<Screen>>);

impl Page for ChangesPage {
    fn blocks(&self) -> Vec<Block> {
        changes::blocks(&self.0.borrow())
    }

    fn act(&mut self, act: Act, by: Actor) -> Result<(), String> {
        let mut screen = self.0.borrow_mut();
        // A model may look around; the message and every button belong to the person.
        let looks = match &act {
            Act::Press(pressed) => *pressed == id("look") || *pressed == id("to-new"),
            Act::Type(..) | Act::Enter(_) => false,
            _ => true,
        };
        if !looks {
            only_person(by)?;
        }
        if let Act::Move(list, row) | Act::Pick(list, row) = &act {
            screen.set_row(list, *row);
        }
        changes::act(&mut screen, &act)
    }
}

const TABS: [(Tab, &str, &str); 11] = [
    (Tab::Difference, "tab.difference", "Differences"),
    (Tab::Conflict, "tab.conflict", "Conflict"),
    (Tab::History, "tab.history", "History"),
    (Tab::FileHistory, "tab.file", "File history"),
    (Tab::Branches, "tab.branches", "Branches"),
    (Tab::Tags, "tab.tags", "Tags"),
    (Tab::Stashes, "tab.stashes", "Stashes"),
    (Tab::Worktrees, "tab.worktrees", "Worktrees"),
    (Tab::Remotes, "tab.remotes", "Remotes"),
    (Tab::New, "tab.new", "New repository"),
    (Tab::Output, "tab.output", "Git output"),
];

/// Buttons that only look.
const LOOKS: [&str; 11] = [
    "lines.history",
    "lines.line-history",
    "commit.open",
    "commit.compare",
    "commit.more",
    "commit.more-of-file",
    "commit.close",
    "commit.close-compared",
    "branch.compare",
    "stash.open",
    "new.output",
];

struct DetailPage(Rc<RefCell<Screen>>);

impl Page for DetailPage {
    fn blocks(&self) -> Vec<Block> {
        let screen = self.0.borrow();
        // A tab without anything to show is left out, but for the one that is open.
        let has = |tab: Tab| match tab {
            Tab::Conflict => screen.conflict.is_some(),
            Tab::FileHistory => screen.history_of.is_some(),
            Tab::New | Tab::Output => true,
            _ => screen.view().is_some(),
        };
        let tabs = TABS.iter().filter(|(tab, ..)| *tab == screen.tab || has(*tab)).map(|(tab, name, label)| {
            handshake_page_view::Button { on: Some(*tab == screen.tab), ..button(name, label, None) }
        });
        let mut blocks = vec![Block::Buttons(tabs.collect())];
        blocks.extend(match screen.tab {
            Tab::Difference => difference::blocks(&screen),
            Tab::Conflict => conflict::blocks(&screen),
            Tab::History => history::graph(&screen),
            Tab::FileHistory => history::of_file(&screen),
            Tab::Branches => refs::branches(&screen),
            Tab::Tags => refs::tags(&screen),
            Tab::Stashes => refs::stashes(&screen),
            Tab::Worktrees => refs::worktrees(&screen),
            Tab::Remotes => refs::remotes(&screen),
            Tab::New => new::blocks(&screen),
            Tab::Output => new::output(&screen),
        });
        blocks
    }

    fn act(&mut self, act: Act, by: Actor) -> Result<(), String> {
        let mut screen = self.0.borrow_mut();
        if let Act::Press(pressed) = &act {
            if let Some((tab, ..)) = TABS.iter().find(|(_, name, _)| *pressed == id(name)) {
                screen.show(*tab);
                return Ok(());
            }
        }
        let looks = match &act {
            Act::Press(pressed) => LOOKS.iter().any(|look| *pressed == id(look)),
            Act::Pick(..) | Act::Move(..) | Act::Sort(..) => true,
            _ => false,
        };
        if !looks {
            only_person(by)?;
        }
        match &act {
            Act::Move(list, row) | Act::Pick(list, row) => screen.set_row(list, *row),
            Act::Type(typed, text) => {
                if let Some(key) = FIELDS.iter().find(|key| *typed == id(key)) {
                    screen.fields.insert(key, text.clone());
                    return Ok(());
                }
            }
            _ => {}
        }
        match screen.tab {
            Tab::Difference => difference::act(&mut screen, &act),
            Tab::Conflict => conflict::act(&mut screen, &act)?,
            Tab::History | Tab::FileHistory => history::act(&mut screen, &act),
            // A stash or comparison can be open there, which is shown as in the history.
            Tab::Branches | Tab::Tags | Tab::Stashes | Tab::Worktrees | Tab::Remotes => {
                refs::act(&mut screen, &act)?;
                history::act(&mut screen, &act);
            }
            Tab::New | Tab::Output => new::act(&mut screen, &act)?,
        }
        Ok(())
    }
}

const FIELDS: [&str; 8] = [
    "tag.message",
    "stash.message",
    "worktree.branch",
    "worktree.folder",
    "remote.name",
    "remote.url",
    "new.url",
    "new.name",
];

struct SourceControlPart {
    screen: Rc<RefCell<Screen>>,
    views: [PageView; 2],
    /// The one with the keyboard.
    at: usize,
    /// Where a button of the pointer went down: until it is up, that one gets the pointer.
    holds: Option<usize>,
}

impl SourceControlPart {
    fn view_at(&self, at: handshake_shell_part::kumihimo::geom::Point) -> usize {
        usize::from(self.views[1].contains(at))
    }
}

impl Part for SourceControlPart {
    fn id(&self) -> &'static str {
        PART
    }

    fn title(&self) -> String {
        match self.screen.borrow().git.count() {
            0 => "Source control".to_owned(),
            count => format!("Source control ({count})"),
        }
    }

    fn started(&mut self, waker: PartWaker) {
        self.screen.borrow_mut().host.started(waker.clone());
        for view in &mut self.views {
            view.started(waker.clone());
        }
    }

    fn woken(&mut self, context: &mut PartContext<'_>) {
        // Also while the part is not shown: the code editor asks it for its margin.
        if self.screen.borrow_mut().take_news() {
            context.redraw();
        }
    }

    fn person_left(&mut self) {
        self.screen.borrow_mut().person_left();
        for view in &mut self.views {
            view.person_left();
        }
    }

    fn draw(&mut self, frame: &mut PartFrame<'_>) {
        self.screen.borrow_mut().take_news();
        let (width, height) = frame.size;
        let areas = if width >= WIDE {
            let left = (width * 0.42).min(560.0);
            [Rect::xywh(0.0, 0.0, left, height), Rect::xywh(left, 0.0, width - left, height)]
        } else {
            let top = height * 0.55;
            [Rect::xywh(0.0, 0.0, width, top), Rect::xywh(0.0, top, width, height - top)]
        };
        for (at, (view, area)) in self.views.iter_mut().zip(areas).enumerate() {
            view.draw(area, frame.focused && self.at == at, frame);
        }
    }

    fn input(&mut self, input: &PartInput<'_>, context: &mut PartContext<'_>) {
        let to = match input {
            PartInput::PointerDown { at, .. } => {
                self.at = self.view_at(*at);
                self.holds = Some(self.at);
                self.at
            }
            PartInput::PointerUp { at, .. } => self.holds.take().unwrap_or(self.view_at(*at)),
            PartInput::PointerMoved { at, .. } | PartInput::Wheel { at, .. } => {
                let to = self.holds.unwrap_or(self.view_at(*at));
                // The other one no longer has the pointer over it.
                self.views[1 - to].input(&PartInput::PointerLeft, context);
                to
            }
            PartInput::PointerLeft | PartInput::Focus(_) => {
                self.views[0].input(input, context);
                1
            }
            _ => self.at,
        };
        let taken = self.views[to].input(input, context);
        if let (PartInput::Key { key: Some(Key::Tab), mods, .. }, false) = (input, taken) {
            self.at = 1 - self.at;
            self.views[self.at].enter(mods.shift);
        }
    }

    fn text_focus(&self) -> Option<PartText> {
        self.views[self.at].text_focus()
    }

    fn accessibility(&self, tree: &mut PartTree) {
        for view in &self.views {
            view.accessibility(tree);
        }
    }

    fn action(&mut self, action: &PartAction<'_>, context: &mut PartContext<'_>) {
        self.at = usize::from(!self.views[0].action(action, context));
        if self.at == 1 {
            self.views[1].action(action, context);
        }
    }

    fn runs(&self) -> &[&'static str] {
        &[SHOW]
    }

    fn key_context(&self) -> Context {
        self.views[self.at].key_context()
    }

    fn run(&mut self, command: &'static Command, _: Option<&serde_json::Value>, context: &mut PartContext<'_>) -> bool {
        if command.name != SHOW {
            return false;
        }
        context.show(PART);
        true
    }
}
