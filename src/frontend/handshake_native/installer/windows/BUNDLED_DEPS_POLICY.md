---
file_id: handshake-native-bundled-deps-policy
file_kind: operator_prose_installer_policy
updated_at: 2027-01-02
wp: WP-KERNEL-012
mt: MT-031
---

<topic id="purpose" wp="WP-KERNEL-012" summary="What the single-installer policy guarantees">

# Single-Installer Bundled-Deps Policy (CX-008-VIS)

Handshake ships as ONE installable artifact with everything that it needs to start. The programs of others that its
code editor, terminal and Git views use are fetched after the installation (topic `programs-of-others`). A clean Windows
user profile can install and launch the native shell with ZERO external prerequisites:

- no Visual C++ runtime: all four programs have the Microsoft C runtime built in and import only DLLs of Windows.
  `.cargo/config.toml` of the repository root sets this for Rust and for the C and C++ libraries. A release build of
  `handshake_core` or `palmistry` without it stops, and `build_installer.ps1` reads the import table (delay-loaded DLLs
  included) of every staged program and fails on a DLL that is not in its list of Windows DLLs;
- no system WebView2 runtime (the native shell uses wgpu/egui, not a webview);
- no separately installed or bundled database server (SurrealDB runs in-process in `handshake_core.exe`);
- no network needed to install or to launch (fonts, grammars and runtime assets are bundled). The only download is that of
  the programs of others, and only after the person said yes.

This file is the human-reviewable policy and build manual for that guarantee (HBR-MAN). It is referenced
by `Cargo.toml` (`workspace.metadata.handshake-native.installer`) and `build.rs` (font fail-fast message).

</topic>

<topic id="bundle-layout" wp="WP-KERNEL-012" summary="Exe-relative asset layout the installer stages and the runtime verifies">

# Bundle Layout (exe-relative)

The installer stages all assets next to the native binary. The MSI installs this exact tree for all users in
`Program Files\Handshake` and adds a Start menu shortcut; the development zip contains the same tree.
`installer::check_bundle_integrity` verifies it at run time; there is no build-time check.
The canonical list lives in code at `src/installer/mod.rs::REQUIRED_ASSETS` — this table must
stay in sync with that constant (the constant is authoritative).

```text
<install_dir>/
  handshake-native.exe          # the native shell
  handshake_core.exe            # backend with in-process embedded SurrealDB
  palmistry.exe                 # external crash/freeze watcher
  handshake-dependencies.exe    # fetches, checks and removes the programs of others
  dependencies.txt              # the list of them for a person: purpose, version, source, size, SHA-256, licence
  fonts/
    Inter-Regular.ttf           # bundled UI fonts (MT-004); >= 1 .ttf/.otf required
    Inter-Bold.ttf
    OFL.txt
  grammars/                     # tree-sitter syntax grammars; may be empty on first pass (dir must exist)
  licenses/
    SurrealDB-3.0-BUSL-1.1.txt
    SurrealDB-Protocol-2.0-BUSL-1.1.txt
    THIRD-PARTY-LICENSES.txt    # generated from the lock files by scripts/third_party_licenses.ps1
```

</topic>

<topic id="programs-of-others" wp="WP-KERNEL-012" status="active" summary="What is fetched after the installation, how, and what an uninstall removes">

# Programs of others

The fixed list is `src/frontend/handshake_dependencies/src/list.json`: purpose, version, source, size, SHA-256 and licence
of each item. Nothing of it is in the MSI; each item comes from its maker, with its licence text, to the person's computer.

- **When.** After the files of Handshake are in place, the MSI starts `handshake-dependencies.exe setup` as the person who
  installs, not with the rights of the installer, and does not wait for it. An installation without windows (`/qn`) skips it.
- **What the person sees.** First the number of programs, the total size and the list. Nothing is fetched before they press
  "Fetch". A box offers to use the copies that are already on the computer; those are then not fetched.
- **Where.** `%LOCALAPPDATA%\handshake\dependencies`. No PATH, no registry, no rights of an administrator.
- **Without internet**, with "Later" or "Stop", Handshake is complete and starts. What came so far is kept, and Settings >
  Notes > Dependencies goes on with it. A file with another checksum is deleted and not used.
- **Upgrade.** Keeps what is there. The window comes back only when the new list names something that is missing.
- **Uninstall.** Runs `handshake-dependencies.exe remove` as the person who uninstalls. It deletes only what it placed.
  Chosen copies of the person, and the folders of other people on the same computer, stay.
