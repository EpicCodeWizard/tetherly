//! What the mock phone is and how its cable behaves: a JSON file (`TETHERLY_MOCK_CONFIG`) and
//! `TETHERLY_MOCK_*` variables on top of it. Every field has a default, so nothing is needed.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// The cable between the PC and the mock phone. Applied to every usbmux connection the PC opens
/// (the data link's carrier and streams, lockdown), both directions on their own.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Shape {
    /// One-way delay per direction, microseconds (the round trip is twice this).
    pub latency_us: u64,
    /// Up to this much more, uniformly at random, per chunk (order is kept).
    pub jitter_us: u64,
    /// PC to phone, Mbit/s, shared by every connection (one cable). 0: unlimited.
    pub up_mbps: f64,
    /// Phone to PC, Mbit/s, shared by every connection. 0: unlimited.
    pub down_mbps: f64,
    /// Chance per chunk of a stall (a USB hiccup or retransmit), 0..1.
    pub stall_prob: f64,
    /// How long a stall holds the direction, ms.
    pub stall_ms: u64,
    /// Each carrier connection is cut after about this long (half to one and a half times), ms.
    /// 0: never. A reconnect storm in a number.
    pub drop_after_ms: u64,
    /// usbmux `Connect` answers this late, ms (the phone app accepting the connection).
    pub connect_ms: u64,
    /// Chance that a `Connect` to the app's port is refused (usbmux result 3), 0..1.
    pub refuse_prob: f64,
}

impl Shape {
    pub fn is_ideal(&self) -> bool {
        *self == Shape::default() || (self.latency_us == 0 && self.jitter_us == 0 && self.up_mbps <= 0.0 && self.down_mbps <= 0.0 && self.stall_prob <= 0.0)
    }

    /// Named cables: `ideal` (none), `usb2` (an iPhone on USB 2: about 0.25 ms each way, 280
    /// Mbit/s), `usb3` (0.1 ms, 2.5 Gbit/s), `slow` (2 ms, 40 Mbit/s), `flaky` (usb2 with 3 ms
    /// jitter, 1% stalls of 150 ms and a carrier cut about every 20 s).
    pub fn profile(name: &str) -> Option<Shape> {
        Some(match name {
            "ideal" | "none" | "" => Shape::default(),
            "usb2" => Shape { latency_us: 250, jitter_us: 100, up_mbps: 280.0, down_mbps: 280.0, ..Default::default() },
            "usb3" => Shape { latency_us: 100, jitter_us: 30, up_mbps: 2500.0, down_mbps: 2500.0, ..Default::default() },
            "slow" => Shape { latency_us: 2000, jitter_us: 1000, up_mbps: 40.0, down_mbps: 40.0, ..Default::default() },
            "flaky" => Shape {
                latency_us: 250,
                jitter_us: 3000,
                up_mbps: 280.0,
                down_mbps: 280.0,
                stall_prob: 0.01,
                stall_ms: 150,
                drop_after_ms: 20_000,
                connect_ms: 30,
                refuse_prob: 0.05,
            },
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub device_name: String,
    pub product_type: String,
    pub hardware_model: String,
    pub ios_version: String,
    pub build: String,
    pub udid: String,
    pub battery: u8,
    pub charging: bool,
    pub storage_total: u64,
    pub storage_free: u64,
    /// Made-up contacts.
    pub contacts: usize,
    /// One in this many contacts has a photo (0: none).
    pub contact_photo_every: usize,
    /// Made-up photos and videos in the library.
    pub photos: usize,
    /// JPEGs to serve as thumbnails and originals, in turn (None: drawn gradients).
    pub photos_dir: Option<PathBuf>,
    /// The long side of a drawn original, pixels.
    pub original_px: u32,
    /// The size of a video's (made-up) file, bytes.
    pub video_bytes: u64,
    /// Each thumbnail takes this long to render, ms (the phone decodes and scales).
    pub thumb_ms: u64,
    /// The files drive's folder (None: a fresh one under the temp folder).
    pub files_dir: Option<PathBuf>,
    /// The big file in the files drive, MB (0: none).
    pub files_big_mb: u64,
    /// Files in the drive's `Many` folder.
    pub files_many: usize,
    /// The camera's H.264 (Annex B with AUDs; None: the test clip in the repo when present).
    pub h264: Option<PathBuf>,
    pub camera: bool,
    pub microphone: bool,
    /// The phone copies a line of text this often, ms (0: only when told).
    pub clip_every_ms: u64,
    pub seed: u64,
    pub shape: Shape,
    /// The usbmux daemon's port on 127.0.0.1 (0: any free one).
    pub usbmux_port: u16,
    /// The control port on 127.0.0.1 (0: any free one).
    pub ctl_port: u16,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            device_name: "Mock iPhone".into(),
            product_type: "iPhone16,1".into(),
            hardware_model: "D83AP".into(),
            ios_version: "26.1".into(),
            build: "23B85".into(),
            udid: "00008130-000MOCK0PHONE01".into(),
            battery: 76,
            charging: true,
            storage_total: 256_000_000_000,
            storage_free: 91_500_000_000,
            contacts: 3000,
            contact_photo_every: 4,
            photos: 2500,
            photos_dir: None,
            original_px: 2048,
            video_bytes: 8 << 20,
            thumb_ms: 0,
            files_dir: None,
            files_big_mb: 64,
            files_many: 300,
            h264: None,
            camera: true,
            microphone: true,
            clip_every_ms: 0,
            seed: 7,
            shape: Shape::default(),
            usbmux_port: 0,
            ctl_port: 0,
        }
    }
}

fn env(name: &str) -> Option<String> {
    std::env::var(format!("TETHERLY_MOCK_{name}")).ok().filter(|v| !v.trim().is_empty())
}

fn num<T: std::str::FromStr>(name: &str) -> Option<T> {
    env(name).and_then(|v| v.trim().parse().ok())
}

fn ms_to_us(name: &str) -> Option<u64> {
    num::<f64>(name).map(|ms| (ms * 1000.0).round() as u64)
}

impl Config {
    /// `TETHERLY_MOCK_CONFIG` (a JSON file of these fields), then the single variables.
    pub fn from_env() -> Result<Config, String> {
        let mut c = match env("CONFIG") {
            Some(p) => {
                let text = std::fs::read_to_string(&p).map_err(|e| format!("{p}: {e}"))?;
                serde_json::from_str(&text).map_err(|e| format!("{p}: {e}"))?
            }
            None => Config::default(),
        };
        c.apply_env()?;
        Ok(c)
    }

