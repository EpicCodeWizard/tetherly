//! Photos: the phone's photo library over the data link's `photos` service (`photos_windows`).
//! The row keeps change notices coming; the commands work with the row off too, opening their
//! channels on demand.
//!
//! Commands: `photos_albums` -> `[{id, title, kind, count}]`, `photos_list {album?, offset, limit}`
//! -> `{total, offset, items}`, `photos_thumb {id, modified?, px?, prefetch?: [{id, modified}]}`
//! -> JPEG bytes (raw IPC response), `photos_page_thumb {page, id, modified?, px?}` -> JPEG bytes
//! (`page` grows with each page the panel opens; a newer page cancels an older one's requests),
//! `photos_page_prefetch {page, items, px?}`, `photos_page_leave {page}`, `photos_download {ids, folder?, heicToJpeg?, liveVideo?,
//! edited?}` -> job id, `photos_upload {paths, album?}` -> job id, `photos_cancel {job}`,
//! `photos_info {id}` -> `{id, name, size, w, h, created, lat?, lon?, place?, make?, model?, lens?,
//! focal?, aperture?, exposure?, iso?, ...}`, `photos_favorite {id, on}` -> bool,
//! `photos_create_album {title}` -> `{id, title}`, `photos_open {id, modified?, h264?}` -> job id
//! (kind `view`: the original into the viewer cache, `item_done` carries `files`; `h264` asks for
//! videos as H.264 MP4 when the webview cannot decode HEVC), `photos_file {path}`
//! -> bytes of a viewer cache file, `photos_pick` -> picked paths (empty when cancelled),
//! `photos_reveal {path}` opens Explorer there.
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
            label: i18n::t("settings.feature.photos.folderLabel").into(),
            kind: "text".into(),
            value: s.folder.clone(),
            options: vec![],
            note: i18n::tf("settings.feature.photos.folderEmpty", &[("path", &settings::default_folder().display())]),
        },
        flag("heic_to_jpeg", i18n::t("settings.feature.photos.heicLabel"), s.heic_to_jpeg, i18n::t("settings.feature.photos.heicNote")),
        flag("live_video", i18n::t("settings.feature.photos.liveVideoLabel"), s.live_video, i18n::t("settings.feature.photos.liveVideoNote")),
        flag("edited", i18n::t("settings.feature.photos.editedLabel"), s.edited, i18n::t("settings.feature.photos.editedNote")),
    ]
}

impl Feature for PhotosFeature {
    fn spec(&self) -> Spec {
        Spec::new("photos", i18n::t("settings.featureGroup.clipboardFiles"), Kind::Toggle)
            .variant("photos", i18n::t("settings.feature.photos.label"), i18n::t("settings.feature.photos.note"))
            .call("open-folder", i18n::t("settings.feature.photos.openFolder"), None)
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

/// Nothing reaches the phone's photos before setup is complete.
fn setup_done() -> Result<(), String> {
    if bluetooth::gate::complete() { Ok(()) } else { Err(bluetooth::gate::held_text().into()) }
}

#[tauri::command]
pub async fn photos_albums() -> Result<serde_json::Value, String> {
    setup_done()?;
    Photos::global().albums().await
}

#[tauri::command]
pub async fn photos_list(album: Option<String>, offset: Option<u32>, limit: Option<u32>) -> Result<serde_json::Value, String> {
    setup_done()?;
    Photos::global().list(album, offset.unwrap_or(0), limit.unwrap_or(200)).await
}

/// Raw JPEG bytes: the window makes a blob URL, no base64 on either side.
#[tauri::command]
pub async fn photos_thumb(id: String, modified: Option<i64>, px: Option<u32>, prefetch: Option<Vec<ThumbRef>>) -> Result<Response, String> {
    let b = Photos::global().thumb(id, modified, px.unwrap_or(256), prefetch.unwrap_or_default()).await?;
    Ok(Response::new(b))
}

#[tauri::command]
pub async fn photos_page_thumb(page: u64, id: String, modified: Option<i64>, px: Option<u32>) -> Result<Response, String> {
    let b = Photos::global().page_thumb(page, id, modified, px.unwrap_or(256)).await?;
    Ok(Response::new(b))
}

/// Next page's thumbnails into the disk cache, stopped when the panel leaves `page`.
#[tauri::command]
pub fn photos_page_prefetch(page: u64, items: Vec<ThumbRef>, px: Option<u32>) {
    Photos::global().page_prefetch(page, items, px.unwrap_or(256));
}

#[tauri::command]
pub fn photos_page_leave(page: u64) {
    Photos::global().page_leave(page);
}

#[tauri::command]
pub async fn photos_download(
    ids: Vec<String>,
    folder: Option<String>,
    heic_to_jpeg: Option<bool>,
    live_video: Option<bool>,
    edited: Option<bool>,
) -> Result<u64, String> {
    setup_done()?;
    jobs::download(ids, DownloadOptions { folder, heic_to_jpeg, live_video, edited })
}

#[tauri::command]
pub async fn photos_upload(paths: Vec<String>, album: Option<String>) -> Result<u64, String> {
    setup_done()?;
    jobs::upload(paths, album)
}

#[tauri::command]
pub fn photos_cancel(job: u64) -> bool {
    Photos::global().cancel(job)
}

#[tauri::command]
pub async fn photos_info(id: String) -> Result<serde_json::Value, String> {
    Photos::global().info(id).await
}

#[tauri::command]
pub async fn photos_favorite(id: String, on: bool) -> Result<bool, String> {
    Photos::global().favorite(id, on).await
}

#[tauri::command]
pub async fn photos_create_album(title: String) -> Result<serde_json::Value, String> {
    Photos::global().create_album(title).await
}

#[tauri::command]
pub fn photos_open(id: String, modified: Option<i64>, h264: Option<bool>) -> Result<u64, String> {
    jobs::open_view(id, modified, h264.unwrap_or(false))
}

#[tauri::command]
pub async fn photos_file(path: String) -> Result<Response, String> {
    Ok(Response::new(jobs::view_file(path).await?))
}

/// The Windows file picker, owned by the calling window.
#[tauri::command]
pub async fn photos_pick(window: tauri::WebviewWindow) -> Result<Vec<String>, String> {
    let owner = window.hwnd().map(|h| h.0 as isize).unwrap_or(0);
    tauri::async_runtime::spawn_blocking(move || photos_windows::dialog::pick_media(owner))
        .await
        .map_err(|e| e.to_string())?
}

/// Explorer at a downloaded file (selected) or folder.
#[tauri::command]
pub fn photos_reveal(path: String) -> Result<(), String> {
    let p = std::path::PathBuf::from(&path);
    let mut c = std::process::Command::new("explorer.exe");
    if p.is_file() {
        c.arg(format!("/select,{}", p.display()));
    } else if p.is_dir() {
        c.arg(&p);
    } else {
        return Err(i18n::tf("photos.backend.notFound", &[("path", &path)]));
    }
    c.spawn().map(|_| ()).map_err(|e| e.to_string())
}
