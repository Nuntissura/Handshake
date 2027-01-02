#Requires -Version 7.0
<#
  Writes the licence texts of everything from others that the installed programs contain into one file.

  The packages come from the lock files of the programs, for Windows x64 and with the features of
  scripts/build_installer.ps1, which starts this script. The texts are the licence and notice files that each package
  brings along, and those in this repository next to fonts, word lists and tables. Equal texts are written once, with
  what they belong to. Nothing here is kept by hand.
#>
[CmdletBinding()]
param([Parameter(Mandatory)][string]$OutFile)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$CrateRoot = Split-Path -Parent $PSScriptRoot
$RepoRoot = [System.IO.Path]::GetFullPath((Join-Path $CrateRoot '../../..'))

# --- 1. The packages that are built into a program ---------------------------------------------------
$packages = @{}
foreach ($program in @(
        @{ Folder = 'src/frontend/handshake_native'; Options = @() },
        @{ Folder = 'src/frontend/palmistry'; Options = @() },
        @{ Folder = 'src/frontend/handshake_dependencies'; Options = @() },
        @{ Folder = 'src/backend/handshake_core'; Options = @('--features', 'app-runtime') })) {
    $options = @('metadata', '--locked', '--format-version', '1', '--filter-platform', 'x86_64-pc-windows-msvc',
        '--manifest-path', (Join-Path $RepoRoot "$($program.Folder)/Cargo.toml")) + $program.Options
    Push-Location $RepoRoot
    try {
        $json = & cargo @options
        if ($LASTEXITCODE -ne 0) { throw "cargo metadata of $($program.Folder) failed (exit $LASTEXITCODE)" }
    }
    finally {
        Pop-Location
    }
    $metadata = $json | ConvertFrom-Json -AsHashtable
    $byId = @{}; foreach ($package in $metadata.packages) { $byId[$package.id] = $package }
    $nodes = @{}; foreach ($node in $metadata.resolve.nodes) { $nodes[$node.id] = $node }
    $seen = [System.Collections.Generic.HashSet[string]]::new()
    $open = [System.Collections.Generic.Stack[string]]::new()
    $open.Push($metadata.resolve.root)
    while ($open.Count -gt 0) {
        $id = $open.Pop()
        if (-not $seen.Add($id)) { continue }
        # A package without a source is a folder of this repository.
        if ($byId[$id].source) { $packages[$id] = $byId[$id] }
        foreach ($dependency in $nodes[$id].deps) {
            # Kind null is an ordinary dependency; build and test dependencies are not in the program.
            if (@($dependency.dep_kinds | Where-Object { $null -eq $_.kind }).Count -gt 0) { $open.Push($dependency.pkg) }
        }
    }
}

# --- 2. The texts they bring along -------------------------------------------------------------------
$licenceFile = '(^|[-_.])(licen[cs]es?|copying|copyright|notice|unlicense|ofl|ufl)([-_.]|$)'
$codeFile = '\.(rs|c|cc|cpp|h|hpp|py|go|js|ts|java|json|toml|yml|yaml|html|sh|cmake)$'
$notShipped = '[\\/](tests?|test_data|examples?|benches|benchmark|googletest|contrib|debian|java)[\\/]'

function Get-LicenceFile([string]$Folder, [switch]$TopOnly) {
    Get-ChildItem -LiteralPath $Folder -File -Recurse:(-not $TopOnly) | Where-Object {
        $_.Name -match $licenceFile -and $_.Name -notmatch $codeFile -and
        $_.FullName.Substring($Folder.Length) -notmatch $notShipped
    }
}

$texts = @{}
function Read-Text([string]$Path) { ([System.IO.File]::ReadAllText($Path) -replace "`r`n?", "`n").Trim() }
function Add-Text([string]$Text, [string]$Owner) {
    $text = $Text.Trim()
    if (-not $text) { return }
    if (-not $texts.ContainsKey($text)) { $texts[$text] = [System.Collections.Generic.SortedSet[string]]::new() }
    [void]$texts[$text].Add($Owner)
}

# The texts from the repositories of packages that leave them out: lines "<package>-<version>, <repository>, <commit>",
# an empty line, then the text.
$fromRepository = @{}
$grammars = Read-Text (Join-Path $RepoRoot 'src/frontend/handshake_code_editor/highlight/grammar_licenses.txt')
foreach ($block in $grammars -split '(?m)^={80}\n' | Select-Object -Skip 1) {
    $owners, $text = $block -split '\n\n', 2
    foreach ($line in $owners -split '\n') {
        if ($line -notmatch '^(.+?)-(\d+\.\d+\.\d+\S*), ') { throw "Unknown line in grammar_licenses.txt: $line" }
        $fromRepository["$($Matches[1]) $($Matches[2])"] = $text
    }
}

