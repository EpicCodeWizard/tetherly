//! A loopback phone: an AMDS fake that lists one USB device (the receiver's and the phone test's
//! device checks still use usbmux), and the app's "camera" service on the data link's fake phone:
//! Hello on the interactive (sideband) channel, the canned stream on the realtime (video) one.
#![allow(dead_code)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub fn testdata() -> Option<PathBuf> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("data/camera/1080p60_4slice_aud.h264");
    p.exists().then_some(p)
}

fn reply(s: &mut TcpStream, body: &str, tag: u32) {
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><plist version=\"1.0\"><dict>{body}</dict></plist>"
    );
    let mut h = Vec::new();
    h.extend_from_slice(&(16 + xml.len() as u32).to_le_bytes());
    h.extend_from_slice(&1u32.to_le_bytes());
    h.extend_from_slice(&8u32.to_le_bytes());
    h.extend_from_slice(&tag.to_le_bytes());
    let _ = s.write_all(&h);
    let _ = s.write_all(xml.as_bytes());
}

fn hello() -> Vec<u8> {
    let name = b"Fake-Phone";
    let mut h = vec![0u8; 44 + name.len()];
    let n = (h.len() - 4) as u32;
    h[0..4].copy_from_slice(&n.to_le_bytes());
    h[4] = 1; // Hello
    h[8] = 1; // protocol 1
    h[10] = 1; // h264
    h[12] = 1; // CBP
    h[14] = 42;
    for (o, v) in [
        (16, 1920u32),
        (20, 1080),
        (24, 60),
        (28, 1),
        (32, 4),
        (40, name.len() as u32),
    ] {
        h[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }
    h[44..].copy_from_slice(name);
    h
}

fn video(mut s: impl Write, file: Vec<u8>) {
    // cut right after every AUD (00 00 00 01 09 xx), as the phone sends it; one piece per 1/60 s
    let mut cuts: Vec<usize> = file
        .windows(5)
        .enumerate()
        .filter(|(_, w)| *w == [0, 0, 0, 1, 9])
        .map(|(i, _)| i + 6)
        .collect();
    cuts.push(file.len());
    let mut next = Instant::now();
    loop {
        for w in cuts.windows(2) {
            next += Duration::from_micros(16_667);
            let now = Instant::now();
            if next > now {
                std::thread::sleep(next - now);
            }
            if s.write_all(&file[w[0]..w[1]]).is_err() {
                return;
            }
        }
    }
}

fn session(mut s: TcpStream) {
    let mut h = [0u8; 16];
    if s.read_exact(&mut h).is_err() {
        return;
    }
    let len = u32::from_le_bytes(h[0..4].try_into().unwrap()) as usize;
    let tag = u32::from_le_bytes(h[12..16].try_into().unwrap());
    let mut body = vec![0u8; len - 16];
    if s.read_exact(&mut body).is_err() {
        return;
    }
    let b = String::from_utf8_lossy(&body).into_owned();
    if b.contains("<string>ListDevices</string>") {
        reply(
            &mut s,
            "<key>DeviceList</key><array><dict><key>DeviceID</key><integer>7</integer><key>MessageType</key><string>Attached</string><key>Properties</key><dict><key>ConnectionType</key><string>USB</string><key>DeviceID</key><integer>7</integer><key>SerialNumber</key><string>FAKE-UDID</string></dict></dict></array>",
            tag,
        );
    } else if b.contains("<string>Listen</string>") {
        reply(
            &mut s,
            "<key>MessageType</key><string>Result</string><key>Number</key><integer>0</integer>",
            tag,
        );
        let mut sink = [0u8; 256];
        while matches!(s.read(&mut sink), Ok(n) if n > 0) {}
    } else if b.contains("<string>Connect</string>") {
        // the app's own ports are gone: everything rides the data link
        reply(
            &mut s,
            "<key>MessageType</key><string>Result</string><key>Number</key><integer>3</integer>",
            tag,
        );
    }
}

/// `hold`: the app is open but its camera is off, so the sideband gets no Hello.
fn camera_service(file: Vec<u8>, hold: Arc<AtomicBool>) {
    let phone = datalink::testing::FakePhone::start().expect("the fake phone's link");
    let mut svc = phone.serve(camera_windows::link::SERVICE);
    std::thread::spawn(move || loop {
        // None: a later start() took the service over
        let Some(a) = svc.accept(Duration::from_secs(3600)) else { return };
        let realtime = a.priority == datalink::Priority::Realtime;
        // blocking pipe, not into_tcp: the phone test's socket check allows no extra sockets
        let mut s = a.into_blocking();
        let f = file.clone();
        let hold = hold.clone();
        std::thread::spawn(move || {
            if realtime {
                return video(s, f);
            }
            while hold.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = s.write_all(&hello());
            let mut sink = [0u8; 256];
            while matches!(s.read(&mut sink), Ok(n) if n > 0) {}
        });
    });
}

/// Returns the AMDS fake's port. `hold` keeps the camera off (no Hello) while set.
pub fn start(file: Vec<u8>, hold: Arc<AtomicBool>) -> u16 {
    camera_service(file, hold);
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            std::thread::spawn(move || session(s));
        }
    });
    port
}
