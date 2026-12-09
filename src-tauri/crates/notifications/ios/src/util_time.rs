//! ANCS `Date` (local time, `yyyyMMdd'T'HHmmSS`) to the RFC 3339 UTC instant a
//! toast's `displayTimestamp` wants.

use chrono::{Local, NaiveDateTime, TimeZone};

/// `None` on a bad string; the toast then omits the timestamp and Windows stamps "now".
pub fn ancs_date_to_rfc3339(date: &str) -> Option<String> {
    let date = date.trim();
    if date.is_empty() {
        return None;
    }
    let naive = NaiveDateTime::parse_from_str(date, "%Y%m%dT%H%M%S").ok()?;
    let local = Local.from_local_datetime(&naive).single()?;
    let utc = local.with_timezone(&chrono::Utc);
    Some(utc.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_ancs_date() {
        // the UTC hour depends on the machine's time zone
        let out = ancs_date_to_rfc3339("20260720T120410").unwrap();
        assert!(out.ends_with('Z'));
        assert!(out.starts_with("2026-07-"));
        assert!(out.contains('T'));
    }

    #[test]
    fn rejects_garbage() {
        assert!(ancs_date_to_rfc3339("not-a-date").is_none());
        assert!(ancs_date_to_rfc3339("").is_none());
        assert!(ancs_date_to_rfc3339("2026-07-20").is_none());
    }
}
