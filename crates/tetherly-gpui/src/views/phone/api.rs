//! The Phone window's data: payload mirrors, core calls and the
//! iPhone's number, label, date and title rules.

use gpui_kit::SharedString;
use serde::Deserialize;

use crate::core;
use crate::i18n::{t, tf, tk};

/// The phone row (HFP) every call command goes to.
pub const ROW: &str = "phone";
/// The Phone card's feature (featuregate.rs).
pub const PHONE_FEATURE: &str = "phone-calls";

#[derive(Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum CallKind {
    Missed,
    #[default]
    Received,
    Dialed,
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct Favorite {
    pub name: String,
    pub number: String,
    pub label: String,
    pub contact_id: Option<String>,
    pub has_photo: bool,
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct Recent {
    pub number: String,
    pub name: String,
    pub label: String,
    pub kind: CallKind,
    pub at: Option<String>,
    pub times: Vec<String>,
    pub count: usize,
    pub contact_id: Option<String>,
    pub has_photo: bool,
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct Who {
    pub name: String,
    pub contact_id: Option<String>,
    pub has_photo: bool,
    pub label: Option<String>,
}

#[derive(Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LineState {
    Active,
    Held,
    Dialing,
    Alerting,
    Incoming,
    Waiting,
    #[default]
    #[serde(other)]
    Other,
}

/// One call the phone reports (phone_windows::api::call_json).
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Line {
    pub idx: i64,
    pub dir: String,
    pub state: LineState,
    pub mpty: bool,
    pub number: String,
    pub name: Option<String>,
    /// when the line went active (Unix ms)
    pub since: Option<f64>,
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct CallEvent {
    pub phase: String,
    pub number: Option<String>,
    pub name: Option<String>,
    pub held: i64,
    pub setup: Option<i64>,
    pub can_merge: Option<bool>,
    pub can_swap: Option<bool>,
    pub since: Option<f64>,
    pub calls: Option<Vec<Line>>,
}

/// One contacts list row (contacts_windows::api::Summary, the parts the list shows).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ContactRow {
    pub id: SharedString,
    pub name: SharedString,
    pub family_name: SharedString,
    pub phone: Option<String>,
    pub has_photo: bool,
    /// the index letter it sorts under (`sort_contacts`)
    pub letter: char,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Labeled {
    pub label: String,
    pub value: String,
}

/// `contacts_get`, the parts the card shows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Contact {
    pub name: String,
    pub organization: String,
    pub phones: Vec<Labeled>,
    pub emails: Vec<Labeled>,
    /// each address as its lines
    pub addresses: Vec<(String, String)>,
    pub birthday: Option<String>,
    pub note: Option<String>,
    pub has_photo: bool,
}

/// `phone://changed`
#[derive(Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct Changed {
    pub favorites: Option<Vec<Favorite>>,
    pub recents: Option<Vec<Recent>>,
    pub error: Option<String>,
}

/// `contacts://changed` (contacts_windows::Change, the parts the window reads)
#[derive(Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct ContactsChanged {
    pub upserted: Vec<String>,
    pub photos: Vec<String>,
    pub reset: bool,
}

/// `phone://prefill`
#[derive(Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct Prefill {
    pub number: String,
}

/// `phone_start`
#[derive(Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct Rows {
    pub phone: Option<String>,
    pub contacts: Option<String>,
}

// ---- core calls (all off the UI thread) ----

pub async fn favorites() -> Vec<Favorite> {
    core::call_async(|_, _| async { Ok(tetherly_core::phonewin::phone_favorites().await) })
        .await
        .ok()
        .and_then(|v| core::types::mirror(&v).ok())
        .unwrap_or_default()
}

pub async fn recents() -> Vec<Recent> {
    core::call_async(|_, _| async { Ok(tetherly_core::phonewin::phone_recents().await) })
        .await
        .ok()
        .and_then(|v| core::types::mirror(&v).ok())
        .unwrap_or_default()
}

pub async fn call_state() -> Option<CallEvent> {
    core::call(|_| tetherly_core::phonewin::phone_call_state())
        .await
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_value(v).ok())
}

/// `phone_start`: why the calls row did not start, if it did not.
pub async fn start() -> Option<String> {
    let r = core::call_async(|_, host| async move { tetherly_core::phonewin::phone_start(&host).await }).await;
    r.ok().and_then(|rows| core::types::mirror::<Rows, _>(&rows).ok()).and_then(|r| r.phone)
}

pub async fn take_prefill() -> Option<String> {
    core::call(|_| tetherly_core::telurl::phone_take_prefill()).await.ok().flatten()
}

