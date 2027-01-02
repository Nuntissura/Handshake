# handshake_shell

The shell crate of MT-214 AC214-12: composition of the kernel-owned shell's crates and the toolkit-free host ports, with
no widget, pane or domain logic of its own. Windows x64 first; on other systems only the watches compile.

It holds the shell program of MT-214 S5 (below) and MT-215 slice 2, `ShellHeartbeat`: the UI heartbeat port (`../../handshake_host_ports/ui_heartbeat`)
bound to the window crate's wake lanes and the surface crate's present watches, one per loop. A frozen UI thread
reaches the diagnostics ring as a stale heartbeat; a stalled present as a typed stall event beside a heartbeat that
stays fresh (AC215-6). The internal diagnostics and the standalone Palmistry watcher read that ring. The manual is the
crate and module documentation (`src/lib.rs`, `src/heartbeat.rs`): how a host uses it, what a beat proves, what the
beat path waits for, failure modes.

## Files

| Path | Holds |
| --- | --- |
| `src/heartbeat.rs` | `ShellHeartbeat`: the port on one wake lane, the lane as the port's loop, one per loop |
| `src/watches.rs` | the present watches the heartbeat reads, bounded (`MAX_WATCHED_WINDOWS`) |

## Not proven

Real monitors, occlusion, throttling, sleep and resume, and Palmistry attached to the real process need the x64 PC
(MT-215 HP215-RUNTIME, MT-213 S9).

## The shell program (MT-214 S5)

`src/program.rs` composes the five crates into one process: the window crate's loop, the surface crate's presenter on the
central GPU owner, the input tracker, the accessibility hub and the heartbeat. It draws nothing of its own and holds no
widget, pane or layout. Binary: `handshake_shell` (`src/main.rs`; a working name,
no canonical product name is verified). Its checks: `node tests/run.mjs handshake_shell` at the root of the repository.

| Rule | Where |
| --- | --- |
| The device opens only under `device.gpu.shell` and the kernel issuer; without them a typed refusal, exit code 7, nothing opened | `src/authority.rs` (`run_product`), `src/main.rs` |
| No other authority exists in this crate. The checks compile these sources with their own `authority` module, which wraps the same issuer | `tests/handshake_shell/src/lib.rs` |
| Missing or rejected device: typed end `device_unavailable` (4) with the owner's key | `src/program.rs` (`run_program`) |
| A window stays hidden until the presenter says that it can draw (`ShellApp::on_ready`): the first swapchain of a device is made away from the loop, and a window opened while a lost device is replaced waits for the new one. A refused root ends with `no_window` (5). A refused detached window closes alone and increments `plan_refused`. A slot with a retryable configuration error can still present | `ProgramApp::on_ready` |
| While a lost device is replaced, input is kept in order and carried out after the first new frame; after half a second the title and the accessible name say "Handshake, graphics are restarting" | `src/restarting.rs` |
| A caller that draws sets `ProgramConfig::content` (`ContentInstaller`). The program calls it once for each window with a presenter slot, before the first show, and the caller installs its provider there with `Shell::set_content`. A refused installation ends with `no_window` (5) and that window is never shown. Without it every window is the cleared frame; the product binary sets none | `ProgramApp::created` |
| Shutdown drains (the heartbeat beats through it), settles claims, and only a settled one of a run with no typed failure is marked in the ring and acknowledged by the watcher | `ProgramApp::ended`, `src/outcome.rs` (`shutdown_settled`, `may_acknowledge`, `conclude`) |
| Crash behaviour untouched: no panic hook, exception filter or process exit in this crate | `tests/handshake_shell/` |

Exit codes: 0 clean, 2 usage, 3 unsupported, 4 device unavailable, 5 no window, 6 loop failed, 7 no device authority, 8
shutdown unsettled, 9 watcher not acknowledged, 10 heartbeat refused (`ExitKind`).

Graphics memory: before the limit of the installation can be read, all running shells of one
program folder together have 1 GiB, which is four windows (`src/quota.rs`, MT-278). A fifth window is
refused. The limit of the installation (`src/backend/handshake_gpu_quota`) is not connected yet.

## The Palmistry session (MT-214 S7, AC214-11)

