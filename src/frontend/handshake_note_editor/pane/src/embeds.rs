//! What a note embeds, drawn under the line that names it, or in its place when nobody works in that line.

use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::atomic::{AtomicU32, Ordering};

use handshake_embed_views_kumihimo::{Around, EmbedRow, EnlargedAct, EnlargedView};
use handshake_embed_views_model::{EmbedAct, Enlarged};
use handshake_note_presentation::View;
use handshake_rich_editor_embed_loading::{EmbedSource, EmbedWish, NoteEmbeds, Room, FIRST_IMAGE};
use handshake_shell_part::{PartFrame, PartTree};
use kumihimo_ui::design::Design;
use kumihimo_ui::display::{DisplayList, ImageId, Prim};
use kumihimo_ui::geom::{Point, Rect, Scale};
use kumihimo_ui::paint::ImageRef;
use kumihimo_ui::text::Text;
use kumihimo_ui::tree::{Interaction, Tree};

use crate::line::Line;

/// Above and under an embed.
pub(crate) const GAP: f32 = 4.0;

/// One embed of a line, from the top left of that line.
pub(crate) struct Placed {
    pub source: EmbedSource,
    pub rect: Rect,
}

pub(crate) struct Embeds {
    /// The author ids begin with it.
    id: String,
    loads: NoteEmbeds,
    rows: HashMap<u64, EmbedRow>,
    enlarged: EnlargedView,
    /// What is enlarged now.
    large: Option<Enlarged>,
    interaction: Interaction,
    /// The embed in which the pointer went down.
    pressed: Option<EmbedSource>,
    scale: Scale,
    read_only: bool,
    /// The number of each picture in the window, where several notes show theirs, by its number in this note.
    numbers: HashMap<u32, u32>,
}

/// A key that stays while the note is edited elsewhere: what is named, and how many times before it.
pub(crate) fn key(text: &str, source: &str, at: usize) -> u64 {
    let before = text[..at].matches(source).count();
    let mut hasher = DefaultHasher::new();
    (source, before).hash(&mut hasher);
    hasher.finish()
}

impl Embeds {
    pub fn new(id: &str, loads: NoteEmbeds) -> Self {
        Self {
            id: id.to_owned(),
            loads,
            rows: HashMap::new(),
            enlarged: EnlargedView::default(),
            large: None,
            interaction: Interaction::default(),
            pressed: None,
            scale: Scale::ONE,
            read_only: false,
            numbers: HashMap::new(),
        }
    }

    /// Before the lines are laid out. `column`: the width of the text, `page`: that of the whole view.
    pub fn begin(&mut self, view: View, column: f32, page: (f32, f32), scale: Scale) {
        self.scale = scale;
        self.read_only = view == View::Reading;
        self.loads.refresh(Room { width: column, page, scale: scale.get() });
    }

    /// Gives the embeds of a line their places.
    pub fn lay_out(&mut self, line: &mut Line, column: f32, design: &Design, text: &mut Text) {
        let width = line.width(column);
        let mut y = line.above + line.inner();
        for placed in &mut line.embeds {
            let embed = self.loads.embed(&placed.source);
            let id = format!("{}.embed-{:x}", self.id, placed.source.key);
            let around = Around { id: &id, scale: self.scale, design, interaction: &self.interaction };
            let row = self.rows.entry(placed.source.key).or_default();
            let height = row.lay_out(&embed, width, self.read_only, &around, text);
            placed.rect = Rect::xywh(line.x, y + GAP, width, height);
            y += height + 2.0 * GAP;
        }
    }

    /// `at`: the top left of the line on the screen.
    pub fn draw(&mut self, line: &Line, at: Point, list: &mut DisplayList) {
        for placed in &line.embeds {
            let Some(row) = self.rows.get(&placed.source.key) else { continue };
            let from = list.items.len();
            row.draw(Point::new(at.x + placed.rect.x0, at.y + placed.rect.y0), list);
            self.number(&mut list.items[from..]);
        }
    }

    /// The enlarged picture, over the whole view at `area`.
    pub fn draw_enlarged(&mut self, area: Rect, frame: &mut PartFrame<'_>) {
        self.large = self.loads.enlarged();
        let Some(large) = &self.large else { return };
        let id = format!("{}.large", self.id);
        let around = Around { id: &id, scale: frame.scale, design: frame.design, interaction: &self.interaction };
        let mut list = DisplayList::default();
        self.enlarged.draw(large, (area.w(), area.h()), &around, frame.text, &mut list);
        self.number(&mut list.items);
        frame.list.items.extend(list.items.iter().map(|item| item.translated(area.x0, area.y0)));
    }

