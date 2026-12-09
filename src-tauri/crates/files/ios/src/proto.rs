//! TetherFS wire protocol (TFS1 frames). Must match the phone and the volume DLL's
//! copy byte for byte; the golden vectors pin it.

pub const MAGIC: [u8; 4] = *b"TFS1";
pub const VERSION: u16 = 1;
pub const HEADER_SIZE: usize = 16;

#[repr(u16)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MsgType {
    ReqEnumerate = 1,
    ReqStat = 2,
    ReqRead = 3,
    ReqEnumerateTree = 4,
    ReqDeviceInfo = 5,
    ReqCreate = 6,
    ReqWrite = 7,
    ReqTruncate = 8,
    ReqDelete = 9,
    ReqRename = 0x0A,
    ReqSetAttr = 0x0B,
    ReqIcon = 0x0C,
    /// Cable only.
    ReqLinkInfo = 0x0D,
    /// An app that predates it closes the connection.
    ReqWatch = 0x0E,
    RespEnumerate = 0x81,
    RespStat = 0x82,
    RespRead = 0x83,
    RespTreeChunk = 0x84,
    RespTreeEnd = 0x85,
    RespDeviceInfo = 0x86,
    RespWrite = 0x87,
    RespIcon = 0x88,
    RespLinkInfo = 0x89,
    RespWatch = 0x8A,
    RespError = 0xFF,
}

impl MsgType {
    pub fn from_u16(v: u16) -> Option<Self> {
        use MsgType::*;
        Some(match v {
            1 => ReqEnumerate,
            2 => ReqStat,
            3 => ReqRead,
            4 => ReqEnumerateTree,
            5 => ReqDeviceInfo,
            6 => ReqCreate,
            7 => ReqWrite,
            8 => ReqTruncate,
            9 => ReqDelete,
            0x0A => ReqRename,
            0x0B => ReqSetAttr,
            0x0C => ReqIcon,
            0x0D => ReqLinkInfo,
            0x0E => ReqWatch,
            0x81 => RespEnumerate,
            0x82 => RespStat,
            0x83 => RespRead,
            0x84 => RespTreeChunk,
            0x85 => RespTreeEnd,
            0x86 => RespDeviceInfo,
            0x87 => RespWrite,
            0x88 => RespIcon,
            0x89 => RespLinkInfo,
            0x8A => RespWatch,
            0xFF => RespError,
            _ => return None,
        })
    }
}

pub const CREATE_FLAG_DIRECTORY: u8 = 0x01;
pub const SET_ATTR_FLAG_READ_ONLY: u8 = 0x01;
pub const SET_ATTR_FLAG_WRITABLE: u8 = 0x02;
pub const CHUNK_FLAG_PARTIAL: u8 = 0x01;
pub const TREE_END_FLAG_PARTIAL: u8 = 0x01;
pub const LINK_PREFER_WIRELESS: u8 = 0x01;
pub const LINK_WIRELESS_ON: u8 = 0x02;
pub const WATCH_CAP_PUSH: u32 = 0x01;
/// More changed than listed; re-list every watched folder.
pub const WATCH_FLAG_OVERFLOW: u32 = 0x01;
pub const WATCH_MAX_PATHS: usize = 512;
pub const WATCH_MAX_WAIT_MS: u32 = 5000;

/// `kind`: 0 folder entries, 1 file content or attributes, 2 deleted or renamed away.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatchChange {
    pub kind: u8,
    pub path: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WatchResponse {
    pub status: u32,
    pub caps: u32,
    pub flags: u32,
    pub changes: Vec<WatchChange>,
}

/// Unknown values decode to `Io`.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Ok = 0,
    NotFound = 1,
    AccessDenied = 2,
    NotConnected = 3,
    Io = 4,
}

