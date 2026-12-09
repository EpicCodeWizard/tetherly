//! The app's JSON status line (`StatusModel.snapshot()` in the iOS app) and the phone's clock text.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, NaiveDateTime, Timelike};
use serde_json::{Map, Value};

/// The phone registers this service with `DataLink.shared`.
pub const SERVICE: &str = "status";

/// The data link transport the line came over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Via {
    Usb,
    Wifi,
    Bluetooth,
}

impl Via {
    pub fn of(t: &datalink::TransportId) -> Via {
        match t.kind {
            datalink::Kind::Wired => Via::Usb,
            datalink::Kind::Wifi => Via::Wifi,
            datalink::Kind::Bluetooth => Via::Bluetooth,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Via::Usb => "usb",
            Via::Wifi => "wifi",
            Via::Bluetooth => "bluetooth",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PhoneStatus {
    /// The app's own IOPS/UIDevice value, rounded to 5% by iOS. Never used as the battery number.
    pub percent: i32,
    pub exact: bool,
    pub charging: bool,
    pub plugged_in: bool,
    pub full: bool,
    pub low_power: bool,
    /// `ProcessInfo.thermalState` (`nominal`, `fair`, `serious`, `critical`); `None` from older
    /// apps that do not send it.
    pub thermal: Option<String>,
    pub time: f64,
    pub tz_offset: i32,
    pub time_pattern: String,
    /// Everything the app sent, unchanged.
    pub raw: Map<String, Value>,
    pub received: SystemTime,
    pub via: Via,
}

#[derive(Debug)]
pub enum ParseError {
    Json(serde_json::Error),
    NotAnObject,
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ParseError::Json(e) => write!(f, "not JSON ({e})"),
            ParseError::NotAnObject => f.write_str("not a JSON object"),
        }
    }
}

impl PhoneStatus {
    pub fn parse(line: &str, via: Via) -> Result<Self, ParseError> {
        let v: Value = serde_json::from_str(line).map_err(ParseError::Json)?;
        let Value::Object(r) = v else {
            return Err(ParseError::NotAnObject);
        };
        let d = |k: &str, def: f64| r.get(k).and_then(Value::as_f64).unwrap_or(def);
        let b = |k: &str| r.get(k) == Some(&Value::Bool(true));
        let time_pattern = match r.get("timePattern").and_then(Value::as_str) {
            Some(p) => p.to_owned(),
            None if b("hour24") => "HH:mm".to_owned(),
            None => "h:mm".to_owned(),
        };
        Ok(PhoneStatus {
            percent: d("percent", -1.0) as i32,
            exact: b("exact"),
            charging: b("charging"),
            plugged_in: b("pluggedIn"),
            full: b("full"),
            low_power: b("lowPower"),
            thermal: r.get("thermal").and_then(Value::as_str).map(str::to_owned),
            time: d("time", 0.0),
            tz_offset: d("tzOffset", 0.0) as i32,
            time_pattern,
            raw: r,
            received: SystemTime::now(),
            via,
        })
    }

