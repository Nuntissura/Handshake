//! A permission that ended. `refused`: before the program starts, so no device is opened. `revoked`: with one window open,
//! which goes on; a second one gets no claim, and a lost device is not replaced.

use std::time::Duration;

use handshake_kernel_authority::Revoker;
use handshake_shell::{Action, EndAfter, ExitKind, ProgramConfig, ProgramOutcome, WindowKind};

use crate::check;
use crate::program::{keep_drawing, layer, open, wait, window, PANE, ROOT};

const REASON: &str = "generation.revoked";

pub fn configure(config: &mut ProgramConfig, revoker: Revoker) -> std::thread::JoinHandle<()> {
    config.plan = vec![Action::AwaitPresented(1), open(WindowKind::DetachedPane, PANE)];
    config.end_after = EndAfter { time: Some(Duration::from_secs(20)), frames_presented: None };
    config.content = Some(Box::new(move |_, _, kind| {
        // The first window has its claim by now.
        check(kind == WindowKind::Root, || "before a window claim: a second window got one without permission".into());
        revoker.revoke();
        Ok(())
    }));
    std::thread::spawn(|| {
        if wait("a window", Duration::from_secs(10), || !window(ROOT).is_null()) {
            let drawn = || layer(c"hsk_submits") >= 30;
            keep_drawing(drawn);
            check(drawn(), || "the window that was open stopped drawing".into());
            // The Vulkan layer reads these at each submission: the next one loses the device.
            std::env::set_var("HSK_LOSE_AT", "1");
            std::env::set_var("HSK_LOSSES", "1");
            keep_drawing(|| window(ROOT).is_null());
        }
    })
}

pub fn judge(run: &str, outcome: &ProgramOutcome) {
    check(outcome.detail == Some(REASON), || format!("{run}: ended for another reason: {outcome:?}"));
    if run == "refused" {
        let refused = outcome.kind == ExitKind::NoDeviceAuthority && outcome.report.is_none();
        return check(refused, || format!("before the device: not refused: {outcome:?}"));
    }
    let Some(report) = &outcome.report else { return check(false, || format!("no report: {outcome:?}")) };
    let present = &report.present;
    for (fact, holds) in [
        ("before a window claim: one claim, one window refused", report.ledger_admitted == 1 && report.plan_refused == 1),
        ("before recovery: a lost device, none in its place", present.device_losses == 1 && present.device_rebinds == 0),
        ("what was admitted is settled", report.settled && present.claims_settled == 1 && present.claims_abandoned == 0),
    ] {
        check(holds, || format!("{fact}: {report:?}"));
    }
}
