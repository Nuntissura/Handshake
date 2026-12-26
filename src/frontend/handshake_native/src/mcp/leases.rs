//! Shared with the Vulkan shell: the MT-215 wire port owns this module.

pub use mcp_wire::leases::*;

#[cfg(test)]
use std::time::Duration;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclusive_lease_blocks_second_exclusive_then_releases() {
        let reg = LeaseRegistry::new();
        let g1 = reg
            .try_acquire("w", LeaseKind::Exclusive, Duration::from_millis(20))
            .expect("first exclusive granted");
        // Second exclusive on the same key times out while the first is held.
        let err = reg
            .try_acquire("w", LeaseKind::Exclusive, Duration::from_millis(20))
            .unwrap_err();
        assert_eq!(
            err,
            LeaseError::Timeout {
                resource: "w".to_owned(),
                kind: LeaseKind::Exclusive
            }
        );
        drop(g1);
        // After release the key is reclaimed and a new exclusive succeeds.
        let _g2 = reg
            .try_acquire("w", LeaseKind::Exclusive, Duration::from_millis(20))
            .expect("exclusive granted after release");
    }

    #[test]
    fn shared_leases_coexist_but_block_exclusive() {
        let reg = LeaseRegistry::new();
        let _s1 = reg
            .try_acquire("r", LeaseKind::Shared, Duration::from_millis(20))
            .expect("first shared granted");
        let _s2 = reg
            .try_acquire("r", LeaseKind::Shared, Duration::from_millis(20))
            .expect("second shared coexists");
        // An exclusive waits while shared holders exist -> times out.
        let err = reg
            .try_acquire("r", LeaseKind::Exclusive, Duration::from_millis(20))
            .unwrap_err();
        assert!(matches!(err, LeaseError::Timeout { .. }));
    }

    #[test]
    fn different_keys_do_not_contend() {
        let reg = LeaseRegistry::new();
        let _a = reg
            .try_acquire("a", LeaseKind::Exclusive, Duration::from_millis(20))
            .expect("a granted");
        // A different key is independent.
        let _b = reg
            .try_acquire("b", LeaseKind::Exclusive, Duration::from_millis(20))
            .expect("b granted (different key)");
        assert_eq!(reg.active_resource_count(), 2);
    }

    #[test]
    fn idle_resource_entry_is_reclaimed() {
        let reg = LeaseRegistry::new();
        {
            let _g = reg
                .try_acquire("temp", LeaseKind::Exclusive, Duration::from_millis(20))
                .expect("granted");
            assert_eq!(reg.active_resource_count(), 1);
        }
        assert_eq!(
            reg.active_resource_count(),
            0,
            "idle entry reclaimed on drop"
        );
    }

    #[test]
    fn lease_released_on_panic() {
        // Red-team minimum control: a holder that panics frees the lease for the next acquirer.
        let reg = LeaseRegistry::new();
        let reg2 = reg.clone();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _g = reg2
                .try_acquire("p", LeaseKind::Exclusive, Duration::from_millis(20))
                .expect("granted");
            panic!("holder panics while holding the lease");
        }));
        assert!(result.is_err(), "the inner closure panicked");
        // The guard's Drop ran during unwind, so the lease is free again.
        let _g = reg
            .try_acquire("p", LeaseKind::Exclusive, Duration::from_millis(50))
            .expect("lease available after the holder panicked");
    }

    #[test]
    fn acquire_all_is_order_independent_no_deadlock() {
        use std::thread;
        // Two threads request {a,b} in OPPOSITE textual order; acquire_all sorts both to a<b, so they
        // can never take them in opposite order -> no ABBA deadlock. Both eventually succeed.
        let reg = LeaseRegistry::new();
        let r1 = reg.clone();
        let r2 = reg.clone();
        let t1 = thread::spawn(move || {
            for _ in 0..50 {
                let guards = r1
                    .acquire_all(
                        &[("a", LeaseKind::Exclusive), ("b", LeaseKind::Exclusive)],
                        Duration::from_millis(500),
                    )
                    .expect("t1 acquires a+b");
                drop(guards);
            }
        });
        let t2 = thread::spawn(move || {
            for _ in 0..50 {
                let guards = r2
                    .acquire_all(
                        &[("b", LeaseKind::Exclusive), ("a", LeaseKind::Exclusive)],
                        Duration::from_millis(500),
                    )
                    .expect("t2 acquires b+a (same sorted order internally)");
                drop(guards);
            }
        });
        t1.join().expect("t1 finished without deadlock");
        t2.join().expect("t2 finished without deadlock");
        assert_eq!(reg.active_resource_count(), 0, "all leases released");
    }

    #[test]
    fn acquire_all_dedups_conflicting_kinds_exclusive_wins() {
        let reg = LeaseRegistry::new();
        // Same key requested Shared AND Exclusive -> de-duped to one Exclusive (no self-deadlock).
        let guards = reg
            .acquire_all(
                &[("k", LeaseKind::Shared), ("k", LeaseKind::Exclusive)],
                Duration::from_millis(50),
            )
            .expect("dedup grants a single exclusive lease");
        assert_eq!(guards.len(), 1);
        assert_eq!(guards[0].kind(), LeaseKind::Exclusive);
    }
}
