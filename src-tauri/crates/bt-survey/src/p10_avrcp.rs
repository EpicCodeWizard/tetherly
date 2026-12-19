//! Protocol 10: AVRCP 1.6 with BIP cover art. AVCTP (PSM 0x17/0x1B) and BIP (OBEX over a
//! dynamic L2CAP PSM) are not reachable from Windows user mode: the tool dumps the SDP records,
//! attempts every direct channel and logs the exact errors, prints the full request catalogue
//! marked UNREACHABLE_ON_WINDOWS, and dumps everything Windows mediates (AudioPlaybackConnection
//! state and every SMTC session with its events) during a scripted live window.

use crate::device::Phone;
use crate::log::{Ctx, Status};
use crate::util::{hex, Fail};
use crate::winrt::{bytes, hs, w, wait, wait_progress};
use crate::{console, p09_a2dp, sdp, sdpdump, sock, Opts};
use std::sync::mpsc;
use std::time::Duration;
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as Session, GlobalSystemMediaTransportControlsSessionManager as Manager,
    MediaPropertiesChangedEventArgs, PlaybackInfoChangedEventArgs, TimelinePropertiesChangedEventArgs,
};

// ---------- pure catalogue ----------

pub const PASS_THROUGH: &[(u8, &str)] = &[
    (0x00, "SELECT"),
    (0x01, "UP"),
    (0x02, "DOWN"),
    (0x03, "LEFT"),
    (0x04, "RIGHT"),
    (0x05, "RIGHT_UP"),
    (0x06, "RIGHT_DOWN"),
    (0x07, "LEFT_UP"),
    (0x08, "LEFT_DOWN"),
    (0x09, "ROOT_MENU"),
    (0x0A, "SETUP_MENU"),
    (0x0B, "CONTENTS_MENU"),
    (0x0C, "FAVORITE_MENU"),
    (0x0D, "EXIT"),
    (0x0E, "ON_DEMAND_MENU"),
    (0x0F, "APPS_MENU"),
    (0x20, "0"),
    (0x21, "1"),
    (0x22, "2"),
    (0x23, "3"),
    (0x24, "4"),
    (0x25, "5"),
    (0x26, "6"),
    (0x27, "7"),
    (0x28, "8"),
    (0x29, "9"),
    (0x2A, "DOT"),
    (0x2B, "ENTER"),
    (0x2C, "CLEAR"),
    (0x30, "CHANNEL_UP"),
    (0x31, "CHANNEL_DOWN"),
    (0x32, "CHANNEL_PREVIOUS"),
    (0x33, "SOUND_SELECT"),
    (0x34, "INPUT_SELECT"),
    (0x35, "INFO"),
    (0x36, "HELP"),
    (0x37, "PAGE_UP"),
    (0x38, "PAGE_DOWN"),
    (0x3A, "LOCK"),
    (0x40, "POWER"),
    (0x41, "VOLUME_UP"),
    (0x42, "VOLUME_DOWN"),
    (0x43, "MUTE"),
    (0x44, "PLAY"),
    (0x45, "STOP"),
    (0x46, "PAUSE"),
    (0x47, "RECORD"),
    (0x48, "REWIND"),
    (0x49, "FAST_FORWARD"),
    (0x4A, "EJECT"),
    (0x4B, "FORWARD"),
    (0x4C, "BACKWARD"),
    (0x4D, "LIST"),
    (0x50, "ANGLE"),
    (0x51, "SUBPICTURE"),
    (0x71, "F1"),
    (0x72, "F2"),
    (0x73, "F3"),
    (0x74, "F4"),
    (0x75, "F5"),
    (0x76, "F6"),
    (0x77, "F7"),
    (0x78, "F8"),
    (0x79, "F9"),
    (0x7A, "RED"),
    (0x7B, "GREEN"),
    (0x7C, "BLUE"),
    (0x7D, "YELLOW"),
    (0x7E, "VENDOR_UNIQUE"),
];

/// AVCTP + AV/C PASS THROUGH frame (transaction label, press or release).
pub fn pass_through_frame(label: u8, op: u8, release: bool) -> Vec<u8> {
    vec![(label & 0x0F) << 4, 0x11, 0x0E, 0x00, 0x48, 0x7C, op | if release { 0x80 } else { 0 }, 0x00]
}

/// AVCTP + AV/C VENDOR DEPENDENT frame for a BT SIG PDU.
pub fn vendor_frame(label: u8, ctype: u8, pdu: u8, params: &[u8]) -> Vec<u8> {
    let mut v = vec![(label & 0x0F) << 4, 0x11, 0x0E, ctype, 0x48, 0x00, 0x00, 0x19, 0x58, pdu, 0x00];
    v.extend((params.len() as u16).to_be_bytes());
    v.extend(params);
    v
}

