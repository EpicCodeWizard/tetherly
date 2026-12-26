//! .vrec / .csrec: a recorded Valeria USB session, every bulk transfer in order with its time:
//!   header  "VREC" | u32 version=1 | u32 readWindowBytes | u32 reserved | u64 qpcFreq | u64 startQpc
//!   records u32 len | u8 dir (0 = IN, 1 = OUT) | u8[3] 0 | u64 relNs | bytes[len]

use crate::qpc::{freq, qpc};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

#[derive(Clone, Copy, Debug)]
pub struct VrecChunk<'a> {
    pub data: &'a [u8],
    pub dir: u8,
    pub rel_us: u64,
}

pub struct VrecReader {
    buf: Vec<u8>,
    pos: usize,
    chunks: u64,
    bytes: u64,
    last_ns: u64,
    window: u32,
}

impl VrecReader {
    pub fn open(path: &std::path::Path) -> Result<Self, String> {
        let buf = std::fs::read(path).map_err(|_| format!("cannot open {}", path.display()))?;
        Self::from_bytes(buf).map_err(|e| format!("{} {e}", path.display()))
    }

    pub fn from_bytes(buf: Vec<u8>) -> Result<Self, String> {
        if buf.len() < 32 || &buf[..4] != b"VREC" {
            return Err("is not a .vrec file".into());
        }
        let mut r = VrecReader {
            window: u32::from_le_bytes(buf[8..12].try_into().unwrap()),
            buf,
            pos: 32,
            chunks: 0,
            bytes: 0,
            last_ns: 0,
        };
        let mut o = 32;
        while o + 16 <= r.buf.len() {
            let len = u32::from_le_bytes(r.buf[o..o + 4].try_into().unwrap()) as usize;
            if o + 16 + len > r.buf.len() {
                break;
            }
            if r.buf[o + 4] == 0 {
                r.chunks += 1;
                r.bytes += len as u64;
            }
            r.last_ns = u64::from_le_bytes(r.buf[o + 8..o + 16].try_into().unwrap());
            o += 16 + len;
        }
        Ok(r)
    }

    pub fn rewind(&mut self) {
        self.pos = 32;
    }

    pub fn next_any(&mut self) -> Option<VrecChunk<'_>> {
        let b = &self.buf;
        if self.pos + 16 > b.len() {
            return None;
        }
        let len = u32::from_le_bytes(b[self.pos..self.pos + 4].try_into().unwrap()) as usize;
        if self.pos + 16 + len > b.len() {
            return None;
        }
        let dir = b[self.pos + 4];
        let ns = u64::from_le_bytes(b[self.pos + 8..self.pos + 16].try_into().unwrap());
        let start = self.pos + 16;
        self.pos = start + len;
        Some(VrecChunk {
            data: &self.buf[start..start + len],
            dir,
            rel_us: ns / 1000,
        })
    }

    /// Next IN chunk, as (offset, len, rel_us) so the caller can hold it across other borrows.
    pub fn next_in(&mut self) -> Option<(usize, usize, u64)> {
        loop {
            let b = &self.buf;
            if self.pos + 16 > b.len() {
                return None;
            }
            let len = u32::from_le_bytes(b[self.pos..self.pos + 4].try_into().unwrap()) as usize;
            if self.pos + 16 + len > b.len() {
                return None;
            }
            let dir = b[self.pos + 4];
            let ns = u64::from_le_bytes(b[self.pos + 8..self.pos + 16].try_into().unwrap());
            let start = self.pos + 16;
            self.pos = start + len;
            if dir == 0 {
                return Some((start, len, ns / 1000));
            }
        }
    }

    pub fn bytes(&self) -> &[u8] {
        &self.buf
    }
    pub fn chunk_count(&self) -> u64 {
        self.chunks
    }
    pub fn payload_bytes(&self) -> u64 {
        self.bytes
    }
    pub fn duration_s(&self) -> f64 {
        self.last_ns as f64 / 1e9
    }
    pub fn window(&self) -> u32 {
        self.window
    }
}

/// Writer: the hot path only copies into a preallocated 256 MB ring; a background thread writes
/// it to disk. If the disk falls behind, records are dropped (and counted), never waited on.
pub struct VrecWriter {
    inner: Option<Arc<WriterShared>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

struct WriterShared {
    file: Mutex<std::fs::File>,
    buf: *mut u8,
    cap: usize,
    start: u64,
    dropped: AtomicU64,
    head: AtomicU64,
    tail: AtomicU64,
    stop: AtomicBool,
    // --record only: IN (T0) and OUT (reply thread) both record.
    lock: Mutex<()>,
}

unsafe impl Send for WriterShared {}
unsafe impl Sync for WriterShared {}

impl Default for VrecWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl VrecWriter {
    pub const fn new() -> Self {
        VrecWriter {
            inner: None,
            thread: None,
        }
    }