`src/palmistry.rs` is the shell's side of the watcher; the launcher is `palmistry_launch` (MT-215). The product binary
(after the gate, receipt first) calls `palmistry::start`: session id, lease (`HANDSHAKE_HOST_SCOPE_ID` from the
environment), the one version 2 ring (`--diag-ring PATH`, else the launcher's default path for the session), the watcher's
exe (`HANDSHAKE_PALMISTRY_EXE` or a sibling `palmistry.exe`), the one signed launch, and the `PalmistryHandshake` marker.
It prints one `HSK_SHELL_PALMISTRY state=... reason=... session=...` line, then runs the program with the ring and the
watcher, and drops the lease only after the program has returned. A refused start (exit 7) runs none of this. Any failure
of the session is a degrade (reasons `no_host_scope`, `no_lease`, `no_ring`, `exe_not_found`, `spawn_failed`, or state
`handshake_unconfirmed` for a running watcher whose signed handshake was not confirmed): the program runs without a
confirmed watcher, which is supplementary. `--diag-ring` now also names the ring a launched watcher reads.

| What | Behaviour |
| --- | --- |
| Clean, settled close | the ring's `Shutdown` marker, then the watcher is told (signed) and reaped; exit 0 when it acknowledged or none was connected (an unconfirmed watcher is reported not connected), 9 when a confirmed watcher did not acknowledge |
| Endings that skip the acknowledgement: no device (exit 4), a refused window (exit 5), a failed loop (exit 6), a refused heartbeat (exit 10), an unsettled close (exit 8), a panic | the watcher is left untold and records the parent's end as unexpected (Operator decision WP012-MT214-S7-NO-GPU-STOP-20261128: a crash record) |
| Held window after the final owner poll | the loop leaves it hidden and skips `LoopEnding`. The program reports `shutdown_unsettled` (8), `windows_left` and `finish_refused`. The shell drains final GPU diagnostics to the recorder and any configured ring without a clean marker or watcher acknowledgement |
| Before any window | `palmistry::start` runs before the device opens and before any window exists, on the thread that starts the program, and its signed launch waits for the watcher's handshake, bounded by the launcher's overall deadline of about 9 s (`palmistry_launch`, `HANDSHAKE_OVERALL_DEADLINE`); a slow or unresponsive watcher delays the first window by up to about 9 s, then the start degrades: the watcher that did not confirm is kept, reaped when the program ends and reported not connected (`NotConnected`), and the program runs without a confirmed watcher |
| Before the loop starts (device open, window creation) | not watched before the first heartbeat: Palmistry reads a process with no heartbeat yet as healthy, so a hang there is not detected |
| Crash | no panic hook, exception filter or crash client in this crate; the OS's handler stays; the watcher records the end without a Shutdown |
| `ManuallyDrop` | an adapter dropped without a question never lets the launcher's handle send a clean Shutdown |

The shell records GPU owner events 1–37 in `internal_diagnostics`. In the V2 ring, look for `counter_a` with high
32 bits `0x47505500`. Bits 16–31 identify the row and bits 0–15 identify the module (zero without a subject).
Row 2 is `VulkanDeviceLost` (code 13), with the generation in `counter_b`. Other rows use code 65535.
Rows 4, 8, 10, 11, 21, 23, 25, 31, 32, 34 and 35 stay in the recorder to conserve ring history.

The loop drains up to 128 queued events per notice and once before any `Shutdown` marker. If the queue fills, the loop
saves the newest device-loss generation that could not fit. Row 0 counts discarded observations, including unrepresentable
module numbers. Treat a nonzero count as a gap when correlating the recorder with the watcher's last 64 events.
After successful presentations, at most once a second, changes in `counter_b` report charged bytes (240), combined
client and owner staging bytes (241), and the sum of driver heap usage estimates (242). Missing, stale or incomplete
estimates produce no row. These three measures overlap and must be read separately.

Root window (WP012-SHELL-ROOT-WINDOW-20261127, "Operator window, closes app"): the product binary opens its root with
`ProgramConfig::operator_root`: `WindowClass::Operator`, activated once with the launch authority (`Authority::Launch`)
when first shown, and closing it ends the process. Detached panes and Settings stay quiet. `ProgramConfig::new`
gives a quiet root, which the checks use. The launch
activation itself needs a real desktop. A start without a confirmed watcher shows `watcher=not_connected` in the end line.
