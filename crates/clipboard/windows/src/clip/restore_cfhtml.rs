//! Builds CF_HTML ("HTML Format") with byte offsets.

const PRE: &[u8] = b"<html><body>\r\n<!--StartFragment-->";
const POST: &[u8] = b"<!--EndFragment-->\r\n</body></html>";
const START_MARKER: &str = "<!--StartFragment-->";
const END_MARKER: &str = "<!--EndFragment-->";

fn header(sh: usize, eh: usize, sf: usize, ef: usize) -> String {
    format!("Version:0.9\r\nStartHTML:{sh:010}\r\nEndHTML:{eh:010}\r\nStartFragment:{sf:010}\r\nEndFragment:{ef:010}\r\n")
}

fn header_len() -> usize {
    header(0, 0, 0, 0).len()
}

/// Matches the test vector generator's CF_HTML byte for byte.
pub fn from_fragment(fragment: &[u8]) -> Vec<u8> {
    let hl = header_len();
    let sf = hl + PRE.len();
    let ef = sf + fragment.len();
    let eh = ef + POST.len();
    let mut out = header(hl, eh, sf, ef).into_bytes();
    out.extend_from_slice(PRE);
    out.extend_from_slice(fragment);
    out.extend_from_slice(POST);
    out
}

pub fn from_html(html: &[u8]) -> Vec<u8> {
    let html = html.strip_prefix(&[0xEF, 0xBB, 0xBF][..]).unwrap_or(html);
    let start = index_of(html, START_MARKER, 0);
    let end = start.and_then(|s| index_of(html, END_MARKER, s));
    if let (Some(s), Some(e)) = (start, end)
        && e > s
    {
        return with_offsets(html.to_vec(), s + START_MARKER.len(), e);
    }
    let Some(body) = index_of(html, "<body", 0) else { return from_fragment(html) };
    let body_end = html[body..].iter().position(|&c| c == b'>');
    let close = last_index_of(html, "</body");
    let (Some(be), Some(close)) = (body_end, close) else { return from_fragment(html) };
    if close < body + be {
        return from_fragment(html);
    }
    let after_body = body + be + 1;
    let mut marked = html[..after_body].to_vec();
    marked.extend_from_slice(START_MARKER.as_bytes());
    marked.extend_from_slice(&html[after_body..close]);
    marked.extend_from_slice(END_MARKER.as_bytes());
    marked.extend_from_slice(&html[close..]);
    let frag_start = after_body + START_MARKER.len();
    with_offsets(marked, frag_start, frag_start + (close - after_body))
}

fn with_offsets(doc: Vec<u8>, frag_start: usize, frag_end: usize) -> Vec<u8> {
    let hl = header_len();
    let mut out = header(hl, hl + doc.len(), hl + frag_start, hl + frag_end).into_bytes();
    out.extend_from_slice(&doc);
    out
}

fn match_at(s: &[u8], needle: &str, i: usize) -> bool {
    needle.bytes().enumerate().all(|(j, n)| s[i + j].eq_ignore_ascii_case(&n))
}

fn index_of(s: &[u8], needle: &str, from: usize) -> Option<usize> {
    let n = needle.len();
    if s.len() < n {
        return None;
    }
    (from..=s.len() - n).find(|&i| match_at(s, needle, i))
}

fn last_index_of(s: &[u8], needle: &str) -> Option<usize> {
    let n = needle.len();
    if s.len() < n {
        return None;
    }
    (0..=s.len() - n).rev().find(|&i| match_at(s, needle, i))
}
