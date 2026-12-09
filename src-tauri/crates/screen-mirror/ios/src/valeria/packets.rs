//! Valeria packet codec: allocation-free, bounds-checked parsing and serializers into caller
//! buffers. Little-endian except H.264 data.

pub const fn fourcc(s: &[u8; 4]) -> u32 {
    ((s[0] as u32) << 24) | ((s[1] as u32) << 16) | ((s[2] as u32) << 8) | s[3] as u32
}

pub const PING: u32 = fourcc(b"ping");
pub const SYNC: u32 = fourcc(b"sync");
pub const RPLY: u32 = fourcc(b"rply");
pub const ASYN: u32 = fourcc(b"asyn");
pub const TIME: u32 = fourcc(b"time");
pub const CWPA: u32 = fourcc(b"cwpa");
pub const AFMT: u32 = fourcc(b"afmt");
pub const CVRP: u32 = fourcc(b"cvrp");
pub const CLOK: u32 = fourcc(b"clok");
pub const OG: u32 = fourcc(b"go! ");
pub const SKEW: u32 = fourcc(b"skew");
pub const STOP: u32 = fourcc(b"stop");
pub const CEPM: u32 = fourcc(b"cepm");
pub const FEED: u32 = fourcc(b"feed");
pub const TJMP: u32 = fourcc(b"tjmp");
pub const SRAT: u32 = fourcc(b"srat");
pub const SPRP: u32 = fourcc(b"sprp");
pub const TBAS: u32 = fourcc(b"tbas");
pub const RELS: u32 = fourcc(b"rels");
pub const HPD1: u32 = fourcc(b"hpd1");
pub const HPA1: u32 = fourcc(b"hpa1");
pub const NEED: u32 = fourcc(b"need");
pub const EAT: u32 = fourcc(b"eat!");
pub const HPD0: u32 = fourcc(b"hpd0");
pub const HPA0: u32 = fourcc(b"hpa0");
pub const KEYV: u32 = fourcc(b"keyv");
pub const STRK: u32 = fourcc(b"strk");
pub const IDXK: u32 = fourcc(b"idxk");
pub const BULV: u32 = fourcc(b"bulv");
pub const DICT: u32 = fourcc(b"dict");
pub const DATV: u32 = fourcc(b"datv");
pub const STRV: u32 = fourcc(b"strv");
pub const NMBV: u32 = fourcc(b"nmbv");
pub const SBUF: u32 = fourcc(b"sbuf");
pub const OPTS: u32 = fourcc(b"opts");
pub const STIA: u32 = fourcc(b"stia");
pub const SDAT: u32 = fourcc(b"sdat");
pub const SATT: u32 = fourcc(b"satt");
pub const SARY: u32 = fourcc(b"sary");
pub const SSIZ: u32 = fourcc(b"ssiz");
pub const NSMP: u32 = fourcc(b"nsmp");
pub const FDSC: u32 = fourcc(b"fdsc");
pub const VIDE: u32 = fourcc(b"vide");
pub const SOUN: u32 = fourcc(b"soun");
pub const MDIA: u32 = fourcc(b"mdia");
pub const VDIM: u32 = fourcc(b"vdim");
pub const CODC: u32 = fourcc(b"codc");
pub const AVC1: u32 = fourcc(b"avc1");
pub const EXTN: u32 = fourcc(b"extn");
pub const ASBD: u32 = fourcc(b"asbd");

#[inline]
pub fn rd16(p: &[u8]) -> u16 {
    u16::from_le_bytes([p[0], p[1]])
}
#[inline]
pub fn rd32(p: &[u8]) -> u32 {
    u32::from_le_bytes(p[..4].try_into().unwrap())
}
#[inline]
pub fn rd64(p: &[u8]) -> u64 {
    u64::from_le_bytes(p[..8].try_into().unwrap())
}
#[inline]
pub fn wr32(p: &mut [u8], v: u32) {
    p[..4].copy_from_slice(&v.to_le_bytes());
}
#[inline]
pub fn wr64(p: &mut [u8], v: u64) {
    p[..8].copy_from_slice(&v.to_le_bytes());
}
#[inline]
pub fn rd32be(p: &[u8]) -> u32 {
    u32::from_be_bytes(p[..4].try_into().unwrap())
}

