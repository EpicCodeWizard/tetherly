//! One contact as the phone sends it: compact JSON with one-letter keys, empty fields left out.
//! Labels are Apple's with the `_$!<...>!$_` wrapper removed (`Mobile`, `Home`), custom labels as
//! typed.

use serde::{Deserialize, Serialize};

/// `[label, value]`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Labeled(pub String, pub String);

/// `[label, street, city, state, postal code, country]`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "Vec<String>", into = "Vec<String>")]
pub struct PostalAddress {
    pub label: String,
    pub street: String,
    pub city: String,
    pub state: String,
    pub postal_code: String,
    pub country: String,
}

impl From<Vec<String>> for PostalAddress {
    fn from(v: Vec<String>) -> Self {
        let mut it = v.into_iter();
        let mut n = || it.next().unwrap_or_default();
        PostalAddress { label: n(), street: n(), city: n(), state: n(), postal_code: n(), country: n() }
    }
}

impl From<PostalAddress> for Vec<String> {
    fn from(a: PostalAddress) -> Self {
        vec![a.label, a.street, a.city, a.state, a.postal_code, a.country]
    }
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// `CNContact.identifier`.
    pub i: String,
    /// An organization card (`CNContactType.organization`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub k: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub p: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub g: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub m: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub f: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub s: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub n: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub o: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub d: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub j: String,
    /// Phone numbers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub t: Vec<Labeled>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub e: Vec<Labeled>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub a: Vec<PostalAddress>,
    /// `YYYY-MM-DD`, or `--MM-DD` without a year.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub b: String,
    /// Only when the app may read notes (an entitlement free teams do not get).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub x: String,
    /// Has a thumbnail; it comes on the thumbnail channel.
    #[serde(default, skip_serializing_if = "is_false")]
    pub im: bool,
}

impl Record {
    /// What a contacts app shows: the person's name, else the company, else a number or address.
    pub fn display_name(&self) -> String {
        let person = [&self.p, &self.g, &self.m, &self.f, &self.s]
            .iter()
            .filter(|s| !s.is_empty())
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        if !self.k && !person.is_empty() {
            return person;
        }
        [&self.o, &person, &self.n]
            .into_iter()
            .chain(self.e.first().map(|l| &l.1))
            .chain(self.t.first().map(|l| &l.1))
            .find(|s| !s.is_empty())
            .cloned()
            .unwrap_or_default()
    }

    /// Sort key: family name first for people, as the phone's default list.
    pub fn sort_key(&self) -> String {
        let k = if !self.k && !self.f.is_empty() { format!("{} {}", self.f, self.g) } else { self.display_name() };
        k.trim().to_lowercase()
    }

    /// Lowercased text a search matches against.
    pub fn haystack(&self) -> String {
        let mut h = vec![self.display_name(), self.n.clone(), self.o.clone(), self.d.clone(), self.j.clone()];
        h.extend(self.e.iter().map(|l| l.1.clone()));
        h.extend(self.t.iter().map(|l| l.1.clone()));
        h.extend(self.a.iter().map(|a| format!("{} {} {} {}", a.street, a.city, a.state, a.country)));
        h.join("\n").to_lowercase()
    }
}

/// Only the digits of a phone number.
pub fn digits(s: &str) -> String {
    s.chars().filter(char::is_ascii_digit).collect()
}

/// The trailing digits two numbers are matched on, so `+44 20 7946 0018` and `020 7946 0018`
/// meet. Short numbers (service codes) match whole.
pub fn number_key(s: &str) -> Option<String> {
    const TAIL: usize = 9;
    let d = digits(s);
    match d.len() {
        0..=2 => None,
        n if n > TAIL => Some(d[n - TAIL..].to_string()),
        _ => Some(d),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_json_round_trip() {
        let r = Record {
            i: "A:ABPerson".into(),
            g: "Anna".into(),
            f: "Bell".into(),
            t: vec![Labeled("Mobile".into(), "+44 20 7946 0018".into())],
            a: vec![PostalAddress { label: "Home".into(), city: "London".into(), ..Default::default() }],
            im: true,
            ..Default::default()
        };
        let j = serde_json::to_string(&r).unwrap();
        assert_eq!(j, r#"{"i":"A:ABPerson","g":"Anna","f":"Bell","t":[["Mobile","+44 20 7946 0018"]],"a":[["Home","","London","","",""]],"im":true}"#);
        assert_eq!(serde_json::from_str::<Record>(&j).unwrap(), r);
        // short address arrays from a future phone still parse
        let short: Record = serde_json::from_str(r#"{"i":"x","a":[["Work","1 Road"]]}"#).unwrap();
        assert_eq!(short.a[0].street, "1 Road");
    }

    #[test]
    fn names() {
        let mut r = Record { i: "1".into(), g: "Anna".into(), f: "Bell".into(), o: "Acme".into(), ..Default::default() };
        assert_eq!(r.display_name(), "Anna Bell");
        assert_eq!(r.sort_key(), "bell anna");
        r.k = true;
        assert_eq!(r.display_name(), "Acme");
        let bare = Record { i: "2".into(), t: vec![Labeled("Home".into(), "123".into())], ..Default::default() };
        assert_eq!(bare.display_name(), "123");
    }

    #[test]
    fn number_keys_meet_across_formats() {
        assert_eq!(number_key("+44 20 7946 0018"), number_key("020 7946 0018"));
        assert_eq!(number_key("(555) 010-9999"), Some("5550109999"[1..].to_string()));
        assert_eq!(number_key("112"), Some("112".into()));
        assert_eq!(number_key("+1"), None);
    }
}
