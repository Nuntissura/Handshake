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

Kumihimo release `2b2648da` provides UI 0.3.0, Vulkan 0.4.0 and GUI 0.1.0. Vulkan depends on GUI and UI, and GUI uses that same UI. Default features are disabled so the gate records borrowed commands without the asset's device owner or presenter. The gate's `fault-seam` feature forwards controlled loss injection to the surface and renderer only when explicitly selected for testing. All other packages come from the locked registry. The toolkit ban applies at every depth.

A fresh build environment needs Git credential access to the private Handforge software-assets repository to cache the two revisions. Cargo uses the Git CLI via the product's `.cargo/config.toml`. Keep credentials out of manifests, locks and logs. If a revision is unavailable offline, stop and verify the Portal source and approved cache preparation before running the locked query.
