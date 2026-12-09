//! Annex-B bytes to access units, in place in the arena (closed by length, AUD or next slice).

use crate::arena::Arena;
use crate::frame_types::*;
use h264_config::headers::{self as h264, Sps};
use crate::log::{Ev, EvSource, hot_event};
use h264_config::nal_scan::*;
use crate::spsc::SpscRing;
use camera_ipc::qpc;
use std::cell::UnsafeCell;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};

/// How an access unit is closed (`--boundary`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum BoundaryMode {
    #[default]
    Auto,
    Aud,
    Length,
    NextFrame,
}

#[inline]
fn nal_class(hevc: bool, b0: u8) -> u8 {
    if hevc {
        hevc_class((b0 >> 1) & 0x3F)
    } else {
        b0 & 0x1F
    }
}

#[derive(Default)]
pub struct AssemblerStats {
    pub aus: AtomicU64,
    pub idrs: AtomicU64,
    pub dropped_before_idr: AtomicU64,
    pub dropped_ring_full: AtomicU64,
    pub resyncs: AtomicU64,
    pub closed_by: [AtomicU64; 6],
    pub nals: AtomicU64,
    pub auds_seen: AtomicU64,
    pub sei_frame_ids: AtomicU64,
    pub frame_id_gaps: AtomicU64,
}

const CHUNK_HIST: u32 = 256;
const SEI_UUID: [u8; 16] = [
    0xC4, 0x4E, 0x5F, 0x92, 0x7B, 0x3A, 0x4D, 0x1E, 0x9A, 0x6C, 0x2F, 0x81, 0xD5, 0xB7, 0xE3, 0x48,
];

struct State {
    scan: u64,
    avail: u64,
    in_nal: bool,
    nal_start: u64,
    nal_type: u8,
    au_open: bool,
    au_start: u64,
    au_has_vcl: bool,
    au_flags: u32,
    au_slices: u16,
    au_first_qpc: u64,
    au_phone_id: u64,
    waiting_idr: bool,
    /// QPC of the first AU dropped for a full ring since the last resync (0: none pending).
    drop_qpc: u64,
    seq: u64,
    last_phone_id: u64,
    have_len: bool,
    cur_len: FrameLength,
    len_frame_pos: u64,
    chunks: [(u64, u64); CHUNK_HIST as usize],
    chunk_head: u32,
    sps_bytes: [u8; 512],
    sps_len: u32,
    pps_bytes: [u8; 512],
    pps_len: u32,
    vps_bytes: [u8; 256],
    vps_len: u32,
    sps: Sps,
    nal_pos: [u64; AU_MAX_NALS],
    nal_n: usize,
    nal_overflow: bool,
}

pub struct Assembler {
    st: UnsafeCell<State>,
    mode: BoundaryMode,
    find: FindStartCodeFn,
    stats: AssemblerStats,
    /// Set when the assembler wants the sender to produce an IDR; cleared by the sideband.
    pub want_idr: AtomicBool,
    pub sps_version: AtomicU32,
    pub sps_snapshot: Mutex<Sps>,
    /// The stream is HEVC. Changed only while no thread feeds bytes (start, reconnect).
    pub hevc: AtomicBool,
    pub resync_times: Box<SpscRing<u64, 64>>,
}

// `st` is touched only by the one thread that feeds bytes
unsafe impl Sync for Assembler {}
unsafe impl Send for Assembler {}

impl Assembler {
    pub fn new(mode: BoundaryMode, find: FindStartCodeFn) -> Self {
        Assembler {
            st: UnsafeCell::new(State {
                scan: 0,
                avail: 0,
                in_nal: false,
                nal_start: 0,
                nal_type: 0,
                au_open: false,
                au_start: 0,
                au_has_vcl: false,
                au_flags: 0,
                au_slices: 0,
                au_first_qpc: 0,
                au_phone_id: 0,
                waiting_idr: true,
                drop_qpc: 0,
                seq: 0,
                last_phone_id: 0,
                have_len: false,
                cur_len: FrameLength::default(),
                len_frame_pos: 0,
                chunks: [(0, 0); CHUNK_HIST as usize],
                chunk_head: 0,
                sps_bytes: [0; 512],
                sps_len: 0,
                pps_bytes: [0; 512],
                pps_len: 0,
                vps_bytes: [0; 256],
                vps_len: 0,
                sps: Sps::default(),
                nal_pos: [0; AU_MAX_NALS],
                nal_n: 0,
                nal_overflow: false,
            }),
            mode,
            find,
            stats: AssemblerStats::default(),
            want_idr: AtomicBool::new(false),
            sps_version: AtomicU32::new(0),
            sps_snapshot: Mutex::new(Sps::default()),
            hevc: AtomicBool::new(false),
            resync_times: SpscRing::boxed(),
        }
    }

