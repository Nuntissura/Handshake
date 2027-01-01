use std::{
    collections::{HashMap, HashSet},
    future::Future,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout, Command as TokioCommand},
    sync::watch,
};
use uuid::Uuid;

use crate::model_runtime::{
    decode_warm_agent_frame, encode_warm_agent_frame, WarmAgentFrameStream,
    WarmAgentGenerateRequest, WarmAgentGuestFrame, WarmAgentHostFrame, WarmAgentProtocolError,
    WarmAgentTransport, WarmVmTransportError, WARM_AGENT_MAX_FRAME_BYTES,
};
use crate::sandbox::handshake_native::process_creation_time_100ns;
use crate::sandbox::wsl2_podman::wsl_detection::default_wsl_exe;
use crate::sandbox::{
    encode_guest_channel_exec_request, parse_guest_channel_exec_result, AdapterCapabilities,
    AdapterId, BindMode, BindSpec, Command, DetachedProcessIdentity, ExecResult, GpuPassthrough,
    IsolationStrength, IsolationTier, NetPolicy, PlannedStart, ProcessHandle, ProcessSpec,
    ProcessStatus, ResourceLimits, RestartCleanupOutcome, SandboxAdapter, SandboxAdapterError,
    Signal, SnapshotRef, ThroughputClass,
};

use super::guest_agent::{
    warm_agent_unavailable_detail, CLOUD_HYPERVISOR_WARM_AGENT_CMDLINE_KEY,
    CLOUD_HYPERVISOR_WARM_AGENT_GUEST_PATH_METADATA_KEY, CLOUD_HYPERVISOR_WARM_AGENT_HOST_PATH_ENV,
    CLOUD_HYPERVISOR_WARM_AGENT_REQUIRED_TRANSPORT, CLOUD_HYPERVISOR_WARM_AGENT_UNAVAILABLE_REASON,
};
use super::warm_agent_package::{
    validate_warm_agent_package_candidate_with_runtime_probe, WarmAgentGuestPackageManifest,
    WarmAgentPackageError,
};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x08000000;

pub const CLOUD_HYPERVISOR_ADAPTER_ID: &str = "cloud_hypervisor";

/// Serial-console framing markers emitted by the initramfs `/init`. The guest
/// prints `BEGIN`, then the command's combined stdout/stderr, then
/// `END rc=<code>` before powering off.
const HSK_BEGIN_MARKER: &str = "---HSK-BEGIN---";
const HSK_END_PREFIX: &str = "---HSK-END rc=";
const HSK_END_SUFFIX: &str = "---";

/// Read-write write-back framing. For every `hsk.rw=` path the init script tars
/// the guest paths to serial as a single base64 blob between these markers; the
/// host extracts that tar and copies changed files back to the host bind path.
const HSK_FILES_BEGIN_MARKER: &str = "---HSK-FILES-BEGIN---";
const HSK_FILES_END_MARKER: &str = "---HSK-FILES-END---";

/// The PROVEN per-exec `/init` (verbatim logic). It mounts the synthetic
/// filesystems, installs busybox applets, base64-decodes the command from
/// `hsk.cmd=`, runs it between the BEGIN/END markers, and — when `hsk.rw=` lists
/// guest-relative paths — tars those paths to serial as base64 between the
/// FILES markers so the host can write them back. Finally it powers off.
const INIT_SCRIPT: &str = r#"#!/bin/busybox sh
/bin/busybox mkdir -p /proc /sys /dev /bin /tmp
/bin/busybox mount -t proc proc /proc
/bin/busybox mount -t sysfs sysfs /sys
/bin/busybox --install -s /bin
CMD=$(cat /proc/cmdline | tr ' ' '\n' | grep '^hsk.cmd=' | cut -d= -f2- | base64 -d)
RW=$(cat /proc/cmdline | tr ' ' '\n' | grep '^hsk.rw=' | cut -d= -f2- | base64 -d 2>/dev/null)
echo "---HSK-BEGIN---"
sh -c "$CMD"
echo "---HSK-END rc=$?---"
if [ -n "$RW" ]; then
  echo "---HSK-FILES-BEGIN---"
  tar -C / -cf - $RW 2>/dev/null | base64 -w0
  echo ""
  echo "---HSK-FILES-END---"
fi
poweroff -f"#;

/// `ProcessSpec.metadata` key whose value `"persistent"` switches `spawn` from
/// the default ephemeral-per-exec model to the persistent-VM model required for
/// snapshot/restore. Any other value (or absence) keeps the proven ephemeral
/// path byte-for-byte unchanged.
pub const SANDBOX_MODE_METADATA_KEY: &str = "hsk.sandbox.mode";
/// The `SANDBOX_MODE_METADATA_KEY` value that selects the persistent-VM model.
pub const SANDBOX_MODE_PERSISTENT: &str = "persistent";
/// Legacy `ProcessSpec.metadata` key carrying the persistent-VM idle timeout in
/// milliseconds (Master Spec §3.5.7 #6 idle auto-kill). New callers should use
/// the typed `ProcessSpec.idle_timeout_ms`; this key remains a compatibility
/// fallback for pre-field persisted specs and scripts.
pub const SANDBOX_IDLE_TIMEOUT_METADATA_KEY: &str = "hsk.sandbox.idle_timeout_ms";

/// Marker the persistent `/init` records once in guest RAM. State-preservation
/// tests use the adjacent `/tmp/hsk-tick` value to prove restore resumed instead
/// of rebooting.
const HSK_BOOT_ONCE_MARKER: &str = "HSK-BOOT-ONCE";