    pub fn open(&mut self, path: &std::path::Path, window: u32) -> Result<(), String> {
        use std::io::Write;
        use windows::Win32::System::Memory::*;
        let mut file =
            std::fs::File::create(path).map_err(|_| format!("cannot create {}", path.display()))?;
        let cap = 256usize << 20;
        let buf =
            unsafe { VirtualAlloc(None, cap, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) as *mut u8 };
        if buf.is_null() {
            return Err("--record: cannot allocate the 256 MB write buffer".into());
        }
        unsafe {
            let mut o = 0;
            while o < cap {
                buf.add(o).write_volatile(0);
                o += 4096;
            }
        }
        let start = qpc();
        let mut hdr = [0u8; 32];
        hdr[..8].copy_from_slice(&[b'V', b'R', b'E', b'C', 1, 0, 0, 0]);
        hdr[8..12].copy_from_slice(&window.to_le_bytes());
        hdr[16..24].copy_from_slice(&freq().to_le_bytes());
        hdr[24..32].copy_from_slice(&start.to_le_bytes());
        let _ = file.write_all(&hdr);
        let sh = Arc::new(WriterShared {
            file: Mutex::new(file),
            buf,
            cap,
            start,
            dropped: AtomicU64::new(0),
            head: AtomicU64::new(0),
            tail: AtomicU64::new(0),
            stop: AtomicBool::new(false),
            lock: Mutex::new(()),
        });
        let t = sh.clone();
        self.thread = Some(std::thread::spawn(move || writer_thread(&t)));
        self.inner = Some(sh);
        Ok(())
    }

    pub fn is_open(&self) -> bool {
        self.inner.is_some()
    }

    pub fn handle(&self) -> Option<VrecHandle> {
        self.inner.clone().map(VrecHandle)
    }

    pub fn record(&self, dir: u8, p: &[u8], q: u64) {
        if let Some(s) = &self.inner {
            s.record(dir, p, q);
        }
    }

    pub fn close(&mut self) {
        let Some(s) = self.inner.take() else { return };
        s.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let d = s.dropped.load(Ordering::Relaxed);
        if d != 0 {
            crate::warn!("--record: {d} transfers dropped (disk too slow)");
        }
    }
}

impl Drop for VrecWriter {
    fn drop(&mut self) {
        self.close();
    }
}

#[derive(Clone)]
pub struct VrecHandle(Arc<WriterShared>);

impl VrecHandle {
    pub fn record(&self, dir: u8, p: &[u8], q: u64) {
        self.0.record(dir, p, q);
    }
}

impl WriterShared {
    fn record(&self, dir: u8, p: &[u8], q: u64) {
        if self.stop.load(Ordering::Relaxed) {
            return;
        }
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let need = 16 + p.len() as u64;
        let h = self.head.load(Ordering::Relaxed);
        if h + need - self.tail.load(Ordering::Acquire) > self.cap as u64 {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let mut rh = [0u8; 16];
        rh[..4].copy_from_slice(&(p.len() as u32).to_le_bytes());
        rh[4] = dir;
        let ns = ((q - self.start) as f64 * 1e9 / freq() as f64) as u64;
        rh[8..16].copy_from_slice(&ns.to_le_bytes());
        self.put(h, &rh);
        self.put(h + 16, p);
        self.head.store(h + need, Ordering::Release);
    }

    fn put(&self, at: u64, p: &[u8]) {
        let o = (at % self.cap as u64) as usize;
        let first = p.len().min(self.cap - o);
        unsafe {
            std::ptr::copy_nonoverlapping(p.as_ptr(), self.buf.add(o), first);
            if p.len() > first {
                std::ptr::copy_nonoverlapping(p.as_ptr().add(first), self.buf, p.len() - first);
            }
        }
    }
}

impl Drop for WriterShared {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::System::Memory::VirtualFree(
                self.buf as _,
                0,
                windows::Win32::System::Memory::MEM_RELEASE,
            );
        }
    }
}

fn writer_thread(w: &WriterShared) {
    use std::io::Write;
    loop {
        let last = w.stop.load(Ordering::SeqCst);
        let h = w.head.load(Ordering::Acquire);
        let mut t = w.tail.load(Ordering::Relaxed);
        while t < h {
            let o = (t % w.cap as u64) as usize;
            let n = ((h - t) as usize).min(w.cap - o);
            let s = unsafe { std::slice::from_raw_parts(w.buf.add(o), n) };
            let _ = w
                .file
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .write_all(s);
            t += n as u64;
            w.tail.store(t, Ordering::Release);
        }
        if last {
            let _ = w.file.lock().unwrap_or_else(|e| e.into_inner()).flush();
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_then_read_back() {
        let dir = std::env::temp_dir().join(format!("vrec-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("t.vrec");
        let mut w = VrecWriter::new();
        w.open(&p, 65536).unwrap();
        let t0 = qpc();
        w.record(0, b"hello", t0);
        w.record(1, b"out!", t0 + 10);
        w.record(0, &[7u8; 3000], t0 + 20);
        w.close();
        let mut r = VrecReader::open(&p).unwrap();
        assert_eq!(r.window(), 65536);
        assert_eq!(r.chunk_count(), 2);
        assert_eq!(r.payload_bytes(), 3005);
        let a = r.next_in().unwrap();
        assert_eq!(&r.bytes()[a.0..a.0 + a.1], b"hello");
        let b = r.next_in().unwrap();
        assert_eq!(b.1, 3000);
        assert!(r.next_in().is_none());
        r.rewind();
        assert_eq!(r.next_any().unwrap().dir, 0);
        assert_eq!(r.next_any().unwrap().dir, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
