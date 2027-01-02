//! The layout of the product window in the stored layout document of the workspace.
//!
//! The window has two places beside each other, the panes `pane-a` and `pane-b` of the document. Only what the window
//! knows is changed in it: which page is in front there, the divider and the pane with the keyboard. Everything else
//! that was read stays as it was.

use handshake_app_state_navigation::pane::{PaneId, PaneType};
use handshake_app_state_navigation::tabs::TabBarState;
use handshake_app_state_navigation::{start, Panes, Place};
use serde_json::{json, Map, Value};

const SIDES: [&str; 2] = ["pane-a", "pane-b"];
pub(crate) const SCHEMA: &str = "hsk.native_worksurface_layout@1";

/// Which parts stand beside each other, by their ids, from the left.
#[derive(Clone, Debug, PartialEq)]
pub struct Arrangement {
    pub left: String,
    pub right: Option<String>,
    /// The part of the width that the left one has.
    pub share: f32,
    /// The right one has the keyboard.
    pub right_in_front: bool,
}

/// The pages of the document that parts of the window show. A part without one is stored by its id.
const PAGES: [(&str, PaneType); 6] = [
    ("code", PaneType::CodeSymbol),
    ("notes", PaneType::LoomWikiPage),
    ("source-control", PaneType::SourceControl),
    ("find-in-files", PaneType::FindInFiles),
    ("problems", PaneType::Problems),
    ("flight-recorder", PaneType::FlightRecorder),
];

fn page_of(part: &str) -> PaneType {
    let known = PAGES.iter().find(|(id, _)| *id == part).map(|(_, page)| page.clone());
    known.unwrap_or_else(|| PaneType::Placeholder(part.to_owned()))
}

fn part_of(page: &PaneType) -> Option<String> {
    match page {
        PaneType::Placeholder(part) => Some(part.clone()),
        page => PAGES.iter().find(|(_, known)| known == page).map(|(part, _)| (*part).to_owned()),
    }
}

pub(crate) struct Document {
    /// As it was read, or as a new one begins.
    whole: Map<String, Value>,
    panes: Panes,
    share: f32,
    /// One place only.
    single: bool,
}

impl Document {
    pub(crate) fn new(workspace: &str) -> Self {
        let panes: Map<String, Value> = start::start_panes(workspace)
            .into_iter()
            .map(|pane| (pane.pane_id.to_string(), json!(pane)))
            .collect();
        let bars: Map<String, Value> =
            start::start_tabs().into_iter().map(|(pane, bar)| (pane.to_string(), json!(bar))).collect();
        let mut whole = Map::new();
        whole.insert("schema_id".to_owned(), json!(SCHEMA));
        whole.insert("version".to_owned(), json!(1));
        whole.insert("project_id".to_owned(), json!(workspace));
        whole.insert("split_weights".to_owned(), json!({ "vertical": 0.5, "horizontal": 0.5 }));
        whole.insert("active_pane".to_owned(), json!(SIDES[0]));
        whole.insert("panes".to_owned(), Value::Object(panes));
        whole.insert("tab_bars".to_owned(), Value::Object(bars));
        whole.insert("pop_outs".to_owned(), json!({}));
        Self { whole, panes: Panes::new(start::start_tabs()), share: 0.5, single: false }
    }

    /// # Errors
    ///
    /// Why it is not a layout of this workspace that this window can show.
    pub(crate) fn read(workspace: &str, value: &Value) -> Result<Self, String> {
        let whole = value.as_object().ok_or("the stored layout is not an object")?.clone();
        if whole.get("schema_id") != Some(&json!(SCHEMA)) || whole.get("version") != Some(&json!(1)) {
            return Err("the stored layout has another form".to_owned());
        }
        if whole.get("project_id").and_then(Value::as_str) != Some(workspace) {
            return Err("the stored layout is of another workspace".to_owned());
        }
        let bar = |side: &str| -> Result<(PaneId, TabBarState), String> {
            let bar = value["tab_bars"].get(side).ok_or_else(|| format!("the stored layout has no {side}"))?;
            Ok((PaneId::from(side), serde_json::from_value(bar.clone()).map_err(|error| error.to_string())?))
        };
        let mut panes = Panes::new([bar(SIDES[0])?, bar(SIDES[1])?].into_iter().collect());
        panes.active = value["active_pane"].as_str().filter(|pane| SIDES.contains(pane)).map(PaneId::from);
        let share = value["window"]["share"].as_f64().unwrap_or(0.5) as f32;
        let single = value["window"]["single"].as_bool().unwrap_or(false);
        Ok(Self { whole, panes, share, single })
    }

    fn part_in(&self, side: &str) -> Option<String> {
        part_of(&self.panes.bars.get(side)?.active()?.pane_type)
    }

    /// None when the left place shows a page that no part has.
    pub(crate) fn arrangement(&self) -> Option<Arrangement> {
        let right = self.part_in(SIDES[1]).filter(|_| !self.single);
        Some(Arrangement {
            left: self.part_in(SIDES[0])?,
            right_in_front: right.is_some() && self.panes.active.as_deref() == Some(SIDES[1]),
            right,
            share: self.share,
        })
    }

    pub(crate) fn arranged(&mut self, now: &Arrangement) {
        self.single = now.right.is_none();
        self.share = now.share;
        for (side, part) in [(SIDES[0], Some(&now.left)), (SIDES[1], now.right.as_ref())] {
            if let Some(part) = part {
                self.panes.show_kind(Place::Pane(PaneId::from(side)), &page_of(part));
            }
        }
        self.panes.active = Some(PaneId::from(SIDES[usize::from(now.right_in_front && !self.single)]));
    }

    pub(crate) fn value(&self) -> Value {
        let mut whole = self.whole.clone();
        // Says where the panes of the earlier window were; the pages below would contradict it.
        whole.remove("kumihimo");
        whole.insert("active_pane".to_owned(), json!(self.panes.front()));
        whole.insert("window".to_owned(), json!({ "single": self.single, "share": self.share }));
        for side in SIDES {
            let Some(bar) = self.panes.bars.get(side) else { continue };
            if let Some(bars) = whole.get_mut("tab_bars").and_then(Value::as_object_mut) {
                bars.insert(side.to_owned(), json!(bar));
            }
            let pane = whole.get_mut("panes").and_then(|panes| panes.get_mut(side)).and_then(Value::as_object_mut);
            if let (Some(pane), Some(tab)) = (pane, bar.active()) {
                pane.insert("pane_type".to_owned(), json!(tab.pane_type));
                pane.insert("content_id".to_owned(), json!(tab.content_id));
            }
        }
        Value::Object(whole)
    }
}
