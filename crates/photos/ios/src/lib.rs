//! The "photos" service of the Tetherly iPhone app (`Sources/PhotosFeature` in tetherly-ios),
//! spoken over the data link. [`wire`] is the framing, [`rpc`] a request/reply connection over
//! one channel.
//!
//! Channels and ops (JSON `op` from the PC, `t` from the phone, `rid` pairs them):
//! - interactive: `hello`, `albums`, `list {album, offset, limit}`, `subscribe` (then
//!   `changed {inserted, removed, changed, albums, album_list, reset}` without a rid);
//! - interactive, version 2 (an older phone answers `error {code: "unknown"}`): `info {id}`
//!   answered by `info {name, size, lat?, lon?, place?, make?, model?, lens?, focal?, ...}`,
//!   `favorite {id, on}` by `favorite {fav}`, `create_album {title}` by `album {id, title}`;
//!   `albums` entries carry `cover {id, modified}` (the newest item);
//! - bulk, thumbnails: `thumb {id, px, prefetch}` answered by `thumb {w, h, px, data: true}` and
//!   one data frame; `cancel {rid}`. The phone renders visible ones first, newest first;
//! - bulk, one per download job: `original {id, edited, live, jpeg, meta_only, skip: {part: bytes}}`
//!   answered by `meta {parts}`, then per part `part {part, name, size, offset}`, data frames,
//!   `part_end {part, bytes}`, and `done`. `progress {part, phase: "icloud", fraction}` while an
//!   iCloud-only original downloads to the phone. One original at a time per channel;
//! - bulk, one per upload job: `upload {files: [{name, size, role}], album?, created?}` followed by
//!   every file's bytes in order, answered by `uploaded {id}`.
//!
//! Any op can be answered by `error {code, msg}` (`off`, `access`, `gone`, `cancelled`, `failed`).

pub mod rpc;
pub mod wire;

pub use rpc::{Reply, Rpc, RpcError};

pub const SERVICE: &str = "photos";

/// The photos jobs' runtime: channel readers, downloads and uploads (file I/O stays off the
/// link's own runtime).
pub fn rt() -> &'static tokio::runtime::Runtime {
    static RT: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("photos")
            .enable_all()
            .build()
            .expect("photos runtime")
    })
}
