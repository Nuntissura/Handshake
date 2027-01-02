//! One embed between the lines of a note.

use handshake_embed_views_model::{Embed, EmbedAct, Failure, Shown, Tile, View, ALBUM_COLUMNS, ALBUM_GAP};
use kumihimo_ui::design::{Design, MetricToken as M};
use kumihimo_ui::display::DisplayList;
use kumihimo_ui::geom::Point;
use kumihimo_ui::semantic::Semantic;
use kumihimo_ui::text::Text;
use kumihimo_ui::tokens::{ColorToken, TextToken};
use kumihimo_ui::tree::{Align, Builder, LayoutSpec, Node, Paint, Role, Size, Tree};
use kumihimo_ui::widgets::button;

use crate::nodes::{card, column, label, lay, picture, row, words, Laid};
use crate::note::lay_lines;
use crate::{Around, Drawn};

/// More than any embed is high; the drawing says how high it is.
const HIGHEST: f32 = 1_000_000.0;

#[derive(PartialEq)]
struct Made {
    embed: Embed,
    id: String,
    width: f32,
    read_only: bool,
    scale: f32,
    design: u64,
    epoch: u64,
}

/// The text of an embed, laid out.
#[derive(Default)]
struct Texts {
    hint: Option<Laid>,
    /// What is said instead of the thing, or below it.
    message: Option<(String, Laid)>,
    note: Option<(String, Laid)>,
}

#[derive(Default)]
pub struct EmbedRow {
    drawn: Drawn<EmbedAct>,
    made: Option<Made>,
    texts: Texts,
    height: f32,
}

impl EmbedRow {
    /// Gives the height, all in logical pixels. Call it in every frame that shows the embed; it is quick when nothing
    /// changed. `read_only`: the reader cannot take it out of the note.
    pub fn lay_out(&mut self, embed: &Embed, width: f32, read_only: bool, around: &Around<'_>, text: &mut Text) -> f32 {
        let width = width.max(1.0);
        let same = self.made.as_ref().is_some_and(|made| {
            made.width == width
                && made.read_only == read_only
                && made.scale == around.scale.get()
                && made.design == around.design.fingerprint()
                && made.epoch == text.epoch()
                && made.id == around.id
                && made.embed == *embed
        });
        if !same {
            self.texts = lay_texts(embed, width, around.design, text);
            self.drawn.acts = acts(embed, read_only, around.id);
            self.drawn.revision += 1;
            self.made = Some(Made {
                embed: embed.clone(),
                id: around.id.to_owned(),
                width,
                read_only,
                scale: around.scale.get(),
                design: around.design.fingerprint(),
                epoch: text.epoch(),
            });
        }
        let mut drawn = std::mem::take(&mut self.drawn);
        let (texts, acts) = (&self.texts, drawn.acts.clone());
        let has = |act: EmbedAct| acts.iter().any(|(_, found)| *found == act);
        let view = Builds { id: around.id, embed, width, texts, has: &has };
        drawn.update(around, (width, HIGHEST), text, |b| view.build(b));
        let tree = drawn.panel.tree();
        let content = (!tree.is_empty()).then(|| tree.get(tree.root()).children.first().copied()).flatten();
        self.height = content.map_or(0.0, |content| tree.get(content).bounds.y1);
        self.drawn = drawn;
        self.height
    }

    /// Draws what was laid out, with its top left corner at `at`.
    pub fn draw(&self, at: Point, list: &mut DisplayList) {
        self.drawn.draw(at, list);
    }

    /// For the pointer and the keyboard, with places measured from the top left corner of the embed.
    pub fn tree(&self) -> &Tree {
        self.drawn.panel.tree()
    }

    /// What a click, or Enter, on the control with this author id does.
    pub fn act(&self, author_id: &str) -> Option<EmbedAct> {
        self.drawn.act(author_id)
    }

    /// The same for the number of a node, as assistive tools name it.
    pub fn act_of_node(&self, node: u64) -> Option<EmbedAct> {
        self.drawn.act_of_node(node)
    }

    /// For assistive tools, with the embed at `at` of the page.
    pub fn semantic(&self, at: Point) -> Semantic {
        self.drawn.semantic(at)
    }
}

fn picture_id(id: &str, at: usize) -> String {
    format!("{id}.embed-picture-{at}")
}

