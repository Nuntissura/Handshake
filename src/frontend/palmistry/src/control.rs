//! The Palmistry CONTROL channel (MT-089, §6.13.3 + §6.13.4).
//!
//! Palmistry is controlled over a cross-platform local socket (interprocess 2.x: a Unix domain socket
//! on Unix, a Windows named pipe on Windows, behind one API). The protocol is newline-delimited JSON
//! [`ControlMessage`] values.
//!
//! # HARD design rule: CONTROL only, never liveness (RISK-009-3 / §6.13.4)
//!
//! This socket carries CONTROL commands ONLY (`Shutdown`, `Ping`, `CrashContext`, `HandshakeHello`).
//! Liveness is NEVER requested over it. A frozen Handshake could not answer a request-response liveness
//! probe, so a blocking liveness call here would make the watcher block / false-timeout exactly when it
//! is needed. Liveness is observed PASSIVELY from the shared ring (MT-090: `read_heartbeat`). The
//! `Ping`/`Pong` here is only a connectivity sanity check that explicitly DOES NOT drive any
//! freeze/crash decision and DOES NOT cause Palmistry to exit (AC-009-3).
//!
//! # Framing
//!
//! One JSON object per line (`\n`-terminated). This is the simplest robust framing for a control
//! channel: a `BufReader::read_line` on the server, a `writeln!` on the client. Each line is a complete
//! [`ControlMessage`]; partial lines are never acted on.

use std::io::{self, BufRead, BufReader, Write};
use std::path::PathBuf;

use interprocess::local_socket::traits::Listener as _;
use interprocess::local_socket::{GenericNamespaced, ListenerOptions, Name, ToNsName};
use serde::{Deserialize, Serialize};

/// A typed control message exchanged over the local socket. Tagged JSON so the wire form is explicit
/// and self-describing (`{"type":"Shutdown"}` etc.) and a future variant cannot be silently confused
/// with an existing one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ControlMessage {
    /// Handshake's startup handshake: announces the parent pid + session so Palmistry can ACK that it
    /// is watching the right process. (The watcher already has these from its CLI/env config; this is
    /// the over-socket confirmation Handshake sends after the spawn — MT-094 produces it.)
    HandshakeHello {
        /// The parent pid Handshake believes it is.
        parent_pid: u32,
        /// The session id.
        session_id: String,
    },
    /// Connectivity sanity check. NOT a liveness probe (see module docs). Replied to with [`ControlReply::Pong`].
    /// MUST NOT cause Palmistry to exit.
    Ping,
    /// The MT-092 hand-off: Handshake (or its in-process crash hook) passes a crash-context address +
    /// the faulting thread id so Palmistry can write a minidump for that thread. MT-092 fills the
    /// capture; here the message is defined + accepted so the protocol is stable. Carries NO project
    /// text — only numeric addresses/ids (the typed-allowlist stance of the whole substrate).
    CrashContext {
        /// Address (as a u64) of the shared crash-context blob Handshake exported.
        crash_context_addr: u64,
        /// OS thread id of the faulting thread.
        faulting_thread_id: u64,
    },
    /// Register a child process for passive no-progress stall detection (MT-106). The socket carries
    /// only the control fact: which child pid/session and which passive liveness source to observe. The
    /// watch itself happens on Palmistry's polling thread, never by asking the child over this socket.
    RegisterChild {
        /// OS pid of the child process being watched.
        pid: u32,
        /// Opaque launcher-supplied child-session token so reused pids do not collide.
        child_session_id: u64,
        /// Passive source kind.
        liveness_kind: ControlChildLivenessKind,
        /// Local reference to the passive liveness source. For `FileCounter`, this is a local file path
        /// whose contents are a numeric counter.
        liveness_ref: PathBuf,
        /// No-progress threshold in milliseconds. `0` means Palmistry's default threshold.
        threshold_ms: u64,
        /// When the launcher's child was created, in 100 ns units, if the launcher knows it. A process that holds
        /// `pid` with another creation time is not the child.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        creation_time_100ns: Option<u64>,
        /// The child is an MCP server, whose launcher says on deregistration whether it ended unasked.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        mcp_server: bool,
    },
    /// Stop watching a previously registered child process.
    DeregisterChild {
        /// OS pid of the child process.
        pid: u32,
        /// Opaque launcher-supplied child-session token.
        child_session_id: u64,
        /// The launcher did not ask the child to end, and it did.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        unexpected_end: bool,
    },
    /// The ONE deliberate exit command. On receipt Palmistry shuts down promptly + cleanly and records
    /// NO crash (the §6.13 clean-shutdown rule). This is the ONLY message that ends the watcher's life
    /// short of a bounded post-parent-death finalize.
    Shutdown,
    /// Fresh signed identity challenge; public material only, never a key provision message.
    ProvenanceChallengeV1 {
        identity: WatcherSigningIdentity,
        challenge: [u8; 32],
        transport_public_key: [u8; 32],
    },
}

