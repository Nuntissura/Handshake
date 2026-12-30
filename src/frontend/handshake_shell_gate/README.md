# Shell gate

MT-213 S1 writes a baseline receipt for the standalone Vulkan shell feasibility gate. It runs headlessly. Each of the eleven acceptance checks remains `NOT_RUN`.

Build the command from the product checkout with the assigned `CARGO_TARGET_DIR` under `HANDSHAKE_ARTIFACTS_ROOT` and the governed build slot.

```powershell
cargo +1.97.1-x86_64-pc-windows-msvc build --locked --offline --manifest-path src/frontend/handshake_shell_gate/Cargo.toml --bin shell-gate -j 1
```

Run `shell-gate --receipt <path>` with the built executable. Replace `<path>` with a new JSON file in an existing, owned artifact directory.

```powershell
$receipt = Join-Path $env:HANDSHAKE_ARTIFACTS_ROOT 'WP-KERNEL-012/MT-213/<owner>/shell-gate-receipt.json'
& "$env:CARGO_TARGET_DIR/debug/shell-gate.exe" --receipt $receipt
```

The receipt contains the following fields.

- `schema_version` is `1`.
- `machine` records the OS, executable build architecture, native host architecture and raw process and native machine codes. The native fields come from `IsWow64Process2` on Windows. A `null` field means the value is unavailable. A zero process machine code is the API's non-WOW value.
- `package_revisions` records the built package name and version and the exact `Cargo.lock` text embedded at build time.
- `checks` lists `AC213-1` through `AC213-11`. Each entry has an `id` and `status`.

Exit `0` means the receipt was written and synced. Exit `2` means the arguments were invalid. Exit `1` means receipt creation or writing failed. The gate opens the output exclusively and refuses an existing file. For a write failure, check the output directory and disk, then retry with a new path. Read the receipt after exit `0`.

## Inspect the locked dependency closure

In a governed run, capture stdout from this exact normal-dependency query on the candidate. Record the exit code, target, and candidate manifest and lock digests with the capture. After a successful query, set `HSK_SHELL_GATE_CLOSURE` to the captured UTF-8 text file for the `dependency_closure` test target.

```powershell
cargo +1.97.1-x86_64-pc-windows-msvc tree --locked --offline -e normal --target x86_64-pc-windows-msvc --manifest-path src/frontend/handshake_shell_gate/Cargo.toml --prefix depth --format ':{p}' --no-dedupe
```

The seven direct packages are locked `ash` and `serde_json`, the renderer, window and surface paths, and the two public Kumihimo dependencies, `kumihimo-ui` and `kumihimo-vulkan`. The surface uses the same window and renderer. Each renderer path must reach the dependency-free `hsk-studio-render-gpu-port` at Studio release `1f697d29`. The renderer owns the device, queue, allocations and retirement.

The Windows dev-dependencies and the `accesskit_windows` patch serve `tests/joint_program_painter.rs` only. They bring the shell crate and its ports into the lock and into test builds. The normal query above does not list them, and its seven direct packages stay as they are.

Kumihimo release `2b2648da` provides UI 0.3.0, Vulkan 0.4.0 and GUI 0.1.0. Vulkan depends on GUI and UI, and GUI uses that same UI. Default features are disabled so the gate records borrowed commands without the asset's device owner or presenter. The gate's `fault-seam` feature forwards controlled loss injection to the surface and renderer only when explicitly selected for testing. All other packages come from the locked registry. The toolkit ban applies at every depth.

A fresh build environment needs Git credential access to the private Handforge software-assets repository to cache the two revisions. Cargo uses the Git CLI via the product's `.cargo/config.toml`. Keep credentials out of manifests, locks and logs. If a revision is unavailable offline, stop and verify the Portal source and approved cache preparation before running the locked query.

## Prove the offscreen owner lifecycle

Build the `gpu_owner` test with the governed build slot and the assigned evaluation target. Use the `executable` emitted for that test target by Cargo.

