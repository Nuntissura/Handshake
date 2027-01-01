//! The window layout of this host: the shared form filled with its panes, tabs and pop-outs, and what must hold between
//! them before it is shown or stored.

use crate::module_switcher::ModuleId;
use crate::pane_registry::PaneRecord;
use crate::popout_window::PopOutGeometry;
use crate::split_layout::SplitWeights;
use crate::tab_bar::TabBarState;

pub use handshake_layout_snapshot::{
    CANONICAL_PANE_IDS, DrawersState, LAYOUT_SCHEMA_ID, LayoutError,
};

pub type LayoutSnapshot = handshake_layout_snapshot::LayoutSnapshot<
    PaneRecord, TabBarState, ModuleId, SplitWeights, PopOutGeometry,
>;
pub type PopOutSnapshot = handshake_layout_snapshot::PopOutSnapshot<PopOutGeometry>;

impl handshake_layout_snapshot::LayoutModule for ModuleId {
    fn legacy_default() -> Self {
        Self::Main
    }
}

impl handshake_layout_snapshot::LayoutGeometry for PopOutGeometry {
    type Extent = egui::Rect;

    fn clamped_to(&self, extent: Self::Extent) -> Self {
        PopOutGeometry::clamped_to(*self, extent)
    }
}

/// Validate the native binding to the same pane/tab owners before transport or LKG admission.
pub fn validate_snapshot(snapshot:&LayoutSnapshot)->Result<(),LayoutError> {
    use handshake_layout_snapshot::{KumihimoLayoutState,KumihimoWindowId};
    snapshot.validate()?;
    let Some(KumihimoLayoutState::Captured {layout})=&snapshot.kumihimo else {return Ok(());};
    let core=layout.restore_core()?;
    let model=core.snapshot();
    let invalid=|message:&str|LayoutError::Serde(format!("Kumihimo host binding: {message}"));
    let mut viewports=std::collections::BTreeSet::new();
    for window in &layout.windows {
        let viewport=match &window.window {
            KumihimoWindowId::Root=>egui::ViewportId::ROOT,
            KumihimoWindowId::PopOut {pane_id}=>egui::ViewportId::from_hash_of(pane_id.as_ref()),
        };
        if !viewports.insert(viewport) {return Err(invalid("logical windows collide at the host viewport boundary"));}
    }
    for (pane,record) in &snapshot.panes {
        if record.pane_id!=*pane {
            return Err(invalid("pane registry key differs from its owner identity"));
        }
    }
    for window in &layout.windows {
        if let KumihimoWindowId::PopOut {pane_id}=&window.window {
            if !window.active.is_empty() && (window.active.as_slice()!=[pane_id.clone()]
                || !snapshot.panes.contains_key(pane_id)
                || !snapshot.pop_outs.get(pane_id).is_some_and(|popout|popout.open)) {
                return Err(invalid("active pop-out has no open native pane owner"));
            }
        }
        for pane in &window.active {
            let bar=snapshot.tab_bars.get(pane).ok_or_else(||invalid(&format!("pane {pane} has no tab bar")))?;
            if bar.pane_id!=*pane || (!bar.tabs.is_empty()&&bar.active_index>=bar.tabs.len()) {
                return Err(invalid("tab owner or active index is invalid"));
            }
            let frame=model.frames.get(window.frames.get(pane).ok_or_else(||invalid("pane frame binding is missing"))?)
                .ok_or_else(||invalid("pane frame is missing"))?;
            let mut expected=Vec::new();
            for tab in &bar.tabs {
                let key=serde_json::to_string(&(&tab.pane_type,&tab.content_id)).map_err(|error|invalid(&error.to_string()))?;
                let binding=layout.views.iter().find(|view|view.window==window.window
                    &&view.pane_id==*pane&&view.resource_key==key).ok_or_else(||invalid("tab has no canonical view binding"))?;
                let view=&model.views[&binding.view];
                if view.label!=tab.label()||view.pinned!=tab.pinned||view.unsaved!=tab.dirty {
                    return Err(invalid("view metadata differs from its native tab owner"));
                }
                expected.push(binding.view);
            }
            if frame.views!=expected || frame.selected_view!=expected.get(bar.active_index).copied() {
                return Err(invalid("view order/selection differs from the native tab owner"));
            }
        }
    }
    Ok(())
}
