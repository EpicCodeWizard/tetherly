//! Frame header and payload codecs: HELLO, ERROR, BUNDLE_MANIFEST, STATUS_REPLY, opaque blob.

use std::collections::HashSet;

use sha2::{Digest, Sha256};

use super::model::*;

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FrameType {
    Item = 1,
    End = 2,
    Ack = 3,
    Error = 4,
    Hello = 5,
    StatusRequest = 6,
    StatusReply = 7,
    BundleManifest = 8,
}

impl FrameType {
    pub fn from_u8(b: u8) -> Option<Self> {
        Some(match b {
            1 => Self::Item,
            2 => Self::End,
            3 => Self::Ack,
            4 => Self::Error,
            5 => Self::Hello,
            6 => Self::StatusRequest,
            7 => Self::StatusReply,
            8 => Self::BundleManifest,
            _ => return None,
        })
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::Item => "Item",
            Self::End => "End",
            Self::Ack => "Ack",
            Self::Error => "Error",
            Self::Hello => "Hello",
            Self::StatusRequest => "StatusRequest",
            Self::StatusReply => "StatusReply",
            Self::BundleManifest => "BundleManifest",
        }
    }
    pub fn wire_name(self) -> &'static str {
        match self {
            Self::Item => "ITEM",
            Self::End => "END",
            Self::Ack => "ACK",
            Self::Error => "ERROR",
            Self::Hello => "HELLO",
            Self::StatusRequest => "STATUS_REQUEST",
            Self::StatusReply => "STATUS_REPLY",
            Self::BundleManifest => "BUNDLE_MANIFEST",
        }
    }
}

pub mod frame_flags {
    pub const NONE: u8 = 0;
    pub const LAST: u8 = 1;
    pub const DERIVED: u8 = 2;
}

pub const MAGIC: &[u8; 4] = b"CLB1";
pub const VERSION: u8 = 2;
pub const HEADER_SIZE: usize = 28;
pub const MAX_MANIFEST_PAYLOAD: u64 = (BundleManifest::HEADER_SIZE
    + limits::MAX_REPRESENTATIONS_PER_SESSION * (BundleManifest::ENTRY_SIZE + limits::MAX_UTI + limits::MAX_NAME))
    as u64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrameHeader {
    pub ty: FrameType,
    pub flags: u8,
    pub index: u16,
    pub count: u16,
    pub uti: String,
    pub name: Option<String>,
    pub desc: Vec<u8>,
    pub payload_len: u64,
}

impl FrameHeader {
    pub fn control(ty: FrameType, payload_len: u64, count: u16) -> Self {
        Self { ty, flags: 0, index: 0, count, uti: String::new(), name: None, desc: Vec::new(), payload_len }
    }

    pub fn item(index: u16, count: u16, uti: &str, name: Option<&str>, desc: Option<Vec<u8>>, payload_len: u64, flags: u8) -> Self {
        Self {
            ty: FrameType::Item,
            flags,
            index,
            count,
            uti: uti.to_string(),
            name: name.filter(|n| !n.is_empty()).map(str::to_string),
            desc: desc.unwrap_or_default(),
            payload_len,
        }
    }

