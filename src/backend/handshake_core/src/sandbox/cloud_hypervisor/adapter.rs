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
    #[cfg(test)]
    warm_agent_package_validator:
        Option<fn(&Path) -> Result<WarmAgentGuestPackageManifest, WarmAgentPackageError>>,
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
        #[cfg(test)]
        if let Some(validator) = self.warm_agent_package_validator {
            return validator(path);
        }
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

    #[cfg(test)]
    fn with_warm_agent_package_validator(
        mut self,
        validator: fn(&Path) -> Result<WarmAgentGuestPackageManifest, WarmAgentPackageError>,
    ) -> Self {
        self.warm_agent_package_validator = Some(validator);
        self
    }

    #[cfg(test)]
    fn with_committed_memory_budget_mib(mut self, budget_mib: u32) -> Self {
        self.committed_memory_budget_mib = Some(budget_mib.max(1));
        self.committed_memory_budget_config_error = None;
        self
    }

    #[cfg(test)]
    fn with_work_dir(mut self, work_dir: impl Into<String>) -> Self {
        self.work_dir = work_dir.into();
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
            #[cfg(test)]
            warm_agent_package_validator: None,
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
#[cfg(test)]
type RegistrationRollbackRoots = Arc<Mutex<Vec<String>>>;
#[cfg(test)]
type SnapshotRollbackDirs = Arc<Mutex<Vec<String>>>;

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SnapshotRollbackResumeOutcome {
    Success,
    NonZeroExit,
    LaunchFailure,
}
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
    #[cfg(test)]
    registration_rollback_roots: RegistrationRollbackRoots,
    #[cfg(test)]
    registration_rollback_uses_host_fs: bool,
    #[cfg(test)]
    snapshot_rollback_dirs: SnapshotRollbackDirs,
    #[cfg(test)]
    snapshot_rollback_uses_host_fs: bool,
    #[cfg(test)]
    snapshot_rollback_resume_outcome: Option<SnapshotRollbackResumeOutcome>,
    #[cfg(test)]
    snapshot_rollback_resume_attempts: Arc<Mutex<Vec<SnapshotRollbackResumeOutcome>>>,
    #[cfg(test)]
    snapshot_rollback_skip_thread_spawn: bool,
    #[cfg(test)]
    snapshot_rollback_skip_runtime_build: bool,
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
        #[cfg(test)]
        let completed_roots = self.adapter.registration_rollback_roots.clone();
        #[cfg(test)]
        let use_host_fs = self.adapter.registration_rollback_uses_host_fs;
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
                        #[cfg(test)]
                        if use_host_fs {
                            return remove_host_test_root_bounded(&root).await;
                        }
                        reclaim_cancelled_vm_root_bounded(&config, &root).await
                    });
                    if let Ok(mut roots) = pending_roots.lock() {
                        roots.remove(&vm_root);
                    }
                    #[cfg(test)]
                    if cleaned {
                        if let Ok(mut roots) = completed_roots.lock() {
                            roots.push(vm_root);
                        }
                    }
                    #[cfg(not(test))]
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
        #[cfg(test)]
        let completed_dirs = adapter.snapshot_rollback_dirs.clone();
        #[cfg(test)]
        let use_host_fs = adapter.snapshot_rollback_uses_host_fs;
        #[cfg(test)]
        let resume_outcome = adapter.snapshot_rollback_resume_outcome;
        #[cfg(test)]
        let resume_attempts = adapter.snapshot_rollback_resume_attempts.clone();
        #[cfg(test)]
        let skip_thread_spawn = adapter.snapshot_rollback_skip_thread_spawn;
        #[cfg(test)]
        let skip_runtime_build = adapter.snapshot_rollback_skip_runtime_build;
        let cleanup_dir = snapshot_dir.clone();

        // A failed thread spawn cannot run async cleanup. Keep the exact
        // pending-snapshot ownership and directory intact so a later exact
        // handle kill can drain it; never pretend the paused boundary was
        // recovered.
        #[cfg(test)]
        if skip_thread_spawn {
            return;
        }
        let _ = std::thread::Builder::new()
            .name("hsk-ch-snapshot-rollback".to_string())
            .spawn(move || {
                #[cfg(test)]
                if skip_runtime_build {
                    return;
                }
                if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    let cleaned = runtime.block_on(async move {
                        if resume_required {
                            #[cfg(test)]
                            let resumed = if let Some(outcome) = resume_outcome {
                                if let Ok(mut attempts) = resume_attempts.lock() {
                                    attempts.push(outcome);
                                }
                                matches!(outcome, SnapshotRollbackResumeOutcome::Success)
                            } else {
                                resume_source_vm(&config, &api_socket).await
                            };
                            #[cfg(not(test))]
                            let resumed = resume_source_vm(&config, &api_socket).await;
                            if !resumed {
                                return false;
                            }
                        }
                        #[cfg(test)]
                        if use_host_fs {
                            return remove_host_test_root_bounded(&cleanup_dir).await;
                        }
                        remove_wsl_path(&config, &cleanup_dir).await
                    });
                    if cleaned {
                        adapter.release_pending_snapshot_ownership(handle_id, &snapshot_dir);
                        #[cfg(test)]
                        if let Ok(mut dirs) = completed_dirs.lock() {
                            dirs.push(snapshot_dir);
                        }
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
            #[cfg(test)]
            registration_rollback_roots: Arc::new(Mutex::new(Vec::new())),
            #[cfg(test)]
            registration_rollback_uses_host_fs: false,
            #[cfg(test)]
            snapshot_rollback_dirs: Arc::new(Mutex::new(Vec::new())),
            #[cfg(test)]
            snapshot_rollback_uses_host_fs: false,
            #[cfg(test)]
            snapshot_rollback_resume_outcome: None,
            #[cfg(test)]
            snapshot_rollback_resume_attempts: Arc::new(Mutex::new(Vec::new())),
            #[cfg(test)]
            snapshot_rollback_skip_thread_spawn: false,
            #[cfg(test)]
            snapshot_rollback_skip_runtime_build: false,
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
            #[cfg(test)]
            let removed = if self.snapshot_rollback_uses_host_fs {
                remove_host_test_root_bounded(&snapshot_dir).await
            } else {
                remove_wsl_path(&self.config, &snapshot_dir).await
            };
            #[cfg(not(test))]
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

    #[cfg(test)]
    fn committed_memory_used_mib_for_test(&self) -> u64 {
        let Some(registry) = COMMITTED_MEMORY_REGISTRY.get() else {
            return 0;
        };
        let registry = registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        registry
            .get(&self.committed_memory_registry_key())
            .map(|state| state.used_mib)
            .unwrap_or(0)
    }

    /// Test-only constructor that builds an adapter with empty registries and a
    /// default config WITHOUT probing WSL/KVM. Used by the snapshot-clone
    /// concurrency + reservation-leak fail-scenario tests to exercise the real
    /// `try_reserve_restore` / `release_restore_reservation` gate logic on the
    /// real adapter state. It never boots a VM, so it is host-agnostic.
    #[cfg(test)]
    fn new_for_test() -> Self {
        Self {
            config: CloudHypervisorConfig::default(),
            owner_token: Uuid::now_v7().to_string(),
            handles: Arc::new(Mutex::new(HashMap::new())),
            persistent_children: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            pending_vm_roots: Arc::new(Mutex::new(HashSet::new())),
            pending_snapshot_dirs: Arc::new(Mutex::new(HashMap::new())),
            persistent_exec_locks: Arc::new(Mutex::new(HashMap::new())),
            warm_agent_bridges: Arc::new(Mutex::new(HashMap::new())),
            registration_rollback_roots: Arc::new(Mutex::new(Vec::new())),
            registration_rollback_uses_host_fs: false,
            snapshot_rollback_dirs: Arc::new(Mutex::new(Vec::new())),
            snapshot_rollback_uses_host_fs: false,
            snapshot_rollback_resume_outcome: None,
            snapshot_rollback_resume_attempts: Arc::new(Mutex::new(Vec::new())),
            snapshot_rollback_skip_thread_spawn: false,
            snapshot_rollback_skip_runtime_build: false,
        }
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

#[cfg(test)]
async fn remove_host_test_root_bounded(path: &str) -> bool {
    let path = Path::new(path);
    for _ in 0..50 {
        match std::fs::remove_dir_all(path) {
            Ok(()) => return true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return true,
            Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    }
    !path.exists()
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::sandbox::{ImageRef, TrustClass};

    use super::super::warm_agent_package::{
        manifest_for_test_recorded_probe_artifact, package_manifest_path_for_agent,
        validate_warm_agent_package_manifest_candidate, WARM_AGENT_PACKAGE_AGENT_BINARY_MARKER,
        WARM_AGENT_PACKAGE_LLAMA_SERVER_MARKERS,
    };
    use super::*;

    // ------------------------------------------------------------------
    // MT-172 batch-11 item 2: cancellation rollback guards (WP-1 98efa4d0
    // sandbox/cloud_hypervisor/adapter.rs tests 6190-6600). The drop paths are
    // driven through the real guards with host-filesystem roots (cfg(test)
    // seams); no WSL/KVM host is needed.
    // ------------------------------------------------------------------

    fn spawn_registration_test_sleeper() -> Child {
        #[cfg(windows)]
        let mut command = {
            let mut command = TokioCommand::new("powershell.exe");
            command.args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Start-Sleep -Seconds 30",
            ]);
            command
        };
        #[cfg(not(windows))]
        let mut command = {
            let mut command = TokioCommand::new("sh");
            command.args(["-c", "sleep 30"]);
            command
        };
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        hide_command_window(&mut command);
        command.spawn().expect("spawn cancellation-boundary sleeper")
    }

    fn rollback_test_root(label: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("hsk-{label}-{}", Uuid::now_v7().simple()));
        std::fs::create_dir_all(&path).expect("create rollback test root");
        std::fs::write(path.join("partial-state"), b"must be removed")
            .expect("write rollback test sentinel");
        path
    }

    fn rollback_test_handle() -> ProcessHandle {
        ProcessHandle::new(
            AdapterId::new(CLOUD_HYPERVISOR_ADAPTER_ID),
            None,
            format!("hsk-ch-persistent-{}", Uuid::now_v7().simple()),
        )
    }

    #[tokio::test]
    async fn cancellation_while_child_registry_is_held_rolls_back_registration() {
        let mut adapter = CloudHypervisorAdapter::new_for_test();
        let vm_root_path = rollback_test_root("registration-cancel");
        let vm_root = vm_root_path.to_string_lossy().to_string();
        adapter.config = adapter
            .config
            .clone()
            .with_work_dir(vm_root.clone())
            .with_committed_memory_budget_mib(128);
        adapter.registration_rollback_uses_host_fs = true;

        let held_child_registry = adapter.persistent_children.lock().await;
        let task_adapter = adapter.clone();
        let (at_boundary_tx, at_boundary_rx) = tokio::sync::oneshot::channel();
        let handle_id = Uuid::now_v7();
        let task_root = vm_root.clone();
        let registration = tokio::spawn(async move {
            let mut memory_reservation = task_adapter
                .reserve_committed_memory_mib(64)
                .expect("reserve test committed memory");
            let mut rollback = PersistentRegistrationRollback::new(
                task_adapter.clone(),
                handle_id,
                task_root.clone(),
            )
            .expect("register pending test root");
            let mut state = HandleState::default();
            state.persistent = Some(PersistentVm {
                api_socket: format!("{task_root}/ch.sock"),
                agent_socket: format!("{task_root}/agent.sock"),
                serial_log: format!("{task_root}/serial.log"),
                vm_root: task_root,
                warm_agent_guest_path: None,
            });
            state.committed_memory_mib = 64;
            task_adapter
                .handles
                .lock()
                .expect("test handle registry")
                .insert(handle_id, state);
            let child = spawn_registration_test_sleeper();
            let child_pid = child.id().expect("cancellation-boundary child PID");
            rollback.retain_child(child);
            at_boundary_tx
                .send(child_pid)
                .expect("signal blocked registration boundary");
            task_adapter
                .commit_persistent_registration(handle_id, &mut memory_reservation, &mut rollback)
                .await;
        });

        let child_pid = at_boundary_rx
            .await
            .expect("registration reached held child-registry boundary");
        assert!(
            adapter.handles.lock().unwrap().contains_key(&handle_id),
            "precondition: handle is visible before child registration"
        );
        assert_eq!(adapter.committed_memory_used_mib_for_test(), 64);
        assert!(adapter.pending_vm_roots.lock().unwrap().contains(&vm_root));
        assert!(
            adapter
                .live_vm_roots()
                .expect("registries")
                .contains(&vm_root),
            "an in-flight root is owned by this adapter, never an orphan candidate"
        );

        registration.abort();
        let join_error = registration
            .await
            .expect_err("registration task must be cancelled at the mutex boundary");
        assert!(join_error.is_cancelled());
        drop(held_child_registry);

        assert!(
            !adapter.handles.lock().unwrap().contains_key(&handle_id),
            "cancelled registration must remove its prematurely visible handle"
        );
        assert_eq!(
            adapter.committed_memory_used_mib_for_test(),
            0,
            "cancelled registration must release its committed-memory reservation exactly once"
        );
        assert!(adapter.persistent_children.lock().await.is_empty());

        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let child_dead = !host_process_is_alive(child_pid)
                .expect("query cancellation-boundary child liveness");
            let root_removed = !vm_root_path.exists();
            let cleanup_recorded = adapter
                .registration_rollback_roots
                .lock()
                .unwrap()
                .iter()
                .any(|root| root == &vm_root);
            if child_dead && root_removed && cleanup_recorded {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "bounded rollback did not prove child death/root removal: child_dead={child_dead} root_removed={root_removed} cleanup_recorded={cleanup_recorded}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!adapter.pending_vm_roots.lock().unwrap().contains(&vm_root));
        assert_eq!(
            adapter
                .registration_rollback_roots
                .lock()
                .unwrap()
                .as_slice(),
            &[vm_root],
            "completion is recorded only after the exact scratch root is actually removed"
        );
    }

    #[tokio::test]
    async fn committed_registration_disarms_rollback_and_keeps_handle_child_and_root() {
        let mut adapter = CloudHypervisorAdapter::new_for_test();
        let vm_root_path = rollback_test_root("registration-commit");
        let vm_root = vm_root_path.to_string_lossy().to_string();
        adapter.config = adapter
            .config
            .clone()
            .with_work_dir(vm_root.clone())
            .with_committed_memory_budget_mib(128);
        adapter.registration_rollback_uses_host_fs = true;
        let handle_id = Uuid::now_v7();
        let mut memory_reservation = adapter
            .reserve_committed_memory_mib(64)
            .expect("reserve test committed memory");
        let mut rollback =
            PersistentRegistrationRollback::new(adapter.clone(), handle_id, vm_root.clone())
                .expect("register pending test root");
        adapter
            .handles
            .lock()
            .unwrap()
            .insert(handle_id, HandleState::default());
        rollback.retain_child(spawn_registration_test_sleeper());
        adapter
            .commit_persistent_registration(handle_id, &mut memory_reservation, &mut rollback)
            .await;
        drop(rollback);
        drop(memory_reservation);
        tokio::time::sleep(Duration::from_millis(200)).await;

        assert!(adapter.handles.lock().unwrap().contains_key(&handle_id));
        assert_eq!(adapter.committed_memory_used_mib_for_test(), 64);
        assert!(!adapter.pending_vm_roots.lock().unwrap().contains(&vm_root));
        assert!(vm_root_path.exists(), "a committed registration keeps its root");
        assert!(adapter.registration_rollback_roots.lock().unwrap().is_empty());
        let mut child = adapter
            .persistent_children
            .lock()
            .await
            .remove(&handle_id)
            .expect("committed child is registered");
        let _ = child.start_kill();
        let _ = child.wait().await;
        adapter.release_committed_memory_mib(64);
        let _ = std::fs::remove_dir_all(&vm_root_path);
    }

    #[tokio::test]
    async fn snapshot_cancellation_cleans_prepared_and_pause_boundary_dirs() {
        for resume_required in [false, true] {
            let mut adapter = CloudHypervisorAdapter::new_for_test();
            adapter.snapshot_rollback_uses_host_fs = true;
            adapter.snapshot_rollback_resume_outcome = Some(SnapshotRollbackResumeOutcome::Success);
            let handle = rollback_test_handle();
            let handle_id = handle.id;
            let snapshot_path = rollback_test_root(if resume_required {
                "snapshot-cancel-paused"
            } else {
                "snapshot-cancel-prepared"
            });
            let snapshot_dir = snapshot_path.to_string_lossy().to_string();
            let task_adapter = adapter.clone();
            let task_snapshot_dir = snapshot_dir.clone();
            let (at_boundary_tx, at_boundary_rx) = tokio::sync::oneshot::channel();
            let task = tokio::spawn(async move {
                let mut rollback = SnapshotRollback::new(
                    task_adapter,
                    handle_id,
                    "/tmp/fake-api.sock".to_string(),
                    task_snapshot_dir,
                )
                .expect("register in-flight snapshot ownership");
                if resume_required {
                    rollback.mark_resume_required();
                }
                at_boundary_tx
                    .send(())
                    .expect("signal snapshot cancellation boundary");
                std::future::pending::<()>().await;
                rollback.disarm();
            });

            at_boundary_rx
                .await
                .expect("snapshot reached cancellation boundary");
            assert!(
                adapter
                    .pending_snapshot_dirs
                    .lock()
                    .unwrap()
                    .get(&handle_id)
                    .is_some_and(|dirs| dirs.contains(&snapshot_dir)),
                "the exact snapshot directory must be owned before an await can be cancelled"
            );
            task.abort();
            assert!(task
                .await
                .expect_err("snapshot task must cancel")
                .is_cancelled());

            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let root_removed = !snapshot_path.exists();
                let ownership_released = adapter
                    .pending_snapshot_dirs
                    .lock()
                    .unwrap()
                    .get(&handle_id)
                    .is_none_or(HashSet::is_empty);
                let cleanup_recorded = adapter
                    .snapshot_rollback_dirs
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|root| root == &snapshot_dir);
                if root_removed && ownership_released && cleanup_recorded {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "snapshot rollback did not remove exact residue: resume_required={resume_required} root_removed={root_removed} ownership_released={ownership_released} cleanup_recorded={cleanup_recorded}"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let attempts = adapter
                .snapshot_rollback_resume_attempts
                .lock()
                .unwrap()
                .clone();
            if resume_required {
                assert_eq!(
                    attempts,
                    vec![SnapshotRollbackResumeOutcome::Success],
                    "the actual paused rollback branch must positively prove resume before cleanup"
                );
            } else {
                assert!(attempts.is_empty());
            }
        }
    }

    #[tokio::test]
    async fn snapshot_rollback_retains_discoverable_ownership_when_resume_is_unproven() {
        for outcome in [
            SnapshotRollbackResumeOutcome::NonZeroExit,
            SnapshotRollbackResumeOutcome::LaunchFailure,
        ] {
            let mut adapter = CloudHypervisorAdapter::new_for_test();
            adapter.snapshot_rollback_uses_host_fs = true;
            adapter.snapshot_rollback_resume_outcome = Some(outcome);
            let handle_id = rollback_test_handle().id;
            let snapshot_path = rollback_test_root(match outcome {
                SnapshotRollbackResumeOutcome::NonZeroExit => "snapshot-resume-nonzero",
                SnapshotRollbackResumeOutcome::LaunchFailure => "snapshot-resume-launch",
                SnapshotRollbackResumeOutcome::Success => unreachable!(),
            });
            let snapshot_dir = snapshot_path.to_string_lossy().to_string();
            let mut rollback = SnapshotRollback::new(
                adapter.clone(),
                handle_id,
                "/tmp/fake-api.sock".to_string(),
                snapshot_dir.clone(),
            )
            .expect("register paused snapshot ownership");
            rollback.mark_resume_required();
            drop(rollback);

            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let attempts = adapter
                    .snapshot_rollback_resume_attempts
                    .lock()
                    .unwrap()
                    .clone();
                if attempts == vec![outcome] {
                    break;
                }
                assert!(Instant::now() < deadline, "resume failure was not observed");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(
                snapshot_path.exists(),
                "unproven resume must retain residue instead of deleting the evidence"
            );
            assert!(
                adapter
                    .pending_snapshot_dirs
                    .lock()
                    .unwrap()
                    .get(&handle_id)
                    .is_some_and(|dirs| dirs.contains(&snapshot_dir)),
                "unproven resume must retain exact-handle discoverability"
            );

            adapter
                .drain_pending_snapshot_dirs(handle_id)
                .await
                .expect("a later exact-handle teardown can drain retained residue");
            assert!(!snapshot_path.exists());
        }
    }

    #[tokio::test]
    async fn snapshot_rollback_thread_or_runtime_failure_retains_discoverable_ownership() {
        for fail_thread_spawn in [true, false] {
            let mut adapter = CloudHypervisorAdapter::new_for_test();
            adapter.snapshot_rollback_uses_host_fs = true;
            adapter.snapshot_rollback_resume_outcome = Some(SnapshotRollbackResumeOutcome::Success);
            adapter.snapshot_rollback_skip_thread_spawn = fail_thread_spawn;
            adapter.snapshot_rollback_skip_runtime_build = !fail_thread_spawn;
            let handle_id = rollback_test_handle().id;
            let snapshot_path = rollback_test_root(if fail_thread_spawn {
                "snapshot-cleanup-thread"
            } else {
                "snapshot-cleanup-runtime"
            });
            let snapshot_dir = snapshot_path.to_string_lossy().to_string();
            let mut rollback = SnapshotRollback::new(
                adapter.clone(),
                handle_id,
                "/tmp/fake-api.sock".to_string(),
                snapshot_dir.clone(),
            )
            .expect("register cleanup ownership");
            rollback.mark_resume_required();
            drop(rollback);
            tokio::time::sleep(Duration::from_millis(100)).await;

            assert!(snapshot_path.exists());
            assert!(adapter
                .snapshot_rollback_resume_attempts
                .lock()
                .unwrap()
                .is_empty());
            assert!(
                adapter
                    .pending_snapshot_dirs
                    .lock()
                    .unwrap()
                    .get(&handle_id)
                    .is_some_and(|dirs| dirs.contains(&snapshot_dir)),
                "cleanup startup failure must leave exact ownership discoverable"
            );
            adapter
                .drain_pending_snapshot_dirs(handle_id)
                .await
                .expect("exact teardown drains startup-failure residue");
            assert!(!snapshot_path.exists());
        }
    }

    #[tokio::test]
    async fn exact_handle_snapshot_drain_removes_all_registered_dirs() {
        let mut adapter = CloudHypervisorAdapter::new_for_test();
        adapter.snapshot_rollback_uses_host_fs = true;
        let handle_id = Uuid::now_v7();
        let other_handle_id = Uuid::now_v7();
        let paths = [
            rollback_test_root("snapshot-drain-pause-error"),
            rollback_test_root("snapshot-drain-verify-error"),
        ];
        let other_path = rollback_test_root("snapshot-drain-other-handle");
        adapter.pending_snapshot_dirs.lock().unwrap().insert(
            handle_id,
            paths
                .iter()
                .map(|path| path.to_string_lossy().to_string())
                .collect(),
        );
        adapter.pending_snapshot_dirs.lock().unwrap().insert(
            other_handle_id,
            [other_path.to_string_lossy().to_string()].into_iter().collect(),
        );

        adapter
            .drain_pending_snapshot_dirs(handle_id)
            .await
            .expect("drain exact handle snapshot ownership");

        assert!(paths.iter().all(|path| !path.exists()));
        assert!(
            adapter
                .pending_snapshot_dirs
                .lock()
                .unwrap()
                .get(&handle_id)
                .is_none_or(HashSet::is_empty),
            "successful drain must release exact in-flight ownership"
        );
        assert!(other_path.exists(), "another handle's in-flight snapshot is untouched");
        assert!(adapter
            .pending_snapshot_dirs
            .lock()
            .unwrap()
            .get(&other_handle_id)
            .is_some_and(|dirs| dirs.len() == 1));
        let _ = std::fs::remove_dir_all(&other_path);
    }

    fn minimal_static_x86_64_elf() -> Vec<u8> {
        let mut elf = vec![0_u8; 64 + 56];
        elf[0..4].copy_from_slice(b"\x7fELF");
        elf[4] = 2;
        elf[5] = 1;
        elf[6] = 1;
        elf[16..18].copy_from_slice(&3_u16.to_le_bytes());
        elf[18..20].copy_from_slice(&62_u16.to_le_bytes());
        elf[20..24].copy_from_slice(&1_u32.to_le_bytes());
        elf[32..40].copy_from_slice(&64_u64.to_le_bytes());
        elf[52..54].copy_from_slice(&64_u16.to_le_bytes());
        elf[54..56].copy_from_slice(&56_u16.to_le_bytes());
        elf[56..58].copy_from_slice(&1_u16.to_le_bytes());
        elf[64..68].copy_from_slice(&1_u32.to_le_bytes());
        elf
    }

    fn marked_warm_agent_elf() -> Vec<u8> {
        let mut elf = minimal_static_x86_64_elf();
        elf.extend_from_slice(WARM_AGENT_PACKAGE_AGENT_BINARY_MARKER.as_bytes());
        elf
    }

    fn marked_llama_server_elf() -> Vec<u8> {
        let mut elf = minimal_static_x86_64_elf();
        for marker in WARM_AGENT_PACKAGE_LLAMA_SERVER_MARKERS {
            elf.extend_from_slice(marker.as_bytes());
        }
        elf
    }

    fn static_warm_agent_fixture(label: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "hsk-ch-warm-agent-{label}-{}",
            Uuid::now_v7().simple()
        ));
        std::fs::create_dir_all(&dir).expect("create warm-agent fixture dir");
        let agent = dir.join("hsk-warm-agent");
        std::fs::write(&agent, marked_warm_agent_elf()).expect("write static warm-agent fixture");
        let llama_server = dir.join("llama-server");
        std::fs::write(&llama_server, marked_llama_server_elf())
            .expect("write static llama-server fixture");
        let manifest =
            manifest_for_test_recorded_probe_artifact(&agent).expect("warm-agent package manifest");
        std::fs::write(
            package_manifest_path_for_agent(&agent).expect("manifest path"),
            serde_json::to_vec_pretty(&manifest).expect("manifest json"),
        )
        .expect("write warm-agent package manifest");
        (dir, agent)
    }

    fn test_warm_agent_package_validator(
        path: &Path,
    ) -> Result<WarmAgentGuestPackageManifest, WarmAgentPackageError> {
        validate_warm_agent_package_manifest_candidate(path)
    }

    const FAKE_LIVE_WARM_AGENT_SH: &str = r#"#!/bin/sh
json_value() {
  key="$1"
  value="${line#*\"$key\":\"}"
  value="${value%%\"*}"
  printf '%s' "$value"
}

while IFS= read -r line; do
  case "$line" in
    *\"type\":\"ping\"*)
      request_id=$(json_value request_id)
      printf '{"type":"heartbeat","request_id":"%s"}\n' "$request_id"
      ;;
    *\"type\":\"load\"*)
      request_id=$(json_value request_id)
      model_path=$(json_value model_guest_path)
      model_sha=$(json_value model_artifact_sha256)
      printf '{"type":"ready","protocol_id":"hsk.warm_agent","protocol_version":1,"agent_id":"fake-live-warm-agent","ready_nonce":"live-warm-nonce","loaded_model_sha256":"%s","loaded_model_guest_path":"%s"}\n' "$model_sha" "$model_path"
      ;;
    *\"type\":\"generate\"*)
      request_id=$(json_value request_id)
      printf '{"type":"token","request_id":"%s","token_id":1,"token_index":1,"text":"live"}\n' "$request_id"
      printf '{"type":"token","request_id":"%s","token_id":2,"token_index":2,"text":" stream"}\n' "$request_id"
      printf '{"type":"complete","request_id":"%s","finish_reason":"stop"}\n' "$request_id"
      ;;
    *\"type\":\"cancel\"*)
      request_id=$(json_value request_id)
      printf '{"type":"complete","request_id":"%s","finish_reason":"cancelled"}\n' "$request_id"
      ;;
    *)
      printf '{"type":"error","request_id":null,"code":"unexpected_frame","message":"unsupported fake live warm-agent frame"}\n'
      ;;
  esac
done
"#;

    #[test]
    fn snapshot_clone_safety_refuses_concurrent_live_restore() {
        let dir = "/snap/golden-a";
        // No handles yet -> safe to restore.
        assert!(!snapshot_has_live_clone(std::iter::empty(), dir));

        // A live handle restored from this snapshot -> a second restore is a clone.
        let live = vec![(Some(dir), false)];
        assert!(snapshot_has_live_clone(live.into_iter(), dir));

        // Unrelated live restore + a spawned (None) handle -> still safe.
        let others = vec![(Some("/snap/other-b"), false), (None, false)];
        assert!(!snapshot_has_live_clone(others.into_iter(), dir));
    }

    #[test]
    fn snapshot_clone_safety_allows_sequential_restore_after_kill() {
        let dir = "/snap/golden-a";
        // The prior restore of this snapshot was killed (torn down) -> the
        // snapshot is released; a fresh sequential restore is NOT a live clone.
        let after_kill = vec![(Some(dir), true)];
        assert!(!snapshot_has_live_clone(after_kill.into_iter(), dir));

        // But if one clone is killed and ANOTHER is still live, refuse.
        let one_live = vec![(Some(dir), true), (Some(dir), false)];
        assert!(snapshot_has_live_clone(one_live.into_iter(), dir));
    }

    #[test]
    fn committed_memory_reservation_refuses_over_budget_and_releases_on_drop() {
        let mut adapter = CloudHypervisorAdapter::new_for_test();
        adapter.config = adapter
            .config
            .clone()
            .with_work_dir(format!(
                "/test/committed-memory-drop-{}",
                Uuid::now_v7().simple()
            ))
            .with_committed_memory_budget_mib(512);

        let first = adapter
            .reserve_committed_memory_mib(384)
            .expect("first reservation fits");
        let err = adapter
            .reserve_committed_memory_mib(256)
            .expect_err("second reservation would exceed the configured ceiling");
        match err {
            SandboxAdapterError::SpawnFailed { reason, .. } => {
                assert!(reason.contains("committed-memory admission refused"));
                assert!(reason.contains("requested 256M"));
                assert!(reason.contains("committed 384M"));
                assert!(reason.contains("budget 512M"));
                assert!(reason.contains("overcommit"));
            }
            other => panic!("expected typed SpawnFailed, got {other:?}"),
        }

        drop(first);
        adapter
            .reserve_committed_memory_mib(512)
            .expect("dropped reservation releases the full budget");
    }

    #[tokio::test]
    async fn kill_releases_persistent_committed_memory_reservation() {
        let mut adapter = CloudHypervisorAdapter::new_for_test();
        adapter.config = adapter
            .config
            .clone()
            .with_work_dir(format!(
                "/test/committed-memory-kill-{}",
                Uuid::now_v7().simple()
            ))
            .with_committed_memory_budget_mib(512);
        let mut reservation = adapter
            .reserve_committed_memory_mib(512)
            .expect("reservation fits");
        reservation.disarm();

        let handle = ProcessHandle::new(
            AdapterId::new(CLOUD_HYPERVISOR_ADAPTER_ID),
            None,
            "hsk-ch-committed-memory-test",
        );
        let mut state = HandleState::default();
        state.committed_memory_mib = 512;
        adapter.handles.lock().unwrap().insert(handle.id, state);

        adapter
            .kill(&handle, Signal::Term)
            .await
            .expect("kill releases reservation");
        assert_eq!(adapter.committed_memory_used_mib_for_test(), 0);

        let _reused = adapter
            .reserve_committed_memory_mib(512)
            .expect("released budget is reusable");
        adapter
            .kill(&handle, Signal::Term)
            .await
            .expect("a repeated kill succeeds");
        assert_eq!(adapter.committed_memory_used_mib_for_test(), 512, "and releases nothing");
    }

    #[test]
    fn committed_memory_budget_is_process_global_across_adapter_instances() {
        let work_dir = format!("/test/committed-memory-global-{}", Uuid::now_v7().simple());
        let mut first = CloudHypervisorAdapter::new_for_test();
        first.config = first
            .config
            .clone()
            .with_work_dir(work_dir.clone())
            .with_committed_memory_budget_mib(512);
        let mut second = CloudHypervisorAdapter::new_for_test();
        second.config = second
            .config
            .clone()
            .with_work_dir(work_dir)
            .with_committed_memory_budget_mib(512);

        let reservation = first
            .reserve_committed_memory_mib(512)
            .expect("first adapter consumes the shared budget");
        let err = second
            .reserve_committed_memory_mib(1)
            .expect_err("second adapter instance must see the shared budget");
        assert!(
            format!("{err}").contains("scope `Ubuntu::/test/committed-memory-global-"),
            "{err}"
        );
        drop(reservation);
        second
            .reserve_committed_memory_mib(512)
            .expect("release from first adapter reopens the shared budget");
    }

    #[test]
    fn invalid_committed_memory_budget_env_fails_closed_on_admission() {
        let mut adapter = CloudHypervisorAdapter::new_for_test();
        adapter.config.committed_memory_budget_config_error =
            Some("HANDSHAKE_CH_COMMITTED_MEMORY_BUDGET_MIB must be positive".to_string());

        let err = adapter
            .reserve_committed_memory_mib(1)
            .expect_err("invalid configured budget must not silently disable admission");
        assert!(format!("{err}").contains("budget configuration is invalid"));
    }

    #[test]
    fn committed_memory_snapshot_marker_parses_and_rejects_bad_values() {
        assert_eq!(
            parse_committed_memory_marker_value("768\n").expect("valid marker"),
            Some(768)
        );
        assert_eq!(
            parse_committed_memory_marker_value("\n").expect("missing marker is old snapshot"),
            None
        );

        let zero =
            parse_committed_memory_marker_value("0\n").expect_err("zero marker must fail closed");
        assert!(format!("{zero}").contains("must be >0 MiB"));

        let bad = parse_committed_memory_marker_value("not-a-number\n")
            .expect_err("nonnumeric marker must fail closed");
        assert!(format!("{bad}").contains("invalid committed-memory snapshot marker"));
    }

    #[test]
    fn cloud_hypervisor_snapshot_config_memory_is_restore_authority() {
        let bytes = 768_u64 * 1024 * 1024;
        let json = format!(r#"{{"memory":{{"size":{bytes}}}}}"#);
        assert_eq!(
            parse_cloud_hypervisor_snapshot_config_memory_mib(&json)
                .expect("CH config memory size"),
            768
        );
        assert_eq!(
            parse_cloud_hypervisor_snapshot_config_memory_mib(r#"{"memory":{"size":"2G"}}"#)
                .expect("CH config string memory size"),
            2048
        );
        assert_eq!(
            resolve_restore_memory_mib_from_snapshot_metadata(768, None, true)
                .expect("old snapshots without marker use CH config memory"),
            768
        );
        assert_eq!(
            resolve_restore_memory_mib_from_snapshot_metadata(768, Some(512), false)
                .expect("without budget the marker is non-authoritative"),
            768
        );
        let err = resolve_restore_memory_mib_from_snapshot_metadata(768, Some(512), true)
            .expect_err("budgeted restore fails closed on config/marker mismatch");
        assert!(format!("{err}").contains("disagrees with Cloud Hypervisor config.json"));
    }

    // ===================================================================
    // FAIL-SCENARIO (1): SNAPSHOT-CLONE CONCURRENCY. Two concurrent restores
    // of ONE snapshot race through the real adapter reservation gate
    // (`try_reserve_restore`, the exact step `restore()` runs). Exactly one
    // reservation wins; the second is refused by the clone-safety gate. This
    // exercises the TOCTOU-closing atomic check-and-reserve on the real adapter
    // state without a live WSL/KVM host.
    // ===================================================================
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn fail_scenario_concurrent_restore_of_one_snapshot_admits_exactly_one() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let adapter = Arc::new(CloudHypervisorAdapter::new_for_test());
        let snapshot_dir = "/work/snap-golden-concurrent".to_string();

        // Fire N concurrent reservation attempts for the SAME snapshot, each with
        // its own freshly-minted handle id (as restore() mints one per call).
        let n = 8usize;
        let admitted = Arc::new(AtomicUsize::new(0));
        let refused = Arc::new(AtomicUsize::new(0));
        let mut tasks = Vec::with_capacity(n);
        for _ in 0..n {
            let adapter = adapter.clone();
            let snapshot_dir = snapshot_dir.clone();
            let admitted = admitted.clone();
            let refused = refused.clone();
            tasks.push(tokio::spawn(async move {
                let handle_id = Uuid::now_v7();
                match adapter.try_reserve_restore(&snapshot_dir, handle_id) {
                    Ok(()) => admitted.fetch_add(1, Ordering::SeqCst),
                    Err(_) => refused.fetch_add(1, Ordering::SeqCst),
                };
            }));
        }
        for task in tasks {
            task.await.expect("reservation task joined");
        }

        assert_eq!(
            admitted.load(Ordering::SeqCst),
            1,
            "exactly one concurrent restore of a single snapshot may reserve it"
        );
        assert_eq!(
            refused.load(Ordering::SeqCst),
            n - 1,
            "every other concurrent restore of the same snapshot is refused by the clone-safety gate"
        );
        // Exactly one live (non-killed) reservation remains in the registry.
        let live = adapter
            .handles
            .lock()
            .unwrap()
            .values()
            .filter(|s| s.restored_from.as_deref() == Some(snapshot_dir.as_str()) && !s.killed)
            .count();
        assert_eq!(live, 1, "exactly one live reservation for the snapshot");
    }

    // ===================================================================
    // FAIL-SCENARIO (5): RESERVATION LEAK on failed restore. A restore that
    // reserves the snapshot then FAILS (e.g. the WSL prep / boot step errors)
    // must RELEASE the reservation via `release_restore_reservation`, so a
    // follow-up restore of the SAME snapshot is admitted again (the snapshot is
    // not blocked forever). Exercises the real release semantics `restore`'s
    // every failure path calls.
    // ===================================================================
    #[test]
    fn fail_scenario_failed_restore_releases_reservation_for_followup() {
        let adapter = CloudHypervisorAdapter::new_for_test();
        let snapshot_dir = "/work/snap-golden-release".to_string();

        // First restore attempt reserves the snapshot...
        let first = Uuid::now_v7();
        adapter
            .try_reserve_restore(&snapshot_dir, first)
            .expect("first reservation admitted");
        // ...while reserved, a concurrent/follow-up restore is refused.
        let blocked = Uuid::now_v7();
        assert!(
            adapter.try_reserve_restore(&snapshot_dir, blocked).is_err(),
            "while a reservation is live the snapshot is refused"
        );

        // Simulate the first restore FAILING after reserving: it releases.
        adapter.release_restore_reservation(first);

        // A follow-up restore of the SAME snapshot now succeeds (no leak): the
        // failed attempt did not block the snapshot forever.
        let followup = Uuid::now_v7();
        adapter
            .try_reserve_restore(&snapshot_dir, followup)
            .expect("follow-up restore admitted after the failed restore released its reservation");

        // Exactly one live reservation (the follow-up) tracks the snapshot.
        let live = adapter
            .handles
            .lock()
            .unwrap()
            .values()
            .filter(|s| s.restored_from.as_deref() == Some(snapshot_dir.as_str()) && !s.killed)
            .count();
        assert_eq!(live, 1, "only the admitted follow-up reservation remains");
    }

    // A killed reservation (the prior restore was torn down) does NOT block a
    // sequential restore: `try_reserve_restore` admits when the only matching
    // entry is killed, mirroring the snapshot_has_live_clone after-kill rule.
    #[test]
    fn fail_scenario_killed_reservation_does_not_block_sequential_restore() {
        let adapter = CloudHypervisorAdapter::new_for_test();
        let snapshot_dir = "/work/snap-golden-sequential".to_string();

        let first = Uuid::now_v7();
        adapter
            .try_reserve_restore(&snapshot_dir, first)
            .expect("first reservation admitted");
        // Flag the prior reservation killed (as kill() does), releasing the clone.
        adapter
            .handles
            .lock()
            .unwrap()
            .get_mut(&first)
            .unwrap()
            .killed = true;

        // A sequential restore after the kill is admitted (not a live clone).
        let second = Uuid::now_v7();
        adapter
            .try_reserve_restore(&snapshot_dir, second)
            .expect("sequential restore after kill is admitted");
    }

    #[test]
    fn agent_init_loops_serves_serial_agent_and_never_powers_off() {
        // The persistent init must print the one-shot boot marker, serve the
        // serial command agent, maintain the in-guest tick, and NEVER poweroff.
        assert!(AGENT_INIT_SCRIPT.contains(HSK_BOOT_ONCE_MARKER));
        assert!(AGENT_INIT_SCRIPT.contains("mkdir -p /proc /sys /dev /bin /tmp"));
        assert!(AGENT_INIT_SCRIPT.contains("devtmpfs"));
        assert!(AGENT_INIT_SCRIPT.contains("ip link set lo up"));
        assert!(AGENT_INIT_SCRIPT.contains("ifconfig lo up"));
        assert!(AGENT_INIT_SCRIPT.contains("HSK-AGENT-READY"));
        assert!(AGENT_INIT_SCRIPT.contains("/dev/ttyS0"));
        assert!(AGENT_INIT_SCRIPT.contains("stty -F /dev/ttyS0 -echo"));
        assert!(AGENT_INIT_SCRIPT.contains("exec 3<>/dev/ttyS0"));
        assert!(AGENT_INIT_SCRIPT.contains("/tmp/hsk-agent.err"));
        assert!(AGENT_INIT_SCRIPT.contains("/tmp/hsk-tick"));
        assert!(AGENT_INIT_SCRIPT.contains("while true"));
        assert!(
            !AGENT_INIT_SCRIPT.contains("poweroff"),
            "persistent agent init must not power off the persistent VM"
        );
    }

    #[test]
    fn persistent_mode_marker_constants() {
        assert_eq!(SANDBOX_MODE_METADATA_KEY, "hsk.sandbox.mode");
        assert_eq!(SANDBOX_MODE_PERSISTENT, "persistent");
    }

    #[test]
    fn persistent_idle_timeout_prefers_typed_field_and_keeps_metadata_fallback() {
        let mut spec = ProcessSpec {
            id: AdapterId::new("typed-idle-timeout"),
            image_or_root: ImageRef::new("worktree_idle"),
            cmd: vec![],
            env: BTreeMap::new(),
            cwd: None,
            binds: vec![],
            net_policy: NetPolicy::DenyAll,
            resource_limits: ResourceLimits::default(),
            idle_timeout_ms: Some(1_500),
            required_capabilities: Default::default(),
            trust_class: TrustClass::UntrustedAgent,
            metadata: BTreeMap::from([(
                SANDBOX_IDLE_TIMEOUT_METADATA_KEY.to_string(),
                "2500".to_string(),
            )]),
        };
        assert_eq!(persistent_idle_timeout_ms(&spec).unwrap(), Some(1_500));

        spec.idle_timeout_ms = None;
        assert_eq!(persistent_idle_timeout_ms(&spec).unwrap(), Some(2_500));

        spec.metadata.insert(
            SANDBOX_IDLE_TIMEOUT_METADATA_KEY.to_string(),
            "0".to_string(),
        );
        assert_eq!(persistent_idle_timeout_ms(&spec).unwrap(), None);

        spec.metadata.insert(
            SANDBOX_IDLE_TIMEOUT_METADATA_KEY.to_string(),
            "not-a-number".to_string(),
        );
        assert_eq!(persistent_idle_timeout_ms(&spec).unwrap(), None);

        spec.idle_timeout_ms = Some(0);
        let err = persistent_idle_timeout_ms(&spec).expect_err("typed zero must be rejected");
        match err {
            SandboxAdapterError::SpawnFailed { reason, .. } => {
                assert!(reason.contains("idle_timeout_ms"));
                assert!(reason.contains("greater than zero"));
            }
            other => panic!("expected typed SpawnFailed, got {other:?}"),
        }
    }

    fn non_persistent_idle_timeout_spec() -> ProcessSpec {
        ProcessSpec {
            id: AdapterId::new("non-persistent-idle-timeout"),
            image_or_root: ImageRef::new("initramfs"),
            cmd: vec!["true".to_string()],
            env: BTreeMap::new(),
            cwd: None,
            binds: vec![],
            net_policy: NetPolicy::DenyAll,
            resource_limits: ResourceLimits::default(),
            idle_timeout_ms: Some(1_500),
            required_capabilities: Default::default(),
            trust_class: TrustClass::UntrustedAgent,
            metadata: BTreeMap::new(),
        }
    }

    /// DX-172-CH-IDLE-TIMEOUT-ENV-01: host-independent proof of the static refusal through the
    /// same validator `spawn` applies; the end-to-end case below needs a prerequisite host.
    #[test]
    fn non_persistent_typed_idle_timeout_is_refused_by_the_static_config_validator() {
        let mut spec = non_persistent_idle_timeout_spec();
        match ephemeral_idle_timeout_refusal(&spec).expect_err("typed idle timeout on the ephemeral path") {
            SandboxAdapterError::SpawnFailed { reason, .. } => {
                assert!(reason.contains("idle_timeout_ms"));
                assert!(reason.contains("persistent"));
                assert!(reason.contains("refusing to silently ignore"));
            }
            other => panic!("expected typed SpawnFailed, got {other:?}"),
        }
        spec.idle_timeout_ms = None;
        ephemeral_idle_timeout_refusal(&spec).expect("no typed idle timeout is admitted");
    }

    /// End-to-end through `spawn`, which probes the runtime first; environment-gated on hosts
    /// without the WSL Cloud Hypervisor prerequisites (DX-172-CH-IDLE-TIMEOUT-ENV-01).
    #[tokio::test]
    #[ignore = "requires operator KVM/WSL/Cloud-Hypervisor prerequisites; run with HANDSHAKE_CH_LIVE=1 -- --ignored"]
    async fn non_persistent_typed_idle_timeout_fails_closed_before_boot() {
        if std::env::var("HANDSHAKE_CH_LIVE").ok().as_deref() != Some("1") {
            eprintln!("HANDSHAKE_CH_LIVE!=1; skipping end-to-end CH idle-timeout refusal proof");
            return;
        }
        let adapter = CloudHypervisorAdapter::new_for_test();
        let spec = ProcessSpec {
            id: AdapterId::new("non-persistent-idle-timeout"),
            image_or_root: ImageRef::new("initramfs"),
            cmd: vec!["true".to_string()],
            env: BTreeMap::new(),
            cwd: None,
            binds: vec![],
            net_policy: NetPolicy::DenyAll,
            resource_limits: ResourceLimits::default(),
            idle_timeout_ms: Some(1_500),
            required_capabilities: Default::default(),
            trust_class: TrustClass::UntrustedAgent,
            metadata: BTreeMap::new(),
        };

        let err = adapter
            .spawn(spec)
            .await
            .expect_err("ephemeral CH path must not silently ignore typed idle timeout");
        match err {
            SandboxAdapterError::SpawnFailed { reason, .. } => {
                assert!(reason.contains("idle_timeout_ms"));
                assert!(reason.contains("persistent"));
                assert!(reason.contains("refusing to silently ignore"));
            }
            other => panic!("expected typed SpawnFailed, got {other:?}"),
        }
    }

    #[test]
    fn persistent_bind_records_preserve_declared_read_only_binds() {
        let binds = vec![BindSpec {
            host_path: PathBuf::from("D:/models"),
            guest_path: PathBuf::from("/models"),
            mode: BindMode::ReadOnly,
        }];

        let records = persistent_bind_records_from_spec(&binds).expect("persistent binds");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].host_path, PathBuf::from("D:/models"));
        assert_eq!(records[0].guest_path, PathBuf::from("/models"));
        assert_eq!(records[0].guest_rel, "models");
        assert_eq!(records[0].mode, BindMode::ReadOnly);
    }

    #[test]
    fn persistent_bind_records_fail_closed_for_unsupported_modes() {
        for mode in [BindMode::ReadWrite, BindMode::NoExec] {
            let binds = vec![BindSpec {
                host_path: PathBuf::from("D:/models"),
                guest_path: PathBuf::from("/models"),
                mode,
            }];
            let err = persistent_bind_records_from_spec(&binds)
                .expect_err("unsupported persistent bind mode must fail closed");
            match err {
                SandboxAdapterError::SpawnFailed { reason, .. } => {
                    assert!(reason.contains("only supports ReadOnly binds"));
                    assert!(reason.contains("initramfs"));
                    assert!(reason.contains("write-back or noexec"));
                }
                other => panic!("expected typed SpawnFailed, got {other:?}"),
            }
        }
    }

    #[test]
    fn persistent_bind_records_reject_agent_owned_tmp_paths() {
        for guest_path in ["/tmp", "/tmp/hsk-tick", "/tmp/hsk-agent.err"] {
            let binds = vec![BindSpec {
                host_path: PathBuf::from("D:/models"),
                guest_path: PathBuf::from(guest_path),
                mode: BindMode::ReadOnly,
            }];
            let err = persistent_bind_records_from_spec(&binds)
                .expect_err("persistent binds must not clobber serial agent /tmp paths");
            match err {
                SandboxAdapterError::BindGuestPathInvalid {
                    guest_path: rejected,
                    reason,
                } => {
                    assert_eq!(rejected, PathBuf::from(guest_path));
                    assert!(reason.contains("must not target /tmp"));
                    assert!(reason.contains("serial agent owns /tmp/hsk-*"));
                    assert!(reason.contains("snapshot tick state"));
                }
                other => panic!("expected typed BindGuestPathInvalid, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn fs_bind_on_persistent_handle_fails_closed_after_boot() {
        let adapter = CloudHypervisorAdapter::new_for_test();
        let handle = ProcessHandle::new(
            AdapterId::new(CLOUD_HYPERVISOR_ADAPTER_ID),
            None,
            "hsk-ch-persistent-bind-test",
        );
        let mut state = HandleState::default();
        state.persistent = Some(PersistentVm {
            api_socket: "/work/persistent-test/api.sock".to_string(),
            agent_socket: "/work/persistent-test/agent.sock".to_string(),
            serial_log: "/work/persistent-test/serial.log".to_string(),
            vm_root: "/work/persistent-test".to_string(),
            warm_agent_guest_path: None,
        });
        adapter.handles.lock().unwrap().insert(handle.id, state);

        let err = adapter
            .fs_bind(
                &handle,
                PathBuf::from("D:/models"),
                PathBuf::from("/models"),
                BindMode::ReadOnly,
            )
            .await
            .expect_err("late persistent bind must not be silently accepted");

        match err {
            SandboxAdapterError::SpawnFailed { reason, .. } => {
                assert!(reason.contains("fs_bind after boot is unsupported"));
                assert!(reason.contains("ProcessSpec.binds before spawn"));
                assert!(reason.contains("persistent initramfs"));
            }
            other => panic!("expected typed SpawnFailed, got {other:?}"),
        }
    }

    #[test]
    fn orphan_discovery_script_skips_current_process_owned_roots() {
        let script = discover_orphan_vm_dirs_script(
            "/tmp/handshake sandbox",
            "018f6b62-4fa7-7c63-a80c-2f73c781b443",
        );
        assert!(script.contains(VM_ROOT_OWNER_TOKEN_FILE));
        assert!(script.contains("/persistent-*"));
        assert!(script.contains("/restore-*"));
        assert!(script.contains("/exec-*"));
        assert!(script.contains("cat \"$d/.hsk-owner-token\""));
        // The owner token is single-quoted for the WSL shell (`sh_quote_wsl`), so a
        // token can never be word-split or glob-expanded by the comparison.
        assert!(script.contains("= '018f6b62-4fa7-7c63-a80c-2f73c781b443'"));
        assert!(
            script.contains("then continue"),
            "current-process owned VM roots must be skipped, not reclaimed"
        );
    }

    #[tokio::test]
    async fn live_foreign_owner_or_matching_cloud_hypervisor_is_never_orphaned() {
        let mut foreign_owner = spawn_registration_test_sleeper();
        let foreign_pid = foreign_owner.id().expect("foreign owner PID");
        assert_ne!(foreign_pid, std::process::id());
        let foreign_root = "/tmp/handshake/persistent-0123456789abcdef0123456789abcdef";
        let ch_root = "/tmp/handshake/restore-0123456789abcdef0123456789abcdef";
        let probe =
            format!("NO_CH\t{foreign_pid}\t\t{foreign_root}\0LIVE_CH\t999999\t\t{ch_root}\0");

        let orphans = orphan_vm_dirs_from_probe(
            probe.as_bytes(),
            "/tmp/handshake",
            &[],
            VmRootOwner::this_process(),
            vm_root_owner_is_alive,
        )
        .expect("live foreign owner liveness must be queryable");
        assert!(
            orphans.is_empty(),
            "neither a live foreign-owner root nor a matching live-CH root may be reclaimed"
        );

        foreign_owner.kill().await.expect("stop owned test sleeper");
        foreign_owner.wait().await.expect("reap owned test sleeper");
    }

    /// 31 of the 32 hex digits of a VM token.
    const TEST_TOKEN_31: &str = "0123456789abcdef0123456789abcde";
    const TEST_THIS_PROCESS: VmRootOwner = VmRootOwner {
        pid: 10,
        created_100ns: Some(1),
    };

    #[test]
    fn vm_root_sweep_ends_only_vms_of_proven_dead_owners() {
        // PID 20 is dead, PID 30 is alive, PID 40 refuses the query.
        let query = |owner: VmRootOwner| match owner.pid {
            20 => Ok(false),
            30 => Ok(true),
            40 => Err(std::io::Error::from_raw_os_error(5)),
            _ => panic!("own or unrecorded owners need no query: {owner:?}"),
        };
        let root = |kind: &str, digit: char| format!("/w/{kind}-{TEST_TOKEN_31}{digit}");
        let marked = |root: String, owner: &str| {
            let (owner, token) = (owner.to_string(), "aa-1".to_string());
            (root, VmRootMarker { owner, token })
        };
        let records = [
            // Another adapter of this process: its VM may be starting.
            ("NO_CH", "10 1", root("persistent", '0')),
            ("LIVE_CH", "10 1", root("persistent", '1')),
            // This PID, recorded by an earlier process.
            ("NO_CH", "10 2", root("persistent", '2')),
            ("LIVE_CH", "10", root("persistent", '3')),
            ("NO_CH", "40 9", root("persistent", '4')),
            ("NO_CH", "?", root("persistent", '5')),
            ("NO_CH", "20 9", root("exec", '6')),
            ("NO_CH", "", root("persistent", '7')),
            ("NO_CH", "30 9", root("persistent", '8')),
            ("LIVE_CH", "30 9", root("persistent", '9')),
            ("LIVE_CH", "20 9", root("persistent", 'a')),
            // Not every process could be read, so a VM may run there.
            ("UNKNOWN_CH", "", root("persistent", 'b')),
            ("LIVE_CH", "40 9", root("restore", 'c')),
            // Under construction: without its marker, then with it.
            ("NO_CH", "", root(".hsk-new-exec", 'd')),
            ("NO_CH", "30 9", root(".hsk-new-exec", 'e')),
            ("NO_CH", "20 9", root(".hsk-new-exec", 'f')),
            ("NO_CH", "20 9", root("restore", 'f')),
        ];
        let probe: String = records
            .iter()
            .map(|(status, owner, root)| format!("{status}\t{owner}\taa-1\t{root}\0"))
            .collect();
        let live = [root("restore", 'f')];
        let sweep =
            classify_vm_roots_from_probe(probe.as_bytes(), "/w", &live, TEST_THIS_PROCESS, query)
                .expect("one owner that cannot be queried must not stop the sweep");
        assert_eq!(
            sweep.orphans,
            vec![
                marked(root("persistent", '2'), "10 2"),
                marked(root("exec", '6'), "20 9"),
                marked(root("persistent", '7'), ""),
                marked(root(".hsk-new-exec", 'f'), "20 9"),
            ]
        );
        assert_eq!(
            sweep.abandoned,
            vec![
                marked(root("persistent", '3'), "10"),
                marked(root("persistent", 'a'), "20 9"),
            ]
        );
        assert_eq!(
            sweep.unidentified,
            vec![root("persistent", 'b'), root("restore", 'c')]
        );
        let undecided: Vec<String> = sweep.undecided.into_iter().map(|(root, _)| root).collect();
        assert_eq!(
            undecided,
            vec![root("persistent", '4'), root("persistent", '5')]
        );
        for bad in ["NO_CH", "NO_CH\t\t", "OTHER\t\t\t/w/x"] {
            classify_vm_roots_from_probe(bad.as_bytes(), "/w", &[], TEST_THIS_PROCESS, query)
                .expect_err("a malformed record must fail the sweep");
        }
    }

    #[test]
    fn vm_root_sweep_ignores_every_name_the_adapter_never_creates() {
        let token = format!("{TEST_TOKEN_31}f");
        let orphans = |root: &str| {
            let probe = format!("NO_CH\t\t\t{root}\0");
            orphan_vm_dirs_from_probe(probe.as_bytes(), "/w", &[], TEST_THIS_PROCESS, |_| {
                Ok(false)
            })
            .expect("a foreign name is no error")
        };
        let real = format!("/w/persistent-{token}");
        assert_eq!(orphans(&real), vec![real.clone()]);
        for foreign in [
            format!("{real} "),
            format!(" {real}"),
            format!("{real}\n"),
            format!("{real}\nNO_CH\t\t\tpersistent-{token}"),
            format!("/w/persistent-x\nNO_CH\t\t\t{real}"),
            format!("persistent-{token}"),
            format!("./persistent-{token}"),
            format!("/w/../w/persistent-{token}"),
            format!("/other/persistent-{token}"),
            format!("/wpersistent-{token}"),
            format!("/w/persistent-{TEST_TOKEN_31}"),
            format!("/w/persistent-{token}0"),
            format!("/w/persistent-{TEST_TOKEN_31}g"),
            format!("/w/snap-{token}"),
            format!("{real}/exec-{token}"),
            "/w/persistent-".to_string(),
        ] {
            assert_eq!(
                orphans(&foreign),
                Vec::<String>::new(),
                "{foreign:?} is not a VM root of this adapter"
            );
        }
        let script = discover_orphan_vm_dirs_script("/w", "aa-1");
        assert!(
            script.contains("printf '%s\\t%s\\t%s\\t%s\\000'"),
            "only NUL separates records: a directory name can hold anything else"
        );
    }

    #[test]
    fn vm_root_is_visible_only_with_its_owner_markers() {
        let owner = VmRootOwner {
            pid: 7,
            created_100ns: Some(8),
        };
        let script = create_owned_vm_root_script("/w's/exec-1", owner, "aa-1");
        let at = |text: &str| {
            script
                .find(text)
                .unwrap_or_else(|| panic!("missing {text}"))
        };
        let root = sh_quote_wsl("/w's/exec-1");
        let staging = sh_quote_wsl("/w's/.hsk-new-exec-1");
        assert!(at("'7 8' > ") < at("mv -T"));
        assert!(at("'aa-1' > ") < at("mv -T"));
        assert!(script.contains(&format!("mv -T {staging} {root}")));
        assert_eq!(
            script.matches(&root).count(),
            1,
            "nothing but the rename may create the root"
        );
        // A build step that starts over would delete the markers again.
        let source = include_str!("adapter.rs");
        assert!(!source.contains(concat!("rm -rf {root}; mkdir -p ", "{ir_bin}")));
        assert!(!source.contains(concat!("rm -rf {root}; mkdir -p {root}; ", "cp -a")));
    }

    #[tokio::test]
    async fn reused_owner_pid_is_told_from_the_owner_by_its_creation_time() {
        let mut process = spawn_registration_test_sleeper();
        let pid = process.id().expect("PID");
        #[cfg(windows)]
        {
            let created = process_creation_time_100ns(pid).expect("creation time");
            for (recorded, alive) in [(created, true), (created - 1, false), (created + 1, false)] {
                let owner = VmRootOwner {
                    pid,
                    created_100ns: Some(recorded),
                };
                assert_eq!(vm_root_owner_is_alive(owner).expect("queryable"), alive);
            }
            assert!(VmRootOwner::this_process().created_100ns.is_some());
        }
        let pid_alone = VmRootOwner {
            pid,
            created_100ns: None,
        };
        assert!(
            vm_root_owner_is_alive(pid_alone).expect("queryable"),
            "a PID alone cannot prove that the owner has ended"
        );
        process.kill().await.expect("stop owned test sleeper");
        process.wait().await.expect("reap owned test sleeper");

        for marker in ["7", "7 8"] {
            assert_eq!(
                VmRootOwner::from_marker(marker).unwrap().to_marker(),
                marker
            );
        }
        for marker in ["", "?", "7 ", " 7", "7 8 9", "-7", "7 x", "4294967296"] {
            assert_eq!(VmRootOwner::from_marker(marker), None, "{marker:?}");
        }
    }

    #[test]
    fn detached_reclaim_refuses_the_root_of_a_live_foreign_owner() {
        let check = |record: &str, alive: fn(VmRootOwner) -> std::io::Result<bool>| {
            check_vm_root_owner(
                "/w/persistent-x",
                record.as_bytes(),
                TEST_THIS_PROCESS,
                alive,
            )
        };
        let foreign = "7 8\taa-1\tHSK_OWNER_READ";
        let error = check(foreign, |_| Ok(true)).expect_err("a live foreign owner keeps its VM");
        assert!(error.to_string().contains("live process 7"));
        check(foreign, |_| Err(std::io::Error::from_raw_os_error(5)))
            .expect_err("a refused query is not a dead owner");
        assert_eq!(
            check(foreign, |_| Ok(false)).expect("a dead owner has no claim"),
            VmRootMarker {
                owner: "7 8".to_string(),
                token: "aa-1".to_string(),
            },
            "the reclaim gets the marker on which this decision is based"
        );
        for record in ["10 1\taa-1\tHSK_OWNER_READ", "\t\tHSK_OWNER_READ"] {
            check(record, |_| panic!("no foreign owner to query")).expect("no foreign owner");
        }
        for record in ["", "7 8", "7 8\taa-1\t", "?\taa-1\tHSK_OWNER_READ"] {
            check(record, |_| Ok(false)).expect_err("an unreadable marker is not a dead owner");
        }
    }

    fn detached_test_identity(adapter_id: &str, internal_id: &str) -> DetachedProcessIdentity {
        DetachedProcessIdentity {
            process_uuid: Uuid::now_v7(),
            handle: ProcessHandle::new(AdapterId::new(adapter_id), None, internal_id),
            executable_sha256: None,
            os_creation_time_100ns: None,
        }
    }

    #[tokio::test]
    async fn detached_requests_refuse_handles_that_name_no_exact_vm_root() {
        let mut adapter = CloudHypervisorAdapter::new_for_test();
        adapter.config = adapter.config.clone().with_work_dir("/w");
        // Reaching WSL would be reported as AdapterUnavailable, not as stale.
        adapter.config.wsl_exe =
            std::env::temp_dir().join(format!("hsk-missing-wsl-{}.exe", Uuid::now_v7().simple()));
        let token = "0123456789abcdef0123456789abcdef";
        for (internal_id, root) in [
            (
                format!("hsk-ch-persistent-{token}"),
                format!("/w/persistent-{token}"),
            ),
            (
                format!("hsk-ch-restored-{token}"),
                format!("/w/restore-{token}"),
            ),
        ] {
            let identity = detached_test_identity(CLOUD_HYPERVISOR_ADAPTER_ID, &internal_id);
            assert_eq!(adapter.detached_vm_root(&identity.handle).unwrap(), root);
            for result in [
                adapter.reclaim_detached(&identity, Signal::Kill).await,
                adapter.detached_status(&identity).await.map(|_| ()),
            ] {
                assert!(
                    matches!(result, Err(SandboxAdapterError::AdapterUnavailable { .. })),
                    "an exact handle reaches WSL and its failure is an error: {result:?}"
                );
            }
        }

        let valid = format!("hsk-ch-persistent-{token}");
        let refused = [
            ("docker", valid),
            (CLOUD_HYPERVISOR_ADAPTER_ID, String::new()),
            (CLOUD_HYPERVISOR_ADAPTER_ID, format!("hsk-ch-{token}")),
            (
                CLOUD_HYPERVISOR_ADAPTER_ID,
                "hsk-ch-persistent-".to_string(),
            ),
            (
                CLOUD_HYPERVISOR_ADAPTER_ID,
                format!("hsk-ch-persistent-{}", &token[1..]),
            ),
            (
                CLOUD_HYPERVISOR_ADAPTER_ID,
                format!("hsk-ch-persistent-{token}0"),
            ),
            (
                CLOUD_HYPERVISOR_ADAPTER_ID,
                format!("hsk-ch-restored-{}/", &token[1..]),
            ),
            (
                CLOUD_HYPERVISOR_ADAPTER_ID,
                format!("hsk-ch-restored-{}'", &token[1..]),
            ),
            (
                CLOUD_HYPERVISOR_ADAPTER_ID,
                "hsk-ch-persistent-../../../../../../../home/user/x".to_string(),
            ),
        ];
        for (adapter_id, internal_id) in refused {
            let identity = detached_test_identity(adapter_id, &internal_id);
            for result in [
                adapter.reclaim_detached(&identity, Signal::Kill).await,
                adapter.detached_status(&identity).await.map(|_| ()),
            ] {
                assert!(
                    matches!(result, Err(SandboxAdapterError::ProcessHandleStale { process_id })
                        if process_id == identity.handle.id),
                    "`{internal_id}` of `{adapter_id}` must be refused before WSL: {result:?}"
                );
            }
        }
    }

    /// An adapter that holds one persistent VM and cannot reach WSL.
    fn adapter_holding_a_vm() -> (CloudHypervisorAdapter, ProcessHandle) {
        let mut adapter = CloudHypervisorAdapter::new_for_test();
        adapter.config = adapter
            .config
            .clone()
            .with_work_dir(format!("/test/held-{}", Uuid::now_v7().simple()));
        adapter.config.wsl_exe =
            std::env::temp_dir().join(format!("hsk-missing-wsl-{}.exe", Uuid::now_v7().simple()));
        let handle = rollback_test_handle();
        let vm_root = adapter.detached_vm_root(&handle).expect("exact VM root");
        let mut state = HandleState::default();
        state.persistent = Some(PersistentVm {
            api_socket: format!("{vm_root}/ch.sock"),
            agent_socket: String::new(),
            serial_log: format!("{vm_root}/serial.log"),
            vm_root,
            warm_agent_guest_path: None,
        });
        adapter.handles.lock().unwrap().insert(handle.id, state);
        (adapter, handle)
    }

    #[tokio::test]
    async fn restart_cleanup_refuses_a_vm_that_is_live_in_this_adapter() {
        let (adapter, handle) = adapter_holding_a_vm();
        let error = adapter
            .cleanup_after_restart(&handle)
            .await
            .expect_err("a live VM is not left from a restart");
        assert!(
            error.to_string().contains("live in this adapter"),
            "refused before any WSL call: {error}"
        );
    }

    #[tokio::test]
    async fn stored_row_without_handle_id_finds_the_vm_this_adapter_holds() {
        let (adapter, handle) = adapter_holding_a_vm();
        let by_root =
            detached_test_identity(CLOUD_HYPERVISOR_ADAPTER_ID, &handle.sandbox_internal_id);
        assert_ne!(by_root.handle.id, handle.id);
        assert_eq!(
            adapter
                .held_handle(&by_root)
                .expect("registry")
                .map(|held| held.id),
            Some(handle.id)
        );
        assert_eq!(
            adapter
                .detached_status(&by_root)
                .await
                .expect("answered from the registry, without WSL"),
            ProcessStatus::Running
        );
        let other = detached_test_identity(
            CLOUD_HYPERVISOR_ADAPTER_ID,
            &format!("hsk-ch-persistent-{TEST_TOKEN_31}0"),
        );
        assert!(adapter.held_handle(&other).expect("registry").is_none());
        // An ephemeral handle has no root and must not match a VM without one.
        adapter
            .handles
            .lock()
            .unwrap()
            .insert(Uuid::now_v7(), HandleState::default());
        let ephemeral = detached_test_identity(
            CLOUD_HYPERVISOR_ADAPTER_ID,
            &format!("hsk-ch-{TEST_TOKEN_31}0"),
        );
        assert!(adapter.held_handle(&ephemeral).expect("registry").is_none());
    }

    /// An adapter that holds one ephemeral handle, with a memory budget of 512M.
    fn ephemeral_adapter() -> (CloudHypervisorAdapter, ProcessHandle) {
        let mut adapter = CloudHypervisorAdapter::new_for_test();
        adapter.config = adapter
            .config
            .clone()
            .with_work_dir(format!("/test/exec-kill-{}", Uuid::now_v7().simple()))
            .with_committed_memory_budget_mib(512);
        let handle = ProcessHandle::new(
            AdapterId::new(CLOUD_HYPERVISOR_ADAPTER_ID),
            None,
            format!("hsk-ch-{TEST_TOKEN_31}0"),
        );
        let state = HandleState::default();
        adapter.handles.lock().unwrap().insert(handle.id, state);
        (adapter, handle)
    }

    async fn end_of_vm(proven: bool) -> Result<RestartCleanupOutcome, SandboxAdapterError> {
        if proven {
            Ok(RestartCleanupOutcome::Terminated)
        } else {
            Err(spawn_failed("the VM still runs"))
        }
    }

    #[tokio::test]
    async fn kill_ends_the_vm_of_every_exec_before_it_succeeds() {
        let (adapter, handle) = ephemeral_adapter();
        // Two execs of one handle: one VM runs, the other is only starting.
        let exec = |root: &'static str, memory_mib: Option<u32>| {
            let (adapter, handle) = (&adapter, &handle);
            async move {
                let (_running, mut stop) = adapter.begin_exec(handle, root)?;
                if let Some(memory_mib) = memory_mib {
                    adapter.commit_exec_memory(handle, root, memory_mib)?;
                }
                let result = until_stopped(&mut stop, std::future::pending()).await;
                adapter.finish_exec(handle, result)
            }
        };
        let ended = Mutex::new(Vec::new());
        let kill = adapter.kill_exec_vms(&handle, |root| {
            let running = adapter.with_state(&handle, |state| state.running_execs.len());
            assert_eq!(running.expect("held"), 0, "the search comes last");
            assert_eq!(adapter.committed_memory_used_mib_for_test(), 384);
            let proven = root == "/w/exec-2";
            ended.lock().unwrap().push(root);
            end_of_vm(proven)
        });
        let (first, second, killed) =
            tokio::join!(exec("/w/exec-1", Some(384)), exec("/w/exec-2", None), kill);
        for exec in [first, second] {
            let error = exec.expect_err("a killed exec is no exit").to_string();
            assert!(error.contains("ended by a kill"), "{error}");
        }
        // One VM is left: an error that names it, no `Killed`, memory still committed.
        let error = killed.expect_err("the VM of exec-1 still runs").to_string();
        assert!(error.contains("/w/exec-1"), "{error}");
        assert!(!error.contains("/w/exec-2"), "{error}");
        ended.lock().unwrap().sort();
        assert_eq!(*ended.lock().unwrap(), ["/w/exec-1", "/w/exec-2"]);
        assert_eq!(adapter.committed_memory_used_mib_for_test(), 384);
        assert_eq!(
            adapter.status(&handle).await.expect("held"),
            ProcessStatus::Running
        );
        assert!(
            adapter.begin_exec(&handle, "/w/exec-3").is_err(),
            "after a failed kill the handle starts nothing more either"
        );
        for (vm, expected) in [
            (ProcessStatus::Running, ProcessStatus::Running),
            (ProcessStatus::Ended, ProcessStatus::Ended),
        ] {
            let status = adapter
                .held_status(&handle, |root| {
                    assert_eq!(root, "/w/exec-1", "only the VM that is left");
                    let vm = vm.clone();
                    async move { Ok(vm) }
                })
                .await;
            assert_eq!(status.expect("answered"), expected);
        }
        let unknown = adapter
            .held_status(&handle, |_| async { Err(spawn_failed("no answer")) })
            .await;
        assert!(unknown.is_err(), "an unknown state proves no end");

        // An aborted repeat leaves everything open for the next one.
        let aborted = adapter.kill_exec_vms(&handle, |_| std::future::pending());
        let aborted = tokio::time::timeout(Duration::from_millis(10), aborted).await;
        assert!(aborted.is_err());
        assert_eq!(adapter.committed_memory_used_mib_for_test(), 384);
        adapter
            .kill_exec_vms(&handle, |root| {
                assert_eq!(root, "/w/exec-1");
                end_of_vm(true)
            })
            .await
            .expect("no VM is left");
        assert_eq!(adapter.committed_memory_used_mib_for_test(), 0);
        // Without an exec VM the whole kill needs no WSL.
        adapter
            .kill(&handle, Signal::Term)
            .await
            .expect("nothing runs");
        assert_eq!(
            adapter.status(&handle).await.expect("held"),
            ProcessStatus::Killed {
                by_signal: Signal::Term
            }
        );
        assert_eq!(adapter.exit_code(&handle).await.expect("held"), None);
    }

    /// What `run` writes to the log.
    fn log_of(run: impl FnOnce()) -> String {
        #[derive(Clone, Default)]
        struct Log(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Log {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().expect("log lock").extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let log = Log::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, run);
        let bytes = log.0.lock().expect("log lock").clone();
        String::from_utf8(bytes).expect("log is text")
    }

    #[test]
    fn a_failed_exec_keeps_its_cause_without_the_text_of_the_vm_program() {
        const PROMPT: &str = "a private prompt";
        let prompt_b64 = BASE64.encode(PROMPT);
        let boot = CliOutput {
            exit_code: 7,
            stdout: Bytes::new(),
            stderr: Bytes::from(format!(
                "error: bad argument --cmdline hsk.cmd={prompt_b64} ({PROMPT})"
            )),
            duration_ms: 1,
        };
        let assert_clean = |text: &str| {
            assert!(!text.contains(PROMPT), "{text}");
            assert!(!text.contains(&prompt_b64), "{text}");
            assert!(!text.contains("bad argument"), "{text}");
        };

        // Without a kill the caller gets the cause.
        let (adapter, handle) = ephemeral_adapter();
        let error = adapter
            .finish_exec(&handle, Err(missing_serial_markers(&boot)))
            .expect_err("no result")
            .to_string();
        assert!(error.contains("host ch exit 7"), "{error}");
        assert_clean(&error);

        // After a kill the caller gets the kill, and the log gets the cause.
        adapter
            .with_state(&handle, |state| state.killed = true)
            .expect("held");
        let log = log_of(|| {
            let error = adapter
                .finish_exec(&handle, Err(missing_serial_markers(&boot)))
                .expect_err("killed");
            assert!(is_exec_killed(&error), "{error}");
        });
        assert!(
            log.contains("WARN") && log.contains("host ch exit 7"),
            "{log}"
        );
        assert_clean(&log);

        // An exec that only the kill ended is no warning.
        let log = log_of(|| {
            let error = adapter
                .finish_exec(&handle, Err(exec_killed()))
                .expect_err("killed");
            assert!(is_exec_killed(&error), "{error}");
        });
        assert!(log.contains("INFO") && !log.contains("WARN"), "{log}");
    }

    #[tokio::test]
    async fn two_kills_at_once_prove_the_end_each_and_release_memory_once() {
        // The memory of another handle shows a second release.
        for second_proves in [true, false] {
            let (adapter, handle) = ephemeral_adapter();
            let _other = adapter.reserve_committed_memory_mib(128).expect("budget");
            let root = "/w/exec-1";
            drop(adapter.begin_exec(&handle, root).expect("started"));
            adapter
                .commit_exec_memory(&handle, root, 384)
                .expect("budget");
            let both_search = tokio::sync::Barrier::new(2);
            let kill = |proven: bool| {
                let both_search = &both_search;
                adapter.kill_exec_vms(&handle, move |_| async move {
                    both_search.wait().await;
                    end_of_vm(proven).await
                })
            };
            let (first, second) = tokio::join!(kill(true), kill(second_proves));
            first.expect("proven by itself");
            assert_eq!(second.is_ok(), second_proves, "no kill borrows a proof");
            assert_eq!(adapter.committed_memory_used_mib_for_test(), 128);
        }
    }

    #[tokio::test]
    async fn a_dropped_exec_keeps_its_vm_registered_until_the_end_is_proven() {
        let (adapter, handle) = ephemeral_adapter();
        let root = "/w/exec-1";
        let exec = async {
            let (_running, mut stop) = adapter.begin_exec(&handle, root).expect("started");
            adapter
                .commit_exec_memory(&handle, root, 512)
                .expect("budget");
            until_stopped::<()>(&mut stop, std::future::pending()).await
        };
        let dropped = tokio::time::timeout(Duration::from_millis(10), exec).await;
        assert!(dropped.is_err(), "the VM does not end by itself");
        let running = adapter.with_state(&handle, |state| state.running_execs.len());
        assert_eq!(running.expect("held"), 0);

        let failed = adapter.end_exec_vm(&handle, root, end_of_vm(false)).await;
        assert!(failed.is_err());
        assert_eq!(adapter.committed_memory_used_mib_for_test(), 512);
        adapter
            .kill_exec_vms(&handle, |ended| {
                assert_eq!(ended, root);
                end_of_vm(true)
            })
            .await
            .expect("the VM ended");
        assert_eq!(adapter.committed_memory_used_mib_for_test(), 0);
    }

    #[tokio::test]
    async fn a_leftover_exec_vm_is_ended_again_before_memory_is_refused() {
        let (adapter, handle) = ephemeral_adapter();
        // One exec is over but the end of its VM was not proven, another one runs.
        let leftover = "/w/exec-1";
        drop(adapter.begin_exec(&handle, leftover).expect("started"));
        adapter
            .commit_exec_memory(&handle, leftover, 256)
            .expect("budget");
        let running = "/w/exec-2";
        let _running = adapter.begin_exec(&handle, running).expect("started");
        adapter
            .commit_exec_memory(&handle, running, 128)
            .expect("budget");

        adapter
            .end_leftover_exec_vms(128, |root| {
                assert!(root.is_empty(), "there is room, so `{root}` is left alone");
                end_of_vm(true)
            })
            .await;
        for proven in [false, true] {
            adapter
                .end_leftover_exec_vms(256, |root| {
                    assert_eq!(root, leftover, "a running exec keeps its VM");
                    end_of_vm(proven)
                })
                .await;
            let next = adapter.reserve_committed_memory_mib(256);
            assert_eq!(next.is_ok(), proven, "only a proven end frees memory");
        }
        assert_eq!(adapter.committed_memory_used_mib_for_test(), 128);
        let roots = adapter.with_state(&handle, |state| {
            state.exec_vms.keys().cloned().collect::<Vec<_>>()
        });
        assert_eq!(roots.expect("held"), [running]);
    }

    #[test]
    fn an_ordinary_exec_exit_stays_an_exit() {
        let (adapter, handle) = ephemeral_adapter();
        let exit = |exit_code| {
            Ok(ExecResult {
                exit_code,
                stdout: Bytes::new(),
                stderr: Bytes::new(),
                duration_ms: 0,
            })
        };
        let result = adapter.finish_exec(&handle, exit(3)).expect("exit");
        assert_eq!(result.exit_code, 3);
        let status = |state: &mut HandleState| (state.status.clone(), state.exit_code);
        let exited = (ProcessStatus::Exited { code: 3 }, Some(3));
        assert_eq!(adapter.with_state(&handle, status).expect("held"), exited);
        // An exit that is reported after a kill was asked for is not recorded.
        adapter
            .with_state(&handle, |state| state.killed = true)
            .expect("held");
        assert!(adapter.finish_exec(&handle, exit(0)).is_err());
        assert_eq!(adapter.with_state(&handle, status).expect("held"), exited);
    }

    #[tokio::test]
    async fn hypervisor_path_must_be_absolute_before_any_vm_starts() {
        require_absolute_ch_bin("/opt/cloud-hypervisor").expect("absolute path");
        for ch_bin in [
            "cloud-hypervisor",
            "./cloud-hypervisor",
            "~/ch",
            "C:\\ch",
            "",
        ] {
            let mut config = CloudHypervisorAdapter::new_for_test().config;
            config.ch_bin = ch_bin.to_string();
            let error = match CloudHypervisorAdapter::try_new(config).await {
                Ok(_) => panic!("`{ch_bin}` must be refused"),
                Err(error) => error,
            };
            assert!(matches!(
                error,
                SandboxAdapterError::AdapterUnavailable { .. }
            ));
            assert!(error.to_string().contains("HANDSHAKE_CH_BIN"));
        }
    }

    #[test]
    fn detached_scripts_quote_every_value_and_prove_the_end_before_removal() {
        let bin = "/opt/it's; touch x/cloud-hypervisor";
        let root = "/w'$(touch y)/persistent-1";
        let marker = VmRootMarker {
            owner: "7 8".to_string(),
            token: "it's; touch z".to_string(),
        };
        for script in [
            detached_vm_status_script(bin, root),
            detached_vm_reclaim_script(bin, root, Signal::Term, Some(&marker)),
        ] {
            assert!(!script.contains('\n'), "the script is one argv element");
            assert!(script.starts_with(&format!(
                "bin=$(readlink -f {} 2>/dev/null); root={}; ",
                sh_quote_wsl(bin),
                sh_quote_wsl(root)
            )));
            assert_eq!(script.matches("touch x").count(), 1);
            assert_eq!(script.matches("touch y").count(), 1);
            // Exact root and exact executable, or nothing is touched.
            assert!(script.contains("grep -Fxq -e \"$root/ch.sock\" -e \"$root/initramfs.cpio\""));
            assert!(script.contains("readlink -f \"/proc/$1/exe\""));
            assert!(script.contains("exit 44"));
            assert!(!script.contains("pkill"), "never signal by pattern");
        }
        assert!(!detached_vm_status_script(bin, root).contains("kill -s"));
        assert!(!detached_vm_status_script(bin, root).contains("rm -rf"));

        for (signal, name) in [
            (Signal::Term, "TERM"),
            (Signal::Kill, "KILL"),
            (Signal::Int, "INT"),
        ] {
            let script = detached_vm_reclaim_script(bin, root, signal, Some(&marker));
            let at = |text: &str| {
                script
                    .rfind(text)
                    .unwrap_or_else(|| panic!("missing {text}"))
            };
            let first_signal = script.find("kill -s").expect("signal the VM");
            assert!(script[first_signal..].starts_with(&format!("kill -s {name} \"$pid\"")));
            assert_eq!(
                script.matches("if is_vm \"$pid\"; then kill -s").count(),
                script.matches("kill -s").count(),
                "every signal follows a fresh identity check"
            );
            // The marker is compared before the first signal and before removal.
            assert!(script.contains(&format!(
                "[ \"$owner\" = '7 8' ] && [ \"$token\" = {} ]",
                sh_quote_wsl(&marker.token)
            )));
            assert!(script.contains("exit 46"));
            assert!(script.find("; check_marker; outcome=").unwrap() < first_signal);
            assert!(script.contains(&format!("; check_marker; {REMOVE_VM_ROOT}")));
            assert!(at("wait_end 20") < at("find_vm;"));
            assert!(at("find_vm;") < at("exit 41"));
            // A process that cannot be read stops the removal, not the signal.
            assert!(script.contains("exit 41; fi; all_read; check_marker; "));
            assert!(at("exit 41") < at("rm -rf -- \"$root\""));
            assert!(at("rm -rf -- \"$root\"") < at("exit 42"));
            assert!(at("exit 42") < at("echo HSK_DETACHED_VM_RECLAIMED"));
        }

        let owner = vm_root_owner_script(root);
        assert_eq!(owner.matches("touch y").count(), 1);
        assert!(owner.contains(&sh_quote_wsl(root)));
    }

    #[test]
    fn detached_reclaim_is_idempotent_and_accepts_only_a_proven_end() {
        let output = |exit_code: i32, stdout: &str| CliOutput {
            exit_code,
            stdout: Bytes::from(stdout.to_string()),
            stderr: Bytes::from_static(b"reason"),
            duration_ms: 0,
        };
        assert_eq!(
            detached_reclaim_outcome(
                "/w/persistent-1",
                &output(0, "HSK_DETACHED_VM_TERMINATED\nHSK_DETACHED_VM_RECLAIMED\n")
            )
            .expect("first reclaim"),
            RestartCleanupOutcome::Terminated
        );
        assert_eq!(
            detached_reclaim_outcome(
                "/w/persistent-1",
                &output(0, "HSK_DETACHED_VM_ABSENT\nHSK_DETACHED_VM_RECLAIMED\n")
            )
            .expect("second reclaim of the ended VM"),
            RestartCleanupOutcome::AlreadyAbsent
        );
        for unproven in [
            output(0, ""),
            output(0, "HSK_DETACHED_VM_ABSENT\n"),
            output(0, "echo HSK_DETACHED_VM_RECLAIMED"),
            output(41, "HSK_DETACHED_VM_RECLAIMED\n"),
            output(44, ""),
            output(-1, "HSK_DETACHED_VM_RECLAIMED\n"),
        ] {
            let error = detached_reclaim_outcome("/w/persistent-1", &unproven)
                .expect_err("an unproven end is an error");
            assert!(error.to_string().contains("/w/persistent-1"));
        }
    }

    #[tokio::test]
    async fn kill_reports_an_unproven_vm_end_and_keeps_the_handle_live() {
        // Neither program ends a VM: the first cannot start, the second (this
        // test binary, which rejects the `-d` option) exits non-zero.
        let missing =
            std::env::temp_dir().join(format!("hsk-missing-wsl-{}.exe", Uuid::now_v7().simple()));
        let refusing = std::env::current_exe().expect("test binary path");
        for wsl_exe in [missing, refusing] {
            let mut adapter = CloudHypervisorAdapter::new_for_test();
            adapter.config = adapter
                .config
                .clone()
                .with_work_dir(format!("/test/unproven-kill-{}", Uuid::now_v7().simple()))
                .with_committed_memory_budget_mib(64);
            adapter.config.wsl_exe = wsl_exe.clone();
            adapter
                .reserve_committed_memory_mib(64)
                .expect("reservation fits")
                .disarm();
            let handle = rollback_test_handle();
            let vm_root = adapter.detached_vm_root(&handle).expect("exact VM root");
            let mut state = HandleState::default();
            state.persistent = Some(PersistentVm {
                api_socket: format!("{vm_root}/ch.sock"),
                agent_socket: String::new(),
                serial_log: format!("{vm_root}/serial.log"),
                vm_root,
                warm_agent_guest_path: None,
            });
            state.committed_memory_mib = 64;
            adapter.handles.lock().unwrap().insert(handle.id, state);

            for _attempt in 0..2 {
                adapter
                    .kill(&handle, Signal::Kill)
                    .await
                    .expect_err("kill must not report success without proof");
                assert_eq!(
                    adapter.status(&handle).await.expect("handle stays known"),
                    ProcessStatus::Running
                );
                assert_eq!(adapter.live_persistent_handle_ids(), vec![handle.id]);
                assert_eq!(
                    adapter.committed_memory_used_mib_for_test(),
                    64,
                    "memory of a VM that may still run stays reserved ({wsl_exe:?})"
                );
            }
            adapter.release_committed_memory_mib(64);
        }
    }

    #[test]
    fn a_planned_handle_names_one_vm_and_never_a_snapshot() {
        let mut adapter = CloudHypervisorAdapter::new_for_test();
        adapter.config = adapter.config.clone().with_work_dir("/w");
        let snapshot = SnapshotRef::new(
            AdapterId::new(CLOUD_HYPERVISOR_ADAPTER_ID),
            format!("/w/snap-{TEST_TOKEN_31}0"),
        );
        let spawned = adapter.plan_start(None).expect("planned start");
        let restored = adapter
            .plan_start(Some(&snapshot))
            .expect("planned restore");
        assert_eq!(spawned.place, format!("{}:/w", adapter.config.distro()));
        assert_eq!(spawned.place, restored.place);
        assert_ne!(
            spawned.handle,
            adapter.plan_start(None).expect("planned start").handle
        );

        for (planned, prefix, other, root) in [
            (
                &spawned.handle,
                PERSISTENT_VM_PREFIX,
                RESTORED_VM_PREFIX,
                "/w/persistent-",
            ),
            (
                &restored.handle,
                RESTORED_VM_PREFIX,
                PERSISTENT_VM_PREFIX,
                "/w/restore-",
            ),
        ] {
            assert_eq!(
                &planned_or_new_vm_handle(prefix, Some(planned)).expect("the planned handle"),
                planned
            );
            planned_or_new_vm_handle(other, Some(planned)).expect_err("another kind of VM");
            let vm_root = adapter.detached_vm_root(planned).expect("exact root");
            assert!(vm_root.starts_with(root));
            // The snapshot, its manifest and the source of a restore stay: the only
            // removal names the root of this VM.
            let marker = VmRootMarker {
                owner: "20 9".to_string(),
                token: "aa-1".to_string(),
            };
            let script = detached_vm_reclaim_script("/b/ch", &vm_root, Signal::Kill, Some(&marker));
            assert!(script.contains(&format!("root={}; ", sh_quote_wsl(&vm_root))));
            assert_eq!(
                script.matches("rm -").count(),
                REMOVE_VM_ROOT.matches("rm -").count()
            );
            assert!(script.contains(REMOVE_VM_ROOT));
            assert!(!script.contains("snap-"));
        }
    }

    #[tokio::test]
    async fn the_check_of_a_planned_start_waits_for_its_rollback() {
        let mut adapter = CloudHypervisorAdapter::new_for_test();
        let parent = rollback_test_root("planned-rollback");
        adapter.config = adapter
            .config
            .clone()
            .with_work_dir(parent.to_string_lossy().to_string());
        adapter.config.wsl_exe =
            std::env::temp_dir().join(format!("hsk-missing-wsl-{}.exe", Uuid::now_v7().simple()));
        adapter.registration_rollback_uses_host_fs = true;
        let planned = adapter.plan_start(None).expect("planned start").handle;
        let vm_root = adapter.detached_vm_root(&planned).expect("exact root");
        std::fs::create_dir_all(&vm_root).expect("create the root of the start");

        let mut rollback =
            PersistentRegistrationRollback::new(adapter.clone(), planned.id, vm_root.clone())
                .expect("register the start");
        rollback.retain_child(spawn_registration_test_sleeper());
        let error = adapter
            .wait_for_start_rollback(&vm_root, Duration::from_millis(60))
            .await
            .expect_err("the start is still open");
        assert!(error.to_string().contains("still runs"), "{error}");

        drop(rollback);
        adapter
            .wait_for_start_rollback(&vm_root, START_ROLLBACK_LIMIT)
            .await
            .expect("the rollback ends");
        assert!(!Path::new(&vm_root).exists(), "the rollback came first");
        // Its result is not taken on trust: without WSL the end stays unproven.
        let error = adapter
            .reclaim_planned(&planned)
            .await
            .expect_err("the end cannot be proven");
        assert!(matches!(
            error,
            SandboxAdapterError::AdapterUnavailable { .. }
        ));
        std::fs::remove_dir_all(&parent).expect("remove the test folder");
    }

    #[test]
    fn a_root_without_an_owner_is_accepted_only_after_it_is_gone() {
        let output = |exit_code: i32, stdout: &str| CliOutput {
            exit_code,
            stdout: Bytes::from(stdout.to_string()),
            stderr: Bytes::from_static(b"reason"),
            duration_ms: 0,
        };
        let root = format!("/w/persistent-{TEST_TOKEN_31}0");
        refuse_unowned_vm(&root, &output(0, "ABSENT\n")).expect("the start never got a root");
        for unclear in [
            output(0, "PRESENT\n"),
            output(0, ""),
            output(40, "ABSENT\n"),
            output(-1, ""),
        ] {
            let error = refuse_unowned_vm(&root, &unclear).expect_err("not proven");
            assert!(error.to_string().contains(&root), "{error}");
        }
        let script = unowned_vm_script("/b/ch", &root);
        let at = |text: &str| {
            script
                .find(text)
                .unwrap_or_else(|| panic!("missing {text}"))
        };
        assert!(script.contains("find_vm; refuse_unrecorded_restore; keep() "));
        // The folder goes only without a VM, a link, a foreign user and an owner file.
        assert_eq!(
            script.matches("rm -").count(),
            REMOVE_VM_ROOT.matches("rm -").count()
        );
        for refusal in [
            "if [ -n \"$pids\" ]; then keep ",
            "[ -L \"$root\" ] || [ ! -d \"$root\" ] || [ ! -O \"$root\" ]; then keep ",
            "if [ -e \"$root/$pid_file\" ]; then keep ",
        ] {
            assert!(at(refusal) < at(REMOVE_VM_ROOT), "{refusal}");
        }
        for change in ["kill -s", "mv "] {
            assert!(!script.contains(change), "no process is ended here");
        }
    }

    #[test]
    fn a_removal_that_is_cut_off_keeps_the_owner_until_the_end() {
        let at = |text: &str| {
            REMOVE_VM_ROOT
                .find(text)
                .unwrap_or_else(|| panic!("missing {text}"))
        };
        assert!(at("\"$token_file\"|\"$pid_file\") continue") < at("rm -rf -- \"$f\""));
        assert!(at("rm -rf -- \"$f\"") < at("rm -f -- \"$root/$token_file\""));
        assert!(at("rm -f -- \"$root/$token_file\"") < at("rm -f -- \"$root/$pid_file\""));
        assert!(at("rm -f -- \"$root/$pid_file\"") < at("rm -rf -- \"$root\""));
        assert!(at("rm -rf -- \"$root\"") < at("VM root still exists"));
        // A process that cannot be read is unknown, not gone.
        let root = format!("/w/persistent-{TEST_TOKEN_31}0");
        for script in [
            detached_vm_status_script("/b/ch", &root),
            detached_vm_reclaim_script("/b/ch", &root, Signal::Kill, None),
            unowned_vm_script("/b/ch", &root),
            rootless_vms_script("/w"),
        ] {
            assert!(!script.contains("[ -r \"/proc/$"), "{script}");
            assert!(!script.contains("[ -r \"$proc"), "{script}");
        }
    }

    /// The scripts in a real WSL, without a VM: it needs neither KVM nor Cloud Hypervisor and
    /// works in one new folder below `/tmp`.
    #[tokio::test]
    #[ignore = "requires the WSL distro; run with HANDSHAKE_CH_LIVE=1 -- --ignored"]
    async fn live_wsl_a_half_removed_root_is_removed_by_the_next_check() {
        assert_eq!(
            std::env::var("HANDSHAKE_CH_LIVE").as_deref(),
            Ok("1"),
            "set HANDSHAKE_CH_LIVE=1 to run this in the WSL distro"
        );
        let mut adapter = CloudHypervisorAdapter::new_for_test();
        let work_dir = format!("/tmp/hsk-half-removed-{}", Uuid::now_v7().simple());
        adapter.config = adapter.config.clone().with_work_dir(work_dir.clone());
        // Any program that exists: no VM runs in this test.
        adapter.config.ch_bin = "/bin/sh".to_string();
        let owner = format!(
            "printf '%s\\n' {} > \"$r/{VM_ROOT_OWNER_PID_FILE}\"; ",
            sh_quote_wsl(&VmRootOwner::this_process().to_marker())
        );
        let token = format!("printf 'aa-1\\n' > \"$r/{VM_ROOT_OWNER_TOKEN_FILE}\"; ");
        let content = ": > \"$r/serial.log\"; mkdir \"$r/.sub\"; : > \"$r/.sub/file\"; ";
        let folder = "mkdir -p \"$r\"; ";

        let mut failures = Vec::new();
        for (state, setup, removed) in [
            ("complete", format!("{folder}{owner}{token}{content}"), true),
            ("content gone", format!("{folder}{owner}{token}"), true),
            ("token gone", format!("{folder}{owner}"), true),
            ("empty", folder.to_string(), true),
            ("content without owner", format!("{folder}{content}"), true),
            ("never made", String::new(), true),
            (
                "link",
                "mkdir -p \"$r.other\"; : > \"$r.other/kept\"; ln -s \"$r.other\" \"$r\"; "
                    .to_string(),
                false,
            ),
        ] {
            let planned = adapter.plan_start(None).expect("planned start").handle;
            let vm_root = adapter.detached_vm_root(&planned).expect("exact root");
            let root = sh_quote_wsl(&vm_root);
            let made = run_wsl_sh(
                &adapter.config,
                &format!("set -e; r={root}; {setup}"),
                PROBE_TIMEOUT_MS,
            )
            .await;
            if !matches!(&made, Ok(output) if output.exit_code == 0) {
                failures.push(format!("{state}: setup {made:?}"));
                continue;
            }
            // The second check finds nothing any more.
            for round in 1..=2 {
                let result = adapter.reclaim_planned(&planned).await;
                if result.is_ok() != removed {
                    failures.push(format!("{state}, check {round}: {result:?}"));
                }
            }
            let left = run_wsl_sh(
                &adapter.config,
                &format!(
                    "r={root}; if [ -e \"$r\" ] || [ -L \"$r\" ]; then echo LEFT; else echo GONE; fi; \
                     if [ -e \"$r.other/kept\" ]; then echo KEPT; fi"
                ),
                PROBE_TIMEOUT_MS,
            )
            .await;
            let expected = if removed { "GONE\n" } else { "LEFT\nKEPT\n" };
            if !matches!(&left, Ok(output) if output.stdout == expected.as_bytes()) {
                failures.push(format!("{state}: left {left:?}"));
            }
        }
        if !remove_wsl_path(&adapter.config, &work_dir).await {
            failures.push(format!("{work_dir} is left in WSL"));
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    #[test]
    fn a_search_without_a_handle_names_every_unclear_vm() {
        let root = |digit: char| format!("/w/persistent-{TEST_TOKEN_31}{digit}");
        let probe: String = [
            ("LIVE_CH", "30 9", root('0')),
            ("NO_CH", "10 1", root('1')),
            // No creation time: any process may have this PID now.
            ("LIVE_CH", "30", root('2')),
            ("LIVE_CH", "", root('3')),
            ("NO_CH", "40 9", root('4')),
            ("LIVE_CH", "20 9", root('5')),
            ("NO_CH", "20 9", root('6')),
        ]
        .iter()
        .map(|(status, owner, root)| format!("{status}\t{owner}\taa-1\t{root}\0"))
        .collect();
        let sweep =
            classify_vm_roots_from_probe(probe.as_bytes(), "/w", &[], TEST_THIS_PROCESS, |owner| {
                match owner.pid {
                    20 => Ok(false),
                    30 => Ok(true),
                    _ => Err(std::io::Error::from_raw_os_error(5)),
                }
            })
            .expect("sweep");
        let mut left = unclear_vm_roots(sweep, vec![root('7')]);
        left.sort();
        assert_eq!(left, ['2', '3', '4', '5', '6', '7'].map(root));
        assert!(unclear_vm_roots(VmRootSweep::default(), Vec::new()).is_empty());

        let output = |exit_code: i32, stdout: String| CliOutput {
            exit_code,
            stdout: Bytes::from(stdout),
            stderr: Bytes::new(),
            duration_ms: 0,
        };
        let listing = format!("{}\0/w/other\0{ROOTLESS_VMS_READ}", root('8'));
        assert_eq!(
            rootless_vms_from_probe("/w", &output(0, listing.clone())).expect("complete list"),
            [root('8')]
        );
        for incomplete in [
            output(40, listing),
            output(0, format!("{}\0", root('8'))),
            output(0, String::new()),
        ] {
            rootless_vms_from_probe("/w", &incomplete).expect_err("the list is incomplete");
        }
        let script = rootless_vms_script("/w'$(touch y)");
        assert!(!script.contains('\n'), "the script is one argv element");
        assert!(script.contains(&format!("in {}/*) ", sh_quote_wsl("/w'$(touch y)"))));
        assert_eq!(script.matches("touch y").count(), 1);
        for change in ["kill", "rm -", "mv "] {
            assert!(!script.contains(change), "the search changes nothing");
        }
    }

    /// The arguments of a one-shot VM on `exec_root`, as `exec` starts it.
    fn exec_vm_args(config: &CloudHypervisorConfig, exec_root: &str) -> Vec<String> {
        let mut adapter = CloudHypervisorAdapter::new_for_test();
        adapter.config = config.clone();
        adapter
            .boot_args(
                "Y21k",
                "",
                &format!("{exec_root}/initramfs.cpio"),
                &format!("{exec_root}/serial.log"),
                512,
            )
            .expect("arguments of an exec VM")
    }

    #[test]
    fn the_search_without_a_folder_looks_for_a_file_that_every_kind_of_vm_names() {
        let script = rootless_vms_script("/w");
        let files: Vec<&str> = script
            .split("for file in ")
            .nth(1)
            .and_then(|rest| rest.split(';').next())
            .expect("the files of the search")
            .split(' ')
            .collect();
        // The rule of the script: the first file that an argument names gives the folder.
        let folder = |args: &[String]| {
            files.iter().find_map(|file| {
                args.iter()
                    .find_map(|arg| arg.split_once(&format!("/{file}")))
                    .map(|(folder, _)| folder.to_string())
            })
        };
        let root = |kind: &str| format!("/w/{kind}-{TEST_TOKEN_31}0");
        let adapter = CloudHypervisorAdapter::new_for_test();
        let exec = exec_vm_args(&adapter.config, &root("exec"));
        assert!(!exec.iter().any(|arg| arg.contains("ch.sock")), "{exec:?}");
        assert_eq!(folder(&exec), Some(root("exec")));
        // An image outside the folder must not hide the socket of a persistent VM.
        let vm_root = root("persistent");
        let persistent = adapter
            .persistent_boot_args(
                &format!("{vm_root}/ch.sock"),
                "/shared/initramfs.cpio",
                &format!("{vm_root}/serial.log"),
                &format!("{vm_root}/agent.sock"),
                None,
                512,
            )
            .expect("arguments of a persistent VM");
        assert_eq!(folder(&persistent), Some(vm_root));
        // A VM that ended meanwhile is not reported: the folder is looked for between two reads.
        let at = |text: &str| {
            script
                .find(text)
                .unwrap_or_else(|| panic!("missing {text}"))
        };
        assert!(at("vm_dir || continue; ") < at("if [ -d \"$d\" ]; then continue; fi; "));
        assert!(at("if [ -d \"$d\" ]; then continue; fi; ") < at("if vm_dir && "));
        assert!(at("if vm_dir && ") < at("printf '%s\\000' \"$d\""));
    }

    /// The search and the restart cleanup in a real WSL with real processes that carry the
    /// arguments of an exec VM. It needs neither KVM nor Cloud Hypervisor: the program is a
    /// waiting shell, which ends when its stop file appears and at the latest after 60 seconds.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires the WSL distro; run with HANDSHAKE_CH_LIVE=1 -- --ignored"]
    async fn live_wsl_an_exec_vm_without_a_folder_is_found_and_refutes_the_cleanup() {
        assert_eq!(
            std::env::var("HANDSHAKE_CH_LIVE").as_deref(),
            Ok("1"),
            "set HANDSHAKE_CH_LIVE=1 to run this in the WSL distro"
        );
        let mut adapter = CloudHypervisorAdapter::new_for_test();
        let work_dir = format!("/tmp/hsk-rootless-{}", Uuid::now_v7().simple());
        adapter.config = adapter.config.clone().with_work_dir(work_dir.clone());
        // Any program that exists: no VM runs in this test.
        adapter.config.ch_bin = "/bin/sh".to_string();
        let config = adapter.config.clone();
        let exec_root = format!("{work_dir}/exec-{}", Uuid::now_v7().simple());
        let stop = format!("{work_dir}/stop");
        let shell = |script: String| {
            let config = config.clone();
            async move { run_wsl_sh(&config, &script, PROBE_TIMEOUT_MS).await }
        };
        let made = shell(format!("mkdir -p {}", sh_quote_wsl(&exec_root))).await;
        assert!(
            matches!(&made, Ok(output) if output.exit_code == 0),
            "{made:?}"
        );

        let mut args = exec_vm_args(&config, &exec_root);
        let wait = "n=0; while [ ! -e \"$0\" ] && [ \"$n\" -lt 600 ]; do \
                    n=$((n+1)); sleep 0.1; done";
        // `-d <distro> -e <program>` is followed by the arguments of the VM.
        drop(args.splice(4..4, ["-c", wait, &stop].map(str::to_string)));
        let program = tokio::spawn({
            let config = config.clone();
            async move {
                run_host_command(config.wsl_exe(), &args, None, Some(90_000), Uuid::nil()).await
            }
        });
        let ephemeral = ProcessHandle::new(
            AdapterId::new(CLOUD_HYPERVISOR_ADAPTER_ID),
            None,
            format!("hsk-ch-{}", Uuid::now_v7().simple()),
        );
        let list = || async {
            adapter
                .rootless_vms()
                .await
                .map_err(|error| error.to_string())
        };

        // From here on nothing panics before the program got its stop file.
        let mut failures = Vec::new();
        let with_folder = list().await;
        if with_folder != Ok(Vec::new()) {
            failures.push(format!("the folder is there: {with_folder:?}"));
        }
        let removed = shell(format!("rmdir {}", sh_quote_wsl(&exec_root))).await;
        if !matches!(&removed, Ok(output) if output.exit_code == 0) {
            failures.push(format!("remove the folder: {removed:?}"));
        }
        let limit = Instant::now() + Duration::from_secs(20);
        let mut found = list().await;
        while found == Ok(Vec::new()) && Instant::now() < limit {
            tokio::time::sleep(Duration::from_millis(200)).await;
            found = list().await;
        }
        // A relay of WSL may carry the same arguments.
        let only_ours =
            |roots: &Vec<String>| !roots.is_empty() && roots.iter().all(|root| *root == exec_root);
        if !found.as_ref().is_ok_and(only_ours) {
            failures.push(format!("the folder is gone: {found:?}"));
        }
        let refused = adapter.cleanup_after_restart(&ephemeral).await;
        if !matches!(&refused, Err(error) if error.to_string().contains(&exec_root)) {
            failures.push(format!("cleanup beside the program: {refused:?}"));
        }
        let stopped = shell(format!(": > {}", sh_quote_wsl(&stop))).await;
        if !matches!(&stopped, Ok(output) if output.exit_code == 0) {
            failures.push(format!("write the stop file: {stopped:?}"));
        }
        let ended = program.await;
        if !matches!(&ended, Ok(Ok(output)) if output.exit_code == 0) {
            failures.push(format!("end of the program: {ended:?}"));
        }
        let cleaned = adapter.cleanup_after_restart(&ephemeral).await;
        if !matches!(cleaned, Ok(RestartCleanupOutcome::AlreadyAbsent)) {
            failures.push(format!("cleanup after the end: {cleaned:?}"));
        }
        if !remove_wsl_path(&config, &work_dir).await {
            failures.push(format!("{work_dir} is left in WSL"));
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    #[test]
    fn cleanup_of_an_ephemeral_handle_is_refuted_by_every_exec_vm_without_a_known_owner() {
        // The work folder itself must not count as an exec root.
        let root = |kind: &str, digit: char| format!("/w/exec-x/{kind}-{TEST_TOKEN_31}{digit}");
        let marker = || VmRootMarker {
            owner: "20 9".to_string(),
            token: "aa-1".to_string(),
        };
        let after = || VmRootSweep {
            orphans: vec![(root("exec", '0'), marker())],
            abandoned: vec![(root("persistent", '1'), marker())],
            unidentified: vec![root("exec", '2'), root("persistent", '3')],
            alive_by_pid_alone: vec![root("exec", '4'), root("restore", '5')],
            ..VmRootSweep::default()
        };
        let orphans = format!(
            "left orphan VM roots: {},{}",
            root("exec", '0'),
            root("persistent", '1')
        );
        assert_eq!(failures_of_cleanup(after(), None), [orphans.clone()]);
        let rootless = vec![root("exec", '6'), root("persistent", '7')];
        let failures = failures_of_cleanup(after(), Some(rootless));
        assert_eq!(failures.len(), 2);
        assert_eq!(failures[0], orphans);
        let named = ['2', '4', '6'].map(|digit| root("exec", digit)).join(", ");
        assert!(
            failures[1].contains(&format!("may still run on {named}. End it")),
            "{}",
            failures[1]
        );
        assert!(failures_of_cleanup(VmRootSweep::default(), Some(Vec::new())).is_empty());
    }

    #[test]
    fn owner_marker_uses_boot_unique_token_file_inside_vm_root() {
        let marker = format!("/tmp/vm-root/{VM_ROOT_OWNER_TOKEN_FILE}");
        assert_eq!(marker, "/tmp/vm-root/.hsk-owner-token");
        assert_eq!(VM_ROOT_OWNER_TOKEN_FILE, ".hsk-owner-token");
        assert_ne!(
            CloudHypervisorAdapter::new_for_test().owner_token,
            CloudHypervisorAdapter::new_for_test().owner_token,
            "fresh backend adapters must never share an ownership token"
        );
    }

    #[test]
    fn restart_vm_cleanup_script_fails_closed_on_probe_or_tool_failure() {
        let root = "/tmp/hsk vm/persistent-1";
        let cleanup = detached_vm_reclaim_script("/b/ch", root, Signal::Kill, None);
        let first = |text: &str| {
            cleanup
                .find(text)
                .unwrap_or_else(|| panic!("missing {text}"))
        };
        let last = |text: &str| {
            cleanup
                .rfind(text)
                .unwrap_or_else(|| panic!("missing {text}"))
        };
        // A missing tool ends the script before the first look at a process.
        let tools = "for tool in cat readlink tr grep sleep rm; do command -v \"$tool\"";
        assert!(first(tools) < first("missing tool: $tool\" >&2; exit 40"));
        assert!(first("missing tool: $tool\" >&2; exit 40") < first("find_vm; "));
        // A process list that cannot be read is an error, not an ended VM.
        assert!(cleanup.contains("processes that cannot be read:$unread\" >&2; exit 40"));
        assert!(cleanup.contains("[ ! -e \"/proc/$1\" ] || unread=\"$unread $1\"; return 1; "));
        assert!(cleanup.contains("[ -n \"$self\" ] || unread=\"$unread $$\"; "));
        assert_eq!(
            cleanup.matches("case $? in 0) ;; 1) return 1;; *)").count(),
            2,
            "a failing grep is told from one that finds nothing"
        );
        // The end is verified after the last signal and before the removal.
        assert!(last("kill -s KILL") < last("find_vm; if [ -n \"$pids\" ]"));
        assert!(last("find_vm; if [ -n \"$pids\" ]") < last("exit 41"));
        assert_eq!(
            cleanup.matches("rm -").count(),
            REMOVE_VM_ROOT.matches("rm -").count(),
            "the only removal is the one after the proof"
        );
        assert!(last("exit 41") < first("rm -rf"));
        // The script's own argv names no socket or image of the VM.
        assert!(cleanup.contains(&format!("root={};", sh_quote_wsl(root))));
        assert!(!cleanup.contains("/persistent-1/"));
        for exit_code in [40, 41, 42, 44, 45, 46, 127, -1] {
            let output = CliOutput {
                exit_code,
                stdout: Bytes::from_static(b"HSK_DETACHED_VM_RECLAIMED\n"),
                stderr: Bytes::new(),
                duration_ms: 0,
            };
            detached_reclaim_outcome(root, &output).expect_err("a failed cleanup is an error");
        }
    }

    #[test]
    fn restart_vm_cleanup_treats_configured_work_dir_as_literal_posix_ere() {
        let vm_root = "/tmp/hsk.[x]*(vm)+{1}?|^$/persistent-1";
        let cleanup = detached_vm_reclaim_script("/b/ch", vm_root, Signal::Kill, None);
        assert!(cleanup.contains(&format!("root={};", sh_quote_wsl(vm_root))));
        assert_eq!(cleanup.matches("/tmp/hsk").count(), 1);
        // The only pattern is a constant; the root is always a fixed string.
        assert_eq!(cleanup.matches("| grep ").count(), 3);
        assert_eq!(cleanup.matches("| grep -F").count(), 2);
        assert_eq!(
            cleanup
                .matches("| grep -Eq -e '^--(kernel|restore)$'")
                .count(),
            1
        );
        // Unquoted, the shell would expand it as a file name pattern.
        assert_eq!(
            cleanup.matches("$root").count(),
            cleanup.matches("\"$root").count() + cleanup.matches(" $root").count(),
        );
        for message in cleanup.split(" $root").skip(1) {
            assert!(message.trim_start_matches(" changed").starts_with("\" >&2"));
        }
        let quoted = sh_quote_wsl("/tmp/it's-literal\\.path");
        assert_eq!(quoted, "'/tmp/it'\\''s-literal\\.path'");
    }

    #[test]
    fn second_kill_of_an_own_restored_vm_ignores_roots_of_older_builds() {
        let root = "/w/restore-1";
        let marker = VmRootMarker {
            owner: String::new(),
            token: String::new(),
        };
        let call = "find_vm; refuse_unrecorded_restore; ";
        let own = detached_vm_reclaim_script("/b/ch", root, Signal::Kill, None);
        assert!(!own.contains(call), "kill knows its own root");
        for stored in [
            detached_vm_reclaim_script("/b/ch", root, Signal::Kill, Some(&marker)),
            detached_vm_status_script("/b/ch", root),
        ] {
            assert!(
                stored.contains(call),
                "a stored row may name another root than the older build used"
            );
            // The folder is named by the running VM, so a leftover blocks nothing
            // and a deleted folder hides no VM. Only both owner files clear it.
            assert!(stored.contains(
                "case \"$d\" in \"${root%/*}\"/restore-*) ;; *) continue;; esac; \
                 if [ -e \"$d/$token_file\" ] && [ -e \"$d/$pid_file\" ]; then continue; fi; \
                 name=${d##*/}; names_vm \"$pid\" || { all_read; continue; }; echo "
            ));
            assert!(stored.contains("then repeat this\" >&2; exit 45; "));
        }
        // A process list without the script itself hides such a VM, so it proves no end.
        for script in [
            detached_vm_reclaim_script("/b/ch", root, Signal::Kill, Some(&marker)),
            detached_vm_status_script("/b/ch", root),
            unowned_vm_script("/b/ch", root),
        ] {
            assert!(script.contains("own=$name; self=''; "));
            assert!(script.contains("if [ \"$pid\" = \"$$\" ]; then self=1; fi; "));
            assert!(script.contains(
                "exit 45; done; [ -n \"$self\" ] || \
                 { echo 'process list is incomplete' >&2; exit 40; }; name=$own; "
            ));
        }
        // An end is reported only after that refusal.
        let status = detached_vm_status_script("/b/ch", root);
        assert!(status.rfind(call).unwrap() < status.find("echo ENDED").unwrap());
    }

    #[test]
    fn only_a_late_kvm_device_is_asked_for_again() {
        const ALL: &str = "CH_BIN=1\nCH_KERNEL=1\nCH_INITRAMFS=1\n\
                           CH_KVM_READ=1\nCH_KVM_WRITE=1\nuid=1000\n";
        assert_eq!(prerequisite_state(0, ALL), PrerequisiteState::Ready);
        for late in ["CH_KVM_READ", "CH_KVM_WRITE"] {
            let probe = ALL.replace(&format!("{late}=1"), &format!("{late}=0"));
            assert_eq!(prerequisite_state(0, &probe), PrerequisiteState::KvmPending);
            assert_eq!(prerequisite_state(1, &probe), PrerequisiteState::Missing);
        }
        for artifact in ["CH_BIN", "CH_KERNEL", "CH_INITRAMFS"] {
            let missing = ALL.replace(&format!("{artifact}=1"), &format!("{artifact}=0"));
            let both = missing.replace("CH_KVM_READ=1", "CH_KVM_READ=0");
            for probe in [missing, both] {
                assert_eq!(
                    prerequisite_state(0, &probe),
                    PrerequisiteState::Missing,
                    "{artifact} does not appear by waiting"
                );
            }
        }
        assert_eq!(prerequisite_state(0, ""), PrerequisiteState::Missing);
        assert_eq!(prerequisite_state(1, ALL), PrerequisiteState::Missing);
    }

    #[test]
    fn boot_waits_and_guest_image_builds_use_the_configured_boot_limit() {
        let source: String = include_str!("adapter.rs").split_whitespace().collect();
        let count = |text: &str| source.matches(text).count();
        assert_eq!(
            count(concat!(
                "run_wsl_sh(config,&script,config.boot_",
                "timeout_ms())"
            )),
            2,
            "both guest image builds"
        );
        for (socket, waits) in [
            ("&api_socket", 2),
            ("&agent_socket", 1),
            ("&restore_agent_socket", 1),
        ] {
            let wait = format!("wait_for_wsl_path(&self.config,{socket},boot_timeout_ms");
            assert_eq!(count(&wait), waits, "{socket}");
        }
        assert_eq!(
            count(concat!(
                "letboot_timeout_ms=self.config.",
                "boot_timeout_ms();"
            )),
            2
        );
    }

    #[tokio::test]
    async fn boot_failure_names_the_child_state_and_the_end_of_both_logs() {
        let mut config = CloudHypervisorAdapter::new_for_test().config;
        config.wsl_exe =
            std::env::temp_dir().join(format!("hsk-missing-wsl-{}.exe", Uuid::now_v7().simple()));
        let mut child = spawn_registration_test_sleeper();
        let running =
            persistent_boot_failure_diagnostic(&config, &mut child, "/w/ch.log", "/w/serial").await;
        assert!(running.contains("persistent_child_status=running-without-readiness-socket"));
        assert!(running.contains("cloud_hypervisor_log_tail=\"<unavailable>\""));
        assert!(running.contains("guest_serial_tail=\"<unavailable>\""));
        child.kill().await.expect("stop owned test sleeper");
        let ended =
            persistent_boot_failure_diagnostic(&config, &mut child, "/w/ch.log", "/w/serial").await;
        assert!(ended.contains("persistent_child_status=exited:"));

        let mut log = vec![b'a'; 20 * 1024];
        log.extend_from_slice(b"last line");
        let tail = diagnostic_text_tail(Some(&log));
        assert_eq!(tail.len(), 16 * 1024);
        assert!(tail.ends_with("alast line"));
        assert_eq!(diagnostic_text_tail(Some(b"short")), "short");
        // The hypervisor writes the log that is read here.
        let source: String = include_str!("adapter.rs").split_whitespace().collect();
        assert!(source.contains(concat!(
            "boot_args.extend([\"--log-file\"",
            ".to_string(),ch_log.clone(),\"-v\".to_string()]);"
        )));
    }

    #[test]
    fn sandbox_root_is_configured_or_found_and_single_paths_win() {
        assert_eq!(
            sandbox_root_or_unresolved(Some(" /srv/box/ ".into())),
            "/srv/box"
        );
        for unset in [None, Some(String::new()), Some("  ".into())] {
            assert_eq!(sandbox_root_or_unresolved(unset), UNRESOLVED_SANDBOX_ROOT);
        }

        let mut config = CloudHypervisorAdapter::new_for_test().config;
        for (path, name) in config.sandbox_paths_mut().into_iter().zip([
            "/bin/cloud-hypervisor",
            "/bin/ch-remote",
            "/vmlinux",
            "/initramfs.cpio",
            "",
        ]) {
            *path = format!("{UNRESOLVED_SANDBOX_ROOT}{name}");
        }
        config.kernel = "/boot/own-kernel".to_string();
        require_absolute_ch_bin(config.ch_bin()).expect("resolved before it is used");
        assert!(config.has_unresolved_sandbox_root());
        let config = config.with_sandbox_root("/home/me/handshake-sandbox");
        assert!(!config.has_unresolved_sandbox_root());
        assert_eq!(
            config.ch_bin(),
            "/home/me/handshake-sandbox/bin/cloud-hypervisor"
        );
        assert_eq!(
            config.ch_remote_bin(),
            "/home/me/handshake-sandbox/bin/ch-remote"
        );
        assert_eq!(config.kernel(), "/boot/own-kernel", "a single path wins");
        assert_eq!(
            config.initramfs(),
            "/home/me/handshake-sandbox/initramfs.cpio"
        );
        assert_eq!(config.work_dir(), "/home/me/handshake-sandbox");
        assert_eq!(
            below_unresolved_sandbox_root("~/handshake-sandbox-2/x"),
            None
        );

        let output = |exit_code: i32, stdout: &str| CliOutput {
            exit_code,
            stdout: Bytes::from(stdout.to_string()),
            stderr: Bytes::new(),
            duration_ms: 0,
        };
        let home = "HSK_SANDBOX_ROOT=/home/me/handshake-sandbox\n";
        let with_ch = output(0, &format!("{home}HSK_SANDBOX_CH=1\n"));
        for (probe, holds_ch_bin) in [(&with_ch, true), (&output(0, home), false)] {
            assert_eq!(
                sandbox_root_from_probe(probe, holds_ch_bin).expect("root in the own home"),
                "/home/me/handshake-sandbox"
            );
        }
        for bad in [
            output(1, "HSK_SANDBOX_ROOT=/x\nHSK_SANDBOX_CH=1\n"),
            output(0, "HSK_SANDBOX_ROOT=\n"),
            output(0, "HSK_SANDBOX_ROOT=C:\\Users\\me\nHSK_SANDBOX_CH=1\n"),
            output(0, ""),
        ] {
            for holds_ch_bin in [true, false] {
                let error = sandbox_root_from_probe(&bad, holds_ch_bin).expect_err("no root");
                assert!(error.to_string().contains(SANDBOX_ROOT_ENV));
            }
        }
        // The folder of another user is named and never taken.
        let other = "/home/other/handshake-sandbox";
        for root in ["", "/root/handshake-sandbox"] {
            let probe = output(
                0,
                &format!("HSK_SANDBOX_ROOT={root}\nHSK_SANDBOX_OTHER={other}\n"),
            );
            let error = sandbox_root_from_probe(&probe, true)
                .expect_err("no hypervisor in the own home")
                .to_string();
            assert!(error.contains(SANDBOX_ROOT_ENV), "{error}");
            assert_eq!(error.contains(other), !root.is_empty(), "{error}");
        }
        let script = find_sandbox_root_script();
        assert!(script.starts_with("root=\"${HOME:+$HOME/handshake-sandbox}\"; "));
        assert_eq!(
            script.matches("root=").count(),
            1,
            "nothing else sets the root"
        );
    }

    #[tokio::test]
    async fn host_inherited_network_is_refused_at_spawn() {
        let mut adapter = CloudHypervisorAdapter::new_for_test();
        adapter.config.wsl_exe =
            std::env::temp_dir().join(format!("hsk-missing-wsl-{}.exe", Uuid::now_v7().simple()));
        let mut spec = non_persistent_idle_timeout_spec();
        spec.idle_timeout_ms = None;
        spec.metadata.clear();
        spec.net_policy = NetPolicy::HostInherited;
        let error = adapter.spawn(spec).await.expect_err("unenforceable policy");
        assert!(matches!(
            error,
            SandboxAdapterError::NetPolicyApplyFailed { .. }
        ));
        assert!(error.to_string().contains("host-inherited"));
    }

    #[tokio::test]
    async fn sweep_goes_on_after_a_root_that_cannot_be_reclaimed() {
        let (adapter, _) = adapter_holding_a_vm();
        let marker = VmRootMarker {
            owner: String::new(),
            token: String::new(),
        };
        let roots =
            ["/w/persistent-1", "/w/persistent-2"].map(|root| (root.to_string(), marker.clone()));
        let (reclaimed, failures) = adapter.reclaim_vm_roots(&roots).await;
        assert_eq!(reclaimed, 0, "WSL is not reachable here");
        assert_eq!(failures.len(), 2, "the second root is tried as well");
        for ((root, _), failure) in roots.iter().zip(&failures) {
            assert!(failure.contains(root), "{failure} must name {root}");
        }
    }

    #[tokio::test]
    async fn poisoned_registry_is_an_error_not_an_empty_list_of_live_roots() {
        fn poison<T: Send + 'static>(lock: Arc<Mutex<T>>) {
            std::thread::spawn(move || {
                let _held = lock.lock().unwrap();
                panic!("poison the registry on purpose");
            })
            .join()
            .expect_err("the thread panics while it holds the lock");
        }
        let adapter = CloudHypervisorAdapter::new_for_test();
        assert_eq!(
            adapter.live_vm_roots().expect("healthy"),
            Vec::<String>::new()
        );
        poison(adapter.handles.clone());
        adapter.live_vm_roots().expect_err("handles unknown");
        let adapter = CloudHypervisorAdapter::new_for_test();
        poison(adapter.pending_vm_roots.clone());
        adapter.live_vm_roots().expect_err("pending roots unknown");
        // The clean-up relies on the list to spare a VM of its own.
        let (adapter, handle) = adapter_holding_a_vm();
        poison(adapter.handles.clone());
        let error = adapter
            .cleanup_after_restart(&handle)
            .await
            .expect_err("a VM that may be live is not reclaimed");
        assert!(
            error.to_string().contains("registry poisoned"),
            "refused before any WSL call: {error}"
        );
    }

    #[test]
    fn boot_budget_reuses_the_larger_existing_configured_timeout() {
        let command_bounded = CloudHypervisorConfig::default()
            .with_command_timeout_ms(75_000)
            .with_probe_timeout_ms(15_000);
        assert_eq!(command_bounded.boot_timeout_ms(), 75_000);

        let probe_bounded = CloudHypervisorConfig::default()
            .with_command_timeout_ms(5_000)
            .with_probe_timeout_ms(20_000);
        assert_eq!(probe_bounded.boot_timeout_ms(), 20_000);
    }

    #[test]
    fn persistent_exec_lock_is_per_handle_not_global() {
        let adapter = CloudHypervisorAdapter::new_for_test();
        let first = Uuid::now_v7();
        let second = Uuid::now_v7();
        let first_a = adapter.persistent_exec_lock_for(first).expect("first lock");
        let first_b = adapter
            .persistent_exec_lock_for(first)
            .expect("same handle lock");
        let second_lock = adapter
            .persistent_exec_lock_for(second)
            .expect("second handle lock");

        assert!(
            Arc::ptr_eq(&first_a, &first_b),
            "same persistent handle must reuse one serial exec lock"
        );
        assert!(
            !Arc::ptr_eq(&first_a, &second_lock),
            "different persistent handles must not share a global exec lock"
        );
    }

    #[test]
    fn capabilities_are_honest_about_persistent_exec_without_warm_streaming() {
        let caps = CloudHypervisorAdapter::new_for_test().capabilities();
        assert!(caps.supports_snapshot);
        assert!(
            caps.supports_persistent_exec,
            "persistent exec is served by the serial guest channel"
        );
        assert!(
            !caps.supports_warm_agent,
            "warm-model RPC is not live until a model-serving guest agent exists"
        );
        assert!(
            !caps.supports_live_token_stream,
            "current sandbox streaming is post-hoc chunking, not live decode"
        );
    }

    #[test]
    fn capabilities_advertise_warm_agent_only_for_valid_static_guest_artifact() {
        let invalid_dir =
            std::env::temp_dir().join(format!("hsk-ch-warm-invalid-{}", Uuid::now_v7().simple()));
        std::fs::create_dir_all(&invalid_dir).expect("create invalid warm-agent dir");
        let invalid_agent = invalid_dir.join("hsk-warm-agent");
        std::fs::write(&invalid_agent, b"#!/bin/sh\n").expect("write invalid warm-agent script");
        let mut invalid_adapter = CloudHypervisorAdapter::new_for_test();
        invalid_adapter.config = invalid_adapter
            .config
            .clone()
            .with_warm_agent_host_path(&invalid_agent);
        let invalid_caps = invalid_adapter.capabilities();
        assert!(
            !invalid_caps.supports_warm_agent,
            "configured non-static artifact must not advertise warm-model RPC"
        );
        assert!(
            !invalid_caps.supports_live_token_stream,
            "configured non-static artifact must not advertise live warm frames"
        );
        let invalid_status = invalid_adapter.warm_agent_status();
        assert!(!invalid_status.warm_agent_supported);
        assert!(
            invalid_status
                .unavailable_reason
                .as_deref()
                .unwrap_or_default()
                .contains("not a complete warm-agent package"),
            "{invalid_status:?}"
        );

        let no_manifest_dir = std::env::temp_dir().join(format!(
            "hsk-ch-warm-no-manifest-{}",
            Uuid::now_v7().simple()
        ));
        std::fs::create_dir_all(&no_manifest_dir).expect("create no-manifest warm-agent dir");
        let no_manifest_agent = no_manifest_dir.join("hsk-warm-agent");
        std::fs::write(&no_manifest_agent, marked_warm_agent_elf())
            .expect("write no-manifest warm-agent");
        std::fs::write(
            no_manifest_dir.join("llama-server"),
            marked_llama_server_elf(),
        )
        .expect("write no-manifest llama-server");
        let mut no_manifest_adapter = CloudHypervisorAdapter::new_for_test();
        no_manifest_adapter.config = no_manifest_adapter
            .config
            .clone()
            .with_warm_agent_host_path(&no_manifest_agent);
        let no_manifest_caps = no_manifest_adapter.capabilities();
        assert!(
            !no_manifest_caps.supports_warm_agent,
            "unrecorded static ELF pair must not advertise warm-model RPC"
        );
        assert!(
            !no_manifest_caps.supports_live_token_stream,
            "unrecorded static ELF pair must not advertise live warm frames"
        );
        let no_manifest_status = no_manifest_adapter.warm_agent_status();
        assert!(
            no_manifest_status
                .unavailable_reason
                .as_deref()
                .unwrap_or_default()
                .contains("manifest missing"),
            "{no_manifest_status:?}"
        );

        let (fake_dir, fake_agent) = static_warm_agent_fixture("caps-fake-runtime");
        let mut fake_adapter = CloudHypervisorAdapter::new_for_test();
        fake_adapter.config = fake_adapter
            .config
            .clone()
            .with_warm_agent_host_path(&fake_agent);

        let caps = fake_adapter.capabilities();
        assert!(
            !caps.supports_warm_agent,
            "marked fake package must not advertise warm-model RPC without runtime probe proof"
        );
        assert!(
            !caps.supports_live_token_stream,
            "marked fake package must not advertise live warm frames without runtime probe proof"
        );

        let status = fake_adapter.warm_agent_status();
        assert!(!status.warm_agent_supported);
        assert!(!status.live_token_stream_supported);
        assert!(
            status
                .unavailable_reason
                .as_deref()
                .unwrap_or_default()
                .contains("not a complete warm-agent package"),
            "{status:?}"
        );
        let _ = std::fs::remove_dir_all(invalid_dir);
        let _ = std::fs::remove_dir_all(no_manifest_dir);
        let _ = std::fs::remove_dir_all(fake_dir);
    }

    #[test]
    fn warm_agent_status_is_machine_readable_and_fail_closed() {
        let adapter = CloudHypervisorAdapter::new_for_test();
        let status = adapter.warm_agent_status();
        assert_eq!(
            status.adapter_id,
            AdapterId::new(CLOUD_HYPERVISOR_ADAPTER_ID)
        );
        assert!(status.snapshot_supported);
        assert!(status.persistent_exec_supported);
        assert!(!status.warm_agent_supported);
        assert!(!status.live_token_stream_supported);
        assert_eq!(
            status.required_transport,
            CLOUD_HYPERVISOR_WARM_AGENT_REQUIRED_TRANSPORT
        );
        let reason = status
            .unavailable_reason
            .as_deref()
            .expect("unsupported status carries reason");
        assert!(reason.contains("serial-socket command channel"));
        assert!(reason.contains("model-serving"));
        assert!(reason.contains("virtio-vsock"));

        let encoded = serde_json::to_value(&status).expect("serialize warm status");
        assert_eq!(encoded["warm_agent_supported"], false);
        assert_eq!(encoded["live_token_stream_supported"], false);
        assert_eq!(
            encoded["required_transport"],
            CLOUD_HYPERVISOR_WARM_AGENT_REQUIRED_TRANSPORT
        );
    }

    #[test]
    fn persistent_boot_args_use_serial_agent_socket_without_vsock() {
        let adapter = CloudHypervisorAdapter::new_for_test();
        let args = adapter
            .persistent_boot_args(
                "/work/vm/ch.sock",
                "/work/vm/idle.cpio",
                "/work/vm/serial.log",
                "/work/vm/agent.sock",
                None,
                256,
            )
            .expect("persistent boot args");

        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "--api-socket" && pair[1] == "/work/vm/ch.sock"));
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "--serial" && pair[1] == "socket=/work/vm/agent.sock"));
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "--console" && pair[1] == "file=/work/vm/serial.log"));
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "--cmdline" && pair[1] == "console=hvc0"));
        assert!(
            !args.iter().any(|arg| arg.contains("vsock")),
            "vsock remains the follow-on transport and must not be implied by the serial agent"
        );
        assert!(
            !args.iter().any(|arg| arg.contains("hsk.warm_agent")),
            "persistent init must not imply a warm-agent protocol until the guest serves it"
        );
    }

    #[test]
    fn persistent_boot_args_can_opt_into_configured_warm_agent() {
        let adapter = CloudHypervisorAdapter::new_for_test();
        let args = adapter
            .persistent_boot_args(
                "/work/vm/ch.sock",
                "/work/vm/idle.cpio",
                "/work/vm/serial.log",
                "/work/vm/agent.sock",
                Some("/warm-agent/hsk-warm-agent"),
                256,
            )
            .expect("persistent boot args");

        assert!(args.windows(2).any(|pair| {
            pair[0] == "--cmdline"
                && pair[1] == "console=hvc0 hsk.warm_agent=/warm-agent/hsk-warm-agent"
        }));
    }

    #[test]
    fn persistent_boot_args_reject_invalid_warm_agent_guest_path() {
        let adapter = CloudHypervisorAdapter::new_for_test();
        let err = adapter
            .persistent_boot_args(
                "/work/vm/ch.sock",
                "/work/vm/idle.cpio",
                "/work/vm/serial.log",
                "/work/vm/agent.sock",
                Some("/tmp/hsk-warm-agent"),
                256,
            )
            .expect_err("warm agent must not be launched from /tmp");
        assert!(format!("{err}").contains("must not live under /tmp"));
    }

    #[test]
    fn serial_agent_bridge_enforces_frame_bound_before_buffering_forever() {
        assert!(SERIAL_AGENT_BRIDGE_PY.contains("MAX_FRAME_BYTES = 1024 * 1024"));
        assert!(SERIAL_AGENT_BRIDGE_PY.contains("base64.b64decode(sys.argv[4]"));
        assert!(SERIAL_AGENT_BRIDGE_PY.contains("HSK-AGENT-READY"));
        assert!(SERIAL_AGENT_BRIDGE_PY.contains("sock.sendall(payload)"));
        assert!(SERIAL_AGENT_BRIDGE_PY.contains("line.startswith(wanted_ready)"));
        assert!(SERIAL_AGENT_BRIDGE_PY.contains("len(payload) > MAX_FRAME_BYTES"));
        assert!(SERIAL_AGENT_BRIDGE_PY.contains("len(buf) > MAX_FRAME_BYTES"));
        assert!(SERIAL_AGENT_BRIDGE_PY.contains("guest channel response exceeded max frame bytes"));
    }

    #[test]
    fn a_failed_serial_bridge_names_its_cause_without_text_of_the_guest() {
        const OUTPUT: &str = "a private answer";
        let failed = |exit_code| {
            serial_bridge_failed(&CliOutput {
                exit_code,
                stdout: Bytes::new(),
                stderr: Bytes::from(format!("seen=response:{OUTPUT}")),
                duration_ms: 1,
            })
            .to_string()
        };
        for (exit_code, cause) in [
            (124, "no answer before the timeout"),
            (125, "too large"),
            (126, "could not be sent"),
        ] {
            let error = failed(exit_code);
            assert!(error.contains(&format!("(exit {exit_code})")), "{error}");
            assert!(error.contains(cause), "{error}");
            assert!(!error.contains(OUTPUT), "{error}");
            assert!(
                SERIAL_AGENT_BRIDGE_PY.contains(&format!("sys.exit({exit_code})")),
                "the bridge ends with {exit_code}"
            );
        }

        for (written, cause) in [
            (SERIAL_REQUEST_TOO_LARGE, "the request is too large"),
            (SERIAL_ANSWER_TOO_LARGE, "the answer is too large"),
        ] {
            assert!(SERIAL_AGENT_BRIDGE_PY.contains(written), "{written}");
            let error = serial_bridge_failed(&CliOutput {
                exit_code: 125,
                stdout: Bytes::new(),
                stderr: Bytes::from(format!("{written} for request-1 {OUTPUT}")),
                duration_ms: 1,
            })
            .to_string();
            assert!(error.ends_with(&format!("(exit 125): {cause}")), "{error}");
        }

        // A failed send adds the number of its system error, and nothing that is not a number.
        for (stderr, cause) in [
            ("32\n".to_string(), "could not be sent, error 32"),
            (format!("{OUTPUT}\n32\n"), "could not be sent, error 32"),
            ("None\n".to_string(), "could not be sent"),
            (format!("32 {OUTPUT}\n"), "could not be sent"),
            (String::new(), "could not be sent"),
        ] {
            let error = serial_bridge_failed(&CliOutput {
                exit_code: 126,
                stdout: Bytes::new(),
                stderr: Bytes::from(stderr),
                duration_ms: 1,
            })
            .to_string();
            assert!(error.contains(cause), "{error}");
            assert_eq!(
                error.contains(", error"),
                cause.contains(", error"),
                "{error}"
            );
            assert!(
                !error.contains(OUTPUT) && !error.contains("None"),
                "{error}"
            );
        }
        assert!(SERIAL_AGENT_BRIDGE_PY.contains("sys.stderr.write(str(error.errno) + \"\\n\")"));

        // Without Python there is no bridge, and only the text of WSL says so.
        let error = serial_bridge_failed(&CliOutput {
            exit_code: 1,
            stdout: Bytes::new(),
            stderr: Bytes::from("execvpe(python3) failed: No such file or directory"),
            duration_ms: 1,
        })
        .to_string();
        assert!(
            error.contains("(exit 1): execvpe(python3) failed"),
            "{error}"
        );

        // The bridge itself writes nothing that it read.
        for line in SERIAL_AGENT_BRIDGE_PY.lines() {
            if line.contains("sys.stderr") {
                assert!(!line.contains("buf") && !line.contains("preview"), "{line}");
            }
        }
        assert!(!SERIAL_AGENT_BRIDGE_PY.contains("repr("));
    }

    #[test]
    fn a_warm_line_that_is_no_frame_is_not_quoted() {
        const TEXT: &str = "a private answer";
        for (line, cause) in [
            (format!("{{\"type\":\"{TEXT}\"}}"), "no known frame"),
            (
                format!("{{\"type\":\"token\",\"request_id\":\"r\",\"token_id\":\"{TEXT}\",\"text\":\"\"}}"),
                "no known frame",
            ),
            (TEXT.to_string(), "not JSON, error at column 1"),
            (
                "x".repeat(WARM_AGENT_MAX_FRAME_BYTES + 1),
                "exceeds max size",
            ),
        ] {
            let error = decode_warm_line(&line).expect_err("no frame");
            assert!(error.contains(cause), "{error}");
            assert!(!error.contains(TEXT), "{error}");
        }
        decode_warm_line("{\"type\":\"heartbeat\",\"request_id\":null}").expect("a frame");
    }

    #[test]
    fn the_warm_bridge_logs_only_known_types_of_the_guest() {
        let script = WARM_AGENT_PERSISTENT_SERIAL_BRIDGE_PY;
        assert!(script.contains(
            "RESPONSE_TYPES = (\"ready\", \"token\", \"complete\", \"error\", \"heartbeat\")"
        ));
        assert!(script.contains("return kind if kind in RESPONSE_TYPES else \"<unknown>\""));
        let logged: Vec<&str> = script
            .lines()
            .map(str::trim)
            .filter(|line| line.starts_with("bridge_log(\"response"))
            .collect();
        assert_eq!(
            logged,
            [
                "bridge_log(\"response type=\" + response_type(frame))",
                "bridge_log(\"response type=<decode-failed>\")",
            ]
        );
    }

    #[test]
    fn persistent_warm_agent_bridge_preserves_cancel_polling() {
        assert!(WARM_AGENT_PERSISTENT_SERIAL_BRIDGE_PY.contains("control_prefix"));
        assert!(WARM_AGENT_PERSISTENT_SERIAL_BRIDGE_PY.contains("os.path.exists(cancel_path)"));
        assert!(WARM_AGENT_PERSISTENT_SERIAL_BRIDGE_PY
            .contains("json.dumps({\"type\": \"cancel\", \"request_id\": request_id}"));
        assert!(WARM_AGENT_PERSISTENT_SERIAL_BRIDGE_PY.contains("clear_cancel_if_terminal"));
        assert!(
            include_str!("adapter.rs").contains(".stderr(Stdio::piped())"),
            "persistent bridge stderr must be captured for actionable stream failures"
        );
        assert!(
            include_str!("adapter.rs")
                .contains("persistent warm-agent bridge protocol decode failed for request"),
            "protocol decode failures should include captured bridge stderr"
        );
        assert!(
            include_str!("adapter.rs").contains("persistent warm-agent bridge stdout read failed:"),
            "stdout read failures should include captured bridge stderr"
        );
        assert!(
            include_str!("adapter.rs").contains("warm_bridge_stderr_suffix"),
            "stderr formatting should stay centralized across stream failure branches"
        );

        let control = encode_persistent_bridge_cancel_control(
            "req-cancel",
            "/home/me/handshake-sandbox/vm/warm-cancel-req-cancel",
        )
        .expect("cancel control encodes");
        assert!(control.starts_with(WARM_AGENT_PERSISTENT_BRIDGE_CANCEL_PREFIX));
        assert!(control.ends_with('\n'));
        assert!(control.contains("\"request_id\":\"req-cancel\""));
        assert!(control.contains("\"cancel_path\":"));
    }

    #[test]
    fn warm_agent_cancel_path_sanitizes_request_id_segment() {
        let path = warm_agent_cancel_path("/vm/root/", "../bad/id:with spaces");
        assert!(path.starts_with("/vm/root/warm-cancel-___bad_id_with_spaces-"));
        let segment = path
            .strip_prefix("/vm/root/warm-cancel-")
            .expect("cancel path prefix");
        assert!(!segment.contains('/'));
        assert!(!segment.contains(".."));
        assert!(segment.len() <= 128);
    }

    #[test]
    fn warm_agent_cancel_path_hash_suffix_prevents_sanitized_collisions() {
        let first = warm_agent_cancel_path("/vm/root", "agent/a");
        let second = warm_agent_cancel_path("/vm/root", "agent:a");
        assert_ne!(
            first, second,
            "request IDs that sanitize to the same prefix must retain distinct cancel files"
        );
        assert!(first.starts_with("/vm/root/warm-cancel-agent_a-"));
        assert!(second.starts_with("/vm/root/warm-cancel-agent_a-"));
    }

    #[tokio::test]
    async fn warm_agent_shutdown_marks_busy_bridge_slot_closing_before_waiting() {
        let serial_lock = Arc::new(tokio::sync::Mutex::new(()));
        let bridge = Arc::new(tokio::sync::Mutex::new(
            PersistentWarmSerialBridgeSlot::default(),
        ));
        let transport = CloudHypervisorSerialWarmAgentTransport {
            config: CloudHypervisorConfig::default().with_command_timeout_ms(1_000),
            agent_socket: "/tmp/hsk-agent.sock".to_string(),
            vm_root: "/tmp/hsk-vm-root".to_string(),
            handle_id: Uuid::now_v7(),
            serial_lock: Arc::clone(&serial_lock),
            bridge: Arc::clone(&bridge),
        };
        let serial_guard = serial_lock.lock().await;
        let shutdown = tokio::spawn(async move { transport.shutdown().await });

        tokio::time::sleep(Duration::from_millis(25)).await;
        assert!(
            bridge.lock().await.closing,
            "shutdown must mark the slot closing before waiting on a busy serial channel"
        );
        assert!(
            !shutdown.is_finished(),
            "shutdown should wait for the in-use serial channel instead of reporting success early"
        );

        drop(serial_guard);
        let result = tokio::time::timeout(Duration::from_secs(1), shutdown)
            .await
            .expect("shutdown completes after serial channel releases")
            .expect("shutdown task joins");
        assert!(result.is_ok());
    }

    #[test]
    fn init_script_runs_warm_agent_only_when_cmdline_configured() {
        assert!(AGENT_INIT_SCRIPT.contains("hsk.warm_agent"));
        assert!(AGENT_INIT_SCRIPT.contains("HSK_WARM_AGENT_TRANSPORT=serial"));
        assert!(AGENT_INIT_SCRIPT.contains("PATH=\"$warm_agent_dir:$PATH\""));
        assert!(AGENT_INIT_SCRIPT.contains("\"$warm_agent\" <&3 >&3"));
        assert!(AGENT_INIT_SCRIPT.contains("warm_agent_exit"));
        assert!(AGENT_INIT_SCRIPT.contains("agent_loop()"));
        assert!(AGENT_INIT_SCRIPT.contains("HSK-EXEC"));
    }

    #[test]
    fn serial_agent_bridge_rejects_frames_too_large_for_argv_boundary() {
        let frame = "x".repeat(SERIAL_AGENT_BRIDGE_MAX_ARG_FRAME_BYTES + 1);
        let err = encode_serial_agent_bridge_frame_arg(&frame)
            .expect_err("oversized argv bridge frame must fail closed");
        assert!(format!("{err}").contains("argv bridge limit"));
    }

    #[tokio::test]
    async fn exec_on_persistent_handle_without_agent_socket_fails_closed() {
        let adapter = CloudHypervisorAdapter::new_for_test();
        let handle = ProcessHandle::new(
            AdapterId::new(CLOUD_HYPERVISOR_ADAPTER_ID),
            None,
            "hsk-ch-persistent-test",
        );
        let mut state = HandleState::default();
        state.persistent = Some(PersistentVm {
            api_socket: "/work/persistent-test/api.sock".to_string(),
            agent_socket: String::new(),
            serial_log: "/work/persistent-test/serial.log".to_string(),
            vm_root: "/work/persistent-test".to_string(),
            warm_agent_guest_path: None,
        });
        adapter.handles.lock().unwrap().insert(handle.id, state);

        let err = adapter
            .exec(
                &handle,
                Command {
                    argv: vec!["true".to_string()],
                    env_overlay: Default::default(),
                    stdin: None,
                    timeout_ms: Some(1),
                },
            )
            .await
            .expect_err("missing agent socket must fail closed");

        match err {
            SandboxAdapterError::SpawnFailed { reason, .. } => {
                assert!(reason.contains("guest agent socket is missing"));
                assert!(reason.contains("refusing dirty fallback"));
            }
            other => panic!("expected typed SpawnFailed, got {other:?}"),
        }
    }

    #[test]
    fn ch_remote_args_shape() {
        let config = CloudHypervisorConfig::default();
        let args = ch_remote_args(&config, "/run/ch.sock", &["pause".to_string()]);
        assert_eq!(args[0], "-d");
        assert!(args.contains(&"--api-socket".to_string()));
        assert!(args.contains(&"/run/ch.sock".to_string()));
        assert_eq!(args.last().unwrap(), "pause");
    }

    #[test]
    fn snapshot_success_path_resumes_source_vm_before_returning_manifest() {
        let source = include_str!("adapter.rs");
        let snapshot_body = source
            .split("async fn snapshot(")
            .nth(1)
            .expect("snapshot function present")
            .split("/// Restore a snapshot")
            .next()
            .expect("snapshot function body slice");
        let marker_pos = snapshot_body
            .find("write_warm_agent_snapshot_marker")
            .expect("warm-agent snapshot marker is written before success");
        let resume_pos = snapshot_body
            .find("resume_after_successful_snapshot")
            .expect("snapshot success path resumes the source VM");
        let ok_pos = snapshot_body
            .find("Ok(snap_ref)")
            .expect("snapshot function returns the manifest");
        assert!(
            marker_pos < resume_pos && resume_pos < ok_pos,
            "snapshot must resume the source VM after metadata writes and before returning"
        );
    }

    #[test]
    fn parses_begin_end_markers_with_zero_exit() {
        let serial = "[ 0.7] Run /init as init process\r\n---HSK-BEGIN---\r\nLinux\r\nhello\r\n---HSK-END rc=0---\r\n[ 0.8] reboot: Power down";
        let parsed = parse_serial_markers(serial).expect("markers present");
        assert_eq!(parsed.exit_code, 0);
        assert!(parsed.stdout.contains("Linux"));
        assert!(parsed.stdout.contains("hello"));
        assert!(!parsed.stdout.contains("HSK"));
    }

    #[test]
    fn parses_nonzero_exit_code() {
        let serial = "---HSK-BEGIN---\nboom\n---HSK-END rc=42---\n";
        let parsed = parse_serial_markers(serial).expect("markers present");
        assert_eq!(parsed.exit_code, 42);
        assert_eq!(parsed.stdout, "boom");
    }

    #[test]
    fn missing_markers_returns_none() {
        assert!(parse_serial_markers("no markers here at all").is_none());
        assert!(parse_serial_markers("---HSK-BEGIN---\nonly begin").is_none());
    }

    #[test]
    fn build_command_line_joins_argv() {
        let cmd = Command {
            argv: vec!["echo".to_string(), "hello world".to_string()],
            env_overlay: Default::default(),
            stdin: None,
            timeout_ms: None,
        };
        assert_eq!(build_command_line(&cmd), "echo 'hello world'");
    }

    #[test]
    fn windows_paths_translate_to_mnt() {
        assert_eq!(
            windows_to_wsl_path(Path::new(r"D:\a\b")).unwrap(),
            "/mnt/d/a/b"
        );
        assert_eq!(
            windows_to_wsl_path(Path::new("D:/foo")).unwrap(),
            "/mnt/d/foo"
        );
        assert_eq!(windows_to_wsl_path(Path::new(r"C:\")).unwrap(), "/mnt/c");
        assert_eq!(
            windows_to_wsl_path(Path::new(r"\\?\D:\canonical\worktree")).unwrap(),
            "/mnt/d/canonical/worktree"
        );
        // Already-POSIX paths pass through verbatim.
        assert_eq!(
            windows_to_wsl_path(Path::new("/home/x/y")).unwrap(),
            "/home/x/y"
        );
        // Non-drive relative paths are rejected.
        assert!(windows_to_wsl_path(Path::new("relative\\path")).is_err());
        assert!(windows_to_wsl_path(Path::new(r"\\?\UNC\server\share")).is_err());
    }

    #[test]
    fn guest_path_validation_accepts_safe_and_rejects_reserved() {
        assert_eq!(validate_guest_path(Path::new("/work")).unwrap(), "work");
        assert_eq!(
            validate_guest_path(Path::new("/work/sub")).unwrap(),
            "work/sub"
        );
        assert!(validate_guest_path(Path::new("relative")).is_err());
        assert!(validate_guest_path(Path::new("/")).is_err());
        assert!(validate_guest_path(Path::new("/proc")).is_err());
        assert!(validate_guest_path(Path::new("/sys/x")).is_err());
        assert!(validate_guest_path(Path::new("/dev")).is_err());
        assert!(validate_guest_path(Path::new("/bin")).is_err());
        assert!(validate_guest_path(Path::new("/work/../etc")).is_err());
    }

    #[test]
    fn parses_files_section_blob_between_markers() {
        let serial = "---HSK-BEGIN---\nout\n---HSK-END rc=0---\n---HSK-FILES-BEGIN---\r\nQUJD\r\n---HSK-FILES-END---\r\n";
        assert_eq!(parse_files_section(serial).unwrap(), "QUJD");
        // No files section -> None (drives the fail-closed write-back path).
        assert!(parse_files_section("---HSK-BEGIN---\nx\n---HSK-END rc=0---\n").is_none());
    }

    #[test]
    fn resource_limit_memory_bytes_rounds_up_to_cloud_hypervisor_mib() {
        let default_mib = 256;
        assert_eq!(
            memory_mib_from_limits(&ResourceLimits::default(), default_mib),
            default_mib
        );
        assert_eq!(
            memory_mib_from_limits(
                &ResourceLimits {
                    memory_bytes: Some(1),
                    ..Default::default()
                },
                default_mib,
            ),
            1,
            "a sub-MiB reservation rounds up to CH's smallest MiB unit"
        );
        assert_eq!(
            memory_mib_from_limits(
                &ResourceLimits {
                    memory_bytes: Some(257 * 1024 * 1024 - 1),
                    ..Default::default()
                },
                default_mib,
            ),
            257,
            "CH memory size must be ceil(bytes/MiB), never rounded down"
        );
    }

    #[test]
    fn boot_args_use_process_spec_memory_limit_not_global_default() {
        let adapter = CloudHypervisorAdapter::new_for_test();
        let limits = ResourceLimits {
            memory_bytes: Some(768 * 1024 * 1024),
            ..Default::default()
        };
        let args = adapter
            .boot_args(
                "Y21k",
                "",
                "/work/initramfs.cpio",
                "/work/serial.log",
                memory_mib_from_limits(&limits, adapter.config.memory_mib),
            )
            .expect("valid CH argv");
        let memory_pos = args
            .iter()
            .position(|arg| arg == "--memory")
            .expect("CH argv includes --memory");
        assert_eq!(
            args.get(memory_pos + 1).map(String::as_str),
            Some("size=768M")
        );
    }

    #[test]
    fn boot_args_include_cloud_hypervisor_balloon_when_configured() {
        let mut adapter = CloudHypervisorAdapter::new_for_test();
        adapter.config.balloon = CloudHypervisorBalloonConfig::new(128, true, false);
        let args = adapter
            .boot_args("Y21k", "", "/work/initramfs.cpio", "/work/serial.log", 512)
            .expect("balloon fits inside guest memory");
        let balloon_pos = args
            .iter()
            .position(|arg| arg == "--balloon")
            .expect("CH argv includes --balloon");
        assert_eq!(
            args.get(balloon_pos + 1).map(String::as_str),
            Some("size=128M,deflate_on_oom=on,free_page_reporting=off")
        );
    }

    #[test]
    fn balloon_larger_than_guest_memory_fails_before_spawn() {
        let mut args = Vec::new();
        let err = append_balloon_args(
            &mut args,
            256,
            &CloudHypervisorBalloonConfig::new(512, true, true),
        )
        .expect_err("invalid balloon size must fail closed");
        assert!(args.is_empty(), "no partial --balloon argv on failure");
        match err {
            SandboxAdapterError::SpawnFailed { reason, .. } => {
                assert!(reason.contains("balloon size 512M"));
                assert!(reason.contains("guest memory 256M"));
            }
            other => panic!("expected typed SpawnFailed, got {other:?}"),
        }
    }

    #[test]
    fn rate_limits_translate_to_cloud_hypervisor_token_bucket_args() {
        let limits = ResourceLimits {
            disk_read_bytes_per_sec: Some(1_000_000),
            disk_write_bytes_per_sec: Some(1_000_000),
            net_bandwidth_bytes_per_sec: Some(2_000_000),
            ..Default::default()
        };
        let args =
            cloud_hypervisor_rate_limiter_args(&limits).expect("symmetric limits are mappable");
        assert_eq!(
            args.disk.as_deref(),
            Some("bw_size=1000000,bw_one_time_burst=1000000,bw_refill_time=1000")
        );
        assert_eq!(
            args.net.as_deref(),
            Some("bw_size=2000000,bw_one_time_burst=2000000,bw_refill_time=1000")
        );
    }

    #[test]
    fn asymmetric_disk_rate_limits_fail_closed_before_argv_construction() {
        let err = cloud_hypervisor_rate_limiter_args(&ResourceLimits {
            disk_read_bytes_per_sec: Some(1_000_000),
            disk_write_bytes_per_sec: Some(2_000_000),
            ..Default::default()
        })
        .expect_err("CH disk has one shared token bucket, not directional limits");
        match err {
            SandboxAdapterError::SpawnFailed { reason, .. } => {
                assert!(reason.contains("one shared bandwidth token bucket"));
                assert!(reason.contains("asymmetric"));
            }
            other => panic!("expected typed SpawnFailed, got {other:?}"),
        }
    }

    #[test]
    fn zero_rate_limit_fails_closed_instead_of_encoding_zero_bandwidth() {
        let err = cloud_hypervisor_rate_limiter_args(&ResourceLimits {
            net_bandwidth_bytes_per_sec: Some(0),
            ..Default::default()
        })
        .expect_err("zero is ambiguous and must not become a CH token bucket");
        match err {
            SandboxAdapterError::SpawnFailed { reason, .. } => {
                assert!(reason.contains("network bandwidth limit"));
                assert!(reason.contains("greater than zero"));
            }
            other => panic!("expected typed SpawnFailed, got {other:?}"),
        }
    }

    #[test]
    fn disk_and_net_rate_limits_fail_closed_until_direct_initramfs_has_devices() {
        let limits = ResourceLimits {
            disk_read_bytes_per_sec: Some(1_000_000),
            disk_write_bytes_per_sec: Some(1_000_000),
            net_bandwidth_bytes_per_sec: Some(1_000_000),
            ..Default::default()
        };
        let err = validate_supported_resource_limits(&limits)
            .expect_err("mappable CH rate limits still need attachable devices");
        match err {
            SandboxAdapterError::SpawnFailed { reason, .. } => {
                assert!(reason.contains("bw_size/bw_refill_time"));
                assert!(reason.contains("no virtio-block or virtio-net device"));
                assert!(reason.contains("per-device rate limits"));
            }
            other => panic!("expected typed SpawnFailed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn warm_agent_transport_rejects_cold_persistent_command_handle() {
        let (dir, agent) = static_warm_agent_fixture("cold-transport");
        let mut adapter = CloudHypervisorAdapter::new_for_test();
        adapter.config = adapter
            .config
            .clone()
            .with_warm_agent_host_path(&agent)
            .with_warm_agent_package_validator(test_warm_agent_package_validator);
        let handle = ProcessHandle::new(
            AdapterId::new(CLOUD_HYPERVISOR_ADAPTER_ID),
            None,
            "hsk-ch-persistent-cold-command-handle",
        );
        let mut state = HandleState::default();
        state.persistent = Some(PersistentVm {
            api_socket: "/work/persistent-test/api.sock".to_string(),
            agent_socket: "/work/persistent-test/agent.sock".to_string(),
            serial_log: "/work/persistent-test/serial.log".to_string(),
            vm_root: "/work/persistent-test".to_string(),
            warm_agent_guest_path: None,
        });
        adapter.handles.lock().unwrap().insert(handle.id, state);

        let err = match adapter.warm_agent_transport(&handle).await {
            Ok(_) => panic!("cold command-channel handle must not expose warm transport"),
            Err(error) => error,
        };
        assert!(
            format!("{err}").contains("booted or restored with hsk.warm_agent"),
            "{err}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn warm_agent_transport_accepts_warm_boot_provenance() {
        let (dir, agent) = static_warm_agent_fixture("warm-transport");
        let mut adapter = CloudHypervisorAdapter::new_for_test();
        adapter.config = adapter
            .config
            .clone()
            .with_warm_agent_host_path(&agent)
            .with_warm_agent_package_validator(test_warm_agent_package_validator);
        let handle = ProcessHandle::new(
            AdapterId::new(CLOUD_HYPERVISOR_ADAPTER_ID),
            None,
            "hsk-ch-persistent-warm-command-handle",
        );
        let mut state = HandleState::default();
        state.persistent = Some(PersistentVm {
            api_socket: "/work/persistent-test/api.sock".to_string(),
            agent_socket: "/work/persistent-test/agent.sock".to_string(),
            serial_log: "/work/persistent-test/serial.log".to_string(),
            vm_root: "/work/persistent-test".to_string(),
            warm_agent_guest_path: Some("/warm-agent/hsk-warm-agent".to_string()),
        });
        adapter.handles.lock().unwrap().insert(handle.id, state);

        adapter
            .warm_agent_transport(&handle)
            .await
            .expect("warm-provenance handle exposes warm transport");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn warm_agent_transport_accepts_restored_warm_snapshot_without_current_package_env() {
        let adapter = CloudHypervisorAdapter::new_for_test();
        let handle = ProcessHandle::new(
            AdapterId::new(CLOUD_HYPERVISOR_ADAPTER_ID),
            None,
            "hsk-ch-restored-warm-no-env",
        );
        let mut state = HandleState::default();
        state.restored_from = Some("/work/snap-warm".to_string());
        state.persistent = Some(PersistentVm {
            api_socket: "/work/restored/ch.sock".to_string(),
            agent_socket: "/work/restored/agent.sock".to_string(),
            serial_log: "/work/restored/serial.log".to_string(),
            vm_root: "/work/restored".to_string(),
            warm_agent_guest_path: Some("/warm-agent/hsk-warm-agent".to_string()),
        });
        adapter.handles.lock().unwrap().insert(handle.id, state);

        adapter
            .warm_agent_transport(&handle)
            .await
            .expect("restored warm snapshot carries its own guest warm-agent provenance");
    }

    #[tokio::test]
    async fn warm_agent_transport_rejects_fresh_warm_handle_without_current_package_proof() {
        let adapter = CloudHypervisorAdapter::new_for_test();
        let handle = ProcessHandle::new(
            AdapterId::new(CLOUD_HYPERVISOR_ADAPTER_ID),
            None,
            "hsk-ch-fresh-warm-no-env",
        );
        let mut state = HandleState::default();
        state.persistent = Some(PersistentVm {
            api_socket: "/work/fresh/ch.sock".to_string(),
            agent_socket: "/work/fresh/agent.sock".to_string(),
            serial_log: "/work/fresh/serial.log".to_string(),
            vm_root: "/work/fresh".to_string(),
            warm_agent_guest_path: Some("/warm-agent/hsk-warm-agent".to_string()),
        });
        adapter.handles.lock().unwrap().insert(handle.id, state);

        let err = match adapter.warm_agent_transport(&handle).await {
            Ok(_) => panic!("fresh warm handle still requires current package proof"),
            Err(error) => error,
        };
        match err {
            SandboxAdapterError::SpawnFailed { reason, .. } => {
                assert!(reason.contains("warm-agent transport unavailable"));
                assert!(reason.contains("warm_agent_supported=false"));
            }
            other => panic!("expected typed SpawnFailed, got {other:?}"),
        }
    }

    /// Live Cloud Hypervisor warm-agent serial bridge proof. This intentionally
    /// uses a fake BusyBox-compatible guest agent, not a model-serving llama
    /// daemon, so it proves the real host<->guest JSONL stream and provenance
    /// gates without claiming MT-207 completion. Run on an operator desktop with:
    ///
    /// ```text
    /// HANDSHAKE_CH_LIVE=1 cargo test -p handshake_core \
    ///   live_ch_warm_agent_serial_jsonl_streams_fake_guest_agent -- --ignored --nocapture
    /// ```
    #[tokio::test]
    #[ignore = "requires operator KVM/WSL/Cloud-Hypervisor desktop; uses fake agent, not model-serving MT-207 completion"]
    async fn live_ch_warm_agent_serial_jsonl_streams_fake_guest_agent() {
        if std::env::var("HANDSHAKE_CH_LIVE").ok().as_deref() != Some("1") {
            eprintln!("HANDSHAKE_CH_LIVE!=1; skipping live CH warm-agent serial proof");
            return;
        }
        use futures::StreamExt;

        let mut config = CloudHypervisorConfig::default();
        let warm_root = format!(
            "{}/live-warm-agent-{}",
            config.work_dir(),
            Uuid::now_v7().simple()
        );
        let warm_agent = format!("{warm_root}/hsk-warm-agent");
        let prep = run_wsl_sh(
            &config,
            &format!(
                "set -e; rm -rf {root}; mkdir -p {root}; cat > {agent} <<'HSKWARMAGENT'\n{body}\nHSKWARMAGENT\nchmod +x {agent}; echo HSK_LIVE_WARM_AGENT_READY",
                root = sh_quote_wsl(&warm_root),
                agent = sh_quote_wsl(&warm_agent),
                body = FAKE_LIVE_WARM_AGENT_SH,
            ),
            PROBE_TIMEOUT_MS,
        )
        .await
        .expect("create fake WSL warm agent");
        assert!(
            prep.exit_code == 0
                && String::from_utf8_lossy(&prep.stdout).contains("HSK_LIVE_WARM_AGENT_READY"),
            "fake warm-agent setup failed: {}",
            prep.stderr_text()
        );
        let (capability_dir, capability_agent) = static_warm_agent_fixture("live-capability");
        // This live proof intentionally binds a BusyBox shell agent below to
        // test the serial bridge. The adapter capability gate is about whether
        // a packaged static guest artifact is configured, so keep that proof as
        // a separate host-side fixture instead of weakening production status.
        config = config
            .with_warm_agent_host_path(&capability_agent)
            .with_warm_agent_package_validator(test_warm_agent_package_validator);
        let adapter = CloudHypervisorAdapter::try_new(config.clone())
            .await
            .expect("real CloudHypervisorAdapter available on this desktop");

        let mut metadata = BTreeMap::new();
        metadata.insert(
            SANDBOX_MODE_METADATA_KEY.to_string(),
            SANDBOX_MODE_PERSISTENT.to_string(),
        );
        metadata.insert(
            CLOUD_HYPERVISOR_WARM_AGENT_GUEST_PATH_METADATA_KEY.to_string(),
            "/warm-agent/hsk-warm-agent".to_string(),
        );
        let spec = ProcessSpec {
            id: AdapterId::new("live-warm-agent-serial-proof"),
            image_or_root: ImageRef::new("llama_cpp"),
            cmd: Vec::new(),
            env: BTreeMap::new(),
            cwd: None,
            binds: vec![BindSpec {
                host_path: PathBuf::from(&warm_root),
                guest_path: PathBuf::from("/warm-agent"),
                mode: BindMode::ReadOnly,
            }],
            net_policy: NetPolicy::DenyAll,
            resource_limits: ResourceLimits::default(),
            idle_timeout_ms: Some(60_000),
            required_capabilities: Default::default(),
            trust_class: TrustClass::UntrustedAgent,
            metadata,
        };

        let handle = adapter.spawn(spec).await.expect("spawn live warm VM");
        let result: Result<(), String> = async {
            let transport = adapter
                .warm_agent_transport(&handle)
                .await
                .map_err(|error| format!("live warm transport: {error}"))?;
            let ready = transport
                .load_model(WarmAgentHostFrame::Load {
                    request_id: "live-load".to_string(),
                    model_guest_path: "/models/model.gguf".to_string(),
                    model_artifact_sha256: "sha-live".to_string(),
                })
                .await
                .map_err(|error| format!("fake live warm load: {error}"))?;
            match ready {
                WarmAgentGuestFrame::Ready {
                    loaded_model_sha256,
                    loaded_model_guest_path,
                    ..
                } => {
                    if loaded_model_sha256.as_deref() != Some("sha-live") {
                        return Err(format!(
                            "ready frame model hash mismatch: {loaded_model_sha256:?}"
                        ));
                    }
                    if loaded_model_guest_path.as_deref() != Some("/models/model.gguf") {
                        return Err(format!(
                            "ready frame model path mismatch: {loaded_model_guest_path:?}"
                        ));
                    }
                }
                other => return Err(format!("expected ready frame, got {other:?}")),
            }

            let mut stream = transport.generate(WarmAgentGenerateRequest {
                request_id: "live-generate".to_string(),
                model_id: "model-live".to_string(),
                model_guest_path: "/models/model.gguf".to_string(),
                model_artifact_sha256: "sha-live".to_string(),
                prompt: "hello".to_string(),
                max_tokens: 4,
            });
            let mut text = String::new();
            let mut saw_complete = false;
            while let Some(frame) = stream.next().await {
                match frame.map_err(|error| format!("fake live warm frame: {error}"))? {
                    WarmAgentGuestFrame::Token { text: chunk, .. } => text.push_str(&chunk),
                    WarmAgentGuestFrame::Complete { finish_reason, .. } => {
                        if finish_reason != "stop" {
                            return Err(format!(
                                "fake live warm stream finished with {finish_reason}"
                            ));
                        }
                        saw_complete = true;
                        break;
                    }
                    other => return Err(format!("unexpected fake live warm frame: {other:?}")),
                }
            }
            if text != "live stream" {
                return Err(format!("fake live warm stream text mismatch: {text:?}"));
            }
            if !saw_complete {
                return Err("fake live warm stream must terminate".to_string());
            }
            Ok(())
        }
        .await;

        let mut failures = Vec::new();
        if let Err(error) = result {
            failures.push(error);
        }
        if let Err(error) = adapter.kill(&handle, Signal::Kill).await {
            failures.push(format!("kill live warm VM: {error}"));
        }
        let _ = std::fs::remove_dir_all(capability_dir);
        match run_wsl_sh(
            &config,
            &format!("rm -rf {}", sh_quote_wsl(&warm_root)),
            PROBE_TIMEOUT_MS,
        )
        .await
        {
            Ok(output) if output.exit_code == 0 => {}
            Ok(output) => failures.push(format!(
                "cleanup fake warm-agent root failed (exit {}): {}",
                output.exit_code,
                output.stderr_text()
            )),
            Err(error) => failures.push(format!("cleanup fake warm-agent root: {error}")),
        }
        assert!(
            failures.is_empty(),
            "live warm-agent serial proof failed:\n{}",
            failures.join("\n")
        );
    }

    #[tokio::test]
    async fn oversized_persistent_exec_frame_does_not_kill_healthy_vm() {
        let adapter = CloudHypervisorAdapter::new_for_test();
        let handle = ProcessHandle::new(
            AdapterId::new(CLOUD_HYPERVISOR_ADAPTER_ID),
            None,
            "persistent-local-frame-limit".to_string(),
        );
        let mut state = HandleState::default();
        state.persistent = Some(PersistentVm {
            api_socket: "/work/persistent-test/api.sock".to_string(),
            agent_socket: "/work/persistent-test/agent.sock".to_string(),
            serial_log: "/work/persistent-test/serial.log".to_string(),
            vm_root: "/work/persistent-test".to_string(),
            warm_agent_guest_path: None,
        });
        adapter.handles.lock().unwrap().insert(handle.id, state);

        let err = adapter
            .exec(
                &handle,
                Command {
                    argv: vec!["cat".to_string()],
                    env_overlay: BTreeMap::new(),
                    stdin: Some(Bytes::from(vec![
                        b'x';
                        SERIAL_AGENT_BRIDGE_MAX_ARG_FRAME_BYTES + 1
                    ])),
                    timeout_ms: Some(1_000),
                },
            )
            .await
            .expect_err("oversized local bridge frame must fail before touching the VM");
        match err {
            SandboxAdapterError::SpawnFailed { reason, .. } => {
                assert!(reason.contains("argv bridge limit"));
            }
            other => panic!("expected typed SpawnFailed, got {other:?}"),
        }
        match adapter
            .status(&handle)
            .await
            .expect("status after local failure")
        {
            ProcessStatus::Running => {}
            other => panic!("local frame validation failure must not kill the VM, got {other:?}"),
        }
    }

    #[test]
    fn default_config_uses_proven_values_when_env_unset() {
        // Note: this asserts the compiled-in defaults, not env overrides.
        let config = CloudHypervisorConfig {
            distro: DEFAULT_DISTRO.to_string(),
            wsl_exe: PathBuf::from("wsl.exe"),
            ch_bin: default_ch_bin(),
            ch_remote_bin: default_ch_remote_bin(),
            kernel: default_kernel(),
            initramfs: default_initramfs(),
            busybox: DEFAULT_BUSYBOX.to_string(),
            work_dir: default_work_dir(),
            memory_mib: DEFAULT_MEMORY_MIB,
            committed_memory_budget_mib: None,
            committed_memory_budget_config_error: None,
            vcpus: DEFAULT_VCPUS,
            command_timeout_ms: DEFAULT_COMMAND_TIMEOUT_MS,
            probe_timeout_ms: DEFAULT_PROBE_TIMEOUT_MS,
            balloon: CloudHypervisorBalloonConfig::disabled(),
            warm_agent_host_path: None,
            warm_agent_package_validator: None,
        };
        assert_eq!(config.memory_mib(), 256);
        assert_eq!(config.vcpus(), 1);
        assert_eq!(config.command_timeout_ms(), 60_000);
        assert_eq!(config.probe_timeout_ms(), 15_000);
        assert_eq!(config.boot_timeout_ms(), 60_000);
        assert_eq!(config.balloon().size_mib(), None);
    }

    #[tokio::test]
    async fn orphan_discovery_probe_failure_is_an_error_not_an_empty_success() {
        let mut adapter = CloudHypervisorAdapter::new_for_test();
        adapter.config.wsl_exe = std::env::temp_dir().join(format!(
            "hsk-missing-wsl-{}-{}.exe",
            std::process::id(),
            Uuid::now_v7().simple()
        ));
        let error = adapter
            .discover_orphan_vm_dirs()
            .await
            .expect_err("a WSL launch failure must fail orphan discovery closed");
        match error {
            SandboxAdapterError::AdapterUnavailable { reason, .. } => {
                assert!(reason.contains("failed to spawn"));
            }
            other => panic!("expected typed AdapterUnavailable, got {other:?}"),
        }
    }

    /// The programs that name `text` in their arguments, as `<pid> <program>`, searched without
    /// the scripts of the adapter. Looks again up to `tries` times until one of them is Cloud
    /// Hypervisor. `text` reaches `grep` through its input and stands in two pieces in the
    /// script, so the search does not find itself. It signals nothing.
    async fn live_programs_naming(
        config: &CloudHypervisorConfig,
        text: &str,
        tries: u32,
    ) -> Result<Vec<String>, String> {
        let (head, tail) = text.split_at(text.len() / 2);
        let script = format!(
            "t={}{}; b={}; n={tries}; \
             while :; do \
               found=''; vm=''; \
               for f in $(printf '%s\\n' \"$t\" | grep -alF -f - /proc/[0-9]*/cmdline 2>/dev/null); do \
                 a=$(tr '\\n\\000' ' \\n' 2>/dev/null <\"$f\" | head -n 1); [ -n \"$a\" ] || continue; \
                 p=${{f#/proc/}}; found=\"$found${{p%/cmdline}} $a\\n\"; \
                 if [ \"$a\" = \"$b\" ]; then vm=1; fi; \
               done; \
               n=$((n-1)); if [ -n \"$vm\" ] || [ \"$n\" -le 0 ]; then break; fi; \
               sleep 0.05; \
             done; \
             printf '%bEND\\n' \"$found\"",
            sh_quote_wsl(head),
            sh_quote_wsl(tail),
            sh_quote_wsl(config.ch_bin()),
        );
        let output = run_wsl_sh(config, &script, 60_000)
            .await
            .map_err(|error| error.to_string())?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut lines: Vec<String> = stdout.lines().map(str::to_string).collect();
        if output.exit_code != 0 || lines.pop().as_deref() != Some("END") {
            return Err(format!("the search did not end: {output:?}"));
        }
        Ok(lines)
    }

    fn names_a_hypervisor(
        config: &CloudHypervisorConfig,
        found: &Result<Vec<String>, String>,
    ) -> bool {
        let program = format!(" {}", config.ch_bin());
        matches!(found, Ok(lines) if lines.iter().any(|line| line.ends_with(&program)))
    }

    /// Real VMs in one new folder below `/tmp`: a kill ends the VM of a running exec, and the
    /// reclaim of a planned start ends the VM whose start lost its caller. Both leave the VM and
    /// the snapshot of somebody else alone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires WSL, KVM and Cloud Hypervisor; run with HANDSHAKE_CH_LIVE=1 -- --ignored"]
    async fn live_a_killed_exec_and_a_cut_off_start_leave_no_vm() {
        assert_eq!(
            std::env::var("HANDSHAKE_CH_LIVE").as_deref(),
            Ok("1"),
            "set HANDSHAKE_CH_LIVE=1 to start real VMs"
        );
        let work_dir = format!("/tmp/hsk-live-vm-{}", Uuid::now_v7().simple());
        let adapter = CloudHypervisorAdapter::try_new(
            CloudHypervisorConfig::default().with_work_dir(work_dir.clone()),
        )
        .await
        .unwrap_or_else(|error| panic!("this test needs KVM and Cloud Hypervisor: {error}"));
        let config = adapter.config.clone();
        let spec = |mode: Option<&str>| ProcessSpec {
            id: AdapterId::new("ch-live-end"),
            image_or_root: ImageRef::new("initramfs"),
            cmd: vec!["true".to_string()],
            env: BTreeMap::new(),
            cwd: None,
            binds: vec![],
            net_policy: NetPolicy::DenyAll,
            resource_limits: ResourceLimits::default(),
            idle_timeout_ms: None,
            required_capabilities: Default::default(),
            trust_class: TrustClass::UntrustedAgent,
            metadata: mode
                .map(|mode| (SANDBOX_MODE_METADATA_KEY.to_string(), mode.to_string()))
                .into_iter()
                .collect(),
        };
        let command = |argv: [&str; 2]| Command {
            argv: argv.map(str::to_string).to_vec(),
            env_overlay: BTreeMap::new(),
            stdin: None,
            timeout_ms: Some(60_000),
        };
        let other = adapter
            .spawn(spec(Some(SANDBOX_MODE_PERSISTENT)))
            .await
            .expect("start the other VM");

        // From here on nothing panics before every VM got its kill.
        let mut failures = Vec::new();
        let snapshot = adapter.snapshot(&other).await;
        if let Err(error) = &snapshot {
            failures.push(format!("snapshot of the other VM: {error}"));
        }

        match adapter.spawn(spec(None)).await {
            Ok(one_shot) => {
                let exec_roots = format!("{work_dir}/exec-");
                let (answer, (seen, killed)) =
                    tokio::join!(adapter.exec(&one_shot, command(["sleep", "50"])), async {
                        let seen = live_programs_naming(&config, &exec_roots, 300).await;
                        (seen, adapter.kill(&one_shot, Signal::Kill).await)
                    });
                if !names_a_hypervisor(&config, &seen) {
                    failures.push(format!("the VM of the exec never ran: {seen:?}"));
                }
                if let Err(error) = killed {
                    failures.push(format!("kill of the exec: {error}"));
                }
                if !matches!(&answer, Err(error) if error.to_string() == exec_killed().to_string())
                {
                    failures.push(format!("the killed exec reported {answer:?}"));
                }
                let left = live_programs_naming(&config, &exec_roots, 1).await;
                if !matches!(&left, Ok(lines) if lines.is_empty()) {
                    failures.push(format!("left of the killed exec: {left:?}"));
                }
            }
            Err(error) => failures.push(format!("one-shot handle: {error}")),
        }

        let planned = adapter.plan_start(None).expect("planned start").handle;
        let planned_root = adapter.detached_vm_root(&planned).expect("exact root");
        let in_planned_root = format!("{planned_root}/");
        // The caller of the start goes away as soon as its VM runs.
        tokio::select! {
            started = adapter.spawn_planned(spec(Some(SANDBOX_MODE_PERSISTENT)), Some(&planned)) => {
                failures.push(format!("the start ended before it could be cut off: {started:?}"));
            }
            seen = live_programs_naming(&config, &in_planned_root, 300) => {
                if !names_a_hypervisor(&config, &seen) {
                    failures.push(format!("the VM of the planned start never ran: {seen:?}"));
                }
            }
        }
        // The second check finds nothing any more.
        for round in 1..=2 {
            if let Err(error) = adapter.reclaim_planned(&planned).await {
                failures.push(format!("reclaim {round} of the planned start: {error}"));
            }
        }
        let left = live_programs_naming(&config, &in_planned_root, 1).await;
        if !matches!(&left, Ok(lines) if lines.is_empty()) {
            failures.push(format!("left of the planned start: {left:?}"));
        }

        // The other VM still answers, and only it and its snapshot are in the folder.
        let other_root = adapter.detached_vm_root(&other).expect("exact root");
        let in_other_root = format!("{other_root}/");
        let seen = live_programs_naming(&config, &in_other_root, 1).await;
        if !names_a_hypervisor(&config, &seen) {
            failures.push(format!("the other VM is gone: {seen:?}"));
        }
        let answer = adapter.exec(&other, command(["echo", "alive"])).await;
        if !matches!(&answer, Ok(out) if out.exit_code == 0 && out.stdout.starts_with(b"alive")) {
            failures.push(format!("the other VM does not answer: {answer:?}"));
        }
        let list = format!("ls -A {}", sh_quote_wsl(&work_dir));
        let folders = run_wsl_sh(&config, &list, PROBE_TIMEOUT_MS).await;
        let mut expected: Vec<&str> = snapshot
            .iter()
            .map(|snapshot| snapshot.snapshot_dir.as_str())
            .chain([other_root.as_str()])
            .filter_map(|path| path.rsplit('/').next())
            .collect();
        expected.sort_unstable();
        let found = folders
            .as_ref()
            .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
            .unwrap_or_default();
        let mut names: Vec<&str> = found.lines().collect();
        names.sort_unstable();
        if names != expected {
            failures.push(format!(
                "folders {names:?} instead of {expected:?}: {folders:?}"
            ));
        }

        if let Err(error) = adapter.kill(&other, Signal::Kill).await {
            failures.push(format!("kill of the other VM: {error}"));
        }
        // Only an empty search allows the folder to be removed.
        let left = live_programs_naming(&config, &format!("{work_dir}/"), 1).await;
        if !matches!(&left, Ok(lines) if lines.is_empty()) {
            failures.push(format!(
                "a program still uses {work_dir}, it is kept: {left:?}"
            ));
        } else if !remove_wsl_path(&config, &work_dir).await {
            failures.push(format!("{work_dir} is left in WSL"));
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }
}