pub fn subtype_name(st: u32) -> String {
    st.to_be_bytes()
        .iter()
        .map(|&b| {
            if b.is_ascii_lowercase() {
                (b - 32) as char
            } else if !(32..=126).contains(&b) {
                '?'
            } else {
                b as char
            }
        })
        .collect()
}

#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct CmTime {
    pub value: i64,
    pub scale: u32,
    pub flags: u32,
    pub epoch: u64,
}

impl CmTime {
    pub fn valid(&self) -> bool {
        (self.flags & 1) != 0 && self.scale != 0
    }
    pub fn seconds(&self) -> f64 {
        if self.valid() {
            self.value as f64 / self.scale as f64
        } else {
            0.0
        }
    }
}

pub fn read_cmtime(p: &[u8]) -> CmTime {
    CmTime {
        value: rd64(p) as i64,
        scale: rd32(&p[8..]),
        flags: rd32(&p[12..]),
        epoch: rd64(&p[16..]),
    }
}

pub fn write_cmtime(p: &mut [u8], t: &CmTime) {
    wr64(p, t.value as u64);
    wr32(&mut p[8..], t.scale);
    wr32(&mut p[12..], t.flags);
    wr64(&mut p[16..], t.epoch);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Kind {
    #[default]
    Invalid,
    Ping,
    Sync,
    Rply,
    Asyn,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Packet<'a> {
    pub kind: Kind,
    /// Including the 4-byte length.
    pub length: u32,
    pub clock_ref: u64,
    pub subtype: u32,
    pub correlation: u64,
    /// After the header (SYNC: +28, ASYN: +20, RPLY: +20).
    pub payload: &'a [u8],
}

/// `buf` must hold exactly one complete packet. Returns None if malformed.
pub fn parse_packet(buf: &[u8]) -> Option<Packet<'_>> {
    if buf.len() < 8 {
        return None;
    }
    let len = rd32(buf) as usize;
    if len < 8 || len > buf.len() {
        return None;
    }
    let mut out = Packet {
        length: len as u32,
        ..Default::default()
    };
    match rd32(&buf[4..]) {
        PING => {
            if len < 16 {
                return None;
            }
            out.kind = Kind::Ping;
        }
        SYNC => {
            if len < 28 {
                return None;
            }
            out.kind = Kind::Sync;
            out.clock_ref = rd64(&buf[8..]);
            out.subtype = rd32(&buf[16..]);
            out.correlation = rd64(&buf[20..]);
            out.payload = &buf[28..len];
        }
        ASYN => {
            if len < 20 {
                return None;
            }
            out.kind = Kind::Asyn;
            out.clock_ref = rd64(&buf[8..]);
            out.subtype = rd32(&buf[16..]);
            out.payload = &buf[20..len];
        }
        RPLY => {
            if len < 20 {
                return None;
            }
            out.kind = Kind::Rply;
            out.correlation = rd64(&buf[8..]);
            out.payload = &buf[20..len];
        }
        _ => return None,
    }
    Some(out)
}

/// Every serialized object: u32 len (includes the 8-byte header) | u32 magic | body.
#[derive(Clone, Copy, Default, Debug)]
pub struct Atom<'a> {
    pub magic: u32,
    pub body: &'a [u8],
}

/// `next` is None at the end or on a malformed atom; `malformed()` tells them apart.
pub struct AtomIter<'a> {
    rest: &'a [u8],
    bad: bool,
}