/// The `/init` baked into the persistent-VM initramfs. It mounts the synthetic
/// filesystems, installs busybox applets, records the one-shot boot marker and
/// tick counter in guest RAM under `/tmp`, then starts a small serial-socket
/// command agent on `/dev/ttyS0`. The foreground loop keeps updating
/// `/tmp/hsk-tick` and NEVER powers off, so the VM stays live for
/// `ch-remote pause` + `snapshot`. The incrementing tick counter is the
/// observable RAM state that proves a restore resumed rather than rebooted.
const AGENT_INIT_SCRIPT: &str = r#"#!/bin/busybox sh
/bin/busybox mkdir -p /proc /sys /dev /bin /tmp
/bin/busybox mount -t proc proc /proc
/bin/busybox mount -t sysfs sysfs /sys
/bin/busybox mount -t devtmpfs devtmpfs /dev 2>/dev/null || true
/bin/busybox --install -s /bin
/bin/busybox ip link set lo up 2>/dev/null || /bin/busybox ifconfig lo up 2>/dev/null || true
echo "HSK-BOOT-ONCE" >/tmp/hsk-boot-once
agent_loop() {
  stty -F /dev/ttyS0 -echo 2>/dev/null || true
  exec 3<>/dev/ttyS0 || exit 1
  echo "HSK-AGENT-READY protocol=hsk.guest_channel version=1 agent=busybox" >&3
  while IFS= read -r line <&3; do
    case "$line" in
      HSK-EXEC\ *)
        set -- $line
        req="$2"
        cmd_b64="$3"
        stdin_b64="$4"
        out="/tmp/hsk-out-$req"
        err="/tmp/hsk-err-$req"
        in="/tmp/hsk-in-$req"
        dec="/tmp/hsk-decode-err-$req"
        cmd=$(echo "$cmd_b64" | base64 -d 2>"$dec") || {
          msg=$(base64 -w0 "$dec" 2>/dev/null)
          [ -n "$msg" ] || msg="-"
          echo "HSK-AGENT-ERROR $req DECODE $msg" >&3
          rm -f "$dec"
          continue
        }
        if [ "$stdin_b64" != "-" ]; then
          echo "$stdin_b64" | base64 -d > "$in" 2>"$err"
          if [ $? -ne 0 ]; then
            msg=$(base64 -w0 "$err" 2>/dev/null)
            [ -n "$msg" ] || msg="-"
            echo "HSK-AGENT-ERROR $req STDIN_DECODE $msg" >&3
            rm -f "$out" "$err" "$in" "$dec"
            continue
          fi
          sh -c "$cmd" < "$in" > "$out" 2> "$err"
        else
          sh -c "$cmd" > "$out" 2> "$err"
        fi
        rc=$?
        out_b64=$(base64 -w0 "$out" 2>/dev/null)
        err_b64=$(base64 -w0 "$err" 2>/dev/null)
        [ -n "$out_b64" ] || out_b64="-"
        [ -n "$err_b64" ] || err_b64="-"
        echo "HSK-EXEC-DONE $req $rc $out_b64 $err_b64" >&3
        rm -f "$out" "$err" "$in" "$dec"
        ;;
      HSK-PING\ *)
        set -- $line
        echo "HSK-PONG $2" >&3
        ;;
      *)
        ;;
    esac
  done
}
warm_agent_loop() {
  warm_agent=$(cat /proc/cmdline | tr ' ' '\n' | grep '^hsk.warm_agent=' | cut -d= -f2-)
  [ -n "$warm_agent" ] || return 2
  stty -F /dev/ttyS0 -echo 2>/dev/null || true
  exec 3<>/dev/ttyS0 || exit 1
  if [ ! -x "$warm_agent" ]; then
    echo '{"type":"error","code":"warm_agent_missing","message":"configured warm agent is not executable"}' >&3
    return 1
  fi
  warm_agent_dir=${warm_agent%/*}
  [ "$warm_agent_dir" != "$warm_agent" ] || warm_agent_dir="/"
  warm_agent_err="/tmp/hsk-warm-agent.err"
  : >"$warm_agent_err"
  PATH="$warm_agent_dir:$PATH" HSK_WARM_AGENT_TRANSPORT=serial "$warm_agent" <&3 >&3 2>"$warm_agent_err"
  rc=$?
  msg=$(base64 -w0 "$warm_agent_err" 2>/dev/null)
  [ -n "$msg" ] || msg="-"
  echo "{\"type\":\"error\",\"request_id\":null,\"code\":\"warm_agent_exit\",\"message\":\"warm-agent exited rc=$rc stderr_b64=$msg\"}" >&3
  return "$rc"
}
if cat /proc/cmdline | tr ' ' '\n' | grep -q '^hsk.warm_agent='; then
  while true; do warm_agent_loop 2>/tmp/hsk-warm-agent-launch.err; /bin/busybox sleep 1; done &
else
  while true; do agent_loop 2>/tmp/hsk-agent.err; /bin/busybox sleep 1; done &
fi
i=0
while true; do echo "$i" >/tmp/hsk-tick; i=$((i+1)); /bin/busybox sleep 1; done"#;

/// Poll interval while waiting for WSL-side socket/file paths to appear.
const PERSISTENT_POLL_INTERVAL_MS: u64 = 250;
const SERIAL_AGENT_BRIDGE_MAX_ARG_FRAME_BYTES: usize = 16 * 1024;
const WARM_AGENT_BRIDGE_STDERR_TAIL_BYTES: usize = 16 * 1024;
const WARM_AGENT_SNAPSHOT_MARKER_FILE: &str = ".hsk-warm-agent-guest-path";
const COMMITTED_MEMORY_SNAPSHOT_MARKER_FILE: &str = ".hsk-committed-memory-mib";
const VM_ROOT_OWNER_TOKEN_FILE: &str = ".hsk-owner-token";
/// `PID CREATION_TIME` of the backend process that created the root. The
/// creation time tells the owner from a later process with the same PID; builds
/// before it existed wrote the PID alone.
const VM_ROOT_OWNER_PID_FILE: &str = ".hsk-owner-pid";
/// Prefix of a root that does not carry all its markers yet.
const VM_ROOT_STAGING_PREFIX: &str = ".hsk-new-";

/// Proven-working defaults for the host WSL2 sandbox layout. Every field is
/// overridable via a `HANDSHAKE_CH_*` environment variable so the adapter stays
/// disk-agnostic per [GLOBAL-PORTABILITY] (no hardcoded absolute path is baked
/// into a build the operator cannot redirect after a project move).
const DEFAULT_DISTRO: &str = "Ubuntu";
/// Root of the sandbox layout inside WSL. `HANDSHAKE_SANDBOX_ROOT` names it;
/// without it the root is found inside WSL when the adapter starts, because a
/// home directory is machine-local and must not be compiled in. The variables
/// for single paths win over it.
const SANDBOX_ROOT_ENV: &str = "HANDSHAKE_SANDBOX_ROOT";
const SANDBOX_DIR_NAME: &str = "handshake-sandbox";
/// Stands for the root until it has been found; never passed to a shell.
const UNRESOLVED_SANDBOX_ROOT: &str = "~/handshake-sandbox";

fn sandbox_root_or_unresolved(configured: Option<String>) -> String {
    configured
        .map(|root| root.trim().trim_end_matches('/').to_string())
        .filter(|root| !root.is_empty())
        .unwrap_or_else(|| UNRESOLVED_SANDBOX_ROOT.to_string())
}

fn default_sandbox_root() -> String {
    sandbox_root_or_unresolved(std::env::var(SANDBOX_ROOT_ENV).ok())
}

fn default_work_dir() -> String {
    default_sandbox_root()
}

fn default_ch_bin() -> String {
    format!("{}/bin/cloud-hypervisor", default_sandbox_root())
}

/// `ch-remote` CLI used to drive a live persistent VM (pause + snapshot). Lives
/// beside `cloud-hypervisor` in the proven layout, overridable via
/// `HANDSHAKE_CH_REMOTE_BIN`.
fn default_ch_remote_bin() -> String {
    format!("{}/bin/ch-remote", default_sandbox_root())
}

fn default_kernel() -> String {
    format!("{}/vmlinux-6.1.102", default_sandbox_root())
}

fn default_initramfs() -> String {
    format!("{}/initramfs.cpio", default_sandbox_root())
}
/// WSL-side busybox used as the only guest userland baked into the per-exec
/// initramfs. Overridable via `HANDSHAKE_CH_BUSYBOX` so the adapter stays
/// portable per [GLOBAL-PORTABILITY].
const DEFAULT_BUSYBOX: &str = "/usr/bin/busybox";
const DEFAULT_MEMORY_MIB: u32 = 256;
const DEFAULT_VCPUS: u32 = 1;
const DEFAULT_COMMAND_TIMEOUT_MS: u64 = 60_000;
const DEFAULT_BALLOON_SIZE_MIB: u32 = 0;
const DEFAULT_BALLOON_DEFLATE_ON_OOM: bool = true;
const DEFAULT_BALLOON_FREE_PAGE_REPORTING: bool = true;
/// Probe / log-read commands are quick; keep them well under the boot timeout.
const DEFAULT_PROBE_TIMEOUT_MS: u64 = 15_000;
const PROBE_TIMEOUT_MS: u64 = DEFAULT_PROBE_TIMEOUT_MS;
/// Longer than the rollback of a failed start takes at most: 5 s for its child and three
/// reclaims of `PROBE_TIMEOUT_MS`.
const START_ROLLBACK_LIMIT: Duration = Duration::from_secs(55);
/// How long a kill waits for the execs that it told to stop.
const EXEC_STOP_LIMIT: Duration = Duration::from_secs(5);
const WARM_AGENT_PERSISTENT_BRIDGE_CANCEL_PREFIX: &str = "__HSK_WARM_BRIDGE_CANCEL__ ";

/// Optional Cloud Hypervisor virtio-balloon device configuration.
///
/// The device is disabled by default (`size_mib == None`) to keep the proven
/// VM boot shape unchanged. Operators can enable it with
/// `HANDSHAKE_CH_BALLOON_SIZE_MIB`; the generated CH argv uses the documented
/// `--balloon size=<n>M,deflate_on_oom=on|off,free_page_reporting=on|off`
/// form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudHypervisorBalloonConfig {
    size_mib: Option<u32>,
    deflate_on_oom: bool,
    free_page_reporting: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudHypervisorWarmAgentStatus {
    pub adapter_id: AdapterId,
    pub snapshot_supported: bool,
    pub persistent_exec_supported: bool,
    pub warm_agent_supported: bool,
    pub live_token_stream_supported: bool,
    pub required_transport: String,
    pub unavailable_reason: Option<String>,
}

impl CloudHypervisorWarmAgentStatus {
    fn unsupported() -> Self {
        Self::unsupported_with_reason(CLOUD_HYPERVISOR_WARM_AGENT_UNAVAILABLE_REASON.to_string())
    }

    fn unsupported_with_reason(reason: String) -> Self {
        Self {
            adapter_id: AdapterId::new(CLOUD_HYPERVISOR_ADAPTER_ID),
            snapshot_supported: true,
            persistent_exec_supported: true,
            warm_agent_supported: false,
            live_token_stream_supported: false,
            required_transport: CLOUD_HYPERVISOR_WARM_AGENT_REQUIRED_TRANSPORT.to_string(),
            unavailable_reason: Some(reason),
        }
    }

    fn supported() -> Self {
        Self {
            adapter_id: AdapterId::new(CLOUD_HYPERVISOR_ADAPTER_ID),
            snapshot_supported: true,
            persistent_exec_supported: true,
            warm_agent_supported: true,
            live_token_stream_supported: true,
            required_transport: CLOUD_HYPERVISOR_WARM_AGENT_REQUIRED_TRANSPORT.to_string(),
            unavailable_reason: None,
        }
    }
}

impl CloudHypervisorBalloonConfig {
    pub fn disabled() -> Self {
        Self {
            size_mib: None,
            deflate_on_oom: DEFAULT_BALLOON_DEFLATE_ON_OOM,
            free_page_reporting: DEFAULT_BALLOON_FREE_PAGE_REPORTING,
        }
    }

    pub fn new(size_mib: u32, deflate_on_oom: bool, free_page_reporting: bool) -> Self {
        Self {
            size_mib: if size_mib == 0 { None } else { Some(size_mib) },
            deflate_on_oom,
            free_page_reporting,
        }
    }

    pub fn size_mib(&self) -> Option<u32> {
        self.size_mib
    }

    pub fn deflate_on_oom(&self) -> bool {
        self.deflate_on_oom
    }

    pub fn free_page_reporting(&self) -> bool {
        self.free_page_reporting
    }
}

/// Configuration for [`CloudHypervisorAdapter`].
///
/// Most paths are WSL-side (Linux) paths because the VM artifacts live inside
/// the WSL2 filesystem. `warm_agent_host_path` is the host-side packaged Linux
/// ELF artifact path that production binds into the guest, and it must validate
/// before this adapter advertises warm-agent support. Each field defaults to
/// the proven host value and is overridable via the matching `HANDSHAKE_CH_*`
/// environment variable:
///
/// | field            | env var                       |
/// |------------------|-------------------------------|
/// | root of all default paths | `HANDSHAKE_SANDBOX_ROOT` |
/// | `distro`         | `HANDSHAKE_CH_DISTRO`         |
/// | `ch_bin`         | `HANDSHAKE_CH_BIN`            |
/// | `kernel`         | `HANDSHAKE_CH_KERNEL`         |
/// | `initramfs`      | `HANDSHAKE_CH_INITRAMFS`      |
/// | `work_dir`       | `HANDSHAKE_CH_WORK_DIR`       |
/// | `memory_mib`     | `HANDSHAKE_CH_MEMORY_MIB`     |
/// | `committed_memory_budget_mib` | `HANDSHAKE_CH_COMMITTED_MEMORY_BUDGET_MIB` |
/// | `vcpus`          | `HANDSHAKE_CH_VCPUS`          |
/// | `command_timeout_ms` | `HANDSHAKE_CH_TIMEOUT_MS` |
/// | `probe_timeout_ms` | `HANDSHAKE_CH_PROBE_TIMEOUT_MS` |
/// | `balloon.size_mib` | `HANDSHAKE_CH_BALLOON_SIZE_MIB` |
/// | `balloon.deflate_on_oom` | `HANDSHAKE_CH_BALLOON_DEFLATE_ON_OOM` |
/// | `balloon.free_page_reporting` | `HANDSHAKE_CH_BALLOON_FREE_PAGE_REPORTING` |
/// | `warm_agent_host_path` | `HANDSHAKE_CH_WARM_AGENT_HOST_PATH` |
///
/// The host-side `wsl.exe` launcher resolves via `PATH` (`HANDSHAKE_CH_WSL_EXE`
/// overrides it) so the Windows side stays portable too.
#[derive(Debug, Clone)]
pub struct CloudHypervisorConfig {
    distro: String,
    wsl_exe: PathBuf,
    ch_bin: String,
    ch_remote_bin: String,
    kernel: String,
    initramfs: String,
    busybox: String,
    work_dir: String,
    memory_mib: u32,
    committed_memory_budget_mib: Option<u32>,
    committed_memory_budget_config_error: Option<String>,
    vcpus: u32,
    command_timeout_ms: u64,
    probe_timeout_ms: u64,
    balloon: CloudHypervisorBalloonConfig,
    warm_agent_host_path: Option<PathBuf>,
}

impl CloudHypervisorConfig {
    pub fn distro(&self) -> &str {
        &self.distro
    }

    pub fn wsl_exe(&self) -> &Path {
        &self.wsl_exe
    }

    pub fn ch_bin(&self) -> &str {
        &self.ch_bin
    }

    pub fn ch_remote_bin(&self) -> &str {
        &self.ch_remote_bin
    }

    pub fn kernel(&self) -> &str {
        &self.kernel
    }

    pub fn initramfs(&self) -> &str {
        &self.initramfs
    }

    pub fn busybox(&self) -> &str {
        &self.busybox
    }

    pub fn work_dir(&self) -> &str {
        &self.work_dir
    }

    pub fn memory_mib(&self) -> u32 {
        self.memory_mib
    }

    pub fn committed_memory_budget_mib(&self) -> Option<u32> {
        self.committed_memory_budget_mib
    }

    pub fn vcpus(&self) -> u32 {
        self.vcpus
    }

    pub fn command_timeout_ms(&self) -> u64 {
        self.command_timeout_ms
    }

    pub fn probe_timeout_ms(&self) -> u64 {
        self.probe_timeout_ms
    }

    /// VM boot and a cold WSL availability probe are lifecycle commands, not
    /// quick file/log probes. Reuse the existing operator-configurable command
    /// budget so a loaded host does not fail at unrelated fixed 15s/30s gates.
    fn boot_timeout_ms(&self) -> u64 {
        self.command_timeout_ms.max(self.probe_timeout_ms)
    }

    fn sandbox_paths_mut(&mut self) -> [&mut String; 5] {
        [
            &mut self.ch_bin,
            &mut self.ch_remote_bin,
            &mut self.kernel,
            &mut self.initramfs,
            &mut self.work_dir,
        ]
    }

    fn has_unresolved_sandbox_root(&self) -> bool {
        [
            &self.ch_bin,
            &self.ch_remote_bin,
            &self.kernel,
            &self.initramfs,
            &self.work_dir,
        ]
        .into_iter()
        .any(|path| below_unresolved_sandbox_root(path).is_some())
    }

    fn with_sandbox_root(mut self, root: &str) -> Self {
        for path in self.sandbox_paths_mut() {
            if let Some(rest) = below_unresolved_sandbox_root(path) {
                *path = format!("{root}{rest}");
            }
        }
        self
    }

    pub fn balloon(&self) -> &CloudHypervisorBalloonConfig {
        &self.balloon
    }

    pub fn warm_agent_host_path(&self) -> Option<&Path> {
        self.warm_agent_host_path.as_deref()
    }

    pub fn warm_agent_configured(&self) -> bool {
        self.warm_agent_host_path
            .as_deref()
            .is_some_and(|path| self.validate_warm_agent_package(path).is_ok())
    }

    fn warm_agent_config_error(&self) -> Option<String> {
        self.warm_agent_host_path
            .as_deref()
            .and_then(|path| self.validate_warm_agent_package(path).err())
            .map(|error| error.to_string())
    }

    fn validate_warm_agent_package(
        &self,
        path: &Path,
    ) -> Result<WarmAgentGuestPackageManifest, WarmAgentPackageError> {
        validate_warm_agent_package_candidate_with_runtime_probe(path, &self.distro, &self.wsl_exe)
    }

    pub fn with_command_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.command_timeout_ms = timeout_ms;
        self
    }

    pub fn with_probe_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.probe_timeout_ms = timeout_ms.max(1);
        self
    }

    pub fn with_warm_agent_host_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.warm_agent_host_path = Some(path.into());
        self
    }

}

impl Default for CloudHypervisorConfig {
    fn default() -> Self {
        let (committed_memory_budget_mib, committed_memory_budget_config_error) =
            env_u32_opt_strict("HANDSHAKE_CH_COMMITTED_MEMORY_BUDGET_MIB");
        Self {
            distro: env_string("HANDSHAKE_CH_DISTRO", DEFAULT_DISTRO),
            wsl_exe: std::env::var("HANDSHAKE_CH_WSL_EXE")
                .map(PathBuf::from)
                .unwrap_or_else(|_| default_wsl_exe()),
            ch_bin: env_string("HANDSHAKE_CH_BIN", &default_ch_bin()),
            ch_remote_bin: env_string("HANDSHAKE_CH_REMOTE_BIN", &default_ch_remote_bin()),
            kernel: env_string("HANDSHAKE_CH_KERNEL", &default_kernel()),
            initramfs: env_string("HANDSHAKE_CH_INITRAMFS", &default_initramfs()),
            busybox: env_string("HANDSHAKE_CH_BUSYBOX", DEFAULT_BUSYBOX),
            work_dir: env_string("HANDSHAKE_CH_WORK_DIR", &default_work_dir()),
            memory_mib: env_u32("HANDSHAKE_CH_MEMORY_MIB", DEFAULT_MEMORY_MIB),
            committed_memory_budget_mib,
            committed_memory_budget_config_error,
            vcpus: env_u32("HANDSHAKE_CH_VCPUS", DEFAULT_VCPUS),
            command_timeout_ms: env_u64("HANDSHAKE_CH_TIMEOUT_MS", DEFAULT_COMMAND_TIMEOUT_MS),
            probe_timeout_ms: env_u64("HANDSHAKE_CH_PROBE_TIMEOUT_MS", DEFAULT_PROBE_TIMEOUT_MS),
            balloon: CloudHypervisorBalloonConfig::new(
                env_u32("HANDSHAKE_CH_BALLOON_SIZE_MIB", DEFAULT_BALLOON_SIZE_MIB),
                env_bool(
                    "HANDSHAKE_CH_BALLOON_DEFLATE_ON_OOM",
                    DEFAULT_BALLOON_DEFLATE_ON_OOM,
                ),
                env_bool(
                    "HANDSHAKE_CH_BALLOON_FREE_PAGE_REPORTING",
                    DEFAULT_BALLOON_FREE_PAGE_REPORTING,
                ),
            ),
            warm_agent_host_path: env_path_opt(CLOUD_HYPERVISOR_WARM_AGENT_HOST_PATH_ENV),
        }
    }
}

/// The rest of `path` below a sandbox root that has not been found yet.
fn below_unresolved_sandbox_root(path: &str) -> Option<&str> {
    path.strip_prefix(UNRESOLVED_SANDBOX_ROOT)
        .filter(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn env_string(key: &str, default: &str) -> String {
    std::env::var(key)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn env_u32(key: &str, default: u32) -> u32 {
    std::env::var(key)
        .ok()
        .and_then(|value| value.trim().parse::<u32>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(default)
}

fn env_u32_opt_strict(key: &str) -> (Option<u32>, Option<String>) {
    let value = match std::env::var(key) {
        Ok(value) => value,
        Err(std::env::VarError::NotPresent) => return (None, None),
        Err(error) => {
            return (
                None,
                Some(format!("{key} is present but cannot be read: {error}")),
            );
        }
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return (None, Some(format!("{key} is present but empty")));
    }
    match trimmed.parse::<u32>() {
        Ok(value) if value > 0 => (Some(value), None),
        Ok(_) => (
            None,
            Some(format!(
                "{key} must be greater than zero MiB, got `{trimmed}`"
            )),
        ),
        Err(error) => (
            None,
            Some(format!(
                "{key} must be a positive MiB integer, got `{trimmed}`: {error}"
            )),
        ),
    }
}

fn env_u64(key: &str, default: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(default)
}

fn env_path_opt(key: &str) -> Option<PathBuf> {
    std::env::var_os(key).and_then(|value| {
        let path = PathBuf::from(value);
        if path.as_os_str().is_empty() {
            None
        } else {
            Some(path)
        }
    })
}

fn env_bool(key: &str, default: bool) -> bool {
    match std::env::var(key) {
        Ok(value) => match value.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => default,
        },
        Err(_) => default,
    }
}

/// One recorded host->guest directory bind for a handle. Binds are baked into
/// the per-exec initramfs at boot time (there is no virtio-fs/virtio-pci in the
/// guest kernel), and `ReadWrite` binds are written back via the serial-tar
/// channel after the guest powers off.
#[derive(Debug, Clone)]
struct BindRecord {
    /// Windows (or already-WSL) host path whose contents are baked in.
    host_path: PathBuf,
    /// Absolute guest mount point (e.g. `/work`).
    guest_path: PathBuf,
    /// Guest-relative path (e.g. `work`) used for `tar -C / $rel` write-back.
    guest_rel: String,
    mode: BindMode,
}

/// WSL-side paths and scratch roots that identify one live persistent VM. The
/// CH child process itself is held separately (see [`PersistentChildren`])
/// because [`Child`] is neither `Clone` nor `Debug`.
#[derive(Debug, Clone)]
struct PersistentVm {
    /// Absolute WSL path of the CH API socket driving this VM (pause/snapshot).
    api_socket: String,
    /// Absolute WSL Unix socket connected to the guest serial device. The
    /// persistent initramfs uses `/dev/ttyS0` as a command-agent channel.
    agent_socket: String,
    /// Absolute WSL path of the current handle's optional console observation
    /// log. The field name is kept for compatibility with `read_handle_serial`,
    /// but persistent state proofs use the guest RAM tick read through the serial
    /// command agent. Restored handles get their own restore-owned log when
    /// `restore()` rewrites the copied CH snapshot config.
    serial_log: String,
    /// Per-VM scratch root inside WSL holding the idle initramfs build tree +
    /// cpio; removed on `kill` for atomic cleanup.
    vm_root: String,
    /// Guest path of the resident warm-agent binary when this VM was booted or
    /// restored as a warm-model VM. `None` means the serial socket is only the
    /// generic busybox command channel.
    warm_agent_guest_path: Option<String>,
}

/// Per-handle bookkeeping. The ephemeral-microVM model (default) boots a
/// brand-new VM per `exec`, so it only needs the last status, a kill flag, and
/// the declared binds to bake into the next exec's initramfs. A persistent
/// handle additionally carries its live-VM identity in [`PersistentVm`].
#[derive(Debug)]
struct HandleState {
    status: ProcessStatus,
    exit_code: Option<i32>,
    killed: bool,
    binds: Vec<BindRecord>,
    resource_limits: ResourceLimits,
    /// `Some` for a persistent handle (snapshot/restore model); `None` for the
    /// ephemeral default model.
    persistent: Option<PersistentVm>,
    /// Idle auto-kill (§3.5.7 #6) configuration for a persistent handle: when
    /// `Some`, the idle reaper terminates the VM once `last_active` is older than
    /// this many ms. `None` disables auto-reap.
    idle_timeout_ms: Option<u64>,
    /// Last time this handle saw activity (spawn or snapshot); drives idle reaping.
    last_active: Instant,
    /// MT (snapshot-clone uniqueness): for a handle produced by `restore()`, the
    /// source `SnapshotRef.snapshot_dir` it was restored FROM. `None` for spawned
    /// (non-restored) handles. Used to enforce clone-safety: a single snapshot
    /// must not be resumed into two concurrently-LIVE VMs, because Cloud
    /// Hypervisor resume preserves the guest's in-memory identity (system UUID,
    /// entropy pool, any baked-in secrets) — there is no VMGenID device to
    /// reseed a resumed guest, so two live restores of one snapshot would
    /// silently share identity/secrets/RNG (the Firecracker random-for-clones
    /// caveat). The original host-side isolation (separate scratch/console/socket)
    /// does NOT cover guest-internal identity.
    restored_from: Option<String>,
    /// Adapter-local committed-memory reservation retained while a persistent
    /// VM is live. Ephemeral per-exec VMs keep theirs in `exec_vms`.
    committed_memory_mib: u32,
    /// Ephemeral model: the root of every exec whose VM is not proven to have
    /// ended, with the memory committed to it.
    exec_vms: HashMap<String, u32>,
    /// Ephemeral model: the roots of the execs whose future still lives.
    running_execs: HashSet<String>,
    /// Tells those execs to give up their VM.
    stop_execs: watch::Sender<bool>,
}

impl HandleState {
    /// The status of a handle when none of its exec VMs is found.
    fn without_exec_vm(&self) -> ProcessStatus {
        match &self.status {
            // The VM of this exec only starts, or its end is not reported yet.
            _ if !self.running_execs.is_empty() => ProcessStatus::Running,
            ProcessStatus::Killed { .. } => self.status.clone(),
            _ if self.killed => ProcessStatus::Ended,
            status => status.clone(),
        }
    }
}

/// Registers one exec for as long as its future lives.
struct RunningExec {
    handles: Arc<Mutex<HashMap<Uuid, HandleState>>>,
    handle_id: Uuid,
    exec_root: String,
}

impl Drop for RunningExec {
    fn drop(&mut self) {
        let mut handles = self
            .handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(state) = handles.get_mut(&self.handle_id) {
            state.running_execs.remove(&self.exec_root);
        }
    }
}

impl Default for HandleState {
    fn default() -> Self {
        Self {
            // Handles start out as "running" (no exec has completed yet); the
            // ephemeral model flips this to Exited after a finished exec.
            status: ProcessStatus::Running,
            exit_code: None,
            killed: false,
            binds: Vec::new(),
            resource_limits: ResourceLimits::default(),
            persistent: None,
            idle_timeout_ms: None,
            last_active: Instant::now(),
            restored_from: None,
            committed_memory_mib: 0,
            exec_vms: HashMap::new(),
            running_execs: HashSet::new(),
            stop_execs: watch::channel(false).0,
        }
    }
}

/// Live CH child processes for persistent handles, keyed by handle id. Kept out
/// of [`HandleState`] (and thus out of `Debug`) because [`Child`] is not
/// `Clone`/`Debug`. `kill_on_drop(true)` means dropping the [`Child`] also
/// terminates the CH process, so removing an entry here tears down the VM.
type PersistentChildren = Arc<tokio::sync::Mutex<HashMap<Uuid, Child>>>;
type PendingVmRoots = Arc<Mutex<HashSet<String>>>;
type PendingSnapshotDirs = Arc<Mutex<HashMap<Uuid, HashSet<String>>>>;

type PersistentExecLocks = Arc<Mutex<HashMap<Uuid, Arc<tokio::sync::Mutex<()>>>>>;
type WarmAgentBridgeSlot = Arc<tokio::sync::Mutex<PersistentWarmSerialBridgeSlot>>;
type WarmAgentBridges = Arc<Mutex<HashMap<Uuid, WarmAgentBridgeSlot>>>;

#[derive(Default)]
struct PersistentWarmSerialBridgeSlot {
    bridge: Option<PersistentWarmSerialBridge>,
    closing: bool,
}

#[derive(Debug, Default)]
struct CommittedMemoryState {
    used_mib: u64,
}

type CommittedMemoryRegistry = Mutex<HashMap<String, CommittedMemoryState>>;

static COMMITTED_MEMORY_REGISTRY: OnceLock<CommittedMemoryRegistry> = OnceLock::new();

#[derive(Clone)]
pub struct CloudHypervisorAdapter {
    config: CloudHypervisorConfig,
    /// Per-backend-boot identity persisted into every VM scratch root. A PID
    /// alone is unsafe because the OS may reuse it after a backend restart.
    owner_token: String,
    handles: Arc<Mutex<HashMap<Uuid, HandleState>>>,
    /// Live CH child processes for persistent handles. Skipped in `Debug`.
    persistent_children: PersistentChildren,
    /// Scratch roots being built/booted before their handle becomes live.
    pending_vm_roots: PendingVmRoots,
    /// Snapshot directories that have crossed their filesystem side-effect
    /// boundary but have not yet returned a durable SnapshotRef. Ownership is
    /// exact per persistent handle so cancellation/kill can reclaim only the
    /// directories created by that handle's in-flight snapshot operation.
    pending_snapshot_dirs: PendingSnapshotDirs,
    /// One in-flight serial command per persistent VM handle. Different VMs may
    /// execute independently, but one CH serial socket is a single command stream.
    persistent_exec_locks: PersistentExecLocks,
    /// One persistent host-side warm-agent bridge per VM handle.
    warm_agent_bridges: WarmAgentBridges,
}

impl std::fmt::Debug for CloudHypervisorAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CloudHypervisorAdapter")
            .field("config", &self.config)
            .field("handles", &self.handles)
            .field("persistent_children", &"<registry>")
            .field("persistent_exec_locks", &"<registry>")
            .field("warm_agent_bridges", &"<registry>")
            .finish()
    }
}

#[derive(Debug)]
struct CommittedMemoryReservation {
    adapter: CloudHypervisorAdapter,
    memory_mib: u32,
    armed: bool,
}

impl CommittedMemoryReservation {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CommittedMemoryReservation {
    fn drop(&mut self) {
        if self.armed {
            self.adapter.release_committed_memory_mib(self.memory_mib);
        }
    }
}

/// Cancellation rollback for persistent spawn/restore setup (WP-1 98efa4d0
/// sandbox/cloud_hypervisor/adapter.rs:851-963). This guard is armed before the
/// first scratch-root operation and disarmed only after both the handle and
/// retained child are registered. Dropping an in-flight future therefore cannot
/// strand a live-looking handle or its VM root while waiting for the async child
/// registry: the drop removes the handle entry, kills and reaps the retained
/// child, then proves CH process absence for the root and removes it.
struct PersistentRegistrationRollback {
    adapter: CloudHypervisorAdapter,
    handle_id: Uuid,
    vm_root: String,
    child: Option<Child>,
    armed: bool,
}

impl PersistentRegistrationRollback {
    fn new(
        adapter: CloudHypervisorAdapter,
        handle_id: Uuid,
        vm_root: String,
    ) -> Result<Self, SandboxAdapterError> {
        adapter
            .pending_vm_roots
            .lock()
            .map_err(|error| spawn_failed(format!("pending VM root registry poisoned: {error}")))?
            .insert(vm_root.clone());
        Ok(Self {
            adapter,
            handle_id,
            vm_root,
            child: None,
            armed: true,
        })
    }

    fn retain_child(&mut self, child: Child) {
        debug_assert!(self.child.is_none());
        self.child = Some(child);
    }

    fn child_mut(&mut self) -> Option<&mut Child> {
        self.child.as_mut()
    }

    fn take_child(&mut self) -> Option<Child> {
        self.child.take()
    }

    fn disarm(&mut self) {
        if let Ok(mut roots) = self.adapter.pending_vm_roots.lock() {
            roots.remove(&self.vm_root);
        }
        self.armed = false;
    }
}

impl Drop for PersistentRegistrationRollback {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }

        // The committed-memory reservation remains armed until registration
        // succeeds, so remove the state without releasing its mirrored value;
        // CommittedMemoryReservation performs the single authoritative release.
        if let Ok(mut handles) = self.adapter.handles.lock() {
            handles.remove(&self.handle_id);
        }

        // Drop cannot await. Move the retained child into a small independent
        // runtime: explicitly kill and reap it before removing the root. This
        // preserves teardown ordering even when the original Tokio task was
        // cancelled exactly at the child-registry mutex await. The root stays in
        // `pending_vm_roots` until the cleanup has run, so a concurrent orphan
        // sweep never treats it as foreign while the rollback still owns it.
        let config = self.adapter.config.clone();
        let pending_roots = self.adapter.pending_vm_roots.clone();
        let vm_root = self.vm_root.clone();
        let child = self.child.take();
        let _ = std::thread::Builder::new()
            .name("hsk-ch-registration-rollback".to_string())
            .spawn(move || {
                if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    let root = vm_root.clone();
                    let cleaned = runtime.block_on(async move {
                        if let Some(mut child) = child {
                            let _ = child.start_kill();
                            match tokio::time::timeout(Duration::from_secs(5), child.wait()).await {
                                Ok(Ok(_)) => {}
                                Ok(Err(_)) | Err(_) => return false,
                            }
                        }
                        reclaim_cancelled_vm_root_bounded(&config, &root).await
                    });
                    if let Ok(mut roots) = pending_roots.lock() {
                        roots.remove(&vm_root);
                    }
                    let _ = cleaned;
                }
            });
    }
}

/// Cancellation/error rollback for one in-flight Cloud Hypervisor snapshot
/// (WP-1 98efa4d0 sandbox/cloud_hypervisor/adapter.rs:965-1095).
///
/// The guard registers the exact snapshot directory before the first async
/// filesystem command. Once pause may have reached Cloud Hypervisor it also
/// records that the source may require resume. Dropping the surrounding future
/// launches bounded cleanup on an independent current-thread runtime, so a
/// coordinator timeout cannot strand a paused VM or an untracked `snap-*` dir.
/// When the resume cannot be proven the exact directory ownership is retained,
/// so a later kill of the same handle drains it.
struct SnapshotRollback {
    adapter: CloudHypervisorAdapter,
    handle_id: Uuid,
    api_socket: String,
    snapshot_dir: String,
    resume_required: bool,
    armed: bool,
}

impl SnapshotRollback {
    fn new(
        adapter: CloudHypervisorAdapter,
        handle_id: Uuid,
        api_socket: String,
        snapshot_dir: String,
    ) -> Result<Self, SandboxAdapterError> {
        adapter
            .pending_snapshot_dirs
            .lock()
            .map_err(|error| {
                snapshot_failed(format!(
                    "pending snapshot directory registry poisoned: {error}"
                ))
            })?
            .entry(handle_id)
            .or_default()
            .insert(snapshot_dir.clone());
        Ok(Self {
            adapter,
            handle_id,
            api_socket,
            snapshot_dir,
            resume_required: false,
            armed: true,
        })
    }

    /// Mark before issuing `ch-remote pause`: a timeout/error can lose the
    /// command result after Cloud Hypervisor already accepted the pause.
    fn mark_resume_required(&mut self) {
        self.resume_required = true;
    }

    fn mark_resumed(&mut self) {
        self.resume_required = false;
    }

    fn disarm(&mut self) {
        self.adapter
            .release_pending_snapshot_ownership(self.handle_id, &self.snapshot_dir);
        self.armed = false;
    }
}

impl Drop for SnapshotRollback {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }

        let adapter = self.adapter.clone();
        let config = adapter.config.clone();
        let handle_id = self.handle_id;
        let api_socket = self.api_socket.clone();
        let snapshot_dir = self.snapshot_dir.clone();
        let resume_required = self.resume_required;
        let cleanup_dir = snapshot_dir.clone();

        // A failed thread spawn cannot run async cleanup. Keep the exact
        // pending-snapshot ownership and directory intact so a later exact
        // handle kill can drain it; never pretend the paused boundary was
        // recovered.
        let _ = std::thread::Builder::new()
            .name("hsk-ch-snapshot-rollback".to_string())
            .spawn(move || {
                if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    let cleaned = runtime.block_on(async move {
                        if resume_required {
                            let resumed = resume_source_vm(&config, &api_socket).await;
                            if !resumed {
                                return false;
                            }
                        }
                        remove_wsl_path(&config, &cleanup_dir).await
                    });
                    if cleaned {
                        adapter.release_pending_snapshot_ownership(handle_id, &snapshot_dir);
                    }
                }
            });
    }
}

impl CloudHypervisorAdapter {
    /// REAL availability probe. Verifies, in order:
    /// 1. `wsl.exe` resolves and the configured distro is registered.
    /// 2. the Cloud Hypervisor binary, kernel and initramfs all exist in WSL.
    /// 3. `/dev/kvm` is present and readable+writable to the WSL user; after a
    ///    cold WSL start it is awaited up to the boot timeout.
    ///
    /// Any failure returns [`SandboxAdapterError::AdapterUnavailable`] so the
    /// bootstrap registry gracefully skips this adapter on non-WSL / non-KVM
    /// hosts instead of failing the whole sandbox bring-up.
    pub async fn try_new(config: CloudHypervisorConfig) -> Result<Self, SandboxAdapterError> {
        let config = if config.has_unresolved_sandbox_root() {
            require_absolute_ch_bin(config.ch_bin())?;
            verify_distro(&config).await?;
            let output = run_wsl_sh(
                &config,
                &find_sandbox_root_script(),
                config.boot_timeout_ms(),
            )
            .await
            .map_err(|error| unavailable(format!("sandbox root probe failed: {error}")))?;
            let holds_ch_bin = below_unresolved_sandbox_root(config.ch_bin()).is_some();
            let root = sandbox_root_from_probe(&output, holds_ch_bin)?;
            config.with_sandbox_root(&root)
        } else {
            config
        };
        verify_available(&config).await?;
        Ok(Self {
            config,
            owner_token: Uuid::now_v7().to_string(),
            handles: Arc::new(Mutex::new(HashMap::new())),
            persistent_children: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            pending_vm_roots: Arc::new(Mutex::new(HashSet::new())),
            pending_snapshot_dirs: Arc::new(Mutex::new(HashMap::new())),
            persistent_exec_locks: Arc::new(Mutex::new(HashMap::new())),
            warm_agent_bridges: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub fn config(&self) -> &CloudHypervisorConfig {
        &self.config
    }

    /// Read the current persistent-handle optional console observation log. The
    /// method name is retained from the file-backed serial era; persistent VMs
    /// now use serial as the command channel, and state-preservation tests read
    /// `/tmp/hsk-tick` through that channel. Returns `None` for an ephemeral
    /// handle, a stale handle, or when the log cannot be read.
    pub async fn read_handle_serial(&self, handle: &ProcessHandle) -> Option<String> {
        let serial_log = self
            .handles
            .lock()
            .ok()
            .and_then(|map| {
                map.get(&handle.id)
                    .and_then(|state| state.persistent.as_ref().map(|vm| vm.serial_log.clone()))
            })
            .filter(|path| !path.is_empty())?;
        read_serial_log(&self.config, &serial_log)
            .await
            .map(|bytes| String::from_utf8_lossy(&bytes).to_string())
    }

    /// WSL-side observation-log path for this persistent handle's current VM.
    /// Restored handles expose their own restore-owned log rather than appending
    /// to the source VM's log. Returns `None` for ephemeral or stale handles.
    pub fn handle_serial_log_path(&self, handle: &ProcessHandle) -> Option<String> {
        self.handles.lock().ok().and_then(|map| {
            map.get(&handle.id)
                .and_then(|state| state.persistent.as_ref().map(|vm| vm.serial_log.clone()))
                .filter(|path| !path.is_empty())
        })
    }

    pub fn warm_agent_status(&self) -> CloudHypervisorWarmAgentStatus {
        if self.config.warm_agent_configured() {
            CloudHypervisorWarmAgentStatus::supported()
        } else if let Some(error) = self.config.warm_agent_config_error() {
            CloudHypervisorWarmAgentStatus::unsupported_with_reason(format!(
                "{CLOUD_HYPERVISOR_WARM_AGENT_UNAVAILABLE_REASON}; configured warm-agent host path is not a complete warm-agent package: {error}"
            ))
        } else {
            CloudHypervisorWarmAgentStatus::unsupported()
        }
    }

    /// Enumerate the live persistent (snapshot-capable) handle ids this adapter
    /// is currently tracking in-process (Master Spec v02.187 §3.5.7 #8 —
    /// discovery for reclaim). Killed and ephemeral handles are excluded.
    pub fn live_persistent_handle_ids(&self) -> Vec<Uuid> {
        self.handles
            .lock()
            .map(|map| {
                map.iter()
                    .filter(|(_, state)| state.persistent.is_some() && !state.killed)
                    .map(|(id, _)| *id)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// WSL scratch roots of the persistent VMs this adapter currently owns
    /// in-process — used to distinguish live VMs from on-disk orphans.
    fn live_vm_roots(&self) -> Result<Vec<String>, SandboxAdapterError> {
        let mut roots: Vec<String> = self
            .handles
            .lock()
            .map_err(|error| unavailable(format!("handle registry poisoned: {error}")))?
            .values()
            .filter(|state| !state.killed)
            .filter_map(|state| state.persistent.as_ref().map(|vm| vm.vm_root.clone()))
            .filter(|root| !root.is_empty())
            .collect();
        // In-flight spawn/restore roots (and roots whose cancellation
        // rollback is still running) are owned by this adapter as well.
        roots.extend(
            self.pending_vm_roots
                .lock()
                .map_err(|error| {
                    unavailable(format!("pending VM root registry poisoned: {error}"))
                })?
                .iter()
                .cloned(),
        );
        Ok(roots)
    }

    /// Discover persistent/restore/ephemeral-exec VM scratch roots left on disk that this
    /// adapter does NOT own in-process — orphans from a crashed or restarted
    /// prior run (Master Spec v02.187 §3.5.7 #8/#9 — no leaked VMs across
    /// restart). A root of a live owner, or one a hypervisor still runs on, is
    /// never an orphan. Returns absolute WSL dir paths.
    pub async fn discover_orphan_vm_dirs(&self) -> Result<Vec<String>, SandboxAdapterError> {
        orphan_vm_dirs_from_probe(
            &self.probe_vm_roots().await?,
            &self.config.work_dir,
            &self.live_vm_roots()?,
            VmRootOwner::this_process(),
            vm_root_owner_is_alive,
        )
    }

    async fn probe_vm_roots(&self) -> Result<Bytes, SandboxAdapterError> {
        let listing = run_wsl_sh(
            &self.config,
            &discover_orphan_vm_dirs_script(&self.config.work_dir, &self.owner_token),
            PROBE_TIMEOUT_MS,
        )
        .await?;
        if listing.exit_code != 0 {
            return Err(spawn_failed(format!(
                "cloud-hypervisor orphan discovery failed (exit {}): {}",
                listing.exit_code,
                listing.stderr_text()
            )));
        }
        Ok(listing.stdout)
    }

    async fn sweep_vm_roots(&self) -> Result<VmRootSweep, SandboxAdapterError> {
        let sweep = classify_vm_roots_from_probe(
            &self.probe_vm_roots().await?,
            &self.config.work_dir,
            &self.live_vm_roots()?,
            VmRootOwner::this_process(),
            vm_root_owner_is_alive,
        )?;
        for (root, reason) in &sweep.undecided {
            tracing::warn!(vm_root = %root, reason = %reason, "VM root left alone");
        }
        for root in &sweep.unidentified {
            tracing::warn!(vm_root = %root, "VM without a known owner runs or may run; left alone");
        }
        Ok(sweep)
    }

    /// Reclaim orphaned persistent/restore VM roots left on disk by a prior run:
    /// prove that no Cloud Hypervisor process runs on the orphan's scratch root,
    /// then remove the scratch dir. Returns the number of orphan roots cleaned.
    /// Safe to call at adapter bring-up for crash recovery (it never touches a
    /// VM this adapter currently owns). Master Spec §3.5.7 #9.
    pub async fn reclaim_orphan_vm_dirs(&self) -> Result<usize, SandboxAdapterError> {
        let orphans = self.sweep_vm_roots().await?.orphans;
        let (reclaimed, failures) = self.reclaim_vm_roots(&orphans).await;
        if !failures.is_empty() {
            return Err(spawn_failed(failures.join("; ")));
        }
        Ok(reclaimed)
    }

    /// Reclaim every root of a sweep; one that cannot be reclaimed does not
    /// keep the others. Returns the number reclaimed and one error for each
    /// root that was not.
    async fn reclaim_vm_roots(&self, roots: &[(String, VmRootMarker)]) -> (usize, Vec<String>) {
        let mut reclaimed = 0;
        let mut failures = Vec::new();
        for (root, marker) in roots {
            match self
                .reclaim_detached_vm_root(root, Signal::Kill, Some(marker))
                .await
            {
                Ok(_) => reclaimed += 1,
                Err(error) => failures.push(format!("VM root `{root}` was not reclaimed: {error}")),
            }
        }
        (reclaimed, failures)
    }

    /// Release a restore reservation/handle from the registry (snapshot-clone
    /// safety: a failed restore must not leave its snapshot marked live forever).
    /// Best-effort under the std lock — a poisoned lock cannot block teardown.
    fn release_restore_reservation(&self, handle_id: Uuid) {
        let released_mib = self.handles.lock().ok().and_then(|mut map| {
            map.remove(&handle_id)
                .map(|state| state.committed_memory_mib)
        });
        if let Some(mib) = released_mib.filter(|mib| *mib > 0) {
            self.release_committed_memory_mib(mib);
        }
    }

    fn release_pending_snapshot_ownership(&self, handle_id: Uuid, snapshot_dir: &str) {
        if let Ok(mut pending) = self.pending_snapshot_dirs.lock() {
            if let Some(dirs) = pending.get_mut(&handle_id) {
                dirs.remove(snapshot_dir);
                if dirs.is_empty() {
                    pending.remove(&handle_id);
                }
            }
        }
    }

    /// Remove every snapshot directory still owned by an in-flight (cancelled
    /// or resume-unproven) snapshot of this exact handle (WP-1 98efa4d0
    /// sandbox/cloud_hypervisor/adapter.rs:1309-1351).
    async fn drain_pending_snapshot_dirs(
        &self,
        handle_id: Uuid,
    ) -> Result<(), SandboxAdapterError> {
        let dirs = self
            .pending_snapshot_dirs
            .lock()
            .map_err(|error| {
                snapshot_failed(format!(
                    "pending snapshot directory registry poisoned: {error}"
                ))
            })?
            .get(&handle_id)
            .cloned()
            .unwrap_or_default();
        for snapshot_dir in dirs {
            let removed = remove_wsl_path(&self.config, &snapshot_dir).await;
            if !removed {
                return Err(snapshot_failed(format!(
                    "failed to drain in-flight snapshot dir `{snapshot_dir}` for handle {handle_id}"
                )));
            }
            self.release_pending_snapshot_ownership(handle_id, &snapshot_dir);
        }
        Ok(())
    }

    /// Park the retained child and disarm both rollback guards (WP-1 98efa4d0
    /// sandbox/cloud_hypervisor/adapter.rs:1534-1551).
    async fn commit_persistent_registration(
        &self,
        handle_id: Uuid,
        memory_reservation: &mut CommittedMemoryReservation,
        registration_rollback: &mut PersistentRegistrationRollback,
    ) {
        let mut children = self.persistent_children.lock().await;
        let child = registration_rollback
            .take_child()
            .expect("persistent registration owns its spawned child before commit");
        children.insert(handle_id, child);
        // No await is permitted between child registration and disarming both
        // rollback guards: task cancellation is observed only at the mutex
        // await, where the guards are still armed and own the whole rollback.
        memory_reservation.disarm();
        registration_rollback.disarm();
    }

    /// ATOMIC snapshot-clone gate + reservation. Under a SINGLE acquisition of
    /// the `handles` lock this (1) refuses if `snapshot_dir` is already restored
    /// into a live (non-killed) VM, and otherwise (2) inserts a placeholder
    /// `restored_from` reservation for `handle_id` so a concurrent restore of the
    /// same snapshot sees a live clone and is refused. Holding the check and the
    /// insert under one lock is what closes the TOCTOU: two concurrent restores
    /// cannot both pass the check before either records its reservation.
    ///
    /// Extracted from [`restore`] so the clone-safety gate is unit-testable
    /// against the real adapter registry without a live WSL/KVM host; `restore`
    /// calls exactly this, so the production path is genuinely exercised.
    ///
    /// [`restore`]: CloudHypervisorAdapter::restore
    fn try_reserve_restore(
        &self,
        snapshot_dir: &str,
        handle_id: Uuid,
    ) -> Result<(), SandboxAdapterError> {
        let mut guard = self
            .handles
            .lock()
            .map_err(|error| snapshot_failed(format!("handle registry poisoned: {error}")))?;
        if snapshot_has_live_clone(
            guard
                .values()
                .map(|s| (s.restored_from.as_deref(), s.killed)),
            snapshot_dir,
        ) {
            return Err(snapshot_failed(format!(
                "snapshot `{snapshot_dir}` is already restored into a live VM; refusing a \
                 concurrent clone -- Cloud Hypervisor resume cannot reseed a running guest's \
                 identity (no VMGenID device), so two live restores would silently share the \
                 guest system UUID, entropy pool, and any baked-in secrets. Kill the existing \
                 restored VM first, or capture distinct per-worktree snapshots.",
            )));
        }
        let mut reservation = HandleState::default();
        reservation.restored_from = Some(snapshot_dir.to_string());
        guard.insert(handle_id, reservation);
        Ok(())
    }

    fn reserve_committed_memory_mib(
        &self,
        memory_mib: u32,
    ) -> Result<CommittedMemoryReservation, SandboxAdapterError> {
        if let Some(error) = &self.config.committed_memory_budget_config_error {
            return Err(spawn_failed(format!(
                "cloud_hypervisor committed-memory budget configuration is invalid: {error}; \
                 refusing to silently disable no-overcommit admission"
            )));
        }
        let requested_mib = memory_mib.max(1);
        let Some(budget_mib) = self.config.committed_memory_budget_mib else {
            return Ok(CommittedMemoryReservation {
                adapter: self.clone(),
                memory_mib: requested_mib,
                armed: false,
            });
        };
        let registry_key = self.committed_memory_registry_key();
        let registry = COMMITTED_MEMORY_REGISTRY.get_or_init(|| Mutex::new(HashMap::new()));
        let mut registry = registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let state = registry.entry(registry_key.clone()).or_default();
        let next = state.used_mib.saturating_add(u64::from(requested_mib));
        if next > u64::from(budget_mib) {
            return Err(spawn_failed(format!(
                "cloud_hypervisor committed-memory admission refused: requested {requested_mib}M, \
                 committed {}M, budget {budget_mib}M, scope `{registry_key}`; refusing host \
                 memory overcommit",
                state.used_mib
            )));
        }
        state.used_mib = next;
        Ok(CommittedMemoryReservation {
            adapter: self.clone(),
            memory_mib: requested_mib,
            armed: true,
        })
    }

    /// Whether the budget has no room for `memory_mib` more.
    fn committed_memory_is_short_of(&self, memory_mib: u32) -> bool {
        let (Some(budget_mib), Some(registry)) = (
            self.config.committed_memory_budget_mib,
            COMMITTED_MEMORY_REGISTRY.get(),
        ) else {
            return false;
        };
        let used_mib = registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&self.committed_memory_registry_key())
            .map_or(0, |state| state.used_mib);
        used_mib.saturating_add(u64::from(memory_mib.max(1))) > u64::from(budget_mib)
    }

    fn release_committed_memory_mib(&self, memory_mib: u32) {
        if memory_mib == 0 || self.config.committed_memory_budget_mib.is_none() {
            return;
        }
        let registry_key = self.committed_memory_registry_key();
        let registry = COMMITTED_MEMORY_REGISTRY.get_or_init(|| Mutex::new(HashMap::new()));
        let mut registry = registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let state = registry.entry(registry_key.clone()).or_default();
        let release_mib = u64::from(memory_mib);
        if state.used_mib < release_mib {
            debug_assert!(
                false,
                "cloud_hypervisor committed-memory over-release for scope `{}`: releasing {}M from {}M",
                registry_key, memory_mib, state.used_mib
            );
            state.used_mib = 0;
        } else {
            state.used_mib -= release_mib;
        }
    }

    fn committed_memory_registry_key(&self) -> String {
        format!("{}::{}", self.config.distro, self.config.work_dir)
    }

    fn persistent_exec_lock_for(
        &self,
        handle_id: Uuid,
    ) -> Result<Arc<tokio::sync::Mutex<()>>, SandboxAdapterError> {
        let mut locks = self.persistent_exec_locks.lock().map_err(|error| {
            spawn_failed(format!("persistent exec lock registry poisoned: {error}"))
        })?;
        Ok(locks
            .entry(handle_id)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone())
    }

    fn warm_agent_bridge_for(
        &self,
        handle_id: Uuid,
    ) -> Result<WarmAgentBridgeSlot, SandboxAdapterError> {
        let mut bridges = self.warm_agent_bridges.lock().map_err(|error| {
            spawn_failed(format!("warm-agent bridge registry poisoned: {error}"))
        })?;
        Ok(bridges
            .entry(handle_id)
            .or_insert_with(|| {
                Arc::new(tokio::sync::Mutex::new(
                    PersistentWarmSerialBridgeSlot::default(),
                ))
            })
            .clone())
    }

    async fn kill_warm_agent_bridge_for(&self, handle_id: Uuid) {
        let bridge = self
            .warm_agent_bridges
            .lock()
            .ok()
            .and_then(|mut bridges| bridges.remove(&handle_id))
            .map(|slot| async move {
                let mut state = slot.lock().await;
                state.closing = true;
                state.bridge.take()
            });
        if let Some(bridge_future) = bridge {
            if let Some(mut bridge) = bridge_future.await {
                let _ = bridge.kill_and_stderr().await;
            }
        }
    }

    fn ensure_handle(&self, handle: &ProcessHandle) -> Result<(), SandboxAdapterError> {
        if handle.adapter_id != AdapterId::new(CLOUD_HYPERVISOR_ADAPTER_ID) {
            return Err(SandboxAdapterError::ProcessHandleStale {
                process_id: handle.id,
            });
        }
        if !self
            .handles
            .lock()
            .map(|map| map.contains_key(&handle.id))
            .unwrap_or(false)
        {
            return Err(SandboxAdapterError::ProcessHandleStale {
                process_id: handle.id,
            });
        }
        Ok(())
    }

    fn with_state<T>(
        &self,
        handle: &ProcessHandle,
        action: impl FnOnce(&mut HandleState) -> T,
    ) -> Result<T, SandboxAdapterError> {
        self.handles
            .lock()
            .map_err(|error| unavailable(format!("handle registry poisoned: {error}")))?
            .get_mut(&handle.id)
            .map(action)
            .ok_or(SandboxAdapterError::ProcessHandleStale {
                process_id: handle.id,
            })
    }

    /// Registers the root of an exec before anything is created there. A handle
    /// that was killed starts nothing more.
    fn begin_exec(
        &self,
        handle: &ProcessHandle,
        exec_root: &str,
    ) -> Result<(RunningExec, watch::Receiver<bool>), SandboxAdapterError> {
        let stop = self.with_state(handle, |state| {
            if state.killed {
                return None;
            }
            state.running_execs.insert(exec_root.to_string());
            state.exec_vms.insert(exec_root.to_string(), 0);
            Some(state.stop_execs.subscribe())
        })?;
        let running = stop.map(|stop| {
            let running = RunningExec {
                handles: Arc::clone(&self.handles),
                handle_id: handle.id,
                exec_root: exec_root.to_string(),
            };
            (running, stop)
        });
        running.ok_or_else(|| spawn_failed("handle was killed; spawn a fresh handle before exec"))
    }

    /// Commits the memory of an exec VM until its end is proven.
    fn commit_exec_memory(
        &self,
        handle: &ProcessHandle,
        exec_root: &str,
        memory_mib: u32,
    ) -> Result<(), SandboxAdapterError> {
        let mut reservation = self.reserve_committed_memory_mib(memory_mib)?;
        self.with_state(handle, |state| {
            state
                .exec_vms
                .insert(exec_root.to_string(), reservation.memory_mib);
        })?;
        reservation.disarm();
        Ok(())
    }

    /// Ends the VM of one exec with `end_vm`, which returns `Ok` only for a proven
    /// end. Only then its memory is released and its root is forgotten.
    async fn end_exec_vm(
        &self,
        handle: &ProcessHandle,
        exec_root: &str,
        end_vm: impl Future<Output = Result<RestartCleanupOutcome, SandboxAdapterError>> + Send,
    ) -> Result<(), SandboxAdapterError> {
        end_vm.await?;
        let memory_mib = self.with_state(handle, |state| state.exec_vms.remove(exec_root))?;
        self.release_committed_memory_mib(memory_mib.unwrap_or(0));
        Ok(())
    }

    /// Before an admission of `memory_mib` that would be refused: ends the VMs that
    /// earlier execs left behind, because their end was not proven at the time.
    async fn make_room_for_memory_mib(&self, memory_mib: u32) {
        self.end_leftover_exec_vms(memory_mib, |exec_root| async move {
            self.reclaim_detached_vm_root(&exec_root, Signal::Kill, None)
                .await
        })
        .await;
    }

    async fn end_leftover_exec_vms<F, E>(&self, memory_mib: u32, end_vm: F)
    where
        F: Fn(String) -> E + Send + Sync,
        E: Future<Output = Result<RestartCleanupOutcome, SandboxAdapterError>> + Send,
    {
        if !self.committed_memory_is_short_of(memory_mib) {
            return;
        }
        // The VM of an exec whose future still lives is no leftover.
        let leftovers: Vec<(Uuid, String)> = self
            .handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .flat_map(|(handle_id, state)| {
                state
                    .exec_vms
                    .iter()
                    .filter(move |(root, memory_mib)| {
                        **memory_mib > 0 && !state.running_execs.contains(*root)
                    })
                    .map(move |(root, _)| (*handle_id, root.clone()))
            })
            .collect();
        let ends = leftovers.into_iter().map(|(handle_id, exec_root)| {
            let end_vm = end_vm(exec_root.clone());
            async move {
                if let Err(error) = end_vm.await {
                    tracing::warn!(vm_root = %exec_root, %error, "a leftover exec VM keeps its memory");
                    return;
                }
                let memory_mib = self
                    .handles
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .get_mut(&handle_id)
                    .and_then(|state| state.exec_vms.remove(&exec_root));
                self.release_committed_memory_mib(memory_mib.unwrap_or(0));
            }
        });
        futures::future::join_all(ends).await;
    }

    /// Reports how an exec ended. After a kill that is never an ordinary exit.
    fn finish_exec(
        &self,
        handle: &ProcessHandle,
        result: Result<ExecResult, SandboxAdapterError>,
    ) -> Result<ExecResult, SandboxAdapterError> {
        let exit_code = result.as_ref().ok().map(|result| result.exit_code);
        let killed = self.with_state(handle, |state| {
            if let (false, Some(code)) = (state.killed, exit_code) {
                state.status = ProcessStatus::Exited { code };
                state.exit_code = Some(code);
            }
            state.killed
        })?;
        if killed {
            match &result {
                Err(error) if is_exec_killed(error) => {
                    tracing::info!(sandbox = %handle.id, "a kill ended an exec");
                }
                Err(error) => {
                    tracing::warn!(sandbox = %handle.id, %error, "an exec failed before its sandbox was killed");
                }
                Ok(result) => {
                    tracing::warn!(
                        sandbox = %handle.id,
                        exit_code = result.exit_code,
                        "an exec ended before its sandbox was killed; its result is dropped"
                    );
                }
            }
            Err(exec_killed())
        } else {
            result
        }
    }

    /// Ends every exec VM of a handle, also one that is only starting or whose
    /// exec was dropped. It may be aborted and repeated: what is not proven to
    /// have ended stays registered.
    async fn kill_exec_vms<F, E>(
        &self,
        handle: &ProcessHandle,
        end_vm: F,
    ) -> Result<(), SandboxAdapterError>
    where
        F: Fn(String) -> E + Send + Sync,
        E: Future<Output = Result<RestartCleanupOutcome, SandboxAdapterError>> + Send,
    {
        // From here on no exec starts. The running ones drop their host command
        // first, so that none of them asks for a VM behind the search.
        self.with_state(handle, |state| {
            state.killed = true;
            state.stop_execs.send_replace(true);
        })?;
        let limit = Instant::now() + EXEC_STOP_LIMIT;
        while self.with_state(handle, |state| !state.running_execs.is_empty())? {
            if Instant::now() >= limit {
                let exec_roots: Vec<String> =
                    self.with_state(handle, |state| state.exec_vms.keys().cloned().collect())?;
                let reason = format!(
                    "an exec of {} did not stop after the kill; its VM may run on {}",
                    handle.sandbox_internal_id,
                    exec_roots.join(", ")
                );
                tracing::warn!("{reason}");
                return Err(spawn_failed(reason));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let exec_roots: Vec<String> =
            self.with_state(handle, |state| state.exec_vms.keys().cloned().collect())?;
        let mut failures = Vec::new();
        for exec_root in exec_roots {
            let end_vm = end_vm(exec_root.clone());
            if let Err(error) = self.end_exec_vm(handle, &exec_root, end_vm).await {
                // Callers may ignore the error, and a repeat still has to end this VM.
                tracing::warn!(vm_root = %exec_root, %error, "a kill did not prove the end of an exec VM");
                failures.push(format!("exec VM `{exec_root}`: {error}"));
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(spawn_failed(failures.join("; ")))
        }
    }

    /// The status of a handle of this adapter. Its memory cannot prove that an
    /// exec VM has ended whose exec was dropped or whose kill failed, so such a VM
    /// is looked up with `vm_status`.
    async fn held_status<F, E>(
        &self,
        handle: &ProcessHandle,
        vm_status: F,
    ) -> Result<ProcessStatus, SandboxAdapterError>
    where
        F: Fn(String) -> E + Send + Sync,
        E: Future<Output = Result<ProcessStatus, SandboxAdapterError>> + Send,
    {
        let (status, exec_roots) = self.with_state(handle, |state| {
            let exec_roots: Vec<String> = state.exec_vms.keys().cloned().collect();
            (state.without_exec_vm(), exec_roots)
        })?;
        if status == ProcessStatus::Running {
            return Ok(status);
        }
        for exec_root in exec_roots {
            if vm_status(exec_root).await? == ProcessStatus::Running {
                return Ok(ProcessStatus::Running);
            }
        }
        Ok(status)
    }

    /// Reconstruct the only WSL root shapes that a durable Cloud Hypervisor
    /// handle may own. Strict prefix + 32-hex validation prevents a persisted
    /// or forged handle from turning detached reclaim into an arbitrary path or
    /// process selector.
    fn detached_vm_root(&self, handle: &ProcessHandle) -> Result<String, SandboxAdapterError> {
        if handle.adapter_id != AdapterId::new(CLOUD_HYPERVISOR_ADAPTER_ID) {
            return Err(SandboxAdapterError::ProcessHandleStale {
                process_id: handle.id,
            });
        }
        let (root_kind, token) = if let Some(token) = handle
            .sandbox_internal_id
            .strip_prefix(PERSISTENT_VM_PREFIX)
        {
            ("persistent", token)
        } else if let Some(token) = handle.sandbox_internal_id.strip_prefix(RESTORED_VM_PREFIX) {
            ("restore", token)
        } else {
            return Err(SandboxAdapterError::ProcessHandleStale {
                process_id: handle.id,
            });
        };
        if !is_vm_token(token) {
            return Err(SandboxAdapterError::ProcessHandleStale {
                process_id: handle.id,
            });
        }
        // Same spelling as spawn/restore: the root is compared with the VM's argv.
        Ok(format!("{}/{root_kind}-{token}", self.config.work_dir))
    }

    async fn detached_vm_status_for_root(
        &self,
        vm_root: &str,
    ) -> Result<ProcessStatus, SandboxAdapterError> {
        let output = run_wsl_sh(
            &self.config,
            &detached_vm_status_script(self.config.ch_bin(), vm_root),
            self.config.probe_timeout_ms(),
        )
        .await?;
        if output.exit_code != 0 {
            return Err(spawn_failed(format!(
                "detached Cloud Hypervisor status probe failed for `{vm_root}`: {}",
                output.stderr_text()
            )));
        }
        match String::from_utf8_lossy(&output.stdout).trim() {
            "RUNNING" => Ok(ProcessStatus::Running),
            "ENDED" => Ok(ProcessStatus::Ended),
            other => Err(spawn_failed(format!(
                "detached Cloud Hypervisor status probe returned an invalid state for `{vm_root}`: {other:?}"
            ))),
        }
    }

    /// End the VM of exactly this root, prove its end and remove the root.
    /// Repeating it on an ended VM succeeds; anything unproven is an error.
    async fn reclaim_detached_vm_root(
        &self,
        vm_root: &str,
        signal: Signal,
        expected: Option<&VmRootMarker>,
    ) -> Result<RestartCleanupOutcome, SandboxAdapterError> {
        let output = run_wsl_sh(
            &self.config,
            &detached_vm_reclaim_script(self.config.ch_bin(), vm_root, signal, expected),
            self.config.command_timeout_ms(),
        )
        .await?;
        detached_reclaim_outcome(vm_root, &output)
    }

    /// The handle under which this adapter itself holds the VM of `identity`. A
    /// row without a stored handle id carries another id, so the root decides.
    fn held_handle(
        &self,
        identity: &DetachedProcessIdentity,
    ) -> Result<Option<ProcessHandle>, SandboxAdapterError> {
        let vm_root = self.detached_vm_root(&identity.handle).ok();
        let handles = self
            .handles
            .lock()
            .map_err(|error| unavailable(format!("handle registry poisoned: {error}")))?;
        if handles.contains_key(&identity.handle.id) {
            return Ok(Some(identity.handle.clone()));
        }
        Ok(handles
            .iter()
            .find(|(_, state)| {
                vm_root.is_some()
                    && state.persistent.as_ref().map(|vm| &vm.vm_root) == vm_root.as_ref()
            })
            .map(|(id, _)| ProcessHandle {
                id: *id,
                ..identity.handle.clone()
            }))
    }

    /// A VM whose recorded owner is another live backend process belongs to
    /// that backend, whatever a stored row says. Returns the marker that
    /// permits the reclaim.
    async fn refuse_live_foreign_owner(
        &self,
        vm_root: &str,
    ) -> Result<VmRootMarker, SandboxAdapterError> {
        let output = run_wsl_sh(
            &self.config,
            &vm_root_owner_script(vm_root),
            self.config.probe_timeout_ms(),
        )
        .await?;
        if output.exit_code != 0 {
            return Err(unavailable(format!(
                "cannot read the owner of VM root `{vm_root}` (exit {}): {}",
                output.exit_code,
                output.stderr_text()
            )));
        }
        check_vm_root_owner(
            vm_root,
            &output.stdout,
            VmRootOwner::this_process(),
            vm_root_owner_is_alive,
        )
    }

    /// Whether a start of this root, or the rollback of a failed one, still runs here.
    fn start_is_open(&self, vm_root: &str) -> Result<bool, SandboxAdapterError> {
        Ok(self
            .pending_vm_roots
            .lock()
            .map_err(|error| unavailable(format!("pending VM root registry poisoned: {error}")))?
            .contains(vm_root))
    }

    async fn wait_for_start_rollback(
        &self,
        vm_root: &str,
        limit: Duration,
    ) -> Result<(), SandboxAdapterError> {
        let deadline = Instant::now() + limit;
        while self.start_is_open(vm_root)? {
            if Instant::now() >= deadline {
                return Err(unavailable(format!(
                    "the rollback of the failed start on VM root `{vm_root}` still runs"
                )));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(())
    }

    /// The folders of running VMs that have no folder any more. A sweep of the folders does
    /// not see them.
    async fn rootless_vms(&self) -> Result<Vec<String>, SandboxAdapterError> {
        let output = run_wsl_sh(
            &self.config,
            &rootless_vms_script(&self.config.work_dir),
            PROBE_TIMEOUT_MS,
        )
        .await?;
        rootless_vms_from_probe(&self.config.work_dir, &output)
    }

    /// Build the proven `wsl.exe ... cloud-hypervisor ...` argv for one
    /// ephemeral boot. `serial_log` is the WSL-side path the guest console is
    /// written to so the host can read it back after power-off. `initramfs` is
    /// the per-exec cpio (which bakes in any bound host directories), and
    /// `rw_b64` (when non-empty) is the base64-encoded space-joined list of
    /// guest-relative read-write paths the init script tars back to serial.
    fn boot_args(
        &self,
        command_b64: &str,
        rw_b64: &str,
        initramfs: &str,
        serial_log: &str,
        memory_mib: u32,
    ) -> Result<Vec<String>, SandboxAdapterError> {
        let cmdline = if rw_b64.is_empty() {
            format!("console=ttyS0 hsk.cmd={command_b64}")
        } else {
            format!("console=ttyS0 hsk.cmd={command_b64} hsk.rw={rw_b64}")
        };
        let mut args = vec![
            "-d".to_string(),
            self.config.distro.clone(),
            "-e".to_string(),
            self.config.ch_bin.clone(),
            "--kernel".to_string(),
            self.config.kernel.clone(),
            "--initramfs".to_string(),
            initramfs.to_string(),
            "--cmdline".to_string(),
            cmdline,
            "--serial".to_string(),
            format!("file={serial_log}"),
            "--console".to_string(),
            "off".to_string(),
            "--cpus".to_string(),
            format!("boot={}", self.config.vcpus),
            "--memory".to_string(),
            format!("size={memory_mib}M"),
        ];
        append_balloon_args(&mut args, memory_mib, self.config.balloon())?;
        Ok(args)
    }

    fn persistent_boot_args(
        &self,
        api_socket: &str,
        idle_cpio: &str,
        serial_log: &str,
        agent_socket: &str,
        warm_agent_guest_path: Option<&str>,
        memory_mib: u32,
    ) -> Result<Vec<String>, SandboxAdapterError> {
        let cmdline = match warm_agent_guest_path {
            Some(path) => {
                validate_warm_agent_guest_path(path)?;
                format!("console=hvc0 {CLOUD_HYPERVISOR_WARM_AGENT_CMDLINE_KEY}={path}")
            }
            None => "console=hvc0".to_string(),
        };
        let mut args = vec![
            "-d".to_string(),
            self.config.distro.clone(),
            "-e".to_string(),
            self.config.ch_bin.clone(),
            "--api-socket".to_string(),
            api_socket.to_string(),
            "--kernel".to_string(),
            self.config.kernel.clone(),
            "--initramfs".to_string(),
            idle_cpio.to_string(),
            "--cmdline".to_string(),
            cmdline,
            "--serial".to_string(),
            format!("socket={agent_socket}"),
            "--console".to_string(),
            format!("file={serial_log}"),
            "--cpus".to_string(),
            format!("boot={}", self.config.vcpus),
            "--memory".to_string(),
            format!("size={memory_mib}M"),
        ];
        append_balloon_args(&mut args, memory_mib, self.config.balloon())?;
        Ok(args)
    }

    /// Boot a long-lived idle persistent VM with an API socket (the snapshot/
    /// restore model). Builds a per-VM idle initramfs (busybox + an `/init` that
    /// loops updating `/tmp/hsk-tick` and never powers off), with declared
    /// read-only binds already baked into the guest image so warm-started model
    /// agents can see the same model/runner paths after restore. Launches CH as
    /// a retained background child, waits for the API socket to appear, and
    /// registers a persistent handle. Absolute WSL paths are used throughout so
    /// the snapshot config records an absolute serial path that a restored VM
    /// resolves regardless of the CH process working directory.
    async fn spawn_persistent(
        &self,
        handle: ProcessHandle,
        idle_timeout_ms: Option<u64>,
        resource_limits: ResourceLimits,
        binds: Vec<BindRecord>,
        warm_agent_guest_path: Option<String>,
    ) -> Result<ProcessHandle, SandboxAdapterError> {
        let vm_root = self.detached_vm_root(&handle)?;
        let api_socket = format!("{vm_root}/ch.sock");
        let agent_socket = format!("{vm_root}/agent.sock");
        let serial_log = format!("{vm_root}/serial.log");
        let ch_log = format!("{vm_root}/cloud-hypervisor.log");
        let idle_cpio = format!("{vm_root}/idle.cpio");
        let memory_mib = memory_mib_from_limits(&resource_limits, self.config.memory_mib);
        self.make_room_for_memory_mib(memory_mib).await;
        let mut memory_reservation = self.reserve_committed_memory_mib(memory_mib)?;
        // Armed before the first scratch-root operation; dropping this future at
        // any await below rolls back the handle, child and VM root.
        let mut registration_rollback =
            PersistentRegistrationRollback::new(self.clone(), handle.id, vm_root.clone())?;

        if let Err(error) = create_owned_vm_root(&self.config, &vm_root, &self.owner_token).await {
            let _ = remove_wsl_path(&self.config, &vm_root).await;
            return Err(error);
        }
        if let Err(error) = build_idle_initramfs(&self.config, &vm_root, &idle_cpio, &binds).await {
            let _ = remove_wsl_path(&self.config, &vm_root).await;
            return Err(error);
        }

        // Boot args for the persistent idle VM (absolute serial path so the
        // snapshot config is CWD-independent).
        let mut boot_args = self.persistent_boot_args(
            &api_socket,
            &idle_cpio,
            &serial_log,
            &agent_socket,
            warm_agent_guest_path.as_deref(),
            memory_mib,
        )?;
        boot_args.extend(["--log-file".to_string(), ch_log.clone(), "-v".to_string()]);

        let child = match spawn_persistent_child(self.config.wsl_exe(), &boot_args) {
            Ok(child) => child,
            Err(error) => {
                let _ = remove_wsl_path(&self.config, &vm_root).await;
                return Err(error);
            }
        };
        registration_rollback.retain_child(child);

        // Wait for the guest to boot far enough that CH creates the API socket
        // (the readiness signal). The idle `/init` also emits HSK-BOOT-ONCE on
        // the serial console, but that marker is asserted by the snapshot test,
        // not gated here.
        let boot_timeout_ms = self.config.boot_timeout_ms();
        if let Err(error) = wait_for_wsl_path(&self.config, &api_socket, boot_timeout_ms).await {
            let diagnostic = persistent_boot_failure_diagnostic(
                &self.config,
                registration_rollback
                    .child_mut()
                    .expect("spawn rollback retains child through readiness"),
                &ch_log,
                &serial_log,
            )
            .await;
            return Err(spawn_failed(format!("{error}; {diagnostic}")));
        }
        if let Err(error) = wait_for_wsl_path(&self.config, &agent_socket, boot_timeout_ms).await {
            let diagnostic = persistent_boot_failure_diagnostic(
                &self.config,
                registration_rollback
                    .child_mut()
                    .expect("spawn rollback retains child through readiness"),
                &ch_log,
                &serial_log,
            )
            .await;
            return Err(spawn_failed(format!("{error}; {diagnostic}")));
        }

        let vm = PersistentVm {
            api_socket,
            agent_socket,
            serial_log,
            vm_root,
            warm_agent_guest_path,
        };
        // Register the handle state FIRST (the fallible std-lock insert); only
        // after it succeeds do we park the retained CH child. If we parked the
        // child first and the handles lock were poisoned, the early return would
        // strand a live CH process with no `handles` entry — unreachable by
        // `kill` (which resolves the VM via `handles`) and leaked until the whole
        // adapter Arc drops.
        let mut hstate = HandleState::default();
        hstate.persistent = Some(vm);
        hstate.idle_timeout_ms = idle_timeout_ms;
        hstate.resource_limits = resource_limits;
        hstate.binds = binds;
        hstate.committed_memory_mib = memory_mib;
        self.handles
            .lock()
            .map_err(|error| spawn_failed(format!("handle registry poisoned: {error}")))?
            .insert(handle.id, hstate);
        self.commit_persistent_registration(
            handle.id,
            &mut memory_reservation,
            &mut registration_rollback,
        )
        .await;

        // Idle auto-kill (Master Spec v02.187 §3.5.7 #6): if an idle timeout was
        // requested, arm a background reaper so a persistent VM whose owner never
        // calls kill() still self-reaps once idle (reinforces CX-503D).
        if idle_timeout_ms.is_some() {
            self.spawn_idle_reaper(handle.clone());
        }
        Ok(handle)
    }

    /// Mark a handle as active (resets its idle clock). Called on spawn and on
    /// snapshot so the idle reaper only fires after genuine inactivity.
    fn touch_activity(&self, id: Uuid) {
        if let Ok(mut map) = self.handles.lock() {
            if let Some(state) = map.get_mut(&id) {
                state.last_active = Instant::now();
            }
        }
    }

    /// Background idle reaper for a persistent handle (§3.5.7 #6). Polls the
    /// handle's `last_active`; once idle longer than its `idle_timeout_ms`, it
    /// terminates the VM. Exits cleanly when the handle is killed or removed.
    fn spawn_idle_reaper(&self, handle: ProcessHandle) {
        let adapter = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                let (killed, timeout_ms, last_active) = match adapter.handles.lock() {
                    Ok(map) => match map.get(&handle.id) {
                        Some(state) => (state.killed, state.idle_timeout_ms, state.last_active),
                        None => return,
                    },
                    Err(_) => return,
                };
                if killed {
                    return;
                }
                match timeout_ms {
                    Some(ms) if last_active.elapsed() >= Duration::from_millis(ms) => {
                        // An unproven end is an error now: try again.
                        if adapter.kill(&handle, Signal::Term).await.is_ok() {
                            return;
                        }
                    }
                    _ => continue,
                }
            }
        });
    }

    async fn exec_persistent_agent(
        &self,
        handle: &ProcessHandle,
        vm: PersistentVm,
        cmd: Command,
    ) -> Result<ExecResult, SandboxAdapterError> {
        if vm.agent_socket.trim().is_empty() {
            return Err(spawn_failed(
                "persistent guest agent socket is missing; refusing dirty fallback to cold exec",
            ));
        }
        self.touch_activity(handle.id);
        let request_id = Uuid::now_v7().simple().to_string();
        let command_line = build_command_line(&cmd);
        let frame =
            encode_guest_channel_exec_request(&request_id, &command_line, cmd.stdin.as_ref())?;
        let frame_arg = encode_serial_agent_bridge_frame_arg(&frame)?;
        let timeout_ms = cmd.timeout_ms.unwrap_or(self.config.command_timeout_ms);
        let started = Instant::now();
        let exec_lock = self.persistent_exec_lock_for(handle.id)?;
        let _guard =
            match tokio::time::timeout(Duration::from_millis(timeout_ms), exec_lock.lock()).await {
                Ok(guard) => guard,
                Err(_) => {
                    return Err(spawn_failed(format!(
                        "persistent guest channel is busy for handle {}; timed out waiting for \
                     the in-flight exec after {timeout_ms}ms",
                        handle.id
                    )));
                }
            };
        let remaining_ms = timeout_ms
            .saturating_sub(started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64);
        if remaining_ms == 0 {
            return Err(spawn_failed(format!(
                "persistent guest channel is busy for handle {}; no timeout budget remains after \
                 waiting for the in-flight exec",
                handle.id
            )));
        }
        let line = match run_serial_agent_rpc(
            &self.config,
            &vm.agent_socket,
            &request_id,
            frame_arg,
            remaining_ms,
            handle.id,
        )
        .await
        {
            Ok(line) => line,
            Err(error) => {
                let _ = self.kill(handle, Signal::Kill).await;
                return Err(error);
            }
        };
        let parsed = match parse_guest_channel_exec_result(&line, &request_id) {
            Ok(parsed) => parsed,
            Err(error) => {
                let _ = self.kill(handle, Signal::Kill).await;
                return Err(error);
            }
        };
        Ok(ExecResult {
            exit_code: parsed.exit_code,
            stdout: parsed.stdout,
            stderr: parsed.stderr,
            duration_ms: started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
        })
    }
}

#[async_trait]
impl SandboxAdapter for CloudHypervisorAdapter {
    async fn spawn(&self, spec: ProcessSpec) -> Result<ProcessHandle, SandboxAdapterError> {
        self.spawn_planned(spec, None).await
    }

    fn plan_start(&self, snapshot: Option<&SnapshotRef>) -> Option<PlannedStart> {
        let kind = if snapshot.is_some() {
            RESTORED_VM_PREFIX
        } else {
            PERSISTENT_VM_PREFIX
        };
        Some(PlannedStart {
            handle: new_vm_handle(kind),
            place: format!("{}:{}", self.config.distro, self.config.work_dir),
        })
    }

    async fn spawn_planned(
        &self,
        spec: ProcessSpec,
        planned: Option<&ProcessHandle>,
    ) -> Result<ProcessHandle, SandboxAdapterError> {
        validate_supported_resource_limits(&spec.resource_limits)?;

        // Network policy is declared at create time (Master Spec §3.5.7 #5). CH
        // microVMs boot with no network device, so deny-all / loopback-only / an
        // empty allowlist are satisfied by construction; a NON-empty allowlist
        // cannot be honored without a tap/virtio-net bind, so fail closed at
        // spawn instead of silently accepting an unenforceable policy (the
        // separate net_policy() applies the same guard for post-spawn calls).
        match &spec.net_policy {
            NetPolicy::Allowlist(entries) if !entries.is_empty() => {
                return Err(net_policy_failed(
                    "cloud_hypervisor microVMs boot with no network device; a non-empty \
                     net_policy allowlist cannot be honored and fails closed at spawn",
                ));
            }
            NetPolicy::HostInherited => {
                return Err(net_policy_failed(
                    "cloud_hypervisor cannot enforce attached host-inherited networking and fails closed",
                ));
            }
            _ => {}
        }

        // Re-probe so a handle is never minted against a runtime that has gone
        // away (mirrors DockerAdapter::ensure_runtime_available).
        verify_available(&self.config).await?;

        // Persistent-VM model (snapshot/restore): boot a long-lived idle VM with
        // an API socket. Selected ONLY when the caller marks the spec; otherwise
        // the proven ephemeral-per-exec path below is byte-for-byte unchanged.
        let persistent = spec
            .metadata
            .get(SANDBOX_MODE_METADATA_KEY)
            .map(|value| value == SANDBOX_MODE_PERSISTENT)
            .unwrap_or(false);
        if persistent {
            let handle = planned_or_new_vm_handle(PERSISTENT_VM_PREFIX, planned)?;
            let idle_timeout_ms = persistent_idle_timeout_ms(&spec)?;
            let binds = persistent_bind_records_from_spec(&spec.binds)?;
            let warm_agent_guest_path = spec
                .metadata
                .get(CLOUD_HYPERVISOR_WARM_AGENT_GUEST_PATH_METADATA_KEY)
                .map(|value| {
                    validate_warm_agent_guest_path(value)?;
                    Ok::<String, SandboxAdapterError>(value.clone())
                })
                .transpose()?;
            return self
                .spawn_persistent(
                    handle,
                    idle_timeout_ms,
                    spec.resource_limits.clone(),
                    binds,
                    warm_agent_guest_path,
                )
                .await;
        }
        if planned.is_some() {
            return Err(spawn_failed(
                "only a persistent VM starts under a planned handle",
            ));
        }
        ephemeral_idle_timeout_refusal(&spec)?;

        // Ephemeral model: the VM itself is not booted here, a fresh VM is
        // booted per exec.
        let handle = ProcessHandle::new(
            AdapterId::new(CLOUD_HYPERVISOR_ADAPTER_ID),
            None,
            format!("hsk-ch-{}", Uuid::now_v7().simple()),
        );
        self.handles
            .lock()
            .map_err(|error| spawn_failed(format!("handle registry poisoned: {error}")))?
            .insert(
                handle.id,
                HandleState {
                    resource_limits: spec.resource_limits,
                    ..HandleState::default()
                },
            );
        Ok(handle)
    }

    async fn exec(
        &self,
        handle: &ProcessHandle,
        cmd: Command,
    ) -> Result<ExecResult, SandboxAdapterError> {
        self.ensure_handle(handle)?;
        if cmd.argv.is_empty() {
            return Err(spawn_failed("Command.argv must not be empty"));
        }
        if self
            .handles
            .lock()
            .map(|map| {
                map.get(&handle.id)
                    .map(|state| state.killed)
                    .unwrap_or(false)
            })
            .unwrap_or(false)
        {
            return Err(spawn_failed(
                "handle was killed; spawn a fresh handle before exec",
            ));
        }
        let persistent_vm = {
            self.handles
                .lock()
                .map_err(|error| spawn_failed(format!("handle registry poisoned: {error}")))?
                .get(&handle.id)
                .and_then(|state| state.persistent.clone())
        };
        if let Some(vm) = persistent_vm {
            return self.exec_persistent_agent(handle, vm, cmd).await;
        }

        // Snapshot the binds declared for this handle so the per-exec initramfs
        // can bake them in. RW binds also drive the serial-tar write-back.
        let (binds, resource_limits) = self
            .handles
            .lock()
            .map(|map| {
                map.get(&handle.id)
                    .map(|state| (state.binds.clone(), state.resource_limits.clone()))
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        let rw_rels: Vec<String> = binds
            .iter()
            .filter(|bind| bind.mode == BindMode::ReadWrite)
            .map(|bind| bind.guest_rel.clone())
            .collect();

        // Join argv into a single shell command line and base64-encode it for
        // the kernel cmdline. env overlay entries are prefixed as `KEY=VALUE`
        // exports so they reach the guest command's environment.
        let command_line = build_command_line(&cmd);
        let command_b64 = BASE64.encode(command_line.as_bytes());
        // `hsk.rw=` carries the base64 of the space-joined guest-relative RW
        // paths; the proven init script base64-decodes it and tars each path.
        let rw_b64 = if rw_rels.is_empty() {
            String::new()
        } else {
            BASE64.encode(rw_rels.join(" ").as_bytes())
        };

        // Per-exec scratch root inside WSL: the initramfs build tree, the cpio, the
        // console log and the write-back staging dir all live under it.
        let run_id = Uuid::now_v7().simple().to_string();
        let exec_root = format!("{}/exec-{run_id}", self.config.work_dir);
        let serial_log = format!("{exec_root}/serial.log");
        let initramfs_cpio = format!("{exec_root}/initramfs.cpio");
        let timeout_ms = cmd.timeout_ms.unwrap_or(self.config.command_timeout_ms);
        let memory_mib = memory_mib_from_limits(&resource_limits, self.config.memory_mib);

        let (_running, mut stop) = self.begin_exec(handle, &exec_root)?;
        let boot = async {
            create_owned_vm_root(&self.config, &exec_root, &self.owner_token).await?;
            // Build the per-exec initramfs (busybox + init + baked binds) inside WSL.
            build_per_exec_initramfs(&self.config, &exec_root, &binds).await?;
            self.make_room_for_memory_mib(memory_mib).await;
            self.commit_exec_memory(handle, &exec_root, memory_mib)?;
            let boot_args = self.boot_args(
                &command_b64,
                &rw_b64,
                &initramfs_cpio,
                &serial_log,
                memory_mib,
            )?;
            let start = Instant::now();
            let boot = run_host_command(
                self.config.wsl_exe(),
                &boot_args,
                None,
                Some(timeout_ms),
                handle.id,
            )
            .await?;
            Ok::<_, SandboxAdapterError>((start, boot))
        };
        let run = async {
            // A kill ends the wait for the VM. It does not interrupt the write-back
            // below, which would leave half-written host files.
            let (start, boot) = until_stopped(&mut stop, boot).await?;

            // The guest may have written framed output even if cloud-hypervisor
            // returned a non-zero host exit.
            let log_bytes = read_serial_log(&self.config, &serial_log).await;
            let duration_ms = start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
            let serial_text = log_bytes
                .as_ref()
                .map(|bytes| String::from_utf8_lossy(bytes).to_string())
                .unwrap_or_default();
            let parsed =
                parse_serial_markers(&serial_text).ok_or_else(|| missing_serial_markers(&boot))?;

            // Write-back: for every ReadWrite bind, extract the serial-tar emitted
            // between the FILES markers and copy each guest path's contents back to
            // its translated host bind path. A missing/empty files section with RW
            // binds declared is a hard error (the bind would silently not persist).
            if !rw_rels.is_empty() {
                write_back_rw_binds(&self.config, &exec_root, &serial_text, &binds).await?;
            }
            Ok::<_, SandboxAdapterError>(ExecResult {
                exit_code: parsed.exit_code,
                stdout: Bytes::from(parsed.stdout.into_bytes()),
                stderr: Bytes::new(),
                duration_ms,
            })
        };
        let result = run.await;
        // The dropped `wsl.exe` of an exec that failed or timed out does not prove
        // the end of its VM. After a kill, `kill` itself proves it.
        if !self.with_state(handle, |state| state.killed)? {
            let end_vm = self.reclaim_detached_vm_root(&exec_root, Signal::Kill, None);
            if let Err(error) = self.end_exec_vm(handle, &exec_root, end_vm).await {
                tracing::warn!(vm_root = %exec_root, %error, "exec VM is not proven to have ended");
            }
        }
        self.finish_exec(handle, result)
    }

    async fn fs_bind(
        &self,
        handle: &ProcessHandle,
        host_path: PathBuf,
        guest_path: PathBuf,
        mode: BindMode,
    ) -> Result<(), SandboxAdapterError> {
        self.ensure_handle(handle)?;

        // Validate the guest mount point: must be an absolute, normal path that
        // does not collide with the synthetic/kernel filesystems the init
        // script owns. The bind is baked into the initramfs at `exec` time.
        let guest_rel = validate_guest_path(&guest_path)?;

        let record = BindRecord {
            host_path,
            guest_path,
            guest_rel,
            mode,
        };

        let mut map = self
            .handles
            .lock()
            .map_err(|error| spawn_failed(format!("handle registry poisoned: {error}")))?;
        let state = map
            .get_mut(&handle.id)
            .ok_or(SandboxAdapterError::ProcessHandleStale {
                process_id: handle.id,
            })?;
        if state.persistent.is_some() {
            return Err(spawn_failed(
                "persistent cloud_hypervisor fs_bind after boot is unsupported; declare binds on \
                 ProcessSpec.binds before spawn so they are baked into the persistent initramfs",
            ));
        }
        // Replace any prior bind at the same guest path so re-binding is
        // idempotent rather than baking the directory in twice.
        state
            .binds
            .retain(|existing| existing.guest_path != record.guest_path);
        state.binds.push(record);
        Ok(())
    }

    async fn net_policy(
        &self,
        handle: &ProcessHandle,
        policy: NetPolicy,
    ) -> Result<(), SandboxAdapterError> {
        self.ensure_handle(handle)?;
        // The ephemeral boot passes no `--net` flag, so the guest has no network
        // device at all: deny-all and loopback-only are both satisfied by the
        // absence of guest networking. An external allowlist cannot be honored
        // without wiring a tap device, so it fails closed.
        match policy {
            NetPolicy::DenyAll | NetPolicy::LoopbackOnly => Ok(()),
            NetPolicy::Allowlist(entries) if entries.is_empty() => Ok(()),
            NetPolicy::Allowlist(_) => Err(net_policy_failed(
                "cloud_hypervisor microVMs boot with no network device; external allowlist entries require a future tap/virtio-net bind and fail closed",
            )),
            NetPolicy::HostInherited => Err(net_policy_failed(
                "cloud_hypervisor cannot enforce attached host-inherited networking and fails closed",
            )),
        }
    }

    async fn kill(
        &self,
        handle: &ProcessHandle,
        _signal: Signal,
    ) -> Result<(), SandboxAdapterError> {
        self.ensure_handle(handle)?;

        // Persistent handle: terminate the live CH child and clean its socket +
        // scratch root. Ephemeral handle: end the VM of every exec.
        let persistent = self.handles.lock().ok().and_then(|map| {
            map.get(&handle.id)
                .and_then(|state| state.persistent.clone())
        });
        if let Some(vm) = persistent {
            self.kill_warm_agent_bridge_for(handle.id).await;
            // Dropping the Child terminates the CH process (kill_on_drop). Also
            // issue an explicit kill so termination does not depend solely on
            // drop ordering, then prove the VM's end and remove its root.
            //
            // Take the child OUT of the registry under a tight lock scope and
            // wait OUTSIDE the lock with a bound: holding the async mutex across
            // an unbounded `child.wait().await` would serialize every other
            // persistent spawn/restore/kill on the same lock, and a wedged CH
            // child would hold it forever, deadlocking the whole persistent path.
            let child = self.persistent_children.lock().await.remove(&handle.id);
            if let Some(mut child) = child {
                let _ = child.start_kill();
                // kill_on_drop(true) still reaps the process if the wait elapses.
                let _ = tokio::time::timeout(Duration::from_millis(PROBE_TIMEOUT_MS), child.wait())
                    .await;
            }
            // The child above is only the host-side `wsl.exe`: prove that the VM
            // itself has ended before the handle is reported as killed.
            self.reclaim_detached_vm_root(&vm.vm_root, _signal, None)
                .await?;
        } else {
            // The root of such a VM is thrown away, so a gentler signal saves nothing.
            self.kill_exec_vms(handle, |exec_root| async move {
                self.reclaim_detached_vm_root(&exec_root, Signal::Kill, None)
                    .await
            })
            .await?;
        }

        // A cancelled snapshot future may have been dropped after creating its
        // directory but before returning a SnapshotRef. Drain only directories
        // registered to this exact handle before releasing adapter ownership.
        self.drain_pending_snapshot_dirs(handle.id).await?;

        // `killed` can be set long before the end is proven, so it does not tell whether
        // the memory was given back. Taking it out of the state gives it back once.
        let committed_memory_to_release = if let Ok(mut map) = self.handles.lock() {
            map.get_mut(&handle.id).map_or(0, |state| {
                state.killed = true;
                state.status = ProcessStatus::Killed { by_signal: _signal };
                std::mem::take(&mut state.committed_memory_mib)
            })
        } else {
            0
        };
        self.release_committed_memory_mib(committed_memory_to_release);
        if let Ok(mut locks) = self.persistent_exec_locks.lock() {
            locks.remove(&handle.id);
        }
        if let Ok(mut bridges) = self.warm_agent_bridges.lock() {
            bridges.remove(&handle.id);
        }
        Ok(())
    }

    async fn reclaim_detached(
        &self,
        identity: &DetachedProcessIdentity,
        signal: Signal,
    ) -> Result<(), SandboxAdapterError> {
        if let Some(handle) = self.held_handle(identity)? {
            return self.kill(&handle, signal).await;
        }
        let vm_root = self.detached_vm_root(&identity.handle)?;
        let marker = self.refuse_live_foreign_owner(&vm_root).await?;
        self.reclaim_detached_vm_root(&vm_root, signal, Some(&marker))
            .await
            .map(|_| ())
    }

    async fn reclaim_planned(&self, planned: &ProcessHandle) -> Result<(), SandboxAdapterError> {
        let vm_root = self.detached_vm_root(planned)?;
        self.wait_for_start_rollback(&vm_root, START_ROLLBACK_LIMIT)
            .await?;
        let identity = DetachedProcessIdentity {
            process_uuid: planned.id,
            handle: planned.clone(),
            executable_sha256: None,
            os_creation_time_100ns: None,
        };
        if let Some(held) = self.held_handle(&identity)? {
            return self.kill(&held, Signal::Kill).await;
        }
        let marker = self.refuse_live_foreign_owner(&vm_root).await?;
        if marker.owner.is_empty() {
            // Either the start never came to its root, or the removal of the root was cut
            // off, or nobody knows whose VM this is.
            let output = run_wsl_sh(
                &self.config,
                &unowned_vm_script(self.config.ch_bin(), &vm_root),
                self.config.probe_timeout_ms(),
            )
            .await?;
            return refuse_unowned_vm(&vm_root, &output);
        }
        self.reclaim_detached_vm_root(&vm_root, Signal::Kill, Some(&marker))
            .await
            .map(|_| ())
    }

    async fn prove_no_unowned_vm(&self) -> Result<(), SandboxAdapterError> {
        let mut sweep = self.sweep_vm_roots().await?;
        sweep.orphans.append(&mut sweep.abandoned);
        let (_, failures) = self.reclaim_vm_roots(&sweep.orphans).await;
        for failure in &failures {
            tracing::warn!(%failure, "VM root left by an ended backend");
        }
        let left = unclear_vm_roots(self.sweep_vm_roots().await?, self.rootless_vms().await?);
        if left.is_empty() {
            return Ok(());
        }
        Err(unavailable(format!(
            "VM roots of an ended or unknown Handshake are left: {}. End their VMs or the \
             Handshake that started them, then repeat this",
            left.join(", ")
        )))
    }

    async fn cleanup_after_restart(
        &self,
        handle: &ProcessHandle,
    ) -> Result<RestartCleanupOutcome, SandboxAdapterError> {
        if handle.adapter_id != AdapterId::new(CLOUD_HYPERVISOR_ADAPTER_ID)
            || !handle.sandbox_internal_id.starts_with("hsk-ch-")
        {
            return Err(SandboxAdapterError::ProcessHandleStale {
                process_id: handle.id,
            });
        }
        // An ephemeral handle (`hsk-ch-<token>`) names no root: its exec roots
        // are found by the sweep alone. Every other handle names exactly one.
        let own_root = if handle
            .sandbox_internal_id
            .strip_prefix("hsk-ch-")
            .is_some_and(is_vm_token)
        {
            None
        } else {
            Some(self.detached_vm_root(handle)?)
        };
        let own_root = match own_root {
            Some(root) if self.live_vm_roots()?.contains(&root) => {
                return Err(unavailable(format!(
                    "VM root `{root}` is live in this adapter; it is not left from a restart"
                )));
            }
            Some(root) => {
                let marker = self.refuse_live_foreign_owner(&root).await?;
                Some((root, marker))
            }
            None => None,
        };
        // The sweep ends VMs of proven-dead backends and removes persistent,
        // restored, and in-flight ephemeral scratch roots without consulting
        // `handles`; a live owner's VM is left alone.
        let mut sweep = self.sweep_vm_roots().await?;
        sweep.orphans.append(&mut sweep.abandoned);
        let (mut reclaimed, mut failures) = self.reclaim_vm_roots(&sweep.orphans).await;
        if let Some((root, marker)) = &own_root {
            match self
                .reclaim_detached_vm_root(root, Signal::Kill, Some(marker))
                .await
            {
                Ok(RestartCleanupOutcome::Terminated) => reclaimed += 1,
                Ok(_) => {}
                Err(error) => failures.push(format!("VM root `{root}` was not reclaimed: {error}")),
            }
        }
        match self.sweep_vm_roots().await {
            Ok(after) => {
                // An ephemeral handle also needs a list of all running VMs.
                let rootless = match own_root {
                    Some(_) => None,
                    None => Some(self.rootless_vms().await.unwrap_or_else(|error| {
                        failures.push(format!("the result was not verified: {error}"));
                        Vec::new()
                    })),
                };
                failures.extend(failures_of_cleanup(after, rootless));
            }
            Err(error) => failures.push(format!("the result was not verified: {error}")),
        }
        if !failures.is_empty() {
            return Err(spawn_failed(format!(
                "cloud-hypervisor restart cleanup is incomplete: {}",
                failures.join("; ")
            )));
        }
        Ok(if reclaimed == 0 {
            RestartCleanupOutcome::AlreadyAbsent
        } else {
            RestartCleanupOutcome::Terminated
        })
    }

    async fn status(&self, handle: &ProcessHandle) -> Result<ProcessStatus, SandboxAdapterError> {
        self.ensure_handle(handle)?;
        let status = self
            .handles
            .lock()
            .ok()
            .and_then(|map| map.get(&handle.id).map(|state| state.status.clone()))
            .unwrap_or(ProcessStatus::Orphaned);
        Ok(status)
    }

    async fn detached_status(
        &self,
        identity: &DetachedProcessIdentity,
    ) -> Result<ProcessStatus, SandboxAdapterError> {
        if let Some(handle) = self.held_handle(identity)? {
            return self
                .held_status(&handle, |exec_root| async move {
                    self.detached_vm_status_for_root(&exec_root).await
                })
                .await;
        }
        let vm_root = self.detached_vm_root(&identity.handle)?;
        self.detached_vm_status_for_root(&vm_root).await
    }

    async fn exit_code(&self, handle: &ProcessHandle) -> Result<Option<i32>, SandboxAdapterError> {
        self.ensure_handle(handle)?;
        Ok(self
            .handles
            .lock()
            .ok()
            .and_then(|map| map.get(&handle.id).and_then(|state| state.exit_code)))
    }

    /// Capture the full live state of a persistent VM (Master Spec v02.187
    /// §3.5.7 #7). Pauses the guest via `ch-remote pause`, then `ch-remote
    /// snapshot file://<dir>` into a fresh, empty, per-snapshot directory, and
    /// resumes the source VM before returning so the live handle remains usable
    /// for resident warm-agent streaming after manifest capture.
    /// (CH requires the destination to exist and be empty). The resulting
    /// `config.json` + `state.json` + memory-range files fully describe the
    /// paused CPU + RAM + device state so [`restore`] can resume it.
    ///
    /// [`restore`]: CloudHypervisorAdapter::restore
    async fn snapshot(&self, handle: &ProcessHandle) -> Result<SnapshotRef, SandboxAdapterError> {
        self.ensure_handle(handle)?;
        let serial_lock = self.persistent_exec_lock_for(handle.id)?;
        let _serial_guard =
            tokio::time::timeout(Duration::from_millis(PROBE_TIMEOUT_MS), serial_lock.lock())
                .await
                .map_err(|_| {
                    snapshot_failed(format!(
                        "snapshot timed out waiting for warm-agent serial channel for handle {}; \
                 cancel or finish in-flight warm generation before snapshot",
                        handle.id
                    ))
                })?;
        // Snapshotting is activity: reset the idle clock so the reaper does not
        // race a VM that is actively being checkpointed.
        self.touch_activity(handle.id);
        let (vm, committed_memory_mib) = self
            .handles
            .lock()
            .ok()
            .and_then(|map| {
                map.get(&handle.id).and_then(|state| {
                    state
                        .persistent
                        .clone()
                        .map(|vm| (vm, state.committed_memory_mib))
                })
            })
            .ok_or_else(|| {
                snapshot_failed(
                    "snapshot requires a persistent handle; spawn with metadata \
                     `hsk.sandbox.mode=persistent` (the ephemeral model has no live VM to capture)",
                )
            })?;

        // Record the source VM's absolute serial path as snapshot observation
        // metadata. Restore now copies the snapshot and rewrites the copy's
        // `serial.file` to a restore-owned log, so this path describes the
        // captured source stream only; restored handles attach their own serial
        // path during `restore`.
        let snap_ref = SnapshotRef::new(
            AdapterId::new(CLOUD_HYPERVISOR_ADAPTER_ID),
            format!("{}/snap-{}", self.config.work_dir, Uuid::now_v7().simple()),
        )
        .with_observe_path(vm.serial_log.clone());
        let mut snapshot_rollback = SnapshotRollback::new(
            self.clone(),
            handle.id,
            vm.api_socket.clone(),
            snap_ref.snapshot_dir.clone(),
        )?;

        // CH requires the snapshot destination to exist and be empty.
        let mkdir = run_wsl_sh(
            &self.config,
            &format!(
                "rm -rf {dir} && mkdir -p {dir} && echo HSK_SNAPDIR_OK",
                dir = sh_quote_wsl(&snap_ref.snapshot_dir)
            ),
            PROBE_TIMEOUT_MS,
        )
        .await?;
        if mkdir.exit_code != 0
            || !String::from_utf8_lossy(&mkdir.stdout).contains("HSK_SNAPDIR_OK")
        {
            return Err(snapshot_failed(format!(
                "failed to prepare empty snapshot dir `{}`: {}",
                snap_ref.snapshot_dir,
                mkdir.stderr_text()
            )));
        }

        // 1. Pause the live guest so the captured memory is consistent.
        // Mark before awaiting the command. A timeout/cancellation can discard
        // the result after Cloud Hypervisor already accepted the pause.
        snapshot_rollback.mark_resume_required();
        let pause = run_host_command(
            self.config.wsl_exe(),
            &ch_remote_args(&self.config, &vm.api_socket, &["pause".to_string()]),
            None,
            Some(PROBE_TIMEOUT_MS),
            handle.id,
        )
        .await?;
        if pause.exit_code != 0 {
            // Pause may have left the VM in an indeterminate state; best-effort
            // resume + drop the empty snapshot dir created above so a failed
            // capture leaves no wedged VM or stray dir.
            best_effort_resume(&self.config, &vm.api_socket).await;
            let _ = remove_wsl_path(&self.config, &snap_ref.snapshot_dir).await;
            return Err(snapshot_failed(format!(
                "ch-remote pause failed (exit {}): {}",
                pause.exit_code,
                pause.stderr_text()
            )));
        }

        // 2. Snapshot to the prepared dir (positional file:// URL).
        let snapshot = run_host_command(
            self.config.wsl_exe(),
            &ch_remote_args(
                &self.config,
                &vm.api_socket,
                &[
                    "snapshot".to_string(),
                    format!("file://{}", snap_ref.snapshot_dir),
                ],
            ),
            None,
            Some(self.config.command_timeout_ms),
            handle.id,
        )
        .await?;
        if snapshot.exit_code != 0 {
            // VM is paused (pause succeeded above); resume it and drop the
            // partial snapshot dir so a failed capture leaves no wedged VM or
            // half-written snapshot behind.
            best_effort_resume(&self.config, &vm.api_socket).await;
            let _ = remove_wsl_path(&self.config, &snap_ref.snapshot_dir).await;
            return Err(snapshot_failed(format!(
                "ch-remote snapshot failed (exit {}): {}",
                snapshot.exit_code,
                snapshot.stderr_text()
            )));
        }

        // Verify CH actually produced the expected snapshot artifacts so a
        // silent partial capture cannot masquerade as success.
        let verify = run_wsl_sh(
            &self.config,
            &format!(
                "test -f {dir}/config.json && test -f {dir}/state.json && echo HSK_SNAP_OK",
                dir = sh_quote_wsl(&snap_ref.snapshot_dir)
            ),
            PROBE_TIMEOUT_MS,
        )
        .await?;
        if !String::from_utf8_lossy(&verify.stdout).contains("HSK_SNAP_OK") {
            // Snapshot reported success but the expected artifacts are absent;
            // resume the paused VM and drop the partial dir.
            best_effort_resume(&self.config, &vm.api_socket).await;
            let _ = remove_wsl_path(&self.config, &snap_ref.snapshot_dir).await;
            return Err(snapshot_failed(format!(
                "snapshot dir `{}` is missing config.json/state.json after ch-remote snapshot",
                snap_ref.snapshot_dir
            )));
        }
        if let Err(error) = write_committed_memory_snapshot_marker(
            &self.config,
            &snap_ref.snapshot_dir,
            committed_memory_mib,
        )
        .await
        {
            best_effort_resume(&self.config, &vm.api_socket).await;
            let _ = remove_wsl_path(&self.config, &snap_ref.snapshot_dir).await;
            return Err(error);
        }
        if let Some(guest_path) = vm.warm_agent_guest_path.as_deref() {
            if let Err(error) =
                write_warm_agent_snapshot_marker(&self.config, &snap_ref.snapshot_dir, guest_path)
                    .await
            {
                best_effort_resume(&self.config, &vm.api_socket).await;
                let _ = remove_wsl_path(&self.config, &snap_ref.snapshot_dir).await;
                return Err(error);
            }
        }
        resume_after_successful_snapshot(&self.config, &vm.api_socket, &snap_ref.snapshot_dir)
            .await?;
        snapshot_rollback.mark_resumed();
        snapshot_rollback.disarm();

        Ok(snap_ref)
    }

    /// Delete a snapshot directory captured by this adapter. Factory promotion
    /// paths call this after successful capture if a later ledger or manifest
    /// step fails, so warm-start artifacts cannot be orphaned.
    async fn delete_snapshot(&self, snapshot: &SnapshotRef) -> Result<(), SandboxAdapterError> {
        if snapshot.adapter_id != AdapterId::new(CLOUD_HYPERVISOR_ADAPTER_ID) {
            return Err(snapshot_failed(format!(
                "refusing to delete snapshot `{}` owned by adapter `{}`",
                snapshot.snapshot_dir, snapshot.adapter_id
            )));
        }
        if remove_wsl_path(&self.config, &snapshot.snapshot_dir).await {
            Ok(())
        } else {
            Err(snapshot_failed(format!(
                "failed to delete snapshot dir `{}`",
                snapshot.snapshot_dir
            )))
        }
    }

    /// Restore a snapshot into a brand-new, fully independent persistent VM that
    /// resumes from the captured live state (no reboot). The snapshot is first
    /// copied into a per-restore scratch root and the copy's CH console/serial
    /// endpoints are rewritten to restore-owned paths; CH then restores from the COPY with
    /// `--restore source_url=file://<copy>,resume=true` on a new API socket. The
    /// original snapshot is left intact (re-restorable; two restores are
    /// independent), and the restored guest writes its serial to its own log, so
    /// tearing down the original VM cannot delete the snapshot or the restored
    /// VM's console.
    async fn restore(&self, snapshot: &SnapshotRef) -> Result<ProcessHandle, SandboxAdapterError> {
        self.restore_planned(snapshot, None).await
    }

    async fn restore_planned(
        &self,
        snapshot: &SnapshotRef,
        planned: Option<&ProcessHandle>,
    ) -> Result<ProcessHandle, SandboxAdapterError> {
        let handle = planned_or_new_vm_handle(RESTORED_VM_PREFIX, planned)?;
        verify_available(&self.config).await?;
        if snapshot.adapter_id != AdapterId::new(CLOUD_HYPERVISOR_ADAPTER_ID) {
            return Err(snapshot_failed(format!(
                "snapshot was produced by adapter `{}`, not cloud_hypervisor",
                snapshot.adapter_id
            )));
        }
        let restore_memory_mib = {
            let config_mib = read_cloud_hypervisor_snapshot_config_memory_mib(
                &self.config,
                &snapshot.snapshot_dir,
            )
            .await?;
            let marker_mib =
                read_committed_memory_snapshot_marker(&self.config, &snapshot.snapshot_dir).await?;
            resolve_restore_memory_mib_from_snapshot_metadata(
                config_mib,
                marker_mib,
                self.config.committed_memory_budget_mib.is_some()
                    || self.config.committed_memory_budget_config_error.is_some(),
            )?
        };

        // Before the reservation below, which a dropped future would leave behind.
        self.make_room_for_memory_mib(restore_memory_mib).await;

        // Snapshot-clone uniqueness gate: refuse to resume a snapshot that is
        // ALREADY live in another VM. CH resume preserves the guest's in-memory
        // identity/entropy (there is no VMGenID device to reseed a resumed
        // guest), so a second CONCURRENT restore would silently replicate the
        // guest's system UUID, entropy pool, and any baked-in secrets across two
        // live VMs. The per-restore scratch/console/socket isolation below covers
        // only HOST-side resources, not guest-internal identity. Sequential
        // restore-after-kill is fine (the prior VM is flagged `killed`); only
        // concurrently-live clones are refused.
        // The restored handle id is known EARLY so the clone-safety check and the
        // reservation are ATOMIC under one lock acquisition: otherwise two
        // concurrent restore() calls of the same snapshot could both pass the
        // check before either records its handle (TOCTOU), defeating the gate.
        // ATOMIC clone-safety gate + reservation under one lock (TOCTOU-safe):
        // refuse if the snapshot is already live in another VM, otherwise insert
        // a placeholder `restored_from` reservation so a concurrent restore of the
        // same snapshot sees a live clone and is refused. The placeholder is
        // promoted to the real PersistentVm on success, and REMOVED on every
        // failure path below (otherwise a failed restore would block the snapshot
        // forever).
        self.try_reserve_restore(&snapshot.snapshot_dir, handle.id)?;
        let mut memory_reservation = match self.reserve_committed_memory_mib(restore_memory_mib) {
            Ok(reservation) => reservation,
            Err(error) => {
                self.release_restore_reservation(handle.id);
                return Err(error);
            }
        };

        // Restore into a FULLY INDEPENDENT sandbox (Master Spec v02.187 §3.5.7
        // #7: a captured state is "re-spawned … never mutated in place as
        // authority"). We do NOT restore from the snapshot dir directly and we
        // do NOT reuse the original VM's serial log:
        //   * Restoring from the snapshot dir made the dir the restored VM's
        //     scratch root, so kill() recursively deleted the snapshot —
        //     single-use capture + double-restore clobber.
        //   * Reusing the original's baked-in serial path tied the restored VM's
        //     console to the original's; killing the original unlinked it.
        // Instead, copy the snapshot into a per-restore scratch root, rewrite the
        // copy's CH console log + serial agent socket to restore-owned paths, and
        // restore from the COPY. The original snapshot is left intact and
        // re-restorable, and the restored VM owns its own channel + scratch.
        // The root carries the handle's token, so a later backend can find it.
        let restore_root = match self.detached_vm_root(&handle) {
            Ok(root) => root,
            Err(error) => {
                self.release_restore_reservation(handle.id);
                return Err(error);
            }
        };
        let mut registration_rollback = match PersistentRegistrationRollback::new(
            self.clone(),
            handle.id,
            restore_root.clone(),
        ) {
            Ok(rollback) => rollback,
            Err(error) => {
                self.release_restore_reservation(handle.id);
                return Err(error);
            }
        };
        let restore_serial = format!("{restore_root}/serial.log");
        let restore_agent_socket = format!("{restore_root}/agent.sock");
        let restore_config = format!("{restore_root}/config.json");
        let api_socket = format!("{restore_root}/ch.sock");

        if let Err(error) =
            create_owned_vm_root(&self.config, &restore_root, &self.owner_token).await
        {
            let _ = remove_wsl_path(&self.config, &restore_root).await;
            self.release_restore_reservation(handle.id);
            return Err(error);
        }

        // New snapshots contain a serial socket for the command agent plus a
        // console file for observations. Older wave-1 snapshots only contain a
        // file-backed serial log; preserve that shape so restore stays backward
        // compatible and persistent exec fails closed on old handles rather than
        // pretending an agent exists.
        let prep = run_wsl_sh(
            &self.config,
            &format!(
                "set -e; cp -a {src}/. {root}/; \
                 test -f {cfg} || {{ echo HSK_NO_CONFIG; exit 1; }}; \
                 if command -v jq >/dev/null 2>&1; then \
                   if jq -e '.serial.socket? // empty' {cfg} >/dev/null; then has_agent=1; else has_agent=0; fi; \
                   jq --arg ser {ser} --arg agent {agent} 'if (.serial.socket? // null) != null then del(.serial.file) | .serial.socket=$agent | .console.file=$ser else .serial.file=$ser end' {cfg} > {cfg}.tmp && mv {cfg}.tmp {cfg}; \
                 elif command -v python3 >/dev/null 2>&1; then \
                   has_agent=$(python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); serial=d.setdefault(\"serial\",{{}}); has=1 if serial.get(\"socket\") else 0; (serial.pop(\"file\",None), serial.__setitem__(\"socket\",sys.argv[2]), d.setdefault(\"console\",{{}}).__setitem__(\"file\",sys.argv[3])) if has else serial.__setitem__(\"file\",sys.argv[3]); json.dump(d,open(sys.argv[1],\"w\")); print(has)' {cfg} {agent} {ser}); \
                 else echo HSK_NO_JSON_TOOL; exit 1; fi; \
                 echo HSK_RESTORE_AGENT_SOCKET=$has_agent; \
                 echo HSK_RESTORE_PREP_OK",
                root = sh_quote_wsl(&restore_root),
                src = sh_quote_wsl(&snapshot.snapshot_dir),
                cfg = sh_quote_wsl(&restore_config),
                ser = sh_quote_wsl(&restore_serial),
                agent = sh_quote_wsl(&restore_agent_socket),
            ),
            self.config.command_timeout_ms,
        )
        .await;
        let prep = match prep {
            Ok(prep) => prep,
            Err(error) => {
                let _ = remove_wsl_path(&self.config, &restore_root).await;
                self.release_restore_reservation(handle.id);
                return Err(error);
            }
        };
        if !String::from_utf8_lossy(&prep.stdout).contains("HSK_RESTORE_PREP_OK") {
            let _ = remove_wsl_path(&self.config, &restore_root).await;
            self.release_restore_reservation(handle.id);
            return Err(snapshot_failed(format!(
                "failed to prepare independent restore copy from `{}` (exit {}): {}",
                snapshot.snapshot_dir,
                prep.exit_code,
                prep.stderr_text()
            )));
        }
        let restore_has_agent_socket =
            String::from_utf8_lossy(&prep.stdout).contains("HSK_RESTORE_AGENT_SOCKET=1");
        let warm_agent_guest_path =
            match read_warm_agent_snapshot_marker(&self.config, &snapshot.snapshot_dir).await {
                Ok(path) => path,
                Err(error) => {
                    let _ = remove_wsl_path(&self.config, &restore_root).await;
                    self.release_restore_reservation(handle.id);
                    return Err(error);
                }
            };
        if warm_agent_guest_path.is_some() && !restore_has_agent_socket {
            let _ = remove_wsl_path(&self.config, &restore_root).await;
            self.release_restore_reservation(handle.id);
            return Err(snapshot_failed(
                "warm-agent snapshot marker exists but restored snapshot config has no serial agent socket",
            ));
        }

        let restore_args = vec![
            "-d".to_string(),
            self.config.distro.clone(),
            "-e".to_string(),
            self.config.ch_bin.clone(),
            "--api-socket".to_string(),
            api_socket.clone(),
            "--restore".to_string(),
            format!("source_url=file://{restore_root},resume=true"),
        ];

        let child = match spawn_persistent_child(self.config.wsl_exe(), &restore_args) {
            Ok(child) => child,
            Err(error) => {
                let _ = remove_wsl_path(&self.config, &restore_root).await;
                self.release_restore_reservation(handle.id);
                return Err(error);
            }
        };
        registration_rollback.retain_child(child);

        // Wait for the restored VM's API socket to appear (proves CH came up).
        // On timeout the rollback ends the VM first and then removes the restore
        // root: without its root the VM would lose the record of its owner.
        let boot_timeout_ms = self.config.boot_timeout_ms();
        if let Err(error) = wait_for_wsl_path(&self.config, &api_socket, boot_timeout_ms).await {
            self.release_restore_reservation(handle.id);
            return Err(error);
        }
        if restore_has_agent_socket {
            if let Err(error) =
                wait_for_wsl_path(&self.config, &restore_agent_socket, boot_timeout_ms).await
            {
                self.release_restore_reservation(handle.id);
                return Err(error);
            }
        }

        // The restored VM owns its private restore root (the snapshot COPY) as
        // its scratch + console. kill() reclaims only this copy, never the
        // original snapshot, so the capture stays re-restorable and two restores
        // from one snapshot are fully independent.
        let vm = PersistentVm {
            api_socket,
            agent_socket: if restore_has_agent_socket {
                restore_agent_socket
            } else {
                String::new()
            },
            serial_log: restore_serial,
            vm_root: restore_root,
            warm_agent_guest_path,
        };

        // Register handle state FIRST (fallible std-lock), then park the retained
        // child — same ordering rationale as spawn_persistent: never strand a
        // live CH child without a reachable `handles` entry on a poisoned lock.
        let mut state = HandleState::default();
        state.persistent = Some(vm);
        // Record the source snapshot so the clone-safety gate refuses a second
        // concurrent restore of the same snapshot; kill() flags this handle
        // `killed`, which releases the snapshot for a subsequent sequential restore.
        state.restored_from = Some(snapshot.snapshot_dir.clone());
        state.committed_memory_mib = restore_memory_mib;
        self.handles
            .lock()
            .map_err(|error| snapshot_failed(format!("handle registry poisoned: {error}")))?
            .insert(handle.id, state);
        self.commit_persistent_registration(
            handle.id,
            &mut memory_reservation,
            &mut registration_rollback,
        )
        .await;

        Ok(handle)
    }

    async fn warm_agent_transport(
        &self,
        handle: &ProcessHandle,
    ) -> Result<Arc<dyn WarmAgentTransport>, SandboxAdapterError> {
        self.ensure_handle(handle)?;
        let (vm, restored_from) = self
            .handles
            .lock()
            .map_err(|error| spawn_failed(format!("handle registry poisoned: {error}")))?
            .get(&handle.id)
            .and_then(|state| {
                state
                    .persistent
                    .clone()
                    .map(|vm| (vm, state.restored_from.clone()))
            })
            .ok_or_else(|| {
                spawn_failed(
                    "Cloud Hypervisor warm-agent transport requires a persistent VM handle",
                )
            })?;
        let restored_warm_handle = restored_from.is_some()
            && vm.warm_agent_guest_path.is_some()
            && !vm.agent_socket.trim().is_empty();
        if !restored_warm_handle {
            let status = self.warm_agent_status();
            if !status.warm_agent_supported || !status.live_token_stream_supported {
                let unavailable_detail = status
                    .unavailable_reason
                    .clone()
                    .unwrap_or_else(warm_agent_unavailable_detail);
                return Err(spawn_failed(format!(
                    "Cloud Hypervisor warm-agent transport unavailable: required_transport={}, \
                     persistent_exec_supported={}, warm_agent_supported={}, \
                     live_token_stream_supported={}, {}",
                    status.required_transport,
                    status.persistent_exec_supported,
                    status.warm_agent_supported,
                    status.live_token_stream_supported,
                    unavailable_detail
                )));
            }
        }
        if vm.agent_socket.trim().is_empty() {
            return Err(spawn_failed(
                "Cloud Hypervisor warm-agent transport requires a non-empty serial agent socket",
            ));
        }
        let Some(_guest_path) = vm.warm_agent_guest_path.as_deref() else {
            return Err(spawn_failed(
                "Cloud Hypervisor warm-agent transport requires a persistent VM handle booted or restored with hsk.warm_agent",
            ));
        };
        Ok(Arc::new(CloudHypervisorSerialWarmAgentTransport {
            config: self.config.clone(),
            agent_socket: vm.agent_socket,
            vm_root: vm.vm_root,
            handle_id: handle.id,
            serial_lock: self.persistent_exec_lock_for(handle.id)?,
            bridge: self.warm_agent_bridge_for(handle.id)?,
        }))
    }

    fn capabilities(&self) -> AdapterCapabilities {
        let warm_agent_supported = self.warm_agent_status().warm_agent_supported;
        AdapterCapabilities {
            adapter_id: AdapterId::new(CLOUD_HYPERVISOR_ADAPTER_ID),
            runtime_available: true,
            filesystem_isolation_strength: IsolationStrength::VeryStrong,
            network_isolation_strength: IsolationStrength::VeryStrong,
            gpu_passthrough: GpuPassthrough::None,
            stdio_throughput_class: ThroughputClass::Low,
            win32_native_fidelity: false,
            cross_machine_portable: true,
            isolation_tier: IsolationTier::Tier3Microvm,
            requires_nested_virt: true,
            // The persistent-VM model implements real pause+snapshot+restore via
            // Cloud Hypervisor + ch-remote (Master Spec v02.187 §3.5.7 #7).
            supports_snapshot: true,
            // Persistent exec is served by the busybox serial-socket command
            // agent. Warm-model RPC and live token streaming still require a
            // resident model-serving guest agent/image. Operators opt into that
            // path by configuring HANDSHAKE_CH_WARM_AGENT_HOST_PATH; without it
            // the adapter advertises only the generic command channel.
            supports_persistent_exec: true,
            supports_warm_agent: warm_agent_supported,
            supports_live_token_stream: warm_agent_supported,
        }
    }
}

/// Joined command line + env-overlay exports for one guest command.
fn build_command_line(cmd: &Command) -> String {
    let mut prefix = String::new();
    for (key, value) in &cmd.env_overlay {
        // POSIX export so the value reaches the command's environment inside the
        // busybox guest shell.
        prefix.push_str(&format!("export {key}={}; ", shell_quote(value)));
    }
    let joined = cmd
        .argv
        .iter()
        .map(|arg| shell_quote(arg))
        .collect::<Vec<_>>()
        .join(" ");
    format!("{prefix}{joined}")
}

/// Minimal POSIX single-quote escaping so argv tokens survive the guest shell.
fn shell_quote(value: &str) -> String {
    if value.is_empty() {
        return "''".to_string();
    }
    if value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | ':' | '=' | ','))
    {
        return value.to_string();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn memory_mib_from_limits(limits: &ResourceLimits, default_mib: u32) -> u32 {
    const MIB: u64 = 1024 * 1024;
    limits
        .memory_bytes
        .filter(|bytes| *bytes > 0)
        .map(|bytes| bytes.saturating_add(MIB - 1) / MIB)
        .map(|mib| mib.clamp(1, u64::from(u32::MAX)) as u32)
        .unwrap_or(default_mib.max(1))
}

fn append_balloon_args(
    args: &mut Vec<String>,
    memory_mib: u32,
    balloon: &CloudHypervisorBalloonConfig,
) -> Result<(), SandboxAdapterError> {
    let Some(size_mib) = balloon.size_mib() else {
        return Ok(());
    };
    if size_mib > memory_mib {
        return Err(spawn_failed(format!(
            "cloud_hypervisor balloon size {size_mib}M exceeds guest memory {memory_mib}M; \
             refusing invalid --balloon configuration"
        )));
    }
    args.push("--balloon".to_string());
    args.push(format!(
        "size={size_mib}M,deflate_on_oom={},free_page_reporting={}",
        on_off(balloon.deflate_on_oom()),
        on_off(balloon.free_page_reporting())
    ));
    Ok(())
}

fn on_off(value: bool) -> &'static str {
    if value {
        "on"
    } else {
        "off"
    }
}

const CH_RATE_LIMIT_REFILL_TIME_MS: u64 = 1_000;

#[derive(Debug, Clone, PartialEq, Eq)]
struct CloudHypervisorRateLimiterArgs {
    disk: Option<String>,
    net: Option<String>,
}

fn ch_token_bucket_arg(bytes_per_sec: u64, scope: &str) -> Result<String, SandboxAdapterError> {
    if bytes_per_sec == 0 {
        return Err(spawn_failed(format!(
            "cloud_hypervisor {scope} bandwidth limit must be greater than zero bytes/sec; \
             use None to leave the device unlimited"
        )));
    }
    Ok(format!(
        "bw_size={bytes_per_sec},bw_one_time_burst={bytes_per_sec},bw_refill_time={CH_RATE_LIMIT_REFILL_TIME_MS}"
    ))
}

fn cloud_hypervisor_rate_limiter_args(
    limits: &ResourceLimits,
) -> Result<CloudHypervisorRateLimiterArgs, SandboxAdapterError> {
    let disk = match (
        limits.disk_read_bytes_per_sec,
        limits.disk_write_bytes_per_sec,
    ) {
        (None, None) => None,
        (Some(read), Some(write)) if read == write => {
            Some(ch_token_bucket_arg(read, "disk read/write")?)
        }
        (Some(_), Some(_)) => {
            return Err(spawn_failed(
                "cloud_hypervisor virtio-block exposes one shared bandwidth token bucket; \
                 asymmetric ResourceLimits disk_read_bytes_per_sec and \
                 disk_write_bytes_per_sec cannot be enforced without silently weakening one side",
            ));
        }
        (Some(_), None) | (None, Some(_)) => {
            return Err(spawn_failed(
                "cloud_hypervisor virtio-block exposes one shared bandwidth token bucket; \
                 set both disk_read_bytes_per_sec and disk_write_bytes_per_sec to the same \
                 value or leave both unset",
            ));
        }
    };
    let net = limits
        .net_bandwidth_bytes_per_sec
        .map(|bytes_per_sec| ch_token_bucket_arg(bytes_per_sec, "network"))
        .transpose()?;
    Ok(CloudHypervisorRateLimiterArgs { disk, net })
}

fn validate_supported_resource_limits(limits: &ResourceLimits) -> Result<(), SandboxAdapterError> {
    let rate_limits = cloud_hypervisor_rate_limiter_args(limits)?;
    if rate_limits.disk.is_some() || rate_limits.net.is_some() {
        return Err(spawn_failed(
            "cloud_hypervisor ResourceLimits disk/net bytes-per-second token-bucket limits map \
             to CH device bw_size/bw_refill_time arguments, but this direct-initramfs adapter \
             path currently boots with no virtio-block or virtio-net device to attach them to; \
             refusing to silently ignore requested per-device rate limits",
        ));
    }
    Ok(())
}

/// Static config refusal on the ephemeral per-exec path: a typed idle timeout is honored only
/// by the persistent VM model, so it is refused instead of being silently ignored. `spawn`
/// applies it after the runtime availability probe (admission order unchanged).
fn ephemeral_idle_timeout_refusal(spec: &ProcessSpec) -> Result<(), SandboxAdapterError> {
    if spec.idle_timeout_ms.is_some() {
        return Err(spawn_failed(
            "ProcessSpec.idle_timeout_ms requires hsk.sandbox.mode=persistent on \
             cloud_hypervisor; refusing to silently ignore a typed idle timeout on \
             the ephemeral per-exec path",
        ));
    }
    Ok(())
}

fn persistent_idle_timeout_ms(spec: &ProcessSpec) -> Result<Option<u64>, SandboxAdapterError> {
    match spec.idle_timeout_ms {
        Some(0) => Err(spawn_failed(
            "ProcessSpec.idle_timeout_ms must be greater than zero when set; use None to disable \
             persistent VM idle auto-reaping",
        )),
        Some(value) => Ok(Some(value)),
        None => Ok(spec
            .metadata
            .get(SANDBOX_IDLE_TIMEOUT_METADATA_KEY)
            .and_then(|value| value.trim().parse::<u64>().ok())
            .filter(|value| *value > 0)),
    }
}

struct ParsedSerial {
    stdout: String,
    exit_code: i32,
}

/// Extract the text between `---HSK-BEGIN---` and `---HSK-END rc=N---` and parse
/// `N` as the guest command exit code.
fn parse_serial_markers(serial_text: &str) -> Option<ParsedSerial> {
    let begin = serial_text.find(HSK_BEGIN_MARKER)?;
    let after_begin = begin + HSK_BEGIN_MARKER.len();
    let rel_end = serial_text[after_begin..].find(HSK_END_PREFIX)?;
    let end = after_begin + rel_end;

    let body = &serial_text[after_begin..end];
    // Drop the single newline that follows the BEGIN marker line.
    let stdout = body
        .strip_prefix("\r\n")
        .or_else(|| body.strip_prefix('\n'))
        .unwrap_or(body);
    let stdout = stdout.trim_end_matches(['\r', '\n']).to_string();

    let after_prefix = &serial_text[end + HSK_END_PREFIX.len()..];
    let code_str = after_prefix
        .find(HSK_END_SUFFIX)
        .map(|idx| &after_prefix[..idx])?;
    let exit_code = code_str.trim().parse::<i32>().ok()?;

    Some(ParsedSerial { stdout, exit_code })
}

/// The hypervisor of a VM is recognised by the resolved path of its executable,
/// so a name relative to some working directory would make every VM impossible
/// to identify and to end. Refuse it before the first VM starts.
fn require_absolute_ch_bin(ch_bin: &str) -> Result<(), SandboxAdapterError> {
    if ch_bin.starts_with('/') || below_unresolved_sandbox_root(ch_bin).is_some() {
        return Ok(());
    }
    Err(unavailable(format!(
        "HANDSHAKE_CH_BIN must be the absolute path of cloud-hypervisor inside WSL, got `{ch_bin}` \
         (without it the path follows {SANDBOX_ROOT_ENV})"
    )))
}

/// What one probe says about the prerequisites inside WSL.
#[derive(Debug, PartialEq, Eq)]
enum PrerequisiteState {
    Ready,
    /// Everything is there except a usable `/dev/kvm`.
    KvmPending,
    Missing,
}

fn prerequisite_state(exit_code: i32, stdout: &str) -> PrerequisiteState {
    let has_marker = |marker: &str| stdout.lines().any(|line| line.trim() == marker);
    let static_ready = ["CH_BIN=1", "CH_KERNEL=1", "CH_INITRAMFS=1"]
        .into_iter()
        .all(has_marker);
    if exit_code != 0 || !static_ready {
        PrerequisiteState::Missing
    } else if has_marker("CH_KVM_READ=1") && has_marker("CH_KVM_WRITE=1") {
        PrerequisiteState::Ready
    } else {
        PrerequisiteState::KvmPending
    }
}

/// `wsl.exe` works and the configured distro is registered.
async fn verify_distro(config: &CloudHypervisorConfig) -> Result<(), SandboxAdapterError> {
    let distros = run_host_command(
        config.wsl_exe(),
        &["-l".to_string(), "-q".to_string()],
        None,
        Some(config.probe_timeout_ms()),
        Uuid::nil(),
    )
    .await
    .map_err(|error| unavailable(format!("wsl.exe unavailable: {error}")))?;
    if distros.exit_code != 0 {
        return Err(unavailable(format!(
            "`wsl -l -q` failed: {}",
            distros.stderr_text()
        )));
    }
    let distro_text = decode_wsl_output(&distros.stdout);
    let distro_present = distro_text
        .lines()
        .map(|line| line.trim().trim_matches('\0').trim())
        .any(|line| line.eq_ignore_ascii_case(config.distro()));
    if !distro_present {
        return Err(unavailable(format!(
            "WSL distro `{}` is not registered (found: {})",
            config.distro(),
            distro_text.replace(['\r', '\n', '\0'], " ").trim()
        )));
    }

    Ok(())
}

/// Find the sandbox root of an installation that names none: only
/// `handshake-sandbox` in the home directory of the WSL user. A program from the
/// home directory of another user is never chosen; such folders are only listed
/// for the refusal. The Windows profile of the backend is no path in WSL.
fn find_sandbox_root_script() -> String {
    format!(
        "root=\"${{HOME:+$HOME/{SANDBOX_DIR_NAME}}}\"; \
         printf 'HSK_SANDBOX_ROOT=%s\\n' \"$root\"; \
         if [ -n \"$root\" ] && [ -x \"$root/bin/cloud-hypervisor\" ]; then \
           echo HSK_SANDBOX_CH=1; \
         else \
           for d in /home/*/{SANDBOX_DIR_NAME}; do \
             if [ -d \"$d\" ] && [ \"$d\" != \"$root\" ]; then \
               printf 'HSK_SANDBOX_OTHER=%s\\n' \"$d\"; \
             fi; \
           done; \
         fi"
    )
}

/// `holds_ch_bin` is false when `HANDSHAKE_CH_BIN` names the hypervisor, so the
/// root need not hold one.
fn sandbox_root_from_probe(
    output: &CliOutput,
    holds_ch_bin: bool,
) -> Result<String, SandboxAdapterError> {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let root = stdout
        .lines()
        .find_map(|line| line.strip_prefix("HSK_SANDBOX_ROOT="))
        .filter(|root| output.exit_code == 0 && root.starts_with('/'));
    let Some(root) = root else {
        return Err(unavailable(format!(
            "the home directory in WSL is unknown (exit {}): {}; \
             set {SANDBOX_ROOT_ENV} to the folder that holds `bin/cloud-hypervisor`",
            output.exit_code,
            output.stderr_text()
        )));
    };
    if holds_ch_bin && !stdout.lines().any(|line| line == "HSK_SANDBOX_CH=1") {
        let others = stdout
            .lines()
            .filter_map(|line| line.strip_prefix("HSK_SANDBOX_OTHER="))
            .collect::<Vec<_>>();
        let others = if others.is_empty() {
            String::new()
        } else {
            format!(" (found but not used: {})", others.join(", "))
        };
        return Err(unavailable(format!(
            "`{root}` in WSL holds no executable `bin/cloud-hypervisor`; \
             set {SANDBOX_ROOT_ENV} to the folder that does{others}"
        )));
    }
    Ok(root.to_string())
}

async fn verify_available(config: &CloudHypervisorConfig) -> Result<(), SandboxAdapterError> {
    require_absolute_ch_bin(config.ch_bin())?;
    // 1. wsl.exe + distro registered.
    verify_distro(config).await?;

    // 2. ch binary, kernel and initramfs all exist inside WSL, and 3.
    // /dev/kvm is readable+writable. One WSL call, but one marker per
    // prerequisite: a short-circuit `test` chain cannot name what is missing.
    let availability_timeout_ms = config.boot_timeout_ms();
    let probe_script = format!(
        "if test -x {bin}; then echo CH_BIN=1; else echo CH_BIN=0; fi; \
         if test -f {kernel}; then echo CH_KERNEL=1; else echo CH_KERNEL=0; fi; \
         if test -f {initramfs}; then echo CH_INITRAMFS=1; else echo CH_INITRAMFS=0; fi; \
         if test -r /dev/kvm; then echo CH_KVM_READ=1; else echo CH_KVM_READ=0; fi; \
         if test -w /dev/kvm; then echo CH_KVM_WRITE=1; else echo CH_KVM_WRITE=0; fi; \
         id; ls -ln /dev/kvm 2>&1 || true",
        bin = sh_quote_wsl(config.ch_bin()),
        kernel = sh_quote_wsl(config.kernel()),
        initramfs = sh_quote_wsl(config.initramfs()),
    );
    let probe_started = Instant::now();
    let elapsed = || {
        probe_started
            .elapsed()
            .as_millis()
            .min(u128::from(u64::MAX)) as u64
    };
    let mut attempts = 0_u32;
    loop {
        attempts = attempts.saturating_add(1);
        let remaining_ms = availability_timeout_ms.saturating_sub(elapsed()).max(1);
        let probe = run_wsl_sh(config, &probe_script, remaining_ms)
            .await
            .map_err(|error| unavailable(format!("wsl artifact probe failed: {error}")))?;
        let probe_stdout = String::from_utf8_lossy(&probe.stdout);
        let state = prerequisite_state(probe.exit_code, &probe_stdout);
        let elapsed_ms = elapsed();
        match state {
            PrerequisiteState::Ready => return Ok(()),
            // WSL can return from its first cold-boot command before udev has
            // materialized /dev/kvm. Poll only that proven transient condition;
            // a missing artifact stays an immediate refusal.
            PrerequisiteState::KvmPending if elapsed_ms < availability_timeout_ms => {
                let sleep_ms = availability_timeout_ms
                    .saturating_sub(elapsed_ms)
                    .min(PERSISTENT_POLL_INTERVAL_MS);
                tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
            }
            PrerequisiteState::KvmPending | PrerequisiteState::Missing => {
                return Err(unavailable(format!(
                    "Cloud Hypervisor prerequisites missing in WSL distro `{}` (ch_bin={}, kernel={}, initramfs={}, /dev/kvm rw; paths follow {SANDBOX_ROOT_ENV} or HANDSHAKE_CH_*): attempts={attempts}, elapsed_ms={elapsed_ms}, exit_code={}, stdout={probe_stdout:?}, stderr={}",
                    config.distro(),
                    config.ch_bin(),
                    config.kernel(),
                    config.initramfs(),
                    probe.exit_code,
                    probe.stderr_text()
                )));
            }
        }
    }
}

async fn read_serial_log(config: &CloudHypervisorConfig, serial_log: &str) -> Option<Vec<u8>> {
    let output = run_host_command(
        config.wsl_exe(),
        &[
            "-d".to_string(),
            config.distro().to_string(),
            "-e".to_string(),
            "cat".to_string(),
            serial_log.to_string(),
        ],
        None,
        Some(PROBE_TIMEOUT_MS),
        Uuid::nil(),
    )
    .await
    .ok()?;
    if output.exit_code != 0 {
        return None;
    }
    Some(output.stdout.to_vec())
}

/// Best-effort `ch-remote resume` of a persistent VM that a failed snapshot
/// attempt left paused, so a failed capture does not wedge the source VM in the
/// paused state. Errors are ignored (the VM may already be gone or never paused).
async fn best_effort_resume(config: &CloudHypervisorConfig, api_socket: &str) {
    let _ = run_host_command(
        config.wsl_exe(),
        &ch_remote_args(config, api_socket, &["resume".to_string()]),
        None,
        Some(PROBE_TIMEOUT_MS),
        Uuid::nil(),
    )
    .await;
}

async fn resume_after_successful_snapshot(
    config: &CloudHypervisorConfig,
    api_socket: &str,
    snapshot_dir: &str,
) -> Result<(), SandboxAdapterError> {
    let resume = match run_host_command(
        config.wsl_exe(),
        &ch_remote_args(config, api_socket, &["resume".to_string()]),
        None,
        Some(PROBE_TIMEOUT_MS),
        Uuid::nil(),
    )
    .await
    {
        Ok(output) => output,
        Err(error) => {
            let _ = remove_wsl_path(config, snapshot_dir).await;
            return Err(snapshot_failed(format!(
                "ch-remote resume after snapshot failed for source VM; removed snapshot dir \
                 `{snapshot_dir}` because the live handle cannot be proven usable: {error}"
            )));
        }
    };
    if resume.exit_code != 0 {
        let _ = remove_wsl_path(config, snapshot_dir).await;
        return Err(snapshot_failed(format!(
            "ch-remote resume after snapshot failed (exit {}): {}; removed snapshot dir \
             `{snapshot_dir}` because the live handle cannot be proven usable",
            resume.exit_code,
            resume.stderr_text()
        )));
    }
    Ok(())
}

/// Waits for one step of an exec, but not after a kill of its handle.
async fn until_stopped<T>(
    stop: &mut watch::Receiver<bool>,
    step: impl Future<Output = Result<T, SandboxAdapterError>> + Send,
) -> Result<T, SandboxAdapterError> {
    let stopped = async {
        let _ = stop.wait_for(|stop| *stop).await;
    };
    tokio::select! {
        result = step => result,
        () = stopped => Err(exec_killed()),
    }
}

fn exec_killed() -> SandboxAdapterError {
    spawn_failed("the exec was ended by a kill of its sandbox")
}

/// Whether an exec ended only because its sandbox was killed.
pub(crate) fn is_exec_killed(error: &SandboxAdapterError) -> bool {
    *error == exec_killed()
}

/// The VM program ended without a framed result. Its own text stays out of the
/// error: the program's arguments hold the command, and with it the prompt.
fn missing_serial_markers(boot: &CliOutput) -> SandboxAdapterError {
    spawn_failed(format!(
        "microVM serial output did not contain HSK markers (host ch exit {})",
        boot.exit_code
    ))
}

/// Recursively remove a WSL-side path. Best-effort.
async fn remove_wsl_path(config: &CloudHypervisorConfig, path: &str) -> bool {
    run_wsl_sh(
        config,
        &format!("rm -rf {}", sh_quote_wsl(path)),
        PROBE_TIMEOUT_MS,
    )
    .await
    .map(|output| output.exit_code == 0)
    .unwrap_or(false)
}

/// `ch-remote resume` whose result is reported: a cancellation rollback only
/// removes the snapshot residue once the paused source VM is proven resumed.
async fn resume_source_vm(config: &CloudHypervisorConfig, api_socket: &str) -> bool {
    run_host_command(
        config.wsl_exe(),
        &ch_remote_args(config, api_socket, &["resume".to_string()]),
        None,
        Some(PROBE_TIMEOUT_MS),
        Uuid::nil(),
    )
    .await
    .map(|output| output.exit_code == 0)
    .unwrap_or(false)
}

/// Bounded reclaim of a cancelled spawn/restore root: prove that no Cloud
/// Hypervisor process still runs on exactly this root, then remove it
/// (WP-1 98efa4d0 sandbox/cloud_hypervisor/adapter.rs:3577-3594).
async fn reclaim_cancelled_vm_root_bounded(config: &CloudHypervisorConfig, vm_root: &str) -> bool {
    let script = detached_vm_reclaim_script(config.ch_bin(), vm_root, Signal::Kill, None);
    for _ in 0..3 {
        if let Ok(output) = run_wsl_sh(config, &script, PROBE_TIMEOUT_MS).await {
            if detached_reclaim_outcome(vm_root, &output).is_ok() {
                return true;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

/// Create a VM root that carries its owner markers from the moment it is
/// visible under its name: no sweep ever sees it without them.
async fn create_owned_vm_root(
    config: &CloudHypervisorConfig,
    vm_root: &str,
    owner_token: &str,
) -> Result<(), SandboxAdapterError> {
    let output = run_wsl_sh(
        config,
        &create_owned_vm_root_script(vm_root, VmRootOwner::this_process(), owner_token),
        PROBE_TIMEOUT_MS,
    )
    .await?;
    if output.exit_code != 0
        || !String::from_utf8_lossy(&output.stdout).contains("HSK_OWNER_MARKER_OK")
    {
        return Err(spawn_failed(format!(
            "failed to create VM root `{vm_root}` with its owner markers: {}",
            output.stderr_text()
        )));
    }
    Ok(())
}

fn create_owned_vm_root_script(vm_root: &str, owner: VmRootOwner, owner_token: &str) -> String {
    let (parent, name) = vm_root.rsplit_once('/').unwrap_or((".", vm_root));
    let staging = format!("{parent}/{VM_ROOT_STAGING_PREFIX}{name}");
    format!(
        "set -e; mkdir -p {staging}; printf '%s\\n' {owner} > {pid_marker}; \
         printf '%s\\n' {token} > {token_marker}; \
         if ! mv -T {staging} {root}; then rm -rf {staging}; exit 1; fi; \
         echo HSK_OWNER_MARKER_OK",
        owner = sh_quote_wsl(&owner.to_marker()),
        pid_marker = sh_quote_wsl(&format!("{staging}/{VM_ROOT_OWNER_PID_FILE}")),
        token = sh_quote_wsl(owner_token),
        token_marker = sh_quote_wsl(&format!("{staging}/{VM_ROOT_OWNER_TOKEN_FILE}")),
        staging = sh_quote_wsl(&staging),
        root = sh_quote_wsl(vm_root),
    )
}

/// Shell function `read_marker DIR`: sets `owner` and `token` to the markers of
/// DIR, to nothing when absent and to `?` when unreadable or malformed.
const READ_VM_ROOT_MARKER: &str = "\
    read_marker() { \
      owner=''; token=''; \
      if [ -e \"$1/.hsk-owner-pid\" ]; then \
        owner=$(cat \"$1/.hsk-owner-pid\" 2>/dev/null) || owner='?'; \
        case \"$owner\" in ''|*[!0-9\\ ]*) owner='?';; esac; \
      fi; \
      if [ -e \"$1/.hsk-owner-token\" ]; then \
        token=$(cat \"$1/.hsk-owner-token\" 2>/dev/null) || token='?'; \
        case \"$token\" in ''|*[!0-9a-f-]*) token='?';; esac; \
      fi; \
    }";

/// Lists every VM root as `STATUS<TAB>OWNER<TAB>TOKEN<TAB>ROOT<NUL>`. `LIVE_CH`
/// means a process still names the root's API socket or initramfs in its argv,
/// `UNKNOWN_CH` that none was found, but not every process could be read.
fn discover_orphan_vm_dirs_script(work_dir: &str, owner_token: &str) -> String {
    format!(
        "for tool in cat tr grep; do command -v \"$tool\" >/dev/null 2>&1 || exit 40; done; \
         {READ_VM_ROOT_MARKER}; \
         args=$(self=''; unread=''; for p in /proc/[0-9]*; do \
             if [ \"$p\" = \"/proc/$$\" ]; then self=1; fi; \
             tr '\\000' '\\n' 2>/dev/null <\"$p/cmdline\" || \
             tr '\\000' '\\n' 2>/dev/null <\"$p/cmdline\" || [ ! -e \"$p\" ] || unread=1; \
           done; [ -n \"$self\" ] && [ -z \"$unread\" ]); all_read=$?; \
         [ -n \"$args\" ] || {{ echo 'process list is not readable' >&2; exit 40; }}; \
         for d in {wd}/persistent-* {wd}/restore-* {wd}/exec-* {wd}/{VM_ROOT_STAGING_PREFIX}*; do \
           [ -d \"$d\" ] || continue; \
           if [ \"$(cat \"$d/{token_file}\" 2>/dev/null)\" = {owner_token} ]; then continue; fi; \
           read_marker \"$d\"; \
           if printf '%s\\n' \"$args\" | grep -Fq -e \"/${{d##*/}}/ch.sock\" -e \"/${{d##*/}}/initramfs.cpio\"; \
           then status=LIVE_CH; elif [ \"$all_read\" -ne 0 ]; then status=UNKNOWN_CH; \
           else status=NO_CH; fi; \
           printf '%s\\t%s\\t%s\\t%s\\000' \"$status\" \"$owner\" \"$token\" \"$d\"; \
         done",
        wd = sh_quote_wsl(work_dir),
        token_file = VM_ROOT_OWNER_TOKEN_FILE,
        owner_token = sh_quote_wsl(owner_token),
    )
}

/// The owner markers of a VM root as `read_marker` reports them.
#[derive(Debug, Clone, PartialEq, Eq)]
struct VmRootMarker {
    owner: String,
    token: String,
}

/// The backend process that a VM root records as its owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VmRootOwner {
    pid: u32,
    /// `None` in roots of builds that recorded the PID alone.
    created_100ns: Option<u64>,
}

impl VmRootOwner {
    /// Read once: a query that fails only now and then must not make the marker
    /// of another adapter of this process look like an earlier process.
    fn this_process() -> Self {
        static THIS_PROCESS: std::sync::OnceLock<VmRootOwner> = std::sync::OnceLock::new();
        *THIS_PROCESS.get_or_init(|| {
            let pid = std::process::id();
            Self {
                pid,
                created_100ns: process_creation_time_100ns(pid).ok(),
            }
        })
    }

    fn to_marker(self) -> String {
        match self.created_100ns {
            Some(created) => format!("{} {created}", self.pid),
            None => self.pid.to_string(),
        }
    }

    fn from_marker(marker: &str) -> Option<Self> {
        let (pid, created) = match marker.split_once(' ') {
            Some((pid, created)) => (pid, Some(created.parse().ok()?)),
            None => (marker, None),
        };
        Some(Self {
            pid: pid.parse().ok()?,
            created_100ns: created,
        })
    }
}

/// What can be proven about the recorded owner of a VM root.
#[derive(Debug, PartialEq, Eq)]
enum VmRootOwnerState {
    Unrecorded,
    ThisProcess,
    Alive(u32),
    Dead,
    Unknown(String),
}

fn vm_root_owner_state<F>(owner: &str, current: VmRootOwner, owner_is_alive: F) -> VmRootOwnerState
where
    F: FnOnce(VmRootOwner) -> std::io::Result<bool>,
{
    if owner.is_empty() {
        return VmRootOwnerState::Unrecorded;
    }
    let Some(owner) = VmRootOwner::from_marker(owner) else {
        return VmRootOwnerState::Unknown(format!("invalid owner marker {owner:?}"));
    };
    if owner.pid == current.pid {
        // This process has the PID now, so any other generation of it has ended.
        return if owner == current || current.created_100ns.is_none() {
            VmRootOwnerState::ThisProcess
        } else {
            VmRootOwnerState::Dead
        };
    }
    match owner_is_alive(owner) {
        Ok(true) => VmRootOwnerState::Alive(owner.pid),
        Ok(false) => VmRootOwnerState::Dead,
        Err(error) => VmRootOwnerState::Unknown(format!(
            "cannot prove that owner PID {} is dead: {error}",
            owner.pid
        )),
    }
}

/// The VM roots of one discovery probe that no living backend uses.
#[derive(Debug, Default, PartialEq, Eq)]
struct VmRootSweep {
    /// No hypervisor runs on the root and its owner is dead or not recorded.
    orphans: Vec<(String, VmRootMarker)>,
    /// A hypervisor still runs or may run on the root, its owner is proven dead.
    abandoned: Vec<(String, VmRootMarker)>,
    /// A hypervisor runs or may run on the root and its owner cannot be determined.
    unidentified: Vec<String>,
    /// No hypervisor runs on the root, but its owner cannot be determined; with
    /// the reason.
    undecided: Vec<(String, String)>,
    /// Some process has the PID of the owner, but the root records no creation
    /// time that would tell the owner from a later process.
    alive_by_pid_alone: Vec<String>,
}

fn orphan_vm_dirs_from_probe<F>(
    probe: &[u8],
    work_dir: &str,
    live_vm_roots: &[String],
    current: VmRootOwner,
    owner_is_alive: F,
) -> Result<Vec<String>, SandboxAdapterError>
where
    F: FnMut(VmRootOwner) -> std::io::Result<bool>,
{
    let sweep =
        classify_vm_roots_from_probe(probe, work_dir, live_vm_roots, current, owner_is_alive)?;
    Ok(sweep.orphans.into_iter().map(|(root, _)| root).collect())
}

/// Only `<work_dir>/(persistent|restore|exec)-<32 hex>`, also under its staging
/// name, is a root this adapter ever creates; anything else is not ours.
fn is_vm_root_of(work_dir: &str, root: &str) -> bool {
    let Some(name) = root
        .strip_prefix(work_dir)
        .and_then(|rest| rest.strip_prefix('/'))
    else {
        return false;
    };
    let name = name.strip_prefix(VM_ROOT_STAGING_PREFIX).unwrap_or(name);
    ["persistent-", "restore-", "exec-"]
        .iter()
        .any(|kind| name.strip_prefix(kind).is_some_and(is_vm_token))
}

fn classify_vm_roots_from_probe<F>(
    probe: &[u8],
    work_dir: &str,
    live_vm_roots: &[String],
    current: VmRootOwner,
    mut owner_is_alive: F,
) -> Result<VmRootSweep, SandboxAdapterError>
where
    F: FnMut(VmRootOwner) -> std::io::Result<bool>,
{
    let staging_prefix = format!("{work_dir}/{VM_ROOT_STAGING_PREFIX}");
    let mut sweep = VmRootSweep::default();
    for record in probe.split(|byte| *byte == 0) {
        if record.is_empty() {
            continue;
        }
        let record = String::from_utf8_lossy(record);
        let mut fields = record.splitn(4, '\t');
        let (Some(status), Some(owner), Some(token), Some(root)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            return Err(unavailable(format!("invalid VM root record {record:?}")));
        };
        let live = match status {
            "LIVE_CH" | "UNKNOWN_CH" => true,
            "NO_CH" => false,
            _ => return Err(unavailable(format!("invalid VM root record {record:?}"))),
        };
        if !is_vm_root_of(work_dir, root) || live_vm_roots.iter().any(|live| live == root) {
            continue;
        }
        let marker = VmRootMarker {
            owner: owner.to_string(),
            token: token.to_string(),
        };
        let state = vm_root_owner_state(owner, current, &mut owner_is_alive);
        let staging = root.starts_with(&staging_prefix);
        let root = root.to_string();
        match (live, state) {
            (_, VmRootOwnerState::Alive(_))
                if !staging
                    && VmRootOwner::from_marker(owner)
                        .is_some_and(|owner| owner.created_100ns.is_none()) =>
            {
                sweep.alive_by_pid_alone.push(root);
            }
            // Also a second adapter of this process, whose VM may be starting.
            (_, VmRootOwnerState::Alive(_) | VmRootOwnerState::ThisProcess) => {}
            // Its creator has not written the marker yet.
            (_, VmRootOwnerState::Unrecorded) if staging => {}
            (false, VmRootOwnerState::Unknown(reason)) => sweep.undecided.push((root, reason)),
            (false, _) => sweep.orphans.push((root, marker)),
            (true, VmRootOwnerState::Dead) => sweep.abandoned.push((root, marker)),
            (true, _) => sweep.unidentified.push(root),
        }
    }
    Ok(sweep)
}

/// What a second sweep says against a restart cleanup. `rootless` is given for an ephemeral
/// handle, which names no root: any exec VM that nobody is known to own may be its VM, also one
/// whose folder is gone. Such a VM stays, so it refutes every cleanup of an ephemeral handle
/// until somebody ends it.
fn failures_of_cleanup(after: VmRootSweep, rootless: Option<Vec<String>>) -> Vec<String> {
    let is_exec = |root: &String| {
        root.rsplit('/')
            .next()
            .is_some_and(|name| name.starts_with("exec-"))
    };
    let left: Vec<String> = after
        .orphans
        .into_iter()
        .chain(after.abandoned)
        .map(|(root, _)| root)
        .collect();
    let mut failures = Vec::new();
    if !left.is_empty() {
        failures.push(format!("left orphan VM roots: {}", left.join(",")));
    }
    if let Some(rootless) = rootless {
        let running: Vec<String> = after
            .unidentified
            .into_iter()
            .chain(after.alive_by_pid_alone)
            .chain(rootless)
            .filter(is_exec)
            .collect();
        if !running.is_empty() {
            failures.push(format!(
                "a VM that nobody is known to own runs or may still run on {}. End it or the \
                 Handshake that started it, then repeat this",
                running.join(", ")
            ));
        }
    }
    failures
}

/// What a sweep leaves open for a start whose handle nobody recorded.
fn unclear_vm_roots(sweep: VmRootSweep, rootless: Vec<String>) -> Vec<String> {
    sweep
        .orphans
        .into_iter()
        .chain(sweep.abandoned)
        .map(|(root, _)| root)
        .chain(sweep.unidentified)
        .chain(sweep.undecided.into_iter().map(|(root, _)| root))
        .chain(sweep.alive_by_pid_alone)
        .chain(rootless)
        .collect()
}

/// Whether the recorded owner itself still runs. Another creation time under
/// its PID proves that it has ended. A refused query proves nothing and stays
/// an error, and a PID without a creation time counts as the owner while any
/// process has it: a VM of a living backend must never be touched.
fn vm_root_owner_is_alive(owner: VmRootOwner) -> std::io::Result<bool> {
    if let Some(recorded) = owner.created_100ns {
        match process_creation_time_100ns(owner.pid) {
            Ok(created) if created != recorded => return Ok(false),
            Ok(_) => {}
            // ERROR_INVALID_PARAMETER: no process has this PID.
            Err(error) if cfg!(windows) && error.raw_os_error() == Some(87) => return Ok(false),
            Err(error) => return Err(error),
        }
    }
    host_process_is_alive(owner.pid)
}

#[cfg(target_os = "windows")]
fn host_process_is_alive(pid: u32) -> std::io::Result<bool> {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, STILL_ACTIVE},
        System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
    };

    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        let error = std::io::Error::last_os_error();
        return if error.raw_os_error() == Some(87) {
            Ok(false)
        } else {
            Err(error)
        };
    }
    let mut exit_code = 0u32;
    let ok = unsafe { GetExitCodeProcess(process, &mut exit_code) };
    unsafe {
        let _ = CloseHandle(process);
    }
    if ok == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(exit_code == STILL_ACTIVE as u32)
    }
}