fn failures(shown: &Shown) -> Vec<&Failure> {
    fn of(view: &View) -> Option<&Failure> {
        if let View::Failed(failure) = view { Some(failure) } else { None }
    }
    match shown {
        Shown::Failed(failure) => vec![failure],
        Shown::Video(view) => of(view).into_iter().collect(),
        Shown::Album(tiles) => tiles.iter().filter_map(|tile| of(&tile.view)).collect(),
        Shown::Slideshow { tile, .. } => of(&tile.view).into_iter().collect(),
        _ => Vec::new(),
    }
}

/// The controls that the embed has now.
fn acts(embed: &Embed, read_only: bool, id: &str) -> Vec<(String, EmbedAct)> {
    let mut acts = Vec::new();
    let mut add = |name: &str, act| acts.push((format!("{id}.{name}"), act));
    let ready = |tile: &Tile| matches!(tile.view, View::Ready(_));
    match &embed.shown {
        Shown::Picture(_) => acts.push((picture_id(id, 0), EmbedAct::Enlarge(0))),
        Shown::Album(tiles) => {
            let shown = tiles.iter().enumerate().filter(|(_, tile)| ready(tile));
            acts.extend(shown.map(|(at, _)| (picture_id(id, at), EmbedAct::Enlarge(at))));
        }
        Shown::Slideshow { at, count, tile } => {
            if *count > 1 {
                add("embed-previous", EmbedAct::Previous);
                add("embed-next", EmbedAct::Next);
            }
            if ready(tile) {
                acts.push((picture_id(id, 0), EmbedAct::Enlarge(*at)));
            }
        }
        Shown::Video(_) | Shown::Note { .. } | Shown::File | Shown::Web => add("embed-open", EmbedAct::Open),
        Shown::Loading | Shown::Failed(_) => {}
    }
    let mut add = |name: &str, act| acts.push((format!("{id}.{name}"), act));
    if failures(&embed.shown).iter().any(|failure| failure.retry) {
        add("embed-retry", EmbedAct::Retry);
    }
    if !read_only && matches!(embed.shown, Shown::Failed(_) | Shown::Note { .. }) {
        add("embed-remove", EmbedAct::Remove);
    }
    acts
}

fn lay_texts(embed: &Embed, width: f32, design: &Design, text: &mut Text) -> Texts {
    let inside = width - 2.0 * design.metric(M::SpacingS5);
    let quiet = ColorToken::TextSecondary;
    let hint = embed.hint.as_ref().map(|hint| lay(text, design, hint, TextToken::Caption, quiet, inside));
    let (message, color) = match &embed.shown {
        Shown::Loading => (Some(format!("Loading {}", embed.name)), quiet),
        Shown::Web => (Some("A picture on the web. Showing this note does not load it.".to_owned()), quiet),
        Shown::Note { lines, .. } if lines.is_empty() => (Some("This note is empty.".to_owned()), quiet),
        Shown::Note { more: true, .. } => (Some("The note goes on. Open it to read the rest.".to_owned()), quiet),
        shown => {
            let mut said: Vec<&str> = failures(shown).into_iter().map(|failure| failure.why.as_str()).collect();
            said.dedup();
            ((!said.is_empty()).then(|| said.join("\n")), ColorToken::StatusError)
        }
    };
    let message = message.map(|said| {
        let laid = lay(text, design, &said, TextToken::Body, color, inside);
        (said, laid)
    });
    let note = match &embed.shown {
        Shown::Note { lines, .. } if !lines.is_empty() => {
            let read: Vec<&str> = lines.iter().map(|line| line.text.as_str()).collect();
            Some((read.join("\n"), lay_lines(text, design, lines, inside)))
        }
        _ => None,
    };
    Texts { hint, message, note }
}

struct Builds<'a> {
    id: &'a str,
    embed: &'a Embed,
    width: f32,
    texts: &'a Texts,
    has: &'a dyn Fn(EmbedAct) -> bool,
}

