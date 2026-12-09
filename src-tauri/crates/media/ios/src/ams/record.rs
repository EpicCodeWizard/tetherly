//! Raw AMS notification record / replay. Lines are `<t_us> <rc|eu|ea> <hex>`, `#` comments.
//! Writes happen on a separate thread so the notification path never touches the file.

use super::client::{AmsChar, AmsHub};
use std::io::Write;
use std::path::Path;

pub struct Recorder;

impl Recorder {
    pub fn create(path: &Path, hub: &AmsHub) -> std::io::Result<()> {
        let mut file = std::io::BufWriter::new(std::fs::File::create(path)?);
        writeln!(
            file,
            "# ancs-bridge AMS raw notifications: <t_us> <char> <hex>"
        )?;
        file.flush()?;
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        std::thread::Builder::new()
            .name("ams-record".into())
            .spawn(move || {
                for line in rx {
                    let _ = writeln!(file, "{line}");
                    let _ = file.flush();
                }
            })?;
        let h = hub.clone();
        hub.set_recorder(move |ch, bytes, t| {
            let _ = tx.send(format_line(h.t_us(t), ch, bytes));
        });
        Ok(())
    }
}

pub fn format_line(t_us: u64, ch: AmsChar, bytes: &[u8]) -> String {
    let mut s = format!("{t_us} {} ", ch.tag());
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recorded {
    pub t_us: u64,
    pub ch: AmsChar,
    pub bytes: Vec<u8>,
}

#[cfg(test)]
pub fn parse_line(line: &str) -> Option<Recorded> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let mut it = line.split_whitespace();
    let t_us = it.next()?.parse().ok()?;
    let ch = AmsChar::from_tag(it.next()?)?;
    let hex = it.next().unwrap_or("");
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    Some(Recorded { t_us, ch, bytes })
}

/// Replays with relative timestamps as `t_rx` anchors (no sleeping); returns the count.
#[cfg(test)]
pub fn replay(hub: &AmsHub, text: &str, base: std::time::Instant) -> usize {
    let mut n = 0;
    for r in text.lines().filter_map(parse_line) {
        hub.on_notify(
            r.ch,
            &r.bytes,
            base + std::time::Duration::from_micros(r.t_us),
        );
        n += 1;
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ams::client::{Characteristics, HubConfig};
    use crate::ams::fake::FakeTransport;
    use crate::ams::model::LinkState;
    use crate::ams::protocol::{PlaybackState, RepeatMode, ShuffleMode};
    use std::sync::Arc;
    use std::time::Instant;

    const FIXTURE: &str = include_str!("fixtures/session.amslog");

    #[test]
    fn line_round_trip() {
        let l = format_line(1234, AmsChar::EntityUpdate, &[2, 2, 0, b'H', b'i']);
        assert_eq!(l, "1234 eu 0202004869");
        let r = parse_line(&l).unwrap();
        assert_eq!(r.bytes, vec![2, 2, 0, b'H', b'i']);
        assert_eq!(parse_line("# comment"), None);
        assert_eq!(
            parse_line("1 rc "),
            Some(Recorded {
                t_us: 1,
                ch: AmsChar::RemoteCommand,
                bytes: vec![]
            })
        );
        assert_eq!(parse_line("1 zz 00"), None);
        assert_eq!(parse_line("1 eu 0"), None);
    }

    #[test]
    fn replay_fixture_reconstructs_session() {
        let hub = AmsHub::new_manual(HubConfig::default());
        let fake = Arc::new(FakeTransport::new(Characteristics::all()));
        fake.values.lock().unwrap().insert(
            (2, 2),
            "Bohemian Rhapsody (Remastered 2011)".as_bytes().to_vec(),
        );
        let epoch = hub.begin_connection();
        hub.attach(fake, None, epoch).unwrap();
        let n = replay(&hub, FIXTURE, Instant::now());
        assert!(n >= 14, "{n}");
        hub.run_pending(); // truncated title read-back
        let s = hub.snapshot();
        assert_eq!(s.link.state, LinkState::Ready);
        assert_eq!(s.player.name.as_deref(), Some("Music"));
        assert_eq!(s.player.state, Some(PlaybackState::Playing));
        assert_eq!(s.player.volume, Some(0.5));
        assert_eq!(s.queue.index, Some(4));
        assert_eq!(s.queue.count, Some(12));
        assert_eq!(s.queue.shuffle, Some(ShuffleMode::Off));
        assert_eq!(s.queue.repeat, Some(RepeatMode::All));
        assert_eq!(s.track.artist.as_deref(), Some("Queen"));
        assert_eq!(s.track.album.as_deref(), Some("A Night at the Opera"));
        assert_eq!(
            s.track.title.as_deref(),
            Some("Bohemian Rhapsody (Remastered 2011)")
        );
        assert_eq!(s.track.duration, Some(354.32));
        assert!(s.supported_received);
        assert_eq!(s.supported_commands.len(), 9);
        assert!(s.truncated.is_empty());
    }
}
