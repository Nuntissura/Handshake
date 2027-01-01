---
file_id: handshake-build-guide
file_kind: build_guide
updated_at: 2027-01-01
owner: the role that changes how Handshake is built
checked_against: product commit 98b4585be (feat/WP-KERNEL-012)
---

# Handshake build guide

How to build, check, start and package Handshake (Product) on Windows. Rules stay in the Codex and in
`HANDSHAKE_BUILD_RULES.json`; if this guide disagrees with them or with the code, they win and this guide is corrected.

<topic id="keep-current" summary="When and how this guide changes">

## Keep this guide current

Change this guide in the same piece of work when one of these changes:

- a program, cargo feature, build profile or the order of the builds;
- a needed tool or its version, or the Rust version in `rust-toolchain.toml`;
- a private source that cargo fetches;
- the place of build output, or the build slot;
- a file that goes into the installer, or the installer tool;
- the way the app finds its database or other folders.

Then set `updated_at` and `checked_against`. Write only what was run or read at that commit. Put `NOT PROVEN` at anything else.

</topic>

<topic id="programs" summary="What is built">

## What is built

| Program | Folder | Profile | Notes |
|---|---|---|---|
| `handshake-native.exe` | `src/frontend/handshake_native` | `release-native` | The app the Operator sees. |
| `palmistry.exe` | `src/frontend/palmistry` | `release` | Watches for crashes and freezes. |
| `handshake_core.exe` | `src/backend/handshake_core` | `release`, feature `app-runtime` | The backend. The database is inside it. |

Each crate is its own cargo workspace with its own `Cargo.lock`; there is no single build command for everything.
`app/` is the old web app. It is not part of the product build. `src/frontend/handshake_shell` is the new Vulkan window
and is not in the installer yet.

</topic>

<topic id="tools" summary="Needed tools, with what is on the Operator's computer">

## Needed tools

| Tool | Needed for | On DESKTOP-ILJA, 2027-01-01 |
|---|---|---|
| Rust 1.97.1, `x86_64-pc-windows-msvc` (`rust-toolchain.toml`) | all programs | yes |
| Visual Studio 2022 Build Tools and Windows SDK | linking, C and C++ code | 17.14, SDK 10.0.26100 |
| CMake | llama.cpp, in the backend | yes |
| LLVM (libclang) | llama.cpp bindings, in the backend | yes |
| Git with the Portal and GitHub sign-in | private sources | yes |
| PowerShell 7 | installer script | yes |
| Node | `tests/run.mjs`, scans | 24.11.1 |
| WiX 5.0.2 with `WixToolset.Util.wixext` 5.0.2 | the MSI installer | yes, in `C:/Program Files/WiX Toolset v5.0/bin` |

NASM is not needed: `.cargo/config.toml` uses prebuilt objects.

</topic>

<topic id="sources" summary="Private cargo sources">

## Private sources

Cargo fetches pinned commits from `handshake-portal.com` (software-assets) and from GitHub. The sign-in comes from Git's own
password store; never put a key in a file or an address. On a computer that already has the sources, build with
`--locked --offline`. Without `--offline` and without a Portal sign-in the build stops at "failed to clone". This is why the
GitHub checks `governance` and `cross-platform-build` are red.

</topic>

<topic id="output" summary="Where build output goes">

## Build output

- Set `CARGO_TARGET_DIR` yourself, inside `Handshake Worktrees/Handshake_Artifacts/<WP>/` (HSK-ART-001 and 002). One target per work
  packet, shared by its microtasks. WP-KERNEL-012 uses `WP-KERNEL-012/t`.
- The standard value in `.cargo/config.toml` is relative to the checkout. In a checkout that lies deeper it makes a stray
  `Handshake_Artifacts` folder.
- Keep the path of the target at about 90 characters or less. Visual Studio's MSBuild fails on llama.cpp in a deeper folder (FTK1011).
- One build per disk at a time. WP-KERNEL-012 takes and releases the slot with `WP-KERNEL-012/teams/slot.sh take|release d "<owner>" "<what>"`.
- `C:/HandshakeBuild` belongs to Studio.

</topic>

<topic id="while-working" summary="Quick check during changes">

## While working

Use `cargo check` on the changed crate, for the backend with `--features app-runtime`. Do not make a release build for each change.
A check of the whole backend took about 13 minutes on 2027-01-01.

</topic>

<topic id="release-build" summary="The three release builds, in this order">

## Release build

Order matters. The backend stores the SHA-256 of Palmistry while it is compiled and starts no other Palmistry. A new Palmistry
therefore always means a new backend.

PowerShell 7, from the root of the checkout. First set the two paths:

```powershell
$repo = (Get-Location).Path
$env:CARGO_TARGET_DIR = '<Handshake Worktrees>/Handshake_Artifacts/<WP>/t'
$env:CARGO_INCREMENTAL = '0'
```

1. The app. Start it **from its own folder**: only there cargo reads the setting that builds the C runtime into the program.

```powershell
Set-Location "$repo/src/frontend/handshake_native"; cargo build --locked --offline --profile release-native --bin handshake-native
```

2. Palmistry.