    pub fn encode(&self) -> Result<Vec<u8>, &'static str> {
        let uti = self.uti.as_bytes();
        let name = self.name.as_deref().map(str::as_bytes).unwrap_or_default();
        if self.ty == FrameType::Item {
            if uti.is_empty() || uti.len() > limits::MAX_UTI || !is_valid_uti(uti) || !self.uti.is_ascii() {
                return Err("bad uti");
            }
            if name.len() > limits::MAX_NAME || self.name.as_deref().is_some_and(|n| !is_valid_name(n)) {
                return Err("bad name");
            }
            if !self.desc.is_empty()
                && (self.desc.len() < WinFormatDescriptor::FIXED_SIZE || self.desc.len() > WinFormatDescriptor::FIXED_SIZE + limits::MAX_NAME)
            {
                return Err("bad desc");
            }
            if self.flags & !3 != 0 {
                return Err("bad flags");
            }
        } else if !uti.is_empty() || !name.is_empty() || !self.desc.is_empty() || self.flags != 0 {
            return Err("field not allowed for type");
        }
        let mut b = Vec::with_capacity(HEADER_SIZE + uti.len() + name.len() + self.desc.len());
        b.extend_from_slice(MAGIC);
        b.push(VERSION);
        b.push(self.ty as u8);
        b.push(self.flags);
        b.push(0);
        b.extend_from_slice(&self.index.to_be_bytes());
        b.extend_from_slice(&self.count.to_be_bytes());
        b.extend_from_slice(&(uti.len() as u16).to_be_bytes());
        b.extend_from_slice(&(name.len() as u16).to_be_bytes());
        b.extend_from_slice(&(self.desc.len() as u16).to_be_bytes());
        b.extend_from_slice(&0u16.to_be_bytes());
        b.extend_from_slice(&self.payload_len.to_be_bytes());
        b.extend_from_slice(uti);
        b.extend_from_slice(name);
        b.extend_from_slice(&self.desc);
        Ok(b)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReaderLimits {
    pub max_payload: u64,
    pub max_session: u64,
    pub max_items: usize,
    pub max_reps_per_session: usize,
    pub max_reps_per_item: usize,
}

impl Default for ReaderLimits {
    fn default() -> Self {
        Self {
            max_payload: limits::MAX_PAYLOAD,
            max_session: limits::MAX_SESSION,
            max_items: limits::MAX_ITEMS,
            max_reps_per_session: limits::MAX_REPRESENTATIONS_PER_SESSION,
            max_reps_per_item: limits::MAX_REPRESENTATIONS,
        }
    }
}

pub fn is_valid_uti(uti: &[u8]) -> bool {
    uti.iter().all(|&c| (0x21..=0x7E).contains(&c))
}

pub fn is_valid_name(name: &str) -> bool {
    !name.is_empty() && !name.contains(['/', '\\', '\0'])
}

pub fn decode_name(b: &[u8]) -> CbResult<Option<String>> {
    if b.is_empty() {
        return Ok(None);
    }
    let s = std::str::from_utf8(b).map_err(|_| CbError::protocol(ErrorCode::BadFrame, "name is not UTF-8"))?;
    if !is_valid_name(s) {
        return Err(CbError::protocol(ErrorCode::BadFrame, "name has a path separator or NUL"));
    }
    Ok(Some(s.to_string()))
}

pub fn decode_uti(b: &[u8]) -> CbResult<String> {
    if !is_valid_uti(b) {
        return Err(CbError::protocol(ErrorCode::BadFrame, "uti is not printable ASCII"));
    }
    Ok(String::from_utf8(b.to_vec()).unwrap())
}

pub fn utf8_truncate(s: &str, max: usize) -> &[u8] {
    let b = s.as_bytes();
    if b.len() <= max {
        return b;
    }
    let mut n = max;
    while n > 0 && (b[n] & 0xC0) == 0x80 {
        n -= 1;
    }
    &b[..n]
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ErrorFrame {
    pub code: ErrorCode,
    pub raw_code: u16,
    pub message: String,
}

impl ErrorFrame {
    pub fn new(code: ErrorCode, message: &str) -> Self {
        Self { code, raw_code: code as u16, message: message.to_string() }
    }
    pub fn encode(&self) -> Vec<u8> {
        let msg = utf8_truncate(&self.message, limits::MAX_ERROR_MESSAGE);
        let mut b = Vec::with_capacity(2 + msg.len());
        b.extend_from_slice(&self.raw_code.to_be_bytes());
        b.extend_from_slice(msg);
        b
    }
    pub fn decode(b: &[u8]) -> CbResult<Self> {
        if b.len() < 2 {
            return Err(CbError::protocol(ErrorCode::BadFrame, "error payload too short"));
        }
        if b.len() > 2 + limits::MAX_ERROR_MESSAGE {
            return Err(CbError::protocol(ErrorCode::TooLarge, "error message too long"));
        }
        let message = std::str::from_utf8(&b[2..]).map_err(|_| CbError::protocol(ErrorCode::BadFrame, "error message not utf-8"))?;
        let raw = u16::from_be_bytes([b[0], b[1]]);
        Ok(Self { code: ErrorCode::from_u16(raw), raw_code: raw, message: message.to_string() })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hello {
    pub intent: u8,
    pub role: u8,
    pub features: u16,
    pub token_hash: [u8; 32],
}

impl Hello {
    pub const SIZE: usize = 36;
    pub const INTENT_SEND: u8 = 1;
    pub const INTENT_RECEIVE: u8 = 2;
    pub const INTENT_STATUS: u8 = 3;
    pub const ROLE_PHONE: u8 = 1;
    pub const ROLE_PC: u8 = 2;
    pub const FEATURE_FULL_FIDELITY: u16 = 1;
    pub const FEATURE_WIN_FORMATS: u16 = 2;
    /// The phone asks to keep the connection open after this STATUS session (held link).
    pub const FEATURE_HOLD: u16 = 4;

    pub fn is_unpaired(&self) -> bool {
        self.token_hash.iter().all(|&b| b == 0)
    }

    /// SHA-256 of the UTF-8 token, or 32 zero bytes for a missing or empty token.
    pub fn hash_token(token: Option<&str>) -> [u8; 32] {
        match token {
            Some(t) if !t.is_empty() => Sha256::digest(t.as_bytes()).into(),
            _ => [0u8; 32],
        }
    }

    pub fn encode(&self) -> [u8; 36] {
        let mut b = [0u8; 36];
        b[0] = self.intent;
        b[1] = self.role;
        b[2..4].copy_from_slice(&self.features.to_be_bytes());
        b[4..].copy_from_slice(&self.token_hash);
        b
    }

    pub fn decode(b: &[u8]) -> CbResult<Self> {
        if b.len() != Self::SIZE {
            return Err(CbError::protocol(ErrorCode::BadFrame, "hello length"));
        }
        if !(1..=3).contains(&b[0]) {
            return Err(CbError::protocol(ErrorCode::BadFrame, "hello intent"));
        }
        if !(1..=2).contains(&b[1]) {
            return Err(CbError::protocol(ErrorCode::BadFrame, "hello role"));
        }
        let mut h = [0u8; 32];
        h.copy_from_slice(&b[4..]);
        Ok(Self { intent: b[0], role: b[1], features: u16::from_be_bytes([b[2], b[3]]), token_hash: h })
    }
}

pub mod manifest_flags {
    pub const NEEDS_FOREGROUND: u16 = 1;
    pub const HAS_WIN_ENTRIES: u16 = 2;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManifestEntry {
    pub index: u16,
    pub derived: bool,
    pub status: WinEntryStatus,
    pub uti: String,
    pub name: Option<String>,
    pub payload_len: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BundleManifest {
    pub item_count: u16,
    pub flags: u16,
    pub total_bytes: u64,
    pub entries: Vec<ManifestEntry>,
}

impl BundleManifest {
    pub const HEADER_SIZE: usize = 16;
    pub const ENTRY_SIZE: usize = 16;

    pub fn needs_foreground(&self) -> bool {
        self.flags & manifest_flags::NEEDS_FOREGROUND != 0
    }
    pub fn has_win_entries(&self) -> bool {
        self.flags & manifest_flags::HAS_WIN_ENTRIES != 0
    }

    pub fn from_content(content: &ClipContent) -> CbResult<Self> {
        let mut entries = Vec::new();
        let mut items = 0usize;
        let mut total: u64 = 0;
        let mut needs_fg = false;
        let mut has_win = false;
        for item in &content.items {
            if item.reps.is_empty() {
                continue;
            }
            if item.reps.len() > limits::MAX_REPRESENTATIONS {
                return Err(CbError::protocol(ErrorCode::TooLarge, "too many representations in one item"));
            }
            let mut native = 0;
            for r in &item.reps {
                if r.length > limits::MAX_PAYLOAD {
                    return Err(CbError::protocol(ErrorCode::TooLarge, "payload too large"));
                }
                if !r.uti.starts_with(WIN_UTI_PREFIX) {
                    native += 1;
                }
                if r.descriptor.is_some() {
                    has_win = true;
                }
                total += r.length;
                entries.push(ManifestEntry {
                    index: items as u16,
                    derived: r.derived,
                    status: r.descriptor.as_ref().map(|d| d.status).unwrap_or(WinEntryStatus::Ok),
                    uti: r.uti.clone(),
                    name: r.file_name.clone(),
                    payload_len: r.length,
                });
            }
            if native >= 2 {
                needs_fg = true;
            }
            items += 1;
            if items > limits::MAX_ITEMS {
                return Err(CbError::protocol(ErrorCode::TooLarge, "too many items"));
            }
            if entries.len() > limits::MAX_REPRESENTATIONS_PER_SESSION {
                return Err(CbError::protocol(ErrorCode::TooLarge, "too many representations"));
            }
        }
        if total > limits::MAX_SESSION {
            return Err(CbError::protocol(ErrorCode::TooLarge, "session too large"));
        }
        let flags = (if needs_fg { manifest_flags::NEEDS_FOREGROUND } else { 0 }) | (if has_win { manifest_flags::HAS_WIN_ENTRIES } else { 0 });
        Ok(Self { item_count: items as u16, flags, total_bytes: total, entries })
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(Self::HEADER_SIZE + self.entries.len() * 64);
        b.extend_from_slice(&self.item_count.to_be_bytes());
        b.extend_from_slice(&(self.entries.len() as u16).to_be_bytes());
        b.extend_from_slice(&self.flags.to_be_bytes());
        b.extend_from_slice(&0u16.to_be_bytes());
        b.extend_from_slice(&self.total_bytes.to_be_bytes());
        for e in &self.entries {
            let uti = e.uti.as_bytes();
            let name = e.name.as_deref().map(str::as_bytes).unwrap_or_default();
            b.extend_from_slice(&e.index.to_be_bytes());
            b.push(if e.derived { frame_flags::DERIVED } else { 0 });
            b.push(e.status as u8);
            b.extend_from_slice(&(uti.len() as u16).to_be_bytes());
            b.extend_from_slice(&(name.len() as u16).to_be_bytes());
            b.extend_from_slice(&e.payload_len.to_be_bytes());
            b.extend_from_slice(uti);
            b.extend_from_slice(name);
        }
        b
    }

    pub fn header_for(payload_len: usize) -> FrameHeader {
        FrameHeader::control(FrameType::BundleManifest, payload_len as u64, 0)
    }

    /// Layout and limits only; sequence consistency is SessionValidator's job.
    pub fn decode(b: &[u8], lim: &ReaderLimits) -> CbResult<Self> {
        if b.len() < Self::HEADER_SIZE {
            return Err(CbError::protocol(ErrorCode::BadFrame, "manifest too short"));
        }
        let be16 = |o: usize| u16::from_be_bytes([b[o], b[o + 1]]);
        let item_count = be16(0);
        let rep_count = be16(2);
        let mflags = be16(4);
        let reserved = be16(6);
        let total = u64::from_be_bytes(b[8..16].try_into().unwrap());
        if mflags & !3 != 0 || reserved != 0 {
            return Err(CbError::protocol(ErrorCode::BadFrame, "manifest flags"));
        }
        if item_count as usize > lim.max_items.min(limits::MAX_ITEMS) {
            return Err(CbError::protocol(ErrorCode::TooLarge, "too many items"));
        }
        if rep_count as usize > lim.max_reps_per_session.min(limits::MAX_REPRESENTATIONS_PER_SESSION) {
            return Err(CbError::protocol(ErrorCode::TooLarge, "too many representations"));
        }
        if total > lim.max_session.min(limits::MAX_SESSION) {
            return Err(CbError::protocol(ErrorCode::TooLarge, "session too large"));
        }
        let max_payload = lim.max_payload.min(limits::MAX_PAYLOAD);
        let mut entries = Vec::with_capacity(rep_count as usize);
        let mut off = Self::HEADER_SIZE;
        let mut sum: u64 = 0;
        for _ in 0..rep_count {
            if b.len() - off < Self::ENTRY_SIZE {
                return Err(CbError::protocol(ErrorCode::BadFrame, "manifest entry truncated"));
            }
            let e = &b[off..off + Self::ENTRY_SIZE];
            let index = u16::from_be_bytes([e[0], e[1]]);
            let flags = e[2];
            let status = e[3];
            let uti_len = u16::from_be_bytes([e[4], e[5]]) as usize;
            let name_len = u16::from_be_bytes([e[6], e[7]]) as usize;
            let plen = u64::from_be_bytes(e[8..16].try_into().unwrap());
            off += Self::ENTRY_SIZE;
            if flags & !frame_flags::DERIVED != 0 {
                return Err(CbError::protocol(ErrorCode::BadFrame, "manifest entry flags"));
            }
            if status > 3 {
                return Err(CbError::protocol(ErrorCode::BadFrame, "manifest entry status"));
            }
            if !(1..=limits::MAX_UTI).contains(&uti_len) || name_len > limits::MAX_NAME {
                return Err(CbError::protocol(ErrorCode::BadFrame, "manifest entry lengths"));
            }
            if plen > max_payload {
                return Err(CbError::protocol(ErrorCode::TooLarge, "payload too large"));
            }
            if b.len() - off < uti_len + name_len {
                return Err(CbError::protocol(ErrorCode::BadFrame, "manifest entry truncated"));
            }
            let uti = decode_uti(&b[off..off + uti_len])?;
            off += uti_len;
            let name = decode_name(&b[off..off + name_len])?;
            off += name_len;
            sum = sum.wrapping_add(plen);
            entries.push(ManifestEntry {
                index,
                derived: flags != 0,
                status: WinEntryStatus::from_u8(status).unwrap(),
                uti,
                name,
                payload_len: plen,
            });
        }
        if off != b.len() {
            return Err(CbError::protocol(ErrorCode::BadFrame, "manifest has trailing bytes"));
        }
        if sum != total {
            return Err(CbError::protocol(ErrorCode::BadFrame, "manifest total_bytes mismatch"));
        }
        Ok(Self { item_count, flags: mflags, total_bytes: total, entries })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionContext {
    Wired,
    Bundle,
}

pub struct SessionValidator {
    context: SessionContext,
    limits: ReaderLimits,
    rep_keys: HashSet<(String, Vec<u8>)>,
    hello: bool,
    rep: usize,
    current_index: i32,
    items: usize,
    saw_last: bool,
    pub finished: bool,
    pub manifest: Option<BundleManifest>,
}

fn seq(m: &str) -> CbError {
    CbError::protocol(ErrorCode::Sequence, m)
}

impl SessionValidator {
    pub fn new(context: SessionContext, limits: ReaderLimits) -> Self {
        Self {
            context,
            limits,
            rep_keys: HashSet::new(),
            hello: false,
            rep: 0,
            current_index: -1,
            items: 0,
            saw_last: false,
            finished: false,
            manifest: None,
        }
    }

    pub fn items_seen(&self) -> usize {
        self.items
    }

    pub fn accept(&mut self, h: &FrameHeader, manifest: Option<&BundleManifest>) -> CbResult<()> {
        if self.finished {
            return Err(seq("frame after the end of the stream"));
        }
        match h.ty {
            FrameType::Hello => {
                if self.context == SessionContext::Bundle {
                    return Err(seq("HELLO in a bundle body"));
                }
                if self.hello || self.manifest.is_some() {
                    return Err(seq("second HELLO"));
                }
                self.hello = true;
            }
            FrameType::BundleManifest => {
                if self.context == SessionContext::Wired && !self.hello {
                    return Err(seq("MANIFEST before HELLO"));
                }
                if self.manifest.is_some() {
                    return Err(seq("second MANIFEST"));
                }
                let m = manifest.ok_or_else(|| CbError::Other("manifest missing".into()))?;
                self.accept_manifest(m)?;
            }
            FrameType::Item => self.accept_item(h)?,
            FrameType::End => {
                let m = self.manifest.as_ref().ok_or_else(|| seq("END before MANIFEST"))?;
                if self.rep != m.entries.len() {
                    return Err(seq("fewer ITEMs than the manifest lists"));
                }
                if h.count as usize != self.items || m.item_count as usize != self.items {
                    return Err(seq("END count does not match the items"));
                }
                self.finished = true;
            }
            FrameType::Ack | FrameType::StatusReply => {
                if self.context == SessionContext::Bundle || self.manifest.is_some() {
                    return Err(seq(&format!("{} inside a bundle", h.ty.name())));
                }
                self.finished = true;
            }
            FrameType::StatusRequest => {
                if self.context == SessionContext::Bundle || !self.hello || self.manifest.is_some() {
                    return Err(seq("STATUS_REQUEST out of order"));
                }
                self.finished = true;
            }
            FrameType::Error => self.finished = true,
        }
        Ok(())
    }

    fn accept_manifest(&mut self, m: &BundleManifest) -> CbResult<()> {
        if m.item_count as usize > self.limits.max_items {
            return Err(CbError::protocol(ErrorCode::TooLarge, "too many items"));
        }
        if m.entries.len() > self.limits.max_reps_per_session {
            return Err(CbError::protocol(ErrorCode::TooLarge, "too many representations"));
        }
        if m.total_bytes > self.limits.max_session {
            return Err(CbError::protocol(ErrorCode::TooLarge, "session too large"));
        }
        let mut prev: i32 = -1;
        let mut per_item = 0usize;
        let mut distinct = 0usize;
        for e in &m.entries {
            if e.payload_len > self.limits.max_payload {
                return Err(CbError::protocol(ErrorCode::TooLarge, "payload too large"));
            }
            if e.index as i32 == prev {
                per_item += 1;
            } else if e.index as i32 == prev + 1 {
                prev = e.index as i32;
                per_item = 1;
                distinct += 1;
            } else {
                return Err(seq("manifest index goes backwards or skips"));
            }
            if per_item > self.limits.max_reps_per_item {
                return Err(CbError::protocol(ErrorCode::TooLarge, "too many representations in one item"));
            }
            if e.status != WinEntryStatus::Ok && e.payload_len != 0 {
                return Err(seq("unavailable entry with a payload"));
            }
        }
        if distinct != m.item_count as usize {
            return Err(seq("manifest item_count does not match its entries"));
        }
        self.manifest = Some(m.clone());
        Ok(())
    }

    fn accept_item(&mut self, h: &FrameHeader) -> CbResult<()> {
        if self.context == SessionContext::Wired && !self.hello {
            return Err(seq("ITEM before HELLO"));
        }
        let Some(m) = self.manifest.as_ref() else { return Err(seq("ITEM before MANIFEST")) };
        if self.saw_last {
            return Err(seq("ITEM after the LAST ITEM"));
        }
        if self.rep >= m.entries.len() {
            return Err(seq("more ITEMs than the manifest lists"));
        }
        if h.index as i32 == self.current_index + 1 {
            self.current_index = h.index as i32;
            self.items += 1;
            self.rep_keys.clear();
        } else if h.index as i32 != self.current_index {
            return Err(seq("index goes backwards or skips"));
        }
        if !self.rep_keys.insert((h.uti.clone(), h.desc.clone())) {
            return Err(seq("same uti and desc twice in one item"));
        }
        let e = &m.entries[self.rep];
        let derived = h.flags & frame_flags::DERIVED != 0;
        let status = if h.desc.is_empty() { WinEntryStatus::Ok } else { WinEntryStatus::from_u8(h.desc[2]).unwrap_or(WinEntryStatus::Ok) };
        if e.index != h.index || e.uti != h.uti || e.name != h.name || e.payload_len != h.payload_len || e.derived != derived || e.status != status {
            return Err(seq("ITEM does not match the manifest"));
        }
        self.rep += 1;
        if h.flags & frame_flags::LAST != 0 {
            if self.rep != m.entries.len() {
                return Err(seq("LAST on an ITEM that is not the last"));
            }
            self.saw_last = true;
        }
        Ok(())
    }

    pub fn check<'a>(frames: impl IntoIterator<Item = (&'a FrameHeader, Option<&'a BundleManifest>)>, context: SessionContext) -> Option<ErrorCode> {
        let mut v = Self::new(context, ReaderLimits::default());
        for (h, m) in frames {
            if let Err(e) = v.accept(h, m) {
                return e.code();
            }
        }
        None
    }
}

pub const DEFAULT_CAPABILITIES: [&str; 5] = ["send", "receive", "status", "formats", "full-fidelity"];
/// Only when the phone's HELLO set `Hello::FEATURE_HOLD` and the PC keeps the link.
pub const CAPABILITY_HOLD: &str = "hold";

/// Compact, keys in contract order, escaping like .NET's UnsafeRelaxedJsonEscaping.
pub fn status_json_serialize(s: &BridgeStatus) -> Vec<u8> {
    let mut o = String::with_capacity(160);
    o.push_str("{\"mode\":");
    json_str_relaxed(&mut o, &s.mode);
    o.push_str(",\"pcName\":");
    json_str_relaxed(&mut o, &s.pc_name);
    o.push_str(&format!(",\"protocol\":{},\"capabilities\":[", s.protocol));
    for (i, c) in s.capabilities.iter().enumerate() {
        if i > 0 {
            o.push(',');
        }
        json_str_relaxed(&mut o, c);
    }
    o.push_str(&format!("],\"formats\":{},\"paired\":{}}}", s.formats, s.paired));
    o.into_bytes()
}

fn json_str_relaxed(o: &mut String, s: &str) {
    o.push('"');
    for ch in s.chars() {
        match ch {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            '\u{8}' => o.push_str("\\b"),
            '\u{c}' => o.push_str("\\f"),
            c if (c as u32) < 0x20 || (0x7F..=0x9F).contains(&(c as u32)) => o.push_str(&format!("\\u{:04X}", c as u32)),
            c if (c as u32) > 0xFFFF => {
                let mut buf = [0u16; 2];
                for u in c.encode_utf16(&mut buf) {
                    o.push_str(&format!("\\u{:04X}", u));
                }
            }
            c => o.push(c),
        }
    }
    o.push('"');
}

pub fn status_json_parse(json: &[u8]) -> CbResult<BridgeStatus> {
    let v: serde_json::Value = serde_json::from_slice(json).map_err(|_| CbError::protocol(ErrorCode::BadFrame, "status is not valid JSON"))?;
    let o = v.as_object().ok_or_else(|| CbError::protocol(ErrorCode::BadFrame, "status is not an object"))?;
    let mut s = BridgeStatus { mode: String::new(), pc_name: String::new(), protocol: 0, capabilities: Vec::new(), formats: false, paired: false };
    for (k, v) in o {
        match k.as_str() {
            "mode" => {
                if let Some(x) = v.as_str() {
                    s.mode = x.into()
                }
            }
            "pcName" => {
                if let Some(x) = v.as_str() {
                    s.pc_name = x.into()
                }
            }
            "protocol" => {
                if let Some(x) = v.as_i64().and_then(|n| i32::try_from(n).ok()) {
                    s.protocol = x
                }
            }
            "capabilities" => {
                if let Some(a) = v.as_array() {
                    s.capabilities.extend(a.iter().filter_map(|c| c.as_str().map(str::to_string)));
                }
            }
            "formats" => {
                if let Some(x) = v.as_bool() {
                    s.formats = x
                }
            }
            "paired" => {
                if let Some(x) = v.as_bool() {
                    s.paired = x
                }
            }
            _ => {}
        }
    }
    Ok(s)
}

/// Opaque Windows entry blob: "CBW2", desc_len u16, desc, payload.
pub mod opaque_blob {
    use super::*;
    const MAGIC: &[u8; 4] = b"CBW2";

    pub fn wrap(d: &WinFormatDescriptor, payload: &[u8]) -> Vec<u8> {
        let de = d.encode();
        let mut b = Vec::with_capacity(6 + de.len() + payload.len());
        b.extend_from_slice(MAGIC);
        b.extend_from_slice(&(de.len() as u16).to_be_bytes());
        b.extend_from_slice(&de);
        b.extend_from_slice(payload);
        b
    }

    pub fn is_blob(data: &[u8]) -> bool {
        data.starts_with(MAGIC)
    }

    pub fn unwrap(blob: &[u8]) -> CbResult<(WinFormatDescriptor, Vec<u8>)> {
        if blob.len() < 6 || !is_blob(blob) {
            return Err(CbError::protocol(ErrorCode::BadFrame, "not a Windows entry blob"));
        }
        let dl = u16::from_be_bytes([blob[4], blob[5]]) as usize;
        if !(WinFormatDescriptor::FIXED_SIZE..=WinFormatDescriptor::FIXED_SIZE + limits::MAX_NAME).contains(&dl) || blob.len() < 6 + dl {
            return Err(CbError::protocol(ErrorCode::BadFrame, "blob descriptor length"));
        }
        Ok((WinFormatDescriptor::decode(&blob[6..6 + dl])?, blob[6 + dl..].to_vec()))
    }
}
