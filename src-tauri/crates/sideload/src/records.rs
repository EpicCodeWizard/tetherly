//! What this PC installed where, and when it expires: `%LOCALAPPDATA%\Tetherly\sideload\installs.json`.
//!
//! A free account's profile lasts 7 days. The record keeps the earliest profile expiry of an
//! install, so `refresh_status` and `refresh_due` need no network and no phone.

use crate::config::RefreshConfig;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InstallRecord {
    pub udid: String,
    pub device_name: String,
    /// The app's bundle id (the record's key together with the udid).
    pub bundle_id: String,
    /// The app and its extensions.
    pub bundle_ids: Vec<String>,
    /// Apple ID that signed it, for this run only: never written to the file.
    #[serde(default, skip_serializing)]
    pub account: String,
    pub team_id: String,
    pub installed_at: DateTime<Utc>,
    /// The earliest expiry of the profiles it was signed with.
    pub expires_at: DateTime<Utc>,
    /// Last refresh (`installed_at` until then).
    pub refreshed_at: DateTime<Utc>,
    /// App IDs this install uses (the app and every extension).
    pub app_ids: usize,
    pub app_version: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefreshState {
    /// Fresh: nothing to do yet.
    Ok,
    /// Past `refresh_after_days`: refresh at the next chance.
    Due,
    /// Past `warn_after_days`: refresh now, the app stops working soon.
    Urgent,
    /// The profile has expired: the app no longer opens until it is refreshed.
    Expired,
}

/// One line of `refresh_status`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RefreshStatus {
    pub udid: String,
    pub device_name: String,
    pub bundle_id: String,
    /// The Apple ID that signed it when that happened in this run; empty after a restart.
    pub account: String,
    /// The team that signed it.
    pub team_id: String,
    pub installed_at: DateTime<Utc>,
    pub refreshed_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    /// Whole days left, rounded down; negative once expired.
    pub days_left: i64,
    /// Whole days since the install or the last refresh.
    pub days_since: i64,
    pub state: RefreshState,
}

pub fn load(path: &Path) -> Vec<InstallRecord> {
    std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

pub fn save(path: &Path, records: &[InstallRecord]) -> Result<(), String> {
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p).map_err(|e| format!("{}: {e}", p.display()))?;
    }
    let tmp = path.with_extension("json.part");
    std::fs::write(&tmp, serde_json::to_vec_pretty(records).map_err(|e| e.to_string())?).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
}

/// Inserts or replaces the record of the same phone and app.
pub fn upsert(path: &Path, r: InstallRecord) -> Result<(), String> {
    let mut all = load(path);
    all.retain(|x| !(x.udid == r.udid && x.bundle_id == r.bundle_id));
    all.push(r);
    save(path, &all)
}

pub fn remove(path: &Path, udid: &str, bundle_id: &str) -> Result<bool, String> {
    let mut all = load(path);
    let before = all.len();
    all.retain(|x| !(x.udid == udid && x.bundle_id == bundle_id));
    let changed = all.len() != before;
    if changed {
        save(path, &all)?;
    }
    Ok(changed)
}

pub fn status_of(r: &InstallRecord, now: DateTime<Utc>, cfg: &RefreshConfig) -> RefreshStatus {
    let days_since = (now - r.refreshed_at).num_days();
    let left = r.expires_at - now;
    // floor division so that "6 hours left" is 0 days and "6 hours ago" is -1
    let days_left = (left.num_seconds()).div_euclid(86_400);
    let state = if left <= chrono::Duration::zero() {
        RefreshState::Expired
    } else if days_since >= i64::from(cfg.warn_after_days) {
        RefreshState::Urgent
    } else if days_since >= i64::from(cfg.refresh_after_days) {
        RefreshState::Due
    } else {
        RefreshState::Ok
    };
    RefreshStatus {
        udid: r.udid.clone(),
        device_name: r.device_name.clone(),
        bundle_id: r.bundle_id.clone(),
        account: r.account.clone(),
        team_id: r.team_id.clone(),
        installed_at: r.installed_at,
        refreshed_at: r.refreshed_at,
        expires_at: r.expires_at,
        days_left,
        days_since,
        state,
    }
}

/// Every record's status, optionally for one phone.
pub fn statuses(records: &[InstallRecord], udid: Option<&str>, now: DateTime<Utc>, cfg: &RefreshConfig) -> Vec<RefreshStatus> {
    records.iter().filter(|r| udid.is_none_or(|u| r.udid == u)).map(|r| status_of(r, now, cfg)).collect()
}