impl<'a> AtomIter<'a> {
    pub fn new(s: &'a [u8]) -> Self {
        AtomIter {
            rest: s,
            bad: false,
        }
    }
    pub fn malformed(&self) -> bool {
        self.bad
    }
    fn fail(&mut self) -> Option<Atom<'a>> {
        self.bad = true;
        self.rest = &[];
        None
    }
}

impl<'a> Iterator for AtomIter<'a> {
    type Item = Atom<'a>;
    fn next(&mut self) -> Option<Atom<'a>> {
        if self.rest.is_empty() {
            return None;
        }
        if self.rest.len() < 8 {
            return self.fail();
        }
        let len = rd32(self.rest) as usize;
        if len < 8 || len > self.rest.len() {
            return self.fail();
        }
        let a = Atom {
            magic: rd32(&self.rest[4..]),
            body: &self.rest[8..len],
        };
        self.rest = &self.rest[len..];
        Some(a)
    }
}

pub fn find_atom(body: &[u8], magic: u32) -> Option<Atom<'_>> {
    AtomIter::new(body).find(|a| a.magic == magic)
}

/// keyv entry: key atom (strk or idxk) + value atom.
#[derive(Clone, Copy, Default, Debug)]
pub struct KeyValue<'a> {
    pub is_index: bool,
    pub index: u16,
    pub key: &'a [u8],
    pub value: Atom<'a>,
}

pub fn parse_keyv(body: &[u8]) -> Option<KeyValue<'_>> {
    let mut it = AtomIter::new(body);
    let k = it.next()?;
    let v = it.next()?;
    let mut kv = KeyValue {
        value: v,
        ..Default::default()
    };
    if k.magic == STRK {
        kv.key = k.body;
    } else if k.magic == IDXK {
        if k.body.len() < 2 {
            return None;
        }
        kv.is_index = true;
        kv.index = rd16(k.body);
    } else {
        return None;
    }
    Some(kv)
}

pub fn dict_get_str<'a>(body: &'a [u8], key: &str) -> Option<Atom<'a>> {
    AtomIter::new(body)
        .filter(|a| a.magic == KEYV)
        .filter_map(|a| parse_keyv(a.body))
        .find(|kv| !kv.is_index && kv.key == key.as_bytes())
        .map(|kv| kv.value)
}

pub fn dict_get_idx(body: &[u8], idx: u16) -> Option<Atom<'_>> {
    AtomIter::new(body)
        .filter(|a| a.magic == KEYV)
        .filter_map(|a| parse_keyv(a.body))
        .find(|kv| kv.is_index && kv.index == idx)
        .map(|kv| kv.value)
}

/// nmbv: u8 type + value (3 int32, 4 int64, 5 4-byte, 6 float64).
pub fn nmbv_to_f64(a: &Atom) -> Option<f64> {
    if a.magic != NMBV || a.body.is_empty() {
        return None;
    }
    let b = a.body;
    match b[0] {
        3 | 5 if b.len() >= 5 => Some(rd32(&b[1..]) as i32 as f64),
        4 if b.len() >= 9 => Some(rd64(&b[1..]) as i64 as f64),
        6 if b.len() >= 9 => Some(f64::from_le_bytes(b[1..9].try_into().unwrap())),
        _ => None,
    }
}

#[derive(Clone, Copy, Default, Debug)]
pub struct VideoFormatDesc<'a> {
    pub width: u32,
    pub height: u32,
    pub codec: u32,
    pub avcc: &'a [u8],
}