```powershell
cargo +1.97.1-x86_64-pc-windows-msvc test --locked --offline --manifest-path src/frontend/handshake_shell_gate/Cargo.toml --test gpu_owner --no-run --message-format=json -j 1
```

Use the private-desktop evaluation harness. Require Kernel-Power event 507 to be newer than 506 and `vulkaninfo --summary` to succeed within 15 seconds before running this exact test.

```powershell
& $testExecutable --ignored --exact owner_admits_and_settles_one_offscreen_claim --nocapture --test-threads=1
```

The test opens the Vulkan owner without a window and admits one render claim. A second owner must return `OwnerAlreadyOpen`. The claim settles with `NoEffect` and releases its one-byte reservation. The owner closes with `Destroyed`. Retain the `S2_GPU_OWNER` JSON line, the single passing test result, and the private-desktop audit from the same run. This run supplies the offscreen lifecycle proof for S2.

## Prove the quiet swapchain lifecycle

Build the `quiet_window_swapchain` integration target under the governed slot and assigned evaluation target. Use Cargo's exact emitted executable.

```powershell
cargo +1.97.1-x86_64-pc-windows-msvc test --locked --offline --manifest-path src/frontend/handshake_shell_gate/Cargo.toml --test quiet_window_swapchain --no-run --message-format=json -j 1
```

Pass `--ignored --exact quiet_window_presents_resizes_minimizes_and_restores --nocapture --test-threads=1` to that executable through the private-desktop evaluation harness. Require a newer Kernel-Power event 507 than 506 and a successful `vulkaninfo --summary` within 15 seconds before launch.

The case clears and presents through one quiet window. An idle interval draws nothing. One explicit damage request presents one frame. Resize and restore present on newer swapchains with matching physical extents. Minimize suspends presentation and keeps the counters stable. Shutdown destroys the window, releases the surface and settles its GPU claim. Retain the `S3_QUIET_SWAPCHAIN` JSON, the single passing result and the operator visibility and drain audit together.

## Compare a Kumihimo display list with its CPU painting

Build the `kumihimo_display_list` test target the same way. Run Cargo's emitted executable on a private desktop with `--ignored --exact gpu_readback_matches_the_cpu_painter --nocapture --test-threads=1`. To run it with the Vulkan validation layer, set `VK_INSTANCE_LAYERS=VK_LAYER_KHRONOS_validation`.

The test prepares Kumihimo's own toolbar, tab, slider, layer-row and type-specimen scenes at scales 1, 1.25 and 2. Each list is drawn into an owner image through one MT-203 claim and read back. Every color channel may differ by at most 1 from the CPU painting of the same list. The claim settles, no owner resource remains, and the owner closes with `Destroyed`. Retain the `S4_KUMIHIMO_DISPLAY_LIST` JSON line. It names the device and, per draw, the scene, scale, extent, painted texels, passes, draws, glyphs and the largest channel difference.

The scenes use Kumihimo's box-glyph text port. This check says nothing about real fonts, shaping or fallback.

With `--features fault-seam` on this target, run the exact selector `canceled_pass_retires_and_loss_rebinds_before_redraw` under the same controls. Cancellation returns the pass to the client's frame slot. Drain with a deadline after each deferred frame, before the next draw and at shutdown. A refused drain leaves that slot occupied. Keep the `S4_KUMIHIMO_RETIREMENT` line for the controlled loss and replacement generation.

## Compare two presented windows with their CPU paintings

Use the default `kumihimo_display_list` executable, the same private Windows desktop and the S3 hardware checks. Set `HANDSHAKE_ARTIFACTS_ROOT` to the artifact root and `HSK_SHELL_GATE_CAPTURES` to an absolute, new directory under an existing proof folder in `WP-KERNEL-012/MT-203`. Pass `--ignored --exact window_client::root_and_detached_present_and_release --nocapture --test-threads=1`. The test refuses to reuse a capture directory.