    pub fn stats(&self) -> &AssemblerStats {
        &self.stats
    }

    #[allow(clippy::mut_from_ref)]
    #[inline]
    fn st(&self) -> &mut State {
        unsafe { &mut *self.st.get() }
    }

    pub fn on_bytes(&self, cx: &Ctx, end: u64, recv_qpc: u64) {
        let length_mode = self.mode == BoundaryMode::Length;
        let hevc = self.hevc.load(Relaxed);
        let hdr = if hevc { 2 } else { 1 };
        {
            let s = self.st();
            s.chunks[(s.chunk_head % CHUNK_HIST) as usize] = (end, recv_qpc);
            s.chunk_head = s.chunk_head.wrapping_add(1);
            s.avail = end;
        }
        loop {
            if length_mode {
                self.try_length_close(cx, end, qpc::now());
            }
            let from = self.st().scan;
            if end < from + 3 {
                break;
            }
            let p = cx.arena.at(from);
            let span = (end - from) as usize;
            let k = unsafe { (self.find)(p, 0, span) };
            if k >= span {
                self.st().scan = end - 2;
                break;
            }
            let s = from + k as u64;
            if s + 3 + hdr > end {
                self.st().scan = s; // header byte(s) not here yet
                break;
            }
            let ty = nal_class(hevc, unsafe { *cx.arena.at(s + 3) });
            // a VCL NAL's first bits decide whether it starts a new picture
            if is_vcl(ty) && end - (s + 3 + hdr) < 8 {
                self.st().scan = s;
                break;
            }
            let (in_nal, nal_start) = (self.st().in_nal, self.st().nal_start);
            let min_prefix = if in_nal { nal_start + 4 } else { 0 };
            let prefix = if s >= 1 && s > min_prefix && unsafe { *cx.arena.at(s - 1) } == 0 {
                s - 1
            } else {
                s
            };
            if length_mode {
                self.try_length_close(cx, prefix, qpc::now());
            }
            if self.st().in_nal {
                self.complete_nal(cx, prefix);
            }
            self.begin_nal(cx, prefix, s, ty);
            self.st().scan = s + 3;
        }
        if length_mode {
            self.try_length_close(cx, end, qpc::now());
        }
    }

    fn qpc_of_byte(&self, pos: u64) -> u64 {
        let s = self.st();
        let mut i = s.chunk_head.wrapping_sub(1);
        let oldest = s.chunk_head.saturating_sub(CHUNK_HIST);
        while i > oldest && s.chunks[((i - 1) % CHUNK_HIST) as usize].0 > pos {
            i -= 1;
        }
        s.chunks[(i % CHUNK_HIST) as usize].1
    }

    fn starts_new_au(&self, cx: &Ctx, ty: u8, payload: u64, avail: u64) -> bool {
        let s = self.st();
        if !s.au_open || !s.au_has_vcl {
            return false;
        }
        let vcl = is_vcl(ty);
        if self.mode == BoundaryMode::NextFrame && !vcl {
            return false;
        }
        if !vcl {
            return ty == NAL_AUD
                || ty == NAL_SEI
                || ty == NAL_SPS
                || ty == NAL_PPS
                || (14..=18).contains(&ty);
        }
        let n = (avail - payload).min(16) as usize;
        let mut raw = [0u8; 16];
        let mut rbsp = [0u8; 16];
        unsafe { std::ptr::copy_nonoverlapping(cx.arena.at(payload), raw.as_mut_ptr(), n) };
        let m = h264::unescape(&raw[..n], &mut rbsp);
        h264::BitReader::new(&rbsp[..m]).ue() == 0
    }