pub async fn lookup(number: String) -> Option<Who> {
    core::call_async(move |_, _| async move { Ok(tetherly_core::phonewin::phone_lookup(number).await) })
        .await
        .ok()
        .flatten()
        .and_then(|w| core::types::mirror(&w).ok())
}

/// The contacts page opening or closing is a pull trigger (phonewin.rs).
pub fn refresh() {
    let app = core::app().clone();
    core::send(move |_| tetherly_core::phonewin::phone_refresh(app, Some("all".into())));
}

/// One page of the contacts list, read as rows; `count` is every contact on the PC.
pub struct ContactsPage {
    pub rows: Vec<ContactRow>,
    pub total: usize,
    pub count: usize,
    pub phase: String,
    pub message: Option<String>,
}

async fn contacts_page(query: String, offset: usize, limit: usize) -> Option<ContactsPage> {
    core::call_async(move |_, _| async move {
        let p = tetherly_core::features::contacts::contacts_list(Some(query), Some(offset), Some(limit)).await;
        let phase = serde_json::to_value(&p.state.phase).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default();
        Ok(ContactsPage {
            rows: p
                .items
                .into_iter()
                .map(|s| ContactRow {
                    id: s.id.into(),
                    name: s.name.into(),
                    family_name: s.family_name.into(),
                    phone: s.phone,
                    has_photo: s.has_photo,
                    letter: '#',
                })
                .collect(),
            total: p.total,
            count: p.count,
            phase,
            message: p.state.message,
        })
    })
    .await
    .ok()
}

/// Every contact matching `query`, and the note to show when the PC has
/// none at all.
pub async fn all_contacts(query: String) -> Option<(Vec<ContactRow>, Option<String>)> {
    let mut rows = Vec::new();
    let mut state = None;
    let mut offset = 0;
    while offset < 20000 {
        let p = contacts_page(query.clone(), offset, 500).await?;
        let n = p.rows.len();
        if p.count == 0 {
            state = Some(p.message.unwrap_or_else(|| {
                if p.phase == "syncing" { t("phone.notice.syncingContacts").to_string() } else { t("phone.notice.syncContacts").to_string() }
            }));
        }
        rows.extend(p.rows);
        offset += n;
        if n == 0 || offset >= p.total {
            break;
        }
    }
    // the collation runs on core's pool, not the UI thread
    let rows = core::call(move |_| super::lists::sort_contacts(rows)).await.ok()?;
    Some((rows, state))
}

/// The first contact whose number holds `digits` (the keypad's suggestion), with that number.
pub async fn match_number(digits: String) -> Option<(ContactRow, Labeled)> {
    let p = contacts_page(digits.clone(), 0, 1).await?;
    let s = p.rows.into_iter().next()?;
    let phone = s.phone.clone()?;
    let c = contact(s.id.to_string()).await;
    let ph = c
        .and_then(|c| c.phones.into_iter().find(|x| digits_of(&x.value).contains(&digits)))
        .unwrap_or(Labeled { label: String::new(), value: phone });
    Some((s, ph))
}

pub async fn contact(id: String) -> Option<Contact> {
    core::call_async(move |_, _| async move {
        let c = tetherly_core::features::contacts::contacts_get(id).await;
        Ok(c.map(|c| Contact {
            name: c.name,
            organization: c.organization,
            phones: c.phones.into_iter().map(|l| Labeled { label: l.label, value: l.value }).collect(),
            emails: c.emails.into_iter().map(|l| Labeled { label: l.label, value: l.value }).collect(),
            addresses: c
                .addresses
                .into_iter()
                .map(|a| {
                    let city = [a.city.as_str(), a.state.as_str(), a.postal_code.as_str()].iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join(" ");
                    let lines = [a.street.as_str(), city.as_str(), a.country.as_str()].iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join("\n");
                    (a.label, lines)
                })
                .collect(),
            birthday: c.birthday,
            note: c.note,
            has_photo: c.has_photo,
        }))
    })
    .await
    .ok()
    .flatten()
}

/// One call-control command on the phone row (HFP).
pub async fn command(action: &'static str, input: Option<String>) -> Result<(), String> {
    core::call_async(move |_, host| async move { tetherly_core::app::run_action(host, ROW.into(), action.into(), input).await })
        .await
        .map(|_| ())
}

// ---- text rules ----

pub fn digits_of(s: &str) -> String {
    s.chars().filter(|c| c.is_ascii_digit()).collect()
}

