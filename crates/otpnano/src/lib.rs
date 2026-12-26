//! Finds the one-time code in a notification, SMS or email.
//!
//! ```
//! let otp = otpnano::extract(&otpnano::Message::new("Acme", "Your code is 482-913"));
//! # let _ = otp;
//! ```

mod candidates;
mod features;
mod ffi;
mod lexicon;
mod model;
mod text;
mod tokens;

pub use ffi::otpnano_extract;
pub use text::html_to_text;

/// `title` is the notification title or email subject. Give `html` when you have it; both bodies are checked.
#[derive(Clone, Copy, Default, Debug)]
pub struct Message<'a> {
    pub title: &'a str,
    pub text: &'a str,
    pub html: &'a str,
}

impl<'a> Message<'a> {
    pub fn new(title: &'a str, text: &'a str) -> Self {
        Message { title, text, html: "" }
    }
}

#[derive(Clone, PartialEq, Debug)]
pub struct Otp {
    /// Ready to paste: digit codes lose their spaces and dashes, other codes keep them.
    pub code: String,
    /// As written in the message.
    pub raw: String,
    /// 0 to 1.
    pub confidence: f32,
}

struct View {
    chars: Vec<char>,
    subject_end: usize,
    found: Vec<candidates::Candidate>,
}

fn views(m: &Message) -> Vec<View> {
    let mut title = text::clean(m.title);
    title.iter_mut().for_each(|c| *c = if *c == '\n' { ' ' } else { *c });
    if !title.is_empty() {
        title.push('\n');
    }
    let mut bodies = Vec::new();
    if text::is_html(m.text) {
        bodies.push(text::clean(&text::html_to_text(m.text)));
    } else if !m.text.trim().is_empty() {
        bodies.push(text::clean(m.text));
    }
    if !m.html.trim().is_empty() {
        bodies.push(text::clean(&text::html_to_text(m.html)));
    }
    if bodies.is_empty() {
        bodies.push(Vec::new());
    }
    bodies
        .into_iter()
        .map(|b| {
            let mut chars = title.clone();
            chars.extend(b);
            View { found: candidates::find(&chars), subject_end: title.len(), chars }
        })
        .collect()
}

/// The code, if the model is confident enough: the default threshold favours silence over a wrong code.
pub fn extract(m: &Message) -> Option<Otp> {
    best(m).filter(|o| model::Model::large().is_some_and(|l| o.confidence >= l.threshold))
}

/// Below or above these the small model's verdict stands; in between the large one decides.
const SURE_NONE: f32 = 0.002;
const SURE_CODE: f32 = 0.998;

/// The most likely code whatever its confidence, for callers that set their own threshold.
pub fn best(m: &Message) -> Option<Otp> {
    let views = views(m);
    if views.iter().all(|v| v.found.is_empty()) {
        return None; // most notifications end here, without touching a model
    }
    let seen: Vec<_> = views
        .iter()
        .map(|v| {
            let feats = features::extract(&v.chars, v.subject_end, &v.found);
            (v, feats, tokens::encode(&v.chars, v.subject_end, &v.found, &candidates::links(&v.chars)))
        })
        .collect();
    let ask = |model: &model::Model| {
        seen.iter()
            .filter_map(|(v, feats, toks)| pick(v, &model.score(&toks.ids, &toks.at, feats)))
            .max_by(|a, b| a.confidence.total_cmp(&b.confidence))
    };
    let first = ask(model::Model::small()?)?;
    if (SURE_NONE..=SURE_CODE).contains(&first.confidence) {
        return ask(model::Model::large()?);
    }
    Some(first)
}

fn pick(v: &View, scores: &[f32]) -> Option<Otp> {
    // softmax against "no code", which has score 0
    let top = scores.iter().copied().fold(0.0, f32::max);
    let total = (-top).exp() + scores.iter().map(|s| (s - top).exp()).sum::<f32>();
    let keys: Vec<Vec<char>> = v.found.iter().map(|c| features::key(&v.chars, c)).collect();
    let mut best: Option<(usize, f32)> = None;
    for i in 0..keys.len() {
        if keys[..i].contains(&keys[i]) {
            continue; // counted with its first appearance
        }
        let p = (i..keys.len()).filter(|j| keys[*j] == keys[i]).map(|j| (scores[j] - top).exp()).sum::<f32>() / total;
        if best.is_none_or(|b| p > b.1) {
            best = Some((i, p));
        }
    }
    best.map(|(i, confidence)| {
        let c = &v.found[i];
        Otp { code: features::display(&v.chars, c), raw: v.chars[c.start..c.end].iter().collect(), confidence }
    })
}

/// Training support: what the model sees for each body.
#[doc(hidden)]
pub struct Dump {
    pub tokens: Vec<u16>,
    pub shared: usize,
    /// code, token index, feature ids
    pub cands: Vec<(String, Option<usize>, Vec<u16>)>,
}

#[doc(hidden)]
pub fn dump(m: &Message) -> Vec<Dump> {
    views(m)
        .into_iter()
        .map(|v| {
            let f = features::extract(&v.chars, v.subject_end, &v.found);
            let t = tokens::encode(&v.chars, v.subject_end, &v.found, &candidates::links(&v.chars));
            let codes = v.found.iter().map(|c| features::display(&v.chars, c));
            Dump {
                shared: features::shared_len(&v.chars, v.subject_end),
                cands: codes.zip(t.at).zip(f).map(|((c, a), f)| (c, a, f)).collect(),
                tokens: t.ids,
            }
        })
        .collect()
}