#[cfg(not(target_os = "windows"))]
fn host_process_is_alive(pid: u32) -> std::io::Result<bool> {
    match std::fs::metadata(format!("/proc/{pid}")) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

const PERSISTENT_VM_PREFIX: &str = "hsk-ch-persistent-";
const RESTORED_VM_PREFIX: &str = "hsk-ch-restored-";

/// The token of the handle also names the root, see `detached_vm_root`.
fn new_vm_handle(prefix: &str) -> ProcessHandle {
    ProcessHandle::new(
        AdapterId::new(CLOUD_HYPERVISOR_ADAPTER_ID),
        None,
        format!("{prefix}{}", Uuid::now_v7().simple()),
    )
}

fn planned_or_new_vm_handle(
    prefix: &str,
    planned: Option<&ProcessHandle>,
) -> Result<ProcessHandle, SandboxAdapterError> {
    let Some(planned) = planned else {
        return Ok(new_vm_handle(prefix));
    };
    if planned.adapter_id.as_str() != CLOUD_HYPERVISOR_ADAPTER_ID
        || !planned
            .sandbox_internal_id
            .strip_prefix(prefix)
            .is_some_and(is_vm_token)
    {
        return Err(spawn_failed(format!(
            "planned handle `{}` does not name a `{prefix}` VM",
            planned.sandbox_internal_id
        )));
    }
    Ok(planned.clone())
}

/// The token of a VM handle and of its root: 32 hex digits, nothing else.
fn is_vm_token(token: &str) -> bool {
    token.len() == 32 && token.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn vm_root_owner_script(vm_root: &str) -> String {
    format!(
        "{READ_VM_ROOT_MARKER}; read_marker {root}; \
         printf '%s\\t%s\\tHSK_OWNER_READ' \"$owner\" \"$token\"",
        root = sh_quote_wsl(vm_root),
    )
}

/// Refuse unless the recorded owner is this process, a proven-dead process, or
/// not recorded (the root is gone, or an older build made it).
fn check_vm_root_owner<F>(
    vm_root: &str,
    probe: &[u8],
    current: VmRootOwner,
    owner_is_alive: F,
) -> Result<VmRootMarker, SandboxAdapterError>
where
    F: FnOnce(VmRootOwner) -> std::io::Result<bool>,
{
    let probe = String::from_utf8_lossy(probe);
    let fields: Vec<&str> = probe.split('\t').collect();
    let [owner, token, "HSK_OWNER_READ"] = fields[..] else {
        return Err(unavailable(format!(
            "invalid owner record {probe:?} of VM root `{vm_root}`"
        )));
    };
    match vm_root_owner_state(owner, current, owner_is_alive) {
        VmRootOwnerState::Alive(pid) => Err(unavailable(format!(
            "VM root `{vm_root}` belongs to the live process {pid}; refusing to touch it"
        ))),
        VmRootOwnerState::Unknown(reason) => Err(unavailable(format!(
            "refusing to touch VM root `{vm_root}`: {reason}"
        ))),
        VmRootOwnerState::Unrecorded | VmRootOwnerState::ThisProcess | VmRootOwnerState::Dead => {
            Ok(VmRootMarker {
                owner: owner.to_string(),
                token: token.to_string(),
            })
        }
    }
}

/// Shell functions shared by the detached status and reclaim scripts; they
/// expect `bin`, `root`, `token_file` and `pid_file`. `is_vm` accepts a process
/// only when its argv names exactly this root AND its executable is the
/// configured Cloud Hypervisor. A hypervisor argv that names the VM without
/// both matches ends the script (exit 44) before anything is signalled. A process
/// that cannot be read is only noted by `find_vm`, so it keeps no VM that was found
/// from its signal; `all_read` then refuses to call a VM absent (exit 40). A process
/// list without the script itself is incomplete.
const DETACHED_VM_PRELUDE: &str = "\
    for tool in cat readlink tr grep sleep rm; do \
      command -v \"$tool\" >/dev/null 2>&1 || { echo \"missing tool: $tool\" >&2; exit 40; }; \
    done; \
    if [ -z \"$bin\" ] || [ ! -r /proc/self/cmdline ]; then \
      echo 'Cloud Hypervisor processes cannot be identified' >&2; exit 40; \
    fi; \
    name=${root##*/}; \
    read_args() { args=$(tr '\\000' '\\n' 2>/dev/null <\"/proc/$1/cmdline\"); }; \
    names_vm() { \
      if ! read_args \"$1\" && ! read_args \"$1\"; then \
        [ ! -e \"/proc/$1\" ] || unread=\"$unread $1\"; \
        return 1; \
      fi; \
      printf '%s\\n' \"$args\" | grep -Fq -e \"/$name/ch.sock\" -e \"/$name/initramfs.cpio\"; \
      case $? in 0) ;; 1) return 1;; *) echo 'grep failed' >&2; exit 40;; esac; \
      printf '%s\\n' \"$args\" | grep -Eq -e '^--(kernel|restore)$'; \
      case $? in 0) ;; 1) return 1;; *) echo 'grep failed' >&2; exit 40;; esac; \
    }; \
    is_vm() { \
      names_vm \"$1\" || return 1; \
      exe=$(readlink -f \"/proc/$1/exe\" 2>/dev/null); \
      case \"$exe\" in \"$bin\"|\"$bin (deleted)\") \
        if printf '%s\\n' \"$args\" | grep -Fxq -e \"$root/ch.sock\" -e \"$root/initramfs.cpio\"; \
        then return 0; fi;; \
      esac; \
      names_vm \"$1\" || return 1; \
      echo \"process $1 names VM $name but is not the configured Cloud Hypervisor on $root\" >&2; \
      exit 44; \
    }; \
    find_vm() { \
      pids=''; unread=''; self=''; \
      for proc in /proc/[0-9]*; do \
        if [ \"$proc\" = \"/proc/$$\" ]; then self=1; fi; \
        if is_vm \"${proc#/proc/}\"; then pids=\"$pids ${proc#/proc/}\"; fi; \
      done; \
      [ -n \"$self\" ] || unread=\"$unread $$\"; \
    }; \
    all_read() { \
      [ -n \"$unread\" ] || return 0; \
      echo \"processes that cannot be read:$unread\" >&2; exit 40; \
    }; \
    wait_end() { \
      left=$1; \
      while [ \"$left\" -gt 0 ]; do \
        alive=0; for pid in $pids; do if is_vm \"$pid\"; then alive=1; fi; done; \
        [ \"$alive\" -eq 0 ] && return 0; \
        left=$((left-1)); sleep 0.1; \
      done; \
      return 1; \
    }; \
    refuse_unrecorded_restore() { \
      case \"$name\" in restore-*) ;; *) return 0;; esac; \
      if [ -n \"$pids\" ] || [ -e \"$root\" ]; then return 0; fi; \
      own=$name; self=''; nl=$(printf '\\nx'); nl=${nl%x}; \
      for proc in /proc/[0-9]*; do \
        pid=${proc#/proc/}; if [ \"$pid\" = \"$$\" ]; then self=1; fi; \
        if ! read_args \"$pid\" && ! read_args \"$pid\"; then \
          [ -e \"/proc/$pid\" ] || continue; \
          echo \"process $pid cannot be read\" >&2; exit 40; \
        fi; \
        d=${args%%/ch.sock*}; d=${d##*\"$nl\"}; \
        case \"$d\" in \"${root%/*}\"/restore-*) ;; *) continue;; esac; \
        if [ -e \"$d/$token_file\" ] && [ -e \"$d/$pid_file\" ]; then continue; fi; \
        name=${d##*/}; names_vm \"$pid\" || { all_read; continue; }; \
        echo \"process $pid runs the VM of $d, which has no complete owner record; an older build may have restored it as $own. End that VM or the Handshake that started it, then repeat this\" >&2; \
        exit 45; \
      done; \
      [ -n \"$self\" ] || { echo 'process list is incomplete' >&2; exit 40; }; \
      name=$own; \
    }; \
    find_vm; ";

fn detached_vm_script(ch_bin: &str, vm_root: &str, action: &str) -> String {
    format!(
        "bin=$(readlink -f {bin} 2>/dev/null); root={root}; \
         token_file={VM_ROOT_OWNER_TOKEN_FILE}; pid_file={VM_ROOT_OWNER_PID_FILE}; \
         {DETACHED_VM_PRELUDE}{action}",
        bin = sh_quote_wsl(ch_bin),
        root = sh_quote_wsl(vm_root),
    )
}

/// `ENDED` is a proven end: the whole of `/proc` was read and no process runs on
/// this root. Every doubt ends the script with an error before that.
fn detached_vm_status_script(ch_bin: &str, vm_root: &str) -> String {
    detached_vm_script(
        ch_bin,
        vm_root,
        "refuse_unrecorded_restore; \
         if [ -n \"$pids\" ]; then echo RUNNING; else all_read; echo ENDED; fi",
    )
}

/// Removes `root`, the owner files last: a removal that is cut off leaves a root whose owner
/// can still be asked, or one without an owner file, see [`unowned_vm_script`]. The content of
/// a link is never touched. Every doubt ends the script (exit 42).
const REMOVE_VM_ROOT: &str = "\
    if [ -d \"$root\" ] && [ ! -L \"$root\" ]; then \
      for f in \"$root\"/* \"$root\"/.[!.]* \"$root\"/..?*; do \
        case \"${f##*/}\" in \"$token_file\"|\"$pid_file\") continue;; esac; \
        if [ -e \"$f\" ] || [ -L \"$f\" ]; then \
          rm -rf -- \"$f\" || { echo \"cannot remove $f\" >&2; exit 42; }; \
        fi; \
      done; \
      rm -f -- \"$root/$token_file\" && rm -f -- \"$root/$pid_file\" || exit 42; \
    fi; \
    rm -rf -- \"$root\"; \
    if [ -e \"$root\" ] || [ -L \"$root\" ]; then \
      echo \"VM root still exists: $root\" >&2; exit 42; \
    fi; ";

/// For the root of a planned handle that has no owner file. `ABSENT`: neither the root nor a
/// VM on it exists any more. `PRESENT`: it is not touched, stderr says why.
///
/// A root gets its name together with its owner files, so one without them is the rest of a
/// removal that was cut off. It is told from a foreign folder by its name: the token was drawn
/// at random and stored in the row before the start. It must also be a real folder of the WSL
/// user, and no VM may run on it. Nothing is signalled here.
fn unowned_vm_script(ch_bin: &str, vm_root: &str) -> String {
    detached_vm_script(
        ch_bin,
        vm_root,
        &format!(
            "refuse_unrecorded_restore; keep() {{ echo \"$1\" >&2; echo PRESENT; exit 0; }}; \
             if [ -n \"$pids\" ]; then keep \"a VM runs on it:$pids\"; fi; all_read; \
             if [ -e \"$root\" ] || [ -L \"$root\" ]; then \
               if [ -L \"$root\" ] || [ ! -d \"$root\" ] || [ ! -O \"$root\" ]; then \
                 keep 'it is not a folder of the WSL user'; \
               fi; \
               if [ -e \"$root/$pid_file\" ]; then keep 'it has an owner by now'; fi; \
               {REMOVE_VM_ROOT}\
             fi; \
             echo ABSENT"
        ),
    )
}

fn refuse_unowned_vm(vm_root: &str, output: &CliOutput) -> Result<(), SandboxAdapterError> {
    let answer = String::from_utf8_lossy(&output.stdout);
    match (output.exit_code, answer.trim()) {
        (0, "ABSENT") => Ok(()),
        (0, "PRESENT") => Err(unavailable(format!(
            "VM root `{vm_root}` or its VM exists without a record of its owner; refusing to \
             touch it: {}",
            output.stderr_text()
        ))),
        (code, _) => Err(unavailable(format!(
            "cannot look for VM root `{vm_root}` and its VM (exit {code}): {}",
            output.stderr_text()
        ))),
    }
}

const ROOTLESS_VMS_READ: &str = "HSK_VMS_READ";

/// Lists `<work_dir>/<name>` of every hypervisor whose argv names a file of that folder while the
/// folder is gone, each ended by NUL: its API socket, or the image of an exec VM, which has no
/// socket. The argv is read again after the look for the folder, because a VM that ends in
/// between loses its folder properly. The end mark tells a complete list.
fn rootless_vms_script(work_dir: &str) -> String {
    format!(
        "if ! command -v tr >/dev/null 2>&1 || [ ! -r /proc/self/cmdline ]; then \
           echo 'process list is not readable' >&2; exit 40; \
         fi; \
         nl=$(printf '\\nx'); nl=${{nl%x}}; self=''; \
         read_args() {{ args=$(tr '\\000' '\\n' 2>/dev/null <\"$proc/cmdline\"); }}; \
         vm_dir() {{ \
           if ! read_args && ! read_args; then \
             [ -e \"$proc\" ] || return 1; \
             echo \"process ${{proc#/proc/}} cannot be read\" >&2; exit 40; \
           fi; \
           case \"$nl$args$nl\" in \
             *\"$nl--kernel$nl\"*|*\"$nl--restore$nl\"*) ;; *) return 1;; \
           esac; \
           for file in ch.sock initramfs.cpio; do \
             d=${{args%%/\"$file\"*}}; \
             if [ \"$d\" != \"$args\" ]; then d=${{d##*\"$nl\"}}; return 0; fi; \
           done; \
           return 1; \
         }}; \
         for proc in /proc/[0-9]*; do \
           if [ \"$proc\" = \"/proc/$$\" ]; then self=1; fi; \
           vm_dir || continue; \
           case \"$d\" in {wd}/*) ;; *) continue;; esac; \
           if [ -d \"$d\" ]; then continue; fi; \
           gone=$d; \
           if vm_dir && [ \"$d\" = \"$gone\" ]; then printf '%s\\000' \"$d\"; fi; \
         done; \
         [ -n \"$self\" ] || {{ echo 'process list is incomplete' >&2; exit 40; }}; \
         printf {ROOTLESS_VMS_READ}",
        wd = sh_quote_wsl(work_dir),
    )
}

fn rootless_vms_from_probe(
    work_dir: &str,
    output: &CliOutput,
) -> Result<Vec<String>, SandboxAdapterError> {
    let listing = String::from_utf8_lossy(&output.stdout);
    let mut records: Vec<&str> = listing.split('\0').collect();
    if output.exit_code != 0 || records.pop() != Some(ROOTLESS_VMS_READ) {
        return Err(unavailable(format!(
            "the search for running VMs is incomplete (exit {}): {}",
            output.exit_code,
            output.stderr_text()
        )));
    }
    Ok(records
        .into_iter()
        .filter(|root| is_vm_root_of(work_dir, root))
        .map(str::to_string)
        .collect())
}

/// `expected` is the marker on which the decision to reclaim was based: a root
/// whose marker differs from it by now is not touched (exit 46). `None` is a root
/// that this adapter made itself: there is no stored row to doubt.
fn detached_vm_reclaim_script(
    ch_bin: &str,
    vm_root: &str,
    signal: Signal,
    expected: Option<&VmRootMarker>,
) -> String {
    let signal = match signal {
        Signal::Term => "TERM",
        Signal::Kill => "KILL",
        Signal::Int => "INT",
    };
    let check_marker = expected.map_or_else(
        || "check_marker() { :; }; ".to_string(),
        |expected| {
            format!(
                "refuse_unrecorded_restore; {READ_VM_ROOT_MARKER}; check_marker() {{ \
                   [ -e \"$root\" ] || return 0; read_marker \"$root\"; \
                   if [ \"$owner\" = {owner} ] && [ \"$token\" = {token} ]; then return 0; fi; \
                   echo \"the owner marker of $root changed\" >&2; exit 46; \
                 }}; ",
                owner = sh_quote_wsl(&expected.owner),
                token = sh_quote_wsl(&expected.token),
            )
        },
    );
    let action = format!(
        "{check_marker}check_marker; outcome=HSK_DETACHED_VM_ABSENT; \
         if [ -n \"$pids\" ] || [ -e \"$root\" ]; then outcome=HSK_DETACHED_VM_TERMINATED; fi; \
         for pid in $pids; do \
           if is_vm \"$pid\"; then kill -s {signal} \"$pid\" 2>/dev/null || true; fi; \
         done; \
         if ! wait_end 50; then \
           for pid in $pids; do \
             if is_vm \"$pid\"; then kill -s KILL \"$pid\" 2>/dev/null || true; fi; \
           done; \
           wait_end 20 || true; \
         fi; \
         find_vm; \
         if [ -n \"$pids\" ]; then echo \"Cloud Hypervisor pid$pids still live for $root\" >&2; exit 41; fi; \
         all_read; \
         check_marker; {REMOVE_VM_ROOT}\
         echo \"$outcome\"; echo HSK_DETACHED_VM_RECLAIMED"
    );
    detached_vm_script(ch_bin, vm_root, &action)
}

fn detached_reclaim_outcome(
    vm_root: &str,
    output: &CliOutput,
) -> Result<RestartCleanupOutcome, SandboxAdapterError> {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let has_marker = |marker: &str| stdout.lines().any(|line| line.trim() == marker);
    if output.exit_code != 0 || !has_marker("HSK_DETACHED_VM_RECLAIMED") {
        return Err(spawn_failed(format!(
            "detached Cloud Hypervisor reclaim failed for `{vm_root}` (exit {}): {}",
            output.exit_code,
            output.stderr_text()
        )));
    }
    Ok(if has_marker("HSK_DETACHED_VM_ABSENT") {
        RestartCleanupOutcome::AlreadyAbsent
    } else {
        RestartCleanupOutcome::Terminated
    })
}

/// Run a `sh -c <script>` inside the configured WSL distro and return the raw
/// CLI output. Centralizes the `-d <distro> -e sh -c <script>` argv shape used
/// for the per-exec initramfs build and write-back staging.
async fn run_wsl_sh(
    config: &CloudHypervisorConfig,
    script: &str,
    timeout_ms: u64,
) -> Result<CliOutput, SandboxAdapterError> {
    run_host_command(
        config.wsl_exe(),
        &[
            "-d".to_string(),
            config.distro().to_string(),
            "-e".to_string(),
            "sh".to_string(),
            "-c".to_string(),
            script.to_string(),
        ],
        None,
        Some(timeout_ms),
        Uuid::nil(),
    )
    .await
}

/// Single-quote a value for safe interpolation into a WSL `sh -c` script.
fn sh_quote_wsl(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Validate a guest mount point and return its guest-relative form (the path
/// with the leading `/` stripped, e.g. `/work` -> `work`). Rejects relative
/// paths, traversal, and the synthetic/kernel filesystems owned by `/init`.
fn validate_guest_path(guest_path: &Path) -> Result<String, SandboxAdapterError> {
    let invalid = |reason: &str| SandboxAdapterError::BindGuestPathInvalid {
        guest_path: guest_path.to_path_buf(),
        reason: reason.to_string(),
    };

    // Normalize to forward-slash string regardless of how the PathBuf was
    // constructed on Windows (`PathBuf::from("/work")` keeps `/`, but be safe).
    let raw = guest_path.to_string_lossy().replace('\\', "/");
    if !raw.starts_with('/') {
        return Err(invalid("guest path must be absolute (start with `/`)"));
    }
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(invalid("guest path must not be the root `/`"));
    }
    let rel = trimmed.trim_start_matches('/');
    if rel.is_empty() {
        return Err(invalid("guest path must not be the root `/`"));
    }
    for segment in rel.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(invalid(
                "guest path must not contain empty, `.`, or `..` segments",
            ));
        }
    }
    // Reject mount points that overlap the kernel/synthetic filesystems the
    // init script mounts and tars, which would clobber the guest or the
    // framing channel. Compare on the first path segment.
    let first = rel.split('/').next().unwrap_or_default();
    const RESERVED_ROOTS: &[&str] = &["proc", "sys", "dev", "bin", "init", "proc/", "sys/"];
    if RESERVED_ROOTS.contains(&first) {
        return Err(invalid(
            "guest path collides with a reserved guest root (/proc, /sys, /dev, /bin, /init)",
        ));
    }
    Ok(rel.to_string())
}

fn persistent_bind_records_from_spec(
    binds: &[BindSpec],
) -> Result<Vec<BindRecord>, SandboxAdapterError> {
    let mut records = Vec::with_capacity(binds.len());
    for bind in binds {
        if bind.mode != BindMode::ReadOnly {
            return Err(spawn_failed(format!(
                "persistent cloud_hypervisor only supports ReadOnly binds today; bind {} at {} \
                 requested {:?}, but warm VM binds are baked into the initramfs and have no \
                 write-back or noexec remount path",
                bind.host_path.display(),
                bind.guest_path.display(),
                bind.mode
            )));
        }
        records.push(BindRecord {
            host_path: bind.host_path.clone(),
            guest_path: bind.guest_path.clone(),
            guest_rel: validate_persistent_guest_path(&bind.guest_path)?,
            mode: bind.mode,
        });
    }
    Ok(records)
}

fn validate_persistent_guest_path(guest_path: &Path) -> Result<String, SandboxAdapterError> {
    let rel = validate_guest_path(guest_path)?;
    let first = rel.split('/').next().unwrap_or_default();
    if first == "tmp" {
        return Err(SandboxAdapterError::BindGuestPathInvalid {
            guest_path: guest_path.to_path_buf(),
            reason: "persistent cloud_hypervisor binds must not target /tmp; the serial agent owns /tmp/hsk-* for exec temp files, boot proof, and snapshot tick state".to_string(),
        });
    }
    Ok(rel)
}

fn validate_warm_agent_guest_path(path: &str) -> Result<(), SandboxAdapterError> {
    let trimmed = path.trim();
    if trimmed != path || trimmed.is_empty() || !trimmed.starts_with('/') {
        return Err(spawn_failed(
            "warm-agent guest path must be an absolute path with no surrounding whitespace",
        ));
    }
    if trimmed.chars().any(char::is_whitespace) {
        return Err(spawn_failed(
            "warm-agent guest path must not contain whitespace",
        ));
    }
    let rel = validate_guest_path(Path::new(trimmed))?;
    if rel.starts_with("tmp/") || rel == "tmp" {
        return Err(spawn_failed(
            "warm-agent guest path must not live under /tmp",
        ));
    }
    Ok(())
}

/// Translate a Windows host path to its WSL `/mnt/<drive>/...` mount path so the
/// per-exec initramfs build (which runs inside WSL) can read host data. A path
/// that already looks like a POSIX path (starts with `/`) is returned as-is so
/// the adapter also works when fed WSL-native bind sources.
fn windows_to_wsl_path(host_path: &Path) -> Result<String, SandboxAdapterError> {
    let raw = host_path.to_string_lossy().to_string();

    // Already a POSIX/WSL path: use verbatim (forward slashes only).
    if raw.starts_with('/') {
        return Ok(raw.replace('\\', "/"));
    }

    // `std::fs::canonicalize` returns an extended-length path on Windows. It
    // identifies the same drive path, so strip only that exact drive prefix at
    // the WSL translation boundary. Extended UNC paths remain unsupported and
    // fail the drive-letter check below.
    let drive_path = raw.strip_prefix(r"\\?\").unwrap_or(&raw);

    // Expect a drive-letter path like `D:\a\b` or `D:/a/b`.
    let bytes = drive_path.as_bytes();
    if bytes.len() < 2 || bytes[1] != b':' || !bytes[0].is_ascii_alphabetic() {
        return Err(spawn_failed(format!(
            "host bind path `{raw}` is not an absolute Windows drive path (expected e.g. `D:\\dir`)"
        )));
    }
    let drive = (bytes[0] as char).to_ascii_lowercase();
    // Strip `D:` and normalize backslashes; collapse a leading separator.
    let rest = drive_path[2..].replace('\\', "/");
    let rest = rest.trim_start_matches('/');
    if rest.is_empty() {
        Ok(format!("/mnt/{drive}"))
    } else {
        Ok(format!("/mnt/{drive}/{rest}"))
    }
}

/// Build the per-exec initramfs inside WSL: a fresh `<exec_root>/ir` tree with
/// busybox + the proven `/init` script, with every bound host directory copied
/// in at its guest path, then packed to `<exec_root>/initramfs.cpio` via
/// `cpio -o -H newc`. Host bind sources are read through `/mnt/<drive>/...`.
async fn build_per_exec_initramfs(
    config: &CloudHypervisorConfig,
    exec_root: &str,
    binds: &[BindRecord],
) -> Result<(), SandboxAdapterError> {
    let ir = format!("{exec_root}/ir");

    // Assemble one shell script so the whole build is a single WSL round-trip.
    let mut script = String::new();
    script.push_str("set -e; ");
    script.push_str(&format!(
        "mkdir -p {ir_bin}; cp {busybox} {ir}/bin/busybox; ",
        ir_bin = sh_quote_wsl(&format!("{ir}/bin")),
        busybox = sh_quote_wsl(config.busybox()),
        ir = sh_quote_wsl(&ir),
    ));

    // Write the proven init script via a heredoc with a quoted terminator so no
    // expansion happens inside it.
    script.push_str(&format!(
        "cat > {init} <<'HSKINITEOF'\n{body}\nHSKINITEOF\n",
        init = sh_quote_wsl(&format!("{ir}/init")),
        body = INIT_SCRIPT,
    ));
    script.push_str(&format!(
        "chmod +x {init}; ",
        init = sh_quote_wsl(&format!("{ir}/init"))
    ));

    // Bake each bound directory in at its guest path. We copy the *contents*
    // (`/.`) so `/work` ends up populated rather than nested under `/work/work`.
    for bind in binds {
        let src = windows_to_wsl_path(&bind.host_path)?;
        let dst = format!("{ir}/{}", bind.guest_rel);
        script.push_str(&format!(
            "mkdir -p {dst}; cp -a {src}/. {dst}/; ",
            dst = sh_quote_wsl(&dst),
            src = sh_quote_wsl(&src),
        ));
    }

    // Pack the cpio (newc) exactly as the proven prototype does.
    script.push_str(&format!(
        "(cd {ir} && find . -print0 | cpio --null -o -H newc 2>/dev/null > {cpio}); echo HSK_BUILD_OK",
        ir = sh_quote_wsl(&ir),
        cpio = sh_quote_wsl(&format!("{exec_root}/initramfs.cpio")),
    ));

    let output = run_wsl_sh(config, &script, config.boot_timeout_ms()).await?;
    if output.exit_code != 0 || !String::from_utf8_lossy(&output.stdout).contains("HSK_BUILD_OK") {
        return Err(spawn_failed(format!(
            "per-exec initramfs build failed (exit {}): {}",
            output.exit_code,
            output.stderr_text()
        )));
    }
    Ok(())
}

/// Build the per-VM agent initramfs for the persistent-VM model: a fresh
/// `<vm_root>/ir` tree with busybox + the `/init` command agent (which loops
/// updating `/tmp/hsk-tick` and never powers off), plus declared read-only
/// binds, packed to `<idle_cpio>` via `cpio -o -H newc`.
/// This mirrors `build_per_exec_initramfs` but uses the idle init script instead
/// of the per-exec one and intentionally rejects ReadWrite binds before it is
/// called because there is no persistent write-back path.
async fn build_idle_initramfs(
    config: &CloudHypervisorConfig,
    vm_root: &str,
    idle_cpio: &str,
    binds: &[BindRecord],
) -> Result<(), SandboxAdapterError> {
    let ir = format!("{vm_root}/ir");
    let mut script = String::new();
    script.push_str("set -e; ");
    script.push_str(&format!(
        "mkdir -p {ir_bin}; cp {busybox} {ir}/bin/busybox; ",
        ir_bin = sh_quote_wsl(&format!("{ir}/bin")),
        busybox = sh_quote_wsl(config.busybox()),
        ir = sh_quote_wsl(&ir),
    ));
    script.push_str(&format!(
        "cat > {init} <<'HSKIDLEEOF'\n{body}\nHSKIDLEEOF\n",
        init = sh_quote_wsl(&format!("{ir}/init")),
        body = AGENT_INIT_SCRIPT,
    ));
    script.push_str(&format!(
        "chmod +x {init}; ",
        init = sh_quote_wsl(&format!("{ir}/init"))
    ));
    for bind in binds {
        let src = windows_to_wsl_path(&bind.host_path)?;
        let dst = format!("{ir}/{}", bind.guest_rel);
        script.push_str(&format!(
            "mkdir -p {dst}; cp -a {src}/. {dst}/; ",
            dst = sh_quote_wsl(&dst),
            src = sh_quote_wsl(&src),
        ));
    }
    script.push_str(&format!(
        "(cd {ir} && find . -print0 | cpio --null -o -H newc 2>/dev/null > {cpio}); echo HSK_IDLE_OK",
        ir = sh_quote_wsl(&ir),
        cpio = sh_quote_wsl(idle_cpio),
    ));

    let output = run_wsl_sh(config, &script, config.boot_timeout_ms()).await?;
    if output.exit_code != 0 || !String::from_utf8_lossy(&output.stdout).contains("HSK_IDLE_OK") {
        return Err(spawn_failed(format!(
            "idle initramfs build failed (exit {}): {}",
            output.exit_code,
            output.stderr_text()
        )));
    }
    Ok(())
}

/// Spawn a long-lived `wsl.exe ... cloud-hypervisor ...` child for a persistent
/// VM and RETAIN the [`Child`] (unlike `run_host_command`, which waits for the
/// process to exit). `kill_on_drop(true)` means dropping the returned child also
/// terminates the CH process, so the adapter can tear the VM down deterministically.
fn spawn_persistent_child(wsl_exe: &Path, args: &[String]) -> Result<Child, SandboxAdapterError> {
    let mut command = TokioCommand::new(wsl_exe);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    hide_command_window(&mut command);
    command
        .spawn()
        .map_err(|error| SandboxAdapterError::AdapterUnavailable {
            adapter_id: AdapterId::new(CLOUD_HYPERVISOR_ADAPTER_ID),
            reason: format!(
                "failed to spawn persistent cloud-hypervisor via `{}`: {error}",
                wsl_exe.to_string_lossy()
            ),
        })
}

async fn persistent_boot_failure_diagnostic(
    config: &CloudHypervisorConfig,
    child: &mut Child,
    ch_log: &str,
    serial_log: &str,
) -> String {
    let child_status = match child.try_wait() {
        Ok(Some(status)) => format!("exited:{status}"),
        Ok(None) => "running-without-readiness-socket".to_string(),
        Err(error) => format!("status-unavailable:{error}"),
    };
    let (ch_log_bytes, serial_log_bytes) = tokio::join!(
        read_serial_log(config, ch_log),
        read_serial_log(config, serial_log)
    );
    format!(
        "persistent_child_status={child_status}; cloud_hypervisor_log_tail={:?}; guest_serial_tail={:?}",
        diagnostic_text_tail(ch_log_bytes.as_deref()),
        diagnostic_text_tail(serial_log_bytes.as_deref())
    )
}

fn diagnostic_text_tail(bytes: Option<&[u8]>) -> String {
    const MAX_DIAGNOSTIC_BYTES: usize = 16 * 1024;
    let Some(bytes) = bytes else {
        return "<unavailable>".to_string();
    };
    let start = bytes.len().saturating_sub(MAX_DIAGNOSTIC_BYTES);
    String::from_utf8_lossy(&bytes[start..]).into_owned()
}

const SERIAL_AGENT_BRIDGE_PY: &str = r#"
import base64
import select
import socket
import sys
import time

MAX_FRAME_BYTES = 1024 * 1024
path = sys.argv[1]
request_id = sys.argv[2]
timeout_ms = int(sys.argv[3])
payload = base64.b64decode(sys.argv[4].encode("ascii"))
if len(payload) > MAX_FRAME_BYTES:
    sys.stderr.write("guest channel request exceeded max frame bytes for " + request_id + "\n")
    sys.exit(125)
deadline = time.monotonic() + (timeout_ms / 1000.0)

sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
sock.settimeout(min(5.0, max(0.1, timeout_ms / 1000.0)))
sock.connect(path)
sock.setblocking(False)

buf = b""
wanted_ready = b"HSK-AGENT-READY "
wanted_done = ("HSK-EXEC-DONE " + request_id + " ").encode("utf-8")
wanted_error = ("HSK-AGENT-ERROR " + request_id + " ").encode("utf-8")

try:
    sock.sendall(payload)
except OSError as error:
    sys.stderr.write(str(error.errno) + "\n")
    sys.exit(126)

while time.monotonic() < deadline:
    remaining = max(0.0, deadline - time.monotonic())
    ready, _, _ = select.select([sock], [], [], min(0.1, remaining))
    if not ready:
        continue
    chunk = sock.recv(4096)
    if not chunk:
        break
    buf += chunk
    if len(buf) > MAX_FRAME_BYTES:
        sys.stderr.write("guest channel response exceeded max frame bytes for " + request_id + "\n")
        sys.exit(125)
    while b"\n" in buf:
        line, buf = buf.split(b"\n", 1)
        if line.startswith(wanted_ready):
            continue
        if line.startswith(wanted_done) or line.startswith(wanted_error):
            sys.stdout.buffer.write(line + b"\n")
            sys.exit(0)

sys.stderr.write("timed out waiting for guest channel response for " + request_id + "\n")
sys.exit(124)
"#;

/// What the bridge writes before it ends with 125.
const SERIAL_REQUEST_TOO_LARGE: &str = "guest channel request exceeded max frame bytes";
const SERIAL_ANSWER_TOO_LARGE: &str = "guest channel response exceeded max frame bytes";

/// The bridge ended without an answer. Its own exit codes get a fixed cause, so that no text of the guest or of
/// the command can come along; a failed send adds the number of its system error. Any other code is
/// a failure of Python or WSL itself, whose text says what is wrong.
fn serial_bridge_failed(output: &CliOutput) -> SandboxAdapterError {
    let stderr = output.stderr_text();
    let cause = match output.exit_code {
        124 => "no answer before the timeout or the end of the channel".to_string(),
        125 if stderr.contains(SERIAL_REQUEST_TOO_LARGE) => "the request is too large".to_string(),
        125 if stderr.contains(SERIAL_ANSWER_TOO_LARGE) => "the answer is too large".to_string(),
        125 => "the request or the answer is too large".to_string(),
        126 => match stderr.lines().last().map(str::parse::<i32>) {
            Some(Ok(errno)) => format!("the request could not be sent, error {errno}"),
            _ => "the request could not be sent".to_string(),
        },
        _ => stderr,
    };
    spawn_failed(format!(
        "persistent guest channel bridge failed (exit {}): {cause}",
        output.exit_code
    ))
}

async fn run_serial_agent_rpc(
    config: &CloudHypervisorConfig,
    agent_socket: &str,
    request_id: &str,
    frame_arg: String,
    timeout_ms: u64,
    handle_id: Uuid,
) -> Result<String, SandboxAdapterError> {
    let args = vec![
        "-d".to_string(),
        config.distro.clone(),
        "-e".to_string(),
        "python3".to_string(),
        "-u".to_string(),
        "-c".to_string(),
        SERIAL_AGENT_BRIDGE_PY.to_string(),
        agent_socket.to_string(),
        request_id.to_string(),
        timeout_ms.to_string(),
        frame_arg,
    ];
    let output = run_host_command(
        config.wsl_exe(),
        &args,
        None,
        Some(timeout_ms.saturating_add(PROBE_TIMEOUT_MS)),
        handle_id,
    )
    .await?;
    if output.exit_code != 0 {
        return Err(serial_bridge_failed(&output));
    }
    let line = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if line.is_empty() {
        return Err(spawn_failed(
            "persistent guest channel bridge returned no response",
        ));
    }
    Ok(line)
}

#[derive(Clone)]
struct CloudHypervisorSerialWarmAgentTransport {
    config: CloudHypervisorConfig,
    agent_socket: String,
    vm_root: String,
    handle_id: Uuid,
    serial_lock: Arc<tokio::sync::Mutex<()>>,
    bridge: WarmAgentBridgeSlot,
}

#[async_trait]
impl WarmAgentTransport for CloudHypervisorSerialWarmAgentTransport {
    async fn load_model(
        &self,
        frame: WarmAgentHostFrame,
    ) -> Result<WarmAgentGuestFrame, WarmVmTransportError> {
        let request_id = match &frame {
            WarmAgentHostFrame::Load { request_id, .. } => request_id.clone(),
            _ => {
                return Err(WarmVmTransportError::Transport(
                    "warm-agent load_model requires a load frame".to_string(),
                ));
            }
        };
        let encoded = encode_warm_agent_frame(&frame)?;
        let timeout_ms = self.config.command_timeout_ms();
        let _guard =
            tokio::time::timeout(Duration::from_millis(timeout_ms), self.serial_lock.lock())
                .await
                .map_err(|_| {
                    WarmVmTransportError::Transport(format!(
                "warm-agent serial channel is busy for handle {}; timed out waiting for load",
                self.handle_id
            ))
                })?;
        let mut bridge_guard = self.bridge.lock().await;
        if bridge_guard.closing {
            return Err(WarmVmTransportError::Transport(
                "persistent warm-agent bridge is shutting down".to_string(),
            ));
        }
        if bridge_guard
            .bridge
            .as_mut()
            .is_some_and(PersistentWarmSerialBridge::has_exited)
        {
            bridge_guard.bridge = None;
        }
        if bridge_guard.bridge.is_none() {
            bridge_guard.bridge = Some(
                spawn_persistent_warm_serial_bridge(
                    &self.config,
                    &self.agent_socket,
                    self.handle_id,
                )
                .await?,
            );
        }
        let mut bridge = bridge_guard.bridge.take().ok_or_else(|| {
            WarmVmTransportError::Transport("persistent warm-agent bridge missing".to_string())
        })?;
        drop(bridge_guard);
        if let Err(error) = bridge.send_frame(Bytes::from(encoded)).await {
            let _ = bridge.kill_and_stderr().await;
            return Err(error);
        }
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            if self.bridge.lock().await.closing {
                let cancel = WarmAgentHostFrame::Cancel {
                    request_id: request_id.clone(),
                };
                if let Ok(frame) = encode_warm_agent_frame(&cancel) {
                    let _ = bridge.send_frame(Bytes::from(frame)).await;
                }
                let _ = bridge.kill_and_stderr().await;
                return Err(WarmVmTransportError::Transport(
                    "persistent warm-agent bridge is shutting down".to_string(),
                ));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let stderr_text = bridge.kill_and_stderr().await;
                return Err(WarmVmTransportError::Transport(format!(
                    "timed out waiting for persistent warm-agent load response for {request_id}{}",
                    warm_bridge_stderr_suffix(&stderr_text)
                )));
            }
            let line = match tokio::time::timeout(
                remaining.min(Duration::from_millis(250)),
                bridge.next_line(),
            )
            .await
            {
                Ok(Ok(Some(line))) => line,
                Ok(Ok(None)) => {
                    let stderr_text = bridge.kill_and_stderr().await;
                    return Err(WarmVmTransportError::Transport(format!(
                        "persistent warm-agent bridge closed before load response for {request_id}{}",
                        warm_bridge_stderr_suffix(&stderr_text)
                    )));
                }
                Ok(Err(error)) => {
                    let _ = bridge.kill_and_stderr().await;
                    return Err(error);
                }
                Err(_) => continue,
            };
            let frame = match decode_warm_line(&line) {
                Ok(frame) => frame,
                Err(error) => {
                    let stderr_text = bridge.kill_and_stderr().await;
                    return Err(WarmVmTransportError::Transport(format!(
                        "persistent warm-agent bridge protocol decode failed for load request {request_id}: {error}{}",
                        warm_bridge_stderr_suffix(&stderr_text)
                    )));
                }
            };
            match &frame {
                WarmAgentGuestFrame::Ready { .. } | WarmAgentGuestFrame::Error { .. } => {
                    let mut bridge_guard = self.bridge.lock().await;
                    if bridge_guard.closing {
                        drop(bridge_guard);
                        let _ = bridge.kill_and_stderr().await;
                        return Err(WarmVmTransportError::Transport(
                            "persistent warm-agent bridge is shutting down".to_string(),
                        ));
                    }
                    bridge_guard.bridge = Some(bridge);
                    return Ok(frame);
                }
                _ => continue,
            }
        }
    }

    fn generate(&self, request: WarmAgentGenerateRequest) -> WarmAgentFrameStream {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel::<
            Result<WarmAgentGuestFrame, WarmVmTransportError>,
        >();
        let encoded = match encode_warm_agent_frame(&WarmAgentHostFrame::Generate {
            request: request.clone(),
        }) {
            Ok(encoded) => encoded,
            Err(error) => {
                return Box::pin(futures::stream::iter([Err(
                    WarmVmTransportError::Protocol(error),
                )]));
            }
        };
        let cancel_path = warm_agent_cancel_path(&self.vm_root, &request.request_id);
        let task = WarmSerialStreamTask {
            config: self.config.clone(),
            agent_socket: self.agent_socket.clone(),
            request_id: request.request_id,
            payload: Bytes::from(encoded),
            timeout_ms: self.config.command_timeout_ms(),
            handle_id: self.handle_id,
            cancel_path,
            serial_lock: Arc::clone(&self.serial_lock),
            bridge: Arc::clone(&self.bridge),
            sender,
        };
        tokio::spawn(run_warm_serial_agent_stream(task));
        Box::pin(futures::stream::unfold(receiver, |mut receiver| async {
            receiver.recv().await.map(|item| (item, receiver))
        }))
    }

    async fn cancel(&self, request_id: &str) -> Result<(), WarmVmTransportError> {
        let cancel_path = warm_agent_cancel_path(&self.vm_root, request_id);
        let script = format!(
            "mkdir -p {root}; : > {path}",
            root = sh_quote_wsl(&self.vm_root),
            path = sh_quote_wsl(&cancel_path)
        );
        let output = run_wsl_sh(&self.config, &script, PROBE_TIMEOUT_MS)
            .await
            .map_err(|error| WarmVmTransportError::Transport(error.to_string()))?;
        if output.exit_code != 0 {
            return Err(WarmVmTransportError::Transport(format!(
                "warm-agent cancel signal failed (exit {}): {}",
                output.exit_code,
                output.stderr_text()
            )));
        }
        Ok(())
    }

    async fn shutdown(&self) -> Result<(), WarmVmTransportError> {
        let mut bridge_guard = self.bridge.lock().await;
        bridge_guard.closing = true;
        let idle_bridge = bridge_guard.bridge.take();
        drop(bridge_guard);
        if let Some(mut bridge) = idle_bridge {
            let _ = bridge.kill_and_stderr().await;
        }
        let _serial_guard = tokio::time::timeout(
            Duration::from_millis(self.config.command_timeout_ms()),
            self.serial_lock.lock(),
        )
        .await
        .map_err(|_| {
            WarmVmTransportError::Transport(format!(
                "timed out waiting for warm-agent serial channel shutdown for handle {}",
                self.handle_id
            ))
        })?;
        let mut bridge_guard = self.bridge.lock().await;
        if let Some(mut bridge) = bridge_guard.bridge.take() {
            drop(bridge_guard);
            let _ = bridge.kill_and_stderr().await;
        }
        Ok(())
    }
}

struct WarmSerialStreamTask {
    config: CloudHypervisorConfig,
    agent_socket: String,
    request_id: String,
    payload: Bytes,
    timeout_ms: u64,
    handle_id: Uuid,
    cancel_path: String,
    serial_lock: Arc<tokio::sync::Mutex<()>>,
    bridge: WarmAgentBridgeSlot,
    sender: tokio::sync::mpsc::UnboundedSender<Result<WarmAgentGuestFrame, WarmVmTransportError>>,
}

fn warm_bridge_stderr_suffix(stderr_text: &str) -> String {
    if stderr_text.is_empty() {
        String::new()
    } else {
        format!("; stderr={stderr_text}")
    }
}

async fn run_warm_serial_agent_stream(task: WarmSerialStreamTask) {
    let _guard = match tokio::time::timeout(
        Duration::from_millis(task.timeout_ms),
        task.serial_lock.lock(),
    )
    .await
    {
        Ok(guard) => guard,
        Err(_) => {
            let _ = task
                .sender
                .send(Err(WarmVmTransportError::Transport(format!(
                "warm-agent serial channel is busy for handle {}; timed out waiting for generate",
                task.handle_id
            ))));
            return;
        }
    };
    let mut bridge_guard = task.bridge.lock().await;
    if bridge_guard.closing {
        let _ = task.sender.send(Err(WarmVmTransportError::Transport(
            "persistent warm-agent bridge is shutting down".to_string(),
        )));
        return;
    }
    if bridge_guard
        .bridge
        .as_mut()
        .is_some_and(PersistentWarmSerialBridge::has_exited)
    {
        bridge_guard.bridge = None;
    }
    if bridge_guard.bridge.is_none() {
        match spawn_persistent_warm_serial_bridge(&task.config, &task.agent_socket, task.handle_id)
            .await
        {
            Ok(bridge) => bridge_guard.bridge = Some(bridge),
            Err(error) => {
                let _ = task.sender.send(Err(error));
                return;
            }
        }
    }
    let Some(mut bridge) = bridge_guard.bridge.take() else {
        let _ = task.sender.send(Err(WarmVmTransportError::Transport(
            "persistent warm-agent bridge missing".to_string(),
        )));
        return;
    };
    drop(bridge_guard);
    if let Err(error) = bridge
        .set_cancel_path(&task.request_id, &task.cancel_path)
        .await
    {
        let _ = bridge.kill_and_stderr().await;
        let _ = task.sender.send(Err(error));
        return;
    }
    if let Err(error) = bridge.send_frame(task.payload).await {
        let _ = bridge.kill_and_stderr().await;
        let _ = task.sender.send(Err(error));
        return;
    }
    let deadline = Instant::now() + Duration::from_millis(task.timeout_ms);
    let mut saw_guest_frame = false;
    loop {
        if task.bridge.lock().await.closing {
            let cancel = WarmAgentHostFrame::Cancel {
                request_id: task.request_id.clone(),
            };
            if let Ok(frame) = encode_warm_agent_frame(&cancel) {
                let _ = bridge.send_frame(Bytes::from(frame)).await;
            }
            let _ = bridge.kill_and_stderr().await;
            let _ = task.sender.send(Err(WarmVmTransportError::Transport(
                "persistent warm-agent bridge is shutting down".to_string(),
            )));
            return;
        }
        if task.sender.is_closed() {
            let cancel = WarmAgentHostFrame::Cancel {
                request_id: task.request_id.clone(),
            };
            if let Ok(frame) = encode_warm_agent_frame(&cancel) {
                let _ = bridge.send_frame(Bytes::from(frame)).await;
            }
            let _ = bridge.kill_and_stderr().await;
            return;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            let stderr_text = bridge.kill_and_stderr().await;
            let _ = task
                .sender
                .send(Err(WarmVmTransportError::Transport(format!(
                    "timed out waiting for persistent warm-agent generate response for {}{}",
                    task.request_id,
                    warm_bridge_stderr_suffix(&stderr_text)
                ))));
            return;
        }
        let line = match tokio::time::timeout(
            remaining.min(Duration::from_millis(100)),
            bridge.next_line(),
        )
        .await
        {
            Ok(Ok(Some(line))) => line,
            Ok(Ok(None)) => {
                let stderr_text = bridge.kill_and_stderr().await;
                let close_stage = if saw_guest_frame {
                    "terminal response"
                } else {
                    "generate response"
                };
                let _ = task
                    .sender
                    .send(Err(WarmVmTransportError::Transport(format!(
                        "persistent warm-agent bridge closed before {close_stage} for {}{}",
                        task.request_id,
                        warm_bridge_stderr_suffix(&stderr_text)
                    ))));
                return;
            }
            Ok(Err(error)) => {
                let _ = bridge.kill_and_stderr().await;
                let _ = task.sender.send(Err(error));
                return;
            }
            Err(_) => continue,
        };
        match decode_warm_line(&line) {
            Ok(frame) => {
                saw_guest_frame = true;
                let terminal = matches!(frame, WarmAgentGuestFrame::Complete { .. })
                    || matches!(frame, WarmAgentGuestFrame::Error { .. });
                if task.sender.send(Ok(frame)).is_err() {
                    let _ = bridge.kill_and_stderr().await;
                    return;
                }
                if terminal {
                    let mut bridge_guard = task.bridge.lock().await;
                    if bridge_guard.closing {
                        drop(bridge_guard);
                        let _ = bridge.kill_and_stderr().await;
                        return;
                    }
                    bridge_guard.bridge = Some(bridge);
                    return;
                }
            }
            Err(error) => {
                let stderr_text = bridge.kill_and_stderr().await;
                let _ = task
                    .sender
                    .send(Err(WarmVmTransportError::Transport(format!(
                    "persistent warm-agent bridge protocol decode failed for request {}: {error}{}",
                    task.request_id,
                    warm_bridge_stderr_suffix(&stderr_text)
                ))));
                return;
            }
        }
    }
}

/// The frame in a line of the guest, or why there is none. A JSON error can quote the line, so it is not passed on.
fn decode_warm_line(line: &str) -> Result<WarmAgentGuestFrame, String> {
    decode_warm_agent_frame(line).map_err(|error| match error {
        WarmAgentProtocolError::Json(_) => {
            match serde_json::from_str::<serde::de::IgnoredAny>(line) {
                Ok(_) => "the line is JSON but no known frame".to_string(),
                Err(error) => format!("the line is not JSON, error at column {}", error.column()),
            }
        }
        error => error.to_string(),
    })
}

fn warm_agent_cancel_path(vm_root: &str, request_id: &str) -> String {
    let request_id = safe_warm_agent_cancel_segment(request_id);
    format!(
        "{}/warm-cancel-{}",
        vm_root.trim_end_matches('/'),
        request_id
    )
}

fn safe_warm_agent_cancel_segment(request_id: &str) -> String {
    let hash = Sha256::digest(request_id.as_bytes());
    let hash_suffix = hex::encode(hash);
    let max_prefix_len = 128usize.saturating_sub(hash_suffix.len() + 1);
    let mut segment = request_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .take(max_prefix_len)
        .collect::<String>();
    if segment.is_empty() {
        segment.push_str("request");
    }
    format!("{segment}-{hash_suffix}")
}

const WARM_AGENT_PERSISTENT_SERIAL_BRIDGE_PY: &str = r#"
import json
import os
import select
import socket
import sys
import threading
import time

path = sys.argv[1]
max_frame_bytes = int(sys.argv[2])
control_prefix = b"__HSK_WARM_BRIDGE_CANCEL__ "
keepalive_id = "__hsk_bridge_keepalive__"
keepalive_interval_secs = 0.2
last_keepalive = 0.0

sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
sock.connect(path)
sock.setblocking(False)

send_lock = threading.Lock()
cancel_lock = threading.Lock()
cancel_state = {"request_id": None, "cancel_path": None, "sent": False}

# The guest writes the type, and stderr can end up in an error.
RESPONSE_TYPES = ("ready", "token", "complete", "error", "heartbeat")

def response_type(frame):
    kind = frame.get("type")
    return kind if kind in RESPONSE_TYPES else "<unknown>"

def bridge_log(message):
    sys.stderr.write("warm-agent bridge: " + message + "\n")
    sys.stderr.flush()

def set_cancel_state(request_id, cancel_path):
    with cancel_lock:
        cancel_state["request_id"] = request_id
        cancel_state["cancel_path"] = cancel_path
        cancel_state["sent"] = False

def clear_cancel_if_terminal(line_bytes):
    with cancel_lock:
        request_id = cancel_state["request_id"]
    if not request_id:
        return
    try:
        frame = json.loads(line_bytes.decode("utf-8"))
    except Exception:
        return
    frame_type = frame.get("type")
    frame_request = frame.get("request_id")
    terminal = (
        (frame_type == "complete" and frame_request == request_id)
        or (frame_type == "error" and frame_request in (None, request_id))
    )
    if terminal:
        with cancel_lock:
            if cancel_state["request_id"] == request_id:
                cancel_state["request_id"] = None
                cancel_state["cancel_path"] = None
                cancel_state["sent"] = False

def maybe_send_cancel():
    with cancel_lock:
        request_id = cancel_state["request_id"]
        cancel_path = cancel_state["cancel_path"]
        sent = cancel_state["sent"]
    if sent or not request_id or not cancel_path:
        return
    if not os.path.exists(cancel_path):
        return
    frame = json.dumps({"type": "cancel", "request_id": request_id}, separators=(",", ":")).encode("utf-8") + b"\n"
    send_or_die(frame, "cancel")
    with cancel_lock:
        if cancel_state["request_id"] == request_id:
            cancel_state["sent"] = True

def maybe_send_keepalive():
    global last_keepalive
    now = time.monotonic()
    if now - last_keepalive < keepalive_interval_secs:
        return
    frame = json.dumps({"type": "ping", "request_id": keepalive_id}, separators=(",", ":")).encode("utf-8") + b"\n"
    send_or_die(frame, "keepalive")
    last_keepalive = now

def should_suppress_response(line_bytes):
    try:
        frame = json.loads(line_bytes.decode("utf-8"))
    except Exception:
        return False
    return frame.get("type") == "heartbeat" and frame.get("request_id") == keepalive_id

def send_all(data):
    view = memoryview(data)
    while view:
        _, ready, _ = select.select([], [sock], [], 5.0)
        if not ready:
            raise TimeoutError("socket write readiness timed out")
        sent = sock.send(view)
        if sent == 0:
            raise RuntimeError("socket write returned zero bytes")
        view = view[sent:]

def send_or_die(data, label):
    try:
        with send_lock:
            send_all(data)
    except Exception as exc:
        sys.stderr.write("warm-agent " + label + " send failed: " + str(exc) + "\n")
        sys.stderr.flush()
        os._exit(126)

def pump_stdin():
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            break
        if len(line) > max_frame_bytes:
            sys.stderr.write("warm-agent request line exceeded max frame bytes\n")
            sys.stderr.flush()
            break
        if line.startswith(control_prefix):
            try:
                control = json.loads(line[len(control_prefix):].decode("utf-8"))
                set_cancel_state(str(control["request_id"]), str(control["cancel_path"]))
                bridge_log("cancel-control request_id=" + str(control["request_id"]))
            except Exception as exc:
                sys.stderr.write("warm-agent cancel-control decode failed: " + str(exc) + "\n")
                sys.stderr.flush()
                break
            continue
        try:
            frame = json.loads(line.decode("utf-8"))
            bridge_log("request type=" + str(frame.get("type")))
        except Exception:
            bridge_log("request type=<decode-failed>")
        send_or_die(line, "request")

threading.Thread(target=pump_stdin, daemon=True).start()

buf = b""
while True:
    maybe_send_cancel()
    maybe_send_keepalive()
    ready, _, _ = select.select([sock], [], [], 0.1)
    if not ready:
        continue
    chunk = sock.recv(4096)
    if not chunk:
        bridge_log("socket eof")
        break
    buf += chunk
    if len(buf) > max_frame_bytes:
        sys.stderr.write("warm-agent response exceeded max frame bytes\n")
        sys.stderr.flush()
        sys.exit(125)
    while b"\n" in buf:
        line, buf = buf.split(b"\n", 1)
        if len(line) > max_frame_bytes:
            sys.stderr.write("warm-agent response line exceeded max frame bytes\n")
            sys.stderr.flush()
            sys.exit(125)
        suppress_response = should_suppress_response(line)
        if not suppress_response:
            try:
                frame = json.loads(line.decode("utf-8"))
                bridge_log("response type=" + response_type(frame))
            except Exception:
                bridge_log("response type=<decode-failed>")
        clear_cancel_if_terminal(line)
        if suppress_response:
            continue
        sys.stdout.buffer.write(line + b"\n")
        sys.stdout.buffer.flush()
os._exit(0)
"#;

struct PersistentWarmSerialBridge {
    child: Child,
    stdin: ChildStdin,
    stdout: Lines<BufReader<ChildStdout>>,
    stderr_task: Option<tokio::task::JoinHandle<String>>,
}

impl PersistentWarmSerialBridge {
    fn has_exited(&mut self) -> bool {
        self.child.try_wait().ok().flatten().is_some()
    }

    async fn set_cancel_path(
        &mut self,
        request_id: &str,
        cancel_path: &str,
    ) -> Result<(), WarmVmTransportError> {
        let payload = encode_persistent_bridge_cancel_control(request_id, cancel_path)?;
        self.stdin
            .write_all(payload.as_bytes())
            .await
            .map_err(|error| {
                WarmVmTransportError::Transport(format!(
                    "persistent warm-agent bridge cancel-control write failed: {error}"
                ))
            })?;
        self.stdin.flush().await.map_err(|error| {
            WarmVmTransportError::Transport(format!(
                "persistent warm-agent bridge cancel-control flush failed: {error}"
            ))
        })
    }

    async fn send_frame(&mut self, payload: Bytes) -> Result<(), WarmVmTransportError> {
        self.stdin.write_all(&payload).await.map_err(|error| {
            WarmVmTransportError::Transport(format!(
                "persistent warm-agent bridge stdin write failed: {error}"
            ))
        })?;
        self.stdin.flush().await.map_err(|error| {
            WarmVmTransportError::Transport(format!(
                "persistent warm-agent bridge stdin flush failed: {error}"
            ))
        })
    }

    async fn next_line(&mut self) -> Result<Option<String>, WarmVmTransportError> {
        self.stdout.next_line().await.map_err(|error| {
            WarmVmTransportError::Transport(format!(
                "persistent warm-agent bridge stdout read failed: {error}"
            ))
        })
    }

    async fn kill_and_stderr(&mut self) -> String {
        let _ = self.child.start_kill();
        let _ =
            tokio::time::timeout(Duration::from_millis(PROBE_TIMEOUT_MS), self.child.wait()).await;
        let Some(task) = self.stderr_task.take() else {
            return String::new();
        };
        tokio::time::timeout(Duration::from_millis(PROBE_TIMEOUT_MS), task)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default()
            .trim()
            .to_string()
    }
}

impl Drop for PersistentWarmSerialBridge {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
    }
}