- **Not on the list** because their terms do not allow it or nobody settled them: Microsoft's debugger vsdbg, Pylance, the
  C/C++ extension of Microsoft, and the Visual C++ runtime. Claude Code is fetched from its maker only when a person asks.

</topic>

<topic id="embedded-surrealdb-contract" wp="WP-KERNEL-012" status="active" summary="SurrealDB requires no external database payload or service">

# Embedded SurrealDB Contract

`handshake_core.exe` contains the SurrealDB engine as an in-process Rust dependency. Packaging therefore:

1. stages `handshake_core.exe` beside `handshake-native.exe`;
2. does not discover or consume database binary environment variables;
3. does not create a database bundle directory or placeholder executable;
4. does not install or start a database service; and
5. ships the exact SurrealDB BUSL notices in `installer/windows/licenses/`.

`installer::check_bundle_integrity` requires the backend binary itself. Do not ship
legacy PostgreSQL utilities, SQLite utilities, a standalone `surreal.exe`, or `bundled/postgres/`;

</topic>

<topic id="installer-tooling-decision" wp="WP-KERNEL-012" summary="WiX chosen; zip fallback; toolchain gating">

# Installer Tooling Decision

Windows installer: **WiX 5** (`handshake_native.wxs`). Its `Files` element takes the whole staging tree into the
MSI, so a new asset needs no edit there. The `.msi` is not signed yet. `build_installer.ps1 -ForceZip` produces a
development zip on a computer without WiX.

- Version: the version of the `handshake-native` crate.
- Upgrade: an older or equal version is removed first. A newer installed version stops the installer.
- Uninstall: removes what was installed and, for the person who uninstalls, the programs of others that Handshake fetched
  (topic `programs-of-others`). Nothing else in `%LOCALAPPDATA%\handshake` is touched, and an upgrade touches nothing there.
- `wix msi validate` gives two harmless warnings: ICE60 (the private fonts name no language) and ICE61 (an equal
  version is replaced too; this is intended).

## Toolchain gating

The real MSI build step in `build_installer.ps1` is gated on `wix` being available. When it is absent,
the script fails. Only `-ForceZip` produces a zip, named `handshake-development-unsigned.zip`.

## Build the MSI on a WiX-equipped host

```powershell
pwsh -NoProfile -File scripts/build_installer.ps1   # finds wix on PATH and produces handshake-setup.msi
```

WiX 5 needs no extension for this installer. The `wix build` command itself is at the top of `handshake_native.wxs`.

</topic>

<topic id="build-path-max-path" wp="WP-KERNEL-012" summary="Where release-native build output is allocated">

# release-native artifact allocation

`build_installer.ps1` derives its canonical release target from the crate location and writes only to
`Handshake_Artifacts/handshake-release-target`. It rejects `HANDSHAKE_SHORT_TARGET_DIR` values that
resolve outside the allocated `Handshake_Artifacts` root. Installer builds must never fall back to a
TEMP directory, drive root, repo-local `target`, or another machine-global path.

</topic>

<topic id="font-provenance" wp="WP-KERNEL-012" summary="Bundled font identity and license">

# Font provenance

Bundled UI faces are the canonical **Inter 3.19** Desktop faces (SIL Open Font License, `OFL.txt`
shipped beside them). Their SHA-256 checksums are below. Nothing compares them automatically: check them by hand
when a font file changes.

- `Inter-Regular.ttf` = `529be850e06f62f8904f22bda77e45bde4834498fdbec4ff4201fa3177447a3a`
- `Inter-Bold.ttf`    = `e6c172fd8a2f957414a7a63ec8deb7f2aa239182394cfa5ee2ea6927c6194389`

</topic>

<topic id="ci-prerequisites" wp="WP-KERNEL-012" summary="What a CI runner needs to build the installer">

# CI / build prerequisites

- Repo-pinned Rust toolchain, `cargo` on PATH. CMake and LLVM (libclang) for llama.cpp.
- PowerShell 7 (`pwsh`) for `build_installer.ps1`.
- A writable project-allocated `Handshake_Artifacts` root; the script derives the release target.
- WiX 5 (`wix` on PATH) for the `.msi`. Absent it, the script fails unless
  `-ForceZip` asks for the unsigned development zip.
- No database server toolchain is a prerequisite. SurrealDB compiles into `handshake_core.exe`.

</topic>
