//! HTML to visible text, and Unicode cleanup.

const MAX_HTML: usize = 400_000;
pub const MAX_CHARS: usize = 20_000;

const BLOCK: &[&str] = &[
    "p", "div", "br", "tr", "li", "ul", "ol", "h1", "h2", "h3", "h4", "h5", "h6", "table", "blockquote", "section",
    "article", "header", "footer", "pre", "hr", "center", "form",
];
const VOID: &[&str] = &["br", "hr", "img", "input", "meta", "link", "wbr", "area", "base", "col", "source"];
const SKIP: &[&str] = &["style", "script", "head", "title", "noscript", "template", "svg"];

fn find(h: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    if from >= h.len() {
        return None;
    }
    h[from..].windows(needle.len()).position(|w| w == needle).map(|p| p + from)
}

fn attr<'a>(tag: &'a str, lower: &str, name: &str) -> &'a str {
    let mut from = 0;
    while let Some(p) = lower[from..].find(name) {
        let at = from + p;
        from = at + name.len();
        if at == 0 || !lower.as_bytes()[at - 1].is_ascii_whitespace() {
            continue;
        }
        let rest = tag[from..].trim_start();
        let Some(v) = rest.strip_prefix('=') else { continue };
        let v = v.trim_start();
        return match v.as_bytes().first() {
            Some(&q @ (b'"' | b'\'')) => v[1..].split(q as char).next().unwrap_or(""),
            _ => v.split(|c: char| c.is_whitespace() || c == '>').next().unwrap_or(""),
        };
    }
    ""
}

fn is_zero(v: &str) -> bool {
    let n: String = v.trim().chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    n.parse::<f32>().is_ok_and(|x| x == 0.0)
}

/// Whether the style sets a font size, and if so whether it is zero. Children can set it back.
fn zero_font(style: &str) -> Option<bool> {
    let low = style.to_ascii_lowercase();
    let size = low.split(';').filter_map(|d| d.split_once(':')).filter(|(k, _)| k.trim() == "font-size").last()?.1;
    Some(is_zero(size))
}

fn style_hides(style: &str) -> bool {
    style.to_ascii_lowercase().split(';').any(|d| {
        let Some((k, v)) = d.split_once(':') else { return false };
        let v = v.trim();
        match k.trim() {
            "display" => v.starts_with("none"),
            "visibility" => v.starts_with("hidden"),
            "opacity" | "max-height" => is_zero(v),
            _ => false,
        }
    })
}

fn has_hidden_attr(lower: &str) -> bool {
    lower.match_indices("hidden").any(|(i, _)| {
        let b = lower.as_bytes();
        i > 0 && b[i - 1].is_ascii_whitespace() && matches!(b.get(i + 6), None | Some(b' ' | b'=' | b'>' | b'/'))
    })
}

fn entity(e: &str) -> Option<&'static str> {
    Some(match e {
        "nbsp" | "ensp" | "emsp" | "thinsp" => " ",
        "amp" => "&",
        "lt" => "<",
        "gt" => ">",
        "quot" => "\"",
        "apos" | "rsquo" | "lsquo" => "'",
        "rdquo" | "ldquo" => "\"",
        "ndash" | "minus" => "-",
        "mdash" => "\u{2014}",
        "middot" => "\u{b7}",
        "bull" => "\u{2022}",
        "copy" => "\u{a9}",
        "reg" => "\u{ae}",
        "hellip" => "...",
        "zwnj" | "zwj" | "shy" => "",
        _ => return None,
    })
}

