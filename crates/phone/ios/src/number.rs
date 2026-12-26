//! Dial-number cleanup and DTMF detection.

/// Keeps one leading `+`, then only digits, `*`, `#` and `,` (pause).
pub fn normalize(input: &str) -> String {
    let trimmed = input.trim();
    let mut out = String::new();
    let mut chars = trimmed.chars().peekable();
    let mut seen_plus = false;
    while let Some(&c) = chars.peek() {
        if c == '+' && !seen_plus && out.is_empty() {
            out.push('+');
            seen_plus = true;
            chars.next();
        } else if c == '(' || c == ')' || c == '-' || c == ' ' || c == '.' {
            chars.next();
        } else {
            break;
        }
    }
    for c in chars {
        match c {
            '0'..='9' | '*' | '#' | ',' => out.push(c),
            _ => {}
        }
    }
    out
}

/// Only digits, `*`, `#`, `A`-`D` and `,`.
pub fn is_dtmf_only(s: &str) -> bool {
    let t = s.trim();
    !t.is_empty()
        && t.chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '*' | '#' | ',' | 'A'..='D' | 'a'..='d'))
}

/// Uppercased.
pub fn dtmf_digits(s: &str) -> Vec<char> {
    s.trim()
        .chars()
        .filter(|c| c.is_ascii_digit() || matches!(c, '*' | '#' | ',' | 'A'..='D' | 'a'..='d'))
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_formatting() {
        assert_eq!(normalize("+1 (555) 123-4567"), "+15551234567");
        assert_eq!(normalize("555.123.4567"), "5551234567");
        assert_eq!(normalize("1-800-GOT-JUNK"), "1800");
    }

    #[test]
    fn keeps_special_dial_chars() {
        assert_eq!(normalize("*67,5551234"), "*67,5551234");
        assert_eq!(normalize("#31#"), "#31#");
    }

    #[test]
    fn only_one_leading_plus() {
        assert_eq!(normalize("++15551234"), "+15551234");
        assert_eq!(normalize("+ 1 555"), "+1555");
    }

    #[test]
    fn dtmf_detection() {
        assert!(is_dtmf_only("1234#"));
        assert!(is_dtmf_only("*"));
        assert!(is_dtmf_only("ABCD"));
        assert!(!is_dtmf_only("dial 123"));
        assert!(!is_dtmf_only(""));
        assert!(!is_dtmf_only("+15551234"));
    }

    #[test]
    fn dtmf_extraction_uppercases() {
        assert_eq!(dtmf_digits("12a#"), vec!['1', '2', 'A', '#']);
    }
}
