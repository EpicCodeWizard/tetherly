//! Feature bits, the two TXT records and GET /info, which share most fields.

use plist::{Dictionary, Value};

use super::plistv::{self, uint};

/// UxPlay's no-pairing default: video, screen (bit 7), audio, FairPlay (bits 12, 14), RAOP
/// (bit 30) and the unnamed bits iOS expects. Bit 27 (legacy pairing) off, so iOS skips
/// pair-setup and pair-verify.
pub const FEATURES_LOW: u64 = 0x527F_FEE6;
pub const FEATURE_LEGACY_PAIRING: u64 = 1 << 27;
/// SupportsScreenMultiCodec: lets the sender pick HEVC.
pub const FEATURE_SCREEN_MULTI_CODEC: u64 = 1 << 42;
/// Bit 9, SupportsAirPlayAudio. Without it /info must not offer audio formats either.
pub const FEATURE_AUDIO: u64 = 1 << 9;
pub const DEFAULT_MODEL: &str = "AppleTV3,2";
pub const DEFAULT_SOURCE_VERSION: &str = "220.68";
/// Models and source versions known to work with current iOS (the model only picks the icon).
pub const KNOWN_MODELS: &[(&str, &str)] = &[("AppleTV3,2", "220.68"), ("AppleTV6,2", "380.20.1"), ("AppleTV14,1", "800.74.5")];
/// The icon on the phone: iOS picks the glyph from the `_airplay._tcp` TXT key `at` (device
/// type, checked before the model), else from the model prefix (AppleTV, AudioAccessory).
/// Nothing carries an image, so a custom icon is not possible.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Icon {
    pub id: &'static str,
    pub label: &'static str,
    pub model: &'static str,
    /// `at`: 1 third-party TV, 2 TV with box, 3 streaming stick, 4 Mac. None: model decides.
    pub device_type: Option<u8>,
}

/// What iOS shows per class. Only Apple TV offers Screen Mirroring (tested live); the rest
/// stay for reference and tests, not as user choices.
pub const ICONS: &[Icon] = &[
    Icon { id: "tv", label: "TV", model: "Tetherly1,1", device_type: Some(1) },
    Icon { id: "appletv", label: "Apple TV", model: "AppleTV3,2", device_type: None },
    Icon { id: "macbook", label: "MacBook", model: "Mac16,5", device_type: Some(4) },
    Icon { id: "imac", label: "iMac", model: "Mac16,3", device_type: Some(4) },
    Icon { id: "tvbox", label: "TV with box", model: "Tetherly1,1", device_type: Some(2) },
    Icon { id: "stick", label: "Streaming stick", model: "Tetherly1,1", device_type: Some(3) },
];
/// Only Apple TV mirrors: every other class gave audio-only AirPlay on iOS 26.4.2.
pub const DEFAULT_ICON: &str = "appletv";
/// The audio-only receiver (the speaker card's AirPlay route): a model iOS does not know and no
/// `at`, so it lists the PC with the generic speaker glyph, as it does other AirPlay speakers.
/// It never mirrors, so it does not need the Apple TV identity.
pub const SPEAKER_MODEL: &str = "Tetherly1,1";

pub fn icon(id: &str) -> Option<&'static Icon> {
    ICONS.iter().find(|i| i.id == id)
}

/// `at` 1 to 3: iOS treats the receiver as a third-party device (it may expect MFi or other
/// authentication this receiver does not do).
pub fn third_party_class(device_type: Option<u8>) -> bool {
    matches!(device_type, Some(1..=3))
}

/// Fixed display uuid other receivers use.
pub const DISPLAY_UUID: &str = "e0ff8a27-6738-3d56-8a16-cc53aacee925";

pub fn features(hevc: bool) -> u64 {
    FEATURES_LOW | if hevc { FEATURE_SCREEN_MULTI_CODEC } else { 0 }
}

/// `0xLOW,0xHIGH`, both words always, as UxPlay prints it.
pub fn features_txt(f: u64) -> String {
    format!("0x{:X},0x{:X}", f & 0xffff_ffff, f >> 32)
}