    /// Lets go of the drawings of embeds that are not in view.
    pub fn keep<'a>(&mut self, lines: impl Iterator<Item = &'a Line>) {
        let keys: HashSet<_> = lines.flat_map(|line| &line.embeds).map(|placed| placed.source.key).collect();
        self.rows.retain(|key, _| keys.contains(key));
    }

    fn number(&mut self, items: &mut [Prim]) {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        for item in items {
            if let Prim::Image { image, .. } = item {
                // The numbers of a part are below 2^24.
                let new = || FIRST_IMAGE + NEXT.fetch_add(1, Ordering::Relaxed) % FIRST_IMAGE;
                image.0 = *self.numbers.entry(image.0).or_insert_with(new);
            }
        }
    }

    pub fn image(&self, image: ImageId) -> Option<ImageRef<'_>> {
        let own = self.numbers.iter().find(|(_, number)| **number == image.0)?.0;
        let (width, height, rgba) = self.loads.image(*own)?;
        Some(ImageRef { width, height, rgba })
    }

    pub fn is_enlarged(&self) -> bool {
        self.large.is_some()
    }

    pub fn close_enlarged(&mut self) {
        self.loads.close_enlarged();
        self.large = None;
    }

    /// `at` from the top left of the embed, or of the view while a picture is enlarged. Whether something looks different.
    pub fn pointer_moved(&mut self, over: Option<(&EmbedSource, Point)>, at: Point) -> bool {
        let Self { interaction, enlarged, rows, .. } = self;
        match over {
            _ if self.large.is_some() => interaction.pointer_move(enlarged.tree(), at),
            Some((source, at)) if rows.contains_key(&source.key) => {
                interaction.pointer_move(rows[&source.key].tree(), at)
            }
            _ => interaction.pointer_move(&Tree::default(), at),
        }
    }

    /// Whether a control took it.
    pub fn pointer_down(&mut self, over: Option<(&EmbedSource, Point)>, at: Point) -> bool {
        if self.is_enlarged() {
            self.interaction.pointer_down(self.enlarged.tree(), at);
            return true;
        }
        let Some((source, at)) = over else { return false };
        let Some(row) = self.rows.get(&source.key) else { return false };
        self.interaction.pointer_down(row.tree(), at);
        let taken = self.interaction.pressed.as_ref().is_some_and(|id| row.act(id).is_some());
        if taken {
            self.pressed = Some(source.clone());
        } else {
            self.interaction = Interaction::default();
        }
        taken
    }

    /// What the page itself has to do after the button went up. The embed is under it, or is not.
    pub fn pointer_up(&mut self, over: Option<(&EmbedSource, Point)>, at: Point) -> Option<(EmbedSource, EmbedWish)> {
        let mut interaction = std::mem::take(&mut self.interaction);
        if self.is_enlarged() {
            let act = interaction.pointer_up(self.enlarged.tree(), at).and_then(|id| self.enlarged.act(&id));
            self.act_enlarged(act?);
            return None;
        }
        let source = self.pressed.take()?;
        let (_, at) = over.filter(|(over, _)| **over == source)?;
        let row = self.rows.get(&source.key)?;
        let act = interaction.pointer_up(row.tree(), at).and_then(|id| row.act(&id))?;
        self.act(source, act)
    }

    fn act(&mut self, source: EmbedSource, act: EmbedAct) -> Option<(EmbedSource, EmbedWish)> {
        let wish = self.loads.act(&source, act)?;
        Some((source, wish))
    }

    fn act_enlarged(&mut self, act: EnlargedAct) {
        match act {
            EnlargedAct::Close => self.close_enlarged(),
            EnlargedAct::Retry => self.loads.retry_enlarged(),
        }
    }

    /// For assistive tools, with the line at `at` of the part.
    pub fn accessibility(&self, line: &Line, at: Point, tree: &mut PartTree) {
        for placed in &line.embeds {
            if let Some(row) = self.rows.get(&placed.source.key) {
                tree.panel(&row.semantic(Point::new(at.x + placed.rect.x0, at.y + placed.rect.y0)));
            }
        }
    }

    pub fn accessibility_enlarged(&self, tree: &mut PartTree) {
        if self.is_enlarged() {
            tree.panel(&self.enlarged.semantic());
        }
    }

    /// An assistive tool, or a model, clicked the control with this number. None: it is none of these.
    pub fn click(&mut self, node: u64, sources: &[EmbedSource]) -> Option<Option<(EmbedSource, EmbedWish)>> {
        if let Some(act) = self.enlarged.act_of_node(node).filter(|_| self.is_enlarged()) {
            self.act_enlarged(act);
            return Some(None);
        }
        let found = sources.iter().find_map(|source| Some((source, self.rows.get(&source.key)?.act_of_node(node)?)));
        let (source, act) = found?;
        Some(self.act(source.clone(), act))
    }
}