pub fn parse_fdsc(body: &[u8]) -> Option<VideoFormatDesc<'_>> {
    let m = find_atom(body, MDIA)?;
    if m.body.len() < 4 || rd32(m.body) != VIDE {
        return None;
    }
    let mut f = VideoFormatDesc::default();
    if let Some(a) = find_atom(body, VDIM).filter(|a| a.body.len() >= 8) {
        f.width = rd32(a.body);
        f.height = rd32(&a.body[4..]);
    }
    if let Some(a) = find_atom(body, CODC).filter(|a| a.body.len() >= 4) {
        f.codec = rd32(a.body);
    }
    if let Some(extn) = find_atom(body, EXTN)
        && let Some(d49) = dict_get_idx(extn.body, 49).filter(|a| a.magic == DICT)
        && let Some(avc) = dict_get_idx(d49.body, 105).filter(|a| a.magic == DATV)
    {
        f.avcc = avc.body;
    }
    Some(f)
}

#[derive(Clone, Copy, Default, Debug)]
pub struct SampleBuffer<'a> {
    pub has_pts: bool,
    pub pts: CmTime,
    pub duration: CmTime,
    pub sdat: &'a [u8],
    pub num_samples: u32,
    pub has_fdsc: bool,
    pub fdsc_body: &'a [u8],
    pub sary: &'a [u8],
}

/// `payload` = the ASYN payload (starts with the sbuf atom).
pub fn parse_sample_buffer(payload: &[u8]) -> Option<SampleBuffer<'_>> {
    let sbuf = AtomIter::new(payload).next()?;
    if sbuf.magic != SBUF {
        return None;
    }
    let mut sb = SampleBuffer::default();
    let mut it = AtomIter::new(sbuf.body);
    for a in it.by_ref() {
        match a.magic {
            OPTS if a.body.len() >= 24 => {
                sb.pts = read_cmtime(a.body);
                sb.has_pts = true;
            }
            STIA if a.body.len() >= 72 => {
                sb.duration = read_cmtime(a.body);
                if !sb.has_pts {
                    sb.pts = read_cmtime(&a.body[24..]);
                    sb.has_pts = sb.pts.valid();
                }
            }
            SDAT => sb.sdat = a.body,
            NSMP if a.body.len() >= 4 => sb.num_samples = rd32(a.body),
            FDSC => {
                sb.has_fdsc = true;
                sb.fdsc_body = a.body;
            }
            SARY => sb.sary = a.body,
            _ => {}
        }
    }
    if it.malformed() { None } else { Some(sb) }
}

#[derive(Clone, Copy, Default, Debug)]
pub struct ParamSets<'a> {
    pub length_size: u8,
    pub sps: [&'a [u8]; 4],
    pub num_sps: usize,
    pub pps: [&'a [u8]; 4],
    pub num_pps: usize,
}

pub fn parse_avcc(c: &[u8]) -> Option<ParamSets<'_>> {
    if c.len() < 7 || c[0] != 1 {
        return None;
    }
    let mut ps = ParamSets {
        length_size: (c[4] & 3) + 1,
        ..Default::default()
    };
    let mut o = 5usize;
    let nsps = c[o] & 0x1F;
    o += 1;
    for _ in 0..nsps {
        if o + 2 > c.len() {
            return None;
        }
        let l = ((c[o] as usize) << 8) | c[o + 1] as usize;
        o += 2;
        if o + l > c.len() {
            return None;
        }
        if ps.num_sps < 4 {
            ps.sps[ps.num_sps] = &c[o..o + l];
            ps.num_sps += 1;
        }
        o += l;
    }
    if o + 1 > c.len() {
        return None;
    }
    let npps = c[o];
    o += 1;
    for _ in 0..npps {
        if o + 2 > c.len() {
            return None;
        }
        let l = ((c[o] as usize) << 8) | c[o + 1] as usize;
        o += 2;
        if o + l > c.len() {
            return None;
        }
        if ps.num_pps < 4 {
            ps.pps[ps.num_pps] = &c[o..o + l];
            ps.num_pps += 1;
        }
        o += l;
    }
    (ps.num_sps > 0 && ps.num_pps > 0).then_some(ps)
}