/// The source version that goes with a model; unknown models get UxPlay's default.
pub fn source_version(model: &str) -> &'static str {
    KNOWN_MODELS.iter().find(|(m, _)| *m == model).map_or(DEFAULT_SOURCE_VERSION, |(_, v)| v)
}

#[derive(Clone, Debug)]
pub struct Identity {
    pub name: String,
    /// MAC style, `AA:BB:CC:DD:EE:FF`.
    pub device_id: String,
    pub features: u64,
    pub pk: [u8; 32],
    pub pi: String,
    pub model: String,
    pub source_version: String,
    /// TXT `at` (see [`Icon`]); there is no /info key for it, /info carries the same model.
    pub device_type: Option<u8>,
}

/// The display box offered in /info. iOS fits its screen inside it, keeping the aspect ratio,
/// with the height as the controlling dimension.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Display {
    pub width: u32,
    pub height: u32,
    pub max_fps: u32,
    pub refresh_hz: u32,
    pub overscanned: bool,
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn airplay_txt(id: &Identity) -> Vec<(String, String)> {
    let kv = |k: &str, v: String| (k.to_string(), v);
    let mut v = vec![
        kv("deviceid", id.device_id.clone()),
        kv("features", features_txt(id.features)),
        kv("flags", "0x4".into()),
        kv("model", id.model.clone()),
        kv("pk", hex(&id.pk)),
        kv("pi", id.pi.clone()),
        kv("srcvers", id.source_version.clone()),
        kv("vv", "2".into()),
        kv("pw", "false".into()),
    ];
    if let Some(t) = id.device_type {
        v.push(kv("at", t.to_string()));
    }
    v
}

pub fn raop_txt(id: &Identity) -> Vec<(String, String)> {
    let kv = |k: &str, v: &str| (k.to_string(), v.to_string());
    let ft = features_txt(id.features);
    let pk = hex(&id.pk);
    vec![
        kv("ch", "2"),
        kv("cn", "0,1,2,3"),
        kv("da", "true"),
        kv("et", "0,3,5"),
        kv("vv", "2"),
        kv("ft", &ft),
        kv("am", &id.model),
        kv("md", "0,1,2"),
        kv("rhd", "5.6.0.0"),
        kv("pw", "false"),
        kv("sf", "0x4"),
        kv("sr", "44100"),
        kv("ss", "16"),
        kv("sv", "false"),
        kv("tp", "UDP"),
        kv("txtvers", "1"),
        kv("vs", &id.source_version),
        kv("vn", "65537"),
        kv("pk", &pk),
    ]
}

/// TXT rdata: length-prefixed `key=value` strings, as /info's `txtAirPlay` carries them.
pub fn txt_rdata(txt: &[(String, String)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (k, v) in txt {
        let s = format!("{k}={v}");
        let b = &s.as_bytes()[..s.len().min(255)];
        out.push(b.len() as u8);
        out.extend_from_slice(b);
    }
    out
}

/// Parses TXT rdata back into strings (tests and the own responder's checks).
pub fn parse_txt_rdata(b: &[u8]) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let n = b[i] as usize;
        let s = b.get(i + 1..i + 1 + n)?;
        out.push(String::from_utf8_lossy(s).into_owned());
        i += 1 + n;
    }
    Some(out)
}

fn base_dict(id: &Identity) -> Dictionary {
    let mut r = Dictionary::new();
    r.insert("deviceID".into(), Value::String(id.device_id.clone()));
    r.insert("macAddress".into(), Value::String(id.device_id.clone()));
    r.insert("features".into(), uint(id.features));
    r.insert("name".into(), Value::String(id.name.clone()));
    r.insert("pi".into(), Value::String(id.pi.clone()));
    r.insert("pk".into(), Value::Data(id.pk.to_vec()));
    r.insert("model".into(), Value::String(id.model.clone()));
    r.insert("sourceVersion".into(), Value::String(id.source_version.clone()));
    r.insert("vv".into(), uint(2));
    r.insert("statusFlags".into(), uint(0x44));
    r.insert("keepAliveLowPower".into(), Value::Boolean(true));
    r.insert("keepAliveSendStatsAsBody".into(), Value::Boolean(true));
    r
}

