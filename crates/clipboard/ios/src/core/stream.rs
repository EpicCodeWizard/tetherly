//! Async frame reader and writer, and the bundle reader and writer on top of them.

use std::path::{Path, PathBuf};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::codec::*;
use super::model::*;

const INITIAL_PAYLOAD_BUFFER: usize = 64 * 1024;
const CHUNK: usize = 256 * 1024;

pub struct FrameReader<R> {
    inner: R,
    remaining: u64,
    current: Option<FrameHeader>,
    pub limits: ReaderLimits,
    pub position: u64,
}

impl<R: AsyncRead + Unpin> FrameReader<R> {
    pub fn new(inner: R, limits: Option<ReaderLimits>) -> Self {
        Self { inner, remaining: 0, current: None, limits: limits.unwrap_or_default(), position: 0 }
    }

    pub fn current(&self) -> Option<&FrameHeader> {
        self.current.as_ref()
    }

    pub fn into_inner(self) -> R {
        self.inner
    }

    pub fn get_mut(&mut self) -> &mut R {
        &mut self.inner
    }

    async fn read_at_least(&mut self, buf: &mut [u8]) -> CbResult<usize> {
        let mut got = 0;
        while got < buf.len() {
            let n = self.inner.read(&mut buf[got..]).await?;
            if n == 0 {
                break;
            }
            got += n;
        }
        self.position += got as u64;
        Ok(got)
    }

    /// None at a clean end between frames; unread payload is skipped first.
    pub async fn read_header(&mut self) -> CbResult<Option<FrameHeader>> {
        if self.remaining > 0 {
            self.skip_payload().await?;
        }
        self.current = None;
        let mut h = [0u8; HEADER_SIZE];
        let got = self.read_at_least(&mut h).await?;
        if got == 0 {
            return Ok(None);
        }
        if got < HEADER_SIZE {
            return Err(CbError::truncated("header"));
        }
        if &h[..4] != MAGIC {
            return Err(CbError::protocol(ErrorCode::BadMagic, "bad magic"));
        }
        if h[4] != VERSION {
            return Err(CbError::protocol(ErrorCode::BadVersion, "unsupported version"));
        }
        let ty = FrameType::from_u8(h[5]).ok_or_else(|| CbError::protocol(ErrorCode::BadFrame, "unknown frame type"))?;
        let flags = h[6];
        let be16 = |o: usize| u16::from_be_bytes([h[o], h[o + 1]]);
        if h[7] != 0 || be16(18) != 0 {
            return Err(CbError::protocol(ErrorCode::BadFrame, "reserved field set"));
        }
        if flags & !3 != 0 {
            return Err(CbError::protocol(ErrorCode::BadFrame, "unknown flag"));
        }
        let is_item = ty == FrameType::Item;
        if !is_item && flags != 0 {
            return Err(CbError::protocol(ErrorCode::BadFrame, "flag on a non-ITEM frame"));
        }
        let index = be16(8);
        let count = be16(10);
        let uti_len = be16(12) as usize;
        let name_len = be16(14) as usize;
        let desc_len = be16(16) as usize;
        let plen = u64::from_be_bytes(h[20..28].try_into().unwrap());
        if is_item {
            if !(1..=limits::MAX_UTI).contains(&uti_len) {
                return Err(CbError::protocol(ErrorCode::BadFrame, "uti length"));
            }
            if name_len > limits::MAX_NAME {
                return Err(CbError::protocol(ErrorCode::BadFrame, "name length"));
            }
            if desc_len != 0 && !(WinFormatDescriptor::FIXED_SIZE..=WinFormatDescriptor::FIXED_SIZE + limits::MAX_NAME).contains(&desc_len) {
                return Err(CbError::protocol(ErrorCode::BadFrame, "desc length"));
            }
        } else if uti_len != 0 || name_len != 0 || desc_len != 0 {
            return Err(CbError::protocol(ErrorCode::BadFrame, "field not allowed for type"));
        }
        self.check_payload_length(ty, plen)?;

        let mut uti = String::new();
        let mut name = None;
        let mut desc = Vec::new();
        let var_len = uti_len + name_len + desc_len;
        if var_len > 0 {
            let mut v = vec![0u8; var_len];
            if self.read_at_least(&mut v).await? < var_len {
                return Err(CbError::truncated("header fields"));
            }
            uti = decode_uti(&v[..uti_len])?;
            name = decode_name(&v[uti_len..uti_len + name_len])?;
            if desc_len > 0 {
                desc = v[uti_len + name_len..].to_vec();
                WinFormatDescriptor::decode(&desc)?;
            }
        }
        let header = FrameHeader { ty, flags, index, count, uti, name, desc, payload_len: plen };
        self.remaining = plen;
        self.current = Some(header.clone());
        Ok(Some(header))
    }

