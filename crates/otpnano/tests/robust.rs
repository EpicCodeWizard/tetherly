use otpnano::{best, extract, html_to_text, Message};
use std::time::{Duration, Instant};

fn code(title: &str, text: &str) -> Option<String> {
    extract(&Message::new(title, text)).map(|o| o.code)
}

#[test]
fn everyday_messages() {
    assert_eq!(code("Acme", "Your verification code is 482913. It expires in 10 minutes.").as_deref(), Some("482913"));
    assert_eq!(code("", "Your login code is 482-913. Do not share it with anyone.").as_deref(), Some("482913"));
    assert_eq!(code("", "G-482913 is your Google verification code.").as_deref(), Some("482913"));
    assert_eq!(code("Sign in", "Use this code to sign in:\n\nXK4F-9QPL\n\nIt expires in 10 minutes.").as_deref(), Some("XK4F-9QPL"));
    assert_eq!(code("Order shipped", "Your order 482913 has shipped and arrives Tuesday."), None);
    assert_eq!(code("Mum", "Dinner at 7? Bring the cake"), None);
    assert_eq!(code("", ""), None);
}

#[test]
fn html_is_read_like_a_person_would() {
    let h = "<head><style>.a{color:#123456}</style></head><div style='display:none'>Your code is 111111</div>\
             <p>Your sign-in code is</p><table><tr><td>4</td><td>8</td><td>2</td><td>9</td><td>1</td><td>3</td></tr></table>\
             <p>It expires in 10 minutes.</p>";
    let r = extract(&Message { title: "Your sign-in code", text: "", html: h });
    assert_eq!(r.map(|o| o.code).as_deref(), Some("482913"));
    assert!(!html_to_text(h).contains("111111"));
}

/// Shapes that made other extractors take seconds or minutes.
#[test]
fn hostile_input_stays_fast() {
    let n = 500_000;
    let bad = [
        "<a".repeat(n / 2),
        "<".repeat(n),
        "<!--".repeat(n / 4),
        "&".repeat(n),
        "&#".repeat(n / 2),
        "<div hidden>".repeat(n / 12),
        "<p style='".repeat(n / 10),
        "1".repeat(n),
        "1 ".repeat(n / 2),
        "1-".repeat(n / 2),
        "12-34 ".repeat(n / 6),
        "code 482913 ".repeat(n / 12),
        "a.b@c.com ".repeat(n / 10),
        "AB12-".repeat(n / 5),
        format!("your code\n{}", " ".repeat(n)),
        "\u{200b}".repeat(n / 3),
        "code is ".repeat(n / 8),
    ];
    for b in &bad {
        for m in [Message::new("code", b), Message { title: b, text: "", html: b }] {
            let t = Instant::now();
            let _ = best(&m);
            let limit = Duration::from_millis(if cfg!(debug_assertions) { 20_000 } else { 400 });
            assert!(t.elapsed() < limit, "{:?} took {:?}", &b[..12.min(b.len())], t.elapsed());
        }
    }
}

#[test]
fn random_text_never_panics() {
    let parts: Vec<&str> = "code|482913|-|–|—| |\n|<td>|</td>|<|>|&|&#52;|&#x1F600;|é|日本|🙂|4️⃣|１２３|٤٨٢|@|#|https://a.co/1?x=2|.|:|$|G-1234|XK4F-9QPL|İ|ß|is|\u{ad}|\u{200b}|\r|\t|'|\"|=|style=\"display:none\"|<img alt=\"5\"|/>|12:30|a-b-c|ﬁ|𝟏𝟐|%"
        .split('|')
        .collect();
    let mut s = 0x2545_F491_4F6C_DD1Du64;
    for _ in 0..if cfg!(debug_assertions) { 100 } else { 2000 } {
        let mut t = String::new();
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        let mut r = s;
        for _ in 0..(s % 50) {
            r = r.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            t.push_str(parts[(r >> 33) as usize % parts.len()]);
        }
        if let Some(o) = best(&Message { title: &t, text: &t, html: &t }) {
            assert!((0.0..=1.0001).contains(&o.confidence) && !o.code.is_empty());
        }
    }
}

#[test]
fn c_interface() {
    use std::ffi::{c_char, CString};
    let text = CString::new("Your verification code is 482913. It expires in 10 minutes.").unwrap();
    let (mut out, mut conf) = ([1 as c_char; 64], 0f32);
    let null = std::ptr::null();
    unsafe {
        let n = otpnano::otpnano_extract(null, text.as_ptr(), null, out.as_mut_ptr(), 64, &mut conf);
        assert_eq!(n, 6);
        assert_eq!(std::ffi::CStr::from_ptr(out.as_ptr()).to_str(), Ok("482913"));
        assert!(conf > 0.5);
        assert_eq!(otpnano::otpnano_extract(null, text.as_ptr(), null, out.as_mut_ptr(), 3, std::ptr::null_mut()), -1);
        assert_eq!(otpnano::otpnano_extract(null, null, null, out.as_mut_ptr(), 64, std::ptr::null_mut()), 0);
        assert_eq!(otpnano::otpnano_extract(null, text.as_ptr(), null, std::ptr::null_mut(), 0, std::ptr::null_mut()), -1);
    }
}

#[test]
fn zero_font_wrappers_do_not_hide_their_children() {
    let h = "<td style='font-size:0px'>hidden <div style='font-size:15px'>Your code is <b>482913</b></div> gone</td><p>after</p>";
    let t = html_to_text(h);
    assert!(t.contains("482913") && t.contains("after") && !t.contains("hidden") && !t.contains("gone"), "{t}");
}