fn encode_persistent_bridge_cancel_control(
    request_id: &str,
    cancel_path: &str,
) -> Result<String, WarmVmTransportError> {
    let body = serde_json::to_string(&serde_json::json!({
        "request_id": request_id,
        "cancel_path": cancel_path,
    }))
    .map_err(|error| {
        WarmVmTransportError::Transport(format!(
            "persistent warm-agent bridge cancel-control encode failed: {error}"
        ))
    })?;
    let frame = format!("{WARM_AGENT_PERSISTENT_BRIDGE_CANCEL_PREFIX}{body}\n");
    if frame.len() > WARM_AGENT_MAX_FRAME_BYTES {
        return Err(WarmVmTransportError::Transport(format!(
            "persistent warm-agent bridge cancel-control exceeded max frame bytes: {} > {}",
            frame.len(),
            WARM_AGENT_MAX_FRAME_BYTES
        )));
    }
    Ok(frame)
}

async fn read_bounded_text_tail<R>(reader: &mut R, max_bytes: usize) -> String
where
    R: tokio::io::AsyncRead + Unpin,
{
    if max_bytes == 0 {
        return String::new();
    }
    let mut tail = Vec::new();
    let mut buf = [0_u8; 4096];
    loop {
        let read = match reader.read(&mut buf).await {
            Ok(0) => break,
            Ok(read) => read,
            Err(_) => break,
        };
        tail.extend_from_slice(&buf[..read]);
        if tail.len() > max_bytes {
            let excess = tail.len() - max_bytes;
            tail.drain(..excess);
        }
    }
    String::from_utf8_lossy(&tail).into_owned()
}

