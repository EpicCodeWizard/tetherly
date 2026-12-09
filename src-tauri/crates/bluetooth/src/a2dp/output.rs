//! Human and JSON/NDJSON output formatting (portable, no WinRT).

use crate::a2dp::model::{ConnState, DeviceRecord, RadioState, SessionState};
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

pub fn devices_table(devices: &[DeviceRecord]) -> String {
    if devices.is_empty() {
        return "No A2DP-source-capable devices found.".to_string();
    }
    let mut out = String::new();
    out.push_str(&format!(
        "{:>3}  {:<28} {:<17} {:<6} {:<9} {}\n",
        "#", "NAME", "ADDRESS", "PAIRED", "CONNECTED", "DEVICE ID"
    ));
    for (i, d) in devices.iter().enumerate() {
        out.push_str(&format!(
            "{:>3}  {:<28} {:<17} {:<6} {:<9} {}\n",
            i,
            truncate(&d.name, 28),
            d.address_display(),
            yn(d.paired),
            yn(d.connected),
            d.id,
        ));
    }
    out.pop(); // drop trailing newline
    out
}

pub fn devices_json(devices: &[DeviceRecord]) -> serde_json::Value {
    serde_json::json!({ "devices": devices })
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DoctorCheck {
    pub name: String,
    pub status: DoctorStatus,
    pub detail: String,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "UPPERCASE")]
pub enum DoctorStatus {
    Pass,
    Warn,
    Fail,
}

impl DoctorStatus {
    fn tag(self) -> &'static str {
        match self {
            DoctorStatus::Pass => "PASS",
            DoctorStatus::Warn => "WARN",
            DoctorStatus::Fail => "FAIL",
        }
    }
}

/// Returns (text, any_fail).
pub fn doctor_table(checks: &[DoctorCheck]) -> (String, bool) {
    let mut out = String::new();
    let mut any_fail = false;
    for c in checks {
        if c.status == DoctorStatus::Fail {
            any_fail = true;
        }
        out.push_str(&format!("[{}] {} — {}\n", c.status.tag(), c.name, c.detail));
    }
    out.pop();
    (out, any_fail)
}

#[derive(Debug, Clone, Serialize)]
pub struct StatusReport {
    pub os_build: u32,
    pub radio: RadioState,
    pub default_render: Option<String>,
    pub paired_a2dp_count: usize,
    pub devices: Vec<StatusDevice>,
    pub version: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct StatusDevice {
    pub name: String,
    pub address: String,
    pub connected: bool,
    /// `AudioPlaybackConnection.State` if this process owns a session.
    pub session_state: Option<SessionState>,
}

pub fn status_text(r: &StatusReport) -> String {
    let mut out = String::new();
    out.push_str(&format!("bluesink {}\n", r.version));
    out.push_str(&format!("OS build:        {}\n", r.os_build));
    out.push_str(&format!("Radio:           {}\n", r.radio));
    out.push_str(&format!(
        "Default output:  {}\n",
        r.default_render.as_deref().unwrap_or("(unknown)")
    ));
    out.push_str(&format!("Paired A2DP:      {}\n", r.paired_a2dp_count));
    for d in &r.devices {
        let sess = match d.session_state {
            Some(s) => format!(" [session: {s}]"),
            None => String::new(),
        };
        out.push_str(&format!(
            "  - {:<24} {:<17} {}{}\n",
            truncate(&d.name, 24),
            d.address,
            if d.connected {
                "connected"
            } else {
                "disconnected"
            },
            sess,
        ));
    }
    out.pop();
    out
}

fn yn(b: bool) -> &'static str {
    if b {
        "y"
    } else {
        "n"
    }
}

pub fn conn_state_str(s: ConnState) -> String {
    s.to_string()
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(max.saturating_sub(1)).collect();
        t.push('…');
        t
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::a2dp::model::BtAddr;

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

    #[test]
    fn devices_table_empty_and_nonempty() {
        assert!(devices_table(&[]).contains("No A2DP"));
        let d = DeviceRecord {
            id: "BTHENUM\\DEV_A".into(),
            name: "Pixel 8".into(),
            address: BtAddr::parse("AA:BB:CC:DD:EE:01"),
            paired: true,
            connected: false,
            a2dp: true,
        };
        let t = devices_table(std::slice::from_ref(&d));
        assert!(t.contains("Pixel 8"));
        assert!(t.contains("AA:BB:CC:DD:EE:01"));
        assert!(t.contains("BTHENUM\\DEV_A"));
    }

    #[test]
    fn doctor_table_flags_failures() {
        let checks = vec![
            DoctorCheck {
                name: "OS build".into(),
                status: DoctorStatus::Pass,
                detail: "19045".into(),
            },
            DoctorCheck {
                name: "Radio".into(),
                status: DoctorStatus::Fail,
                detail: "none".into(),
            },
        ];
        let (text, any_fail) = doctor_table(&checks);
        assert!(any_fail);
        assert!(text.contains("[PASS] OS build"));
        assert!(text.contains("[FAIL] Radio"));
    }

    #[test]
    fn truncate_is_grapheme_safe_enough() {
        assert_eq!(truncate("short", 10), "short");
        assert_eq!(truncate("abcdefgh", 4), "abc…");
    }
}