The quiet root and detached windows draw a toolbar and two layer rows under distinct Display claims on one device. The root draws a slider after the detached window and its claim are gone. The test reads the presented swapchain images through the shell capture path, swaps blue and red, and compares every channel with Kumihimo's CPU painter within 1. Keep the `S4_KUMIHIMO_WINDOWS` line and inspect `root.rgba`, `detached.rgba` and `survivor.rgba` as tightly packed RGBA8 rows at the reported extents. On timeout, check the last presenter error and capture count. Require both slots drained, both claims settled, the device destroyed and the quiet desktop audit clean.

With `--features fault-seam`, run `--ignored --exact window_client::installed_painter_rebinds_and_redraws --nocapture --test-threads=1` under the same controls with a fresh capture directory. After the detached window settles and both painters retire their passes, the shell withholds one submission to induce a controlled loss. Require one root rebind with the same client, operation and reservation, a new claim and generation, and a fresh slider capture. Keep `S4_KUMIHIMO_WINDOW_LOSS` and inspect the same three files. This case exercises recovery after retirement. It does not simulate a driver crash.

## Run the shell program with the painter, Argus and the signed watcher

`tests/joint_program_painter.rs` runs `handshake_shell::run_program`, the function the product binary calls, under a declared test authority. The product binary itself still refuses without its issuer. Build the target the same way as the others.

```powershell
cargo +1.97.1-x86_64-pc-windows-msvc test --locked --offline --manifest-path src/frontend/handshake_shell_gate/Cargo.toml --test joint_program_painter --no-run --message-format=json -j 1
```

Use the private Windows desktop and the S3 hardware checks. Prepare a fresh proof root as for the shell's signed cases (`../handshake_shell/shell/README.md`): `HANDSHAKE_ARTIFACTS_ROOT`, `HSK_MT214_P8_PROOF_DIR` below `WP-KERNEL-012/MT-214/eval-agent`, an empty `HANDSHAKE_PALMISTRY_SURVIVOR_DIR` at `<proof root>/survivors`, `HANDSHAKE_PALMISTRY_EXE` and `HANDSHAKE_HOST_SCOPE_ID`. Also set `LOCALAPPDATA` to a new, empty directory inside the proof root. The Argus server writes its binding file there and the test refuses any other place. Pass `--ignored --exact the_program_presents_kumihimo_frames_to_argus_under_the_signed_watcher --nocapture --test-threads=1`.

The program opens a quiet root window and one detached window. Through `ProgramConfig::content` each gets its own painter on its own Display claim of the one owner. An Argus client reads both windows back over the wire with `argus.screenshot`. The plan then closes the detached window, and after its presents are proven ended the client reads the root back again as a slider. Each decoded PNG may differ from Kumihimo's CPU painting by at most 1 in any channel. The program ends by itself, settles both claims, destroys the device and marks the ring, and the signed watcher acknowledges.

Keep the `MT203_JOINT_PROGRAM` line. It names the process and the watcher with their births, the Vulkan device, both claims, the ledger when the second painter was installed and at the owner's close, and the three readbacks. In `<proof root>/joint` keep `ready.json`, `watcher.ring`, `palmistry-survivor-<session>.json` and `root.rgba`, `detached.rgba` and `survivor.rgba`, tightly packed RGBA8 rows at the reported extents. The ring holds the owner's phases 1, 2, 6, 7, row 14 with no bytes charged, three completed Argus captures and one shutdown.

A timeout names what it waited for. `no_window` with `content.already_installed` or a window refusal means a painter was not installed. Driver caches may remain in the `LOCALAPPDATA` directory; remove it with the proof root. This case covers no device loss, product issuer, application pane, installation quota or crash.

The same executable holds `a_refused_installation_ends_the_program_and_shows_nothing`. It needs the private desktop and the Vulkan device only, with no watcher, proof root or `LOCALAPPDATA`. Run it alone with `--ignored --exact`. The installer installs a second provider on the root, which the surface refuses. Expect `no_window` (5) with `content.already_installed`, a window that was hidden when refused and whose provider never drew, one settled claim, a destroyed device and no shutdown mark. Keep the `MT203_CONTENT_REFUSAL` line.