    /// The phone's wall clock now: its last reported time plus the time since it arrived, in its
    /// own time zone, formatted with its own pattern.
    pub fn clock(&self, now: SystemTime) -> String {
        let since = now
            .duration_since(self.received)
            .unwrap_or(Duration::ZERO)
            .as_secs_f64();
        clock_text(self.time + since + self.tz_offset as f64, &self.time_pattern)
    }
}

/// The wall clock at `local_secs` (unix seconds shifted by the phone's UTC offset) in a .NET
/// pattern, `h:mm` when the pattern is invalid.
pub fn clock_text(local_secs: f64, pattern: &str) -> String {
    let Some(t) = DateTime::from_timestamp_millis((local_secs * 1000.0).floor() as i64) else {
        return String::new();
    };
    let t = t.naive_utc();
    format_time(&t, pattern).unwrap_or_else(|| format_time(&t, "h:mm").unwrap_or_default())
}

pub fn unix_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// The time subset of .NET custom date and time format strings, invariant culture. `None` where
/// .NET would throw FormatException.
pub fn format_time(t: &NaiveDateTime, pattern: &str) -> Option<String> {
    let chars: Vec<char> = pattern.chars().collect();
    if chars.len() == 1 {
        // A single character is a standard format, not a custom one.
        return match chars[0] {
            't' => format_time(t, "HH:mm"),
            'T' => format_time(t, "HH:mm:ss"),
            _ => None,
        };
    }
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let run = chars[i..].iter().take_while(|&&x| x == c).count();
        match c {
            'h' | 'H' | 'm' | 's' => {
                let n = match c {
                    'h' => (t.hour() + 11) % 12 + 1,
                    'H' => t.hour(),
                    'm' => t.minute(),
                    _ => t.second(),
                };
                if run == 1 {
                    out.push_str(&n.to_string());
                } else {
                    out.push_str(&format!("{n:02}"));
                }
                i += run;
            }
            't' => {
                let pm = t.hour() >= 12;
                out.push_str(match (run, pm) {
                    (1, false) => "A",
                    (1, true) => "P",
                    (_, false) => "AM",
                    (_, true) => "PM",
                });
                i += run;
            }
            '\'' | '"' => {
                let end = chars[i + 1..].iter().position(|&x| x == c)?;
                out.extend(&chars[i + 1..i + 1 + end]);
                i += end + 2;
            }
            '\\' => {
                out.push(*chars.get(i + 1)?);
                i += 2;
            }
            '%' => i += 1,
            _ => {
                out.push(c);
                i += 1;
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    // Shaped exactly like StatusModel.snapshot(): JSONSerialization with .sortedKeys, which
    // escapes "/" and writes doubles with up to 17 significant digits.
    const IOPS_CHARGING: &str = r#"{"charging":true,"debug":[{"name":"batteryLevel (Swift description)","source":"UIDevice","value":"0.85"},{"name":"batteryState","source":"UIDevice","value":"2 (1 unplugged, 2 charging, 3 full)"},{"name":"isLowPowerModeEnabled","source":"ProcessInfo","value":"false"},{"name":"Current\/Max x 100","source":"IOPS[0]","value":"85"}],"exact":true,"full":false,"hour24":false,"lowPower":false,"note":"","percent":85,"pluggedIn":true,"time":1762790512.1234569,"timePattern":"h:mm","tzOffset":-18000,"v":2}"#;
    const UIDEVICE_LOW_POWER: &str = r#"{"charging":false,"debug":[{"name":"disabled","source":"debugIOPS2","value":"crashed on an earlier launch"}],"exact":false,"full":false,"hour24":true,"lowPower":true,"note":"disabled after a crash","percent":20,"pluggedIn":false,"time":1762790513.5,"timePattern":"HH:mm","tzOffset":3600,"v":2}"#;
    const UNKNOWN_LEVEL_FULL: &str = r#"{"charging":false,"debug":[],"exact":false,"full":true,"hour24":true,"lowPower":false,"note":"no power source info","percent":-1,"pluggedIn":true,"time":1762790514,"timePattern":"H.mm","tzOffset":7200,"v":2}"#;
    // v1 lines had no timePattern; it comes from hour24
    const OLD_NO_PATTERN: &str = r#"{"charging":false,"hour24":true,"lowPower":false,"percent":50,"pluggedIn":false,"time":1762790515,"tzOffset":0}"#;

    #[test]
    fn parses_iops_charging() {
        let s = PhoneStatus::parse(IOPS_CHARGING, Via::Usb).unwrap();
        assert_eq!(s.percent, 85);
        assert!(s.exact && s.charging && s.plugged_in && !s.full && !s.low_power);
        assert_eq!(s.time, 1_762_790_512.123_457);
        assert_eq!(s.tz_offset, -18000);
        assert_eq!(s.time_pattern, "h:mm");
        assert_eq!(s.raw["v"], 2);
        assert_eq!(s.raw["debug"][3]["name"], "Current/Max x 100");
        assert_eq!(s.raw["note"], "");
    }

    #[test]
    fn parses_low_power_and_unknown() {
        let s = PhoneStatus::parse(UIDEVICE_LOW_POWER, Via::Usb).unwrap();
        assert!(s.low_power && !s.plugged_in && !s.exact);
        assert_eq!((s.percent, s.tz_offset, s.time_pattern.as_str()), (20, 3600, "HH:mm"));
        assert_eq!(s.via, Via::Usb);
        let s = PhoneStatus::parse(UNKNOWN_LEVEL_FULL, Via::Usb).unwrap();
        assert_eq!(s.percent, -1);
        assert!(s.full && s.plugged_in && !s.charging);
        assert_eq!(s.time, 1762790514.0);
    }

    #[test]
    fn thermal_from_new_apps_and_none_from_old() {
        // StatusSampler adds "thermal" between "pluggedIn" and "time" (sorted keys).
        let new = r#"{"charging":false,"debug":[],"exact":true,"full":false,"hour24":true,"lowPower":true,"note":"","percent":61,"pluggedIn":false,"thermal":"serious","time":1762790516,"timePattern":"HH:mm","tzOffset":0,"v":2}"#;
        let s = PhoneStatus::parse(new, Via::Usb).unwrap();
        assert_eq!(s.thermal.as_deref(), Some("serious"));
        assert!(s.low_power);
        assert_eq!(s.raw["thermal"], "serious");
        assert_eq!(PhoneStatus::parse(IOPS_CHARGING, Via::Usb).unwrap().thermal, None);
        assert_eq!(PhoneStatus::parse(r#"{"thermal":2}"#, Via::Usb).unwrap().thermal, None);
    }

    #[test]
    fn falls_back_on_hour24() {
        assert_eq!(
            PhoneStatus::parse(OLD_NO_PATTERN, Via::Usb).unwrap().time_pattern,
            "HH:mm"
        );
        assert_eq!(PhoneStatus::parse("{}", Via::Usb).unwrap().time_pattern, "h:mm");
    }

    #[test]
    fn defaults_and_wrong_types() {
        let s = PhoneStatus::parse(
            r#"{"percent":"85","charging":1,"lowPower":"true","time":null}"#,
            Via::Usb,
        )
        .unwrap();
        assert_eq!(s.percent, -1);
        assert!(!s.charging && !s.low_power);
        assert_eq!(s.time, 0.0);
    }

    #[test]
    fn rejects_garbage() {
        assert!(PhoneStatus::parse("{\"percent\":", Via::Usb).is_err());
        assert!(PhoneStatus::parse("[1,2]", Via::Usb).is_err());
        assert!(PhoneStatus::parse("", Via::Usb).is_err());
    }

    fn at(h: u32, m: u32, s: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 11, 10)
            .unwrap()
            .and_hms_opt(h, m, s)
            .unwrap()
    }

    #[test]
    fn dotnet_patterns() {
        assert_eq!(format_time(&at(14, 7, 0), "h:mm").unwrap(), "2:07");
        assert_eq!(format_time(&at(0, 5, 0), "h:mm").unwrap(), "12:05");
        assert_eq!(format_time(&at(9, 5, 0), "HH:mm").unwrap(), "09:05");
        assert_eq!(format_time(&at(9, 5, 0), "H.mm").unwrap(), "9.05");
        assert_eq!(format_time(&at(9, 5, 0), "HH 'h' mm").unwrap(), "09 h 05");
        assert_eq!(format_time(&at(21, 5, 3), "hh:mm:ss tt").unwrap(), "09:05:03 PM");
        assert_eq!(format_time(&at(21, 5, 0), "t").unwrap(), "21:05");
        assert!(format_time(&at(21, 5, 0), "HH 'h").is_none());
        assert!(format_time(&at(21, 5, 0), "q").is_none());
    }

    #[test]
    fn clock_uses_phone_zone_and_ticks() {
        let mut s = PhoneStatus::parse(IOPS_CHARGING, Via::Usb).unwrap();
        // 1762790512 is 2025-11-10 16:01:52 UTC; tzOffset -5 h.
        s.received = UNIX_EPOCH + Duration::from_secs(1_000_000);
        assert_eq!(s.clock(s.received), "11:01");
        assert_eq!(s.clock(s.received + Duration::from_secs(60)), "11:02");
        s.time_pattern = "HH 'h".into();
        assert_eq!(s.clock(s.received), "11:01");
    }
}
