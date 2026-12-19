//! On demand: the microphones stay up while no app records, and the phone's channels are open
//! only while one does (plus a short linger). The last phone's name and key are kept on disk so
//! the microphones keep their names and the USB microphone its serial before the phone is asked.

use std::path::PathBuf;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Last {
    pub name: String,
    /// The link's phone id; keys the USB microphone's serial.
    pub phone: String,
}

fn path() -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")?;
    Some(PathBuf::from(base).join("Tetherly").join("microphone-last.txt"))
}

fn clean(s: &str) -> String {
    s.chars().filter(|c| *c != '\t' && *c != '\n' && *c != '\r').collect()
}

impl Last {
    pub fn encode(&self) -> String {
        format!("{}\t{}\n", clean(&self.name), clean(&self.phone))
    }

    pub fn decode(s: &str) -> Option<Last> {
        let mut it = s.trim_end_matches(['\r', '\n']).split('\t');
        let l = Last { name: it.next()?.to_string(), phone: it.next()?.to_string() };
        (!l.name.is_empty()).then_some(l)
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

/// Someone records: a DirectShow reader, the USB microphone's interface open, or a WASAPI output
/// (driver or cable), whose readers cannot be seen, so it counts as always recording.
pub fn recording(ds_readers: i32, hw_running: bool, hw_is_usb: bool, usb_streaming: bool) -> bool {
    ds_readers > 0 || (hw_running && (!hw_is_usb || usb_streaming))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_round_trips() {
        let l = Last { name: "iPhone".into(), phone: "00008110-ABC".into() };
        assert_eq!(Last::decode(&l.encode()), Some(l));
        let no_key = Last { name: "iPhone".into(), phone: String::new() };
        assert_eq!(Last::decode(&no_key.encode()), Some(no_key));
        assert_eq!(Last::decode(""), None);
        assert_eq!(Last::decode("iPhone"), None);
    }

    #[test]
    fn who_records() {
        assert!(!recording(0, false, false, false));
        assert!(recording(1, false, false, false));
        assert!(!recording(0, true, true, false));
        assert!(recording(0, true, true, true));
        // a WASAPI output gives no reader count: always on
        assert!(recording(0, true, false, false));
    }
}
