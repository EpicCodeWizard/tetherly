#Requires -Version 7
<#
.SYNOPSIS
  Builds the signed NSIS and MSI installers and release\latest.json for the updater, the same
  files the release workflow publishes. Installs and uploads nothing.
.DESCRIPTION
  -Notes <text>        release notes for latest.json
  -Repo <owner/name>   Github repo the updater reads from (default EpicCodeWizard/tetherly)
  -Key <path>          private update signing key (minisign, as `cargo packager signer generate`
                       writes it; default %USERPROFILE%\.tauri\tetherly-updater.key, the key every
                       earlier release was signed with). Passed to the signer as a path; this script
                       never reads it. Keep it safe and never commit it.
  -KeyPassword <text>  the key's password, if any
  -Profile <name>      cargo profile (default release; the workflow ships dist)
  -SkipBuild           skip the cargo build (the exe and the staged files must exist)
  Needs cargo-packager 0.11.8: cargo install cargo-packager --version 0.11.8 --locked
.EXAMPLE
  .\scripts\make-release.ps1 -Notes "what changed"
#>
param(
    [string]$Notes = '',
    [string]$Repo = 'EpicCodeWizard/tetherly',
    [string]$Key = (Join-Path $env:USERPROFILE '.tauri\tetherly-updater.key'),
    [string]$KeyPassword = '',
    [string]$Profile = 'release',
    [switch]$SkipBuild
)
$ErrorActionPreference = 'Stop'
$app = Split-Path $PSScriptRoot -Parent
$crate = Join-Path $app 'crates\tetherly-gpui'
Set-Location $app
if (-not (Test-Path $Key)) { throw "update signing key not found: $Key" }
if (-not $env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR = 'D:\cargo-shared-target\tetherly-app' }
$out = Join-Path $env:CARGO_TARGET_DIR $Profile
# a CL=/std:c++20 left in the environment breaks the C builds of FFmpeg's shims and libopus
Remove-Item Env:CL -ErrorAction SilentlyContinue

$version = (cargo metadata --format-version 1 --no-deps --manifest-path (Join-Path $crate 'Cargo.toml') | ConvertFrom-Json).packages |
    Where-Object name -eq 'tetherly-gpui' | Select-Object -ExpandProperty version
if (-not $version) { throw 'could not read the version of tetherly-gpui' }

if (-not $SkipBuild) {
    node (Join-Path $PSScriptRoot 'build-ios.mjs')
    if ($LASTEXITCODE) { throw 'build-ios failed' }
    cargo build -p tetherly-gpui --profile $Profile
    if ($LASTEXITCODE) { throw 'cargo build failed' }
}
& (Join-Path $PSScriptRoot 'stage-bundle.ps1') -Release $out

# the installers; no key in this process's environment, so packager signs nothing itself
Remove-Item Env:CARGO_PACKAGER_SIGN_PRIVATE_KEY, Env:CARGO_PACKAGER_SIGN_PRIVATE_KEY_PASSWORD -ErrorAction SilentlyContinue
Push-Location $crate
try { cargo packager --profile $Profile --formats nsis,wix } finally { Pop-Location }
if ($LASTEXITCODE) { throw 'cargo packager failed' }

# packager names them after the binary (tetherly_...); the earlier releases used the product name
$names = @{
    nsis = "Tetherly_${version}_x64-setup.exe"
    msi  = "Tetherly_${version}_x64_en-US.msi"
}
$built = @{
    nsis = Join-Path $out "tetherly_${version}_x64-setup.exe"
    msi  = Join-Path $out "tetherly_${version}_x64_en-US.msi"
}
$release = Join-Path $app 'release'
New-Item -ItemType Directory -Force $release | Out-Null
foreach ($k in 'nsis', 'msi') {
    if (-not (Test-Path $built[$k])) { throw "no $k installer for version $version in $out" }
    Copy-Item $built[$k] (Join-Path $release $names[$k]) -Force
}

# updater signatures (minisign, base64 like every earlier release's .sig); the key is passed as a path
$env:CARGO_PACKAGER_SIGN_PRIVATE_KEY_PASSWORD = $KeyPassword
try {
    foreach ($k in 'nsis', 'msi') {
        cargo packager signer sign -k $Key (Join-Path $release $names[$k])
        if ($LASTEXITCODE) { throw "signing $($names[$k]) failed" }
    }
} finally {
    Remove-Item Env:CARGO_PACKAGER_SIGN_PRIVATE_KEY_PASSWORD -ErrorAction SilentlyContinue
}

$base = "https://github.com/$Repo/releases/download/v$version"
$sig = { param($n) (Get-Content (Join-Path $release "$n.sig") -Raw).Trim() }
$nsisEntry = [ordered]@{ signature = (& $sig $names.nsis); url = "$base/$($names.nsis -replace "_${version}_", '_')" }
$msiEntry = [ordered]@{ signature = (& $sig $names.msi); url = "$base/$($names.msi -replace "_${version}_", '_')" }
# the workflow strips the version from the asset names; the urls point at those names
$latest = [ordered]@{
    version   = $version
    notes     = $Notes
    pub_date  = (Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ')
    platforms = [ordered]@{
        'windows-x86_64'      = $nsisEntry
        'windows-x86_64-nsis' = $nsisEntry
        'windows-x86_64-msi'  = $msiEntry
    }
}
$latest | ConvertTo-Json -Depth 5 | Set-Content (Join-Path $release 'latest.json') -Encoding utf8

Write-Host ''
Write-Host "Version:    $version"
Write-Host ("tetherly.exe: {0:N2} MB" -f ((Get-Item (Join-Path $out 'tetherly.exe')).Length / 1MB))
foreach ($k in 'nsis', 'msi') {
    $f = Get-Item (Join-Path $release $names[$k])
    Write-Host ("Installer:  {0} ({1:N2} MB)" -f $f.FullName, ($f.Length / 1MB))
}
Write-Host "Manifest:   $(Join-Path $release 'latest.json')"
Write-Host "Publish:    upload the installers (without the version in their names), their .sig files and latest.json to the Github release v$version of $Repo"