/// Passive liveness source kind for [`ControlMessage::RegisterChild`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ControlChildLivenessKind {
    FileCounter,
}

/// A reply Palmistry sends back on the same connection. Kept minimal: the control channel is
/// fire-and-mostly-forget; only `Ping` expects a `Pong`, and `Shutdown`/`Hello` get an `Ack`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ControlReply {
    /// Reply to [`ControlMessage::Ping`].
    Pong,
    ProvenanceReadyV1 {
        // Boxed so this variant does not size the whole enum (clippy::large_enum_variant); serde
        // serializes a Box transparently, so the wire shape is unchanged.
        identity: Box<WatcherSigningIdentity>,
        challenge: [u8; 32],
        transport_public_key: [u8; 32],
        public_verifier: [u8; 32],
        signature: Vec<u8>,
    },
    /// Generic acknowledgement (Hello / CrashContext / Shutdown received).
    Ack,
    /// The message decoded, but the requested side effect failed. The code is closed and typed so the
    /// control channel does not carry paths, command lines, or free-text diagnostics.
    Error { code: ControlErrorCode },
}

/// Closed error codes for control-message side-effect failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ControlErrorCode {
    SigningUnavailable,
    SigningIdentityMismatch,
    ChildRegisterFailed,
    ChildNotRegistered,
}

/// Build the interprocess `Name` for `socket_name` in the GENERIC NAMESPACED form (always supported on
/// every platform: an abstract-ish namespaced name — a `\\.\pipe\<name>` pipe on Windows, an abstract
/// or `/tmp`-backed socket on Unix). Centralized so the server and any client derive the identical
/// name.
pub fn control_name(socket_name: &str) -> io::Result<Name<'_>> {
    socket_name.to_ns_name::<GenericNamespaced>()
}

/// The decision a handler made about one received message — does the watcher keep running or begin its
/// shutdown? Returned by [`handle_message`] so the lifecycle owns the exit, not the socket layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlOutcome {
    /// Keep running (Ping / Hello / CrashContext).
    Continue,
    /// A `Shutdown` arrived: begin a clean exit.
    Shutdown,
}

/// Pure message handler: maps a received [`ControlMessage`] to the reply to send and the lifecycle
/// outcome. Side-effect free so it is unit-testable in isolation (the socket I/O is tested via the
/// real round-trip in `serve_once`-style tests). The CONTROL-only invariant is visible here: NOTHING
/// in this match consults or affects liveness, and only `Shutdown` returns `ControlOutcome::Shutdown`.
pub fn handle_message(msg: &ControlMessage) -> (ControlReply, ControlOutcome) {
    match msg {
        ControlMessage::ProvenanceChallengeV1 { .. } => (
            ControlReply::Error {
                code: ControlErrorCode::SigningUnavailable,
            },
            ControlOutcome::Continue,
        ),
        ControlMessage::Ping => (ControlReply::Pong, ControlOutcome::Continue),
        ControlMessage::HandshakeHello { .. } => (ControlReply::Ack, ControlOutcome::Continue),
        ControlMessage::CrashContext { .. } => (ControlReply::Ack, ControlOutcome::Continue),
        ControlMessage::RegisterChild { .. } => (ControlReply::Ack, ControlOutcome::Continue),
        ControlMessage::DeregisterChild { .. } => (ControlReply::Ack, ControlOutcome::Continue),
        ControlMessage::Shutdown => (ControlReply::Ack, ControlOutcome::Shutdown),
    }
}

