//! What the phone says about its audio over RTSP: SET_PARAMETER volume, now playing (DMAP),
//! FLUSH's `RTP-Info`.

/// `volume: -12.500000` (dB, -30 to 0; -144 is mute) from a `text/parameters` body.
pub fn parse_volume(body: &str) -> Option<f32> {
    body.lines().find_map(|l| l.trim().strip_prefix("volume:")).and_then(|v| v.trim().parse::<f32>().ok()).filter(|v| v.is_finite())
}

/// The sender's slider as a linear gain: dB to amplitude, mute at -144 (or anything below -60).
pub fn gain_of_db(db: f32) -> f32 {
    if db <= -60.0 { 0.0 } else { 10f32.powf(db.min(0.0) / 20.0) }
}

/// `seq=1234;rtptime=5678` from FLUSH's `RTP-Info`.
pub fn rtp_info_seq(h: &str) -> Option<u16> {
    h.split(';').find_map(|p| p.trim().strip_prefix("seq=")).and_then(|s| s.trim().parse::<u32>().ok()).map(|s| s as u16)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NowPlaying {
    pub title: String,
    pub artist: String,
    pub album: String,
}

impl NowPlaying {
    pub fn is_empty(&self) -> bool {
        self.title.is_empty() && self.artist.is_empty() && self.album.is_empty()
    }
}

/// DMAP (`application/x-dmap-tagged`): items of a 4-byte tag, a big-endian u32 length and the
/// value, the useful ones inside an `mlit` container. Unknown tags are skipped; a length past
/// the end stops the walk.
pub fn parse_dmap(body: &[u8]) -> NowPlaying {
    let mut np = NowPlaying::default();
    walk(body, &mut np, 0);
    np
}

fn walk(mut b: &[u8], np: &mut NowPlaying, depth: u32) {
    while b.len() >= 8 {
        let tag = &b[..4];
        let len = u32::from_be_bytes([b[4], b[5], b[6], b[7]]) as usize;
        let Some(v) = b.get(8..8 + len) else { return };
        let text = || String::from_utf8_lossy(v).chars().filter(|c| !c.is_control()).take(200).collect::<String>();
        match tag {
            b"mlit" | b"mlcl" | b"mcon" if depth < 4 => walk(v, np, depth + 1),
            b"minm" => np.title = text(),
            b"asar" => np.artist = text(),
            b"asal" => np.album = text(),
            _ => {}
        }
        b = &b[8 + len..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(tag: &[u8; 4], v: &[u8]) -> Vec<u8> {
        let mut o = tag.to_vec();
        o.extend_from_slice(&(v.len() as u32).to_be_bytes());
        o.extend_from_slice(v);
        o
    }

    #[test]
    fn volume_and_gain() {
        assert_eq!(parse_volume("volume: -20.000000\r\n"), Some(-20.0));
        assert_eq!(parse_volume("progress: 1/2/3\r\nvolume: -144.0\r\n"), Some(-144.0));
        assert_eq!(parse_volume("volume: loud"), None);
        assert_eq!(parse_volume("volume: NaN"), None);
        assert!((gain_of_db(-20.0) - 0.1).abs() < 1e-6);
        assert_eq!(gain_of_db(0.0), 1.0);
        assert_eq!(gain_of_db(5.0), 1.0);
        assert_eq!(gain_of_db(-144.0), 0.0);
        assert!(gain_of_db(-30.0) > 0.03);
    }

    #[test]
    fn rtp_info() {
        assert_eq!(rtp_info_seq("seq=12345;rtptime=678"), Some(12345));
        assert_eq!(rtp_info_seq("rtptime=678; seq=7"), Some(7));
        assert_eq!(rtp_info_seq("rtptime=678"), None);
    }

    #[test]
    fn dmap_now_playing() {
        let mut inner = item(b"minm", "Song \u{e9}".as_bytes());
        inner.extend(item(b"asar", b"Artist"));
        inner.extend(item(b"asal", b"Album"));
        inner.extend(item(b"astm", &[0, 0, 1, 0]));
        let body = item(b"mlit", &inner);
        let np = parse_dmap(&body);
        assert_eq!(np, NowPlaying { title: "Song \u{e9}".into(), artist: "Artist".into(), album: "Album".into() });
        // truncated: what parsed before the bad length is kept, no panic
        let mut bad = item(b"minm", b"T");
        bad.extend_from_slice(b"asar\xff\xff\xff\xffxx");
        assert_eq!(parse_dmap(&bad).title, "T");
        assert!(parse_dmap(&[1, 2, 3]).is_empty());
    }
}