/// Only what a dial string may hold.
pub fn dialable(s: &str, extra: &str) -> String {
    s.chars().filter(|c| c.is_ascii_digit() || "+*#".contains(*c) || extra.contains(*c)).collect()
}

/// US numbers as the iPhone shows them; anything else as given.
pub fn format_number(n: &str) -> String {
    let d = digits_of(n);
    let plus = n.trim().starts_with('+');
    if d.len() == 10 && !plus {
        return format!("({}) {}-{}", &d[..3], &d[3..6], &d[6..]);
    }
    if d.len() == 11 && d.starts_with('1') {
        return format!("{}({}) {}-{}", if plus { "+1 " } else { "1 " }, &d[1..4], &d[4..7], &d[7..]);
    }
    n.trim().to_string()
}

/// As typed on the keypad: grows into the US format.
pub fn format_typed(s: &str) -> String {
    let rest = s.strip_prefix('+').unwrap_or(s);
    if rest.chars().any(|c| !c.is_ascii_digit()) || s.starts_with('+') || s.len() < 4 {
        return s.to_string();
    }
    if s.starts_with('1') && s.len() > 1 {
        let r = &s[1..];
        return match r.len() {
            0..=3 => format!("1 ({r}"),
            4..=6 => format!("1 ({}) {}", &r[..3], &r[3..]),
            7..=10 => format!("1 ({}) {}-{}", &r[..3], &r[3..6], &r[6..]),
            _ => s.to_string(),
        };
    }
    match s.len() {
        0..=7 => format!("{}-{}", &s[..3], &s[3..]),
        8..=10 => format!("({}) {}-{}", &s[..3], &s[3..6], &s[6..]),
        _ => s.to_string(),
    }
}

/// iOS labels are lower case except iPhone.
pub fn label_text(l: &str) -> String {
    if l.is_empty() {
        return String::new();
    }
    if l == "iPhone" || l == "iphone" { "iPhone".into() } else { l.to_lowercase() }
}

/// The label, else `fallback`'s text.
pub fn label_or(l: &str, fallback: &'static str) -> SharedString {
    let s = label_text(l);
    if s.is_empty() { t(fallback) } else { s.into() }
}

pub fn initials(name: &str) -> String {
    let w: Vec<&str> = name.split_whitespace().filter(|x| x.chars().next().is_some_and(char::is_alphabetic)).collect();
    let Some(first) = w.first() else { return String::new() };
    let mut s = String::new();
    s.extend(first.chars().next());
    if w.len() > 1 {
        s.extend(w[w.len() - 1].chars().next());
    }
    s.to_uppercase()
}

pub fn mmss(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m:02}:{s:02}") }
}

// ---- the call screen's title ----

/// A call with no name or number shows "Call" only once it has been active this long.
pub const PLACEHOLDER_AFTER_MS: f64 = 2000.0;

pub struct TitleInput<'a> {
    pub conference: bool,
    pub name: &'a str,
    pub number: &'a str,
    pub ringing: bool,
    pub active_ms: Option<f64>,
}

/// Empty means nothing to show yet; "Call" only past 2 s active with no name or number.
pub fn call_title(i: &TitleInput) -> SharedString {
    if i.conference {
        return t("phone.call.conference");
    }
    if !i.name.is_empty() {
        return i.name.to_string().into();
    }
    if !i.number.is_empty() {
        return i.number.to_string().into();
    }
    if i.ringing {
        return t("phone.unknown");
    }
    if i.active_ms.is_some_and(|ms| ms >= PLACEHOLDER_AFTER_MS) {
        return t("phone.call.placeholder");
    }
    SharedString::default()
}

/// Whole seconds since `since` (ms), never negative.
pub fn elapsed_secs(since: f64, now: f64) -> u64 {
    ((now - since) / 1000.0).floor().max(0.0) as u64
}

/// screenshots only (TETHERLY_GPUI_PHONE call=...): the clock holds still, so a shot's call timer
/// reads the same whenever it is taken
static FROZEN_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn freeze_clock() {
    FROZEN_MS.store(now_ms().to_bits(), std::sync::atomic::Ordering::Relaxed);
}

pub fn now_ms() -> f64 {
    let frozen = FROZEN_MS.load(std::sync::atomic::Ordering::Relaxed);
    if frozen != 0 {
        return f64::from_bits(frozen);
    }
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64() * 1000.0).unwrap_or(0.0)
}

