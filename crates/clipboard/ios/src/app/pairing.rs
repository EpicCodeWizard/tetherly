//! Pairing URL and terminal QR.

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairingUrl {
    pub name: String,
    pub host: String,
    pub port: u16,
    pub token: String,
}

const UNRESERVED: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');
pub const PAIR_PREFIX: &str = "tetherly://pair?";

impl PairingUrl {
    pub fn encode(v: &str) -> String {
        percent_encoding::utf8_percent_encode(v, UNRESERVED).to_string()
    }

    pub fn to_url(&self) -> String {
        format!(
            "{PAIR_PREFIX}v=2&name={}&host={}&port={}&token={}",
            Self::encode(&self.name),
            Self::encode(&self.host),
            self.port,
            Self::encode(&self.token)
        )
    }

    pub fn parse(text: &str) -> Option<Self> {
        let t = text.trim();
        if t.len() < PAIR_PREFIX.len() || !t[..PAIR_PREFIX.len()].eq_ignore_ascii_case(PAIR_PREFIX) {
            return None;
        }
        let mut f = std::collections::HashMap::new();
        for part in t[PAIR_PREFIX.len()..].split('&').filter(|p| !p.is_empty()) {
            let eq = part.find('=')?;
            if eq == 0 {
                return None;
            }
            let raw = &part[eq + 1..];
            let b = raw.as_bytes();
            let mut i = 0;
            while i < b.len() {
                if b[i] == b'%' && !(i + 2 < b.len() && b[i + 1].is_ascii_hexdigit() && b[i + 2].is_ascii_hexdigit()) {
                    return None;
                }
                i += 1;
            }
            let v = percent_encoding::percent_decode_str(raw).decode_utf8().ok()?.into_owned();
            f.entry(part[..eq].to_string()).or_insert(v);
        }
        if f.get("v").map(String::as_str) != Some("2") {
            return None;
        }
        let name = f.get("name").filter(|s| !s.is_empty())?.clone();
        let host = f.get("host").filter(|s| !s.is_empty())?.clone();
        let port: u16 = f.get("port")?.parse().ok().filter(|p| *p >= 1)?;
        let token = f.get("token").filter(|s| !s.is_empty())?.clone();
        Some(Self { name, host, port, token })
    }
}

/// As the tray's encoder made them: byte mode, level M, smallest version, lowest-penalty mask (first on a tie).
pub fn qr_modules(text: &str) -> Option<(usize, Vec<bool>)> {
    use qrcode::bits::Bits;
    use qrcode::canvas::{Canvas, MaskPattern};
    use qrcode::{EcLevel, Version};
    let bits = (1..=40).find_map(|v| {
        let mut bits = Bits::new(Version::Normal(v));
        bits.push_byte_data(text.as_bytes()).ok()?;
        bits.push_terminator(EcLevel::M).ok()?;
        Some(bits)
    })?;
    let version = bits.version();
    let (data, ec) = qrcode::ec::construct_codewords(&bits.into_bytes(), version, EcLevel::M).ok()?;
    let masks = [
        MaskPattern::Checkerboard,
        MaskPattern::HorizontalLines,
        MaskPattern::VerticalLines,
        MaskPattern::DiagonalLines,
        MaskPattern::LargeCheckerboard,
        MaskPattern::Fields,
        MaskPattern::Diamonds,
        MaskPattern::Meadow,
    ];
    let w = version.width() as usize;
    let mut best: Option<(i32, Vec<bool>)> = None;
    for m in masks {
        let mut c = Canvas::new(version, EcLevel::M);
        c.draw_all_functional_patterns();
        c.draw_data(&data, &ec);
        c.apply_mask(m);
        let cells: Vec<bool> = c.into_colors().into_iter().map(|x| x == qrcode::Color::Dark).collect();
        let score = qr_penalty(w, &cells);
        if best.as_ref().is_none_or(|b| score < b.0) {
            best = Some((score, cells));
        }
    }
    best.map(|b| (w, b.1))
}

fn qr_penalty(n: usize, m: &[bool]) -> i32 {
    let at = |r: usize, c: usize| m[r * n + c];
    let runs = |get: &dyn Fn(usize) -> bool| {
        let (mut score, mut run) = (0, 1);
        for i in 1..=n {
            if i < n && get(i) == get(i - 1) {
                run += 1;
                continue;
            }
            if run >= 5 {
                score += 3 + (run - 5);
            }
            run = 1;
        }
        score
    };
    let mut score = 0;
    for r in 0..n {
        score += runs(&|i| at(r, i));
    }
    for c in 0..n {
        score += runs(&|i| at(i, c));
    }
    for r in 0..n - 1 {
        for c in 0..n - 1 {
            let v = at(r, c);
            if at(r, c + 1) == v && at(r + 1, c) == v && at(r + 1, c + 1) == v {
                score += 3;
            }
        }
    }
    const A: [bool; 11] = [true, false, true, true, true, false, true, false, false, false, false];
    const B: [bool; 11] = [false, false, false, false, true, false, true, true, true, false, true];
    for r in 0..n {
        for c in 0..=n.saturating_sub(11) {
            if n >= 11 && (0..11).all(|i| at(r, c + i) == A[i]) {
                score += 40;
            }
            if n >= 11 && (0..11).all(|i| at(r, c + i) == B[i]) {
                score += 40;
            }
        }
    }
    for c in 0..n {
        for r in 0..=n.saturating_sub(11) {
            if n >= 11 && (0..11).all(|i| at(r + i, c) == A[i]) {
                score += 40;
            }
            if n >= 11 && (0..11).all(|i| at(r + i, c) == B[i]) {
                score += 40;
            }
        }
    }
    let total = (n * n) as i32;
    let dark = m.iter().filter(|&&b| b).count() as i32;
    score + 10 * ((dark * 20 - total * 10).abs() / total)
}