async fn spawn_persistent_warm_serial_bridge(
    config: &CloudHypervisorConfig,
    agent_socket: &str,
    handle_id: Uuid,
) -> Result<PersistentWarmSerialBridge, WarmVmTransportError> {
    let args = vec![
        "-d".to_string(),
        config.distro.clone(),
        "-e".to_string(),
        "python3".to_string(),
        "-u".to_string(),
        "-c".to_string(),
        WARM_AGENT_PERSISTENT_SERIAL_BRIDGE_PY.to_string(),
        agent_socket.to_string(),
        WARM_AGENT_MAX_FRAME_BYTES.to_string(),
    ];
    let mut command = TokioCommand::new(config.wsl_exe());
    command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    hide_command_window(&mut command);
    let mut child = command.spawn().map_err(|error| {
        WarmVmTransportError::Transport(format!(
            "failed to spawn persistent warm-agent bridge for handle {handle_id} via `{}`: {error}",
            config.wsl_exe().to_string_lossy()
        ))
    })?;
    let stdin = child.stdin.take().ok_or_else(|| {
        WarmVmTransportError::Transport("persistent warm-agent bridge stdin missing".to_string())
    })?;
    let stdout = child.stdout.take().ok_or_else(|| {
        WarmVmTransportError::Transport("persistent warm-agent bridge stdout missing".to_string())
    })?;
    let stderr_task = child.stderr.take().map(|mut stderr| {
        tokio::spawn(async move {
            read_bounded_text_tail(&mut stderr, WARM_AGENT_BRIDGE_STDERR_TAIL_BYTES).await
        })
    });
    Ok(PersistentWarmSerialBridge {
        child,
        stdin,
        stdout: BufReader::new(stdout).lines(),
        stderr_task,
    })
}