/// Serialize a [`ControlMessage`] to a single newline-terminated JSON line (the wire frame). The
/// symmetric counterpart of [`decode_message`]; the watcher binary only RECEIVES control messages (it
/// never sends them), so this helper is exercised by the protocol round-trip tests + by Handshake-side
/// senders (MT-094) rather than the watcher binary itself.
#[allow(dead_code)]
pub fn encode_message(msg: &ControlMessage) -> io::Result<String> {
    let mut line = serde_json::to_string(msg).map_err(io::Error::other)?;
    line.push('\n');
    Ok(line)
}

/// Parse one newline-stripped JSON line into a [`ControlMessage`].
pub fn decode_message(line: &str) -> io::Result<ControlMessage> {
    serde_json::from_str(line).map_err(io::Error::other)
}

/// The control-socket server. Owns the bound [`interprocess`] listener and drives the accept loop on a
/// dedicated thread (the lifecycle owns the thread; this type owns the protocol).
pub struct ControlServer {
    listener: interprocess::local_socket::Listener,
    socket_name: String,
}

#[derive(Debug)]
pub enum ControlConnectionError {
    Listener(io::Error),
    Peer(io::Error),
}

#[cfg(windows)]
enum ControlPipeReadiness {
    Data,
    Empty,
    Closed,
}

#[cfg(windows)]
fn control_pipe_write_limit(stream: &interprocess::local_socket::Stream) -> io::Result<usize> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Pipes::{GetNamedPipeInfo, PIPE_SERVER_END, PIPE_TYPE_MESSAGE};
    let interprocess::local_socket::Stream::NamedPipe(pipe) = stream;
    let (mut flags, mut output, mut input) = (0, 0, 0);
    if unsafe { GetNamedPipeInfo(pipe.inner().as_raw_handle(), &mut flags, &mut output, &mut input, std::ptr::null_mut()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if flags & PIPE_TYPE_MESSAGE != 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "expected byte control pipe"));
    }
    // FilePipeLocalInformation: client writes use InboundQuota; server writes use OutboundQuota.
    let capacity = if flags & PIPE_SERVER_END != 0 { output } else { input };
    if capacity == 0 {
        return Err(io::Error::new(io::ErrorKind::Unsupported, "control pipe reported no bounded write capacity"));
    }
    Ok(capacity as usize)
}

#[cfg(windows)]
fn control_pipe_readiness(stream: &interprocess::local_socket::Stream) -> io::Result<ControlPipeReadiness> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_BROKEN_PIPE, ERROR_PIPE_NOT_CONNECTED};
    use windows_sys::Win32::System::Pipes::PeekNamedPipe;
    let interprocess::local_socket::Stream::NamedPipe(pipe) = stream;
    let mut available = 0;
    // PIPE_NOWAIT empty reads are ERROR_NO_DATA, which interprocess maps to EOF.
    // Peek preserves the distinction between an empty live pipe and a closed peer.
    let ready = unsafe {
        PeekNamedPipe(
            pipe.inner().as_raw_handle(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            &mut available,
            std::ptr::null_mut(),
        )
    };
    if ready != 0 {
        return Ok(if available == 0 { ControlPipeReadiness::Empty } else { ControlPipeReadiness::Data });
    }
    match unsafe { GetLastError() } {
        ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED => Ok(ControlPipeReadiness::Closed),
        code => Err(io::Error::from_raw_os_error(code as i32)),
    }
}

