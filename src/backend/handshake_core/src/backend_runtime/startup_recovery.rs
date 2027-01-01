use super::*;

pub(super) async fn perform_startup_recovery(
    surreal: &crate::storage::surreal::SurrealStorage,
    reclaim_resource_scope: ReclaimResourceScope,
    sandbox_registry: crate::sandbox::SandboxAdapterRegistry,
) -> Result<crate::session_checkpoint::ResumeReport, Box<dyn std::error::Error>> {
    let process_store = Arc::new(SurrealProcessLedgerStore::new(
        surreal.clone(),
    ));
    let startup_cleanup = Arc::new(RegistryStartupProcessCleanup::new(Arc::new(sandbox_registry)));
    let orphan_reclaimer = Arc::new(SurrealRestartOrphanReclaimer::new(
        process_store,
        startup_cleanup,
    ));
    let runner = SurrealRestartResumeRunner::open(
        surreal.clone(),
        reclaim_resource_scope.clone(),
        orphan_reclaimer,
    )
    .await?;
    let restart_outcome = runner.run_with_bound(restart_resume_boot_timeout()).await;
    // Before the outcome is judged: a pass that failed or ran out of time has found them too.
    for warning in left_open_warnings(&runner.sessions_left_open()) {
        tracing::warn!(target: "handshake_core::restart_resume", "{warning}");
    }
    let restart_report = match restart_outcome? {
        BoundedRestartResumeOutcome::Completed(report) => report,
        BoundedRestartResumeOutcome::TimedOut {
            timeout,
            report,
            evidence_persisted,
        } => {
            tracing::error!(target: "handshake_core::restart_resume",
                report_id = %report.report_id, timeout_ms = timeout.as_millis() as u64,
                evidence_persisted, "startup restart-resume timed out; incomplete report persistence is confirmed only when acknowledged");
            report
        }
    };
    Ok(restart_report)
}

/// The recovery of an opening, during which the check of the sandboxes runs. It waits for the check first
/// when an unfinished process is recorded in a sandbox that the check has yet to find. The wait is outside the
/// time limits of the recovery and of the process runtime after it, and both then know every adapter.
pub(super) async fn perform_startup_recovery_during_check(
    surreal: &crate::storage::surreal::SurrealStorage,
    reclaim_resource_scope: ReclaimResourceScope,
    sandbox_registry: crate::sandbox::SandboxAdapterRegistry,
) -> Result<crate::session_checkpoint::ResumeReport, Box<dyn std::error::Error>> {
    let needs_the_check = SurrealProcessLedgerStore::new(surreal.clone())
        .has_unfinished_process_outside(&[
            crate::sandbox::HANDSHAKE_NATIVE_SANDBOX_ADAPTER_ID,
            crate::sandbox::palmistry_watcher::PALMISTRY_WATCHER_ADAPTER_ID,
        ])
        .await?;
    if needs_the_check {
        tracing::info!(target: "handshake_core::restart_resume",
            "an unfinished sandbox process is recorded; startup recovery waits for the check of the sandboxes");
        sandbox_registry.check_ended().await;
    }
    perform_startup_recovery(surreal, reclaim_resource_scope, sandbox_registry).await
}

/// The unfinished sessions that startup recovery left as they are. The stored report has no field
/// for them, so without these lines a pass that finished nothing would read like a clean one.
fn left_open_warnings(
    left_open: &crate::process_ledger::restart_resume::SessionsLeftOpen,
) -> Vec<String> {
    let mut warnings = Vec::new();
    for held in &left_open.incomplete_records {
        warnings.push(format!(
            "startup recovery holds session {}: {} checkpoints and {} events after its checkpoint are stored without a complete owner; it is neither resumed nor failed",
            held.session_run_id, held.checkpoints, held.events
        ));
    }
    if !left_open.other_sign_in.is_empty() {
        warnings.push(format!(
            "startup recovery left {} unfinished sessions untouched because they belong to another sign-in of the same account: {}",
            left_open.other_sign_in.len(),
            left_open.other_sign_in.join(", ")
        ));
    }
    if left_open.without_scope > 0 {
        warnings.push(format!(
            "startup recovery left {} unfinished sessions untouched because they are stored without a complete owner",
            left_open.without_scope
        ));
    }
    warnings
}

pub(super) fn record_startup_recovery_report(
    restart_report: &crate::session_checkpoint::ResumeReport,
) -> Result<(), Box<dyn std::error::Error>> {
    write_startup_recovery_report(restart_report)?;
    let held = crate::process_ledger::restart_resume::held_session_reasons(restart_report);
    tracing::info!(
        target: "handshake_core::restart_resume",
        sessions_examined = restart_report.sessions_examined,
        sessions_resumed = restart_report.sessions_resumed.len(),
        sessions_recovery_failed = restart_report.sessions_recovery_failed.len() - held.len(),
        sessions_held = held.len(),
        sessions_held_reasons = ?held,
        "startup restart-resume outcome recorded against embedded SurrealDB"
    );
    Ok(())
}


pub(super) fn startup_recovery_only_requested() -> bool {
    std::env::var("HANDSHAKE_STARTUP_RECOVERY_ONLY")
        .ok()
        .as_deref()
        == Some("1")
}

fn write_startup_recovery_report(
    report: &crate::session_checkpoint::ResumeReport,
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(path) = std::env::var_os("HANDSHAKE_STARTUP_RECOVERY_REPORT_FILE").map(PathBuf::from)
    else {
        return Ok(());
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let held = crate::process_ledger::restart_resume::held_session_reasons(report);
    let payload = serde_json::json!({
        "report_id": report.report_id,
        "sessions_examined": report.sessions_examined,
        "sessions_resumed": report.sessions_resumed.len(),
        "sessions_recovery_failed": report.sessions_recovery_failed.len() - held.len(),
        "sessions_held": held.len(),
        "sessions_held_reasons": held,
        "fr_events_emitted": report.fr_events_emitted,
    });
    std::fs::write(path, serde_json::to_vec_pretty(&payload)?)?;
    Ok(())
}


fn restart_resume_boot_timeout() -> Duration {
    std::env::var("HANDSHAKE_RESTART_RESUME_BOOT_TIMEOUT_MS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|millis| *millis > 0)
        .map(Duration::from_millis)
        .unwrap_or(RESTART_RESUME_BOOT_TIMEOUT_DEFAULT)
}
