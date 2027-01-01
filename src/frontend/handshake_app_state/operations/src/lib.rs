//! What one dispatched action must be seen to do before its receipt says so.
//!
//! Each operation is its own machine: it opens with the exact target and meaning that were dispatched, and it ends
//! only on the state the host observed. The host gathers the observations; nothing here knows a screen toolkit.

pub mod ckc_module;
pub mod cross_reference;
pub mod find_result_open;
pub mod flight_recorder_open;
pub mod graph_action;
pub mod host_mount;
pub mod interop_action;
pub mod locus_open;
pub mod memory_proposal_flow;
pub mod memory_swarm_flow;
pub mod observed;
pub mod pin_removal;
pub mod quick_switcher;
pub mod search_result_open;
pub mod stage_action;
pub mod unified_undo;