    fn check_payload_length(&self, ty: FrameType, plen: u64) -> CbResult<()> {
        match ty {
            FrameType::Item => {
                if plen > self.limits.max_payload.min(limits::MAX_PAYLOAD) {
                    return Err(CbError::protocol(ErrorCode::TooLarge, "payload too large"));
                }
            }
            FrameType::End | FrameType::Ack | FrameType::StatusRequest => {
                if plen != 0 {
                    return Err(CbError::protocol(ErrorCode::BadFrame, "payload not allowed for type"));
                }
            }
            FrameType::Error => {
                if plen < 2 {
                    return Err(CbError::protocol(ErrorCode::BadFrame, "error payload too short"));
                }
                if plen > 2 + limits::MAX_ERROR_MESSAGE as u64 {
                    return Err(CbError::protocol(ErrorCode::TooLarge, "error message too long"));
                }
            }
            FrameType::Hello => {
                if plen != Hello::SIZE as u64 {
                    return Err(CbError::protocol(ErrorCode::BadFrame, "hello length"));
                }
            }
            FrameType::StatusReply => {
                if plen > limits::MAX_STATUS_REPLY as u64 {
                    return Err(CbError::protocol(ErrorCode::TooLarge, "status reply too large"));
                }
            }
            FrameType::BundleManifest => {
                if plen < BundleManifest::HEADER_SIZE as u64 {
                    return Err(CbError::protocol(ErrorCode::BadFrame, "manifest too short"));
                }
                if plen > MAX_MANIFEST_PAYLOAD {
                    return Err(CbError::protocol(ErrorCode::TooLarge, "manifest too large"));
                }
            }
        }
        Ok(())
    }

    pub async fn read_chunk(&mut self, buf: &mut [u8]) -> CbResult<usize> {
        if self.remaining == 0 || buf.is_empty() {
            return Ok(0);
        }
        let want = buf.len().min(self.remaining.min(usize::MAX as u64) as usize);
        let n = self.inner.read(&mut buf[..want]).await?;
        if n == 0 {
            return Err(CbError::truncated("payload"));
        }
        self.remaining -= n as u64;
        self.position += n as u64;
        Ok(n)
    }

    pub async fn read_payload(&mut self) -> CbResult<Vec<u8>> {
        let ty = self.current.as_ref().ok_or_else(|| CbError::Other("no current frame".into()))?.ty;
        let total = self.remaining as usize;
        // grow as bytes arrive: a hostile length cannot force a big allocation
        let mut buf = vec![0u8; total.min(INITIAL_PAYLOAD_BUFFER)];
        let mut filled = 0;
        while filled < total {
            if filled == buf.len() {
                let bigger = total.min(buf.len() * 2);
                buf.resize(bigger, 0);
            }
            let end = buf.len();
            filled += self.read_chunk(&mut buf[filled..end]).await?;
        }
        match ty {
            FrameType::Hello => {
                Hello::decode(&buf)?;
            }
            FrameType::Error => {
                ErrorFrame::decode(&buf)?;
            }
            FrameType::BundleManifest => {
                BundleManifest::decode(&buf, &self.limits)?;
            }
            FrameType::StatusReply => {
                std::str::from_utf8(&buf).map_err(|_| CbError::protocol(ErrorCode::BadFrame, "status reply not utf-8"))?;
            }
            _ => {}
        }
        Ok(buf)
    }

    async fn read_typed(&mut self, t: FrameType) -> CbResult<Vec<u8>> {
        if self.current.as_ref().map(|h| h.ty) != Some(t) {
            return Err(CbError::Other(format!("current frame is not {}", t.name())));
        }
        self.read_payload().await
    }

    pub async fn read_hello(&mut self) -> CbResult<Hello> {
        let p = self.read_typed(FrameType::Hello).await?;
        Hello::decode(&p)
    }

    pub async fn read_manifest(&mut self) -> CbResult<BundleManifest> {
        let p = self.read_typed(FrameType::BundleManifest).await?;
        BundleManifest::decode(&p, &self.limits)
    }

    pub async fn read_error(&mut self) -> CbResult<ErrorFrame> {
        let p = self.read_typed(FrameType::Error).await?;
        ErrorFrame::decode(&p)
    }