pub fn display_dict(d: &Display) -> Dictionary {
    let mut m = Dictionary::new();
    m.insert("uuid".into(), Value::String(DISPLAY_UUID.into()));
    m.insert("widthPhysical".into(), uint(0));
    m.insert("heightPhysical".into(), uint(0));
    m.insert("width".into(), uint(d.width as u64));
    m.insert("height".into(), uint(d.height as u64));
    m.insert("widthPixels".into(), uint(d.width as u64));
    m.insert("heightPixels".into(), uint(d.height as u64));
    m.insert("rotation".into(), Value::Boolean(false));
    // a period in seconds, not a rate
    m.insert("refreshRate".into(), Value::Real(1.0 / d.refresh_hz.max(1) as f64));
    m.insert("maxFPS".into(), uint(d.max_fps as u64));
    m.insert("overscanned".into(), Value::Boolean(d.overscanned));
    m.insert("features".into(), uint(14));
    m
}

/// The full device dict (a GET /info with a CSeq and no qualifier). The audio keys follow the
/// audio feature bit, so a receiver that hides audio does not offer it here either.
pub fn full_info(id: &Identity, d: &Display) -> Dictionary {
    let mut r = base_dict(id);
    if id.features & FEATURE_AUDIO != 0 {
        insert_audio(&mut r);
    }
    r.insert("displays".into(), Value::Array(vec![Value::Dictionary(display_dict(d))]));
    r
}

fn insert_audio(r: &mut Dictionary) {
    let audio = |t: u64| {
        Value::Dictionary(plistv::dict(vec![
            ("type", uint(t)),
            ("audioInputFormats", uint(0x3ff_fffc)),
            ("audioOutputFormats", uint(0x3ff_fffc)),
        ]))
    };
    let latency = |t: u64| {
        Value::Dictionary(plistv::dict(vec![
            ("type", uint(t)),
            ("audioType", Value::String("default".into())),
            ("inputLatencyMicros", uint(0)),
            ("outputLatencyMicros", uint(0)),
        ]))
    };
    r.insert("initialVolume".into(), Value::Real(0.0));
    r.insert("audioFormats".into(), Value::Array(vec![audio(100), audio(101)]));
    r.insert("audioLatencies".into(), Value::Array(vec![latency(100), latency(101)]));
}

/// What a GET /info asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InfoQuery {
    pub txt_airplay: bool,
    pub txt_raop: bool,
    /// Only the TXT data (the qualifier body).
    pub txt_only: bool,
    /// The short dict (no CSeq: the BLE-triggered `GET /info?txtAirPlay&txtRAOP`).
    pub short: bool,
}

impl InfoQuery {
    pub fn from_request(uri: &str, body: &[u8], has_cseq: bool) -> InfoQuery {
        let mut q = InfoQuery { txt_airplay: false, txt_raop: false, txt_only: false, short: !has_cseq };
        if let Some((_, query)) = uri.split_once('?') {
            for p in query.split('&') {
                match p {
                    "txtAirPlay" => q.txt_airplay = true,
                    "txtRAOP" => q.txt_raop = true,
                    _ => {}
                }
            }
        }
        // a body that does not parse is ignored: the plain full answer is always safe
        if !body.is_empty()
            && let Ok(d) = plistv::parse_dict(body)
            && let Some(a) = d.get("qualifier").and_then(Value::as_array)
        {
            for s in a.iter().filter_map(Value::as_string) {
                match s {
                    "txtAirPlay" => q.txt_airplay = true,
                    "txtRAOP" => q.txt_raop = true,
                    _ => {}
                }
            }
            q.txt_only = q.txt_airplay || q.txt_raop;
        }
        q
    }
}