/// The installs that should be refreshed now, most urgent first.
pub fn due(records: &[InstallRecord], now: DateTime<Utc>, cfg: &RefreshConfig) -> Vec<RefreshStatus> {
    let mut v: Vec<RefreshStatus> = statuses(records, None, now, cfg).into_iter().filter(|s| s.state != RefreshState::Ok).collect();
    v.sort_by_key(|s| s.expires_at);
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, TimeZone};

    fn rec(udid: &str, installed: DateTime<Utc>) -> InstallRecord {
        InstallRecord {
            udid: udid.into(),
            device_name: "Sam's iPhone".into(),
            bundle_id: "com.x.app".into(),
            bundle_ids: vec!["com.x.app".into(), "com.x.app.share".into()],
            account: "a@b.c".into(),
            team_id: "ABCDE12345".into(),
            installed_at: installed,
            expires_at: installed + Duration::days(7),
            refreshed_at: installed,
            app_ids: 2,
            app_version: None,
        }
    }

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 1, 12, 0, 0).unwrap()
    }

    #[test]
    fn schedule_days_one_to_seven() {
        let cfg = RefreshConfig::default();
        let r = rec("u1", t0());
        let at = |days: i64, hours: i64| status_of(&r, t0() + Duration::days(days) + Duration::hours(hours), &cfg);
        assert_eq!(at(0, 0).state, RefreshState::Ok);
        assert_eq!(at(4, 23).state, RefreshState::Ok);
        assert_eq!(at(5, 0).state, RefreshState::Due);
        assert_eq!(at(5, 23).state, RefreshState::Due);
        assert_eq!(at(6, 0).state, RefreshState::Urgent);
        assert_eq!(at(6, 23).state, RefreshState::Urgent);
        assert_eq!(at(7, 0).state, RefreshState::Expired);
        assert_eq!(at(9, 0).state, RefreshState::Expired);
        assert_eq!(at(0, 0).days_left, 7);
        assert_eq!(at(6, 18).days_left, 0);
        assert_eq!(at(7, 6).days_left, -1);
    }

    #[test]
    fn a_refresh_restarts_the_clock() {
        let cfg = RefreshConfig::default();
        let mut r = rec("u1", t0());
        r.refreshed_at = t0() + Duration::days(5);
        r.expires_at = r.refreshed_at + Duration::days(7);
        assert_eq!(status_of(&r, t0() + Duration::days(6), &cfg).state, RefreshState::Ok);
        assert_eq!(status_of(&r, t0() + Duration::days(10), &cfg).state, RefreshState::Due);
    }

    #[test]
    fn due_lists_only_what_needs_work_soonest_first() {
        let cfg = RefreshConfig::default();
        let all = vec![rec("fresh", t0() + Duration::days(4)), rec("old", t0()), rec("older", t0() - Duration::days(1))];
        let d = due(&all, t0() + Duration::days(5), &cfg);
        assert_eq!(d.iter().map(|s| s.udid.as_str()).collect::<Vec<_>>(), vec!["older", "old"]);
        assert!(due(&[], t0(), &cfg).is_empty());
    }

    #[test]
    fn custom_thresholds_are_honoured() {
        let cfg = RefreshConfig { refresh_after_days: 2, warn_after_days: 3 };
        let r = rec("u1", t0());
        assert_eq!(status_of(&r, t0() + Duration::days(2), &cfg).state, RefreshState::Due);
        assert_eq!(status_of(&r, t0() + Duration::days(3), &cfg).state, RefreshState::Urgent);
    }

    #[test]
    fn file_round_trip_upsert_and_remove() {
        let d = std::env::temp_dir().join(format!("sideload-records-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let p = d.join("installs.json");
        assert!(load(&p).is_empty());
        upsert(&p, rec("u1", t0())).unwrap();
        upsert(&p, rec("u2", t0())).unwrap();
        let mut again = rec("u1", t0() + Duration::days(3));
        again.team_id = "ZZZZZ99999".into();
        upsert(&p, again).unwrap();
        let all = load(&p);
        assert_eq!(all.len(), 2);
        assert_eq!(all.iter().find(|r| r.udid == "u1").unwrap().team_id, "ZZZZZ99999");
        // the Apple ID stays out of the file
        assert!(!std::fs::read_to_string(&p).unwrap().contains("a@b.c"));
        assert!(all.iter().all(|r| r.account.is_empty()));
        assert_eq!(statuses(&all, Some("u2"), t0(), &RefreshConfig::default()).len(), 1);
        assert!(remove(&p, "u1", "com.x.app").unwrap());
        assert!(!remove(&p, "u1", "com.x.app").unwrap());
        assert_eq!(load(&p).len(), 1);
        std::fs::remove_dir_all(d).unwrap();
    }
}
