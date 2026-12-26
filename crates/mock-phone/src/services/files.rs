//! The `files` service (TetherFS, `Sources/FilesCore`): every request of the protocol in
//! `files_ios::proto`, served from a folder of made-up files through the real `LocalFsBackend`
//! (reads, writes, renames, deletes, the tree walk and the watch). Each channel is a blocking
//! server thread on the channel's bytes.

use crate::data;
use crate::link::Accepted;
use crate::MockPhone;
use files_ios::backend::local_fs::LocalFsBackend;
use files_ios::backend::FsBackend;
use files_ios::error::{FsError, StatusCodes as _};
use files_ios::proto::{self, MsgType, Status};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Fills `dir` with the drive's made-up content (kept when it is there already).
pub fn populate(dir: &Path, seed: u64, many: usize, big_mb: u64) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let mark = dir.join(".mock-phone");
    if mark.exists() {
        return Ok(());
    }
    let docs = dir.join("Documents");
    std::fs::create_dir_all(docs.join("Notes"))?;
    std::fs::create_dir_all(docs.join("Receipts"))?;
    std::fs::create_dir_all(dir.join("Downloads"))?;
    std::fs::create_dir_all(dir.join("Many"))?;
    std::fs::create_dir_all(dir.join("Pictures"))?;
    std::fs::write(dir.join("hello.txt"), b"hello from the mock iPhone\n")?;
    for (i, n) in ["Groceries", "Ideas", "Packing list", "Recipes", "Meeting notes"].iter().enumerate() {
        std::fs::write(docs.join("Notes").join(format!("{n}.txt")), format!("{n}\n\n- made-up note {i}\n- nothing here is real\n"))?;
    }
    for i in 0..12 {
        std::fs::write(docs.join("Receipts").join(format!("receipt-{:03}.pdf", i + 1)), data::filler(seed + i, 20_000 + (i as usize) * 1500))?;
    }
    for i in 0..many {
        std::fs::write(dir.join("Many").join(format!("item_{i:04}.dat")), data::filler(seed + 1000 + i as u64, 512 + (i % 7) * 300))?;
    }
    for i in 0..24 {
        std::fs::write(dir.join("Pictures").join(format!("IMG_{:04}.JPG", 2000 + i)), data::jpeg(&format!("pic{i}"), 640, 480, 80))?;
    }
    std::fs::write(dir.join("Downloads").join("manual.pdf"), data::filler(seed + 7, 1_200_000))?;
    if big_mb > 0 {
        // in 4 MB pieces: no 64 MB buffer at once
        let mut f = std::fs::File::create(dir.join("big.bin"))?;
        let piece = data::filler(seed + 9, 4 << 20);
        let mut left = big_mb << 20;
        while left > 0 {
            let n = left.min(piece.len() as u64) as usize;
            f.write_all(&piece[..n])?;
            left -= n as u64;
        }
    }
    std::fs::write(mark, b"made-up files of the Tetherly mock phone\n")?;
    Ok(())
}

pub struct Files {
    pub root: PathBuf,
    backend: Arc<LocalFsBackend>,
    name: String,
    total: u64,
    free: u64,
}

impl Files {
    pub fn new(root: PathBuf, name: &str, total: u64, free: u64) -> Arc<Files> {
        let backend = Arc::new(LocalFsBackend::new(&root.to_string_lossy()));
        Arc::new(Files { root, backend, name: name.into(), total, free })
    }
}

pub fn handler(m: Arc<MockPhone>) -> impl Fn(Accepted) + Send + Sync {
    move |a: Accepted| {
        let f = m.files.clone();
        let io = tokio_util::io::SyncIoBridge::new(a.io);
        tokio::task::spawn_blocking(move || serve(io, &f));
    }
}

fn err_status<T>(r: &Result<T, FsError>) -> Status {
    match r {
        Ok(_) => Status::Ok,
        Err(e) => e.to_status(),
    }
}

type Signature = Option<(bool, Vec<(String, bool, u64, u64)>)>;

fn signature(b: &dyn FsBackend, path: &str) -> Signature {
    let e = b.stat(path).ok()?;
    if e.is_dir {
        let mut v: Vec<_> = b.enumerate(path).ok()?.into_iter().map(|e| (e.name, e.is_dir, e.size, e.modified)).collect();
        v.sort();
        Some((true, v))
    } else {
        Some((false, vec![(String::new(), false, e.size, e.modified)]))
    }
}