    fn begin_nal(&self, cx: &Ctx, prefix: u64, start_code: u64, ty: u8) {
        self.stats.nals.fetch_add(1, Relaxed);
        if ty == NAL_AUD {
            self.stats.auds_seen.fetch_add(1, Relaxed);
        }
        if self.mode != BoundaryMode::Length {
            let mut sc = prefix;
            while unsafe { *cx.arena.at(sc) } == 0 {
                sc += 1; // skip zero_byte(s); sc at the 0x01
            }
            // H.264 first_mb_in_slice == 0 and HEVC first_slice_segment_in_pic_flag == 1 are
            // both a leading 1 bit: one check serves both
            let payload = sc + if self.hevc.load(Relaxed) { 3 } else { 2 };
            if self.starts_new_au(cx, ty, payload, self.st().avail) {
                let why = if ty == NAL_AUD {
                    CloseReason::Aud
                } else if !is_vcl(ty) {
                    CloseReason::NonVcl
                } else {
                    CloseReason::NextSlice
                };
                self.close_au(cx, prefix, why, qpc::now());
            }
        }
        let s = self.st();
        if !s.au_open {
            s.au_open = true;
            s.au_start = prefix;
            s.au_has_vcl = false;
            s.au_flags = 0;
            s.au_slices = 0;
            s.au_phone_id = 0;
            s.au_first_qpc = 0;
            s.nal_n = 0;
            s.nal_overflow = false;
        }
        if s.nal_n < AU_MAX_NALS {
            s.nal_pos[s.nal_n] = start_code;
            s.nal_n += 1;
        } else {
            s.nal_overflow = true;
        }
        // the sender's AUD opens this AU, but the frame's bytes start at the next NAL
        if s.au_first_qpc == 0 && ty != NAL_AUD {
            let q = self.qpc_of_byte(prefix);
            self.st().au_first_qpc = q;
        }
        let s = self.st();
        s.in_nal = true;
        s.nal_start = prefix;
        s.nal_type = ty;
        if is_vcl(ty) {
            s.au_has_vcl = true;
            s.au_slices = s.au_slices.wrapping_add(1);
            if ty == NAL_IDR {
                s.au_flags |= AU_IDR;
            }
        } else if ty == NAL_SPS {
            s.au_flags |= AU_HAS_SPS;
        } else if ty == NAL_PPS {
            s.au_flags |= AU_HAS_PPS;
        }
        if self.hevc.load(Relaxed) {
            s.au_flags |= AU_HEVC;
        }
    }

    fn complete_nal(&self, cx: &Ctx, end: u64) {
        let (ty, start) = (self.st().nal_type, self.st().nal_start);
        if ty == NAL_SPS || ty == NAL_PPS || (ty == NAL_VPS && self.hevc.load(Relaxed)) {
            self.cache_param(cx, ty, start, end);
        } else if ty == NAL_SEI {
            self.parse_sei(cx, start, end);
        }
        self.st().in_nal = false;
    }

    /// Frame ID SEI: user_data_unregistered (type 5), size 20, fixed UUID, frameId u32 LE.
    fn parse_sei(&self, cx: &Ctx, start: u64, end: u64) {
        let mut h = start;
        while h < end && unsafe { *cx.arena.at(h) } == 0 {
            h += 1;
        }
        h += if self.hevc.load(Relaxed) { 3 } else { 2 };
        if h >= end {
            return;
        }
        let n = ((end - h) as usize).min(48);
        let mut raw = [0u8; 48];
        let mut rbsp = [0u8; 48];
        unsafe { std::ptr::copy_nonoverlapping(cx.arena.at(h), raw.as_mut_ptr(), n) };
        let m = h264::unescape(&raw[..n], &mut rbsp);
        if m < 22 || rbsp[0] != 5 || rbsp[1] != 20 || rbsp[2..18] != SEI_UUID {
            return;
        }
        let id = u32::from_le_bytes([rbsp[18], rbsp[19], rbsp[20], rbsp[21]]) as u64;
        let s = self.st();
        s.au_phone_id = id;
        self.stats.sei_frame_ids.fetch_add(1, Relaxed);
        if s.last_phone_id != 0 && id != 1 && id != s.last_phone_id + 1 {
            self.stats.frame_id_gaps.fetch_add(1, Relaxed);
        }
        s.last_phone_id = id;
    }

