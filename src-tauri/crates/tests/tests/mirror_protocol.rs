//! Protocol codec and session checks against quicktime_video_hack's MIT fixtures
//! (data/mirror/qvh_fixtures, fetched by scripts/fetch-deps.sh). Every test skips when they are
//! missing.

use screen_mirror_windows::frame::{FR_IDR, FrameRecord};
use screen_mirror_windows::ingest::FrameSink;
use screen_mirror_windows::nal::find_start_code;
use screen_mirror_windows::options::Options;
use screen_mirror_windows::valeria::packets::*;
use screen_mirror_windows::valeria::session::{Io, ReplySink, State, ValeriaSession};

fn fixtures_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("data/mirror/qvh_fixtures")
}

fn have_fixtures() -> bool {
    let dir = fixtures_dir();
    let ok = dir.join("asyn-feed").is_file();
    if !ok {
        eprintln!("skipped: no quicktime_video_hack fixtures at {} (run bash scripts/fetch-deps.sh)", dir.display());
    }
    ok
}

fn load(name: &str) -> Vec<u8> {
    let p = fixtures_dir().join(name);
    std::fs::read(&p).unwrap_or_else(|_| panic!("missing fixture {}", p.display()))
}

/// Fixtures saved without the 4-byte length prefix get one.
fn packet(name: &str) -> Vec<u8> {
    let b = load(name);
    if b.len() >= 4 && rd32(&b) as usize != b.len() {
        let mut p = vec![0u8; 4 + b.len()];
        let n = p.len() as u32;
        wr32(&mut p, n);
        p[4..].copy_from_slice(&b);
        return p;
    }
    b
}

#[test]
fn serializers() {
    if !have_fixtures() {
        return;
    }
    let mut b = [0u8; 512];
    let hpd1 = packet("asyn-hpd1");
    let n = write_hpd1(&mut b, 1920.0, 1200.0, true);
    assert_eq!(&b[..n], &hpd1[..]);

    let hpa1 = packet("asyn-hpa1");
    let m = write_hpa1(&mut b, rd64(&hpa1[8..]));
    assert_eq!(&b[..m], &hpa1[..]);

    let afmt_req = packet("afmt-request");
    let afmt_rep = packet("afmt-reply");
    let pk = parse_packet(&afmt_req).unwrap();
    assert!(pk.kind == Kind::Sync && pk.subtype == AFMT);
    let n = write_rply_afmt(&mut b, pk.correlation);
    assert_eq!(&b[..n], &afmt_rep[..]);

    let need = packet("asyn-need");
    assert_eq!(write_asyn(&mut b, rd64(&need[8..]), NEED), 20);
    assert_eq!(&b[..20], &need[..20]);
    let hpd0 = packet("asyn-hpd0");
    assert_eq!(write_asyn(&mut b, 1, HPD0), 20);
    assert_eq!(&b[..20], &hpd0[..20]);

    // Clock replies: exact bytes given the fixture's correlation id and clock value.
    for (rq, rp) in [
        ("cwpa-request1", "cwpa-reply1"),
        ("cvrp-request", "cvrp-reply"),
        ("clok-request", "clok-reply"),
    ] {
        let req = packet(rq);
        let rep = packet(rp);
        let pk = parse_packet(&req).unwrap();
        assert_eq!(pk.kind, Kind::Sync);
        let n = write_rply_clock(&mut b, pk.correlation, rd64(&rep[20..]));
        assert_eq!(&b[..n], &rep[..], "{rq}");
    }
    let (sq, sr) = (packet("skew-request"), packet("skew-reply"));
    let pk = parse_packet(&sq).unwrap();
    assert_eq!(pk.subtype, SKEW);
    let n = write_rply_skew(&mut b, pk.correlation, 48000.0);
    assert_eq!(&b[..n], &sr[..]);
    for (rq, rp, st) in [
        ("stop-request", "stop-reply", STOP),
        ("og-request", "og-reply", OG),
    ] {
        let (q, r) = (packet(rq), packet(rp));
        let pk = parse_packet(&q).unwrap();
        assert_eq!(pk.subtype, st);
        let n = write_rply_empty(&mut b, pk.correlation);
        assert_eq!(&b[..n], &r[..]);
    }
    let (tq, tr) = (packet("time-request1"), packet("time-reply1"));
    let pk = parse_packet(&tq).unwrap();
    assert_eq!(pk.subtype, TIME);
    let n = write_rply_time(&mut b, pk.correlation, &read_cmtime(&tr[20..]));
    assert_eq!(&b[..n], &tr[..]);
    let mut ping = [0u8; 16];
    assert_eq!(write_ping(&mut ping, 0), 16);
    assert!(rd32(&ping[4..]) == PING && rd32(&ping[12..]) == 1);
}