$withoutText = @()
$missing = @()
$list = foreach ($package in $packages.Values | Sort-Object name, version) {
    $owner = "$($package.name) $($package.version)"
    $folder = Split-Path -Parent $package.manifest_path
    $files = @(Get-LicenceFile $folder)
    # A package from a git repository can have its licence at the top of that repository.
    while ($package.source.StartsWith('git+') -and $files.Count -eq 0 -and -not (Test-Path (Join-Path $folder '.git'))) {
        $folder = Split-Path -Parent $folder
        if (-not $folder) { break }
        $files = @(Get-LicenceFile $folder -TopOnly)
    }
    foreach ($file in $files) { Add-Text (Read-Text $file.FullName) $owner }
    if ($files.Count -eq 0 -and $fromRepository[$owner]) { Add-Text $fromRepository[$owner] $owner }
    elseif ($files.Count -eq 0) {
        if (-not $package.license) {
            # Our own crates outside this repository have no licence. Anything else here needs an answer first.
            if (@($package.publish).Count -eq 0 -and $null -ne $package.publish) { continue }
            Write-Warning "$owner names no licence and brings no licence text ($($package.source))"
        }
        # BSL-1.0, 0BSD, CC0-1.0 and Unlicense ask for no text with a built program.
        elseif ($package.license -notmatch '\b(MIT|Apache-2\.0|BSL-1\.0|0BSD|CC0-1\.0|Unlicense)\b') {
            $missing += "$owner ($($package.license))"
        }
        $withoutText += $package
    }
    "$owner - $($package.license ? $package.license : 'see its text')$($package.repository ? " - $($package.repository)" : '')"
}
if ($missing.Count -gt 0) { throw "These packages must come with their licence text and bring none: $($missing -join ', ')" }
# Fonts, word lists and tables in this repository have their licence next to them.
$tracked = & git -C $RepoRoot ls-files src
if ($LASTEXITCODE -ne 0) { throw "git ls-files failed (exit $LASTEXITCODE)" }
foreach ($path in $tracked | Where-Object { (Split-Path -Leaf $_) -match $licenceFile -and $_ -notmatch $codeFile }) {
    if ($path.EndsWith('/grammar_licenses.txt')) { continue }
    Add-Text (Read-Text (Join-Path $RepoRoot $path)) "files in $(Split-Path -Parent $path) ($(Split-Path -Leaf $path))"
}
if (-not ($texts.Keys | Where-Object { $_ -match 'Apache License\s+Version 2\.0, January 2004' })) { throw 'The Apache-2.0 text is missing' }

# --- 3. The file -------------------------------------------------------------------------------------
$mit = @'
Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated
documentation files (the "Software"), to deal in the Software without restriction, including without limitation the
rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of the Software, and to permit
persons to whom the Software is furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all copies or substantial portions of the
Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE
WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR
COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR
OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
'@
$rule = '=' * 100
$out = @(
    'Handshake contains software and fonts from others. This file lists them and gives their licence texts.'
    ''
    $rule, 'PACKAGES', $rule, ''
    $list
    ''
    $rule, 'PACKAGES THAT BRING NO LICENCE TEXT OF THEIR OWN', $rule, ''
    foreach ($package in $withoutText) {
        "$($package.name) $($package.version) - $($package.license ? $package.license : 'no licence named') - Copyright (c) " +
            (@($package.authors).Count -gt 0 ? ($package.authors -join ', ') : "the authors of $($package.name)")
    }
    ''
    'Where the licence above names MIT, this text applies. The text of Apache-2.0 is further below.'
    ''
    $mit
    foreach ($entry in $texts.GetEnumerator() | Sort-Object { $_.Value.Min }, Name) {
        ''
        $rule, ($entry.Value -join ', '), $rule, ''
        $entry.Key
    }
)
New-Item -ItemType Directory -Force -Path (Split-Path -Parent $OutFile) | Out-Null
[System.IO.File]::WriteAllText($OutFile, ($out -join "`r`n") + "`r`n")
Write-Host "[third_party_licenses] $(@($list).Count) packages, $($texts.Count) licence texts -> $OutFile"