fn push_decoded(out: &mut String, s: &str) {
    let mut rest = s;
    while let Some(p) = rest.find('&') {
        out.push_str(&rest[..p]);
        rest = &rest[p..];
        let semi = rest.bytes().take(12).position(|b| b == b';');
        let done = semi.and_then(|e| {
            let name = &rest[1..e];
            if let Some(num) = name.strip_prefix('#') {
                let n = match num.strip_prefix(['x', 'X']) {
                    Some(h) => u32::from_str_radix(h, 16).ok(),
                    None => num.parse().ok(),
                }?;
                if let Some(c) = char::from_u32(n) {
                    out.push(c);
                }
            } else {
                out.push_str(entity(&name.to_ascii_lowercase())?);
            }
            Some(e + 1)
        });
        match done {
            Some(n) => rest = &rest[n..],
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
}

fn push_collapsed(out: &mut String, s: &str) {
    let mut t = String::with_capacity(s.len());
    let mut space = false;
    for c in s.chars() {
        if c.is_ascii_whitespace() {
            space = true;
        } else {
            if space {
                t.push(' ');
                space = false;
            }
            t.push(c);
        }
    }
    if space {
        t.push(' ');
    }
    push_decoded(out, &t);
}

/// Markup that arrived in a plain-text field.
pub fn is_html(s: &str) -> bool {
    let s = s.trim_start();
    s.starts_with('<') && s.len() > 6 && (s[1..].starts_with(['!', 'h', 'H', 'd', 'D', 't', 'T', 'b', 'B', 'p', 'P'])) && s.contains("</")
}

/// Text a reader would see: skips styles, comments and hidden elements, keeps image alt text and input values.
pub fn html_to_text(html: &str) -> String {
    let mut end = html.len().min(MAX_HTML);
    while !html.is_char_boundary(end) {
        end -= 1;
    }
    let h = &html[..end];
    let b = h.as_bytes();
    let mut out = String::new();
    let mut stack: Vec<String> = Vec::new(); // open tags inside a skipped element
    let mut fonts: Vec<(String, bool)> = Vec::new(); // open tags since the first zero font size
    let mut i = 0;
    while i < b.len() && out.len() < MAX_CHARS * 4 {
        let lt = find(b, i, b"<").unwrap_or(b.len());
        if stack.is_empty() && lt > i && !fonts.last().is_some_and(|f| f.1) {
            push_collapsed(&mut out, &h[i..lt]);
        }
        if lt >= b.len() {
            break;
        }
        if b[lt..].starts_with(b"<!--") {
            match find(b, lt + 4, b"-->") {
                Some(e) => i = e + 3,
                None => break,
            }
            continue;
        }
        let opens = b.get(lt + 1).is_some_and(|c| c.is_ascii_alphabetic() || matches!(c, b'/' | b'!' | b'?'));
        if !opens {
            if stack.is_empty() {
                out.push('<');
            }
            i = lt + 1;
            continue;
        }
        let Some(gt) = find(b, lt, b">") else { break };
        let tag = &h[lt..=gt];
        i = gt + 1;
        let close = b[lt + 1] == b'/';
        let ns = 1 + close as usize;
        let name: String =
            tag[ns..].chars().take_while(|c| c.is_ascii_alphanumeric() || *c == ':').collect::<String>().to_ascii_lowercase();
        if name.is_empty() {
            continue;
        }
        let n = name.as_str();
        let leaf = VOID.contains(&n) || tag.ends_with("/>");
        if !stack.is_empty() {
            if close {
                if let Some(k) = stack.iter().rposition(|t| t == n) {
                    stack.truncate(k);
                }
            } else if !leaf && stack.len() < 256 {
                stack.push(name);
            }
            continue;
        }
        let lower = tag.to_ascii_lowercase();
        if close && !fonts.is_empty() {
            if let Some(k) = fonts.iter().rposition(|f| f.0 == n) {
                fonts.truncate(k);
            }
        }
        if !close && !leaf {
            let hidden = SKIP.contains(&n) || has_hidden_attr(&lower) || style_hides(attr(tag, &lower, "style"));
            if hidden {
                stack.push(name);
                continue;
            }
            let size = zero_font(attr(tag, &lower, "style"));
            if (size == Some(true) || !fonts.is_empty()) && fonts.len() < 256 {
                let zero = size.unwrap_or_else(|| fonts.last().is_some_and(|f| f.1));
                fonts.push((name.clone(), zero));
            }
        }
        if BLOCK.contains(&n) {
            out.push('\n');
        } else if matches!(n, "td" | "th" | "button") {
            out.push(' ');
        } else if n == "img" {
            out.push(' ');
            push_decoded(&mut out, attr(tag, &lower, "alt"));
            out.push(' ');
        } else if n == "input" && !attr(tag, &lower, "type").eq_ignore_ascii_case("hidden") {
            out.push(' ');
            push_decoded(&mut out, attr(tag, &lower, "value"));
            out.push(' ');
        }
    }
    out
}

/// Styled Unicode letters and digits (fullwidth, mathematical, circled, other scripts' digits) to ASCII.
fn fold(c: char) -> char {
    let n = c as u32;
    let at = |base: char, off: u32| char::from_u32(base as u32 + off).unwrap_or(c);
    match n {
        0..=0x7e => c,
        0xff01..=0xff5e => at('!', n - 0xff01),
        0x1d7ce..=0x1d7ff => at('0', (n - 0x1d7ce) % 10),
        0x1d400..=0x1d6a3 => {
            let k = (n - 0x1d400) % 52;
            if k < 26 { at('A', k) } else { at('a', k - 26) }
        }
        0x660..=0x669 => at('0', n - 0x660),
        0x6f0..=0x6f9 => at('0', n - 0x6f0),
        0x966..=0x96f => at('0', n - 0x966),
        0x9e6..=0x9ef => at('0', n - 0x9e6),
        0xe50..=0xe59 => at('0', n - 0xe50),
        0x2460..=0x2468 => at('1', n - 0x2460),
        0x24ea => '0',
        0x2080..=0x2089 => at('0', n - 0x2080),
        0x2070 | 0x2074..=0x2079 => at('0', n - 0x2070),
        0xb9 => '1',
        0xb2 | 0xb3 => at('2', n - 0xb2),
        0x24b6..=0x24cf => at('A', n - 0x24b6),
        0x1f130..=0x1f149 => at('A', n - 0x1f130),
        0x2010..=0x2013 | 0x2212 | 0xfe63 | 0x2043 => '-',
        0x2018 | 0x2019 => '\'',
        0x201c | 0x201d => '"',
        _ if c != '\n' && c.is_whitespace() => ' ',
        _ => c,
    }
}

fn invisible(c: char) -> bool {
    matches!(c as u32, 0x200b..=0x200f | 0x2060..=0x2064 | 0x202a..=0x202e | 0x2066..=0x2069 | 0xfeff | 0xad | 0xfe00..=0xfe0f | 0x20e3 | 0x34f)
}

pub fn clean(s: &str) -> Vec<char> {
    let src: Vec<char> = s.chars().filter(|c| !invisible(*c)).take(MAX_CHARS).map(fold).collect();
    let mut out: Vec<char> = Vec::with_capacity(src.len());
    for (i, &c) in src.iter().enumerate() {
        match c {
            '\u{2014}' | '\u{2015}' => {
                // between digits it joins a code, elsewhere it is punctuation
                let digit = |x: Option<&char>| x.is_some_and(|c| c.is_ascii_digit());
                if i > 0 && digit(src.get(i - 1)) && digit(src.get(i + 1)) {
                    out.push('-');
                } else {
                    if out.last().is_some_and(|c| *c != ' ' && *c != '\n') {
                        out.push(' ');
                    }
                    out.extend(['-', ' ']);
                }
            }
            '\n' | '\r' => {
                while out.last() == Some(&' ') {
                    out.pop();
                }
                // a code wrapped at its dash: 7741-⏎3098
                let wrapped = out.len() > 1 && out.ends_with(&['-']) && out[out.len() - 2].is_ascii_alphanumeric();
                if wrapped && src.get(i + 1).is_some_and(|c| c.is_ascii_digit() || c.is_ascii_uppercase()) {
                    continue;
                }
                if out.last().is_some_and(|c| *c != '\n') {
                    out.push('\n');
                }
            }
            c if c.is_whitespace() => {
                if out.last().is_some_and(|c| *c != ' ' && *c != '\n') {
                    out.push(' ');
                }
            }
            c => out.push(c),
        }
    }
    while out.last().is_some_and(|c| c.is_whitespace()) {
        out.pop();
    }
    out
}