fn wait_for_signed_peer_close(
    stream: &mut interprocess::local_socket::Stream,
    deadline: std::time::Instant,
) -> io::Result<()> {
    use std::io::Read;
    loop {
        if std::time::Instant::now() >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "signed shutdown peer-close deadline"));
        }
        #[cfg(windows)]
        match control_pipe_readiness(stream)? {
            ControlPipeReadiness::Closed => return Ok(()),
            ControlPipeReadiness::Empty => {
                std::thread::sleep(std::time::Duration::from_millis(2).min(
                    deadline.saturating_duration_since(std::time::Instant::now()),
                ));
                continue;
            }
            ControlPipeReadiness::Data => {}
        }
        let mut byte = [0];
        match stream.read(&mut byte) {
            Ok(0) => return Ok(()),
            Ok(_) => return Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected signed shutdown trailing data")),
            Err(error) if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {
                std::thread::sleep(std::time::Duration::from_millis(2).min(
                    deadline.saturating_duration_since(std::time::Instant::now()),
                ));
            }
            Err(error) => return Err(error),
        }
    }
}

impl ControlServer {
    /// Bind the control socket at `socket_name`. Fails if the name is taken / invalid — the caller
    /// treats a bind failure as a fatal startup error (a watcher with no control channel can never be
    /// cleanly shut down).
    pub fn bind(socket_name: &str) -> io::Result<Self> {
        let name = control_name(socket_name)?;
        let listener = ListenerOptions::new().name(name).create_sync()?;
        Ok(Self {
            listener,
            socket_name: socket_name.to_string(),
        })
    }

    /// The socket name this server is bound to (for logging).
    pub fn socket_name(&self) -> &str {
        &self.socket_name
    }