    pub fn apply_env(&mut self) -> Result<(), String> {
        if let Some(p) = env("PROFILE") {
            self.shape = Shape::profile(p.trim()).ok_or_else(|| format!("TETHERLY_MOCK_PROFILE: no profile {p} (ideal, usb2, usb3, slow, flaky)"))?;
        }
        let s = &mut self.shape;
        if let Some(v) = ms_to_us("LATENCY_MS") {
            s.latency_us = v;
        }
        if let Some(v) = ms_to_us("JITTER_MS") {
            s.jitter_us = v;
        }
        if let Some(v) = num("MBPS") {
            s.up_mbps = v;
            s.down_mbps = v;
        }
        if let Some(v) = num("UP_MBPS") {
            s.up_mbps = v;
        }
        if let Some(v) = num("DOWN_MBPS") {
            s.down_mbps = v;
        }
        if let Some(v) = num("STALL") {
            s.stall_prob = v;
        }
        if let Some(v) = num("STALL_MS") {
            s.stall_ms = v;
        }
        if let Some(v) = num("DROP_AFTER_MS") {
            s.drop_after_ms = v;
        }
        if let Some(v) = num("CONNECT_MS") {
            s.connect_ms = v;
        }
        if let Some(v) = num("REFUSE") {
            s.refuse_prob = v;
        }
        if let Some(v) = env("NAME") {
            self.device_name = v;
        }
        if let Some(v) = num("BATTERY") {
            self.battery = v;
        }
        if let Some(v) = num("CONTACTS") {
            self.contacts = v;
        }
        if let Some(v) = num("PHOTOS") {
            self.photos = v;
        }
        if let Some(v) = env("PHOTOS_DIR") {
            self.photos_dir = Some(v.into());
        }
        if let Some(v) = num("THUMB_MS") {
            self.thumb_ms = v;
        }
        if let Some(v) = env("FILES_DIR") {
            self.files_dir = Some(v.into());
        }
        if let Some(v) = num("FILES_MB") {
            self.files_big_mb = v;
        }
        if let Some(v) = env("H264") {
            self.h264 = Some(v.into());
        }
        if let Some(v) = num("CLIP_EVERY_MS") {
            self.clip_every_ms = v;
        }
        if let Some(v) = num("SEED") {
            self.seed = v;
        }
        if let Some(v) = num("USBMUX_PORT") {
            self.usbmux_port = v;
        }
        if let Some(v) = num("CTL_PORT") {
            self.ctl_port = v;
        }
        Ok(())
    }

    /// The camera clip: the configured one, else the repo's test clip when it is there.
    pub fn h264_path(&self) -> Option<PathBuf> {
        if let Some(p) = &self.h264 {
            return p.exists().then(|| p.clone());
        }
        let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../tests/data/camera/1080p60_4slice_aud.h264");
        p.exists().then_some(p)
    }
}
