//! The latency log: one JSON line per latency event, one file per app run.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};

/// `2026-11-10T21:04:05.123Z` for a Unix time in milliseconds.
pub fn rfc3339_ms(unix_ms: u64) -> String {
    let secs = unix_ms / 1000;
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Howard Hinnant's civil_from_days.
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600,
        (rem / 60) % 60,
        rem % 60,
        unix_ms % 1000
    )
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// `%LOCALAPPDATA%\Tetherly\logs\latency-<UTC start>-<pid>.jsonl`: one file per app run.
pub fn default_log_path() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let stamp: String = rfc3339_ms(now_ms())[..19]
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == 'T')
        .collect();
    base.join("Tetherly")
        .join("logs")
        .join(format!("latency-{stamp}-{}.jsonl", std::process::id()))
}

/// `{"time","unix_ms","id","row", ...the event's fields}`; a non-object event is kept as `"raw"`.
pub fn log_line(unix_ms: u64, id: &str, row: &str, json: &str) -> String {
    let mut m = Map::new();
    m.insert("time".into(), Value::String(rfc3339_ms(unix_ms)));
    m.insert("unix_ms".into(), Value::from(unix_ms));
    m.insert("id".into(), Value::String(id.into()));
    m.insert("row".into(), Value::String(row.into()));
    match serde_json::from_str::<Value>(json) {
        Ok(Value::Object(o)) => {
            for (k, v) in o {
                m.entry(k).or_insert(v);
            }
        }
        _ => {
            m.insert("raw".into(), Value::String(json.into()));
        }
    }
    Value::Object(m).to_string()
}

/// Opened on the first line, so runs without latency events leave no empty file.
pub struct LatencyLog {
    path: PathBuf,
    file: Option<BufWriter<File>>,
    failed: bool,
}

impl LatencyLog {
    pub fn new(path: PathBuf) -> Self {
        LatencyLog {
            path,
            file: None,
            failed: false,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn write(&mut self, line: &str) {
        if self.failed {
            return;
        }
        if self.file.is_none() {
            if let Some(d) = self.path.parent() {
                let _ = std::fs::create_dir_all(d);
            }
            match std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
            {
                Ok(f) => self.file = Some(BufWriter::new(f)),
                Err(_) => {
                    self.failed = true;
                    return;
                }
            }
        }
        if let Some(f) = self.file.as_mut() {
            let _ = writeln!(f, "{line}");
        }
    }

    pub fn flush(&mut self) {
        if let Some(f) = self.file.as_mut() {
            let _ = f.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wall_clock_is_rfc3339_utc() {
        assert_eq!(rfc3339_ms(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(rfc3339_ms(1_794_344_645_123), "2026-11-10T21:04:05.123Z");
        assert_eq!(rfc3339_ms(951_782_400_000), "2000-02-29T00:00:00.000Z");
    }

    #[test]
    fn log_line_adds_time_and_id_and_keeps_fields() {
        let l = log_line(
            1000,
            "camera",
            "camera",
            r#"{"feature":"camera","stages":[]}"#,
        );
        let v: Value = serde_json::from_str(&l).unwrap();
        assert_eq!(v["id"], "camera");
        assert_eq!(v["time"], "1970-01-01T00:00:01.000Z");
        assert_eq!(v["unix_ms"], 1000);
        assert_eq!(v["feature"], "camera");
        let l = log_line(0, "x", "x", "not json");
        assert!(l.contains("\"raw\":\"not json\""));
    }
}
