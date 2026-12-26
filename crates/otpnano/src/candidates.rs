//! Lists every span that could be a code. Deliberately generous: the model decides.

const MAX: usize = 40;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Kind {
    Digits,
    Groups,
    Single,
    Prefixed,
    Dashed,
    Alnum,
    Upper,
    Mixed,
    Lower,
    Phrase,
}

#[derive(Clone, Debug)]
pub struct Candidate {
    pub start: usize,
    pub end: usize,
    pub kind: Kind,
}

#[derive(Clone, Copy, PartialEq)]
enum T {
    Digits,
    Upper,
    Lower, // lowercase or Capitalized
    Mixed, // inner capitals
    Alnum,
}

struct Tok {
    s: usize,
    e: usize,
    t: T,
}

impl Tok {
    fn len(&self) -> usize {
        self.e - self.s
    }
}

fn classify(w: &[char]) -> T {
    let digits = w.iter().filter(|c| c.is_ascii_digit()).count();
    if digits == w.len() {
        T::Digits
    } else if digits > 0 {
        T::Alnum
    } else if w.iter().all(|c| c.is_ascii_uppercase()) {
        T::Upper
    } else if w[1..].iter().all(|c| c.is_ascii_lowercase()) {
        T::Lower
    } else {
        T::Mixed
    }
}

const CODE_WORDS: &[&str] = &[
    "code", "codes", "passcode", "password", "passphrase", "otp", "pin", "token", "phrase", "key", "tan", "mfa", "2fa",
    "verification", "verify", "login", "security", "otc", "passkey", "cod", "secret",
];

fn lower(w: &[char]) -> String {
    w.iter().map(|c| c.to_ascii_lowercase()).collect()
}

fn is_code_word(w: &[char]) -> bool {
    w.len() <= 12 && CODE_WORDS.contains(&lower(w).as_str())
}

/// Words inside ordinary hyphenated phrases: state-of-the-art, end-to-end.
fn is_link_word(w: &[char]) -> bool {
    w.len() < 3 || matches!(lower(w).as_str(), "the" | "and" | "for" | "per" | "you" | "out" | "off" | "not" | "with" | "free" | "time")
}

/// Letters no English word would have: few vowels or a long consonant run.
fn is_gibberish(w: &[char]) -> bool {
    let vowel = |c: &char| matches!(c.to_ascii_lowercase(), 'a' | 'e' | 'i' | 'o' | 'u' | 'y');
    let run = w.split(vowel).map(<[char]>::len).max().unwrap_or(0);
    w.len() >= 5 && (run >= 5 || run >= 4 && w[0].is_ascii_uppercase() && w[1].is_ascii_uppercase() || w.iter().filter(|c| vowel(c)).count() * 5 < w.len())
}

/// Spans of links, mail addresses and bare domains.
pub fn links(x: &[char]) -> Vec<(usize, usize)> {
    const TLD: &[&str] =
        &["com", "net", "org", "io", "co", "app", "example", "test", "dev", "ly", "me", "gg", "gov", "edu", "uk", "us", "ai", "link", "to"];
    let mut out = Vec::new();
    let mut i = 0;
    while i < x.len() {
        if x[i].is_whitespace() {
            i += 1;
            continue;
        }
        let s = i;
        while i < x.len() && !x[i].is_whitespace() {
            i += 1;
        }
        let w = &x[s..i];
        let scheme = w.windows(3).position(|p| p == [':', '/', '/']);
        if let Some(p) = scheme {
            let from = w[..p].iter().rposition(|c| !c.is_ascii_alphabetic()).map_or(0, |q| q + 1);
            out.push((s + from, i));
            continue;
        }
        let at = w.iter().skip(1).any(|c| *c == '@') && w.contains(&'.');
        let mut domain = false;
        for (k, c) in w.iter().enumerate() {
            if *c == '.' && k > 0 && w[k - 1].is_ascii_alphanumeric() {
                let tail: Vec<char> = w[k + 1..].iter().take_while(|c| c.is_ascii_alphabetic()).copied().collect();
                let next = w.get(k + 1 + tail.len());
                // any-domain.xy/path is a link whatever its ending
                if (2..=10).contains(&tail.len()) && next == Some(&'/') && w.len() > k + 2 + tail.len() {
                    domain = true;
                    break;
                }
                if tail.len() <= 7 && TLD.contains(&lower(&tail).as_str()) && !next.is_some_and(|c| c.is_ascii_digit()) {
                    domain = true;
                    break;
                }
            }
        }
        if at || domain {
            out.push((s, i));
        }
    }
    out
}