fn encode_serial_agent_bridge_frame_arg(frame: &str) -> Result<String, SandboxAdapterError> {
    if frame.len() > SERIAL_AGENT_BRIDGE_MAX_ARG_FRAME_BYTES {
        return Err(spawn_failed(format!(
            "persistent guest channel frame exceeds argv bridge limit: {} > {}",
            frame.len(),
            SERIAL_AGENT_BRIDGE_MAX_ARG_FRAME_BYTES
        )));
    }
    Ok(BASE64.encode(frame.as_bytes()))
}

/// Poll inside WSL until `path` exists (for example an API socket or serial
/// agent socket a booting persistent VM creates) or `timeout_ms` elapses. Used to confirm a persistent
/// or restored VM actually came up before a handle is minted against it.
async fn wait_for_wsl_path(
    config: &CloudHypervisorConfig,
    path: &str,
    timeout_ms: u64,
) -> Result<(), SandboxAdapterError> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        let probe = run_wsl_sh(
            config,
            &format!(
                "test -e {p} && echo HSK_PATH_OK || echo HSK_PATH_MISSING",
                p = sh_quote_wsl(path)
            ),
            PROBE_TIMEOUT_MS,
        )
        .await?;
        if String::from_utf8_lossy(&probe.stdout).contains("HSK_PATH_OK") {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(snapshot_failed(format!(
                "persistent VM did not create `{path}` within {timeout_ms}ms (CH failed to boot)"
            )));
        }
        tokio::time::sleep(Duration::from_millis(PERSISTENT_POLL_INTERVAL_MS)).await;
    }
}