/// Answers once a watched path differs from what this connection last reported, or at the wait.
fn answer_watch(b: &dyn FsBackend, base: &mut HashMap<String, Signature>, p: &[u8]) -> Option<Vec<u8>> {
    let (_flags, wait, paths) = proto::decode_watch_request(p)?;
    base.retain(|k, _| paths.contains(k));
    for path in &paths {
        if !base.contains_key(path) {
            base.insert(path.clone(), signature(b, path));
        }
    }
    let wait = Duration::from_millis(wait.min(proto::WATCH_MAX_WAIT_MS) as u64);
    let t0 = std::time::Instant::now();
    let mut changes = Vec::new();
    loop {
        for (path, sig) in base.iter_mut() {
            let now = signature(b, path);
            if now != *sig {
                let kind = match &now {
                    None => 2,
                    Some((true, _)) => 0,
                    Some((false, _)) => 1,
                };
                changes.push(proto::WatchChange { kind, path: path.clone() });
                *sig = now;
            }
        }
        if !changes.is_empty() || t0.elapsed() >= wait {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Some(proto::encode_watch_response(Status::Ok, proto::WATCH_CAP_PUSH, 0, &changes))
}

/// The phone's pread path: header with the first 64 KB in one write, then 128 KB pieces.
fn write_like_phone<S: Write>(c: &mut S, reply: &[u8]) -> bool {
    let first = reply.len().min(proto::HEADER_SIZE + 8 + (64 << 10));
    if c.write_all(&reply[..first]).is_err() {
        return false;
    }
    reply[first..].chunks(128 << 10).all(|p| c.write_all(p).is_ok()) && c.flush().is_ok()
}

fn serve<S: Read + Write>(mut c: S, f: &Files) {
    let b: &dyn FsBackend = &*f.backend;
    let mut watched: HashMap<String, Signature> = HashMap::new();
    loop {
        let mut header = [0u8; proto::HEADER_SIZE];
        if c.read_exact(&mut header).is_err() || header[..4] != proto::MAGIC {
            break;
        }
        let mut payload = vec![0u8; proto::payload_len(&header) as usize];
        if c.read_exact(&mut payload).is_err() {
            break;
        }
        let p = &payload[..];
        let io = || proto::encode_error_response(Status::Io);
        let reply = match MsgType::from_u16(proto::msg_type(&header)) {
            Some(MsgType::ReqEnumerate) => match proto::decode_path(p) {
                Some(path) => {
                    let r = b.enumerate(&path);
                    proto::encode_enumerate_response(err_status(&r), r.as_deref().unwrap_or(&[]))
                }
                None => io(),
            },
            Some(MsgType::ReqStat) => match proto::decode_path(p) {
                Some(path) => {
                    let r = b.stat(&path);
                    proto::encode_stat_response(err_status(&r), &r.clone().unwrap_or_default())
                }
                None => io(),
            },
            Some(MsgType::ReqRead) => match proto::decode_read_request(p) {
                Some((path, off, len)) => {
                    let mut buf = vec![0u8; len as usize];
                    let r = match b.read_range(&path, off, &mut buf) {
                        Ok(n) => proto::encode_read_response(Status::Ok, &buf[..n]),
                        Err(e) => proto::encode_read_response(e.to_status(), &[]),
                    };
                    if !write_like_phone(&mut c, &r) {
                        break;
                    }
                    continue;
                }
                None => io(),
            },
            Some(MsgType::ReqEnumerateTree) => {
                let mut ok = true;
                if let Some(root) = proto::decode_path(p) {
                    let _ = b.enumerate_tree(&root, &mut |dir, entries, partial| {
                        let fr = proto::encode_tree_chunk(dir, entries, if partial { proto::CHUNK_FLAG_PARTIAL } else { 0 });
                        ok = c.write_all(&fr).is_ok();
                        ok
                    });
                }
                if !ok || c.write_all(&proto::encode_tree_end(Status::Ok, 0)).is_err() || c.flush().is_err() {
                    break;
                }
                continue;
            }
            Some(MsgType::ReqDeviceInfo) => proto::encode_device_info_response(Status::Ok, &f.name, f.total, f.free),
            Some(MsgType::ReqCreate) => match proto::decode_create_request(p) {
                Some((path, dir)) => proto::encode_write_response(err_status(&b.create_node(&path, dir)), 0),
                None => io(),
            },
            Some(MsgType::ReqWrite) => match proto::decode_write_request(p) {
                Some((path, off, data)) => match b.write_range(&path, off, data) {
                    Ok(n) => proto::encode_write_response(Status::Ok, n),
                    Err(e) => proto::encode_write_response(e.to_status(), 0),
                },
                None => io(),
            },
            Some(MsgType::ReqTruncate) => match proto::decode_truncate_request(p) {
                Some((path, size)) => proto::encode_write_response(err_status(&b.truncate(&path, size)), size),
                None => io(),
            },
            Some(MsgType::ReqDelete) => match proto::decode_path(p) {
                Some(path) => proto::encode_write_response(err_status(&b.remove_node(&path)), 0),
                None => io(),
            },
            Some(MsgType::ReqRename) => match proto::decode_rename_request(p) {
                Some((a, z)) => proto::encode_write_response(err_status(&b.rename_node(&a, &z)), 0),
                None => io(),
            },
            Some(MsgType::ReqSetAttr) => match proto::decode_set_attr_request(p) {
                Some((path, m, fl)) => proto::encode_write_response(err_status(&b.set_attr(&path, m, fl)), 0),
                None => io(),
            },
            Some(MsgType::ReqWatch) => answer_watch(b, &mut watched, p).unwrap_or_else(io),
            // no Wi-Fi side channel on the mock
            _ => io(),
        };
        if c.write_all(&reply).is_err() || c.flush().is_err() {
            break;
        }
    }
}