    fn cache_param(&self, cx: &Ctx, ty: u8, start: u64, mut end: u64) {
        while end > start && unsafe { *cx.arena.at(end - 1) } == 0 {
            end -= 1; // trailing_zero_8bits
        }
        let len = end - start;
        if !(5..=512).contains(&len) {
            return;
        }
        let len = len as usize;
        let src = unsafe { std::slice::from_raw_parts(cx.arena.at(start), len) };
        let s = self.st();
        if ty == NAL_VPS {
            if len <= s.vps_bytes.len() {
                s.vps_bytes[..len].copy_from_slice(src);
                s.vps_len = len as u32;
            }
            return;
        }
        let (dst, dlen) = if ty == NAL_SPS {
            (&mut s.sps_bytes, &mut s.sps_len)
        } else {
            (&mut s.pps_bytes, &mut s.pps_len)
        };
        if *dlen as usize == len && dst[..len] == *src {
            return;
        }
        dst[..len].copy_from_slice(src);
        *dlen = len as u32;
        if ty == NAL_SPS && self.hevc.load(Relaxed) {
            // the decoder reads the HEVC SPS itself; a new one is still a sequence change
            s.au_flags |= AU_SEQ_CHANGE;
            return;
        }
        if ty == NAL_SPS {
            let mut h = 0usize;
            while h < len && s.sps_bytes[h] == 0 {
                h += 1;
            }
            h += 2;
            let mut rbsp = [0u8; 512];
            let m = h264::unescape(&s.sps_bytes[h.min(len)..len], &mut rbsp);
            if let Some(sps) = h264::parse_sps(&rbsp[..m]) {
                if s.sps.valid {
                    s.au_flags |= AU_SEQ_CHANGE;
                }
                s.sps = sps;
                *self.sps_snapshot.lock().unwrap_or_else(|e| e.into_inner()) = sps;
                self.sps_version
                    .fetch_add(1, std::sync::atomic::Ordering::Release);
            }
        }
    }

    fn close_au(&self, cx: &Ctx, end: u64, why: CloseReason, now: u64) {
        let s = self.st();
        if !s.au_open {
            return;
        }
        s.au_open = false;
        let (au_start, au_flags, au_slices, au_phone_id, au_first_qpc, au_has_vcl) = (
            s.au_start,
            s.au_flags,
            s.au_slices,
            s.au_phone_id,
            s.au_first_qpc,
            s.au_has_vcl,
        );
        let mut it = AuItem {
            start: au_start,
            end,
            ..Default::default()
        };
        it.t.bytes = (end - au_start) as u32;
        it.t.flags = au_flags;
        it.t.slices = au_slices;
        it.t.phone_frame_id = au_phone_id;
        it.t.close = why;
        it.t.t_recv_first = au_first_qpc;
        it.t.t_recv_last = self.qpc_of_byte(end - 1);
        it.t.t_au_complete = now;
        self.stats.closed_by[why as usize].fetch_add(1, Relaxed);
        let s = self.st();
        // the H.264 parser skips its own start-code scan with these; any doubt, leave them out
        if !s.nal_overflow && s.nal_n > 0 && s.nal_pos[0] >= au_start {
            let mut ok = true;
            for k in 0..s.nal_n {
                let p = s.nal_pos[k];
                if p + 4 > end || (k > 0 && p <= s.nal_pos[k - 1]) {
                    ok = false;
                    break;
                }
                it.nals[k] = (p - au_start) as u32;
            }
            if ok {
                it.n_nals = s.nal_n as u16;
            }
        }

        let mut skip = !au_has_vcl;
        if !skip && s.waiting_idr {
            let idr = au_flags & AU_IDR != 0;
            let params = (au_flags & (AU_HAS_SPS | AU_HAS_PPS)) == (AU_HAS_SPS | AU_HAS_PPS)
                || (s.sps_len != 0 && s.pps_len != 0);
            if idr && params {
                s.waiting_idr = false;
                if s.drop_qpc != 0 {
                    let _ = self.resync_times.push(now.saturating_sub(s.drop_qpc));
                    self.stats.resyncs.fetch_add(1, Relaxed);
                    s.drop_qpc = 0;
                }
            } else {
                skip = true;
                self.stats.dropped_before_idr.fetch_add(1, Relaxed);
                self.want_idr.store(true, Relaxed);
            }
        }
        if skip {
            // the decoder still has to release these bytes: a skip marker, in order
            it.t.flags |= AU_SKIP;
            if !cx.aus.push(it) {
                hot_event(EvSource::Assembler, Ev::AuRingFull, 0, 0);
            }
            return;
        }
        if au_flags & AU_IDR != 0
            && (au_flags & (AU_HAS_SPS | AU_HAS_PPS)) != (AU_HAS_SPS | AU_HAS_PPS)
        {
            let vl = if au_flags & AU_HEVC != 0 {
                s.vps_len as usize
            } else {
                0
            };
            let (sl, pl) = (s.sps_len as usize, s.pps_len as usize);
            if vl + sl + pl <= 1020 {
                let mut b = ParamBlob {
                    len: (vl + sl + pl) as u32,
                    bytes: [0; 1020],
                };
                b.bytes[..vl].copy_from_slice(&s.vps_bytes[..vl]);
                b.bytes[vl..vl + sl].copy_from_slice(&s.sps_bytes[..sl]);
                b.bytes[vl + sl..vl + sl + pl].copy_from_slice(&s.pps_bytes[..pl]);
                if cx.params.push(b) {
                    it.t.flags |= AU_NEEDS_PARAMS;
                }
            }
        }
        s.seq += 1;
        it.t.seq = s.seq;
        self.stats.aus.fetch_add(1, Relaxed);
        if au_flags & AU_IDR != 0 {
            self.stats.idrs.fetch_add(1, Relaxed);
        }
        if !cx.aus.push(it) {
            // a lost reference frame corrupts everything until the next IDR: ask for one
            self.stats.dropped_ring_full.fetch_add(1, Relaxed);
            hot_event(EvSource::Assembler, Ev::AuRingFull, it.t.seq as u32, 0);
            if s.drop_qpc == 0 {
                s.drop_qpc = now.max(1);
            }
            s.waiting_idr = true;
            self.want_idr.store(true, Relaxed);
        }
    }