#[test]
fn feed() {
    if !have_fixtures() {
        return;
    }
    let feed = packet("asyn-feed");
    let pk = parse_packet(&feed).unwrap();
    assert!(pk.kind == Kind::Asyn && pk.subtype == FEED);
    let sb = parse_sample_buffer(pk.payload).unwrap();
    assert!(
        sb.sdat.len() == 90750
            && sb.has_fdsc
            && sb.num_samples == 1
            && sb.has_pts
            && sb.pts.scale == 1_000_000_000
    );
    let f = parse_fdsc(sb.fdsc_body).unwrap();
    assert!(f.width == 1126 && f.height == 2436 && f.codec == AVC1 && f.avcc.len() == 36);
    let ps = parse_avcc(f.avcc).unwrap();
    assert!(ps.length_size == 4 && ps.num_sps == 1 && ps.num_pps == 1);
    assert!(
        ps.sps[0].len() == 17
            && ps.sps[0][0] & 0x1F == 7
            && ps.pps[0].len() == 4
            && ps.pps[0][0] & 0x1F == 8
    );
    let mut ab = [0u8; 256];
    let an = param_sets_to_annexb(&ps, &mut ab);
    assert!(an == 4 + 17 + 4 + 4 && ab[3] == 1 && ab[4] & 0x1F == 7 && ab[25] & 0x1F == 8);
    // In-place conversion: 2 NALs (SEI + IDR); the start-code scanner must agree.
    let mut s = sb.sdat.to_vec();
    let (ok, idr, nals) = avcc_to_annexb_in_place(&mut s);
    assert!(ok && idr && nals == 2);
    let (mut p, mut found) = (0, 0);
    loop {
        p = find_start_code(&s, p, s.len());
        if p >= s.len() {
            break;
        }
        if s[p + 3] == 0x06 || s[p + 3] & 0x1F == 5 {
            found += 1;
        }
        p += 3;
    }
    assert!(found >= 2);

    let nofdsc = packet("asyn-feed-nofdsc");
    let pk = parse_packet(&nofdsc).unwrap();
    let sb = parse_sample_buffer(pk.payload).unwrap();
    assert!(!sb.has_fdsc && sb.pts.value < 0 && !sb.sdat.is_empty());
    let mut s2 = sb.sdat.to_vec();
    let (ok, idr, nals) = avcc_to_annexb_in_place(&mut s2);
    assert!(ok && !idr && nals == 1);

    let empty = packet("asyn-feed-ttas-only");
    let pk = parse_packet(&empty).unwrap();
    assert!(parse_sample_buffer(pk.payload).unwrap().sdat.is_empty());

    // Malformed lengths never read out of bounds.
    let mut bad = feed.clone();
    wr32(&mut bad[20..], 0xFFFFFF); // sbuf length beyond the packet
    let pk = parse_packet(&bad).unwrap();
    assert!(parse_sample_buffer(pk.payload).is_none());
    let mut junk = [0u8, 0, 0, 200, 1, 2, 3, 4];
    assert!(!avcc_to_annexb_in_place(&mut junk).0);
}

#[derive(Default)]
struct CountSink {
    params: u32,
    pics: u32,
    idrs: u32,
    w: u32,
    h: u32,
    audio_bytes: usize,
    audio_format: Option<AudioFormat>,
}

impl FrameSink for CountSink {
    fn on_audio(&mut self, pcm: &[u8]) {
        self.audio_bytes += pcm.len();
    }
    fn on_audio_format(&mut self, f: &AudioFormat) {
        self.audio_format = Some(*f);
    }
    fn on_params(&mut self, _: &[u8]) {
        self.params += 1;
    }
    fn on_picture(&mut self, p: &[u8], r: &mut FrameRecord) {
        self.pics += 1;
        if r.flags & FR_IDR != 0 {
            self.idrs += 1;
        }
        if p.len() > 4 && p[..4] != [0, 0, 0, 1] {
            self.idrs += 2; // not Annex-B: poisons the count
        }
    }
    fn on_expected_size(&mut self, w: u32, h: u32) {
        self.w = w;
        self.h = h;
    }
}

#[derive(Default)]
struct CaptureReplies {
    sent: Vec<Vec<u8>>,
}

impl ReplySink for CaptureReplies {
    fn send(&mut self, p: &[u8]) -> bool {
        self.sent.push(p.to_vec());
        true
    }
}

