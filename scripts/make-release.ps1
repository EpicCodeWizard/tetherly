#Requires -Version 7
<#
.SYNOPSIS
  Builds the signed NSIS installer and release\latest.json for the updater. Installs and uploads nothing.
.DESCRIPTION
  -Notes <text>        release notes for latest.json
  -Repo <owner/name>   GitHub repo the updater reads from (default EpicCodeWizard/tetherly)
  -Key <path>          private update signing key (default %USERPROFILE%\.tauri\tetherly-updater.key);
                       keep it safe and never commit it
  -KeyPassword <text>  the key's password, if any
  -SkipBuild           skip pnpm build and cargo build
.EXAMPLE
  .\scripts\make-release.ps1 -Notes "what changed"
#>
param(
    [string]$Notes = '',
    [string]$Repo = 'EpicCodeWizard/tetherly',
    [string]$Key = (Join-Path $env:USERPROFILE '.tauri\tetherly-updater.key'),
    [string]$KeyPassword = '',
    [switch]$SkipBuild
)
$ErrorActionPreference = 'Stop'
$app = Split-Path $PSScriptRoot -Parent
Set-Location $app
if (-not (Test-Path $Key)) { throw "update signing key not found: $Key" }
if (-not $env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR = Join-Path $env:USERPROFILE '.cargo\shared_target\tetherly-app' }
$release = Join-Path $env:CARGO_TARGET_DIR 'release'

if (-not $SkipBuild) {
    pnpm build
    if ($LASTEXITCODE) { throw 'pnpm build failed' }
    Push-Location (Join-Path $app 'src-tauri')
    try { cargo build --workspace --release } finally { Pop-Location }
    if ($LASTEXITCODE) { throw 'cargo build failed' }
}
& (Join-Path $PSScriptRoot 'stage-bundle.ps1') -Release $release

# the signing key reaches the bundler through this process's environment only
$env:TAURI_SIGNING_PRIVATE_KEY = Get-Content $Key -Raw
$env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD = $KeyPassword
try {
    pnpm tauri build --config src-tauri/tauri.bundle.conf.json
    if ($LASTEXITCODE) { throw 'tauri build failed' }
} finally {
    Remove-Item Env:TAURI_SIGNING_PRIVATE_KEY, Env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD -ErrorAction SilentlyContinue
}

$version = (Get-Content (Join-Path $app 'src-tauri\tauri.conf.json') -Raw | ConvertFrom-Json).version
$nsis = Join-Path $release 'bundle\nsis'
$setup = Get-ChildItem $nsis -Filter "*_${version}_x64-setup.exe" | Sort-Object LastWriteTime | Select-Object -Last 1
if (-not $setup) { throw "no installer for version $version in $nsis" }
$sig = "$($setup.FullName).sig"
if (-not (Test-Path $sig)) { throw "no signature next to the installer: $sig (is createUpdaterArtifacts on and the key readable?)" }

$out = Join-Path $app 'release'
New-Item -ItemType Directory -Force $out | Out-Null
Copy-Item $setup.FullName $out -Force
$latest = [ordered]@{
    version   = $version
    notes     = $Notes
    pub_date  = (Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ')
    platforms = [ordered]@{
        'windows-x86_64' = [ordered]@{
            signature = (Get-Content $sig -Raw).Trim()
            url       = "https://github.com/$Repo/releases/download/v$version/$($setup.Name)"
        }
    }
}
$latest | ConvertTo-Json -Depth 5 | Set-Content (Join-Path $out 'latest.json') -Encoding utf8

Write-Host ''
Write-Host "Version:    $version"
Write-Host ("tetherly.exe: {0:N2} MB" -f ((Get-Item (Join-Path $release 'tetherly.exe')).Length / 1MB))
Write-Host ("Installer:  {0} ({1:N2} MB)" -f (Join-Path $out $setup.Name), ($setup.Length / 1MB))
Write-Host "Manifest:   $(Join-Path $out 'latest.json')"
Write-Host "Publish:    upload both files to the GitHub release v$version of $Repo"
