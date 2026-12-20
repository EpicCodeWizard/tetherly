//! App event log: level filter, ring, host sink; the daily file under %LOCALAPPDATA%\Tetherly\clipboard\logs is logging's.

use std::collections::VecDeque;
use std::sync::Mutex;

use super::settings::LogLevel;
use crate::core::{ClipEvent, EventLog};
pub use logging::file::RollingFileLog;

pub const APP_SOURCE: &str = "app";

pub struct AppEventLog {
    pub level: Mutex<LogLevel>,
    ring: Mutex<VecDeque<ClipEvent>>,
    last: Mutex<Option<ClipEvent>>,
    capacity: usize,
    file: Option<RollingFileLog>,
    sink: Option<LogSink>,
}

pub type LogSink = std::sync::Arc<dyn Fn(&str) + Send + Sync>;

impl AppEventLog {
    pub fn new(file: Option<RollingFileLog>, sink: Option<LogSink>) -> Self {
        Self { level: Mutex::new(LogLevel::Info), ring: Mutex::new(VecDeque::new()), last: Mutex::new(None), capacity: 1000, file, sink }
    }

    pub fn set_level(&self, l: LogLevel) {
        *self.level.lock().unwrap() = l;
    }

    pub fn snapshot(&self) -> Vec<ClipEvent> {
        self.ring.lock().unwrap().iter().cloned().collect()
    }

    pub fn info(&self, m: impl Into<String>) {
        self.write(ClipEvent::new(APP_SOURCE, m));
    }

    pub fn error(&self, m: impl Into<String>) {
        self.write(ClipEvent::error(APP_SOURCE, m));
    }

    pub fn debug(&self, m: impl Into<String>) {
        if *self.level.lock().unwrap() == LogLevel::Debug {
            self.info(m);
        }
    }

    pub fn format(e: &ClipEvent) -> String {
        let mut s = format!("{} {} {}: {}", e.at.format("%Y-%m-%d %H:%M:%S%.3f %:z"), if e.is_error { "ERR" } else { "INF" }, e.source, e.message);
        if let Some(i) = e.items {
            s.push_str(&format!(" items={i}"));
        }
        if let Some(b) = e.bytes {
            s.push_str(&format!(" bytes={b}"));
        }
        if let Some(el) = e.elapsed {
            s.push_str(&format!(" ms={}", el.as_millis()));
        }
        s
    }
}

impl EventLog for AppEventLog {
    fn write(&self, e: ClipEvent) {
        if !e.is_error && *self.level.lock().unwrap() == LogLevel::Error {
            return;
        }
        {
            // a transport may log its session summary and also raise it to the controller; keep one
            let mut last = self.last.lock().unwrap();
            if last.as_ref() == Some(&e) {
                return;
            }
            *last = Some(e.clone());
        }
        let line = Self::format(&e);
        {
            let mut r = self.ring.lock().unwrap();
            if r.len() == self.capacity {
                r.pop_front();
            }
            r.push_back(e);
        }
        if let Some(f) = &self.file {
            f.append(&line);
        }
        if let Some(s) = &self.sink {
            s(&line);
        }
    }
}