    /// Additive signed mode. Ordinary launches use the unchanged legacy control implementation.
    /// Each signed-mode frame and reply shares one deadline and owns its socket synchronously.
    pub fn serve_connection_with_signer(
        &self,
        on_message: &mut dyn FnMut(&ControlMessage) -> Result<(), ControlErrorCode>,
        signer: Option<&WatcherSigningBootstrap>,
    ) -> Result<ControlOutcome, ControlConnectionError> {
        use interprocess::local_socket::traits::Stream as _;
        use std::io::Read;
        let Some(signer) = signer else {
            return self
                .serve_connection(on_message)
                .map_err(ControlConnectionError::Listener);
        };
        struct OwnedConnection(interprocess::local_socket::Stream);
        impl Drop for OwnedConnection {
            fn drop(&mut self) {
                #[cfg(windows)]
                {
                    let interprocess::local_socket::Stream::NamedPipe(stream) = &self.0;
                    stream.inner().assume_flushed();
                }
            }
        }
        let mut conn = OwnedConnection(
            self.listener
                .accept()
                .map_err(ControlConnectionError::Listener)?,
        );
        let mut serve_peer = || -> io::Result<ControlOutcome> {
            conn.0.set_nonblocking(true)?;
            #[cfg(windows)]
            let write_limit = control_pipe_write_limit(&conn.0)?;
            let mut frame = Vec::with_capacity(1024);
            loop {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
                frame.clear();
                loop {
                    if std::time::Instant::now() >= deadline {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "signed control frame deadline",
                        ));
                    }
                    #[cfg(windows)]
                    match control_pipe_readiness(&conn.0)? {
                        ControlPipeReadiness::Data => {}
                        ControlPipeReadiness::Empty => {
                            std::thread::sleep(std::time::Duration::from_millis(2).min(
                                deadline.saturating_duration_since(std::time::Instant::now()),
                            ));
                            continue;
                        }
                        ControlPipeReadiness::Closed if frame.is_empty() => return Ok(ControlOutcome::Continue),
                        ControlPipeReadiness::Closed => return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof, "partial signed control frame",
                        )),
                    }
                    let mut byte = [0u8; 1];
                    let read_result = conn.0.read(&mut byte);
                    match read_result {
                        Ok(0) if frame.is_empty() => return Ok(ControlOutcome::Continue),
                        Ok(0) => {
                            return Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "partial signed control frame",
                            ))
                        }
                        Ok(_) if byte[0] == b'\n' => break,
                        Ok(_) => {
                            frame.push(byte[0]);
                            if frame.len() > 16384 {
                                return Err(io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    "signed control frame too large",
                                ));
                            }
                        }
                        Err(error)
                            if matches!(
                                error.kind(),
                                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                            ) =>
                        {
                            std::thread::sleep(std::time::Duration::from_millis(2).min(
                                deadline.saturating_duration_since(std::time::Instant::now()),
                            ));
                        }
                        Err(error) => return Err(error),
                    }
                }
                let msg: ControlMessage =
                    serde_json::from_slice(&frame).map_err(io::Error::other)?;
                let (reply, outcome) = match &msg {
                    ControlMessage::ProvenanceChallengeV1 {
                        identity,
                        challenge,
                        transport_public_key,
                    } => {
                        let reply = match signer.sign_challenge(
                            identity,
                            *challenge,
                            *transport_public_key,
                        ) {
                            Ok(signature) => ControlReply::ProvenanceReadyV1 {
                                identity: Box::new(signer.identity().clone()),
                                challenge: *challenge,
                                transport_public_key: *transport_public_key,
                                public_verifier: signer.public_verifier(),
                                signature,
                            },
                            Err(_) => ControlReply::Error {
                                code: ControlErrorCode::SigningIdentityMismatch,
                            },
                        };
                        (reply, ControlOutcome::Continue)
                    }
                    _ => {
                        let (reply, outcome) = handle_message(&msg);
                        match on_message(&msg) {
                            Ok(()) => (reply, outcome),
                            Err(code) => (ControlReply::Error { code }, ControlOutcome::Continue),
                        }
                    }
                };
                let mut output = serde_json::to_vec(&reply).map_err(io::Error::other)?;
                output.push(b'\n');
                let mut written = 0;
                while written < output.len() {
                    if std::time::Instant::now() >= deadline {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "signed control reply deadline",
                        ));
                    }
                    let remaining = &output[written..];
                    #[cfg(windows)]
                    let offered = &remaining[..remaining.len().min(write_limit)];
                    #[cfg(not(windows))]
                    let offered = remaining;
                    let write_result = conn.0.write(offered);
                    match write_result {
                        Ok(0) => {
                            #[cfg(windows)]
                            if !matches!(control_pipe_readiness(&conn.0)?, ControlPipeReadiness::Closed) {
                                std::thread::sleep(std::time::Duration::from_millis(2).min(
                                    deadline.saturating_duration_since(std::time::Instant::now()),
                                ));
                                continue;
                            }
                            return Err(io::Error::new(
                                io::ErrorKind::WriteZero,
                                "signed control reply closed",
                            ))
                        }
                        Ok(count) => written += count,
                        Err(error)
                            if matches!(
                                error.kind(),
                                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                            ) =>
                        {
                            std::thread::sleep(std::time::Duration::from_millis(2).min(
                                deadline.saturating_duration_since(std::time::Instant::now()),
                            ));
                        }
                        Err(error) => return Err(error),
                    }
                }
                // The resolved Stream's flush is a no-op; release is owned, including Windows no-limbo drop.
                if outcome == ControlOutcome::Shutdown {
                    // Native verifies this ACK before closing the same owned connection. Keep the
                    // response owner alive until that close; EOF alone is not a receipt assertion.
                    wait_for_signed_peer_close(&mut conn.0, deadline)?;
                    return Ok(outcome);
                }
            }
        };
        serve_peer().map_err(ControlConnectionError::Peer)
    }

    /// Accept exactly ONE connection, then read newline-delimited [`ControlMessage`]s from it until the
    /// peer disconnects OR a message resolves to [`ControlOutcome::Shutdown`]. Returns the outcome of
    /// the LAST message (or `Continue` if the peer simply disconnected). Each message gets its typed
    /// reply written back. `on_message` is invoked for every decoded message BEFORE the outcome is
    /// applied so the lifecycle can record side effects (e.g. note a CrashContext) without this layer
    /// owning that state.
    ///
    /// Blocking by design: this runs on the dedicated control thread. The lifecycle thread observes the
    /// shutdown via the shared flag the `on_message`/return path sets, never by blocking here.
    pub fn serve_connection(
        &self,
        on_message: &mut dyn FnMut(&ControlMessage) -> Result<(), ControlErrorCode>,
    ) -> io::Result<ControlOutcome> {
        let conn = self.listener.accept()?;
        // interprocess Stream is read+write; wrap the read half in a BufReader for line framing. The
        // Stream is Clone-free, so we read and write through the same handle via a BufReader that holds
        // it and a re-borrow for writes is not possible — instead split by buffering reads and writing
        // to a second handle obtained by re-accept is wrong. interprocess Stream implements Read+Write
        // on &Stream? No — so we keep the BufReader owning the stream and write through get_mut().
        let mut reader = BufReader::new(conn);
        let mut last = ControlOutcome::Continue;
        let mut line = String::new();
        loop {
            line.clear();
            let n = reader.read_line(&mut line)?;
            if n == 0 {
                // EOF: peer closed the connection. NOT a shutdown trigger (a dropped control connection
                // must NOT kill the watcher — §6.13.3: it closes ONLY on an explicit Shutdown).
                return Ok(last);
            }
            let trimmed = line.trim_end_matches(['\n', '\r']);
            if trimmed.is_empty() {
                continue;
            }
            let msg = decode_message(trimmed)?;
            let side_effect = on_message(&msg);
            let (reply, outcome) = handle_message(&msg);
            let reply = match side_effect {
                Ok(()) => reply,
                Err(code) => ControlReply::Error { code },
            };
            let reply_line = serde_json::to_string(&reply).map_err(io::Error::other)?;
            {
                let w = reader.get_mut();
                w.write_all(reply_line.as_bytes())?;
                w.write_all(b"\n")?;
                w.flush()?;
            }
            last = outcome;
            if outcome == ControlOutcome::Shutdown {
                return Ok(ControlOutcome::Shutdown);
            }
        }
    }
}