impl Builds<'_> {
    fn build(&self, b: &mut Builder<'_>) {
        let whole = column(b);
        b.begin(Node::new(format!("{}.embed", self.id), Role::Group).label(self.embed.name.as_str()).layout(whole));
        match &self.embed.shown {
            Shown::Picture(shown) => {
                picture(b, &picture_id(self.id, 0), &self.embed.name, shown, true);
                self.hint(b);
            }
            Shown::Album(tiles) => {
                self.album(b, tiles);
                self.below(b);
            }
            Shown::Slideshow { at, count, tile } => {
                if let View::Ready(shown) = &tile.view {
                    picture(b, &picture_id(self.id, 0), &tile.name, shown, true);
                }
                if *count > 1 {
                    let layout = row(b);
                    b.begin(Node::deco().layout(layout));
                    self.button(b, "embed-previous", "Previous", EmbedAct::Previous);
                    let place = format!("{} of {count}", at + 1);
                    b.begin(Node::new(format!("{}.embed-place", self.id), Role::Status).label(place.as_str()));
                    b.leaf(label(&place, TextToken::Body, ColorToken::TextSecondary));
                    b.end();
                    self.button(b, "embed-next", "Next", EmbedAct::Next);
                    b.end();
                }
                self.below(b);
            }
            Shown::Loading | Shown::Failed(_) | Shown::Video(_) | Shown::Note { .. } | Shown::File | Shown::Web => self.card(b),
        }
        b.end();
    }

    fn card(&self, b: &mut Builder<'_>) {
        let node = card(b);
        b.begin(node);
        if !matches!(self.embed.shown, Shown::Loading | Shown::Failed(_)) {
            let layout = row(b);
            b.begin(Node::deco().layout(layout));
            b.leaf(label(&self.embed.name, TextToken::BodyStrong, ColorToken::TextPrimary).size(Size::Fill, Size::Hug));
            self.button(b, "embed-open", "Open", EmbedAct::Open);
            self.button(b, "embed-remove", "Remove embed", EmbedAct::Remove);
            b.end();
        }
        if let Shown::Video(View::Ready(shown)) = &self.embed.shown {
            picture(b, &picture_id(self.id, 0), &self.embed.name, shown, false);
        }
        if let Some((read, laid)) = &self.texts.note {
            words(b, format!("{}.embed-text", self.id), Role::Label, read, laid);
        }
        self.message(b);
        self.hint(b);
        if let Shown::Failed(_) = self.embed.shown {
            let layout = row(b);
            b.begin(Node::deco().layout(layout));
            self.button(b, "embed-retry", "Try again", EmbedAct::Retry);
            self.button(b, "embed-remove", "Remove embed", EmbedAct::Remove);
            b.end();
        } else {
            self.button(b, "embed-retry", "Try again", EmbedAct::Retry);
        }
        b.end();
    }

    fn album(&self, b: &mut Builder<'_>, tiles: &[Tile]) {
        let gaps = ALBUM_GAP * (ALBUM_COLUMNS - 1) as f32;
        let side = ((self.width - gaps) / ALBUM_COLUMNS as f32).max(1.0);
        for (line, tiles) in tiles.chunks(ALBUM_COLUMNS).enumerate() {
            b.begin(Node::deco().layout(LayoutSpec { gap: ALBUM_GAP, ..row(b) }));
            for (at, tile) in tiles.iter().enumerate() {
                let size = Size::Fixed(side);
                let middle = LayoutSpec { w: size, h: size, main: Align::Center, ..LayoutSpec::default() };
                b.begin(Node::deco().layout(middle).paint(Paint::Fill(ColorToken::SurfaceRaised)));
                match &tile.view {
                    View::Ready(shown) => picture(b, &picture_id(self.id, line * ALBUM_COLUMNS + at), &tile.name, shown, true),
                    View::Loading | View::Failed(_) => {
                        b.leaf(label(&tile.name, TextToken::Caption, ColorToken::TextSecondary));
                    }
                }
                b.end();
            }
            b.end();
        }
    }

    /// Below pictures: what failed, and trying again.
    fn below(&self, b: &mut Builder<'_>) {
        self.message(b);
        self.hint(b);
        self.button(b, "embed-retry", "Try again", EmbedAct::Retry);
    }

    fn message(&self, b: &mut Builder<'_>) {
        if let Some((said, laid)) = &self.texts.message {
            words(b, format!("{}.embed-message", self.id), Role::Status, said, laid);
        }
    }

    fn hint(&self, b: &mut Builder<'_>) {
        if let (Some(laid), Some(hint)) = (&self.texts.hint, &self.embed.hint) {
            words(b, format!("{}.embed-hint", self.id), Role::Status, hint, laid);
        }
    }

    /// Only when the embed has it now.
    fn button(&self, b: &mut Builder<'_>, name: &str, text: &str, act: EmbedAct) {
        if (self.has)(act) {
            button(b, &format!("{}.{name}", self.id), text, true);
        }
    }
}
