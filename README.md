# Tetherly

A Microsoft Phone Link alternative for iPhone, built with Rust and GPUI.

Tetherly is a Windows app that connects an iPhone to your PC over the USB cable, Wi-Fi and Bluetooth. Its website is [tetherly.tools](https://tetherly.tools). Setup installs the iPhone app from the PC, signed with your Apple ID, and its code is at [tetherly-ios](https://github.com/EpicCodeWizard/tetherly-ios). TestFlight coming soon.

![Tetherly's main window connected to an iPhone over the cable, with its feature cards under Available and Unavailable](.github/readme/widget.png)

## Install

Download it from the [latest release](https://github.com/EpicCodeWizard/tetherly/releases/latest). `Tetherly_x64-setup.exe` installs for your Windows user, `Tetherly_x64_en-US.msi` installs for every user of the PC, and `Tetherly_x64_portable.zip` runs without installing. Each one includes the iPhone app.

To run Tetherly you need:

- Windows 10 version 1809 or later. The x64 build needs an x86-64-v2 CPU (2009 or later). There is no 32-bit build yet.
- An iPhone on iOS 17 or later, and an Apple ID (a free one works) to install the Tetherly app from the PC. TestFlight coming soon.
- Apple's device service for the cable, from the Apple Devices app or iTunes.
- A Bluetooth LE adapter for notifications, media, calls and remote control.

To build it you need:

- Rust 1.100.0 with the MSVC toolchain. `rust-toolchain.toml` pins it, so rustup installs it on the first build.
- Node 24, to run the build scripts. They use no npm packages.
- Visual Studio 2022 with the C++ tools and CMake.
- The WinFsp 2.1 SDK for the Files drive. Without it the build skips the drive DLL.
- Static FFmpeg and libjpeg-turbo libraries for the CPU video decoder. `crates/gpu/cpu/scripts/build_ffmpeg.cmd` and `build_jpeg.cmd` build them into `crates/gpu/cpu/third_party/`. You can also set `GPU_CPU_FFMPEG_DIR` and `GPU_CPU_JPEG_DIR` to your own builds.
- Git Bash, to run `scripts/fetch-deps.sh` (it uses curl, tar, git and patch).

The installers bundle the iPhone app. `node scripts/build-ios.mjs` gets it in one of two ways:

| You have | `node scripts/build-ios.mjs` does |
| --- | --- |
| A [tetherly-ios](https://github.com/EpicCodeWizard/tetherly-ios) checkout next to this repo, plus WSL with an `archlinux` distro that has [xtool](https://github.com/xtool-org/xtool), rsync and zip | Builds the IPA from that checkout |
| No checkout | Downloads `Tetherly.ipa` from the tetherly-ios release pinned in `ios-pin.json` and checks its SHA-256 |

Clone the repo and fetch the third-party sources it builds (pinned by version and checksum or commit):

```sh
git clone https://github.com/EpicCodeWizard/tetherly
cd tetherly
bash scripts/fetch-deps.sh
```

## Quick start

From the repo root:

```sh
node scripts/build-fast.mjs
```

It builds the iPhone app, then `cargo build -p tetherly-gpui --profile fast`, and ends with the path of the exe:

```text
build-fast: <target>\fast\tetherly.exe with <target>\fast\ios\Tetherly.ipa
```

`<target>` is `CARGO_TARGET_DIR`, or `target\` in the repo. For the shipping build, run `cargo build -p tetherly-gpui --profile dist`.

## Usage

Start `tetherly.exe`. The first run walks you through setup:

1. Tetherly installs the iPhone app over the cable, signed with your Apple ID. If the app is already on the phone, skip this step.
2. Connect the iPhone with the cable, or scan the QR code in the window with the iPhone's camera.
3. Tetherly pairs Bluetooth and asks Windows for admin rights once.

Tetherly never saves your Apple ID password or two-factor codes. It keeps the Apple ID session on the PC, encrypted for your Windows user, so you stay signed in after a restart. Apps signed with a free Apple ID last 7 days.

At launch the main window shows "Starting Tetherly" while its startup checks run, then the cards. The main window shows one card per feature. A card you can't use right now still shows, with the reason. Screen, Phone and Photos open a window; the other cards turn on and off.

When you turn on Notifications, Media, Clipboard, Files or Bluetooth Speaker, a short note says what the card does and how to use it. Tick "Don't show again" to stop the note for that card.

The window remembers its size, position, and maximized or full screen state between launches. Closing the window leaves Tetherly in the notification area.

The Settings button in the status bar opens the Settings dialog. It has Repair Bluetooth, Reinstall the iPhone app (the pairing stays), Pair a new iPhone, Start at sign-in and Hosted network.

## Features

| Feature | What it does | Needs |
| --- | --- | --- |
| Screen | Mirrors the iPhone's screen and sound in a phone-shaped window. The PC also shows up in the iPhone's Screen Mirroring list. You can control the phone with the PC's keyboard and mouse. | Cable or Wi-Fi. Remote control also needs Bluetooth. |
| Bluetooth Speaker | Plays the iPhone's audio on the PC. Off until you turn it on. It stops during calls and starts again after, so call audio stays on the phone. | Bluetooth first, then AirPlay over Wi-Fi, then the cable |
| Notifications | Shows iPhone notifications as Windows notifications, with the phone's own actions. | Bluetooth |
| Media | Shows what the iPhone is playing and handles the media keys. | Bluetooth |
| Phone | Dial, answer, hold and merge calls from the PC, with favorites, recents and contacts. Call audio always stays on the iPhone. | Bluetooth for calls. Contacts work over any link. |
| Clipboard | Syncs text, images and files both ways. On the iPhone, two shortcuts send and get the clipboard. | Any link |
| Files | Shows the iPhone's files in File Explorer as drive P:. | Cable or Wi-Fi |
| Photos | Browse the photo library in a Photos window. Download photos and videos to the PC, or add new ones to the phone. | Cable or Wi-Fi |
| Camera | Uses the iPhone camera as a Windows webcam. | Cable or Wi-Fi |
| Microphone | Uses the iPhone microphone as a Windows microphone. | Cable or Wi-Fi |

Coming soon: Messages, Find My, Focus status, Safari tabs, Voice Memos and Passwords sync, with more to follow.

Tetherly uses the cable whenever it is plugged in. Otherwise it tests every Wi-Fi path to the phone and picks the fastest one.

It switches to a new path only when that path is at least 10% faster. Bluetooth is the fallback, and on Bluetooth alone the camera and screen are off.

The Bluetooth Speaker card picks its route the other way around. When the iPhone is connected over Bluetooth, it uses Bluetooth audio. That isn't for speed: the phone sends its audio there on its own, with no AirPlay pick that can time out. Otherwise the PC shows up as an AirPlay speaker over Wi-Fi, and after that it uses the cable for audio only. The Screen window and the speaker share AirPlay and the cable. While one of them uses those links and Bluetooth isn't connected, the other card shows as unavailable.

To sync the clipboard from the iPhone, install the Send Clipboard and Get Clipboard shortcuts from the links in [tetherly.tools/shortcuts.json](https://tetherly.tools/shortcuts.json). The iPhone app's clipboard setup opens them. You can add them to Control Center with iOS's own Shortcut control.

## Development

`scripts/build-fast.mjs` runs these steps, which you can also run yourself:

```sh
bash scripts/fetch-deps.sh
node scripts/build-ios.mjs
cargo build -p tetherly-gpui --profile fast
```

The crate's `build.rs` copies the IPA to `ios\` next to the exe, where the install step looks for it. It also checks the IPA's stamp (crate `ipa-stamp`). A release or dist build fails on a stale, missing or unstamped IPA unless it is the release pinned in `ios-pin.json`. Fast and dev builds only warn. Unset `CL` first if it holds `/std:c++20`: it breaks the C builds of FFmpeg's shims and libopus.

Build the DirectShow camera and microphone filters (x64 and x86) with their CMake scripts:

```sh
crates/camera/windows/native/ds_filter/build.cmd
crates/microphone/windows/native/ds_filter/build.cmd
```

Run the tests:

```sh
cargo test -p tetherly-core -p tetherly-gpui
cargo test
```

The first line tests the host and the app. A root `cargo test` covers the whole workspace.

The `linkxfer` tests read the protocol vectors in tetherly-ios (`protocol/test-vectors`). They look in `../tetherly-ios`, or in `TETHERLY_IOS_DIR` if you set it. Without a checkout they skip.

Layout:

```text
Cargo.toml                the Cargo workspace
rust-toolchain.toml       pins Rust 1.100.0 for the whole workspace
crates/tetherly-gpui/     the app (tetherly.exe): GPUI windows, tray, updater, installer config
  src/views/              main window, Phone, Photos, camera and mic settings, setup
  src/ui/                 title bar, controls and icons shared by every window
  packaging/              NSIS and WiX templates for cargo-packager
crates/tetherly-core/     the host: features, feature gating, setup, pairing, elevation helper
  src/ui.rs               the seam to the UI: EventSink, WindowIntents, Shell and App
crates/i18n/en.json       every user-facing string, grouped by page, read by the app and the host
crates/<feature>/         one crate per feature, split into ios and windows halves
crates/datalink/          the data link to the phone over cable, Wi-Fi or Bluetooth
crates/linkprobe/         finds and speed tests the Wi-Fi paths
crates/gpu/               video and image decoding on NVIDIA, AMD, Intel or the CPU
crates/tests/             integration tests, fakes and latency tests
scripts/                  third-party fetches, the iPhone app build, fast build, bundle staging, release
ios-pin.json              the tetherly-ios release (tag and IPA SHA-256) the installers ship
```

Releases come from `.github/workflows/build-release.yml`. It runs when you push a `v*` tag or start it by hand.

It builds `tetherly.exe` with the dist profile, stages the side files with `.github/scripts/stage-bundle.sh`, and packages it with cargo-packager 0.11.8. The config is `[package.metadata.packager]` in `crates/tetherly-gpui/Cargo.toml`. The installers include the iPhone app pinned in `ios-pin.json`. The Github release gets `Tetherly_x64-setup.exe` (NSIS, per user, in `%LOCALAPPDATA%\Tetherly`), `Tetherly_x64_en-US.msi` (per machine), `Tetherly_x64_portable.zip` and `SHA256SUMS.txt`. Both installers keep the names, registry keys and MSI UpgradeCode of earlier releases, so existing installs upgrade in place.

To build and sign the same files locally, run `scripts/make-release.ps1`. It needs cargo-packager 0.11.8 (`cargo install cargo-packager --version 0.11.8 --locked`).

To ship a new iPhone app, tag tetherly-ios first: its CI publishes `Tetherly.ipa` and `SHA256SUMS.txt` on that release. Then put the tag and the IPA's SHA-256 in `ios-pin.json`. The build stops while the SHA-256 is missing. `scripts/check-ios-sync.mjs` runs on every push and in the release build: it fails when the copied clipboard test vectors, the URL scheme, the clipboard type prefix or the bundle IDs differ from the pinned tetherly-ios tag, and warns when a newer tetherly-ios release isn't pinned yet. Run it locally with a tetherly-ios checkout next to this repo. The release has updater files (`latest.json` and minisign `.sig` files, signed with `cargo packager signer sign`) only when the `TAURI_SIGNING_PRIVATE_KEY` secret is set. The app's updater (`crates/tetherly-gpui/src/update.rs`) is compatible with earlier releases: same `latest.json` format, same signing key.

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

Cargo fetches Impactor's other crates (plume_utils, omnisette and its patched apple-codesign, MIT and MPL-2.0) and idevice (MIT) from git at the commits pinned in `crates/sideload/Cargo.toml`. The release workflow also builds or downloads FFmpeg (LGPL-2.1+), libjpeg-turbo, libvips, libheif, libde265, fpnge, WinFsp and libusb-win32 at pinned versions (`.github/scripts/fetch-verified.sh`). The UI icons are SVGs from [Framework7 Icons](https://github.com/framework7io/framework7-icons) (MIT), copied into `crates/tetherly-gpui/assets/icons/f7`. The screen mirror shaders are compiled from `shaders/*.hlsl` by the crate's `build.rs` with `fxc.exe` from the Windows SDK.

## License

AGPL-3.0. See [LICENSE](LICENSE).
