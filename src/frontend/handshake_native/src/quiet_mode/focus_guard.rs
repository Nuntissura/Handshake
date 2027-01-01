//! WP-KERNEL-011 MT-030 — Focus-audit / quiet-operation guard (HBR-QUIET; GLOBAL-BUILD-046..054).
//!
//! ## What this guards
//!
//! HBR-QUIET requires that the native shell NEVER steals OS focus, NEVER pops a window to the
//! foreground, and NEVER hijacks keyboard input during model-driven or background operation. This
//! module is the **runtime/compile-time anchor** for that guarantee: it holds the list and the token.
//! The only check is the ban in `clippy.toml`; nothing here makes a build fail.
//!
//! ## Why the shell is focus-safe
//!
//! The shell is focus-safe **by construction**:
//!
//! - The native shell calls NO Win32 foreground/input-injection API at all. Screenshot capture
//!   (`mcp::screenshot`) uses the exact-HWND Windows Graphics Capture compositor API; it changes no
//!   Z-order and never activates a window. The reviewed dependency is exactly pinned in Cargo.toml
//!   and Cargo.lock so a semver-compatible implementation cannot silently change this boundary.
//! - Detached pop-out windows are created with `egui::ViewportBuilder::with_active(false)`
//!   (`popout_window.rs`), so the OS does not raise them to the foreground or move focus on creation.
//! - The MCP steering channel's `focus` action maps to `accesskit::Action::Focus` — **in-app widget
//!   keyboard focus** for AccessKit navigation — never an OS-window foreground call.
//!
//! This guard is GPU-free and never renders.
//!
//! ## The `ForegroundExceptionToken`
//!
//! If a future feature ever legitimately needs to foreground a window (e.g. an explicit operator
//! "bring Handshake to front" command), it must construct a [`ForegroundExceptionToken`] via
//! [`request_foreground_exception`] with a stated reason. The token is the single auditable choke
//! point for such a feature.

/// The set of Win32 APIs that steal OS focus, foreground a window, or inject input. Introducing a
/// call to any of these into `src/frontend/**` is an HBR-QUIET violation unless it is gated behind a
/// [`ForegroundExceptionToken`].
///
/// Keep this list and the ban in `clippy.toml` equal by hand.
pub const BANNED_FOCUS_APIS: &[&str] = &[
    "SetForegroundWindow",
    "BringWindowToTop",
    "SetActiveWindow",
    "SwitchToThisWindow",
    "AllowSetForegroundWindow",
    "SetFocus",
    "SetWindowPos",
    "ShowWindow",
    "ShowWindowAsync",
    "AttachThreadInput",
    "keybd_event",
    "mouse_event",
    "SendInput",
];

/// A capability token proving that a foreground/focus activation was **explicitly requested** (e.g.
/// by an operator command), not silently performed during automated or background operation.
///
/// The only constructor is [`request_foreground_exception`], so the token cannot be forged elsewhere;
/// the source-audit allow-list keys on its presence. It carries the human-stated reason it was
/// granted, giving any future foreground call site an audit trail.
#[derive(Debug)]
pub struct ForegroundExceptionToken {
    reason: &'static str,
}

impl ForegroundExceptionToken {
    /// The human-stated reason the foreground exception was granted (audit trail).
    pub fn reason(&self) -> &'static str {
        self.reason
    }
}

/// Request an explicit foreground/focus-activation exception, recording the human reason.
///
/// This is the ONLY way to obtain a [`ForegroundExceptionToken`]. Any code path that foregrounds a
/// window or moves OS focus MUST hold a token obtained here; the source-audit (`test_focus_audit_quiet`)
/// allow-lists Win32 focus calls only when they are reached through a token. There is currently no
/// such call site in the shell — the shell is focus-safe by construction — so this exists as the
/// auditable choke point for any future operator-driven foreground feature.
pub fn request_foreground_exception(reason: &'static str) -> ForegroundExceptionToken {
    ForegroundExceptionToken { reason }
}

/// Install / assert the quiet-mode guarantee at startup.
///
/// Called from `main.rs` before the event loop. In **debug** builds it logs that the quiet-mode
/// invariant is active (the enforced invariant is the compile-time/source-audit ban — there is no
/// runtime focus call to intercept because the shell never makes one). In **release** builds it is a
/// no-op; the source-audit test is the binding gate.
///
/// Returns the count of APIs in the banned set so a caller (or a smoke test) can assert the guard was
/// wired with a non-empty ban list rather than a tautological no-op.
pub fn assert_quiet_mode_installed() -> usize {
    #[cfg(debug_assertions)]
    {
        tracing::debug!(
            banned_focus_apis = BANNED_FOCUS_APIS.len(),
            "HBR-QUIET: quiet-mode guard active; shell makes no Win32 foreground/input-injection call"
        );
    }
    BANNED_FOCUS_APIS.len()
}