impl Status {
    pub fn from_u32(v: u32) -> Self {
        match v {
            0 => Status::Ok,
            1 => Status::NotFound,
            2 => Status::AccessDenied,
            3 => Status::NotConnected,
            _ => Status::Io,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub read_only: bool,
    pub hidden: bool,
    pub symlink_target: String,
    pub size: u64,
    pub created: u64,
    pub modified: u64,
    pub accessed: u64,
    pub changed: u64,
}

const MAX_NAME_BYTES: usize = 1024;
const MAX_TARGET_BYTES: usize = 8192;
const MIN_ENTRY_BYTES: usize = 49;
const MAX_RESERVE_ENTRIES: usize = 65536;

fn bounded_entry_reserve(count: u32, remaining: usize) -> usize {
    (count as usize).min(remaining / MIN_ENTRY_BYTES).min(MAX_RESERVE_ENTRIES)
}

#[derive(Default)]
struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }
    fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn str(&mut self, s: &str) {
        self.u32(s.len() as u32);
        self.buf.extend_from_slice(s.as_bytes());
    }
    fn bytes(&mut self, b: &[u8]) {
        self.buf.extend_from_slice(b);
    }
    fn entry(&mut self, e: &Entry) {
        self.str(&e.name);
        let mut flags = 0u8;
        if e.is_dir {
            flags |= 0x01;
        }
        if e.is_symlink {
            flags |= 0x02;
        }
        if e.read_only {
            flags |= 0x04;
        }
        if e.hidden {
            flags |= 0x08;
        }
        self.u8(flags);
        self.str(&e.symlink_target);
        self.u64(e.size);
        self.u64(e.created);
        self.u64(e.modified);
        self.u64(e.accessed);
        self.u64(e.changed);
    }
}

pub struct Reader<'a> {
    p: &'a [u8],
}

impl<'a> Reader<'a> {
    pub fn new(p: &'a [u8]) -> Self {
        Reader { p }
    }
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if n > self.p.len() {
            return None;
        }
        let (a, b) = self.p.split_at(n);
        self.p = b;
        Some(a)
    }
    pub fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }
    pub fn u16(&mut self) -> Option<u16> {
        self.take(2).map(|b| u16::from_le_bytes([b[0], b[1]]))
    }
    pub fn u32(&mut self) -> Option<u32> {
        self.take(4).map(|b| u32::from_le_bytes(b.try_into().unwrap()))
    }
    pub fn u64(&mut self) -> Option<u64> {
        self.take(8).map(|b| u64::from_le_bytes(b.try_into().unwrap()))
    }
    /// Unvalidated; the lossy conversion to UTF-16 happens at the volume boundary.
    pub fn str_bytes(&mut self) -> Option<&'a [u8]> {
        let n = self.u32()? as usize;
        self.take(n)
    }
    pub fn str(&mut self) -> Option<String> {
        self.str_bytes().map(|b| String::from_utf8_lossy(b).into_owned())
    }
    pub fn rest(&mut self) -> &'a [u8] {
        std::mem::take(&mut self.p)
    }
    pub fn remaining(&self) -> usize {
        self.p.len()
    }
    fn entry(&mut self) -> Option<Entry> {
        let name = self.str_bytes()?;
        if name.len() > MAX_NAME_BYTES {
            return None;
        }
        let flags = self.u8()?;
        let target = self.str_bytes()?;
        if target.len() > MAX_TARGET_BYTES {
            return None;
        }
        Some(Entry {
            name: String::from_utf8_lossy(name).into_owned(),
            is_dir: flags & 0x01 != 0,
            is_symlink: flags & 0x02 != 0,
            read_only: flags & 0x04 != 0,
            hidden: flags & 0x08 != 0,
            symlink_target: String::from_utf8_lossy(target).into_owned(),
            size: self.u64()?,
            created: self.u64()?,
            modified: self.u64()?,
            accessed: self.u64()?,
            changed: self.u64()?,
        })
    }
    fn entries(&mut self, count: u32) -> Option<Vec<Entry>> {
        let mut out = Vec::with_capacity(bounded_entry_reserve(count, self.remaining()));
        for _ in 0..count {
            out.push(self.entry()?);
        }
        Some(out)
    }
}

pub fn header(ty: MsgType, payload_len: u32) -> [u8; HEADER_SIZE] {
    let mut h = [0u8; HEADER_SIZE];
    h[..4].copy_from_slice(&MAGIC);
    h[4..6].copy_from_slice(&VERSION.to_le_bytes());
    h[6..8].copy_from_slice(&(ty as u16).to_le_bytes());
    h[12..16].copy_from_slice(&payload_len.to_le_bytes());
    h
}

fn frame(ty: MsgType, w: Writer) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_SIZE + w.buf.len());
    out.extend_from_slice(&header(ty, w.buf.len() as u32));
    out.extend_from_slice(&w.buf);
    out
}

