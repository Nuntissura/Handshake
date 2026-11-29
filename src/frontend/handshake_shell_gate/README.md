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

The normal closure must contain four direct packages: locked `serde_json` and the pinned renderer, window, and surface paths. The window and renderer also appear beneath the surface crate. All other dependencies must come from the locked registry, and the toolkit ban applies at every depth.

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
