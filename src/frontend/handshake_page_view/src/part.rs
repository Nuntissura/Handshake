//! A page as a part of the product window.

use handshake_shell_input::KeyInput;
use handshake_shell_part::{OpenTarget, Part, PartAction, PartContext, PartFrame, PartInput, PartText, PartTree, PartWaker, Place};
use handshake_shell_window::Modifiers;
use handshake_shortcuts::{Chord, Command, Context};
use serde_json::Value;
use kumihimo_ui::controls::Mods;

use crate::block::Page;
use crate::view::PageView;

/// A part that shows one page over its whole area. Ids on the page begin with `id` and a dot.
pub fn part(id: &'static str, title: &'static str, place: Place, page: Box<dyn Page>) -> Box<dyn Part> {
    part_up_to(id, title, place, page, f32::INFINITY)
}

/// The same. As a part that is as high as what stands on it, it is at most `most` logical pixels high, and scrolls.
pub fn part_up_to(id: &'static str, title: &'static str, place: Place, page: Box<dyn Page>, most: f32) -> Box<dyn Part> {
    Box::new(PagePart { id, title, place, most, view: PageView::new(&format!("{id}.view"), title, page) })
}

struct PagePart {
    id: &'static str,
    title: &'static str,
    place: Place,
    most: f32,
    view: PageView,
}

impl Part for PagePart {
    fn id(&self) -> &'static str {
        self.id
    }

    fn title(&self) -> String {
        self.title.to_owned()
    }

    fn place(&self) -> Place {
        self.place
    }

    fn height(&self) -> f32 {
        self.view.height().min(self.most)
    }

    fn started(&mut self, waker: PartWaker) {
        self.view.started(waker);
    }

    fn woken(&mut self, context: &mut PartContext<'_>) {
        self.view.woken(context);
    }

    fn person_left(&mut self) {
        self.view.person_left();
    }

    fn draw(&mut self, frame: &mut PartFrame<'_>) {
        self.view.draw(frame.area(), frame.focused, frame);
    }

    fn runs(&self) -> &[&'static str] {
        self.view.runs()
    }

    fn run(&mut self, command: &'static Command, args: Option<&Value>, context: &mut PartContext<'_>) -> bool {
        self.view.run(command, args, context)
    }

    fn key_context(&self) -> Context {
        self.view.key_context()
    }

    fn open(&mut self, target: &OpenTarget, context: &mut PartContext<'_>) -> bool {
        self.view.open(target, context)
    }

    fn records(&self) -> bool {
        self.view.records()
    }

    fn input(&mut self, input: &PartInput<'_>, context: &mut PartContext<'_>) {
        self.view.input(input, context);
    }

    fn text_focus(&self) -> Option<PartText> {
        self.view.text_focus()
    }

    fn accessibility(&self, tree: &mut PartTree) {
        self.view.accessibility(tree);
    }

    fn action(&mut self, action: &PartAction<'_>, context: &mut PartContext<'_>) {
        self.view.action(action, context);
    }
}

/// None for a modifier alone. Keys with the Windows key belong to Windows and do not come here.
pub(crate) fn chord_of(key: &KeyInput, mods: Mods) -> Option<Chord> {
    let held = Modifiers { shift: mods.shift, control: mods.command, alt: mods.alt, ..Modifiers::default() };
    handshake_window_keys::press(key, held).map(|press| press.chord)
}
