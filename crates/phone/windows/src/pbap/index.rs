//! Number normalization and the lists the Phone window shows: favorites and grouped recents, each
//! row resolved to a contact through the shared index (the Tetherly app's contacts first, then the
//! names PBAP itself sent).

use std::collections::HashMap;

use serde::Serialize;

use super::vcard::{CallKind, Card};

pub fn digits(s: &str) -> String {
    s.chars().filter(char::is_ascii_digit).collect()
}

/// The trailing digits numbers are matched on, so `+44 20 7946 0018` and `020 7946 0018` meet.
/// Short numbers (service codes) match whole. Same rule as the contacts store.
pub fn number_key(s: &str) -> Option<String> {
    const TAIL: usize = 9;
    let d = digits(s);
    match d.len() {
        0..=2 => None,
        n if n > TAIL => Some(d[n - TAIL..].to_string()),
        _ => Some(d),
    }
}

/// A contact found for a number.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Who {
    pub name: String,
    /// Tetherly app contact id (photos and the contact card).
    pub contact_id: Option<String>,
    pub has_photo: bool,
    /// The number's label on that contact (`mobile`).
    pub label: Option<String>,
}

/// Number key to name, from PBAP cards (the fallback when the app's contacts do not know it).
#[derive(Default)]
pub struct Index {
    names: HashMap<String, (String, String)>,
}

