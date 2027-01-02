#Requires -Version 7.0
<#
  WP-KERNEL-011 MT-031 — single-installer build + package script (PowerShell 7).

  WHAT IT DOES
    1. Builds the native shell, the Palmistry watcher, the program that fetches the programs of others, and the
       handshake_core backend:
         cargo build --locked --manifest-path src/frontend/handshake_native/Cargo.toml --profile release-native --bin handshake-native
         cargo build --locked --manifest-path src/frontend/palmistry/Cargo.toml --release --bin palmistry
         cargo build --locked --manifest-path src/frontend/handshake_dependencies/program/Cargo.toml --release --bin handshake-dependencies
         cargo build --locked --manifest-path src/backend/handshake_core/Cargo.toml --release --features app-runtime --bin handshake_core
       from the repository root, whose .cargo/config.toml builds the C runtime into every program,
       into the project-allocated external Handshake_Artifacts root. Palmistry is built before the
       backend because its SHA-256 is compiled into the backend (HANDSHAKE_PALMISTRY_EMBEDDED_SHA256);
       a release backend starts no watcher whose hash differs.
    2. Stages the four product binaries + bundled assets (fonts and grammars) into
         <target>/release-native/staging/   matching the exe-relative bundle layout that
         installer::check_bundle_integrity verifies. It FAILS when a staged program imports a DLL
         that is not part of Windows, read from the import table of the program.
    3. Produces ONE installer artifact at <out>/handshake-setup.msi:
         - an MSI if WiX 5 (`wix`) is on PATH;
         - else it fails. A zip is produced only with -ForceZip, as handshake-development-unsigned.zip.
       It NEVER fakes an .msi when WiX is absent.
    4. Exports HANDSHAKE_INSTALLER_ARTIFACT (process + GITHUB_ENV when present) and prints a final
       line: "INSTALLER_ARTIFACT=<path> SIZE_BYTES=<n>".

  DISK-AGNOSTIC (AC-031-07 / GLOBAL-PORTABILITY-004): contains NO hardcoded absolute paths or drive
  letters. The canonical build target derives from $PSScriptRoot and remains inside the project-owned
  Handshake_Artifacts root after the worktree or project moves. An explicit override is accepted only
  when it also resolves inside that allocated root.

  PLACEMENT NOTE (DEVIATION): the MT-031 contract lists scripts/build_installer.ps1 at the repo root.
  This crate (src/frontend/handshake_native) is the build unit and the proof commands run from it, so
  the script lives at the crate's scripts/ dir — the same crate-relative placement decision MT-004/MT-029
  documented for tests and the .cargo config. $PSScriptRoot resolution keeps it disk-agnostic either way.

  PREREQUISITES (see installer/windows/BUNDLED_DEPS_POLICY.md):
    - Rust stable toolchain + cargo on PATH (required).
    - PowerShell 7 (required; this script).
    - WiX 5 (`wix`) — required unless -ForceZip is given.
    SurrealDB is linked into handshake_core as an in-process embedded engine. No database executable,
    service, discovery variable, or placeholder binary is staged.
#>

