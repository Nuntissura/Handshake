//! FEMS interop (WP-KERNEL-012 cluster E9 — Pillar 12 typed memory).
//!
//! This subtree is the editors' READ-ONLY consumer of the FEMS (Pillar 12) retrieval capsule:
//!
//! - [`memory_client`] — the typed read client + the deserialized [`memory_client::MemoryPack`] model,
//!   ALIGNED to the real backend `ace::MemoryPack` item shape (`memory_id`/`memory_class`/`source_refs`;
//!   3 rendered kinds episodic/semantic/procedural with any other/future class such as `"working"`
//!   tolerated; provenance resolved from `source_refs`; <=24 items hard-capped client-side; the pack's
//!   required `token_estimate` u32 surfaced against the <=500 advisory budget). It reuses the WP-011
//!   `backend_client` shared reqwest pool + base URL (no second HTTP stack). The FEMS read route SHIPPED
//!   in MT-109 (`GET /workspaces/{id}/memory/pack`, returns the real pack or a 200 empty pack), so a
//!   successful decode is the primary path; [`memory_client::MemoryClientError::EndpointMissing`] is
//!   retained as a genuine 404 fallback (a real backend can still 404) (MT-063).
//! - [`relevant_memory_panel`] — the egui "Relevant Memory" side panel that renders the capsule
//!   provenance-first (grouped by kind, a "Go to source" affordance per item routed through the MT-030
//!   navigation seam) and shows a calm empty-state banner for the `EndpointMissing` 404 typed blocker.
//!
//! [`memory_proposal`] draws the dialog of a proposal to memory. The live pane dock, authoritative active-editor context subscription, shared-bus
//! proposal command, and MT-030 navigation wiring are mounted in `app.rs`.

pub mod memory_client;
pub mod memory_proposal;
pub mod relevant_memory_panel;

pub use memory_client::{
    clamp_pack_items, MemoryClient, MemoryClientError, MemoryContext, MemoryItem, MemoryKind,
    MemoryPack, MemoryResult, MemorySource, MEMORY_PACK_MAX_ITEMS, MEMORY_PACK_TOKEN_BUDGET,
};

pub use relevant_memory_panel::{
    mem_item_author_id, mem_source_author_id, FnNavigationBus, MemoryNavTarget, NavigationBus,
    RelevantMemoryPanel, ENDPOINT_MISSING_BANNER, MEM_ITEM_AUTHOR_PREFIX, MEM_SOURCE_AUTHOR_PREFIX,
    NO_MEMORY_TEXT, RELEVANT_MEMORY_LIST_AUTHOR_ID, RELEVANT_MEMORY_PANEL_AUTHOR_ID,
    RELEVANT_MEMORY_REFRESH_AUTHOR_ID, RELEVANT_MEMORY_STATUS_AUTHOR_ID,
};