/// Writes SPS/PPS as Annex-B (4-byte start codes). Returns bytes written, 0 if it does not fit.
pub fn param_sets_to_annexb(ps: &ParamSets, out: &mut [u8]) -> usize {
    let mut o = 0usize;
    for s in ps.sps[..ps.num_sps]
        .iter()
        .chain(ps.pps[..ps.num_pps].iter())
    {
        if o + 4 + s.len() > out.len() {
            return 0;
        }
        out[o..o + 4].copy_from_slice(&[0, 0, 0, 1]);
        out[o + 4..o + 4 + s.len()].copy_from_slice(s);
        o += 4 + s.len();
    }
    o
}

/// In place, 4-byte lengths to 00 00 00 01. Returns (ok, idr, nals).
pub fn avcc_to_annexb_in_place(p: &mut [u8]) -> (bool, bool, u32) {
    avcc_to_annexb_in_place_starts(p, &mut [])
}

/// Also records each NAL's `00 00 01` offset in `starts` while it fits.
pub fn avcc_to_annexb_in_place_starts(p: &mut [u8], starts: &mut [u32]) -> (bool, bool, u32) {
    let n = p.len();
    let (mut idr, mut nals) = (false, 0u32);
    let mut o = 0usize;
    while o + 4 <= n {
        let l = rd32be(&p[o..]) as usize;
        if l == 0 || l > n - o - 4 {
            return (false, idr, nals);
        }
        p[o..o + 4].copy_from_slice(&[0, 0, 0, 1]);
        if p[o + 4] & 0x1F == 5 {
            idr = true;
        }
        if let Some(s) = starts.get_mut(nals as usize) {
            *s = (o + 1) as u32;
        }
        nals += 1;
        o += 4 + l;
    }
    (o == n, idr, nals)
}

// Serializers (host -> device) return the bytes written. PING: qvh and Windows answer a=0,
// macOS QuickTime a=1; both work.

pub fn write_ping(b: &mut [u8], a: u32) -> usize {
    wr32(b, 16);
    wr32(&mut b[4..], PING);
    wr32(&mut b[8..], a);
    wr32(&mut b[12..], 1);
    16
}

/// NEED, HPD0, HPA0.
pub fn write_asyn(b: &mut [u8], clock_ref: u64, subtype: u32) -> usize {
    wr32(b, 20);
    wr32(&mut b[4..], ASYN);
    wr64(&mut b[8..], clock_ref);
    wr32(&mut b[16..], subtype);
    20
}

/// CWPA, CVRP, CLOK.
pub fn write_rply_clock(b: &mut [u8], corr: u64, clock_ref: u64) -> usize {
    wr32(b, 28);
    wr32(&mut b[4..], RPLY);
    wr64(&mut b[8..], corr);
    wr32(&mut b[16..], 0);
    wr64(&mut b[20..], clock_ref);
    28
}

pub fn write_rply_time(b: &mut [u8], corr: u64, t: &CmTime) -> usize {
    wr32(b, 44);
    wr32(&mut b[4..], RPLY);
    wr64(&mut b[8..], corr);
    wr32(&mut b[16..], 0);
    write_cmtime(&mut b[20..], t);
    44
}

pub fn write_rply_skew(b: &mut [u8], corr: u64, skew: f64) -> usize {
    wr32(b, 28);
    wr32(&mut b[4..], RPLY);
    wr64(&mut b[8..], corr);
    wr32(&mut b[16..], 0);
    b[20..28].copy_from_slice(&skew.to_le_bytes());
    28
}

/// OG, STOP, and unknown SYNCs.
pub fn write_rply_empty(b: &mut [u8], corr: u64) -> usize {
    wr32(b, 24);
    wr32(&mut b[4..], RPLY);
    wr64(&mut b[8..], corr);
    wr32(&mut b[16..], 0);
    wr32(&mut b[20..], 0);
    24
}