fn path_only(ty: MsgType, path: &str) -> Vec<u8> {
    let mut w = Writer::default();
    w.str(path);
    frame(ty, w)
}

pub fn encode_enumerate_request(path: &str) -> Vec<u8> {
    path_only(MsgType::ReqEnumerate, path)
}
pub fn encode_stat_request(path: &str) -> Vec<u8> {
    path_only(MsgType::ReqStat, path)
}
pub fn encode_read_request(path: &str, offset: u64, length: u32) -> Vec<u8> {
    let mut w = Writer::default();
    w.str(path);
    w.u64(offset);
    w.u32(length);
    frame(MsgType::ReqRead, w)
}
pub fn encode_enumerate_tree_request(root: &str) -> Vec<u8> {
    path_only(MsgType::ReqEnumerateTree, root)
}
pub fn encode_device_info_request() -> Vec<u8> {
    frame(MsgType::ReqDeviceInfo, Writer::default())
}
pub fn encode_link_info_request() -> Vec<u8> {
    frame(MsgType::ReqLinkInfo, Writer::default())
}
pub fn encode_create_request(path: &str, directory: bool) -> Vec<u8> {
    let mut w = Writer::default();
    w.str(path);
    w.u8(if directory { CREATE_FLAG_DIRECTORY } else { 0 });
    frame(MsgType::ReqCreate, w)
}
/// Without the data, so the caller's bytes go out uncopied right after it.
pub fn encode_write_request_prefix(path: &str, offset: u64, length: u32) -> Vec<u8> {
    let mut w = Writer::default();
    w.str(path);
    w.u64(offset);
    w.u32(length);
    let mut out = Vec::with_capacity(HEADER_SIZE + w.buf.len());
    out.extend_from_slice(&header(MsgType::ReqWrite, w.buf.len() as u32 + length));
    out.extend_from_slice(&w.buf);
    out
}
pub fn encode_write_request(path: &str, offset: u64, data: &[u8]) -> Vec<u8> {
    let mut w = Writer::default();
    w.str(path);
    w.u64(offset);
    w.u32(data.len() as u32);
    w.bytes(data);
    frame(MsgType::ReqWrite, w)
}
pub fn encode_truncate_request(path: &str, size: u64) -> Vec<u8> {
    let mut w = Writer::default();
    w.str(path);
    w.u64(size);
    frame(MsgType::ReqTruncate, w)
}
pub fn encode_delete_request(path: &str) -> Vec<u8> {
    path_only(MsgType::ReqDelete, path)
}
pub fn encode_rename_request(from: &str, to: &str) -> Vec<u8> {
    let mut w = Writer::default();
    w.str(from);
    w.str(to);
    frame(MsgType::ReqRename, w)
}
pub fn encode_set_attr_request(path: &str, modified: u64, flags: u8) -> Vec<u8> {
    let mut w = Writer::default();
    w.str(path);
    w.u64(modified);
    w.u8(flags);
    frame(MsgType::ReqSetAttr, w)
}
pub fn encode_icon_request(path: &str) -> Vec<u8> {
    path_only(MsgType::ReqIcon, path)
}

