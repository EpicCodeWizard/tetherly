//! Photos: the phone's photo library over the data link's `photos` service (`photos_windows`).
//! The row keeps change notices coming; the commands work with the row off too, opening their
//! channels on demand.
//!
//! Commands: `photos_albums` -> `[{id, title, kind, count}]`, `photos_list {album?, offset, limit}`
//! -> `{total, offset, items}`, `photos_thumb {id, modified?, px?, prefetch?: [{id, modified}]}`
//! -> JPEG bytes (raw IPC response), `photos_page_thumb {page, id, modified?, px?}` -> JPEG bytes
//! (`page` grows with each page the panel opens; a newer page cancels an older one's requests),
//! `photos_page_prefetch {page, items, px?}`, `photos_download {ids, folder?, heicToJpeg?, liveVideo?,
//! edited?}` -> job id, `photos_upload {paths, album?}` -> job id, `photos_cancel {job}`,
//! `photos_info {id}` -> `{id, name, size, w, h, created, lat?, lon?, place?, make?, model?, lens?,
//! focal?, aperture?, exposure?, iso?, ...}`, `photos_favorite {id, on}` -> bool,
//! `photos_create_album {title}` -> `{id, title}`, `photos_open {id, modified?, h264?}` -> job id
//! (kind `view`: the original into the viewer cache, `item_done` carries `files`; `h264` asks for
//! videos as H.264 MP4 when the viewer cannot decode HEVC), `photos_file {path}`
//! -> bytes of a viewer cache file, `photos_pick` -> picked paths (empty when cancelled),
//! `photos_reveal {path}` opens Explorer there.
//! Events: `photos://changed` (the phone's change notice, or `{reset: true}` after a reconnect)
//! and `photos://progress` (`{job, kind, state, index, count, done, failed, file?, bytes?, total?,
//! fraction?, error?}`; state `started`, `running`, `icloud`, `moved`, `saving`, `item_done`,
//! `item_error`, `finished`, `failed`, `cancelled`).

use crate::ui::App;
use std::sync::mpsc::Receiver;
use std::sync::Arc;

use photos_windows::api::{Photos, ThumbRef};
use photos_windows::jobs::{self, DownloadOptions};
use photos_windows::settings;
use tetherly_windows::Ctx;

use crate::feature::{CommandCall, Feature, Kind, Spec};

pub struct PhotosFeature;

impl Feature for PhotosFeature {
    fn spec(&self) -> Spec {
        Spec::new("photos", i18n::t("settings.featureGroup.clipboardFiles"), Kind::Toggle)
            .variant("photos", i18n::t("settings.feature.photos.label"), i18n::t("settings.feature.photos.note"))
            .call("open-folder", i18n::t("settings.feature.photos.openFolder"), None)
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
}

/// Sends the crate's events to the window. Call once from the app's setup.
pub fn start(app: &App) {
    let h = app.clone();
    Photos::global().set_sink(Arc::new(move |ev, v| {
        let _ = h.emit(ev, v);
    }));
}

/// Nothing reaches the phone's photos before setup is complete.
fn setup_done() -> Result<(), String> {
    if bluetooth::gate::complete() { Ok(()) } else { Err(bluetooth::gate::held_text().into()) }
}

pub async fn photos_albums() -> Result<serde_json::Value, String> {
    setup_done()?;
    Photos::global().albums().await
}

pub async fn photos_list(album: Option<String>, offset: Option<u32>, limit: Option<u32>) -> Result<serde_json::Value, String> {
    setup_done()?;
    Photos::global().list(album, offset.unwrap_or(0), limit.unwrap_or(200)).await
}

/// Raw JPEG bytes: the shell hands them over as they are.
pub async fn photos_thumb(id: String, modified: Option<i64>, px: Option<u32>, prefetch: Option<Vec<ThumbRef>>) -> Result<Vec<u8>, String> {
    let b = Photos::global().thumb(id, modified, px.unwrap_or(256), prefetch.unwrap_or_default()).await?;
    Ok(b)
}

pub async fn photos_page_thumb(page: u64, id: String, modified: Option<i64>, px: Option<u32>) -> Result<Vec<u8>, String> {
    let b = Photos::global().page_thumb(page, id, modified, px.unwrap_or(256)).await?;
    Ok(b)
}

/// Next page's thumbnails into the disk cache, stopped when the panel leaves `page`.
pub fn photos_page_prefetch(page: u64, items: Vec<ThumbRef>, px: Option<u32>) {
    Photos::global().page_prefetch(page, items, px.unwrap_or(256));
}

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

pub async fn photos_upload(paths: Vec<String>, album: Option<String>) -> Result<u64, String> {
    setup_done()?;
    jobs::upload(paths, album)
}

pub fn photos_cancel(job: u64) -> bool {
    Photos::global().cancel(job)
}

pub async fn photos_info(id: String) -> Result<serde_json::Value, String> {
    Photos::global().info(id).await
}

pub async fn photos_favorite(id: String, on: bool) -> Result<bool, String> {
    Photos::global().favorite(id, on).await
}

pub async fn photos_create_album(title: String) -> Result<serde_json::Value, String> {
    Photos::global().create_album(title).await
}

pub fn photos_open(id: String, modified: Option<i64>, h264: Option<bool>) -> Result<u64, String> {
    jobs::open_view(id, modified, h264.unwrap_or(false))
}

pub async fn photos_file(path: String) -> Result<Vec<u8>, String> {
    jobs::view_file(path).await
}

/// The Windows file picker, owned by the calling window (`owner` its HWND, 0 for none).
pub async fn photos_pick(owner: isize) -> Result<Vec<String>, String> {
    crate::rt::spawn_blocking(move || photos_windows::dialog::pick_media(owner))
        .await
        .map_err(|e| e.to_string())?
}

/// Explorer at a downloaded file (selected) or folder.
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