/// Build the `wsl.exe -d <distro> -e <ch_remote> --api-socket <sock> <sub...>`
/// argv used to drive a live persistent VM (pause / snapshot).
fn ch_remote_args(
    config: &CloudHypervisorConfig,
    api_socket: &str,
    subcommand: &[String],
) -> Vec<String> {
    let mut args = vec![
        "-d".to_string(),
        config.distro().to_string(),
        "-e".to_string(),
        config.ch_remote_bin().to_string(),
        "--api-socket".to_string(),
        api_socket.to_string(),
    ];
    args.extend(subcommand.iter().cloned());
    args
}

/// Extract the base64 serial-tar between `---HSK-FILES-BEGIN---` and
/// `---HSK-FILES-END---`, decode + untar it inside WSL to a staging dir, then
/// copy each ReadWrite bind's guest-path contents back to its host bind path
/// (via `/mnt/<drive>/...`). Fails closed if the files section is absent.
async fn write_back_rw_binds(
    config: &CloudHypervisorConfig,
    exec_root: &str,
    serial_text: &str,
    binds: &[BindRecord],
) -> Result<(), SandboxAdapterError> {
    let files_b64 = parse_files_section(serial_text).ok_or_else(|| {
        spawn_failed(
            "read-write bind declared but guest emitted no ---HSK-FILES--- section; \
             write-back cannot be honored (failing closed rather than silently dropping writes)",
        )
    })?;

    let stage = format!("{exec_root}/back");
    // Decode the base64 tar on stdin, write it, untar into the staging dir.
    let untar_script = format!(
        "set -e; mkdir -p {stage}; base64 -d > {tar}; tar -C {stage} -xf {tar}; echo HSK_UNTAR_OK",
        stage = sh_quote_wsl(&stage),
        tar = sh_quote_wsl(&format!("{exec_root}/back.tar")),
    );
    let untar = run_host_command(
        config.wsl_exe(),
        &[
            "-d".to_string(),
            config.distro().to_string(),
            "-e".to_string(),
            "sh".to_string(),
            "-c".to_string(),
            untar_script,
        ],
        Some(Bytes::from(files_b64.into_bytes())),
        Some(PROBE_TIMEOUT_MS),
        Uuid::nil(),
    )
    .await?;
    if untar.exit_code != 0 || !String::from_utf8_lossy(&untar.stdout).contains("HSK_UNTAR_OK") {
        return Err(spawn_failed(format!(
            "write-back untar failed (exit {}): {}",
            untar.exit_code,
            untar.stderr_text()
        )));
    }

    // Copy each RW bind's staged contents back onto the host bind path.
    for bind in binds.iter().filter(|b| b.mode == BindMode::ReadWrite) {
        let host_dst = windows_to_wsl_path(&bind.host_path)?;
        let staged = format!("{stage}/{}", bind.guest_rel);
        let copy_script = format!(
            "set -e; if [ -d {staged} ]; then mkdir -p {dst}; cp -a {staged}/. {dst}/; fi; echo HSK_COPY_OK",
            staged = sh_quote_wsl(&staged),
            dst = sh_quote_wsl(&host_dst),
        );
        let copy = run_wsl_sh(config, &copy_script, PROBE_TIMEOUT_MS).await?;
        if copy.exit_code != 0 || !String::from_utf8_lossy(&copy.stdout).contains("HSK_COPY_OK") {
            return Err(spawn_failed(format!(
                "write-back copy to host bind `{}` failed (exit {}): {}",
                bind.host_path.display(),
                copy.exit_code,
                copy.stderr_text()
            )));
        }
    }
    Ok(())
}