pub fn encode_enumerate_response(status: Status, entries: &[Entry]) -> Vec<u8> {
    let mut w = Writer::default();
    w.u32(status as u32);
    w.u32(entries.len() as u32);
    for e in entries {
        w.entry(e);
    }
    frame(MsgType::RespEnumerate, w)
}
pub fn encode_stat_response(status: Status, entry: &Entry) -> Vec<u8> {
    let mut w = Writer::default();
    w.u32(status as u32);
    w.entry(entry);
    frame(MsgType::RespStat, w)
}
pub fn encode_read_response(status: Status, data: &[u8]) -> Vec<u8> {
    let mut w = Writer::default();
    w.u32(status as u32);
    w.u32(data.len() as u32);
    w.bytes(data);
    frame(MsgType::RespRead, w)
}
pub fn encode_tree_chunk(dir: &str, entries: &[Entry], chunk_flags: u8) -> Vec<u8> {
    let mut w = Writer::default();
    w.str(dir);
    w.u8(chunk_flags);
    w.u32(entries.len() as u32);
    for e in entries {
        w.entry(e);
    }
    frame(MsgType::RespTreeChunk, w)
}
pub fn encode_tree_end(status: Status, end_flags: u8) -> Vec<u8> {
    let mut w = Writer::default();
    w.u32(status as u32);
    w.u8(end_flags);
    frame(MsgType::RespTreeEnd, w)
}
pub fn encode_device_info_response(status: Status, name: &str, total: u64, free: u64) -> Vec<u8> {
    let mut w = Writer::default();
    w.u32(status as u32);
    w.str(name);
    w.u64(total);
    w.u64(free);
    frame(MsgType::RespDeviceInfo, w)
}
pub fn encode_write_response(status: Status, value: u64) -> Vec<u8> {
    let mut w = Writer::default();
    w.u32(status as u32);
    w.u64(value);
    frame(MsgType::RespWrite, w)
}
pub fn encode_icon_response(status: Status, icon_class: u32, png: &[u8]) -> Vec<u8> {
    let mut w = Writer::default();
    w.u32(status as u32);
    w.u32(icon_class);
    w.u32(png.len() as u32);
    w.bytes(png);
    frame(MsgType::RespIcon, w)
}
pub fn encode_error_response(status: Status) -> Vec<u8> {
    let mut w = Writer::default();
    w.u32(status as u32);
    frame(MsgType::RespError, w)
}
pub fn encode_watch_request(flags: u32, wait_ms: u32, paths: &[String]) -> Vec<u8> {
    let mut w = Writer::default();
    w.u32(flags);
    w.u32(wait_ms);
    let n = paths.len().min(WATCH_MAX_PATHS);
    w.u32(n as u32);
    for p in &paths[..n] {
        w.str(p);
    }
    frame(MsgType::ReqWatch, w)
}
pub fn decode_watch_request(p: &[u8]) -> Option<(u32, u32, Vec<String>)> {
    let mut r = Reader::new(p);
    let flags = r.u32()?;
    let wait = r.u32()?;
    let n = r.u32()? as usize;
    if n > WATCH_MAX_PATHS {
        return None;
    }
    let mut paths = Vec::with_capacity(n.min(r.remaining() / 4));
    for _ in 0..n {
        paths.push(r.str()?);
    }
    Some((flags, wait, paths))
}
pub fn encode_watch_response(status: Status, caps: u32, flags: u32, changes: &[WatchChange]) -> Vec<u8> {
    let mut w = Writer::default();
    w.u32(status as u32);
    w.u32(caps);
    w.u32(flags);
    let n = changes.len().min(WATCH_MAX_PATHS);
    w.u32(n as u32);
    for c in &changes[..n] {
        w.u8(c.kind);
        w.str(&c.path);
    }
    frame(MsgType::RespWatch, w)
}
pub fn decode_watch_response(p: &[u8]) -> Option<WatchResponse> {
    let mut r = Reader::new(p);
    let status = r.u32()?;
    let caps = r.u32()?;
    let flags = r.u32()?;
    let n = r.u32()? as usize;
    if n > WATCH_MAX_PATHS {
        return None;
    }
    let mut changes = Vec::with_capacity(n.min(r.remaining() / 5));
    for _ in 0..n {
        let kind = r.u8()?;
        changes.push(WatchChange { kind, path: r.str()? });
    }
    Some(WatchResponse { status, caps, flags, changes })
}

/// The phone sends this; used by the loopback fake phone.
pub fn encode_link_info_response(
    status: Status,
    flags: u8,
    port: u16,
    secret: &[u8],
    addresses: &[String],
) -> Vec<u8> {
    let mut w = Writer::default();
    w.u32(status as u32);
    w.u8(flags);
    w.u16(port);
    w.u32(secret.len() as u32);
    w.bytes(secret);
    w.u32(addresses.len() as u32);
    for a in addresses {
        w.str(a);
    }
    frame(MsgType::RespLinkInfo, w)
}

/// Returns the raw type (unknown types are the caller's problem) and the payload.
pub fn parse_header(buf: &[u8]) -> Option<(u16, &[u8])> {
    if buf.len() < HEADER_SIZE || buf[..4] != MAGIC {
        return None;
    }
    if u16::from_le_bytes([buf[4], buf[5]]) != VERSION {
        return None;
    }
    let ty = u16::from_le_bytes([buf[6], buf[7]]);
    let len = u32::from_le_bytes(buf[12..16].try_into().unwrap()) as usize;
    if HEADER_SIZE + len > buf.len() {
        return None;
    }
    Some((ty, &buf[HEADER_SIZE..HEADER_SIZE + len]))
}

