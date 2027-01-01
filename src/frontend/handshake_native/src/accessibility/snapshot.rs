//! The egui host's view of the MT-215 semantic snapshot port: the snapshot types and their collection live in
//! `semantic_snapshot`, shared with the Vulkan shell. egui's `accesskit` is the same crate the port uses.

pub use semantic_snapshot::*;