/// AFMT reply: RPLY + dict {"Error": nmbv int32 0} (62 bytes).
pub fn write_rply_afmt(b: &mut [u8], corr: u64) -> usize {
    const DICT_BYTES: [u8; 42] = [
        0x2A, 0, 0, 0, b't', b'c', b'i', b'd', 0x22, 0, 0, 0, b'v', b'y', b'e', b'k', 0x0D, 0, 0,
        0, b'k', b'r', b't', b's', b'E', b'r', b'r', b'o', b'r', 0x0D, 0, 0, 0, b'v', b'b', b'm',
        b'n', 3, 0, 0, 0, 0,
    ];
    wr32(b, 62);
    wr32(&mut b[4..], RPLY);
    wr64(&mut b[8..], corr);
    wr32(&mut b[16..], 0);
    b[20..62].copy_from_slice(&DICT_BYTES);
    62
}

pub struct DictWriter<'a> {
    b: &'a mut [u8],
    o: usize,
    ok: bool,
}

impl<'a> DictWriter<'a> {
    pub fn new(b: &'a mut [u8]) -> Self {
        DictWriter { b, o: 0, ok: true }
    }
    pub fn open(&mut self, magic: u32) -> usize {
        let at = self.o;
        self.put32(0);
        self.put32(magic);
        at
    }
    pub fn close(&mut self, at: usize) {
        if self.ok {
            let n = (self.o - at) as u32;
            wr32(&mut self.b[at..], n);
        }
    }
    pub fn str_key(&mut self, s: &str) {
        let a = self.open(STRK);
        self.put_bytes(s.as_bytes());
        self.close(a);
    }
    pub fn bool_value(&mut self, v: bool) {
        let a = self.open(BULV);
        self.put_bytes(&[v as u8]);
        self.close(a);
    }
    pub fn f64_value(&mut self, v: f64) {
        let a = self.open(NMBV);
        self.put_bytes(&[6]);
        self.put_bytes(&v.to_le_bytes());
        self.close(a);
    }
    pub fn i32_value(&mut self, v: i32) {
        let a = self.open(NMBV);
        self.put_bytes(&[3]);
        self.put_bytes(&v.to_le_bytes());
        self.close(a);
    }
    pub fn str_value(&mut self, s: &str) {
        let a = self.open(STRV);
        self.put_bytes(s.as_bytes());
        self.close(a);
    }
    pub fn data_value(&mut self, p: &[u8]) {
        let a = self.open(DATV);
        self.put_bytes(p);
        self.close(a);
    }
    pub fn put32(&mut self, v: u32) {
        self.put_bytes(&v.to_le_bytes());
    }
    pub fn put64(&mut self, v: u64) {
        self.put_bytes(&v.to_le_bytes());
    }
    pub fn put_bytes(&mut self, p: &[u8]) {
        if self.o + p.len() > self.b.len() {
            self.ok = false;
            return;
        }
        self.b[self.o..self.o + p.len()].copy_from_slice(p);
        self.o += p.len();
    }
    pub fn finish(&self) -> usize {
        if self.ok { self.o } else { 0 }
    }
}

/// HPD1: ASYN, clockRef 1, dict {Valeria, HEVCDecoderSupports444, DisplaySize {Width, Height}}
/// (byte-identical to qvh's fixture for 1920x1200).
pub fn write_hpd1(b: &mut [u8], width: f64, height: f64, valeria: bool) -> usize {
    let mut w = DictWriter::new(b);
    let pkt = w.open(ASYN);
    w.put64(1);
    w.put32(HPD1);
    let d = w.open(DICT);
    let kv = w.open(KEYV);
    w.str_key("Valeria");
    w.bool_value(valeria);
    w.close(kv);
    let kv = w.open(KEYV);
    w.str_key("HEVCDecoderSupports444");
    w.bool_value(true);
    w.close(kv);
    let kv = w.open(KEYV);
    w.str_key("DisplaySize");
    let ds = w.open(DICT);
    let k2 = w.open(KEYV);
    w.str_key("Width");
    w.f64_value(width);
    w.close(k2);
    let k2 = w.open(KEYV);
    w.str_key("Height");
    w.f64_value(height);
    w.close(k2);
    w.close(ds);
    w.close(kv);
    w.close(d);
    w.close(pkt);
    w.finish()
}