    fn try_length_close(&self, cx: &Ctx, limit: u64, now: u64) -> bool {
        let mut closed = false;
        loop {
            let s = self.st();
            if !s.have_len {
                match cx.lengths.and_then(|l| l.pop()) {
                    Some(l) => {
                        s.cur_len = l;
                        s.have_len = true;
                    }
                    None => return closed,
                }
            }
            let end = s.len_frame_pos + s.cur_len.bytes;
            if end > limit || end > s.avail {
                return closed;
            }
            if !s.au_open {
                s.au_open = true;
                s.au_start = s.len_frame_pos;
                s.nal_n = 0;
                s.nal_overflow = true; // NALs of this AU were not seen opening it
                s.au_has_vcl = true;
                s.au_flags = 0;
                s.au_slices = 0;
                let q = self.qpc_of_byte(self.st().len_frame_pos);
                self.st().au_first_qpc = q;
            }
            let s = self.st();
            if s.au_start != s.len_frame_pos {
                hot_event(EvSource::Assembler, Ev::StreamResync, 0, s.au_start);
                s.au_start = s.len_frame_pos;
                s.nal_overflow = true;
            }
            if s.in_nal {
                self.complete_nal(cx, end);
            }
            self.close_au(cx, end, CloseReason::Length, now);
            let s = self.st();
            s.len_frame_pos = end;
            s.have_len = false;
            closed = true;
        }
    }

    pub fn flush(&self, cx: &Ctx, now: u64) {
        let s = self.st();
        if !s.au_open || !s.au_has_vcl {
            return;
        }
        let avail = s.avail;
        if s.in_nal {
            self.complete_nal(cx, avail);
        }
        self.close_au(cx, avail, CloseReason::EndOfStream, now);
    }

    pub fn resync(&self, pos: u64) {
        let s = self.st();
        // the old connection's parameter sets may be of the other codec
        s.sps_len = 0;
        s.pps_len = 0;
        s.vps_len = 0;
        s.au_open = false;
        s.in_nal = false;
        s.scan = pos;
        s.len_frame_pos = pos;
        s.have_len = false;
        s.waiting_idr = true;
        self.want_idr.store(true, Relaxed);
        hot_event(EvSource::Assembler, Ev::StreamResync, 0, pos);
    }

    pub fn have_sps(&self) -> bool {
        self.st().sps.valid
    }
}

pub struct Ctx<'a> {
    pub arena: &'a Arena,
    pub aus: &'a AuRing,
    pub params: &'a ParamRing,
    pub lengths: Option<&'a LengthRing>,
}
