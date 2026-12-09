//! Photos: the phone's photo library over the data link's `photos` service (`photos_windows`).
//! The row keeps change notices coming; the commands work with the row off too, opening their
//! channels on demand.
//!
//! Commands: `photos_albums` -> `[{id, title, kind, count}]`, `photos_list {album?, offset, limit}`
//! -> `{total, offset, items}`, `photos_thumb {id, modified?, px?, prefetch?: [{id, modified}]}`
//! -> JPEG bytes (raw IPC response), `photos_download {ids, folder?, heicToJpeg?, liveVideo?,
//! edited?}` -> job id, `photos_upload {paths, album?}` -> job id, `photos_cancel {job}`.
//! Events: `photos://changed` (the phone's change notice, or `{reset: true}` after a reconnect)
//! and `photos://progress` (`{job, kind, state, index, count, done, failed, file?, bytes?, total?,
//! fraction?, error?}`; state `started`, `running`, `icloud`, `moved`, `saving`, `item_done`,
//! `item_error`, `finished`, `failed`, `cancelled`).

use std::sync::mpsc::Receiver;
use std::sync::Arc;

use photos_windows::api::{Photos, ThumbRef};
use photos_windows::jobs::{self, DownloadOptions};
use photos_windows::settings::{self, Settings};
use tauri::ipc::Response;
use tauri::{AppHandle, Emitter};
use tetherly_windows::Ctx;

use crate::feature::{CommandCall, Feature, Kind, SettingField, Spec};

pub struct PhotosFeature;

fn form(s: &Settings) -> Vec<SettingField> {
    let flag = |id: &str, label: &str, v: bool, note: &str| SettingField {
        id: id.into(),
        label: label.into(),
        kind: "bool".into(),
        value: v.to_string(),
        options: vec![],
        note: note.into(),
    };
    vec![
        SettingField {
            id: "folder".into(),
            label: "Download folder".into(),
            kind: "text".into(),
            value: s.folder.clone(),
            options: vec![],
            note: format!("Empty: {}", settings::default_folder().display()),
        },
        flag("heic_to_jpeg", "HEIC as JPEG", s.heic_to_jpeg, "The phone converts HEIC photos to JPEG on download. Keeps the photo's details."),
        flag("live_video", "Live Photo video", s.live_video, "Download the video part of Live Photos too."),
        flag("edited", "Edited versions", s.edited, "Download the edited version instead of the original."),
    ]
}

impl Feature for PhotosFeature {
    fn spec(&self) -> Spec {
        Spec::new("photos", "Clipboard and files", Kind::Toggle)
            .variant("photos", "Photos", "Needs Photos turned on in the Tetherly app on the phone.")
            .call("open-folder", "Open download folder", None)
            .with_settings()
    }

    fn run(&self, _variant: &str, ctx: Ctx, _commands: Receiver<CommandCall>) -> i32 {
        photos_windows::run(ctx)
    }

    fn action(&self, id: &str, _input: Option<&str>) -> Result<String, String> {
        match id {
            "open-folder" => {
                let dir = settings::load().download_folder();
                std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
                std::process::Command::new("explorer.exe").arg(&dir).spawn().map_err(|e| e.to_string())?;
                Ok(String::new())
            }
            _ => Err(format!("unknown action: {id}")),
        }
    }

    fn settings(&self) -> Vec<SettingField> {
        form(&settings::load())
    }

    fn set_setting(&self, id: &str, value: &str) -> Result<Vec<SettingField>, String> {
        let mut s = settings::load();
        settings::set(&mut s, id, value)?;
        settings::save(&s)?;
        Ok(form(&s))
    }
}

/// Sends the crate's events to the window. Call once from the app's setup.
pub fn start(app: &AppHandle) {
    let h = app.clone();
    Photos::global().set_sink(Arc::new(move |ev, v| {
        let _ = h.emit(ev, v);
    }));
}

#[tauri::command]
pub async fn photos_albums() -> Result<serde_json::Value, String> {
    Photos::global().albums().await
}

#[tauri::command]
pub async fn photos_list(album: Option<String>, offset: Option<u32>, limit: Option<u32>) -> Result<serde_json::Value, String> {
    Photos::global().list(album, offset.unwrap_or(0), limit.unwrap_or(200)).await
}

/// Raw JPEG bytes: the window makes a blob URL, no base64 on either side.
#[tauri::command]
pub async fn photos_thumb(id: String, modified: Option<i64>, px: Option<u32>, prefetch: Option<Vec<ThumbRef>>) -> Result<Response, String> {
    let b = Photos::global().thumb(id, modified, px.unwrap_or(256), prefetch.unwrap_or_default()).await?;
    Ok(Response::new(b))
}

#[tauri::command]
pub async fn photos_download(
    ids: Vec<String>,
    folder: Option<String>,
    heic_to_jpeg: Option<bool>,
    live_video: Option<bool>,
    edited: Option<bool>,
) -> Result<u64, String> {
    jobs::download(ids, DownloadOptions { folder, heic_to_jpeg, live_video, edited })
}

#[tauri::command]
pub async fn photos_upload(paths: Vec<String>, album: Option<String>) -> Result<u64, String> {
    jobs::upload(paths, album)
}

#[tauri::command]
pub fn photos_cancel(job: u64) -> bool {
    Photos::global().cancel(job)
}
