# Fetches prebuilt libvips (x64 "all" variant) into vips\ and the fpnge source into fpnge\ (not kept in git).
# Idempotent. Then run build.bat to produce cbpng.dll.
$ErrorActionPreference = 'Stop'
$root = $PSScriptRoot
$vipsVersion = '8.18.7'
$fpngeCommit = 'master'

$dl = Join-Path $root 'download'
New-Item -ItemType Directory -Force $dl | Out-Null

$zip = Join-Path $dl "vips-dev-x64-all-$vipsVersion.zip"
if (-not (Test-Path $zip)) {
    curl.exe -fsSL -o $zip "https://github.com/libvips/build-win64-mxe/releases/download/v$vipsVersion/vips-dev-x64-all-$vipsVersion.zip"
}
$vips = Join-Path $root 'vips'
if (-not (Test-Path (Join-Path $vips 'bin\libvips-42.dll'))) {
    $tmp = Join-Path $dl 'vips-extract'
    if (Test-Path $tmp) { Remove-Item -Recurse -Force $tmp }
    Expand-Archive $zip $tmp
    $inner = Get-ChildItem $tmp -Directory | Select-Object -First 1
    if (Test-Path $vips) { Remove-Item -Recurse -Force $vips }
    Move-Item $inner.FullName $vips
    Remove-Item -Recurse -Force $tmp
}

$fp = Join-Path $root 'fpnge'
if (-not (Test-Path (Join-Path $fp 'fpnge.cc'))) {
    git clone --quiet https://github.com/veluca93/fpnge.git $fp
    if ($fpngeCommit -ne 'master') { git -C $fp checkout --quiet $fpngeCommit }
}
"vips: $(Join-Path $vips 'bin')"
"fpnge: $(git -C $fp rev-parse --short HEAD)"