/// "20min", "3rd", "10am", "1080p": numbers with a unit are never codes.
fn has_unit(w: &[char]) -> bool {
    const U: &[&str] = &[
        "st", "nd", "rd", "th", "am", "pm", "min", "mins", "m", "h", "hr", "hrs", "s", "sec", "secs", "d", "k", "x", "px", "kb",
        "mb", "gb", "tb", "km", "kg", "g", "lb", "lbs", "mi", "ml", "cm", "mm", "p", "c", "f", "w", "v", "kwh", "hz", "pts", "usd",
        "eur", "gbp", "days", "day", "oz", "ft", "am-", "bn",
    ];
    let n = w.iter().take_while(|c| c.is_ascii_digit()).count();
    n > 0 && w[n..].iter().all(|c| c.is_ascii_alphabetic()) && U.contains(&lower(&w[n..]).as_str())
}

/// XX4137, 8072xxxx79: account and card numbers with their middle or start hidden.
fn is_masked(w: &[char]) -> bool {
    let run = |c: char| w.split(|x| !x.eq_ignore_ascii_case(&c)).map(<[char]>::len).max().unwrap_or(0);
    let x = run('x');
    x >= 3 || x == 2 && w[..2].iter().all(|c| c.eq_ignore_ascii_case(&'x')) && w[2..].iter().all(|c| c.is_ascii_digit())
}

struct Finder<'a> {
    x: &'a [char],
    toks: Vec<Tok>,
    links: Vec<(usize, usize)>,
    talks_of_codes: bool,
    out: Vec<Candidate>,
}

