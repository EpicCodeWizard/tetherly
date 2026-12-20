# Tetherly

A Microsoft Phone Link alternative for iPhone, built with Rust and Tauri.

Tetherly is a Windows app that connects an iPhone to your PC over the USB cable, Wi-Fi and Bluetooth. Its website is [tetherly.tools](https://tetherly.tools). Setup installs the iPhone app from the PC, signed with your Apple ID, and its code is at [tetherly-ios](https://github.com/EpicCodeWizard/tetherly-ios). TestFlight coming soon.

![Tetherly's main window on the PC showing an iPhone message as a Windows notification, next to the iPhone](.github/readme/widget.png)

## Install

To run Tetherly you need:

- Windows 10 version 1809 or later. The x64 build needs an x86-64-v2 CPU (2009 or later). There is no 32-bit build yet.
- An iPhone on iOS 17 or later, and an Apple ID (a free one works) to install the Tetherly app from the PC. TestFlight coming soon.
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
| No checkout | Downloads `Tetherly.ipa` from the tetherly-ios release pinned in `ios-pin.json` and checks its SHA-256 |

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

1. Tetherly installs the iPhone app over the cable, signed with your Apple ID. If the app is already on the phone, skip this step.
2. Connect the iPhone with the cable, or scan the QR code in the window with the iPhone's camera.
3. Tetherly pairs Bluetooth and asks Windows for admin rights once.

The Apple ID and its session stay in memory while Tetherly runs. Nothing about them is saved, so after a restart you sign in again to install or refresh the app. Apps signed with a free Apple ID last 7 days.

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

`build.sh` then copies the IPA to `ios\` next to the exe, where the install step looks for it. `CARGO_TARGET_DIR` defaults to `D:\cargo-shared-target\tetherly-app`; set it to build somewhere else.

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
scripts/                  third-party fetches, the iPhone app fetch, bundle staging, release
ios-pin.json              the tetherly-ios release (tag and IPA SHA-256) the installers ship
```

Releases come from `.github/workflows/build-release.yml`. It runs when you push a `v*` tag or start it by hand.

It builds the x64 installers with the dist profile and includes the iPhone app pinned in `ios-pin.json`. The GitHub release gets the NSIS installer, the MSI and a portable zip.

To ship a new iPhone app, tag tetherly-ios first: its CI publishes `Tetherly.ipa` and `SHA256SUMS.txt` on that release. Then put the tag and the IPA's SHA-256 in `ios-pin.json`. The build stops while the SHA-256 is missing. `scripts/check-ios-sync.mjs` runs on every push and in the release build: it fails when the copied clipboard test vectors, the URL scheme, the clipboard type prefix or the bundle IDs differ from the pinned tetherly-ios tag, and warns when a newer tetherly-ios release isn't pinned yet. Run it locally with a tetherly-ios checkout next to this repo. The release has updater files (`latest.json` and signatures) only when the `TAURI_SIGNING_PRIVATE_KEY` secret is set.

## Third-party code

The repo holds no third-party source. `scripts/fetch-deps.sh` fetches these at pinned versions, and applies the changes in `scripts/patches`:

| Code | License | Used for |
| --- | --- | --- |
| [libopus](https://opus-codec.org) 1.6.1 | BSD-3-Clause | Microphone audio, same version as the iPhone app |
| DirectShow base classes from [Windows-classic-samples](https://github.com/microsoft/Windows-classic-samples) | MIT | Camera and microphone filters |
| playfair from [UxPlay](https://github.com/FDH2/UxPlay) | GPL-3.0 | AirPlay FairPlay key unwrap |
| plume_core from [Impactor](https://github.com/claration/Impactor) v2.7.2 | MPL-2.0 | Installing the iPhone app: Apple ID sign-in, anisette, signing |
| [srp](https://crates.io/crates/srp) 0.7.0-rc.3 | MIT or Apache-2.0 | Apple ID sign-in |
| Packet fixtures from [quicktime_video_hack](https://github.com/danielpaulus/quicktime_video_hack) | MIT | Screen mirroring protocol tests |

Cargo fetches Impactor's other crates (plume_utils, omnisette and its patched apple-codesign, MIT and MPL-2.0) and idevice (MIT) from git at the commits pinned in `src-tauri/crates/sideload/Cargo.toml`. The release workflow also builds or downloads FFmpeg (LGPL-2.1+), libjpeg-turbo, libvips, libheif, libde265, fpnge, WinFsp and libusb-win32 at pinned versions (`.github/scripts/fetch-verified.sh`). The UI icons come from the [`framework7-icons`](https://www.npmjs.com/package/framework7-icons) npm package (MIT), pinned in `package.json`; Vite bundles the SVG path data at build time. The screen mirror shaders are compiled from `shaders/*.hlsl` by the crate's `build.rs` with `fxc.exe` from the Windows SDK.

## License

AGPL-3.0. See [LICENSE](LICENSE).
