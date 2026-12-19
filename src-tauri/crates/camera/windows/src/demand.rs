//! On demand: the cameras stay up while no app reads them, and the phone's channels are open
//! only while one does (plus a short linger, so an app that probes and reopens does not bounce the
//! phone). The last Hello is kept on disk so the cameras can be created with the phone's name and
//! size before the phone is asked for anything.

use std::path::PathBuf;

use crate::publisher::Publisher;

/// What the last Hello said; enough to create and advertise the cameras.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Last {
    pub name: String,
    pub w: u32,
    pub h: u32,
    pub fps_num: u32,
    pub fps_den: u32,
}

fn path() -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")?;
    Some(PathBuf::from(base).join("Tetherly").join("camera-last.txt"))
}

impl Last {
    /// `name\tw\th\tfps_num\tfps_den`; a tab never appears in a device name we keep.
    pub fn encode(&self) -> String {
        let name: String = self.name.chars().filter(|c| *c != '\t' && *c != '\n' && *c != '\r').collect();
        format!("{name}\t{}\t{}\t{}\t{}\n", self.w, self.h, self.fps_num, self.fps_den)
    }

    pub fn decode(s: &str) -> Option<Last> {
        let mut it = s.trim_end_matches(['\r', '\n']).split('\t');
        let name = it.next()?.to_string();
        let mut n = || it.next().and_then(|v| v.trim().parse::<u32>().ok());
        let l = Last { name, w: n()?, h: n()?, fps_num: n()?, fps_den: n()? };
        (!l.name.is_empty() && l.w != 0 && l.h != 0 && l.fps_num != 0 && l.fps_den != 0).then_some(l)
    }

    pub fn load() -> Option<Last> {
        Self::decode(&std::fs::read_to_string(path()?).ok()?)
    }

    pub fn save(&self) {
        let Some(p) = path() else { return };
        if Self::load().as_ref() == Some(self) {
            return;
        }
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let tmp = p.with_extension("txt.tmp");
        if std::fs::write(&tmp, self.encode()).is_ok() {
            let _ = std::fs::rename(&tmp, &p);
        }
    }
}

/// Any app reading either camera, read live (the management loop's flag lags up to 100 ms).
pub fn any_reader(p: &Publisher) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    [p.ds(), p.mf()].iter().any(|r| r.any_reader.load(Relaxed) || r.has_live_reader())
}

/// Whether the phone should stream now: an app reads, or the last one left less than `linger_s` ago.
pub fn wanted(reading: bool, secs_since_last_read: f64, linger_s: f64) -> bool {
    reading || secs_since_last_read < linger_s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_round_trips() {
        let l = Last { name: "Robin's iPhone".into(), w: 1920, h: 1080, fps_num: 60, fps_den: 1 };
        assert_eq!(Last::decode(&l.encode()), Some(l));
    }

    #[test]
    fn last_rejects_partial_or_zero() {
        assert_eq!(Last::decode(""), None);
        assert_eq!(Last::decode("iPhone\t1920\t1080\t60"), None);
        assert_eq!(Last::decode("iPhone\t0\t1080\t60\t1"), None);
        assert_eq!(Last::decode("\t1920\t1080\t60\t1"), None);
    }

    #[test]
    fn tabs_in_names_do_not_break_the_line() {
        let l = Last { name: "a\tb".into(), w: 1, h: 1, fps_num: 1, fps_den: 1 };
        assert_eq!(Last::decode(&l.encode()).unwrap().name, "ab");
    }

    #[test]
    fn linger_keeps_the_phone_on_briefly() {
        assert!(wanted(true, 100.0, 8.0));
        assert!(wanted(false, 3.0, 8.0));
        assert!(!wanted(false, 8.5, 8.0));
        assert!(!wanted(false, 0.0, 0.0));
    }
}