impl CaptureReplies {
    fn count(&self, magic: u32, sub: u32) -> usize {
        self.sent
            .iter()
            .filter(|s| {
                s.len() >= 8
                    && rd32(&s[4..]) == magic
                    && (sub == 0 || (s.len() >= 20 && rd32(&s[16..]) == sub))
            })
            .count()
    }
}

/// `pieces`: deliver the stream in these sizes (cycled), each a short read, splitting packets.
fn session(chunk: u32, audio: bool, pieces: &[u32]) {
    let mut stream = Vec::new();
    let mut ping = [0u8; 16];
    write_ping(&mut ping, 0);
    stream.extend_from_slice(&ping);
    for n in [
        "cwpa-request1",
        "afmt-request",
        "cvrp-request",
        "asyn-sprp",
        "asyn-tbas",
        "asyn-srat",
        "clok-request",
        "time-request1",
        "asyn-feed",
        "asyn-feed-nofdsc",
        "asyn-feed-ttas-only",
        "asyn-eat",
        "skew-request",
        "og-request",
        "stop-request",
        "asyn-feed-nofdsc",
    ] {
        stream.extend_from_slice(&packet(n));
    }
    let o = Options {
        video_only: !audio,
        ..Default::default()
    };
    let mut sink = CountSink::default();
    let mut rep = CaptureReplies::default();
    let mut s = ValeriaSession::new(o.session_config(), 4 << 20).unwrap();
    let (mut off, mut pi) = (0usize, 0usize);
    while off < stream.len() {
        let want = if pieces.is_empty() {
            chunk
        } else {
            pieces[pi % pieces.len()]
        };
        pi += 1;
        let n = (want as usize).min(stream.len() - off);
        let win = if pieces.is_empty() {
            chunk
        } else {
            ((n as u32 + 511) & !511) + 512
        }; // window > n: a short read
        let w = s.next_read_window(win).expect("ring window");
        unsafe { std::ptr::copy_nonoverlapping(stream.as_ptr().add(off), w, n) };
        let mut io = Io {
            sink: &mut sink,
            replies: Some(&mut rep),
        };
        assert!(
            s.on_read_complete(w, n as u32, 1, &mut io),
            "{}",
            s.last_error()
        );
        off += n;
    }
    assert_eq!(s.state(), State::Streaming);
    assert_eq!(rep.count(PING, 0), 1);
    assert_eq!(rep.count(ASYN, HPD1), 4); // 2 after PING + 2 at CWPA
    assert_eq!(rep.count(ASYN, HPA1), audio as usize);
    assert_eq!(rep.count(RPLY, 0), 8); // CWPA AFMT CVRP CLOK TIME SKEW OG STOP
    assert_eq!(rep.count(ASYN, NEED), 1 + 4); // CVRP + one per FEED
    assert!(sink.w == 1126 && sink.h == 2436);
    assert!(sink.params >= 1);
    assert!(sink.pics == 3 && sink.idrs == 1); // IDR, then 2 P frames (empty FEED skipped)
    let sc = s
        .stats()
        .split_copies
        .load(std::sync::atomic::Ordering::Relaxed);
    assert!(if pieces.is_empty() { sc == 0 } else { sc > 0 });
}

#[test]
fn session_full_transfers() {
    if !have_fixtures() {
        return;
    }
    for c in [512u32, 4096, 65536, 1 << 20] {
        session(c, true, &[]);
    }
}

#[test]
fn session_video_only() {
    if !have_fixtures() {
        return;
    }
    session(65536, false, &[]);
}

#[test]
fn session_split_packets() {
    if !have_fixtures() {
        return;
    }
    session(0, true, &[1, 2, 3, 5, 700, 3, 9000, 1, 2, 40000, 7]);
}

#[test]
fn session_three_byte_transfers() {
    if !have_fixtures() {
        return;
    }
    session(0, true, &[3]);
}

/// Feeds whole packets (one per transfer) to a session.
fn feed_all(s: &mut ValeriaSession, sink: &mut CountSink, rep: &mut CaptureReplies, names: &[&str]) {
    for n in names {
        let p = if *n == "ping" {
            let mut ping = [0u8; 16];
            write_ping(&mut ping, 0);
            ping.to_vec()
        } else {
            packet(n)
        };
        let w = s.next_read_window(((p.len() as u32 + 511) & !511) + 512).expect("ring window");
        unsafe { std::ptr::copy_nonoverlapping(p.as_ptr(), w, p.len()) };
        let mut io = Io { sink: &mut *sink, replies: Some(&mut *rep) };
        assert!(s.on_read_complete(w, p.len() as u32, 1, &mut io), "{}", s.last_error());
    }
}

