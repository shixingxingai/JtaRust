<#
.SYNOPSIS
  Verify a packaged FramePin x64 release.

.DESCRIPTION
  Checks the expected dist artifacts, SHA256SUMS, exe version resources,
  portable zip structure and payload hash, the CLI exit code, and
  optionally a GUI startup smoke test.

.PARAMETER Version
  Release version without a leading v, for example 1.2.0.

.PARAMETER GuiSmoke
  Also start the packaged exe for 5 seconds and confirm it stays alive.
#>
param(
    [Parameter(Mandatory = $true)][string]$Version,
    [switch]$GuiSmoke
)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..\..\..\..')).Path
$dist = Join-Path $root 'dist'
$exe = Join-Path $dist 'FramePin-x64.exe'
$zip = Join-Path $dist "FramePin-$Version-portable-x64.zip"
$licenses = Join-Path $dist 'THIRD-PARTY-LICENSES.txt'
$sums = Join-Path $dist 'SHA256SUMS.txt'

foreach ($path in @($exe, $zip, $licenses, $sums)) {
    if (-not (Test-Path $path)) {
        throw "Missing artifact: $path"
    }
}

function Get-Sha256([string]$Path) {
    (Get-FileHash -Algorithm SHA256 $Path).Hash.ToLowerInvariant()
}

$expected = @{}
foreach ($line in Get-Content $sums) {
    if ($line -match '^([0-9a-f]{64})\s+(.+)$') {
        $expected[$Matches[2].Trim()] = $Matches[1]
    }
}
if ($expected.Count -eq 0) {
    throw "SHA256SUMS.txt is empty or malformed"
}

foreach ($file in @($exe, $zip, $licenses)) {
    $name = Split-Path $file -Leaf
    if (-not $expected.ContainsKey($name)) {
        throw "SHA256SUMS.txt is missing $name"
    }
    $actual = Get-Sha256 $file
    if ($actual -ne $expected[$name]) {
        throw "Checksum mismatch for $name"
    }
}
Write-Output 'checksums: OK'

$info = (Get-Item $exe).VersionInfo
$want = "$Version.0"
if ($info.FileVersion -ne $want -or $info.ProductVersion -ne $want) {
    throw "Version resource is not $want (FileVersion=$($info.FileVersion), ProductVersion=$($info.ProductVersion))"
}
Write-Output "version resource: OK ($want)"

Add-Type -AssemblyName System.IO.Compression.FileSystem
$archive = [System.IO.Compression.ZipFile]::OpenRead($zip)
try {
    $entries = $archive.Entries | ForEach-Object { $_.FullName }
} finally {
    $archive.Dispose()
}
foreach ($required in @('FramePin-x64.exe', 'LICENSE-MIT', 'LICENSE-APACHE', 'NOTICE', 'PRIVACY.md')) {
    if ($entries -notcontains $required) {
        throw "Portable zip is missing $required"
    }
}
Write-Output 'zip structure: OK'

$tmp = Join-Path $env:TEMP "framepin-verify-$Version"
Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
Expand-Archive -Path $zip -DestinationPath $tmp -Force
$extracted = Join-Path $tmp 'FramePin-x64.exe'
if ((Get-Sha256 $extracted) -ne (Get-Sha256 $exe)) {
    throw 'Extracted exe hash differs from dist exe'
}
Write-Output 'zip payload: OK'

$cli = Start-Process -FilePath $extracted -ArgumentList '--version' -Wait -PassThru
if ($cli.ExitCode -ne 0) {
    throw "exe --version exited with $($cli.ExitCode)"
}
Write-Output 'cli: OK'

if ($GuiSmoke) {
    $running = Get-Process framepin -ErrorAction SilentlyContinue
    if ($running) {
        Write-Output 'gui: SKIP (framepin is already running; close it and rerun for the smoke test)'
    } else {
        $gui = Start-Process -FilePath $exe -PassThru
        Start-Sleep -Seconds 5
        $gui.Refresh()
        if ($gui.HasExited) {
            throw "GUI exited during the smoke test (exit code $($gui.ExitCode))"
        }
        $privateMb = [math]::Round($gui.PrivateMemorySize64 / 1MB, 1)
        Write-Output "gui: OK (alive, private=${privateMb} MB)"
        Stop-Process -Id $gui.Id -Force
    }
}

Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
Write-Output "verify-package: all checks passed (v$Version)"