pub fn info_reply(id: &Identity, d: &Display, txt_airplay: &[u8], txt_raop: &[u8], q: InfoQuery) -> Vec<u8> {
    let mut r = if q.txt_only {
        Dictionary::new()
    } else if q.short {
        base_dict(id)
    } else {
        full_info(id, d)
    };
    if q.txt_airplay || !q.txt_only {
        r.insert("txtAirPlay".into(), Value::Data(txt_airplay.to_vec()));
    }
    if q.txt_raop {
        r.insert("txtRAOP".into(), Value::Data(txt_raop.to_vec()));
    }
    plistv::dict_binary(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ident() -> Identity {
        Identity {
            name: "Tetherly".into(),
            device_id: "02:11:22:33:44:55".into(),
            features: features(true),
            pk: [7; 32],
            pi: "b08f5a79-db29-4384-b456-a4784d9e6055".into(),
            model: DEFAULT_MODEL.into(),
            source_version: DEFAULT_SOURCE_VERSION.into(),
            device_type: None,
        }
    }

    #[test]
    fn features_format() {
        assert_eq!(features_txt(features(false)), "0x527FFEE6,0x0");
        assert_eq!(features_txt(features(true)), "0x527FFEE6,0x400");
        assert_eq!(features(false) & FEATURE_LEGACY_PAIRING, 0);
        assert_ne!(features(false) & (1 << 7), 0);
    }

    #[test]
    fn device_type_in_txt() {
        let tv = icon("tv").unwrap();
        let id = Identity { model: tv.model.into(), device_type: tv.device_type, ..ident() };
        let t = airplay_txt(&id);
        assert!(t.contains(&("at".to_string(), "1".to_string())));
        assert!(t.contains(&("model".to_string(), "Tetherly1,1".to_string())));
        assert!(!airplay_txt(&ident()).iter().any(|(k, _)| k == "at"));
        assert!(third_party_class(Some(1)) && !third_party_class(Some(4)) && !third_party_class(None));
    }

    #[test]
    fn info_variants() {
        let id = ident();
        let d = Display { width: 1284, height: 2778, max_fps: 60, refresh_hz: 60, overscanned: false };
        let txt = txt_rdata(&airplay_txt(&id));
        let raop = txt_rdata(&raop_txt(&id));
        let full = plistv::parse_dict(&info_reply(&id, &d, &txt, &raop, InfoQuery::from_request("/info", &[], true))).unwrap();
        assert_eq!(full["features"].as_unsigned_integer(), Some(0x400_527F_FEE6));
        let disp = full["displays"].as_array().unwrap()[0].as_dictionary().unwrap();
        assert_eq!(disp["height"].as_unsigned_integer(), Some(2778));
        assert!((disp["refreshRate"].as_real().unwrap() - 1.0 / 60.0).abs() < 1e-9);
        let short = plistv::parse_dict(&info_reply(&id, &d, &txt, &raop, InfoQuery::from_request("/info?txtAirPlay&txtRAOP", &[], false))).unwrap();
        assert!(short.get("displays").is_none() && short.get("txtRAOP").is_some());
        let q = plistv::dict_binary(plistv::dict(vec![("qualifier", Value::Array(vec![Value::String("txtAirPlay".into())]))]));
        let only = plistv::parse_dict(&info_reply(&id, &d, &txt, &raop, InfoQuery::from_request("/info", &q, true))).unwrap();
        assert_eq!(only.len(), 1);
        assert_eq!(only["txtAirPlay"].as_data(), Some(&txt[..]));
    }

    #[test]
    fn info_matches_hidden_audio_bits() {
        let d = Display { width: 1284, height: 2778, max_fps: 60, refresh_hz: 60, overscanned: false };
        let audio_keys = ["audioFormats", "audioLatencies", "initialVolume"];
        let full = full_info(&ident(), &d);
        assert!(audio_keys.iter().all(|k| full.contains_key(k)));
        // what the Features mode advertises with audio off: bits 9, 11 and 30 cleared
        let hidden = Identity { features: features(true) & !((1 << 9) | (1 << 11) | (1 << 30)), ..ident() };
        let full = full_info(&hidden, &d);
        assert!(audio_keys.iter().all(|k| !full.contains_key(k)), "no audio keys with the audio bit off");
        assert_eq!(full["features"].as_unsigned_integer(), Some(hidden.features));
        assert!(full.contains_key("displays"));
        // the RAOP TXT carries the same bits as /info
        let ft = raop_txt(&hidden).into_iter().find(|(k, _)| k == "ft").unwrap().1;
        assert_eq!(ft, features_txt(hidden.features));
    }
}