fn audio_only_session() -> ValeriaSession {
    let o = Options { audio_only: true, ..Default::default() };
    assert!(o.session_config().audio_only && !o.session_config().video_only);
    ValeriaSession::new(o.session_config(), 4 << 20).unwrap()
}

/// Screen audio (qvh `audio`): HPA1 without HPD1, never a NEED; a FEED the phone sends anyway is
/// dropped unparsed; EAT! PCM and the AFMT format reach the sink.
#[test]
fn session_audio_only() {
    if !have_fixtures() {
        return;
    }
    let mut s = audio_only_session();
    let mut sink = CountSink::default();
    let mut rep = CaptureReplies::default();
    feed_all(&mut s, &mut sink, &mut rep, &["ping", "cwpa-request1", "afmt-request"]);
    assert_eq!(s.state(), State::Streaming, "no CVRP comes without video: CWPA starts it");
    feed_all(
        &mut s,
        &mut sink,
        &mut rep,
        &["asyn-eat", "skew-request", "og-request", "cvrp-request", "asyn-feed", "asyn-feed-nofdsc", "clok-request", "time-request1", "stop-request", "asyn-eat"],
    );
    assert_eq!(rep.count(PING, 0), 1);
    assert_eq!(rep.count(ASYN, HPD1), 0, "no video negotiated");
    assert_eq!(rep.count(ASYN, HPA1), 1);
    assert_eq!(rep.count(ASYN, NEED), 0, "no frame ever asked for");
    assert_eq!(rep.count(RPLY, 0), 8); // CWPA AFMT SKEW OG CVRP CLOK TIME STOP
    assert_eq!(s.stats().video_dropped.load(std::sync::atomic::Ordering::Relaxed), 2);
    assert_eq!(sink.pics + sink.params, 0, "no picture, no parameter set");
    assert_eq!(sink.w, 0, "the CVRP format is not applied");
    assert!(sink.audio_bytes > 0 && sink.audio_bytes % 4 == 0);
    let f = sink.audio_format.expect("AFMT");
    assert_eq!(f.rate, 48000.0);
    assert!(f.is_s16() && f.channels == 2, "{f:?}");
    assert!(!s.hpd1_fallback());
    // stop: HPA0 then HPD0; one RELS (the audio clock) completes it without HPD1
    let mut io = Io { sink: &mut sink, replies: Some(&mut rep) };
    s.begin_stop(&mut io);
    assert_eq!(rep.count(ASYN, HPA0), 1);
    feed_all(&mut s, &mut sink, &mut rep, &["asyn-rels"]);
    assert!(s.stopped());
}

/// A phone that waits for HPD1 gets it once, 1.5 s after PING, and still no NEED.
#[test]
fn session_audio_only_hpd1_fallback() {
    if !have_fixtures() {
        return;
    }
    use screen_mirror_windows::qpc::{freq, qpc};
    let mut s = audio_only_session();
    let mut sink = CountSink::default();
    let mut rep = CaptureReplies::default();
    feed_all(&mut s, &mut sink, &mut rep, &["ping"]);
    let t = qpc();
    s.tick(t, &mut Io { sink: &mut sink, replies: Some(&mut rep) });
    assert_eq!(rep.count(ASYN, HPD1), 0, "not yet");
    s.tick(t + 2 * freq(), &mut Io { sink: &mut sink, replies: Some(&mut rep) });
    assert!(s.hpd1_fallback());
    assert_eq!(rep.count(ASYN, HPD1), 2);
    s.tick(t + 4 * freq(), &mut Io { sink: &mut sink, replies: Some(&mut rep) });
    assert_eq!(rep.count(ASYN, HPD1), 2, "once");
    feed_all(&mut s, &mut sink, &mut rep, &["cwpa-request1", "afmt-request", "cvrp-request", "asyn-feed", "asyn-eat"]);
    assert_eq!(rep.count(ASYN, HPD1), 4, "and at CWPA, in the mirror's order");
    assert_eq!(rep.count(ASYN, NEED), 0);
    assert_eq!(sink.pics, 0);
    assert!(sink.audio_bytes > 0);
}

#[test]
fn asbd_parse() {
    if !have_fixtures() {
        return;
    }
    let p = packet("afmt-request");
    let pk = parse_packet(&p).unwrap();
    let f = parse_asbd(pk.payload).unwrap();
    assert_eq!((f.rate, f.channels, f.bits, f.bytes_per_frame), (48000.0, 2, 16, 4));
    assert!(f.is_s16());
    assert!(parse_asbd(&pk.payload[..39]).is_none());
    let mut float = pk.payload.to_vec();
    wr32(&mut float[12..], 0x09);
    assert!(!parse_asbd(&float).unwrap().is_s16());
}