    pub async fn copy_payload_to<W: AsyncWrite + Unpin>(&mut self, dest: &mut W) -> CbResult<()> {
        let mut buf = vec![0u8; CHUNK];
        loop {
            let n = self.read_chunk(&mut buf).await?;
            if n == 0 {
                return Ok(());
            }
            dest.write_all(&buf[..n]).await?;
        }
    }

    pub async fn skip_payload(&mut self) -> CbResult<()> {
        let mut sink = tokio::io::sink();
        self.copy_payload_to(&mut sink).await
    }
}

pub struct FrameWriter<W> {
    inner: W,
    pending: u64,
}

impl<W: AsyncWrite + Unpin> FrameWriter<W> {
    pub fn new(inner: W) -> Self {
        Self { inner, pending: 0 }
    }

    pub fn in_frame(&self) -> bool {
        self.pending > 0
    }

    pub fn get_mut(&mut self) -> &mut W {
        &mut self.inner
    }

    pub fn into_inner(self) -> W {
        self.inner
    }

    pub async fn write_header(&mut self, h: &FrameHeader) -> CbResult<()> {
        if self.pending > 0 {
            return Err(CbError::Other("previous payload not written".into()));
        }
        let b = h.encode().map_err(|m| CbError::Other(m.into()))?;
        self.inner.write_all(&b).await?;
        self.pending = h.payload_len;
        Ok(())
    }

    pub async fn write_payload_from<S: AsyncRead + Unpin>(&mut self, src: &mut S) -> CbResult<()> {
        if self.pending == 0 {
            return Ok(());
        }
        let mut buf = vec![0u8; CHUNK.min(self.pending as usize)];
        while self.pending > 0 {
            let want = buf.len().min(self.pending as usize);
            let n = src.read(&mut buf[..want]).await?;
            if n == 0 {
                return Err(CbError::Other("payload source shorter than its declared length".into()));
            }
            self.inner.write_all(&buf[..n]).await?;
            self.pending -= n as u64;
        }
        Ok(())
    }

    pub async fn write_payload(&mut self, payload: &[u8]) -> CbResult<()> {
        if payload.len() as u64 != self.pending {
            return Err(CbError::Other("payload length does not match the header".into()));
        }
        if !payload.is_empty() {
            self.inner.write_all(payload).await?;
        }
        self.pending = 0;
        Ok(())
    }

    pub async fn write_frame(&mut self, h: &FrameHeader, payload: &[u8]) -> CbResult<()> {
        if self.pending > 0 {
            return Err(CbError::Other("previous payload not written".into()));
        }
        if h.payload_len != payload.len() as u64 {
            return Err(CbError::Other("payload length does not match the header".into()));
        }
        let hb = h.encode().map_err(|m| CbError::Other(m.into()))?;
        if payload.len() <= CHUNK {
            let mut b = Vec::with_capacity(hb.len() + payload.len());
            b.extend_from_slice(&hb);
            b.extend_from_slice(payload);
            self.inner.write_all(&b).await?;
        } else {
            self.inner.write_all(&hb).await?;
            self.inner.write_all(payload).await?;
        }
        Ok(())
    }

    pub async fn write_control(&mut self, ty: FrameType, count: u16) -> CbResult<()> {
        self.write_frame(&FrameHeader::control(ty, 0, count), &[]).await
    }

    pub async fn write_hello(&mut self, hello: &Hello) -> CbResult<()> {
        self.write_frame(&FrameHeader::control(FrameType::Hello, Hello::SIZE as u64, 0), &hello.encode()).await
    }

    pub async fn write_error(&mut self, code: ErrorCode, message: &str) -> CbResult<()> {
        let p = ErrorFrame::new(code, message).encode();
        self.write_frame(&FrameHeader::control(FrameType::Error, p.len() as u64, 0), &p).await
    }

    pub async fn flush(&mut self) -> CbResult<()> {
        self.inner.flush().await?;
        Ok(())
    }
}

