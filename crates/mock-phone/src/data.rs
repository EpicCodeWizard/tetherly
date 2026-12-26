//! Made-up data: people, numbers in the 555-01xx fiction range, example.com addresses, and
//! pictures drawn on the fly. Nothing comes from a real phone.

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

pub const GIVEN: &[&str] = &[
    "Ada", "Aiden", "Alma", "Amir", "Ana", "Arlo", "Asha", "Ben", "Bianca", "Bodhi", "Cara", "Cyrus", "Dana", "Dev", "Eli", "Elsa",
    "Emeka", "Esme", "Felix", "Freya", "Gus", "Hana", "Hugo", "Ines", "Iris", "Ivan", "Jade", "Jonah", "Kai", "Kira", "Leo", "Lena",
    "Luca", "Mae", "Malik", "Maya", "Milo", "Nadia", "Nico", "Noor", "Omar", "Opal", "Otto", "Priya", "Quinn", "Rafa", "Rosa", "Ravi",
    "Sana", "Saul", "Sofia", "Tariq", "Tess", "Theo", "Uma", "Vera", "Wes", "Xena", "Yara", "Yusuf", "Zane", "Zoe",
];

pub const FAMILY: &[&str] = &[
    "Abbot", "Alvarez", "Banerjee", "Becker", "Calloway", "Castillo", "Dawson", "Delacroix", "Eriksen", "Farrow", "Fitzgerald", "Garcia",
    "Halvorsen", "Hayes", "Ibarra", "Jensen", "Kapoor", "Kowalski", "Lindqvist", "Lopez", "Marchetti", "Moreau", "Nakamura", "Novak",
    "Okafor", "Olsen", "Petrov", "Quintero", "Rahman", "Reyes", "Sato", "Schmidt", "Takahashi", "Thorne", "Ueda", "Valdez", "Whitlock",
    "Xu", "Yilmaz", "Zielinski",
];

pub const ORGS: &[&str] = &["Northwind Traders", "Contoso Ltd", "Fabrikam", "Tailspin Toys", "Litware", "Adventure Works", "Wide World Importers", "Proseware"];
pub const CITIES: &[(&str, &str)] = &[("Springfield", "IL"), ("Riverton", "WY"), ("Fairview", "OR"), ("Georgetown", "TX"), ("Salem", "MA"), ("Madison", "WI")];

pub fn rng(seed: u64, salt: u64) -> StdRng {
    StdRng::seed_from_u64(seed ^ salt.wrapping_mul(0x9E37_79B9_7F4A_7C15))
}