/// AudioStreamBasicDescription as SYNC AFMT carries it (40 bytes, little-endian).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AudioFormat {
    pub rate: f64,
    pub format: u32,
    pub flags: u32,
    pub bytes_per_frame: u32,
    pub channels: u32,
    pub bits: u32,
}

impl AudioFormat {
    /// Interleaved signed 16-bit little-endian LPCM, mono or stereo: what playback takes as is.
    pub fn is_s16(&self) -> bool {
        const FLOAT: u32 = 1;
        const BIG_ENDIAN: u32 = 2;
        const NON_INTERLEAVED: u32 = 0x20;
        self.format == fourcc(b"lpcm")
            && self.flags & (FLOAT | BIG_ENDIAN | NON_INTERLEAVED) == 0
            && self.bits == 16
            && (1..=2).contains(&self.channels)
            && self.bytes_per_frame == 2 * self.channels
    }
}

/// The ASBD at the start of a SYNC AFMT payload; None if short or the rate is not sane.
pub fn parse_asbd(b: &[u8]) -> Option<AudioFormat> {
    if b.len() < 40 {
        return None;
    }
    let rate = f64::from_le_bytes(b[0..8].try_into().ok()?);
    if !(8000.0..=192000.0).contains(&rate) {
        return None;
    }
    Some(AudioFormat {
        rate,
        format: rd32(&b[8..]),
        flags: rd32(&b[12..]),
        bytes_per_frame: rd32(&b[24..]),
        channels: rd32(&b[28..]),
        bits: rd32(&b[32..]),
    })
}

/// HPA1: ASYN, clockRef = device audio clock (from CWPA), dict as qvh sends it (337 bytes).
pub fn write_hpa1(b: &mut [u8], device_audio_clock: u64) -> usize {
    let mut w = DictWriter::new(b);
    let pkt = w.open(ASYN);
    w.put64(device_audio_clock);
    w.put32(HPA1);
    let d = w.open(DICT);
    let kv = w.open(KEYV);
    w.str_key("BufferAheadInterval");
    w.f64_value(0.07300000000000001);
    w.close(kv);
    let kv = w.open(KEYV);
    w.str_key("deviceUID");
    w.str_value("Valeria");
    w.close(kv);
    let kv = w.open(KEYV);
    w.str_key("ScreenLatency");
    w.f64_value(0.04);
    w.close(kv);
    let kv = w.open(KEYV);
    w.str_key("formats");
    {
        // ASBD (48 kHz, lpcm, flags 0x0C, 4/1/4/2/16) + f64 48000 + f64 48000
        let mut asbd = [0u8; 56];
        let sr = 48000.0f64.to_le_bytes();
        asbd[0..8].copy_from_slice(&sr);
        wr32(&mut asbd[8..], fourcc(b"lpcm"));
        wr32(&mut asbd[12..], 0x0C);
        wr32(&mut asbd[16..], 4);
        wr32(&mut asbd[20..], 1);
        wr32(&mut asbd[24..], 4);
        wr32(&mut asbd[28..], 2);
        wr32(&mut asbd[32..], 16);
        wr32(&mut asbd[36..], 0);
        asbd[40..48].copy_from_slice(&sr);
        asbd[48..56].copy_from_slice(&sr);
        w.data_value(&asbd);
    }
    w.close(kv);
    let kv = w.open(KEYV);
    w.str_key("EDIDAC3Support");
    w.i32_value(0);
    w.close(kv);
    let kv = w.open(KEYV);
    w.str_key("deviceName");
    w.str_value("Valeria");
    w.close(kv);
    w.close(d);
    w.close(pkt);
    w.finish()
}