/// Extract the single base64 blob between the FILES markers (the init script
/// emits exactly one `base64 -w0` line, then a blank line, then the END marker).
fn parse_files_section(serial_text: &str) -> Option<String> {
    let begin = serial_text.find(HSK_FILES_BEGIN_MARKER)?;
    let after_begin = begin + HSK_FILES_BEGIN_MARKER.len();
    let rel_end = serial_text[after_begin..].find(HSK_FILES_END_MARKER)?;
    let end = after_begin + rel_end;
    // Keep only base64 alphabet chars; this drops the framing newlines/CRs the
    // serial console interleaves around the single `base64 -w0` payload line.
    let blob: String = serial_text[after_begin..end]
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '='))
        .collect();
    if blob.is_empty() {
        None
    } else {
        Some(blob)
    }
}

/// Host-process runner mirroring the Docker/Podman bridge style: hides the
/// console window on Windows, enforces a timeout, and maps spawn/wait failures
/// to typed adapter errors.
async fn run_host_command(
    executable: &Path,
    args: &[String],
    stdin: Option<Bytes>,
    timeout_ms: Option<u64>,
    handle_id: Uuid,
) -> Result<CliOutput, SandboxAdapterError> {
    let start = Instant::now();
    let mut command = TokioCommand::new(executable);
    command
        .args(args)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    hide_command_window(&mut command);

    let mut child = command
        .spawn()
        .map_err(|error| SandboxAdapterError::AdapterUnavailable {
            adapter_id: AdapterId::new(CLOUD_HYPERVISOR_ADAPTER_ID),
            reason: format!(
                "failed to spawn `{}`: {error}",
                executable.to_string_lossy()
            ),
        })?;

    if let Some(input) = stdin {
        if let Some(mut child_stdin) = child.stdin.take() {
            child_stdin
                .write_all(&input)
                .await
                .map_err(|error| spawn_failed(format!("command stdin write failed: {error}")))?;
            child_stdin
                .shutdown()
                .await
                .map_err(|error| spawn_failed(format!("command stdin close failed: {error}")))?;
        }
    }

    let wait = child.wait_with_output();
    let output = if let Some(timeout_ms) = timeout_ms {
        tokio::time::timeout(Duration::from_millis(timeout_ms), wait)
            .await
            .map_err(|_| timed_out(handle_id, timeout_ms))?
    } else {
        wait.await
    }
    .map_err(|error| spawn_failed(format!("command wait failed: {error}")))?;

    Ok(CliOutput {
        exit_code: output.status.code().unwrap_or(-1),
        stdout: Bytes::from(output.stdout),
        stderr: Bytes::from(output.stderr),
        duration_ms: start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CliOutput {
    exit_code: i32,
    stdout: Bytes,
    stderr: Bytes,
    #[allow(dead_code)]
    duration_ms: u64,
}

impl CliOutput {
    fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr).trim().to_string()
    }
}

/// WSL CLI commands like `wsl -l -q` emit UTF-16LE; runtime `-e cat` of a serial
/// log emits raw UTF-8. Detect heavy NUL density to decode UTF-16, else UTF-8.
fn decode_wsl_output(bytes: &[u8]) -> String {
    let nul_count = bytes.iter().filter(|byte| **byte == 0).count();
    if nul_count > bytes.len().saturating_div(4) {
        let mut units = Vec::with_capacity(bytes.len() / 2);
        for chunk in bytes.chunks(2) {
            if chunk.len() == 2 {
                units.push(u16::from_le_bytes([chunk[0], chunk[1]]));
            }
        }
        String::from_utf16_lossy(&units)
            .trim_start_matches('\u{feff}')
            .to_string()
    } else {
        String::from_utf8_lossy(bytes).to_string()
    }
}

fn hide_command_window(command: &mut TokioCommand) {
    #[cfg(windows)]
    {
        command.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = command;
    }
}

fn spawn_failed(reason: impl ToString) -> SandboxAdapterError {
    SandboxAdapterError::SpawnFailed {
        adapter_id: AdapterId::new(CLOUD_HYPERVISOR_ADAPTER_ID),
        reason: reason.to_string(),
    }
}

fn net_policy_failed(reason: impl ToString) -> SandboxAdapterError {
    SandboxAdapterError::NetPolicyApplyFailed {
        adapter_id: AdapterId::new(CLOUD_HYPERVISOR_ADAPTER_ID),
        reason: reason.to_string(),
    }
}

/// Snapshot-clone uniqueness check (pure, unit-testable). Given each handle's
/// `(restored_from, killed)` provenance, return `true` when resuming
/// `snapshot_dir` would create a SECOND concurrently-live VM from the same
/// snapshot — i.e. a live (non-killed) handle was already restored from it.
///
/// CH resume cannot reseed a running guest's identity/entropy (no VMGenID
/// device), so two live restores of one snapshot silently share the guest
/// system UUID, entropy pool, and any baked-in secrets. `restore()` refuses when
/// this returns `true`. Killed handles are excluded (a snapshot is released for a
/// subsequent sequential restore once its prior VM is torn down).
fn snapshot_has_live_clone<'a>(
    handles: impl Iterator<Item = (Option<&'a str>, bool)>,
    snapshot_dir: &str,
) -> bool {
    handles
        .filter(|(_, killed)| !*killed)
        .any(|(restored_from, _)| restored_from == Some(snapshot_dir))
}

fn snapshot_failed(reason: impl ToString) -> SandboxAdapterError {
    SandboxAdapterError::SnapshotFailed {
        adapter_id: AdapterId::new(CLOUD_HYPERVISOR_ADAPTER_ID),
        reason: reason.to_string(),
    }
}

fn bytes_to_mib_ceil(bytes: u64) -> Result<u32, SandboxAdapterError> {
    const MIB: u64 = 1024 * 1024;
    if bytes == 0 {
        return Err(snapshot_failed(
            "Cloud Hypervisor snapshot config memory.size must be greater than zero",
        ));
    }
    let mib = bytes.saturating_add(MIB - 1) / MIB;
    u32::try_from(mib).map_err(|_| {
        snapshot_failed(format!(
            "Cloud Hypervisor snapshot config memory.size {bytes} bytes exceeds u32 MiB range"
        ))
    })
}

fn checked_mib(value: u64, unit_mib: u64, original: &str) -> Result<u32, SandboxAdapterError> {
    let mib = value.checked_mul(unit_mib).ok_or_else(|| {
        snapshot_failed(format!(
            "Cloud Hypervisor snapshot config memory.size `{original}` overflows MiB range"
        ))
    })?;
    if mib == 0 {
        return Err(snapshot_failed(
            "Cloud Hypervisor snapshot config memory.size must be greater than zero",
        ));
    }
    u32::try_from(mib).map_err(|_| {
        snapshot_failed(format!(
            "Cloud Hypervisor snapshot config memory.size `{original}` exceeds u32 MiB range"
        ))
    })
}

fn parse_memory_size_string_to_mib(value: &str) -> Result<u32, SandboxAdapterError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(snapshot_failed(
            "Cloud Hypervisor snapshot config memory.size string is empty",
        ));
    }
    let digit_len = trimmed
        .bytes()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    if digit_len == 0 {
        return Err(snapshot_failed(format!(
            "Cloud Hypervisor snapshot config memory.size `{trimmed}` does not start with digits"
        )));
    }
    let number = trimmed[..digit_len].parse::<u64>().map_err(|error| {
        snapshot_failed(format!(
            "Cloud Hypervisor snapshot config memory.size `{trimmed}` is not numeric: {error}"
        ))
    })?;
    let suffix = trimmed[digit_len..].trim().to_ascii_lowercase();
    match suffix.as_str() {
        "" | "b" => bytes_to_mib_ceil(number),
        "k" | "kb" | "kib" => {
            let bytes = number.checked_mul(1024).ok_or_else(|| {
                snapshot_failed(format!(
                    "Cloud Hypervisor snapshot config memory.size `{trimmed}` overflows bytes"
                ))
            })?;
            bytes_to_mib_ceil(bytes)
        }
        "m" | "mb" | "mib" => checked_mib(number, 1, trimmed),
        "g" | "gb" | "gib" => checked_mib(number, 1024, trimmed),
        other => Err(snapshot_failed(format!(
            "Cloud Hypervisor snapshot config memory.size `{trimmed}` has unsupported suffix `{other}`"
        ))),
    }
}

fn parse_cloud_hypervisor_snapshot_config_memory_mib(
    config_json: &str,
) -> Result<u32, SandboxAdapterError> {
    let value: serde_json::Value = serde_json::from_str(config_json).map_err(|error| {
        snapshot_failed(format!(
            "Cloud Hypervisor snapshot config.json is invalid JSON: {error}"
        ))
    })?;
    let size = value.pointer("/memory/size").ok_or_else(|| {
        snapshot_failed("Cloud Hypervisor snapshot config.json missing memory.size")
    })?;
    match size {
        serde_json::Value::Number(number) => number
            .as_u64()
            .ok_or_else(|| {
                snapshot_failed(
                    "Cloud Hypervisor snapshot config memory.size must be an unsigned integer",
                )
            })
            .and_then(bytes_to_mib_ceil),
        serde_json::Value::String(value) => parse_memory_size_string_to_mib(value),
        other => Err(snapshot_failed(format!(
            "Cloud Hypervisor snapshot config memory.size must be a number or string, got {other}"
        ))),
    }
}

async fn read_cloud_hypervisor_snapshot_config_memory_mib(
    config: &CloudHypervisorConfig,
    snapshot_dir: &str,
) -> Result<u32, SandboxAdapterError> {
    let config_path = format!("{}/config.json", snapshot_dir.trim_end_matches('/'));
    let output = run_wsl_sh(
        config,
        &format!("cat {path}", path = sh_quote_wsl(&config_path)),
        PROBE_TIMEOUT_MS,
    )
    .await?;
    if output.exit_code != 0 {
        return Err(snapshot_failed(format!(
            "failed to read Cloud Hypervisor snapshot config `{config_path}` (exit {}): {}",
            output.exit_code,
            output.stderr_text()
        )));
    }
    parse_cloud_hypervisor_snapshot_config_memory_mib(&String::from_utf8_lossy(&output.stdout))
}

fn resolve_restore_memory_mib_from_snapshot_metadata(
    config_memory_mib: u32,
    marker_memory_mib: Option<u32>,
    budget_enforced: bool,
) -> Result<u32, SandboxAdapterError> {
    if config_memory_mib == 0 {
        return Err(snapshot_failed(
            "Cloud Hypervisor snapshot config resolved zero MiB memory",
        ));
    }
    if let Some(marker_mib) = marker_memory_mib {
        if marker_mib != config_memory_mib && budget_enforced {
            return Err(snapshot_failed(format!(
                "committed-memory snapshot marker ({marker_mib}M) disagrees with Cloud \
                 Hypervisor config.json memory.size ({config_memory_mib}M); refusing restore \
                 while committed-memory admission is enforced"
            )));
        }
    }
    Ok(config_memory_mib)
}

fn parse_committed_memory_marker_value(value: &str) -> Result<Option<u32>, SandboxAdapterError> {
    let Some(line) = value.lines().find(|line| !line.trim().is_empty()) else {
        return Ok(None);
    };
    let parsed = line.trim().parse::<u32>().map_err(|error| {
        snapshot_failed(format!(
            "invalid committed-memory snapshot marker value `{}`: {error}",
            line.trim()
        ))
    })?;
    if parsed == 0 {
        return Err(snapshot_failed(
            "invalid committed-memory snapshot marker value `0`: memory reservation must be >0 MiB",
        ));
    }
    Ok(Some(parsed))
}

async fn write_committed_memory_snapshot_marker(
    config: &CloudHypervisorConfig,
    snapshot_dir: &str,
    memory_mib: u32,
) -> Result<(), SandboxAdapterError> {
    if memory_mib == 0 {
        return Err(snapshot_failed(
            "cannot write committed-memory snapshot marker for a zero-sized reservation",
        ));
    }
    let marker = format!(
        "{}/{}",
        snapshot_dir.trim_end_matches('/'),
        COMMITTED_MEMORY_SNAPSHOT_MARKER_FILE
    );
    let output = run_wsl_sh(
        config,
        &format!(
            "printf '%s\\n' {memory_mib} > {marker} && echo HSK_COMMITTED_MEMORY_MARKER_OK",
            memory_mib = memory_mib,
            marker = sh_quote_wsl(&marker)
        ),
        PROBE_TIMEOUT_MS,
    )
    .await?;
    if output.exit_code != 0
        || !String::from_utf8_lossy(&output.stdout).contains("HSK_COMMITTED_MEMORY_MARKER_OK")
    {
        return Err(snapshot_failed(format!(
            "failed to write committed-memory snapshot marker `{marker}` (exit {}): {}",
            output.exit_code,
            output.stderr_text()
        )));
    }
    Ok(())
}

async fn read_committed_memory_snapshot_marker(
    config: &CloudHypervisorConfig,
    snapshot_dir: &str,
) -> Result<Option<u32>, SandboxAdapterError> {
    let marker = format!(
        "{}/{}",
        snapshot_dir.trim_end_matches('/'),
        COMMITTED_MEMORY_SNAPSHOT_MARKER_FILE
    );
    let output = run_wsl_sh(
        config,
        &format!(
            "if test -f {marker}; then cat {marker}; fi",
            marker = sh_quote_wsl(&marker)
        ),
        PROBE_TIMEOUT_MS,
    )
    .await?;
    if output.exit_code != 0 {
        return Err(snapshot_failed(format!(
            "failed to read committed-memory snapshot marker `{marker}` (exit {}): {}",
            output.exit_code,
            output.stderr_text()
        )));
    }
    parse_committed_memory_marker_value(&String::from_utf8_lossy(&output.stdout))
}

async fn write_warm_agent_snapshot_marker(
    config: &CloudHypervisorConfig,
    snapshot_dir: &str,
    guest_path: &str,
) -> Result<(), SandboxAdapterError> {
    validate_warm_agent_guest_path(guest_path)
        .map_err(|error| snapshot_failed(format!("invalid warm-agent snapshot marker: {error}")))?;
    let marker = format!(
        "{}/{}",
        snapshot_dir.trim_end_matches('/'),
        WARM_AGENT_SNAPSHOT_MARKER_FILE
    );
    let output = run_wsl_sh(
        config,
        &format!(
            "printf '%s\\n' {path} > {marker} && echo HSK_WARM_AGENT_MARKER_OK",
            path = sh_quote_wsl(guest_path),
            marker = sh_quote_wsl(&marker)
        ),
        PROBE_TIMEOUT_MS,
    )
    .await?;
    if output.exit_code != 0
        || !String::from_utf8_lossy(&output.stdout).contains("HSK_WARM_AGENT_MARKER_OK")
    {
        return Err(snapshot_failed(format!(
            "failed to write warm-agent snapshot marker `{marker}` (exit {}): {}",
            output.exit_code,
            output.stderr_text()
        )));
    }
    Ok(())
}

async fn read_warm_agent_snapshot_marker(
    config: &CloudHypervisorConfig,
    snapshot_dir: &str,
) -> Result<Option<String>, SandboxAdapterError> {
    let marker = format!(
        "{}/{}",
        snapshot_dir.trim_end_matches('/'),
        WARM_AGENT_SNAPSHOT_MARKER_FILE
    );
    let output = run_wsl_sh(
        config,
        &format!(
            "if test -f {marker}; then cat {marker}; fi",
            marker = sh_quote_wsl(&marker)
        ),
        PROBE_TIMEOUT_MS,
    )
    .await?;
    if output.exit_code != 0 {
        return Err(snapshot_failed(format!(
            "failed to read warm-agent snapshot marker `{marker}` (exit {}): {}",
            output.exit_code,
            output.stderr_text()
        )));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let Some(line) = stdout.lines().find(|line| !line.is_empty()) else {
        return Ok(None);
    };
    validate_warm_agent_guest_path(line).map_err(|error| {
        snapshot_failed(format!(
            "invalid warm-agent snapshot marker `{marker}` value: {error}"
        ))
    })?;
    Ok(Some(line.to_string()))
}

fn unavailable(reason: impl ToString) -> SandboxAdapterError {
    SandboxAdapterError::AdapterUnavailable {
        adapter_id: AdapterId::new(CLOUD_HYPERVISOR_ADAPTER_ID),
        reason: reason.to_string(),
    }
}

fn timed_out(handle_id: Uuid, timeout_ms: u64) -> SandboxAdapterError {
    let _ = handle_id;
    SandboxAdapterError::SpawnFailed {
        adapter_id: AdapterId::new(CLOUD_HYPERVISOR_ADAPTER_ID),
        reason: format!("microVM boot/exec timed out after {timeout_ms}ms"),
    }
}