pub fn payload_len(header: &[u8]) -> u32 {
    u32::from_le_bytes(header[12..16].try_into().unwrap())
}
pub fn msg_type(header: &[u8]) -> u16 {
    u16::from_le_bytes([header[6], header[7]])
}

pub fn decode_path(p: &[u8]) -> Option<String> {
    Reader::new(p).str()
}
pub fn decode_read_request(p: &[u8]) -> Option<(String, u64, u32)> {
    let mut r = Reader::new(p);
    Some((r.str()?, r.u64()?, r.u32()?))
}
pub fn decode_enumerate_response(p: &[u8]) -> Option<(Status, Vec<Entry>)> {
    let mut r = Reader::new(p);
    let s = Status::from_u32(r.u32()?);
    let count = r.u32()?;
    Some((s, r.entries(count)?))
}
pub fn decode_stat_response(p: &[u8]) -> Option<(Status, Entry)> {
    let mut r = Reader::new(p);
    let s = Status::from_u32(r.u32()?);
    Some((s, r.entry()?))
}
pub fn decode_read_response(p: &[u8]) -> Option<(Status, &[u8])> {
    let mut r = Reader::new(p);
    let s = Status::from_u32(r.u32()?);
    let n = r.u32()? as usize;
    let data = r.rest();
    (data.len() == n).then_some((s, data))
}
pub fn decode_error_response(p: &[u8]) -> Option<Status> {
    Reader::new(p).u32().map(Status::from_u32)
}
pub fn decode_tree_chunk(p: &[u8]) -> Option<(String, u8, Vec<Entry>)> {
    let mut r = Reader::new(p);
    let dir = r.str()?;
    let flags = r.u8()?;
    let count = r.u32()?;
    Some((dir, flags, r.entries(count)?))
}
pub fn decode_tree_end(p: &[u8]) -> Option<(Status, u8)> {
    let mut r = Reader::new(p);
    Some((Status::from_u32(r.u32()?), r.u8()?))
}
pub fn decode_device_info_response(p: &[u8]) -> Option<(Status, String, u64, u64)> {
    let mut r = Reader::new(p);
    Some((Status::from_u32(r.u32()?), r.str()?, r.u64()?, r.u64()?))
}
pub fn decode_create_request(p: &[u8]) -> Option<(String, bool)> {
    let mut r = Reader::new(p);
    Some((r.str()?, r.u8()? & CREATE_FLAG_DIRECTORY != 0))
}
pub fn decode_write_request(p: &[u8]) -> Option<(String, u64, &[u8])> {
    let mut r = Reader::new(p);
    let path = r.str()?;
    let off = r.u64()?;
    let n = r.u32()? as usize;
    let data = r.rest();
    (data.len() == n).then_some((path, off, data))
}
pub fn decode_truncate_request(p: &[u8]) -> Option<(String, u64)> {
    let mut r = Reader::new(p);
    Some((r.str()?, r.u64()?))
}
pub fn decode_rename_request(p: &[u8]) -> Option<(String, String)> {
    let mut r = Reader::new(p);
    Some((r.str()?, r.str()?))
}
pub fn decode_set_attr_request(p: &[u8]) -> Option<(String, u64, u8)> {
    let mut r = Reader::new(p);
    Some((r.str()?, r.u64()?, r.u8()?))
}
pub fn decode_write_response(p: &[u8]) -> Option<(Status, u64)> {
    let mut r = Reader::new(p);
    Some((Status::from_u32(r.u32()?), r.u64()?))
}
pub fn decode_icon_response(p: &[u8]) -> Option<(Status, u32, &[u8])> {
    let mut r = Reader::new(p);
    let s = Status::from_u32(r.u32()?);
    let class = r.u32()?;
    let n = r.u32()? as usize;
    let png = r.rest();
    (png.len() == n).then_some((s, class, png))
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LinkInfoResponse {
    pub status: u32,
    pub flags: u8,
    pub port: u16,
    pub secret: Vec<u8>,
    pub addresses: Vec<String>,
}

pub fn decode_link_info_response(p: &[u8]) -> Option<LinkInfoResponse> {
    let mut r = Reader::new(p);
    let status = r.u32()?;
    let flags = r.u8()?;
    let port = r.u16()?;
    let n = r.u32()? as usize;
    if n > 64 || n > r.remaining() {
        return None;
    }
    let secret = r.take(n)?.to_vec();
    let count = r.u32()?;
    if count > 64 {
        return None;
    }
    let mut addresses = Vec::new();
    for _ in 0..count {
        let a = r.str_bytes()?;
        if a.len() > 64 {
            return None;
        }
        addresses.push(String::from_utf8_lossy(a).into_owned());
    }
    Some(LinkInfoResponse { status, flags, port, secret, addresses })
}

#[cfg(test)]
mod tests {
    use super::*;

    const CREATED: u64 = 0x0000000100000002;
    const MODIFIED: u64 = 0x0000000300000004;
    const ACCESSED: u64 = 0x0000000500000006;
    const CHANGED: u64 = 0x0000000700000008;

    fn times(mut e: Entry) -> Entry {
        e.created = CREATED;
        e.modified = MODIFIED;
        e.accessed = ACCESSED;
        e.changed = CHANGED;
        e
    }

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    /// The inputs the reference encoder used to produce tetherfs_vectors.json.
    fn build_vectors() -> Vec<(&'static str, String)> {
        let photo = times(Entry {
            name: "photo.jpg".into(),
            size: 123456,
            read_only: true,
            hidden: true,
            ..Default::default()
        });
        let unicode = times(Entry { name: "caf\u{e9}.txt".into(), size: 7, ..Default::default() });
        let var = times(Entry {
            name: "var".into(),
            is_dir: true,
            is_symlink: true,
            symlink_target: "/private/var".into(),
            ..Default::default()
        });
        let readme = times(Entry { name: "README".into(), size: 42, read_only: true, ..Default::default() });
        let blob: Vec<u8> = (0..16).collect();
        let dir_a = times(Entry { name: "a".into(), is_dir: true, ..Default::default() });
        let file_f = times(Entry { name: "f.txt".into(), size: 5, ..Default::default() });
        let inner = times(Entry { name: "inner.bin".into(), size: 3, ..Default::default() });
        vec![
            ("req_enumerate", hex(&encode_enumerate_request("/private/var"))),
            ("req_stat", hex(&encode_stat_request("/private/var/log"))),
            ("req_read", hex(&encode_read_request("/a/b.bin", 0x0123456789ABCDEF, 65536))),
            ("resp_enumerate", hex(&encode_enumerate_response(Status::Ok, &[photo, unicode, var]))),
            ("resp_stat", hex(&encode_stat_response(Status::Ok, &readme))),
            ("resp_read", hex(&encode_read_response(Status::Ok, &blob))),
            ("resp_error", hex(&encode_error_response(Status::NotFound))),
            ("req_enumerate_tree", hex(&encode_enumerate_tree_request("/"))),
            ("tree_chunk_root", hex(&encode_tree_chunk("/", &[dir_a, file_f], 0))),
            ("tree_chunk_a", hex(&encode_tree_chunk("/a", &[inner], 0))),
            ("tree_end", hex(&encode_tree_end(Status::Ok, 0))),
            ("req_device_info", hex(&encode_device_info_request())),
            (
                "resp_device_info",
                hex(&encode_device_info_response(Status::Ok, "iPhone-Sim", 0x2000000000, 0x1000000000)),
            ),
            ("req_create", hex(&encode_create_request("/x", true))),
            ("req_write", hex(&encode_write_request("/x", 0, b"ABCD"))),
            ("req_truncate", hex(&encode_truncate_request("/x", 10))),
            ("req_delete", hex(&encode_delete_request("/x"))),
            ("req_rename", hex(&encode_rename_request("/x", "/y"))),
            ("req_setattr", hex(&encode_set_attr_request("/x", 0, SET_ATTR_FLAG_WRITABLE))),
            ("resp_write", hex(&encode_write_response(Status::Ok, 4))),
            ("req_icon", hex(&encode_icon_request("/Tether-Libraries/Photos"))),
            ("resp_icon", hex(&encode_icon_response(Status::Ok, 24, &[]))),
        ]
    }

    /// The file is a flat "key": "hex" list, one per line.
    fn load_vectors() -> Vec<(String, String)> {
        let text = include_str!("../../../tests/data/files/tetherfs_vectors.json");
        let mut out = Vec::new();
        for line in text.lines() {
            let parts: Vec<&str> = line.split('"').collect();
            if parts.len() >= 4 {
                out.push((parts[1].to_string(), parts[3].to_string()));
            }
        }
        out
    }

    #[test]
    fn golden_vectors_match() {
        let stored = load_vectors();
        let produced = build_vectors();
        assert_eq!(stored.len(), produced.len());
        for (name, hexv) in &produced {
            let (_, want) = stored.iter().find(|(k, _)| k == name).unwrap_or_else(|| panic!("missing {name}"));
            assert_eq!(want, hexv, "vector {name}");
        }
    }

    #[test]
    fn golden_vectors_decode() {
        for (name, h) in load_vectors() {
            let bytes: Vec<u8> = (0..h.len()).step_by(2).map(|i| u8::from_str_radix(&h[i..i + 2], 16).unwrap()).collect();
            let (ty, p) = parse_header(&bytes).unwrap_or_else(|| panic!("{name} header"));
            let ok = match MsgType::from_u16(ty).unwrap() {
                MsgType::RespEnumerate => decode_enumerate_response(p).map(|(_, e)| e.len() == 3).unwrap(),
                MsgType::RespStat => decode_stat_response(p).is_some(),
                MsgType::RespRead => decode_read_response(p).map(|(_, d)| d.len() == 16).unwrap(),
                MsgType::RespTreeChunk => decode_tree_chunk(p).is_some(),
                MsgType::RespTreeEnd => decode_tree_end(p).is_some(),
                MsgType::RespDeviceInfo => decode_device_info_response(p).map(|v| v.1 == "iPhone-Sim").unwrap(),
                MsgType::RespWrite => decode_write_response(p) == Some((Status::Ok, 4)),
                MsgType::RespIcon => decode_icon_response(p).map(|v| v.1 == 24).unwrap(),
                MsgType::RespError => decode_error_response(p) == Some(Status::NotFound),
                MsgType::ReqWrite => decode_write_request(p).map(|v| v.2 == b"ABCD").unwrap(),
                MsgType::ReqRename => decode_rename_request(p).is_some(),
                MsgType::ReqSetAttr => decode_set_attr_request(p).is_some(),
                MsgType::ReqRead => decode_read_request(p).map(|v| v.1 == 0x0123456789ABCDEF).unwrap(),
                MsgType::ReqCreate => decode_create_request(p).map(|v| v.1).unwrap(),
                MsgType::ReqTruncate => decode_truncate_request(p).map(|v| v.1 == 10).unwrap(),
                _ => true,
            };
            assert!(ok, "{name}");
        }
    }

    #[test]
    fn enumerate_request_example_from_protocol_md() {
        let b = encode_enumerate_request("/private/var");
        assert_eq!(&b[..16], &[0x54, 0x46, 0x53, 0x31, 1, 0, 1, 0, 0, 0, 0, 0, 0x10, 0, 0, 0]);
        let (ty, p) = parse_header(&b).unwrap();
        assert_eq!(ty, 1);
        assert_eq!(decode_path(p).unwrap(), "/private/var");
    }

    #[test]
    fn write_prefix_plus_data_equals_full_write() {
        let data = vec![7u8; 1000];
        let mut a = encode_write_request_prefix("/f", 42, data.len() as u32);
        a.extend_from_slice(&data);
        assert_eq!(a, encode_write_request("/f", 42, &data));
    }

    #[test]
    fn rejects_bad_magic_and_truncation() {
        let mut b = encode_stat_request("/x");
        assert!(parse_header(&b[..10]).is_none());
        assert!(parse_header(&b[..b.len() - 1]).is_none());
        b[0] = b'X';
        assert!(parse_header(&b).is_none());
        let mut v = encode_stat_request("/x");
        v[4] = 2;
        assert!(parse_header(&v).is_none());
    }

    #[test]
    fn bounds_entry_name_length() {
        let long = Entry { name: "n".repeat(MAX_NAME_BYTES + 1), ..Default::default() };
        let b = encode_enumerate_response(Status::Ok, &[long]);
        let (_, p) = parse_header(&b).unwrap();
        assert!(decode_enumerate_response(p).is_none());
        let ok = Entry { name: "n".repeat(MAX_NAME_BYTES), ..Default::default() };
        let b = encode_enumerate_response(Status::Ok, &[ok]);
        let (_, p) = parse_header(&b).unwrap();
        assert!(decode_enumerate_response(p).is_some());
    }

    #[test]
    fn rejects_oversized_entry_count() {
        let mut w = Writer::default();
        w.u32(0);
        w.u32(0xFFFF_FFFF);
        let b = frame(MsgType::RespEnumerate, w);
        let (_, p) = parse_header(&b).unwrap();
        assert!(decode_enumerate_response(p).is_none());
    }

    #[test]
    fn link_info_round_trip_and_limits() {
        let secret: Vec<u8> = (0..32).collect();
        let addrs = vec!["192.168.1.5".to_string(), "172.20.10.2".to_string()];
        let b = encode_link_info_response(Status::Ok, LINK_WIRELESS_ON | LINK_PREFER_WIRELESS, 7201, &secret, &addrs);
        let (ty, p) = parse_header(&b).unwrap();
        assert_eq!(ty, MsgType::RespLinkInfo as u16);
        let li = decode_link_info_response(p).unwrap();
        assert_eq!(li.port, 7201);
        assert_eq!(li.secret, secret);
        assert_eq!(li.addresses, addrs);
        let big = vec![0u8; 65];
        let b = encode_link_info_response(Status::Ok, 0, 1, &big, &[]);
        assert!(decode_link_info_response(parse_header(&b).unwrap().1).is_none());
    }

    #[test]
    fn round_trips() {
        let e = times(Entry { name: "x".into(), is_symlink: true, symlink_target: "../y".into(), ..Default::default() });
        let b = encode_tree_chunk("/d", std::slice::from_ref(&e), CHUNK_FLAG_PARTIAL);
        let (d, f, es) = decode_tree_chunk(parse_header(&b).unwrap().1).unwrap();
        assert_eq!((d.as_str(), f, es), ("/d", CHUNK_FLAG_PARTIAL, vec![e.clone()]));
        let b = encode_stat_response(Status::NotFound, &Entry::default());
        assert_eq!(decode_stat_response(parse_header(&b).unwrap().1).unwrap().0, Status::NotFound);
        let b = encode_read_response(Status::Ok, b"abc");
        assert_eq!(decode_read_response(parse_header(&b).unwrap().1).unwrap().1, b"abc");
    }

    #[test]
    fn watch_request_and_response() {
        let b = encode_watch_request(WATCH_CAP_PUSH, 1000, &["/a".to_string()]);
        assert_eq!(
            b,
            [
                &b"TFS1"[..],
                &[1, 0, 0x0E, 0, 0, 0, 0, 0, 18, 0, 0, 0],
                &[1, 0, 0, 0, 0xE8, 3, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, b'/', b'a'],
            ]
            .concat()
        );
        let (ty, p) = parse_header(&b).unwrap();
        assert_eq!(MsgType::from_u16(ty), Some(MsgType::ReqWatch));
        assert_eq!(decode_watch_request(p).unwrap(), (1, 1000, vec!["/a".to_string()]));

        let changes = vec![
            WatchChange { kind: 0, path: "/docs".into() },
            WatchChange { kind: 1, path: "/docs/caf\u{e9}.txt".into() },
        ];
        let b = encode_watch_response(Status::Ok, WATCH_CAP_PUSH, 0, &changes);
        let (ty, p) = parse_header(&b).unwrap();
        assert_eq!(MsgType::from_u16(ty), Some(MsgType::RespWatch));
        let r = decode_watch_response(p).unwrap();
        assert_eq!((r.status, r.caps, r.flags), (0, 1, 0));
        assert_eq!(r.changes, changes);
        assert!(decode_watch_response(&p[..p.len() - 1]).is_none(), "truncated");
        let mut big = 0u32.to_le_bytes().repeat(3);
        big.extend_from_slice(&(WATCH_MAX_PATHS as u32 + 1).to_le_bytes());
        assert!(decode_watch_response(&big).is_none(), "count over the cap");
    }
}