impl Index {
    pub fn build<'a>(cards: impl IntoIterator<Item = &'a Card>) -> Index {
        let mut names = HashMap::new();
        for c in cards {
            if c.name.is_empty() {
                continue;
            }
            for t in &c.tels {
                if let Some(k) = number_key(&t.number) {
                    names.entry(k).or_insert_with(|| (c.name.clone(), t.label.clone()));
                }
            }
        }
        Index { names }
    }

    /// `primary` (the app's contacts) first, then the PBAP names.
    /// An empty or too short number is no one: it never reaches either lookup.
    pub fn resolve(&self, number: &str, primary: &dyn Fn(&str) -> Option<Who>) -> Option<Who> {
        number_key(number)?;
        if let Some(w) = primary(number) {
            return Some(w);
        }
        let (name, label) = self.names.get(&number_key(number)?)?.clone();
        Some(Who { name, label: (!label.is_empty()).then_some(label), ..Default::default() })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Favorite {
    pub name: String,
    pub number: String,
    pub label: String,
    pub contact_id: Option<String>,
    pub has_photo: bool,
}

pub fn favorites(cards: &[Card], idx: &Index, primary: &dyn Fn(&str) -> Option<Who>) -> Vec<Favorite> {
    let mut out = Vec::new();
    for c in cards {
        let Some(t) = c.tels.first() else {
            continue;
        };
        let who = idx.resolve(&t.number, primary).unwrap_or_default();
        let name = if who.name.is_empty() { c.name.clone() } else { who.name };
        out.push(Favorite {
            name: if name.is_empty() { t.number.clone() } else { name },
            number: t.number.clone(),
            label: if t.label.is_empty() { who.label.unwrap_or_default() } else { t.label.clone() },
            contact_id: who.contact_id,
            has_photo: who.has_photo,
        });
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Recent {
    /// Empty for a hidden caller.
    pub number: String,
    /// Contact name, else empty (the page shows the number).
    pub name: String,
    pub label: String,
    pub kind: CallKind,
    /// Newest call of the group.
    pub at: Option<String>,
    /// Every call in the group, newest first.
    pub times: Vec<String>,
    pub count: usize,
    pub contact_id: Option<String>,
    pub has_photo: bool,
}

/// Call history newest first, consecutive calls with the same number and the same missed state
/// grouped as on the iPhone (`Anna (3)`).
pub fn recents(history: &[Card], idx: &Index, primary: &dyn Fn(&str) -> Option<Who>) -> Vec<Recent> {
    let mut calls: Vec<&Card> = history.iter().filter(|c| c.call.is_some()).collect();
    // the phone sends newest first; keep its order where times tie or are missing
    calls.sort_by(|a, b| b.at.cmp(&a.at));
    let mut out: Vec<Recent> = Vec::new();
    let mut cache: HashMap<String, Option<Who>> = HashMap::new();
    for c in calls {
        let kind = c.call.unwrap_or(CallKind::Received);
        let tel = c.tels.first();
        let number = tel.map(|t| t.number.clone()).unwrap_or_default();
        let key = number_key(&number);
        if let Some(last) = out.last_mut() {
            let same_who = match &key {
                Some(k) => number_key(&last.number).as_ref() == Some(k),
                None => last.number.is_empty() && number.is_empty(),
            };
            if same_who && (last.kind == CallKind::Missed) == (kind == CallKind::Missed) {
                last.count += 1;
                last.times.extend(c.at.clone());
                continue;
            }
        }
        let who = cache.entry(number.clone()).or_insert_with(|| idx.resolve(&number, primary)).clone().unwrap_or_default();
        let name = if !who.name.is_empty() { who.name } else { c.name.clone() };
        let label = tel.map(|t| t.label.clone()).filter(|l| !l.is_empty()).or(who.label).unwrap_or_default();
        out.push(Recent {
            number,
            name,
            label,
            kind,
            at: c.at.clone(),
            times: c.at.clone().into_iter().collect(),
            count: 1,
            contact_id: who.contact_id,
            has_photo: who.has_photo,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::vcard::{parse, Tel};
    use super::*;

    #[test]
    fn number_keys_meet() {
        assert_eq!(number_key("+44 20 7946 0018"), number_key("020 7946 0018"));
        assert_eq!(number_key("(555) 123-4567"), Some("551234567".into()));
        assert_eq!(number_key("112"), Some("112".into()));
        assert_eq!(number_key("*1"), None);
        assert_eq!(digits("+1 (555) 010-0000"), "15550100000");
    }

    fn call(name: &str, n: &str, kind: &str, at: &str) -> String {
        format!("BEGIN:VCARD\nVERSION:3.0\nFN:{name}\nTEL;TYPE=CELL:{n}\nX-IRMC-CALL-DATETIME;TYPE={kind}:{at}\nEND:VCARD\n")
    }

    #[test]
    fn recents_group_and_resolve() {
        let t = [
            call("", "+1 555 010 0001", "MISSED", "20261212T100000"),
            call("", "+15550100001", "MISSED", "20261212T090000"),
            call("", "+15550100001", "RECEIVED", "20261212T080000"),
            call("Bob", "555 010 0002", "DIALED", "20261211T080000"),
            call("", "", "MISSED", "20261210T080000"),
        ]
        .concat();
        let cards = parse(&t);
        let idx = Index::build(&cards);
        let primary = |n: &str| {
            (number_key(n) == number_key("5550100001")).then(|| Who { name: "Anna".into(), contact_id: Some("A1".into()), has_photo: true, label: None })
        };
        let r = recents(&cards, &idx, &primary);
        assert_eq!(r.len(), 4);
        assert_eq!((r[0].name.as_str(), r[0].count, r[0].kind), ("Anna", 2, CallKind::Missed));
        assert_eq!(r[0].times, vec!["2026-12-12T10:00:00", "2026-12-12T09:00:00"]);
        assert_eq!(r[0].contact_id.as_deref(), Some("A1"));
        assert_eq!((r[1].kind, r[1].count), (CallKind::Received, 1));
        assert_eq!((r[2].name.as_str(), r[2].label.as_str()), ("Bob", "mobile"));
        assert_eq!(r[3].number, "");
    }

    #[test]
    fn an_empty_or_short_number_matches_no_contact() {
        let cards = vec![Card { name: "Me".into(), tels: vec![Tel { label: "".into(), number: "".into() }], ..Default::default() }];
        let idx = Index::build(&cards);
        // a lookup that would match anything, like a first contact fallback
        let any = |_: &str| Some(Who { name: "First".into(), ..Default::default() });
        assert!(idx.resolve("", &any).is_none());
        assert!(idx.resolve("+1", &any).is_none());
        assert!(idx.resolve("  ", &any).is_none());
        assert_eq!(idx.resolve("5550100003", &any).unwrap().name, "First");
    }

    #[test]
    fn index_falls_back_to_pbap_names() {
        let cards = vec![Card { name: "Cy".into(), tels: vec![Tel { label: "home".into(), number: "+1 555 010 0003".into() }], ..Default::default() }];
        let idx = Index::build(&cards);
        let none = |_: &str| None;
        let w = idx.resolve("5550100003", &none).unwrap();
        assert_eq!((w.name.as_str(), w.label.as_deref()), ("Cy", Some("home")));
        assert!(idx.resolve("999", &none).is_none());
        let f = favorites(&cards, &idx, &none);
        assert_eq!((f[0].name.as_str(), f[0].label.as_str()), ("Cy", "home"));
    }
}