```powershell
Set-Location $repo; cargo build --locked --offline --manifest-path src/frontend/palmistry/Cargo.toml --release --bin palmistry
```

3. The hash, then the backend in the same window.

```powershell
$env:HANDSHAKE_PALMISTRY_EMBEDDED_SHA256 = (Get-FileHash "$env:CARGO_TARGET_DIR/release/palmistry.exe" -Algorithm SHA256).Hash.ToLowerInvariant()
```

```powershell
cargo build --locked --offline --manifest-path src/backend/handshake_core/Cargo.toml --release --features app-runtime --bin handshake_core
```

Result: `release-native/handshake-native.exe`, `release/palmistry.exe` and `release/handshake_core.exe` in the target. On 2027-01-01
the app took 12 minutes and the backend 33 minutes, with `-j 6` and part of the target already filled. Record the commit, the three
hashes and the exit codes in the log; cargo does not write the commit.

</topic>

<topic id="start" summary="Starting a build safely">

## Start and look

- Put the three programs in one folder. `src/frontend/handshake_native/src/installer/mod.rs` lists the files an installed copy needs
  beside them (`fonts`, `grammars`, `licenses`).
- Without `HANDSHAKE_DATA_DIR` the app uses the Operator's own database, `%LOCALAPPDATA%/handshake/handshake-surreal`. A test run
  always sets `HANDSHAKE_DATA_DIR` to a new folder below the artifact root.
- A build with another database layout refuses an existing database and says so. It does not convert it.
- Each new database leaves one entry in the Windows password store (TECHDEBT-007). When that store is full, no new database starts.
  Use few databases, write down each entry, and remove entries only from a list that the Operator approved.
- Start test windows on the hidden desktop, without taking focus, and stop only what you started.
- How to use the app is in its built-in manual.

</topic>

<topic id="checks" summary="Checks before a commit is pushed">

## Checks

- `node tests/run.mjs` starts all checks; they live in `tests/<crate>`, outside the product code. There are none yet.
- Show each changed function once in the running app (Codex CX-VERIFY-001 to 007).
- After a change to the database layout, the manual or a route, the built-in manual must report `fresh: true`.
- `app/MODEL_MANUAL.md` is generated by the backend program `model_manual_md_gen`; do not edit it by hand.

</topic>

<topic id="installer" status="not-proven" summary="Making the MSI">

## Installer

**NOT PROVEN: no MSI has been made yet (AC229-6).** WiX 5.0.2 refuses `handshake_native.wxs` of 98b4585be: `WIX0005`, a `Fragment`
inside `Package`. The repair is part of TECHDEBT-008.

`src/frontend/handshake_native/scripts/build_installer.ps1` builds the three programs, puts the files together and makes
`handshake-setup.msi`. Read this first:

- It stops when WiX is missing. `-ForceZip` makes an unsigned zip for development, which is no installer.
- It only accepts a target inside `../../../../Handshake_Artifacts`, seen from `handshake_native`. In a checkout that lies deeper
  (WP-KERNEL-012's `MT-172/r52/app-next-1`) that is the wrong folder. There, use the builds above and then the `wix build` line of
  the script with your own staging folder.
- It calls cargo without `--locked --offline`.
- `handshake_core.exe` and `palmistry.exe` need Microsoft's Visual C++ runtime (`VCRUNTIME140.dll`, `MSVCP140.dll`). The installer does
  not bring it, so on a clean computer they may not start (TECHDEBT-008). `handshake-native.exe` does not need it.
- It needs the WiX extension `WixToolset.Util.wixext` of the same version as WiX.
- WiX 5.0.2 is the last version without the maintenance-fee licence; the downloads of 6 and 7 ask a monthly fee from
  users who earn money with it. Install it with `winget install --id WiXToolset.WiXCLI -e -v 5.0.2.0`
  and then `wix extension add --global WixToolset.Util.wixext/5.0.2`. The .NET SDK is not needed.
- `installer/windows/` in the root holds an older second copy of the script and the source file; the two source files differ.
  Use the copy in `handshake_native`.

</topic>

<topic id="problems" summary="Known build problems and what to do">

## Known problems

| What you see | Cause | What to do |
|---|---|---|
| "failed to clone" of software-assets | no Portal sign-in | sign Git in, or `--offline` where the sources are present |
| FTK1011 in llama.cpp | target path too long | a shorter `CARGO_TARGET_DIR` |
| llama.cpp cannot find libclang or cmake | LLVM or CMake missing | install it, or set `LIBCLANG_PATH` |
| `handshake-native` needs `VCRUNTIME140.dll` | built from another folder | build it from `src/frontend/handshake_native` |
| the backend starts no Palmistry | the hash belongs to another `palmistry.exe` | repeat step 3 and the backend build |
| STATUS_DLL_INIT_FAILED in a build step | seen once when another build was stopped | repeat the step unchanged |
| compiler crash or a name with one wrong letter | the closed memory fault in `COMPUTER_KNOWN_FAULTS.json` | follow CX-VERIFY-007; if it is seen again, reopen that fault |
| "member recipient initialization failed" on a new database | Windows password store is full | see topic `start` |

</topic>
