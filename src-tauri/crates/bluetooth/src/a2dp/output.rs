//! NDJSON events (portable, no WinRT).

use serde::Serialize;

/// One NDJSON event per line.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum StreamEvent {
    State {
        device: String,
        state: String,
        ts: String,
    },
    Device {
        device: String,
        change: String,
        ts: String,
    },
    Radio { state: String, ts: String },
    Error {
        device: Option<String>,
        message: String,
        ts: String,
    },
}

impl StreamEvent {
    /// No trailing newline.
    pub fn to_ndjson(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|e| {
            format!("{{\"event\":\"error\",\"message\":\"serialize failed: {e}\"}}")
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_event_ndjson_shape() {
        let e = StreamEvent::State {
            device: "Pixel 8".into(),
            state: "Opened".into(),
            ts: "2026-08-20T00:00:00Z".into(),
        };
        let line = e.to_ndjson();
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["event"], "state");
        assert_eq!(v["device"], "Pixel 8");
        assert_eq!(v["state"], "Opened");
        assert_eq!(v["ts"], "2026-08-20T00:00:00Z");
    }
}