pub fn qr_text(text: &str) -> Option<Vec<String>> {
    let (w, m) = qr_modules(text)?;
    Some((0..w).map(|y| (0..w).map(|x| if m[y * w + x] { '#' } else { '.' }).collect()).collect())
}

pub fn qr_terminal(text: &str) -> Option<String> {
    let (w, m) = qr_modules(text)?;
    let dark = |x: i32, y: i32| x >= 0 && y >= 0 && (x as usize) < w && (y as usize) < w && m[y as usize * w + x as usize];
    // light on dark terminals: print light modules as blocks so the code scans
    let quiet = 2i32;
    let mut s = String::new();
    let mut y = -quiet;
    while y < w as i32 + quiet {
        for x in -quiet..w as i32 + quiet {
            let (top, bottom) = (!dark(x, y), !dark(x, y + 1));
            s.push(match (top, bottom) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            });
        }
        s.push('\n');
        y += 2;
    }
    Some(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_url_round_trip() {
        let p = PairingUrl { name: "Desk é PC".into(), host: "192.168.1.5".into(), port: 47433, token: "abc-_~".into() };
        let u = p.to_url();
        assert_eq!(u, "tetherly://pair?v=2&name=Desk%20%C3%A9%20PC&host=192.168.1.5&port=47433&token=abc-_~");
        assert_eq!(PairingUrl::parse(&u), Some(p));
        assert!(PairingUrl::parse("tetherly://pair?v=1&name=a&host=b&port=1&token=t").is_none());
        assert!(PairingUrl::parse("tetherly://pair?v=2&name=%ZZ&host=b&port=1&token=t").is_none());
        assert!(qr_terminal(&u).unwrap().contains('█'));
    }

    // matrices this encoder produced (the same encoder a real scanner accepted), pinned so a change shows
    #[test]
    fn qr_matches_pinned_matrices() {
        let short: [&str; 21] = [
            "#######..###..#######",
            "#.....#.###...#.....#",
            "#.###.#.....#.#.###.#",
            "#.###.#..##.#.#.###.#",
            "#.###.#.#.###.#.###.#",
            "#.....#....#..#.....#",
            "#######.#.#.#.#######",
            ".....................",
            "#.#.#.#..#..#...#..#.",
            ".###.#...#.#.##.#..##",
            "##.#.##.##.#.########",
            "#.#.##.#.#####.#...#.",
            "#.#.#.###..#..##.#.##",
            "........###...###...#",
            "#######...#.#..##.###",
            "#.....#.......###..#.",
            "#.###.#.#.#.#.#.#....",
            "#.###.#..###.#..####.",
            "#.###.#.#..#.####.#.#",
            "#.....#...####.....#.",
            "#######.####.####..##",
        ];
        let long_url: [&str; 41] = [
            "#######.##.###.#.##.#######..####.#######",
            "#.....#.##.#.####.#....#.#...##...#.....#",
            "#.###.#....#.....#.#....#..##..##.#.###.#",
            "#.###.#.#.##..##...###..#.#.......#.###.#",
            "#.###.#...#...###..####.####.#.#..#.###.#",
            "#.....#..#..###....#....###.#.##..#.....#",
            "#######.#.#.#.#.#.#.#.#.#.#.#.#.#.#######",
            "........#.#...#..#.##.###.##.###.........",
            "#.##.###...####..###.##...#.###...#..#.##",
            "#.####..#.#..##.#.###..#....#..######.##.",
            "#...####..#.#.##....######....#...#...##.",
            ".###.#.###..#####.###.####..#.#.#.#.....#",
            ".#.#####.#.#.#..###.#..#########.....##..",
            "...#...#...##...###.#.###....##........##",
            "..##.##.####.#.##..##..#.#...####.##....#",
            "..#..#....#.#........###...#..##..#.#..##",
            "#.##.##.#..##..#.##..#..###...###...#..#.",
            "..#.....#######.#....#.#.###.#..##.#...#.",
            "#.##..##..#...#.#.#...#....##....##.###..",
            "#.###....#.#..#.###.##.......##..#.#..#..",
            "#...#.#...##.##.#...#....#.#..##.##...##.",
            ".#.....#.#.##.###..#...#..#..####.####.##",
            "#.#..##.###...#####..####...##......####.",
            ".##.##.#.##.#...#.##...#.##....#...#...#.",
            "...##.##..#..###.#..#.####..##.#.......##",
            "#.##.......##..#####.##.#.###..##.#..##..",
            ".#..#.##.##.....#.###...###..####..#.#.##",
            "###.#...##.#.##...#.#####..##..##....#..#",
            ".#..###.##...##.#...##.###.#..####.###...",
            ".####..#...#.#..#.###....#....###.##..##.",
            "#.##.##...###.##.###..#......#...##.####.",
            "..#.##.#....###.##.#...#...######.##.###.",
            ".##...#.##.###....#.###.#..####.#####.###",
            "........##..#..#####.######.###.#...#.###",
            "#######.##...#.#..#....#.#....###.#.#.##.",
            "#.....#.##.#.###.#..#..#....#...#...##...",
            "#.###.#...#.#####...##..#.#.#.#.########.",
            "#.###.#.#....#..##.##.#.####.#.#....####.",
            "#.###.#.####..#..#.#....#.#.#..#...#.####",
            "#.....#..##..#..###..#.#....#...##..##.#.",
            "#######.#..####.#.#.###..#....###.#...##.",
        ];
        assert_eq!(qr_text("tetherly").unwrap(), short);
        assert_eq!(qr_text("https://example.com/tetherly/pairing?v=2&token=0123456789abcdefghij0123456789ABCDEFGHIJKLMN").unwrap(), long_url);
    }
}
