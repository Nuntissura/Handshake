//! What stands in the place of the text for a file that is a table, a picture, sound, video, or something else.

mod bytes;
mod picture;
mod player;
mod shown;
mod strip;

use std::path::Path;
use std::sync::Arc;

use handshake_code_documents::viewer::Viewer;
use handshake_code_documents::{FileId, OpenFiles};
use handshake_code_tools::CsvPage;
use handshake_media_files::Wake;
use handshake_page_view::PageView;
use handshake_shell_part::accessibility::accesskit::{Node, Rect as Bounds, Role};
use handshake_shell_part::accessibility::SemanticNode;
use handshake_shell_part::shortcuts::Context;
use handshake_shell_part::{node_key, PartAction, PartContext, PartFrame, PartInput, PartText, PartTree, PartWaker};
use kumihimo_ui::display::{ImageId, Prim};
use kumihimo_ui::geom::{Point, Rect};
use kumihimo_ui::paint::ImageRef;
use kumihimo_ui::tokens::{ColorToken, TextToken};

use bytes::BytesPage;
use picture::PictureView;
use player::PlayerView;

/// The height of the buttons under a picture or a video.
const STRIP: f32 = 40.0;
const SHOWN: &str = "text.view.shown";

enum Kind {
    Picture(PictureView),
    Player(PlayerView),
    Page(PageView),
}

/// The view of one open file.
pub(crate) struct FileView {
    name: String,
    viewer: Viewer,
    /// Which reading of the file it shows.
    read: u64,
    kind: Kind,
}

impl FileView {
    /// `None` for what is shown as text.
    pub fn open(files: &OpenFiles, id: FileId, viewer: Viewer, waker: &PartWaker) -> Option<Self> {
        let file = files.file(id)?;
        let wake = || -> Wake {
            let waker = waker.clone();
            Arc::new(move || waker.wake())
        };
        let page = |name: &str, page| {
            let mut view = PageView::new("text.view", name, page);
            view.started(waker.clone());
            Kind::Page(view)
        };
        let path: &Path = file.path.as_deref()?;
        let kind = match viewer {
            Viewer::Text => return None,
            Viewer::Table => page("Table", Box::new(CsvPage::new(files.clone(), id))),
            Viewer::Picture => Kind::Picture(PictureView::open(path, wake())),
            Viewer::Sound | Viewer::Video => Kind::Player(PlayerView::open(path, viewer == Viewer::Video, wake())),
            Viewer::Bytes => page("Bytes", Box::new(BytesPage::open(path))),
        };
        Some(Self { name: file.name, viewer, read: file.read, kind })
    }

    /// It shows this kind of this reading of the file. A table follows the text by itself.
    pub fn is_of(&self, viewer: Viewer, read: u64) -> bool {
        self.viewer == viewer && (self.read == read || viewer == Viewer::Table)
    }

    pub fn draw(&mut self, area: Rect, frame: &mut PartFrame<'_>) {
        match &mut self.kind {
            Kind::Picture(view) => view.draw(area, &self.name, frame),
            Kind::Player(view) => view.draw(area, &self.name, frame),
            Kind::Page(view) => view.draw(area, frame.focused, frame),
        }
    }

    pub fn input(&mut self, input: &PartInput<'_>, context: &mut PartContext<'_>) {
        match &mut self.kind {
            Kind::Picture(view) => {
                view.input(input);
                context.redraw();
            }
            Kind::Player(view) => {
                // A slider that is held wants every move of the pointer.
                if view.holds() || !matches!(input, PartInput::PointerLeft) {
                    view.input(input);
                }
                context.redraw();
            }
            Kind::Page(view) => {
                view.input(input, context);
            }
        }
    }

    pub fn text_focus(&self) -> Option<PartText> {
        match &self.kind {
            Kind::Page(view) => view.text_focus(),
            _ => None,
        }
    }

    pub fn key_context(&self) -> Context {
        match &self.kind {
            Kind::Page(view) => view.key_context(),
            _ => Context::default(),
        }
    }

    pub fn accessibility(&self, tree: &mut PartTree) {
        match &self.kind {
            Kind::Picture(view) => view.accessibility(&self.name, tree),
            Kind::Player(view) => view.accessibility(&self.name, tree),
            Kind::Page(view) => view.accessibility(tree),
        }
    }

    pub fn action(&mut self, action: &PartAction<'_>, context: &mut PartContext<'_>) -> bool {
        match &mut self.kind {
            Kind::Picture(view) => view.action(action),
            Kind::Player(view) => view.action(action),
            Kind::Page(view) => view.action(action, context),
        }
    }

    pub fn image(&self, image: ImageId) -> Option<ImageRef<'_>> {
        match &self.kind {
            Kind::Picture(view) => view.image(image),
            Kind::Player(view) => view.image(image),
            Kind::Page(_) => None,
        }
    }
}

/// One line in the middle of `area`.
fn message(words: &str, area: Rect, frame: &mut PartFrame<'_>) {
    let token = TextToken::Body;
    let words = frame.text.ellipsize_middle(words, token, 0, (area.w() - 32.0).max(1.0));
    let Ok(line) = frame.text.shape(&words, token, 0) else { return };
    let origin = Point { x: area.x0 + ((area.w() - line.width) / 2.0).max(0.0), y: (area.y0 + area.y1) / 2.0 };
    let color = frame.design.color(ColorToken::TextSecondary);
    frame.list.push(Prim::Glyphs { origin, token, glyphs: line.glyphs.clone(), color });
}

/// The picture itself, for assistive tools.
fn name_node(what: &str, name: &str, area: Rect, tree: &mut PartTree) {
    let mut node = Node::new(Role::Image);
    node.set_label(format!("{what} {name}"));
    node.set_author_id(SHOWN);
    node.set_bounds(Bounds::new(area.x0.into(), area.y0.into(), area.x1.into(), area.y1.into()));
    tree.add(None, SemanticNode::new(node_key(SHOWN), node));
}
