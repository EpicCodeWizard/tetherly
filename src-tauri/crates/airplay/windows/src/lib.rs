//! AirPlay screen mirroring receiver for Windows: an iPhone mirrors to Tetherly from Control
//! Center, Screen Mirroring. Built on UxPlay's "AirPlay 2 legacy" path. Attribution: the
//! protocol follows UxPlay and RPiPlay, and FairPlay is UxPlay's playfair C (GPL-3.0).
//!
//! The path: mDNS ([`mdns`]), `GET /info`, two `POST /fp-setup`, `SETUP` with `ekey`/`eiv`
//! and NTP timing, `SETUP` of stream 110 (video) and 96 (audio; always taken while mirroring,
//! iOS needs it, and played or dropped live per the audio choice), `RECORD`, then `POST /feedback` every few seconds
//! until a `TEARDOWN`. Features `0x527FFEE6` (no pairing: plaintext RTSP), bit 42 for HEVC
//! when the setting is on.
//!
//! What the phone can be told (all in [`settings`]): the name (63 bytes), the model (Apple TV
//! only: AppleTV3,2, overridable in an advanced field), the display box (the phone fits its
//! screen inside it, height first; it encodes exactly the fitted size), `maxFPS` (advisory),
//! the refresh period, HEVC and overscan. **A custom icon is not possible**: nothing in the
//! protocol carries an image. The TXT key `at` picks other glyphs (1 TV, 2 TV with box, 3
//! stick, 4 Mac; table in [`protocol::info::ICONS`]), but on iOS 26.4.2 every class other than
//! Apple TV gave audio-only AirPlay with no Screen Mirroring, so they are not offered. There
//! is no bitrate control.
//!
//! Audio ([`audio`], [`speaker`]): the type 96 stream is decrypted per packet (AES-CBC, whole
//! blocks), decoded (AAC-ELD with FDK-AAC; ALAC) and played on the screen mirror's shared
//! `LowLatencyOutput` (5 ms starting cushion that grows only on underruns) as soon as each
//! packet arrives. Late packets are dropped,
//! gaps skipped, FLUSH and the volume parameter honoured. A/V sync is not enforced: video is
//! shown on arrival and audio plays on arrival, and both "phone to PC" ages are logged.
//! [`api::run_audio`] is the audio-only receiver (the phone's audio output picker or an app's
//! AirPlay button): screen mirroring refused, no GPU, the output and volume of
//! `screen_mirror_windows::audio_settings`, now-playing metadata reported. Same ports and
//! firewall rules.
//!
//! Screen off on the phone (codec packet option `56 01` / `5e 01`) blanks the window with a
//! decoded black picture until the phone's next parameter sets and keyframe; plain silence
//! with the screen on keeps the last frame.
//!
//! Decode and present go through the shared GPU path ([`video`]): the screen mirror's decoder
//! for H.264 and HEVC and its presenter, with the device from the `gpu` crate. Setup
//! ([`setup`]) adds the firewall rules.

pub mod api;
pub mod audio;
pub mod logfile;
pub mod mdns;
pub mod protocol;
pub mod server;
pub mod settings;
pub mod setup;
pub mod speaker;
pub mod video;
