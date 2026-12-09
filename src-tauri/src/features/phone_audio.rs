//! Output device and volume of the phone's audio, shared by the Screen audio row (cable) and the
//! AirPlay audio row (Wi-Fi): `screen_mirror_windows::audio_settings`. Both apply at once while
//! playing, so they are plain commands rather than a settings form that applies at Start.
//!
//! Commands: `phone_audio_settings` -> `PhoneAudio`, `phone_audio_set {key: "device" | "volume",
//! value}` -> `PhoneAudio` (saved).

use screen_mirror_windows::audio_settings::{self, Output};
use serde::Serialize;

#[derive(Serialize, Clone, Debug)]
pub struct PhoneAudio {
    /// Endpoint id; empty: the Windows default output.
    pub device: String,
    /// 0..=100.
    pub volume: u32,
    /// The default output first, then every active output.
    pub outputs: Vec<Output>,
}

fn current(s: audio_settings::Settings) -> PhoneAudio {
    let outputs = audio_settings::choices(&s, audio_settings::outputs());
    PhoneAudio { device: s.device, volume: s.volume, outputs }
}

#[tauri::command]
pub async fn phone_audio_settings() -> PhoneAudio {
    // the endpoint enumeration is COM: off the main thread
    tauri::async_runtime::spawn_blocking(|| current(audio_settings::load())).await.unwrap_or_else(|_| PhoneAudio {
        device: String::new(),
        volume: 100,
        outputs: Vec::new(),
    })
}

#[tauri::command]
pub async fn phone_audio_set(key: String, value: String) -> Result<PhoneAudio, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let mut s = audio_settings::load();
        audio_settings::set(&mut s, &key, &value)?;
        let s = s.normalized();
        audio_settings::save(&s)?;
        Ok(current(s))
    })
    .await
    .map_err(|e| e.to_string())?
}