/// A stable 64-bit hash of a string (FNV-1a).
pub fn hash(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

/// `+1 555-01xx-xxxx`: numbers reserved for fiction.
pub fn phone_number(r: &mut StdRng) -> String {
    format!("+1 (555) 01{:02}-{:04}", r.gen_range(0..100), r.gen_range(0..10000))
}

pub fn contact(seed: u64, n: usize) -> contacts_ios::Record {
    use contacts_ios::{Labeled, PostalAddress, Record};
    let mut r = rng(seed, n as u64 + 1);
    let org_card = n % 37 == 5;
    let g = GIVEN[r.gen_range(0..GIVEN.len())];
    let f = FAMILY[r.gen_range(0..FAMILY.len())];
    let mut rec = Record { i: format!("MOCK-C{n:06}:ABPerson"), ..Default::default() };
    if org_card {
        rec.k = true;
        rec.o = ORGS[n % ORGS.len()].to_string();
        rec.t = vec![Labeled("Work".into(), phone_number(&mut r))];
    } else {
        rec.g = g.into();
        rec.f = f.into();
        rec.t = vec![Labeled("Mobile".into(), phone_number(&mut r))];
        if r.gen_bool(0.3) {
            rec.t.push(Labeled("Home".into(), phone_number(&mut r)));
        }
        if r.gen_bool(0.6) {
            rec.e = vec![Labeled("Home".into(), format!("{}.{}@example.com", g.to_lowercase(), f.to_lowercase()))];
        }
        if r.gen_bool(0.25) {
            rec.o = ORGS[r.gen_range(0..ORGS.len())].into();
            rec.j = ["Engineer", "Designer", "Manager", "Nurse", "Teacher", "Chef"][r.gen_range(0..6)].into();
        }
        if r.gen_bool(0.15) {
            rec.n = g.chars().take(3).collect();
        }
        if r.gen_bool(0.2) {
            rec.b = format!("{}-{:02}-{:02}", 1960 + r.gen_range(0..45), r.gen_range(1..13), r.gen_range(1..29));
        }
        if r.gen_bool(0.2) {
            let (city, st) = CITIES[r.gen_range(0..CITIES.len())];
            rec.a = vec![PostalAddress {
                label: "Home".into(),
                street: format!("{} Example St", r.gen_range(1..999)),
                city: city.into(),
                state: st.into(),
                postal_code: format!("{:05}", r.gen_range(10000..99999)),
                country: "United States".into(),
            }];
        }
    }
    rec
}

fn color(h: u64, shift: u32) -> [f32; 3] {
    let x = (h >> shift) as u32;
    [(x & 0xff) as f32, ((x >> 8) & 0xff) as f32, ((x >> 16) & 0xff) as f32]
}

/// A `w`x`h` JPEG: a diagonal gradient between two colors picked from `key`, with a few soft
/// bands, so every picture is different and compresses like a photo would (not a flat block).
pub fn jpeg(key: &str, w: u32, h: u32, quality: u8) -> Vec<u8> {
    let hv = hash(key);
    let (a, b) = (color(hv, 0), color(hv, 24));
    let bands = 2.0 + (hv >> 48 & 7) as f32;
    let (w, h) = (w.clamp(1, 8192), h.clamp(1, 8192));
    let mut px = Vec::with_capacity((w * h * 3) as usize);
    for y in 0..h {
        for x in 0..w {
            let t = (x as f32 / w as f32 + y as f32 / h as f32) * 0.5;
            let wave = 0.5 + 0.5 * (t * bands * std::f32::consts::TAU).sin();
            let k = (t * 0.7 + wave * 0.3).clamp(0.0, 1.0);
            // a little grain
            let n = (((x.wrapping_mul(2_654_435_761) ^ y.wrapping_mul(40503)) >> 13) & 15) as f32 - 7.5;
            for c in 0..3 {
                px.push((a[c] * (1.0 - k) + b[c] * k + n).clamp(0.0, 255.0) as u8);
            }
        }
    }
    let mut out = Vec::new();
    let enc = jpeg_encoder::Encoder::new(&mut out, quality);
    let _ = enc.encode(&px, w as u16, h as u16, jpeg_encoder::ColorType::Rgb);
    out
}

/// Deterministic filler bytes (a made-up video file, a big file).
pub fn filler(seed: u64, len: usize) -> Vec<u8> {
    let mut r = rng(seed, len as u64);
    let mut v = vec![0u8; len];
    r.fill(&mut v[..]);
    v
}

#[cfg(test)]
mod tests {
    #[test]
    fn made_up_and_stable() {
        let a = super::contact(7, 42);
        assert_eq!(a, super::contact(7, 42));
        for n in 0..200 {
            let c = super::contact(7, n);
            assert!(c.t.iter().all(|l| l.1.contains("(555) 01")), "{:?}", c.t);
            assert!(c.e.iter().all(|l| l.1.ends_with("@example.com")));
        }
        let j = super::jpeg("x", 64, 48, 80);
        assert!(j.starts_with(&[0xFF, 0xD8]) && j.ends_with(&[0xFF, 0xD9]));
        assert_ne!(super::jpeg("x", 32, 32, 80), super::jpeg("y", 32, 32, 80));
    }
}
