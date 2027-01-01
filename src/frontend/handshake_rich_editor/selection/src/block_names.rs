//! A name for the block at a path, the same in every frame.

/// The author_id PREFIX for each rendered block node (`re-block-{path_hash}`), per the MT
/// contract. The `{path_hash}` is the deterministic [`block_path_hash`] of the block's
/// child-index path.
pub const BLOCK_AUTHOR_ID_PREFIX: &str = "re-block-";

/// Compute the stable AccessKit author_id for the block at `path` (the child-index path
/// from the doc root). Deterministic: the same path always yields the same id across
/// repaints and process restarts (RISK-4: NOT random), so a swarm agent can target a
/// block by a value it computed independently.
pub fn block_author_id(path: &[usize]) -> String {
    format!("{BLOCK_AUTHOR_ID_PREFIX}{}", block_path_hash(path))
}

/// A deterministic 32-bit FNV-1a hash of a block path. FNV-1a is a stable, well-distributed
/// non-cryptographic hash with no random seed (unlike `std::collections::hash_map`'s
/// `RandomState`, which would give a DIFFERENT value each run — exactly the bug RISK-4
/// warns about). 32 bits is ample for a single document's block count and keeps the id
/// human-readable in the author_id string.
pub fn block_path_hash(path: &[usize]) -> u32 {
    // FNV-1a over the little-endian bytes of each path element, with a separator byte
    // between elements so `[1, 23]` and `[12, 3]` hash differently.
    const FNV_OFFSET: u32 = 0x811c_9dc5;
    const FNV_PRIME: u32 = 0x0100_0193;
    let mut hash = FNV_OFFSET;
    let mix = |byte: u8, h: &mut u32| {
        *h ^= byte as u32;
        *h = h.wrapping_mul(FNV_PRIME);
    };
    for &idx in path {
        for b in (idx as u64).to_le_bytes() {
            mix(b, &mut hash);
        }
        mix(0xff, &mut hash); // element separator
    }
    hash
}