/// The calls the phone reports, or one made up from the phase when it sent no list.
pub fn lines_of(c: &CallEvent) -> Vec<Line> {
    if let Some(calls) = c.calls.as_ref().filter(|v| !v.is_empty()) {
        return calls.clone();
    }
    let number = c.number.clone().unwrap_or_default();
    match c.phase.as_str() {
        "ringing" => vec![Line { idx: 1, dir: "in".into(), state: LineState::Incoming, number, name: c.name.clone(), ..Default::default() }],
        "in-call" => {
            let state = match c.setup {
                Some(2) => LineState::Dialing,
                Some(3) => LineState::Alerting,
                _ => LineState::Active,
            };
            let dir = if state == LineState::Active { "in" } else { "out" };
            vec![Line { idx: 1, dir: dir.into(), state, number, name: c.name.clone(), since: c.since, ..Default::default() }]
        }
        _ => Vec::new(),
    }
}

pub fn call_up(c: Option<&CallEvent>) -> bool {
    c.is_some_and(|c| c.phase == "ringing" || c.phase == "in-call")
}

// ---- dates (whenText, dayHeading), in local time ----

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct SysTime {
    year: u16,
    month: u16,
    dow: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
    ms: u16,
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetLocalTime(t: *mut SysTime);
    fn GetSystemTime(t: *mut SysTime);
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { yoe + era * 400 + 1 } else { yoe + era * 400 }, m, d)
}

fn secs_of(t: &SysTime) -> i64 {
    days_from_civil(t.year as i64, t.month as i64, t.day as i64) * 86400 + t.hour as i64 * 3600 + t.minute as i64 * 60 + t.second as i64
}

/// Now, as seconds on the local wall clock since 1970.
pub fn now_local() -> i64 {
    #[cfg(windows)]
    {
        let mut l = SysTime::default();
        unsafe { GetLocalTime(&mut l) };
        secs_of(&l)
    }
    #[cfg(not(windows))]
    {
        (now_ms() / 1000.0) as i64
    }
}

/// Local time less UTC, in seconds, now.
fn utc_offset() -> i64 {
    #[cfg(windows)]
    {
        let (mut l, mut u) = (SysTime::default(), SysTime::default());
        unsafe {
            GetLocalTime(&mut l);
            GetSystemTime(&mut u);
        }
        ((secs_of(&l) - secs_of(&u)) as f64 / 60.0).round() as i64 * 60
    }
    #[cfg(not(windows))]
    {
        0
    }
}

/// `YYYY-MM-DDTHH:MM:SS`, local unless it ends in `Z` or an offset; local wall-clock seconds.
pub fn parse_at(at: &str) -> Option<i64> {
    let b = at.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || b[13] != b':' {
        return None;
    }
    let n = |r: std::ops::Range<usize>| at.get(r)?.parse::<i64>().ok();
    let local = days_from_civil(n(0..4)?, n(5..7)?, n(8..10)?) * 86400 + n(11..13)? * 3600 + n(14..16)? * 60 + n(17..19)?;
    let tail = at[19..].trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
    match tail {
        "" => Some(local),
        "Z" | "z" => Some(local + utc_offset()),
        z if (z.starts_with('+') || z.starts_with('-')) && z.len() >= 6 => {
            let sign = if z.starts_with('-') { -1 } else { 1 };
            let off = sign * (z.get(1..3)?.parse::<i64>().ok()? * 3600 + z.get(4..6)?.parse::<i64>().ok()? * 60);
            Some(local - off + utc_offset())
        }
        _ => None,
    }
}

pub fn time_text(secs: i64) -> SharedString {
    let s = secs.rem_euclid(86400);
    let (h, m) = (s / 3600, (s % 3600) / 60);
    let hour = if h % 12 == 0 { 12 } else { h % 12 };
    let period = if h < 12 { t("phone.dates.am") } else { t("phone.dates.pm") };
    tf("phone.dates.time", &[("hour", &hour), ("minute", &format!("{m:02}")), ("period", &period)])
}

fn days_between(now: i64, then: i64) -> i64 {
    now.div_euclid(86400) - then.div_euclid(86400)
}

/// Recents' right column: time today, Yesterday, weekday this week, else M/D/YY.
pub fn when_text(at: Option<&str>, now: i64) -> SharedString {
    let Some(d) = at.and_then(parse_at) else { return SharedString::default() };
    let days = days_between(now, d);
    if days <= 0 {
        return time_text(d);
    }
    if days == 1 {
        return t("phone.dates.yesterday");
    }
    let day = d.div_euclid(86400);
    if days < 7 {
        return tk(&format!("phone.dates.weekdays.{}", (day + 4).rem_euclid(7)));
    }
    let (y, m, dd) = civil_from_days(day);
    tf("phone.dates.short", &[("month", &m), ("day", &dd), ("year", &format!("{:02}", y.rem_euclid(100)))])
}