use crate::survivor_store::{SurvivorProbeResult, SurvivorRecord, SurvivorRecordKind};
use palmistry_control_protocol::{
    source_proof, SurvivorMinidumpStatus, SurvivorReport, SurvivorReportKind, SURVIVOR_REPORT_SCHEMA_ID,
};
pub use palmistry_control_protocol::{watcher_challenge_bytes, WatcherSigningIdentity};

fn valid_runtime_identity(identity: &WatcherSigningIdentity) -> bool {
    crate::cli::SigningRuntimeIdentity {
        runtime_instance_schema_id: identity.runtime_instance_schema_id.clone(),
        runtime_instance_id: identity.runtime_instance_id,
        runtime_host_scope_id: identity.runtime_host_scope_id.clone(),
        runtime_lease_protocol: identity.runtime_lease_protocol.clone(),
        runtime_lease_address: identity.runtime_lease_address,
        runtime_lease_port: identity.runtime_lease_port,
        parent_os_creation_time_100ns: identity.parent_os_creation_time_100ns,
    }
    .is_valid_for_session(identity.session_id)
}

/// Source-compatible signing identity only. No backend-issued native HMAC key is held here.
/// Deliberately has no Debug/Serialize implementation.
pub struct WatcherSigningBootstrap {
    identity: WatcherSigningIdentity,
    key: ed25519_dalek::SigningKey,
}
impl WatcherSigningBootstrap {
    pub fn from_private_seed(
        identity: WatcherSigningIdentity,
        seed: zeroize::Zeroizing<Vec<u8>>,
    ) -> io::Result<Self> {
        if seed.len() != 32
            || identity.protocol_version != 1
            || identity.session_id.is_nil()
            || identity.process_instance_id.is_nil()
            || identity.process_instance_id == identity.session_id
            || identity.parent_pid == 0
            || identity.watcher_pid == 0
            || identity.ring_version != 2
            || identity.record_size != 120
            || identity.launch_nonce == [0; 16]
            || !valid_runtime_identity(&identity)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid watcher signing bootstrap shape",
            ));
        }
        let exact =
            zeroize::Zeroizing::new(<[u8; 32]>::try_from(seed.as_slice()).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "signing seed must be exactly 32 bytes",
                )
            })?);
        let key = ed25519_dalek::SigningKey::from_bytes(&exact);
        Ok(Self { identity, key })
    }
    pub fn identity(&self) -> &WatcherSigningIdentity {
        &self.identity
    }
    pub fn public_verifier(&self) -> [u8; 32] {
        self.key.verifying_key().to_bytes()
    }
    /// Sign fresh public challenge plus exact current identity. This does not attest durable START.
    pub fn sign_challenge(
        &self,
        identity: &WatcherSigningIdentity,
        challenge: [u8; 32],
        transport_public_key: [u8; 32],
    ) -> io::Result<Vec<u8>> {
        use ed25519_dalek::Signer;
        if identity != &self.identity || challenge == [0; 32] || transport_public_key == [0; 32] {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "watcher provenance identity mismatch",
            ));
        }
        let bytes = watcher_challenge_bytes(identity, challenge, transport_public_key)?;
        Ok(self.key.sign(&bytes).to_bytes().to_vec())
    }
    /// The signed report of a local record, which the backend can import. `None` for a record of a child or
    /// of a stalled start: the backend knows no such kind, so that record stays local. Every report gets its own record id.
    pub fn sign_report(
        &self,
        record: &SurvivorRecord,
        parent_exit_code: Option<u32>,
        minidump_status: SurvivorMinidumpStatus,
    ) -> io::Result<Option<SurvivorReport>> {
        use ed25519_dalek::Signer;
        let (kind, heartbeat_stale_ms) = match record.kind {
            SurvivorRecordKind::Crash => (SurvivorReportKind::UnexpectedExit, None),
            SurvivorRecordKind::Freeze => (SurvivorReportKind::GuiFreeze, Some(record.stale_ms)),
            SurvivorRecordKind::ChildStall
            | SurvivorRecordKind::ChildExit
            | SurvivorRecordKind::StartStall => return Ok(None),
        };
        let mut report = SurvivorReport {
            heartbeat_stale_ms,
            host_scope_id: self.identity.runtime_host_scope_id.clone(),
            kind,
            launch_nonce: uuid::Uuid::from_bytes(self.identity.launch_nonce),
            minidump_status,
            observed_at_unix_ms: u64::try_from(record.captured_at_unix_ms).map_err(io::Error::other)?,
            os_hung_window_confirmed: record.probe_result == SurvivorProbeResult::NotResponding,
            parent_creation_time_100ns: self.identity.parent_os_creation_time_100ns,
            parent_exit_code,
            parent_pid: self.identity.parent_pid,
            process_uuid: self.identity.process_instance_id,
            record_id: uuid::Uuid::now_v7(),
            schema_id: SURVIVOR_REPORT_SCHEMA_ID.to_owned(),
            session_id: self.identity.session_id,
            source_proof: String::new(),
            watcher_creation_time_100ns: own_creation_time_100ns()?,
            watcher_pid: self.identity.watcher_pid,
        };
        report.source_proof = source_proof(&report, |bytes| self.key.sign(bytes).to_bytes())?;
        Ok(Some(report))
    }
}

