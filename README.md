# Tetherly

Connects an iPhone to a Windows PC over the cable, Bluetooth and the local network. One small app, `tetherly.exe`,
runs every feature in its own threads:

| Feature | What it does |
|---|---|
| Screen mirror | The phone's screen and audio in a window, over the cable |
| AirPlay | The phone's screen and audio over Wi-Fi, from Control Center's Screen Mirroring |
| Camera | The phone's camera as a Windows webcam |
| Microphone | The phone's microphone as a Windows microphone |
| File drive | The phone's files as drive `P:` |
| Clipboard sync | Text, images and files between phone and PC |
| Notifications and media | Phone notifications as Windows toasts, media keys and now playing |
| Remote control | The PC's keyboard and mouse control the phone |
| Phone calls | Call actions from the PC: dial, dial tones, answer, hold, merge. Call audio stays on the phone |
| Bluetooth speaker | The PC plays the phone's audio |
| General info | Battery, charging and thermal state |

The iPhone side is a companion app (separate repository).

Settings has a Hardware acceleration switch (Auto, GPU or CPU) for video and image decoding:
Auto uses the GPU (NVIDIA, AMD, Intel) and falls back to the CPU (FFmpeg) when no GPU can.

## Layout

```
src/, index.html        the window (React + TypeScript on Vite)
src-tauri/              all the Rust: the Tauri 2 app and the Cargo workspace root
  src/                  the host: feature table, threads, logs, console modes, updater
  crates/<feature>      one crate per feature (ios and windows halves), each with a typed `api` module
  crates/gpu            one decode and image API over the NVIDIA, AMD, Intel, general and CPU backends
  crates/h264-config    H.264 parameter set and slice header parser
  crates/tests          integration tests, fakes and the latency gate
scripts/                setup, bundle staging, release, latency gate
```

## Build

Needs Rust (stable, MSVC), Node with pnpm, the Visual Studio C++ tools and the WinFsp SDK.

```powershell
pnpm install
pnpm build                                   # the page is embedded in the exe, build it first
cd src-tauri
cargo build --workspace --release
cargo test --workspace
```

The C++ DirectShow filters build separately:

```powershell
src-tauri\crates\camera\native\ds_filter\build.cmd
src-tauri\crates\microphone\native\ds_filter\build.cmd
```

The release profile is opt-level 3 with fat LTO, and `.cargo\config.toml` targets x86-64-v3, so
the exe needs a CPU with AVX2 (2013 or later).

## Run

```powershell
pnpm dev:app                                          # dev server and window
tetherly.exe                                          # the window
tetherly.exe --background --start camera,microphone   # no window
tetherly.exe --show                                   # open the running instance's window
tetherly.exe --quit                                   # stop features and exit
```

Nothing starts by itself. The window has a "Start at sign-in" switch that adds
`tetherly.exe --background` to the user's Run key.

Console modes, for scripts and tests:

```powershell
tetherly.exe --run <feature> [args]          # one feature in the console
tetherly.exe --run-many "a [args]; b [args]" # several in one process
tetherly.exe --phone-test <feature>          # checks against the connected phone
tetherly.exe --preflight <feature>           # setup checks only
```

## Setup

Some features need a one-time install (virtual camera and microphone, WinFsp, the USB driver for
screen mirror). The scripts ask before each step and say which ones need elevation.

```powershell
pwsh scripts\postinstall.ps1 -Check     # read-only status table
pwsh scripts\postinstall.ps1            # feature by feature
pwsh scripts\postuninstall.ps1          # undo
```

Screen mirror needs the phone on the libusb0 driver, the other cable features on Apple's driver.
`postinstall.ps1` switches it and `postuninstall.ps1` switches it back.

## Release

```powershell
pwsh scripts\make-release.ps1 -Notes "what changed"
```

Builds everything, makes the NSIS installer, signs it with the update key and writes
`release\latest.json`. Upload the installer and `latest.json` to a GitHub release; installed
copies check `releases/latest/download/latest.json` and only accept an installer signed with the
key whose public half is in `src-tauri\tauri.conf.json`.

## Latency gate

```powershell
pwsh scripts\latency-gate.ps1 -UpdateBaseline   # once, on an idle machine
pwsh scripts\latency-gate.ps1                   # exit 0 pass, 1 regression, 2 setup problem
```

Replays recorded mirror, camera and microphone streams alone, together and together with a file
copy, and fails when a stage's p50 or p99 grows by more than 25 % plus 100 µs.

## Limits

- Windows 10 version 1809 or later is the baseline; the exe starts on 1607, and rows that need a
  newer API say what is missing (`src-tauri/src/compat.rs`).
- Video decodes on any supported GPU, or on the CPU when Hardware acceleration allows it.
- A native crash in a driver call takes every feature down with the process. A panic in one
  feature does not: its row shows "Crashed" and the rest keep running.
- One mirror, one camera and one microphone at a time.