/// Browsing channel frame (no AV/C header).
pub fn browse_frame(label: u8, pdu: u8, params: &[u8]) -> Vec<u8> {
    let mut v = vec![(label & 0x0F) << 4, 0x11, 0x0E, pdu];
    v.extend((params.len() as u16).to_be_bytes());
    v.extend(params);
    v
}

pub fn event_name(e: u8) -> &'static str {
    match e {
        0x01 => "PLAYBACK_STATUS_CHANGED",
        0x02 => "TRACK_CHANGED",
        0x03 => "TRACK_REACHED_END",
        0x04 => "TRACK_REACHED_START",
        0x05 => "PLAYBACK_POS_CHANGED",
        0x06 => "BATT_STATUS_CHANGED",
        0x07 => "SYSTEM_STATUS_CHANGED",
        0x08 => "PLAYER_APPLICATION_SETTING_CHANGED",
        0x09 => "NOW_PLAYING_CONTENT_CHANGED",
        0x0A => "AVAILABLE_PLAYERS_CHANGED",
        0x0B => "ADDRESSED_PLAYER_CHANGED",
        0x0C => "UIDS_CHANGED",
        0x0D => "VOLUME_CHANGED",
        _ => "unknown",
    }
}

/// Every vendor-dependent and browsing request the note lists: (channel, name, frame).
pub fn catalogue(cover_psm: Option<u16>) -> Vec<(String, String, Vec<u8>)> {
    let mut v: Vec<(String, String, Vec<u8>)> = Vec::new();
    let c = |s: &str| s.to_string();
    v.push((c("control"), c("UNIT INFO (opcode 0x30)"), vec![0x00, 0x11, 0x0E, 0x01, 0xF8, 0x30, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]));
    v.push((c("control"), c("SUBUNIT INFO (opcode 0x31)"), vec![0x00, 0x11, 0x0E, 0x01, 0xF8, 0x31, 0x07, 0xFF, 0xFF, 0xFF, 0xFF]));
    v.push((c("control"), c("GetCapabilities 0x10 CompanyID (0x02)"), vendor_frame(1, 0x01, 0x10, &[0x02])));
    v.push((c("control"), c("GetCapabilities 0x10 EventsSupported (0x03)"), vendor_frame(1, 0x01, 0x10, &[0x03])));
    v.push((c("control"), c("ListPlayerApplicationSettingAttributes 0x11"), vendor_frame(1, 0x01, 0x11, &[])));
    for (a, n) in [(1u8, "Equalizer"), (2, "Repeat"), (3, "Shuffle"), (4, "Scan")] {
        v.push((c("control"), format!("ListPlayerApplicationSettingValues 0x12 {n}"), vendor_frame(1, 0x01, 0x12, &[a])));
    }
    v.push((c("control"), c("GetCurrentPlayerApplicationSettingValue 0x13 (Repeat, Shuffle)"), vendor_frame(1, 0x01, 0x13, &[2, 2, 3])));
    for (a, val, n) in [(2u8, 1u8, "Repeat OFF"), (2, 2, "Repeat SINGLE"), (2, 3, "Repeat ALL"), (2, 4, "Repeat GROUP"), (3, 1, "Shuffle OFF"), (3, 2, "Shuffle ALL"), (3, 3, "Shuffle GROUP")] {
        v.push((c("control"), format!("SetPlayerApplicationSettingValue 0x14 {n}"), vendor_frame(1, 0x00, 0x14, &[1, a, val])));
    }
    v.push((c("control"), c("GetPlayerApplicationSettingAttributeText 0x15 (1..4)"), vendor_frame(1, 0x01, 0x15, &[4, 1, 2, 3, 4])));
    v.push((c("control"), c("GetPlayerApplicationSettingValueText 0x16 (Repeat 1..4)"), vendor_frame(1, 0x01, 0x16, &[2, 4, 1, 2, 3, 4])));
    v.push((c("control"), c("InformDisplayableCharacterSet 0x17 (UTF-8 0x006A)"), vendor_frame(1, 0x01, 0x17, &[1, 0x00, 0x6A])));
    for (b, n) in [(0u8, "NORMAL"), (1, "WARNING"), (2, "CRITICAL"), (3, "EXTERNAL"), (4, "FULL_CHARGE")] {
        v.push((c("control"), format!("InformBatteryStatusOfCT 0x18 {n}"), vendor_frame(1, 0x01, 0x18, &[b])));
    }
    let mut ge = vec![0u8; 8];
    ge.push(0);
    v.push((c("control"), c("GetElementAttributes 0x20 PLAYING, all attributes"), vendor_frame(1, 0x01, 0x20, &ge)));
    let mut ge2 = vec![0u8; 8];
    ge2.push(8);
    for a in 1u32..=8 {
        ge2.extend(a.to_be_bytes());
    }
    v.push((c("control"), c("GetElementAttributes 0x20 PLAYING, attributes 1..8 (8 = cover art handle)"), vendor_frame(1, 0x01, 0x20, &ge2)));
    v.push((c("control"), c("GetPlayStatus 0x30"), vendor_frame(1, 0x01, 0x30, &[])));
    for e in 0x01u8..=0x0D {
        let mut p = vec![e];
        p.extend(if e == 0x05 { 1u32 } else { 0 }.to_be_bytes());
        v.push((c("control"), format!("RegisterNotification 0x31 {} (0x{e:02X})", event_name(e)), vendor_frame(1, 0x03, 0x31, &p)));
    }
    v.push((c("control"), c("RequestContinuingResponse 0x40 (for 0x20)"), vendor_frame(1, 0x00, 0x40, &[0x20])));
    v.push((c("control"), c("AbortContinuingResponse 0x41 (for 0x20)"), vendor_frame(1, 0x00, 0x41, &[0x20])));
    v.push((c("control"), c("SetAbsoluteVolume 0x50 (0x40 of 0x7F)"), vendor_frame(1, 0x00, 0x50, &[0x40])));
    v.push((c("control"), c("SetAddressedPlayer 0x60 (player 1)"), vendor_frame(1, 0x00, 0x60, &[0x00, 0x01])));
    v.push((c("control"), c("PlayItem 0x74 (Now Playing scope, UID 1)"), vendor_frame(1, 0x00, 0x74, &[0x03, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0])));
    v.push((c("control"), c("AddToNowPlaying 0x90 (VFS scope, UID 1)"), vendor_frame(1, 0x00, 0x90, &[0x01, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0])));
    v.push((c("browsing"), c("SetBrowsedPlayer 0x70 (player 1)"), browse_frame(1, 0x70, &[0x00, 0x01])));
    for (s, n) in [(0u8, "Media Player List"), (1, "Virtual File System"), (2, "Search"), (3, "Now Playing")] {
        v.push((c("browsing"), format!("GetFolderItems 0x71 scope {n} (items 0..9, all attributes)"), browse_frame(1, 0x71, &[s, 0, 0, 0, 0, 0, 0, 0, 9, 0])));
        v.push((c("browsing"), format!("GetTotalNumberOfItems 0x75 scope {n}"), browse_frame(1, 0x75, &[s])));
        v.push((c("browsing"), format!("GetItemAttributes 0x73 scope {n} UID 1"), browse_frame(1, 0x73, &[s, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0])));
    }
    v.push((c("browsing"), c("ChangePath 0x72 down (UID 1)"), browse_frame(1, 0x72, &[0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 1])));
    v.push((c("browsing"), c("ChangePath 0x72 up"), browse_frame(1, 0x72, &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0])));
    let mut sp = vec![0x00, 0x6A, 0x00, 0x01];
    sp.push(b'a');
    v.push((c("browsing"), c("Search 0x80 \"a\" (expect 0x0F Search not supported)"), browse_frame(1, 0x80, &sp)));
    let psm = cover_psm.map(|p| format!("PSM 0x{p:04X}")).unwrap_or_else(|| "PSM from SDP 0x000D (not found)".into());
    let bip = |s: &str| format!("BIP over L2CAP {psm}: {s}");
    let mut connect = vec![0x80, 0x00, 0x1A, 0x10, 0x00, 0xFF, 0xFF, 0x46, 0x00, 0x13];
    connect.extend(crate::obex::BIP_COVER_ART_TARGET);
    v.push((c("bip"), bip("OBEX CONNECT Target 7163DD54-4A7E-11E2-B47C-0050C2490048"), connect));
    for (t, n) in [("x-bt/img-properties", "GetImageProperties"), ("x-bt/img-img", "GetImage (JPEG 200x200 descriptor)"), ("x-bt/img-thm", "GetLinkedThumbnail")] {
        let mut hs = vec![crate::obex::conn_id(1), crate::obex::typ(t), crate::obex::Hdr::Unicode(crate::obex::hi::IMG_HANDLE, "1000001".into())];
        if t == "x-bt/img-img" {
            hs.push(crate::obex::Hdr::Bytes(crate::obex::hi::IMG_DESCRIPTOR, br#"<image-descriptor version="1.0"><image encoding="JPEG" pixel="200*200"/></image-descriptor>"#.to_vec()));
        }
        v.push((c("bip"), bip(&format!("{n} (Img-Handle from attribute 0x08)")), crate::obex::packet(0x83, &[], &hs)));
    }
    v
}

// ---------- SMTC ----------

fn smtc_dump(ctx: Ctx, step: &str, s: &Session) -> String {
    let aumid = s.SourceAppUserModelId().map(|h| h.to_string()).unwrap_or_default();
    let ours = aumid.starts_with("AncsBridge.Media.");
    let mut line = format!("AUMID {aumid:?}{}", if ours { " (tetherly's own AMS bridge)" } else { "" });
    match w("TryGetMediaPropertiesAsync", s.TryGetMediaPropertiesAsync()).and_then(|op| wait(op, Duration::from_secs(10), "TryGetMediaPropertiesAsync")) {
        Ok(p) => {
            line.push_str(&format!(
                "; title {:?} subtitle {:?} artist {:?} album {:?} album artist {:?} track {:?}/{:?} genres {:?} type {:?}",
                p.Title().map(|h| h.to_string()).unwrap_or_default(),
                p.Subtitle().map(|h| h.to_string()).unwrap_or_default(),
                p.Artist().map(|h| h.to_string()).unwrap_or_default(),
                p.AlbumTitle().map(|h| h.to_string()).unwrap_or_default(),
                p.AlbumArtist().map(|h| h.to_string()).unwrap_or_default(),
                p.TrackNumber().ok(),
                p.AlbumTrackCount().ok(),
                p.Genres().map(|g| g.into_iter().map(|h| h.to_string()).collect::<Vec<_>>()).unwrap_or_default(),
                p.PlaybackType().ok().and_then(|r| r.Value().ok()).map(|t| t.0)
            ));
            if let Ok(th) = p.Thumbnail() {
                let r = (|| -> Result<(String, Vec<u8>), Fail> {
                    let st = wait(w("OpenReadAsync", th.OpenReadAsync())?, Duration::from_secs(10), "Thumbnail.OpenReadAsync")?;
                    let ct = st.ContentType().map(|h| h.to_string()).unwrap_or_default();
                    let size = st.Size().unwrap_or(0).min(8 * 1024 * 1024) as u32;
                    let buf = w("Buffer", windows::Storage::Streams::Buffer::Create(size.max(1)))?;
                    let got = wait_progress(w("ReadAsync", st.ReadAsync(&buf, size, windows::Storage::Streams::InputStreamOptions::None))?, Duration::from_secs(10), "ReadAsync")?;
                    Ok((ct, bytes(&got)))
                })();
                match r {
                    Ok((ct, b)) => {
                        let ext = if ct.contains("png") { "png" } else { "jpg" };
                        let p = ctx.save(&format!("smtc_thumbnail_{}.{ext}", crate::util::file_safe(&aumid)), &b);
                        line.push_str(&format!("; thumbnail {ct} {} B saved to {p}", b.len()));
                    }
                    Err(f) => line.push_str(&format!("; thumbnail unreadable ({})", f.code)),
                }
            }
        }
        Err(f) => ctx.fail(step, &format!("{aumid} TryGetMediaPropertiesAsync"), &f),
    }
    if let Ok(i) = s.GetPlaybackInfo() {
        let c = i.Controls().ok();
        let b = |r: Option<windows_core::Result<bool>>| r.and_then(|x| x.ok()).unwrap_or(false);
        line.push_str(&format!(
            "; status {:?} type {:?} shuffle {:?} repeat {:?} rate {:?}; controls play {} pause {} stop {} next {} previous {} ff {} rewind {} shuffle {} repeat {} rate {} position {} toggle {}",
            i.PlaybackStatus().map(|s| s.0).ok(),
            i.PlaybackType().ok().and_then(|r| r.Value().ok()).map(|t| t.0),
            i.IsShuffleActive().ok().and_then(|r| r.Value().ok()),
            i.AutoRepeatMode().ok().and_then(|r| r.Value().ok()).map(|m| m.0),
            i.PlaybackRate().ok().and_then(|r| r.Value().ok()),
            b(c.as_ref().map(|c| c.IsPlayEnabled())),
            b(c.as_ref().map(|c| c.IsPauseEnabled())),
            b(c.as_ref().map(|c| c.IsStopEnabled())),
            b(c.as_ref().map(|c| c.IsNextEnabled())),
            b(c.as_ref().map(|c| c.IsPreviousEnabled())),
            b(c.as_ref().map(|c| c.IsFastForwardEnabled())),
            b(c.as_ref().map(|c| c.IsRewindEnabled())),
            b(c.as_ref().map(|c| c.IsShuffleEnabled())),
            b(c.as_ref().map(|c| c.IsRepeatEnabled())),
            b(c.as_ref().map(|c| c.IsPlaybackRateEnabled())),
            b(c.as_ref().map(|c| c.IsPlaybackPositionEnabled())),
            b(c.as_ref().map(|c| c.IsPlayPauseToggleEnabled())),
        ));
    }
    if let Ok(t) = s.GetTimelineProperties() {
        let ms = |r: windows_core::Result<windows::Foundation::TimeSpan>| r.map(|x| x.Duration / 10_000).unwrap_or(-1);
        line.push_str(&format!(
            "; timeline start {} end {} min seek {} max seek {} position {} ms, last updated {}",
            ms(t.StartTime()),
            ms(t.EndTime()),
            ms(t.MinSeekTime()),
            ms(t.MaxSeekTime()),
            ms(t.Position()),
            t.LastUpdatedTime().map(|d| d.UniversalTime).unwrap_or(0)
        ));
    }
    ctx.ok(step, "SMTC session", &[], &line);
    aumid
}

fn subscribe(s: &Session, tx: &mpsc::Sender<String>) -> Vec<i64> {
    let aumid = s.SourceAppUserModelId().map(|h| h.to_string()).unwrap_or_default();
    let mut v = Vec::new();
    let (t1, a1) = (tx.clone(), aumid.clone());
    if let Ok(t) = s.MediaPropertiesChanged(&windows::Foundation::TypedEventHandler::<Session, MediaPropertiesChangedEventArgs>::new(move |_, _| {
        let _ = t1.send(format!("{a1}|MediaPropertiesChanged"));
        Ok(())
    })) {
        v.push(t);
    }
    let (t2, a2) = (tx.clone(), aumid.clone());
    if let Ok(t) = s.PlaybackInfoChanged(&windows::Foundation::TypedEventHandler::<Session, PlaybackInfoChangedEventArgs>::new(move |_, _| {
        let _ = t2.send(format!("{a2}|PlaybackInfoChanged"));
        Ok(())
    })) {
        v.push(t);
    }
    let (t3, a3) = (tx.clone(), aumid);
    if let Ok(t) = s.TimelinePropertiesChanged(&windows::Foundation::TypedEventHandler::<Session, TimelinePropertiesChangedEventArgs>::new(move |_, _| {
        let _ = t3.send(format!("{a3}|TimelinePropertiesChanged"));
        Ok(())
    })) {
        v.push(t);
    }
    v
}

fn sessions(m: &Manager) -> Vec<Session> {
    m.GetSessions().map(|v| v.into_iter().collect()).unwrap_or_default()
}

pub fn run(ctx: Ctx, phone: &Phone, opts: &Opts) {
    // A: SDP
    let mut cover_psm = None;
    let mut browse_psm = None;
    for class in [0x110Cu16, 0x110E, 0x110F, 0x111A] {
        let recs = sdpdump::live(ctx, "sdp", phone, class);
        for (s, _) in &recs {
            for (p, obex) in &s.extra_psms {
                if *obex {
                    cover_psm = Some(*p);
                } else {
                    browse_psm = Some(*p);
                }
            }
            if let Some(f) = s.features16 {
                let tg = s.classes.iter().any(|u| sdp::short(*u) == Some(0x110C));
                ctx.say(&format!(
                    "{} features 0x{f:04X}: {}",
                    if tg { "AVRCP TG" } else { "AVRCP CT" },
                    crate::util::bit_names(f as u64, if tg { sdp::AVRCP_TG_FEATURES } else { sdp::AVRCP_CT_FEATURES })
                ));
            }
        }
        if class == 0x111A && recs.is_empty() {
            ctx.say("No Imaging (0x111A) record: expected, BIP is not a standalone iOS profile.");
        }
    }
    ctx.say(&format!("Browsing PSM {browse_psm:?}, cover art PSM {cover_psm:?} (from AdditionalProtocolDescriptorLists 0x000D)"));

    // B: direct attempts
    if phone.addr != 0 {
        for (t, n) in [(sock::sock_stream(), "SOCK_STREAM"), (sock::sock_seqpacket(), "SOCK_SEQPACKET")] {
            match sock::try_socket(t, sock::L2CAP) {
                Ok(()) => ctx.ok("direct", &format!("socket(AF_BTH, {n}, BTHPROTO_L2CAP)"), &[], "created (unexpected)"),
                Err(f) => ctx.fail("direct", &format!("socket(AF_BTH, {n}, BTHPROTO_L2CAP)"), &f),
            }
        }
        match sock::try_socket(sock::sock_dgram(), sock::RFCOMM) {
            Ok(()) => ctx.ok("direct", "socket(AF_BTH, SOCK_DGRAM, BTHPROTO_RFCOMM)", &[], "created (unexpected)"),
            Err(f) => ctx.fail("direct", "socket(AF_BTH, SOCK_DGRAM, BTHPROTO_RFCOMM)", &f),
        }
        for (psm, n) in [(0x0017u16, "AVCTP control"), (0x001B, "AVCTP browsing")].into_iter().chain(cover_psm.map(|p| (p, "BIP cover art"))) {
            match sock::l2cap_connect(phone.addr, psm, Duration::from_secs(10)) {
                Ok(()) => ctx.ok("direct", &format!("L2CAP connect PSM 0x{psm:04X} ({n})"), &[], "connected (unexpected)"),
                Err(f) => ctx.fail("direct", &format!("L2CAP connect PSM 0x{psm:04X} ({n})"), &f),
            }
        }
        for class in [0x110Cu16, 0x110E, 0x111A] {
            let u = sdp::uuid_from16(class);
            match sock::BtSock::connect(phone.addr, Some(u), 0, Duration::from_secs(15), false) {
                Ok(_) => ctx.ok("direct", &format!("RFCOMM connect to {}", sdp::uuid_name(u)), &[], "connected (unexpected)"),
                Err(f) => ctx.fail("direct", &format!("RFCOMM connect to {} (AVRCP is not RFCOMM)", sdp::uuid_name(u)), &f),
            }
        }
        for class in [0x110Eu16, 0x110C, 0x111A] {
            let r = sdpdump::rfcomm(ctx, "direct", phone, Some(class));
            ctx.say(&format!("WinRT RFCOMM services for 0x{class:04X}: {} (expected 0)", r.len()));
        }
    }
    ctx.unreachable("direct", "BLE L2CAP connection-oriented channel", "WinRT has no L2CAP CoC API (NOT_AVAILABLE_ON_WINDOWS)");

    // catalogue
    for (op, n) in PASS_THROUGH {
        ctx.unreachable(
            "pass-through",
            &format!("PASS THROUGH 0x{op:02X} {n} press [{}] release [{}]", hex(&pass_through_frame(1, *op, false)), hex(&pass_through_frame(1, *op, true))),
            "AVCTP control channel L2CAP PSM 0x17 is owned by Windows' BthAvctp; no user-mode L2CAP",
        );
    }
    for (ch, n, frame) in catalogue(cover_psm) {
        ctx.unreachable(&ch, &format!("{n} [{}]", hex(&frame)), "no user-mode L2CAP channel on Windows (AVCTP / BIP OBEX over L2CAP)");
    }

    // C: Windows-mediated
    let shared = p09_a2dp::shared();
    let conn = match &shared {
        Some((c, id)) => {
            ctx.ok("apc", "AudioPlaybackConnection from protocol 9 (reused)", &[], &format!("{id} state {:?}", c.State().map(|s| s.0).ok()));
            Some(c.clone())
        }
        None => {
            let sel = windows::Media::Audio::AudioPlaybackConnection::GetDeviceSelector().ok();
            let devs = sel.and_then(|s| bluetooth::devices::find_all(&s).ok()).unwrap_or_default();
            let id = devs.into_iter().find(|d| d.Name().map(|n| n == phone.name.as_str()).unwrap_or(false)).and_then(|d| d.Id().ok());
            match id {
                Some(id) => {
                    let c = windows::Media::Audio::AudioPlaybackConnection::TryCreateFromId(&id).ok();
                    if let Some(c) = &c {
                        let _ = c.StartAsync().map(|a| crate::winrt::wait_action(a, Duration::from_secs(15), "StartAsync"));
                        match w("OpenAsync", c.OpenAsync()).and_then(|op| wait(op, Duration::from_secs(30), "OpenAsync")) {
                            Ok(r) => ctx.ok("apc", "AudioPlaybackConnection.OpenAsync", &[], &format!("{} ext 0x{:08X}", p09_a2dp::open_status_name(r.Status().unwrap_or(windows::Media::Audio::AudioPlaybackConnectionOpenResultStatus::UnknownFailure)), r.ExtendedError().map(|h| h.0 as u32).unwrap_or(0))),
                            Err(f) => ctx.fail("apc", "AudioPlaybackConnection.OpenAsync (APC_TIMEOUT/APC_UNKNOWN)", &f),
                        }
                        p09_a2dp::store_shared(c, &id.to_string());
                    }
                    c
                }
                None => {
                    ctx.fail("apc", "AudioPlaybackConnection for the phone", &Fail::new("APC_NO_DEVICE", "phone not offered as an A2DP source"));
                    None
                }
            }
        }
    };
    let mgr = match w("RequestAsync", Manager::RequestAsync()).and_then(|op| wait(op, Duration::from_secs(10), "GlobalSystemMediaTransportControlsSessionManager::RequestAsync")) {
        Ok(m) => Some(m),
        Err(f) => {
            ctx.fail("smtc", "GlobalSystemMediaTransportControlsSessionManager::RequestAsync (SMTC_ACCESS_DENIED?)", &f);
            None
        }
    };
    let (tx, rx) = mpsc::channel::<String>();
    let mut toks: Vec<(Session, Vec<i64>)> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let mut mgr_toks = (None, None);
    if let Some(m) = &mgr {
        let ss = sessions(m);
        ctx.ok("smtc", "GetSessions", &[], &format!("{} sessions; current {:?}", ss.len(), m.GetCurrentSession().and_then(|s| s.SourceAppUserModelId()).map(|h| h.to_string()).ok()));
        for s in ss {
            seen.push(smtc_dump(ctx, "smtc", &s));
            toks.push((s.clone(), subscribe(&s, &tx)));
        }
        let t1 = tx.clone();
        mgr_toks.0 = m
            .SessionsChanged(&windows::Foundation::TypedEventHandler::<Manager, windows::Media::Control::SessionsChangedEventArgs>::new(move |_, _| {
                let _ = t1.send("|SessionsChanged".into());
                Ok(())
            }))
            .ok();
        let t2 = tx.clone();
        mgr_toks.1 = m
            .CurrentSessionChanged(&windows::Foundation::TypedEventHandler::<Manager, windows::Media::Control::CurrentSessionChangedEventArgs>::new(move |_, _| {
                let _ = t2.send("|CurrentSessionChanged".into());
                Ok(())
            }))
            .ok();
    }
    let foreign: Vec<String> = seen.iter().filter(|a| !a.starts_with("AncsBridge.Media.")).cloned().collect();
    let control = !foreign.is_empty()
        && console::confirm(&format!(
            "Control probe: send play, pause, next, previous and a seek to these media sessions on this PC: {foreign:?}. They may be apps on this PC (a PC change) or the phone. Allow?"
        ));

    // D: window
    let prompts = vec![
        (0, "Phone unlocked, music playing and streaming to this PC".to_string()),
        (5, "Pause on the phone".to_string()),
        (10, "Play on the phone".to_string()),
        (15, "Next track on the phone".to_string()),
        (20, "Previous track on the phone".to_string()),
        (25, "Scrub the position on the phone".to_string()),
        (30, "Toggle shuffle on the phone".to_string()),
        (35, "Cycle repeat on the phone".to_string()),
        (40, "Press the phone's volume buttons".to_string()),
        (45, "Switch to a second app (Podcasts or Spotify) and play".to_string()),
        (50, "Press the PC keyboard Play/Pause and Next keys".to_string()),
        (55, "Stop audio and lock the phone".to_string()),
    ];
    let mut win = console::Window::new(opts.window, "AVRCP via Windows (SMTC and AudioPlaybackConnection)", prompts);
    let mut last_state = conn.as_ref().and_then(|c| c.State().ok());
    let mut events = 0;
    while win.tick() {
        if let Ok(m) = rx.recv_timeout(Duration::from_millis(200)) {
            events += 1;
            let (aumid, what) = m.split_once('|').unwrap_or(("", m.as_str()));
            ctx.ev("smtc", &[], &format!("{what} {aumid}"));
            if let Some(mg) = &mgr {
                for s in sessions(mg) {
                    let a = s.SourceAppUserModelId().map(|h| h.to_string()).unwrap_or_default();
                    if a == aumid || what == "SessionsChanged" {
                        smtc_dump(ctx, "smtc-event", &s);
                    }
                    if !seen.contains(&a) {
                        ctx.ev("smtc", &[], &format!("new session {a:?}{}", if a.starts_with("AncsBridge.Media.") { "" } else { ": PHONE_SMTC_SESSION_FOUND? (not tetherly's)" }));
                        seen.push(a);
                        toks.push((s.clone(), subscribe(&s, &tx)));
                    }
                }
            }
        }
        if let Some(c) = &conn {
            let st = c.State().ok();
            if st != last_state {
                ctx.ev("apc", &[], &format!("AudioPlaybackConnection state {:?}", st.map(|s| s.0)));
                last_state = st;
            }
        }
    }
    if control {
        if let Some(mg) = &mgr {
            for s in sessions(mg).into_iter().filter(|s| !s.SourceAppUserModelId().map(|h| h.to_string()).unwrap_or_default().starts_with("AncsBridge.Media.")) {
                let a = s.SourceAppUserModelId().map(|h| h.to_string()).unwrap_or_default();
                type Op = windows_future::IAsyncOperation<bool>;
                let calls: Vec<(&str, windows_core::Result<Op>)> = vec![
                    ("TryPlayAsync", s.TryPlayAsync()),
                    ("TryPauseAsync", s.TryPauseAsync()),
                    ("TrySkipNextAsync", s.TrySkipNextAsync()),
                    ("TrySkipPreviousAsync", s.TrySkipPreviousAsync()),
                    ("TryChangePlaybackPositionAsync(0)", s.TryChangePlaybackPositionAsync(0)),
                ];
                for (n, op) in calls {
                    match w(n, op).and_then(|op| wait(op, Duration::from_secs(10), n)) {
                        Ok(b) => ctx.ok("control", &format!("{a} {n}"), &[], &format!("returned {b}")),
                        Err(f) => ctx.fail("control", &format!("{a} {n}"), &f),
                    }
                    std::thread::sleep(Duration::from_millis(700));
                }
            }
            ctx.say("Did the phone react to the control probe? Note it in the log by hand if needed (expected: no, unless through tetherly's AMS bridge).");
        }
    } else {
        ctx.skip("control", if foreign.is_empty() { "NO_PHONE_SMTC_SESSION: no session other than tetherly's" } else { "control probe declined" });
    }
    for (s, ts) in toks {
        for (i, t) in ts.into_iter().enumerate() {
            let _ = match i {
                0 => s.RemoveMediaPropertiesChanged(t),
                1 => s.RemovePlaybackInfoChanged(t),
                _ => s.RemoveTimelinePropertiesChanged(t),
            };
        }
    }
    if let Some(m) = &mgr {
        if let Some(t) = mgr_toks.0 {
            let _ = m.RemoveSessionsChanged(t);
        }
        if let Some(t) = mgr_toks.1 {
            let _ = m.RemoveCurrentSessionChanged(t);
        }
    }
    let phone_session = seen.iter().any(|a| !a.starts_with("AncsBridge.Media.") && !a.is_empty());
    ctx.say(&format!(
        "Verdict: {}; {events} SMTC events. AVRCP PDUs and BIP are UNREACHABLE_ON_WINDOWS; the catalogue above lists what would have been sent.",
        if phone_session { "sessions other than tetherly's exist (check whether one belongs to the phone stream)" } else { "NO_PHONE_SMTC_SESSION" }
    ));
    p09_a2dp::close_shared(ctx);
    let _ = hs("");
    ctx.set_status(Status::Partial, "SDP and Windows-mediated data only; AVRCP and BIP need L2CAP, unreachable from user mode");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames() {
        assert_eq!(pass_through_frame(1, 0x44, false), vec![0x10, 0x11, 0x0E, 0x00, 0x48, 0x7C, 0x44, 0x00]);
        assert_eq!(pass_through_frame(1, 0x44, true)[6], 0xC4);
        let v = vendor_frame(2, 0x01, 0x10, &[0x03]);
        assert_eq!(v, vec![0x20, 0x11, 0x0E, 0x01, 0x48, 0x00, 0x00, 0x19, 0x58, 0x10, 0x00, 0x00, 0x01, 0x03]);
        assert_eq!(browse_frame(1, 0x75, &[3]), vec![0x10, 0x11, 0x0E, 0x75, 0x00, 0x01, 0x03]);
        assert_eq!(event_name(0x0D), "VOLUME_CHANGED");
    }

    #[test]
    fn catalogue_covers_the_note() {
        let c = catalogue(Some(0x1005));
        let names: Vec<&str> = c.iter().map(|x| x.1.as_str()).collect();
        for want in ["GetCapabilities 0x10", "0x11", "0x12", "0x13", "0x14", "0x15", "0x16", "0x17", "0x18", "0x20", "0x30", "0x31", "0x40", "0x41", "0x50", "0x60", "0x70", "0x71", "0x72", "0x73", "0x74", "0x75", "0x80", "0x90", "GetImageProperties", "GetImage", "GetLinkedThumbnail"] {
            assert!(names.iter().any(|n| n.contains(want)), "missing {want}");
        }
        assert_eq!(c.iter().filter(|x| x.1.starts_with("RegisterNotification")).count(), 13);
        assert!(c.iter().any(|x| x.1.contains("PSM 0x1005")));
        assert_eq!(PASS_THROUGH.len(), 69);
    }
}