/// The birth time of this process, as the app reads it from the process that it started.
#[cfg(windows)]
fn own_creation_time_100ns() -> io::Result<u64> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let [mut birth, mut exit, mut kernel, mut user] =
        [FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 }; 4];
    // SAFETY: the pseudo handle of this process and four valid out-pointers.
    if unsafe { GetProcessTimes(GetCurrentProcess(), &mut birth, &mut exit, &mut kernel, &mut user) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((u64::from(birth.dwHighDateTime) << 32) | u64::from(birth.dwLowDateTime))
}

#[cfg(not(windows))]
fn own_creation_time_100ns() -> io::Result<u64> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "the exact birth time of a process is read on Windows only",
    ))
}

/// Read one inherited PRIVATE pipe to EOF. Exact 32 bytes only, bounded time and zeroized buffers.
/// The seed never arrives via CLI/environment/control JSON/logging.
pub fn read_private_signing_seed(
    timeout: std::time::Duration,
) -> io::Result<zeroize::Zeroizing<Vec<u8>>> {
    let deadline = std::time::Instant::now() + timeout;
    let mut bytes = zeroize::Zeroizing::new(Vec::with_capacity(33));
    let mut scratch = zeroize::Zeroizing::new([0u8; 33]);
    #[cfg(windows)]
    let handle = {
        use windows_sys::Win32::Storage::FileSystem::{GetFileType, FILE_TYPE_PIPE};
        use windows_sys::Win32::System::Console::{GetStdHandle, STD_INPUT_HANDLE};
        // SAFETY: query our inherited stdin handle only; no transfer or foreign process handle.
        let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
        if handle.is_null() || unsafe { GetFileType(handle) } != FILE_TYPE_PIPE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "private signing bootstrap requires inherited pipe",
            ));
        }
        handle
    };
    #[cfg(unix)]
    {
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: valid out-pointer and our process's inherited stdin fd only.
        if unsafe { libc::fstat(libc::STDIN_FILENO, stat.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let stat = unsafe { stat.assume_init() };
        if stat.st_mode & libc::S_IFMT != libc::S_IFIFO {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "private signing bootstrap requires inherited pipe",
            ));
        }
    }
    loop {
        if std::time::Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "private signing bootstrap deadline elapsed",
            ));
        }
        let count: usize;
        #[cfg(windows)]
        {
            use windows_sys::Win32::Foundation::{GetLastError, ERROR_BROKEN_PIPE};
            use windows_sys::Win32::Storage::FileSystem::ReadFile;
            use windows_sys::Win32::System::Pipes::PeekNamedPipe;
            let mut available = 0;
            // SAFETY: borrowed inherited pipe handle, no read unless available bytes are reported.
            if unsafe {
                PeekNamedPipe(
                    handle,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                    &mut available,
                    std::ptr::null_mut(),
                )
            } == 0
            {
                let error = unsafe { GetLastError() };
                if error == ERROR_BROKEN_PIPE {
                    break;
                }
                return Err(io::Error::from_raw_os_error(error as i32));
            }
            if available == 0 {
                std::thread::sleep(
                    std::time::Duration::from_millis(5)
                        .min(deadline.saturating_duration_since(std::time::Instant::now())),
                );
                continue;
            }
            let mut read = 0;
            let want = available.min((33 - bytes.len()) as u32);
            if unsafe {
                ReadFile(
                    handle,
                    scratch.as_mut_ptr(),
                    want,
                    &mut read,
                    std::ptr::null_mut(),
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            count = read as usize;
        }
        #[cfg(unix)]
        {
            let mut poll = libc::pollfd {
                fd: libc::STDIN_FILENO,
                events: libc::POLLIN,
                revents: 0,
            };
            let wait = deadline
                .saturating_duration_since(std::time::Instant::now())
                .as_millis()
                .min(20) as i32;
            // SAFETY: one valid fd poll record; bounded timeout before a pipe read.
            let result = unsafe { libc::poll(&mut poll, 1, wait) };
            if result < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            if result == 0 {
                continue;
            }
            if poll.revents & (libc::POLLIN | libc::POLLHUP) == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "private signing pipe became unavailable",
                ));
            }
            let read = unsafe {
                libc::read(
                    libc::STDIN_FILENO,
                    scratch.as_mut_ptr().cast(),
                    33 - bytes.len(),
                )
            };
            if read < 0 {
                return Err(io::Error::last_os_error());
            }
            count = read as usize;
        }
        if count == 0 {
            break;
        }
        bytes.extend_from_slice(&scratch[..count]);
        zeroize::Zeroize::zeroize(&mut *scratch);
        if bytes.len() > 32 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "private signing seed exceeds 32 bytes",
            ));
        }
    }
    if bytes.len() != 32 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "private signing seed must be exactly 32 bytes",
        ));
    }
    Ok(bytes)
}
