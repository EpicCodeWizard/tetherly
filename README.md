# Tetherly

A Microsoft Phone Link alternative for iPhone, built with Rust and Tauri.

Tetherly is a Windows app that connects an iPhone to your PC over the USB cable, Wi-Fi and Bluetooth. The iPhone app is at [tetherly-ios](https://github.com/EpicCodeWizard/tetherly-ios).

## Install

To run Tetherly you need:

- Windows 10 version 1809 or later. The x64 build needs an x86-64-v2 CPU (2009 or later). An x86 build exists with fewer GPU paths.
- An iPhone on iOS 17 or later.
- Apple's device service for the cable, from the Apple Devices app or iTunes.
- A Bluetooth LE adapter for notifications, media, calls and remote control.

To build it you need:

- Rust 1.97 with the MSVC toolchain.
- Node 24 and pnpm 10.
- Visual Studio 2022 with the C++ tools and CMake.
- The WinFsp 2.1 SDK for the Files drive. Without it the build skips the drive DLL.
- Static FFmpeg and libjpeg-turbo libraries for the CPU video decoder. `src-tauri/crates/gpu/cpu/scripts/build_ffmpeg.cmd` and `build_jpeg.cmd` build them into `src-tauri/crates/gpu/cpu/third_party/`. You can also set `GPU_CPU_FFMPEG_DIR` and `GPU_CPU_JPEG_DIR` to your own builds.
- Git Bash, to run `build.sh` and `scripts/fetch-deps.sh` (it uses curl, tar, git and patch).

The installers bundle the iPhone app. `pnpm build:ios` gets it in one of two ways:

| You have | `pnpm build:ios` does |
| --- | --- |
| A [tetherly-ios](https://github.com/EpicCodeWizard/tetherly-ios) checkout next to this repo, plus WSL with an `archlinux` distro that has [xtool](https://github.com/xtool-org/xtool), rsync and zip | Builds the IPA from that checkout |
| No checkout | Downloads the release pinned in `ios-pin.json` and checks its SHA-256 |

Clone the repo, fetch the third-party sources it builds (pinned by version and checksum or commit), and install the frontend dependencies:

```sh
git clone https://github.com/EpicCodeWizard/tetherly
cd tetherly
bash scripts/fetch-deps.sh
pnpm install --frozen-lockfile
```

## Quick start

From Git Bash at the repo root:

```sh
./build.sh
```

It ends with the path of the exe:

```text
built D:\cargo-shared-target\tetherly-app\dist\tetherly.exe
```

Run `./build.sh fast` for a quicker test build without LTO.

## Usage

Start `tetherly.exe`. The first run walks you through setup:

1. Connect the iPhone with the cable, or scan the QR code in the window with the iPhone's camera.
2. Tetherly installs the iPhone app, signed with your Apple ID.
3. Tetherly pairs Bluetooth and asks Windows for admin rights once.

The main window shows one card per feature. A card you can't use right now still shows, with the reason. Closing the window leaves Tetherly in the notification area.

## Features

| Feature | What it does | Needs |
| --- | --- | --- |
| Screen | Mirrors the iPhone's screen and sound in a phone-shaped window. You can control the phone with the PC's keyboard and mouse. | Cable or Wi-Fi. Remote control also needs Bluetooth. |
| Notifications | Shows iPhone notifications as Windows notifications, with the phone's own actions. | Bluetooth |
| Media | Shows what the iPhone is playing and handles the media keys. | Bluetooth |
| Phone | Dial, answer, hold and merge calls from the PC, with favorites, recents and contacts. Call audio always stays on the iPhone. | Bluetooth for calls. Contacts work over any link. |
| Clipboard | Syncs text, images and files both ways. | Any link |
| Files | Opens the iPhone's files as a drive in File Explorer. | Any link |
| Photos | Browse the photo library, open originals, and upload photos to the phone. | Any link |
| Camera | Uses the iPhone camera as a Windows webcam. | Cable or Wi-Fi |
| Microphone | Uses the iPhone microphone as a Windows microphone. | Any link |

Tetherly uses the cable whenever it is plugged in. Otherwise it tests every Wi-Fi path to the phone and picks the fastest one.

It switches to a new path only when that path is at least 10% faster. Bluetooth is the fallback, and on Bluetooth alone the camera and screen are off.

## Development

`build.sh` runs these steps, which you can also run yourself:

```sh
bash scripts/fetch-deps.sh
pnpm install --frozen-lockfile
pnpm build:ios
env -u CL CARGO_TARGET_DIR='D:\cargo-shared-target\tetherly-app' pnpm tauri build -- --profile dist
```

`build.sh` then copies the IPA to `ios\` next to the exe, so the app can install it on the phone. `CARGO_TARGET_DIR` defaults to `D:\cargo-shared-target\tetherly-app`; set it to build somewhere else.

Build the DirectShow camera and microphone filters (x64 and x86) with their CMake scripts:

```sh
src-tauri/crates/camera/windows/native/ds_filter/build.cmd
src-tauri/crates/microphone/windows/native/ds_filter/build.cmd
```

Run the tests:

```sh
pnpm typecheck
pnpm test
pnpm test:rust
```

The `linkxfer` tests read the protocol vectors in tetherly-ios (`protocol/test-vectors`). They look in `../tetherly-ios`, or in `TETHERLY_IOS_DIR` if you set it. Without a checkout they skip.

Layout:

```text
index.html, src/          the windows' frontend (React and TypeScript on Vite)
  windows/                main window, Phone, Photos, camera and mic settings, pairing
  ui/                     title bar, controls and icons shared by every window
  i18n/en.json            every user-facing string, also read by the Rust side
src-tauri/                the Tauri app and the Cargo workspace
  src/                    the host: windows, tray, feature gating, setup, elevation helper
  crates/<feature>/       one crate per feature, split into ios and windows halves
  crates/datalink/        the data link to the phone over cable, Wi-Fi or Bluetooth
  crates/linkprobe/       finds and speed tests the Wi-Fi paths
  crates/gpu/             video and image decoding on NVIDIA, AMD, Intel or the CPU
  crates/tests/           integration tests, fakes and latency tests
scripts/                  the iPhone app build, bundle staging, release
ios-pin.json              the tetherly-ios release the installers ship
```

Releases come from `.github/workflows/build-release.yml`. It runs when you push a `v*` tag or start it by hand.

It builds the x64 and x86 installers with the dist profile and includes the iPhone app pinned in `ios-pin.json`. The GitHub release gets the NSIS installer, the MSI and a portable zip for each architecture.

To ship a new iPhone app, release it from tetherly-ios first. Then update the tag, URLs and SHA-256 values in `ios-pin.json`. The release has updater files (`latest.json` and signatures) only when the `TAURI_SIGNING_PRIVATE_KEY` secret is set.

## Third-party code

The repo holds no third-party source. `scripts/fetch-deps.sh` fetches these at pinned versions, and applies the changes in `scripts/patches`:

| Code | License | Used for |
| --- | --- | --- |
| [libopus](https://opus-codec.org) 1.6.1 | BSD-3-Clause | Microphone audio, same version as the iPhone app |
| DirectShow base classes from [Windows-classic-samples](https://github.com/microsoft/Windows-classic-samples) | MIT | Camera and microphone filters |
| playfair from [UxPlay](https://github.com/FDH2/UxPlay) | GPL-3.0 | AirPlay FairPlay key unwrap |
| plume_core from [Impactor](https://github.com/claration/Impactor) | MPL-2.0 | Installing the iPhone app |
| [srp](https://crates.io/crates/srp) 0.7.0-rc.3 | MIT or Apache-2.0 | Apple ID sign-in |

The release workflow also builds or downloads FFmpeg (LGPL-2.1+), libjpeg-turbo, libvips, libheif, libde265, fpnge, WinFsp and libusb-win32 at pinned versions (`.github/scripts/fetch-verified.sh`). The UI icons are drawn from Framework7 Icons (MIT, `src/ui/framework7-icons.LICENSE`).

## License

AGPL-3.0. See [LICENSE](LICENSE).