impl Finder<'_> {
    fn add(&mut self, start: usize, end: usize, kind: Kind) {
        if self.out.len() >= 200 || self.links.iter().any(|l| start < l.1 && end > l.0) {
            return;
        }
        if self.out.iter().any(|c| start < c.end && end > c.start) {
            return;
        }
        self.out.push(Candidate { start, end, kind });
    }

    fn gap(&self, i: usize) -> &[char] {
        &self.x[self.toks[i].e..self.toks[i + 1].s]
    }

    /// The gap without spaces: ' ' for plain space, or its single punctuation mark; None if anything else.
    fn sep(&self, i: usize) -> Option<char> {
        let g = self.gap(i);
        if g.is_empty() || g.len() > 4 {
            return None;
        }
        let mut core = g.iter().filter(|c| **c != ' ');
        match (core.next(), core.next()) {
            (None, _) => Some(' '),
            (Some(c), None) if matches!(c, '-' | '.' | '|' | '_' | '*' | '/' | '\n' | '\u{b7}' | '\u{2022}' | ':' | '+' | '~') => Some(*c),
            _ => None,
        }
    }

    fn alone(&self, s: usize, e: usize) -> bool {
        (s == 0 || self.x[s - 1] == '\n') && self.x.get(e).is_none_or(|c| *c == '\n')
    }

    fn currency_before(&self, s: usize) -> bool {
        let mut i = s;
        while i > 0 && matches!(self.x[i - 1], ' ' | '.') && s - i < 2 {
            i -= 1;
        }
        let from = self.x[..i].iter().rposition(|c| !c.is_ascii_alphabetic()).map_or(0, |p| p + 1);
        if i - from <= 4 && matches!(lower(&self.x[from..i]).as_str(), "rs" | "inr" | "usd" | "eur" | "gbp" | "php" | "ngn" | "kes" | "ksh" | "aed" | "sgd" | "myr" | "aud" | "cad" | "zar" | "pkr" | "bdt" | "lkr" | "idr" | "thb" | "vnd" | "jpy" | "cny" | "ghs" | "ugx" | "tzs") {
            // SGD-123456 is a prefixed code, SGD 123456 an amount
            return self.x.get(i) != Some(&'-');
        }
        i > 0 && matches!(self.x[i - 1], '$' | '€' | '£' | '₹' | '¥')
    }

    /// Part of a longer number such as 1,482.50 or 10.0.4821.7, or a percentage.
    fn inside_number(&self, s: usize, e: usize) -> bool {
        let x = self.x;
        let d = |i: usize| x.get(i).is_some_and(|c| c.is_ascii_digit());
        let joins = |c: Option<&char>| matches!(c, Some('.' | ','));
        (s >= 2 && joins(x.get(s - 1)) && d(s - 2) || joins(x.get(e)) && d(e + 1))
            || x.get(e) == Some(&'%')
            || x.get(e) == Some(&'#') && s > 0 && x[s - 1] == '*' // *121*5548#
            || s > 0 && x[s - 1] == '+'
            || self.currency_before(s)
    }

    /// One digit per cell, span or space: 4 8 1 9 0 3
    fn singles(&mut self) {
        let mut i = 0;
        while i < self.toks.len() {
            let mut j = i;
            let one = |t: &Tok| t.t == T::Digits && t.len() == 1;
            if one(&self.toks[i]) {
                let first = if i + 1 < self.toks.len() { self.sep(i) } else { None };
                while first.is_some() && j + 1 < self.toks.len() && one(&self.toks[j + 1]) && self.sep(j) == first {
                    j += 1;
                }
                if (4..=10).contains(&(j - i + 1)) {
                    self.add(self.toks[i].s, self.toks[j].e, Kind::Single);
                }
            }
            i = j + 1;
        }
    }

    /// Tokens joined by bare dashes, taken as one unit.
    fn dash_chains(&mut self) {
        let mut i = 0;
        while i < self.toks.len() {
            let mut j = i;
            while j + 1 < self.toks.len() && self.gap(j) == ['-'] {
                j += 1;
            }
            if j > i {
                self.chain(i, j);
            }
            i = j + 1;
        }
    }

    fn chain(&mut self, i: usize, j: usize) {
        let (mut a, mut b) = (i, j);
        let wordy = |f: &Self, k: usize| {
            let t = &f.toks[k];
            t.t == T::Lower && t.len() > 1 || t.t == T::Mixed || t.t == T::Upper && (t.len() > 5 || is_code_word(&f.x[t.s..t.e]))
        };
        while a < b && wordy(self, a) {
            a += 1;
        }
        while b > a && wordy(self, b) {
            b -= 1;
        }
        let digits_only = self.toks[a..=b].iter().all(|t| t.t == T::Digits);
        let total: usize = self.toks[a..=b].iter().map(Tok::len).sum();
        if digits_only && (a, b) != (i, j) && total >= 4 {
            // code-482913, 482913-valid
            self.digit_run(a, b);
            return;
        }
        let (a, b) = (i, j);
        let (s, e, n) = (self.toks[a].s, self.toks[b].e, b - a + 1);
        if digits_only && (a, b) == (i, j) && self.toks[i..=j].iter().all(|t| t.t == T::Digits) {
            self.digit_run(a, b);
            return;
        }
        let ts = &self.toks[a..=b];
        let len: usize = ts.iter().map(Tok::len).sum();
        if n > 6 || !(4..=28).contains(&len) {
            return;
        }
        let digit = ts.iter().any(|t| matches!(t.t, T::Digits | T::Alnum));
        if n == 2 && ts[0].t == T::Upper && ts[0].len() <= 5 && ts[1].t == T::Digits && ts[1].len() >= 3 {
            self.add(s, e, Kind::Prefixed);
        } else if digit || ts.iter().all(|t| t.t == T::Upper) || ts.iter().any(|t| t.t == T::Mixed) {
            let unit = ts.iter().any(|t| t.t == T::Alnum && has_unit(&self.x[t.s..t.e]));
            if !(unit && ts.iter().any(|t| t.t == T::Lower)) {
                self.add(s, e, Kind::Dashed);
            }
        } else if self.alone(s, e) || self.anchored(a) || n >= 3 && !ts.iter().any(|t| is_link_word(&self.x[t.s..t.e])) {
            self.add(s, e, Kind::Phrase);
        }
    }

    fn digit_run(&mut self, a: usize, b: usize) {
        let (s, e) = (self.toks[a].s, self.toks[b].e);
        let total: usize = self.toks[a..=b].iter().map(Tok::len).sum();
        if (4..=12).contains(&total) && !self.inside_number(s, e) {
            self.add(s, e, if a == b { Kind::Digits } else { Kind::Groups });
        }
    }

    /// 123 456, 29.07.46, 123 - 456
    fn spaced_groups(&mut self) {
        let mut i = 0;
        while i < self.toks.len() {
            let group = |t: &Tok| t.t == T::Digits && (1..=5).contains(&t.len());
            let mut j = i;
            if group(&self.toks[i]) && self.toks[i].len() > 1 && i + 1 < self.toks.len() {
                if self.sep(i).is_some_and(|c| matches!(c, ' ' | '.' | '-' | '_' | '/' | '\u{b7}' | '|')) {
                    let gap = self.gap(i).to_vec();
                    while j + 1 < self.toks.len() && group(&self.toks[j + 1]) && self.gap(j) == gap {
                        j += 1;
                    }
                    let lens: Vec<usize> = self.toks[i..=j].iter().map(Tok::len).collect();
                    let money = gap == ['.'] && lens.len() == 2 && lens[1] <= 2;
                    let dashed = gap.contains(&'-') && lens.len() > 1 && lens.iter().sum::<usize>() >= 6;
                    let tail = lens.len() > 2 && lens[..lens.len() - 1].iter().all(|l| *l == lens[0] && *l > 2) && lens[lens.len() - 1] < lens[0];
                    let even = dashed || tail || lens.iter().all(|l| *l == lens[0]) || matches!(lens[..], [3, 4] | [4, 3] | [3, 3, 4] | [2, 3, 2] | [2, 2, 3] | [3, 2, 3] | [2, 3] | [3, 2]);
                    let total: usize = lens.iter().sum();
                    let (s, e) = (self.toks[i].s, self.toks[j].e);
                    if j > i && even && !money && (4..=12).contains(&total) && !self.inside_number(s, e) {
                        self.add(s, e, Kind::Groups);
                    }
                }
            }
            i = j + 1;
        }
    }

    /// A code word shortly before on the same sentence, joined by "is", ":", "=" or a quote; or shortly after.
    fn anchored(&self, i: usize) -> bool {
        let mut joined = false;
        for k in (i.saturating_sub(6)..i).rev() {
            let g = self.gap(k);
            if g.contains(&'\n') && !g.contains(&':') && k + 1 != i {
                break;
            }
            if g.iter().any(|c| matches!(c, ':' | '=' | '"' | '\'' | '-' | '\n' | '(' | '[' | '*')) {
                joined = true;
            }
            let w = &self.x[self.toks[k].s..self.toks[k].e];
            if g.iter().any(|c| matches!(c, '.' | '!' | '?')) {
                break;
            }
            if matches!(lower(w).as_str(), "is" | "enter" | "use" | "type") {
                joined = true;
            }
            if is_code_word(w) {
                return joined;
            }
        }
        // "QWKTRZ is your sign-in code"
        let next = |k: usize| self.toks.get(k).map(|t| lower(&self.x[t.s..t.e]));
        next(i + 1).as_deref() == Some("is") && (i + 2..i + 8).any(|k| self.toks.get(k).is_some_and(|t| is_code_word(&self.x[t.s..t.e])))
    }

    fn words(&mut self) {
        for i in 0..self.toks.len() {
            let Tok { s, e, t } = self.toks[i];
            let w = &self.x[s..e];
            let n = e - s;
            match t {
                T::Digits if (4..=10).contains(&n) && !self.inside_number(s, e) => self.add(s, e, Kind::Digits),
                T::Alnum if (4..=22).contains(&n) && !has_unit(w) && !is_masked(w) => {
                    // OTP482913, code482913Please, 482913The: a missing space on either side
                    let k = w.iter().take_while(|c| c.is_ascii_alphabetic()).count();
                    let d = w[k..].iter().take_while(|c| c.is_ascii_digit()).count();
                    let tail = &w[k + d..];
                    let word_after = tail.len() > 1 && classify(tail) == T::Lower && tail[0].is_ascii_uppercase();
                    if (4..=10).contains(&d) && (tail.is_empty() || word_after) && (k == 0 || k >= 2 && is_code_word(&w[..k])) {
                        self.add(s + k, s + k + d, Kind::Digits)
                    } else {
                        if n <= 14 {
                            self.add(s, e, Kind::Alnum)
                        }
                    }
                }
                T::Upper | T::Mixed | T::Lower if (4..=12).contains(&n) && !is_code_word(w) => {
                    if self.alone(s, e) && self.talks_of_codes || self.anchored(i) || is_gibberish(w) {
                        let kind = match t {
                            T::Upper => Kind::Upper,
                            T::Mixed => Kind::Mixed,
                            _ => Kind::Lower,
                        };
                        self.add(s, e, kind)
                    }
                }
                _ => {}
            }
        }
    }
}

pub fn find(x: &[char]) -> Vec<Candidate> {
    let mut toks = Vec::new();
    let mut i = 0;
    while i < x.len() {
        if !x[i].is_ascii_alphanumeric() {
            i += 1;
            continue;
        }
        let s = i;
        while i < x.len() && x[i].is_ascii_alphanumeric() {
            i += 1;
        }
        toks.push(Tok { s, e: i, t: classify(&x[s..i]) });
    }
    let talks_of_codes = toks.iter().any(|t| is_code_word(&x[t.s..t.e]));
    let mut f = Finder { x, toks, links: links(x), talks_of_codes, out: Vec::new() };
    f.singles();
    f.dash_chains();
    f.spaced_groups();
    f.words();
    f.out.sort_by_key(|c| c.start);
    f.out.truncate(MAX);
    f.out
}