[CmdletBinding()]
param(
    # Override the release build target dir. It must remain inside Handshake_Artifacts.
    [string]$ShortTargetDir = $env:HANDSHAKE_SHORT_TARGET_DIR,
    # Produce the unsigned development zip, with or without WiX (used by the smoke to stay deterministic).
    [switch]$ForceZip
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

function Write-Step([string]$msg) { Write-Host "[build_installer] $msg" }

# --- Resolve crate root (disk-agnostic: scripts/ is directly under the crate root) -----------------
$CrateRoot = Split-Path -Parent $PSScriptRoot
if (-not (Test-Path (Join-Path $CrateRoot 'Cargo.toml'))) {
    throw "Cannot locate crate Cargo.toml from PSScriptRoot=$PSScriptRoot (resolved CrateRoot=$CrateRoot)"
}
Write-Step "Crate root: $CrateRoot"

# --- Choose the project-allocated release CARGO_TARGET_DIR -----------------------------------------
$ArtifactRoot = [System.IO.Path]::GetFullPath(
    (Join-Path $CrateRoot '../../../../Handshake_Artifacts'))
$CanonicalReleaseTargetDir = Join-Path $ArtifactRoot 'handshake-release-target'
if ([string]::IsNullOrWhiteSpace($ShortTargetDir)) {
    $ShortTargetDir = $CanonicalReleaseTargetDir
}
$ShortTargetDir = [System.IO.Path]::GetFullPath($ShortTargetDir)
$artifactPrefix = $ArtifactRoot.TrimEnd(
    [System.IO.Path]::DirectorySeparatorChar,
    [System.IO.Path]::AltDirectorySeparatorChar) + [System.IO.Path]::DirectorySeparatorChar
if (-not $ShortTargetDir.StartsWith($artifactPrefix, [System.StringComparison]::OrdinalIgnoreCase)) {
    throw "HANDSHAKE_SHORT_TARGET_DIR must stay inside the allocated artifact root $ArtifactRoot; got $ShortTargetDir"
}
New-Item -ItemType Directory -Force -Path $ShortTargetDir | Out-Null
Write-Step "Allocated release CARGO_TARGET_DIR: $ShortTargetDir"

# --- 1. Build the product binaries -----------------------------------------------------------------
$RepoRoot = [System.IO.Path]::GetFullPath((Join-Path $CrateRoot '../../..'))
$env:CARGO_TARGET_DIR = $ShortTargetDir
# RUSTFLAGS would replace the flags of .cargo/config.toml, which build the C runtime into the programs.
Remove-Item Env:RUSTFLAGS, Env:CARGO_ENCODED_RUSTFLAGS -ErrorAction SilentlyContinue

function Invoke-CargoBuild([string]$Manifest, [string[]]$Options) {
    $arguments = @('build', '--locked', '--manifest-path', (Join-Path $RepoRoot $Manifest)) + $Options
    Write-Step "cargo $arguments"
    # Cargo takes .cargo/config.toml and rust-toolchain.toml from the folder it is started in.
    Push-Location $RepoRoot
    try {
        & cargo @arguments
        if ($LASTEXITCODE -ne 0) { throw "cargo build of $Manifest failed (exit $LASTEXITCODE)" }
    }
    finally {
        Pop-Location
    }
}

Invoke-CargoBuild 'src/frontend/handshake_native/Cargo.toml' @('--profile', 'release-native', '--bin', 'handshake-native')

$ExeName = 'handshake-native.exe'
$ExePath = Join-Path (Join-Path $ShortTargetDir 'release-native') $ExeName
if (-not (Test-Path $ExePath)) {
    throw "Built binary not found at $ExePath after cargo build"
}
$exeSize = (Get-Item $ExePath).Length
Write-Step "Built binary: $ExePath ($([math]::Round($exeSize/1MB,1)) MB)"

Invoke-CargoBuild 'src/frontend/palmistry/Cargo.toml' @('--release', '--bin', 'palmistry')

$PalmistryExeName = 'palmistry.exe'
$PalmistryExePath = Join-Path (Join-Path $ShortTargetDir 'release') $PalmistryExeName
if (-not (Test-Path $PalmistryExePath -PathType Leaf)) {
    throw "Built binary not found at $PalmistryExePath after cargo build"
}
# handshake_core reads this at compile time; it is the only watcher hash a release build trusts.
$env:HANDSHAKE_PALMISTRY_EMBEDDED_SHA256 =
    (Get-FileHash -LiteralPath $PalmistryExePath -Algorithm SHA256).Hash.ToLowerInvariant()

Invoke-CargoBuild 'src/frontend/handshake_dependencies/program/Cargo.toml' @('--release', '--bin', 'handshake-dependencies')

$DependenciesExeName = 'handshake-dependencies.exe'
$DependenciesExePath = Join-Path (Join-Path $ShortTargetDir 'release') $DependenciesExeName
if (-not (Test-Path $DependenciesExePath -PathType Leaf)) {
    throw "Built binary not found at $DependenciesExePath after cargo build"
}

Invoke-CargoBuild 'src/backend/handshake_core/Cargo.toml' @('--release', '--features', 'app-runtime', '--bin', 'handshake_core')

$CoreExeName = 'handshake_core.exe'
$CoreExePath = Join-Path (Join-Path $ShortTargetDir 'release') $CoreExeName
if (-not (Test-Path $CoreExePath -PathType Leaf)) {
    throw "Built binary not found at $CoreExePath after cargo build"
}

# --- 2. Stage the bundle (exe-relative layout) -----------------------------------------------------
$StagingDir = Join-Path (Join-Path $ShortTargetDir 'release-native') 'staging'
if (Test-Path $StagingDir) { Remove-Item -Recurse -Force $StagingDir }
New-Item -ItemType Directory -Force -Path $StagingDir | Out-Null

# 2a. product binaries. SurrealDB is embedded in handshake_core; no database executable is copied.
Copy-Item $ExePath (Join-Path $StagingDir $ExeName) -Force
Copy-Item $CoreExePath (Join-Path $StagingDir $CoreExeName) -Force
Copy-Item $PalmistryExePath (Join-Path $StagingDir $PalmistryExeName) -Force
Copy-Item $DependenciesExePath (Join-Path $StagingDir $DependenciesExeName) -Force
# The list for a person to read; the window after the installation has a link to it. The pipe makes PowerShell wait.
& $DependenciesExePath describe | Out-File -LiteralPath (Join-Path $StagingDir 'dependencies.txt') -Encoding utf8
if ($LASTEXITCODE -ne 0) { throw "handshake-dependencies describe failed (exit $LASTEXITCODE)" }
$StagedPalmistrySha256 =
    (Get-FileHash -LiteralPath (Join-Path $StagingDir $PalmistryExeName) -Algorithm SHA256).Hash.ToLowerInvariant()
if ($StagedPalmistrySha256 -cne $env:HANDSHAKE_PALMISTRY_EMBEDDED_SHA256) {
    throw "Staged Palmistry hash differs from HANDSHAKE_PALMISTRY_EMBEDDED_SHA256 compiled into handshake_core"
}

# Every DLL that a shipped program may import. All are part of Windows 10 and 11. The C runtime is built into the
# programs, so neither its DLLs (vcruntime*, msvcp*) nor the api-ms-win-crt-* names belong here.
$WindowsDlls = @(
    'advapi32.dll', 'bcrypt.dll', 'bcryptprimitives.dll', 'combase.dll', 'comctl32.dll', 'dbghelp.dll', 'dwmapi.dll', 'gdi32.dll',
    'imm32.dll', 'iphlpapi.dll', 'kernel32.dll', 'ntdll.dll', 'ole32.dll', 'oleaut32.dll', 'pdh.dll', 'powrprof.dll',
    'psapi.dll', 'rpcrt4.dll', 'shell32.dll', 'shlwapi.dll', 'uiautomationcore.dll', 'user32.dll', 'userenv.dll',
    'uxtheme.dll', 'ws2_32.dll')
$WindowsDllPattern = '^api-ms-win-(core|security)-[a-z0-9-]+\.dll$'

# The DLL names in the import table and in the delay-loaded import table of a program.
function Get-ImportedDll([string]$Path) {
    $program = [System.Reflection.PortableExecutable.PEReader]::new([System.IO.File]::OpenRead($Path))
    try {
        $header = $program.PEHeaders.PEHeader
        foreach ($table in @(
                @{ Address = $header.ImportTableDirectory.RelativeVirtualAddress; RowSize = 20; NameOffset = 12 },
                @{ Address = $header.DelayImportTableDirectory.RelativeVirtualAddress; RowSize = 32; NameOffset = 4 })) {
            if ($table.Address -eq 0) { continue }
            for ($row = $table.Address; ; $row += $table.RowSize) {
                $entry = $program.GetSectionData($row).GetReader()
                $entry.Offset = $table.NameOffset
                $nameAddress = $entry.ReadInt32()
                if ($nameAddress -eq 0) { break }
                $name = $program.GetSectionData($nameAddress).GetReader()
                [System.Text.Encoding]::ASCII.GetString($name.ReadBytes($name.IndexOf(0))).ToLowerInvariant()
            }
        }
    }
    finally {
        $program.Dispose()
    }
}

foreach ($program in @(Get-ChildItem (Join-Path $StagingDir '*') -File -Include '*.exe', '*.dll')) {
    $imported = @(Get-ImportedDll $program.FullName | Sort-Object -Unique)
    if ($imported.Count -eq 0) { throw "No import table read from $($program.Name)" }
    $foreign = @($imported | Where-Object { $_ -notin $WindowsDlls -and $_ -notmatch $WindowsDllPattern })
    if ($foreign.Count -gt 0) {
        throw "$($program.Name) needs DLLs that are not known to be part of Windows: $($foreign -join ', ')"
    }
    Write-Step "$($program.Name): $($imported.Count) imported DLLs, all part of Windows"
}

# 2b. fonts/  (from the crate's assets/fonts)
$FontsSrc = Join-Path (Join-Path $CrateRoot 'assets') 'fonts'
$FontsDst = Join-Path $StagingDir 'fonts'
New-Item -ItemType Directory -Force -Path $FontsDst | Out-Null
if (Test-Path $FontsSrc) {
    Copy-Item (Join-Path $FontsSrc '*') $FontsDst -Recurse -Force
}
# -Include only filters when the path ends in a wildcard; use a join-path wildcard so it actually applies.
$fontCount = @(Get-ChildItem (Join-Path $FontsDst '*') -File -Include '*.ttf', '*.otf' -ErrorAction SilentlyContinue).Count
if ($fontCount -lt 1) { throw "No bundled fonts staged into $FontsDst (need >= 1 .ttf/.otf)" }
Write-Step "Staged $fontCount font file(s)"

# 2c. grammars/  (directory must exist; may be empty on first pass)
New-Item -ItemType Directory -Force -Path (Join-Path $StagingDir 'grammars') | Out-Null

# 2d. exact upstream SurrealDB license notices
$LicenseSrc = Join-Path (Join-Path $CrateRoot 'installer/windows') 'licenses'
$LicenseDst = Join-Path $StagingDir 'licenses'
New-Item -ItemType Directory -Force -Path $LicenseDst | Out-Null
foreach ($notice in @('SurrealDB-3.0-BUSL-1.1.txt', 'SurrealDB-Protocol-2.0-BUSL-1.1.txt')) {
    $source = Join-Path $LicenseSrc $notice
    if (-not (Test-Path $source -PathType Leaf)) {
        throw "Required SurrealDB license notice missing: $source"
    }
    Copy-Item $source (Join-Path $LicenseDst $notice) -Force
}

# 2e. the licence texts of all packages and fonts from others, generated from the lock files
& (Join-Path $PSScriptRoot 'third_party_licenses.ps1') -OutFile (Join-Path $LicenseDst 'THIRD-PARTY-LICENSES.txt')

# --- 3. Produce the single installer artifact ------------------------------------------------------
$OutDir = Join-Path (Join-Path $ShortTargetDir 'release-native') 'installer'
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null

$Artifact = $null
$wxs = Join-Path (Join-Path (Join-Path $CrateRoot 'installer') 'windows') 'handshake_native.wxs'

if (-not $ForceZip -and (Get-Command 'wix' -ErrorAction SilentlyContinue)) {
    Write-Step "WiX toolchain detected -> building MSI"
    $Artifact = Join-Path $OutDir 'handshake-setup.msi'
    # The version of the installer is the version of the handshake-native crate.
    $manifest = Get-Content -Raw (Join-Path $CrateRoot 'Cargo.toml')
    if ($manifest -notmatch '(?ms)^\[package\]\s*$.*?^version = "(\d+\.\d+\.\d+)"') {
        throw "No three-part version in the [package] section of the handshake-native Cargo.toml"
    }
    $productVersion = $Matches[1]
    & wix build $wxs `
        -d "StagingDir=$StagingDir" `
        -d "ProductVersion=$productVersion" `
        -arch x64 `
        -pdbtype none `
        -o $Artifact
    if ($LASTEXITCODE -ne 0 -or -not (Test-Path $Artifact)) {
        throw "wix build failed (exit $LASTEXITCODE); MSI not produced at $Artifact"
    }
}
else {
    if (-not $ForceZip) {
        throw "WiX is required for the installer; pass -ForceZip for an unsigned development zip"
    }
    Write-Step "ForceZip set -> producing an unsigned DEVELOPMENT zip"
    $Artifact = Join-Path $OutDir 'handshake-development-unsigned.zip'
    if (Test-Path $Artifact) { Remove-Item -Force $Artifact }
    Compress-Archive -Path (Join-Path $StagingDir '*') -DestinationPath $Artifact -CompressionLevel Optimal
    if (-not (Test-Path $Artifact)) { throw "Compress-Archive did not produce $Artifact" }
}

$size = (Get-Item $Artifact).Length

# --- 4. Export + final line ------------------------------------------------------------------------
$env:HANDSHAKE_INSTALLER_ARTIFACT = $Artifact
if ($env:GITHUB_ENV) { "HANDSHAKE_INSTALLER_ARTIFACT=$Artifact" | Out-File -FilePath $env:GITHUB_ENV -Append -Encoding utf8 }

Write-Step "Staging dir: $StagingDir"
Write-Host "INSTALLER_ARTIFACT=$Artifact SIZE_BYTES=$size"
exit 0
