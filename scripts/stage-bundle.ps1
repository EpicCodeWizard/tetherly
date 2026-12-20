#Requires -Version 7
<#
.SYNOPSIS
  Copies what ships next to tetherly.exe (bin\) and the files the setup steps install from (setup\)
  into src-tauri\bundle-staging. No scripts ship: setup runs in tetherly.exe (--tool <feature> setup).
.DESCRIPTION
  -Release <folder>   the cargo release folder (default: the workspace target dir's release)
.EXAMPLE
  .\scripts\stage-bundle.ps1; pnpm tauri build --config src-tauri/tauri.bundle.conf.json
#>
param([string]$Release = '')
$ErrorActionPreference = 'Stop'
$app = Split-Path $PSScriptRoot -Parent
$crates = Join-Path $app 'src-tauri\crates'
if (-not $Release) {
    $td = (cargo metadata --format-version 1 --no-deps --manifest-path (Join-Path $app 'src-tauri\Cargo.toml') | ConvertFrom-Json).target_directory
    $Release = Join-Path $td 'release'
}
$stage = Join-Path $app 'src-tauri\bundle-staging'
$bin = Join-Path $stage 'bin'
$setup = Join-Path $stage 'setup'
Remove-Item $stage -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory $bin, $setup | Out-Null

function Copy-To([string]$from, [string]$to) {
    if (-not (Test-Path $from)) { throw "missing: $from (build first)" }
    New-Item -ItemType Directory (Split-Path $to -Parent) -Force | Out-Null
    Copy-Item $from $to -Recurse -Force
}

# features run inside tetherly.exe; only helpers the phone tests start in their own process ship
Copy-To (Join-Path $Release 'camerafy_mf.dll') (Join-Path $bin 'camerafy_mf.dll')
Copy-To (Join-Path $Release 'tetherfs_volume.dll') (Join-Path $bin 'tetherfs_volume.dll')
Copy-To (Join-Path $Release 'resources') (Join-Path $bin 'resources')
Copy-To (Join-Path $Release 'third_party') (Join-Path $bin 'third_party')
Copy-To (Join-Path $Release 'imaging') (Join-Path $bin 'imaging')
# the iPhone app the install step signs and installs (pnpm build:ios puts it there)
Copy-To (Join-Path $app 'src-tauri\resources\ios\Tetherly.ipa') (Join-Path $bin 'ios\Tetherly.ipa')
# libusb-win32 1.4.0.2 (Microsoft-signed catalog)
Copy-To (Join-Path $crates 'screen-mirror\windows\third_party\libusb-win32-1.4.0.2\bin\amd64\libusb0.dll') (Join-Path $bin 'libusb0.dll')
# x86 filter in x86\, where the camera looks for it
$camNative = Join-Path $crates 'camera\windows\native\ds_filter\build'
Copy-To (Join-Path $camNative 'x64\Release\camerafy_ds.dll') (Join-Path $bin 'camerafy_ds.dll')
Copy-To (Join-Path $camNative 'x86\Release\camerafy_ds.dll') (Join-Path $bin 'x86\camerafy_ds.dll')
# seeds the notifications feature's per-user icon map
Copy-To (Join-Path $crates 'notifications\windows\app-icons.json') (Join-Path $bin 'app-icons.json')
Copy-To (Join-Path $crates 'notifications\windows\icons') (Join-Path $bin 'icons')

# what the setup steps install from: the driver package, the WinFsp MSI and the filter DLLs
Copy-To (Join-Path $crates 'screen-mirror\windows\third_party') (Join-Path $setup 'screen-mirror\windows\third_party')
Copy-To (Join-Path $crates 'files\windows\third_party\winfsp') (Join-Path $setup 'files-windows\third_party\winfsp')
$micNative = Join-Path $crates 'microphone\windows\native\ds_filter\build'
foreach ($arch in 'x64', 'x86') {
    Copy-To (Join-Path $micNative "$arch\Release\continuitymicrophone_ds.dll") (Join-Path $setup "microphone\native\ds_filter\build\$arch\Release\continuitymicrophone_ds.dll")
    Copy-To (Join-Path $camNative "$arch\Release\camerafy_ds.dll") (Join-Path $setup "camera\native\ds_filter\build\$arch\Release\camerafy_ds.dll")
}
$n = (Get-ChildItem $stage -Recurse -File).Count
"staged $n files in $stage"