pub async fn write_bundle<W: AsyncWrite + Unpin>(w: &mut FrameWriter<W>, content: &ClipContent) -> CbResult<()> {
    let manifest = BundleManifest::from_content(content)?;
    let mp = manifest.encode();
    w.write_frame(&BundleManifest::header_for(mp.len()), &mp).await?;
    let count = manifest.item_count;
    let total = manifest.entries.len();
    let mut sent = 0;
    let mut index: u16 = 0;
    for item in &content.items {
        if item.reps.is_empty() {
            continue;
        }
        for r in &item.reps {
            sent += 1;
            let flags = (if r.derived { frame_flags::DERIVED } else { 0 }) | (if sent == total { frame_flags::LAST } else { 0 });
            let h = FrameHeader::item(index, count, &r.uti, r.file_name.as_deref(), r.descriptor.as_ref().map(|d| d.encode()), r.length, flags);
            if r.length == 0 {
                w.write_frame(&h, &[]).await?;
                continue;
            }
            if let Some(b) = r.bytes() {
                if b.len() <= CHUNK {
                    w.write_frame(&h, b).await?;
                } else {
                    w.write_header(&h).await?;
                    w.write_payload(b).await?;
                }
                continue;
            }
            w.write_header(&h).await?;
            let path = r.backing_path().unwrap().to_path_buf();
            let mut f = tokio::fs::File::open(&path).await?;
            w.write_payload_from(&mut f).await?;
        }
        index += 1;
    }
    w.write_control(FrameType::End, count).await?;
    w.flush().await
}

pub const SPILL_THRESHOLD: u64 = 1024 * 1024;

pub fn new_guid_hex() -> String {
    let v: u128 = rand::random();
    format!("{v:032x}")
}

async fn next_frame<R: AsyncRead + Unpin>(r: &mut FrameReader<R>) -> CbResult<FrameHeader> {
    let h = r.read_header().await?.ok_or_else(|| CbError::truncated("bundle"))?;
    if h.ty == FrameType::Error {
        let e = r.read_error().await?;
        return Err(CbError::Peer { code: e.code, message: e.message });
    }
    Ok(h)
}

pub async fn read_bundle<R: AsyncRead + Unpin>(r: &mut FrameReader<R>, spill_dir: &Path) -> CbResult<ClipContent> {
    let mut spilled: Vec<PathBuf> = Vec::new();
    let res = read_bundle_inner(r, spill_dir, &mut spilled).await;
    if res.is_err() {
        for p in &spilled {
            let _ = std::fs::remove_file(p);
        }
    }
    res
}

async fn read_bundle_inner<R: AsyncRead + Unpin>(r: &mut FrameReader<R>, spill_dir: &Path, spilled: &mut Vec<PathBuf>) -> CbResult<ClipContent> {
    let mut v = SessionValidator::new(SessionContext::Bundle, r.limits);
    let h = next_frame(r).await?;
    if h.ty != FrameType::BundleManifest {
        v.accept(&h, None)?;
    }
    let m = r.read_manifest().await?;
    v.accept(&h, Some(&m))?;
    let mut items: Vec<Vec<ClipRepresentation>> = Vec::new();
    loop {
        let h = next_frame(r).await?;
        v.accept(&h, None)?;
        if h.ty == FrameType::End {
            break;
        }
        if h.ty != FrameType::Item {
            return Err(CbError::protocol(ErrorCode::Sequence, "unexpected frame in a bundle"));
        }
        let mut d = None;
        if !h.desc.is_empty() {
            let wd = WinFormatDescriptor::decode(&h.desc)?;
            if wd.to_uti() != h.uti {
                return Err(CbError::protocol(ErrorCode::BadFrame, "Windows entry UTI does not match its descriptor"));
            }
            d = Some(wd);
        }
        let derived = h.flags & frame_flags::DERIVED != 0;
        let rep = if h.payload_len >= SPILL_THRESHOLD {
            std::fs::create_dir_all(spill_dir)?;
            let path = spill_dir.join(format!("cb-{}.part", new_guid_hex()));
            spilled.push(path.clone());
            {
                let mut f = tokio::fs::OpenOptions::new().write(true).create_new(true).open(&path).await?;
                r.copy_payload_to(&mut f).await?;
                f.flush().await?;
            }
            ClipRepresentation::from_file(h.uti.clone(), &path, h.name.clone(), d, derived)?
        } else {
            let p = r.read_payload().await?;
            ClipRepresentation::from_bytes(h.uti.clone(), p, h.name.clone(), d, derived)
        };
        if h.index as usize == items.len() {
            items.push(Vec::new());
        }
        items[h.index as usize].push(rep);
    }
    Ok(ClipContent::new(items.into_iter().map(ClipItem::new).collect()))
}

pub fn backing_paths(content: &ClipContent) -> Vec<PathBuf> {
    content.items.iter().flat_map(|i| i.reps.iter()).filter_map(|r| r.backing_path().map(Path::to_path_buf)).collect()
}
