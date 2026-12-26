//! Shared with the Vulkan shell: the MT-215 wire port owns this module.

pub use mcp_wire::attribution::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_id_is_deterministic_and_8_hex() {
        let a = agent_id_for_token("session-secret");
        let b = agent_id_for_token("session-secret");
        assert_eq!(a, b, "same token -> same agent_id");
        assert_eq!(a.len(), AGENT_ID_HEX_LEN);
        assert!(a.bytes().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn different_tokens_get_different_ids() {
        let a = agent_id_for_token("token-a");
        let b = agent_id_for_token("token-b");
        assert_ne!(a, b, "distinct tokens -> distinct agent_ids");
    }

    #[test]
    fn record_stamps_monotonic_seq_and_fields() {
        let log = ActionLog::new();
        let s1 = log.record("aaaaaaaa", "click_widget", "btn", 10);
        let s2 = log.record("bbbbbbbb", "set_value", "field", 11);
        assert_eq!(s1, 1);
        assert_eq!(s2, 2);
        let entries = log.drain_log();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].agent_id, "aaaaaaaa");
        assert_eq!(entries[0].op_name, "click_widget");
        assert_eq!(entries[0].target_key, "btn");
        assert_eq!(entries[0].node_id, 10);
        assert!(entries[0].dispatched_at_utc.ends_with('Z'));
    }

    #[test]
    fn drain_since_returns_only_newer_entries() {
        let log = ActionLog::new();
        log.record("a", "click_widget", "x", 1);
        let after = log.record("a", "click_widget", "y", 2);
        log.record("a", "click_widget", "z", 3);
        let newer = log.drain_since(after);
        assert_eq!(newer.len(), 1, "only the entry with seq > `after`");
        assert_eq!(newer[0].target_key, "z");
    }

    #[test]
    fn ring_buffer_evicts_oldest_but_keeps_seq_monotonic() {
        let log = ActionLog::new();
        // Append capacity + 5 entries; len caps at capacity, seq keeps climbing past it.
        for _ in 0..(ACTION_LOG_CAPACITY + 5) {
            log.record("a", "click_widget", "x", 1);
        }
        assert_eq!(log.len(), ACTION_LOG_CAPACITY, "len capped at capacity");
        let entries = log.drain_log();
        // Oldest retained seq is 6 (1..=5 were evicted); newest is capacity+5.
        assert_eq!(entries.first().unwrap().seq, 6);
        assert_eq!(
            entries.last().unwrap().seq,
            (ACTION_LOG_CAPACITY + 5) as u64
        );
    }
}