pub fn day_heading(d: i64, now: i64) -> SharedString {
    let days = days_between(now, d);
    if days <= 0 {
        return t("phone.dates.today");
    }
    if days == 1 {
        return t("phone.dates.yesterday");
    }
    let (y, m, dd) = civil_from_days(d.div_euclid(86400));
    let month = tk(&format!("phone.dates.months.{m}"));
    tf("phone.dates.long", &[("month", &month), ("day", &dd), ("year", &y)])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> TitleInput<'static> {
        TitleInput { conference: false, name: "", number: "", ringing: false, active_ms: None }
    }

    #[test]
    fn a_name_or_number_shows_at_once() {
        assert_eq!(call_title(&TitleInput { name: "Ana", number: "(408) 555-0169", active_ms: Some(0.), ..base() }), "Ana");
        assert_eq!(call_title(&TitleInput { number: "(408) 555-0169", active_ms: Some(0.), ..base() }), "(408) 555-0169");
        assert_eq!(call_title(&TitleInput { conference: true, name: "Ana", ..base() }), "Conference");
    }

    #[test]
    fn call_only_after_two_seconds_active() {
        assert_eq!(call_title(&TitleInput { active_ms: Some(0.), ..base() }), "");
        assert_eq!(call_title(&TitleInput { active_ms: Some(PLACEHOLDER_AFTER_MS - 1.), ..base() }), "");
        assert_eq!(call_title(&TitleInput { active_ms: Some(PLACEHOLDER_AFTER_MS), ..base() }), "Call");
        assert_eq!(call_title(&base()), "");
        assert_eq!(call_title(&TitleInput { ringing: true, ..base() }), "Unknown");
    }

    #[test]
    fn timer_counts_from_the_start() {
        assert_eq!(elapsed_secs(1000., 1000.), 0);
        assert_eq!(elapsed_secs(1000., 62_999.), 61);
        assert_eq!(elapsed_secs(5000., 1000.), 0);
        assert_eq!(mmss(61), "01:01");
        assert_eq!(mmss(3661), "1:01:01");
    }

    #[test]
    fn numbers_as_the_iphone_shows_them() {
        assert_eq!(format_number("5550100123"), "(555) 010-0123");
        assert_eq!(format_number("+15550100123"), "+1 (555) 010-0123");
        assert_eq!(format_number("15550100123"), "1 (555) 010-0123");
        assert_eq!(format_number(" +44 20 7946 0000 "), "+44 20 7946 0000");
        assert_eq!(format_typed("555"), "555");
        assert_eq!(format_typed("5550"), "555-0");
        assert_eq!(format_typed("5550100"), "555-0100");
        assert_eq!(format_typed("55501001"), "(555) 010-01");
        assert_eq!(format_typed("1555"), "1 (555");
        assert_eq!(format_typed("15550100123"), "1 (555) 010-0123");
        assert_eq!(format_typed("+1555"), "+1555");
        assert_eq!(format_typed("*555"), "*555");
    }

    #[test]
    fn labels_and_initials() {
        assert_eq!(label_text("MOBILE"), "mobile");
        assert_eq!(label_text("iphone"), "iPhone");
        assert_eq!(initials("Ana  María López"), "AL");
        assert_eq!(initials("Ana"), "A");
        assert_eq!(initials("555 0100"), "");
    }

    #[test]
    fn dates() {
        assert_eq!(civil_from_days(days_from_civil(2026, 12, 24)), (2026, 12, 24));
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        let now = parse_at("2026-12-24T15:07:00").unwrap();
        assert_eq!(when_text(Some("2026-12-24T09:05:00"), now), "9:05 AM");
        assert_eq!(when_text(Some("2026-12-24T00:00:00"), now), "12:00 AM");
        assert_eq!(when_text(Some("2026-12-23T23:59:59"), now), "Yesterday");
        // 2026-12-21 is a Monday
        assert_eq!(when_text(Some("2026-12-21T10:00:00"), now), "Monday");
        assert_eq!(when_text(Some("2026-12-01T10:00:00"), now), "12/1/26");
        assert_eq!(when_text(None, now), "");
        assert_eq!(when_text(Some("x"), now), "");
        assert_eq!(day_heading(parse_at("2026-11-30T10:00:00").unwrap(), now), "November 30, 2026");
        assert_eq!(time_text(parse_at("2026-12-24T13:30:00").unwrap()), "1:30 PM");
    }
}
