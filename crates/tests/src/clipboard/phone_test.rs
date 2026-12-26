//! The clipboard guided phone test: drives the real iPhone; saves and restores the Windows clipboard.

use std::io::{BufRead, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
// the `windows` crate (0.62), under the name the tests crate gives it
use windows_mic as windows;

use clipboard_windows::app::controller::{AppCore, RunState};
use clipboard_windows::app::platform;
use clipboard_windows::clip::adapter::WindowsClipboardAdapter;
use clipboard_windows::clip::capture::CaptureOptions;
use clipboard_windows::clip::restore_plan::RestoreOptions;
use clipboard_windows::core::*;

pub const CONTROL_PORT: u16 = 47432;

/// Where the tester's lines go: the window's line sink, or stdout when None.
pub type LineSink = Arc<dyn Fn(&str) + Send + Sync>;

fn emit(sink: &Option<LineSink>, line: &str) {
    match sink {
        Some(s) => s(line),
        None => println!("{line}"),
    }
}

/// A prompt or the QR: no newline of its own on stdout.
fn emit_part(sink: &Option<LineSink>, text: &str) {
    match sink {
        Some(s) => s(text.trim_end_matches('\n')),
        None => {
            print!("{text}");
            let _ = std::io::stdout().flush();
        }
    }
}

pub struct PhoneTestOptions {
    pub step: Option<u32>,
    pub from: Option<u32>,
    pub non_interactive: bool,
    pub json: bool,
    pub preflight_only: bool,
    pub usbmux: Option<SocketAddr>,
    pub report_dir: Option<PathBuf>,
    pub imaging_dir: Option<PathBuf>,
    pub instance_name: String,
    /// Lines go here instead of stdout.
    pub sink: Option<LineSink>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Pass,
    Fail(String),
    Skip(String),
}

impl Outcome {
    fn word(&self) -> &'static str {
        match self {
            Outcome::Pass => "PASS",
            Outcome::Fail(_) => "FAIL",
            Outcome::Skip(_) => "SKIP",
        }
    }
    fn hint(&self) -> &str {
        match self {
            Outcome::Pass => "",
            Outcome::Fail(h) | Outcome::Skip(h) => h,
        }
    }
}

struct StepResult {
    n: u32,
    name: String,
    outcome: Outcome,
    measured: Value,
}

pub struct Check {
    pub id: &'static str,
    pub install: bool,
    pub ok: bool,
    pub detail: String,
}

pub const STEPS: [(u32, &str, bool); 15] = [
    (1, "Pairing code present", false),
    (2, "Wired: phone reaches the PC (bridge status)", false),
    (3, "Wired PC to phone: text", false),
    (4, "Wired PC to phone: HTML and RTF", false),
    (5, "Wired PC to phone: image", false),
    (6, "Wired PC to phone: file", false),
    (7, "Wired phone to PC: text", false),
    (8, "Wired phone to PC: HTML", false),
    (9, "Wired phone to PC: image", false),
    (10, "Wired phone to PC: file", false),
    (11, "Set Clipboard action with rich text", true),
    (12, "Wireless: phone reaches the PC", false),
    (13, "Wireless phone to PC and PC to phone: text", false),
    (14, "Status", false),
    (15, "Clean stop", false),
];

pub async fn preflight(usbmux: Option<SocketAddr>, imaging_dir: Option<PathBuf>, instance_name: &str) -> Vec<Check> {
    let mut out = Vec::new();
    let dir = imaging_dir.unwrap_or_else(clipboard_windows::app::cbpng::default_directory);
    let dll = dir.join("cbpng.dll");
    let vips = dir.join("libvips-42.dll");
    let modules = dir.join("vips-modules-8.18");
    let bundle_ok = dll.exists() && vips.exists() && modules.is_dir();
    out.push(Check {
        id: "cbpng-bundle",
        install: true,
        ok: bundle_ok,
        detail: if bundle_ok {
            format!("image converter bundle in {}", dir.display())
        } else {
            "image converter bundle missing next to the exe. Run Set up".into()
        },
    });
    let paths = clipboard_windows::app::paths();
    let data_ok = paths.roaming_dir.is_dir() && paths.local_dir.join("logs").is_dir();
    out.push(Check {
        id: "data-dirs",
        install: true,
        ok: data_ok,
        detail: if data_ok {
            "settings and data folders exist".into()
        } else {
            "the Tetherly clipboard settings and data folders are missing. Run Set up".into()
        },
    });
    let ep = usbmux.unwrap_or_else(clipboard_windows::usbmux::client::default_endpoint);
    let mux_up = tokio::time::timeout(Duration::from_millis(700), tokio::net::TcpStream::connect(ep)).await.is_ok_and(|r| r.is_ok());
    let apple = if usbmux.is_none() { Some(platform::check_apple().await) } else { None };
    let apple_installed = mux_up || apple.is_some_and(|a| a.state != platform::AppleSupportState::Missing);
    out.push(Check {
        id: "apple-device-support",
        install: true,
        ok: apple_installed,
        detail: if apple_installed {
            "Apple device support is installed".into()
        } else {
            "Apple device support is not installed. Install Apple Devices from the Microsoft Store".into()
        },
    });
    out.push(Check {
        id: "usbmux",
        install: false,
        ok: mux_up,
        detail: if mux_up {
            "csmuxd answers on 127.0.0.1:27016".into()
        } else {
            "usbmux does not answer. Open Apple Devices once, or restart the PC".into()
        },
    });
    let devices =
        if mux_up { clipboard_windows::usbmux::client::new_client(Some(ep)).list_devices().await.unwrap_or_default().into_iter().filter(|d| d.is_usb()).count() } else { 0 };
    out.push(Check {
        id: "phone",
        install: false,
        ok: devices > 0,
        detail: if devices > 0 {
            format!("{devices} iPhone attached over USB")
        } else {
            "no iPhone over USB. Plug it in and unlock it; if it is attached to WSL, detach it there first".into()
        },
    });
    let app = if devices > 0 { phone_http(Some(ep), "GET", "/healthz", &[], None, Duration::from_secs(3)).await.ok() } else { None };
    let app_ok = app.as_ref().is_some_and(|r| r.0 == 200);
    out.push(Check {
        id: "phone-app",
        install: false,
        ok: app_ok,
        detail: if app_ok {
            "the Tetherly app answers on the phone".into()
        } else {
            "the Tetherly app does not answer. Open Tetherly on the phone".into()
        },
    });
    let single = platform::SingleInstance::acquire(instance_name);
    out.push(Check {
        id: "tray-stopped",
        install: false,
        ok: single.is_first,
        detail: if single.is_first {
            "no other clipboard instance is running".into()
        } else {
            "another clipboard instance is running. Stop it first (stop the other clipboard run)".into()
        },
    });
    out
}

/// Brings the cable transport up, as the app's onboarding does, unless a transport is up
/// already (the loopback fake phone in the host-only test).
async fn link_up() -> Result<(), String> {
    if datalink::Link::global().active().is_some() {
        return Ok(());
    }
    datalink::setup::connect_wired().await.map(|_| ())
}

/// The app's control API (loopback on the phone, reached over usbmux); not the clipboard data path.
pub async fn phone_http(
    usbmux: Option<SocketAddr>,
    method: &str,
    path: &str,
    body: &[u8],
    ctype: Option<&str>,
    timeout: Duration,
) -> CbResult<(u16, Vec<u8>)> {
    let client = clipboard_windows::usbmux::client::new_client(usbmux);
    let dev = client.list_devices().await?.into_iter().find(|d| d.is_usb()).ok_or_else(|| CbError::Other("no USB iPhone".into()))?;
    let (n, s) = client.connect(dev.device_id, CONTROL_PORT).await?;
    let mut s = s.ok_or_else(|| CbError::Other(format!("phone port {CONTROL_PORT} refused ({n})")))?;
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
    if !body.is_empty() || method != "GET" {
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    if let Some(c) = ctype {
        req.push_str(&format!("Content-Type: {c}\r\n"));
    }
    req.push_str("\r\n");
    let fut = async {
        s.write_all(req.as_bytes()).await?;
        s.write_all(body).await?;
        let mut buf = Vec::new();
        s.read_to_end(&mut buf).await?;
        Ok::<_, std::io::Error>(buf)
    };
    let buf = tokio::time::timeout(timeout, fut).await.map_err(|_| CbError::Timeout("phone did not answer".into()))??;
    let split = buf.windows(4).position(|w| w == b"\r\n\r\n").ok_or_else(|| CbError::Other("no HTTP reply".into()))?;
    let head = String::from_utf8_lossy(&buf[..split]).into_owned();
    let status: u16 = head.split(' ').nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    let mut b = buf[split + 4..].to_vec();
    if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
        let mut out = Vec::new();
        let mut i = 0;
        while let Some(e) = b[i..].windows(2).position(|w| w == b"\r\n").map(|e| e + i) {
            let n = usize::from_str_radix(std::str::from_utf8(&b[i..e]).unwrap_or("0").trim(), 16).unwrap_or(0);
            if n == 0 || e + 2 + n > b.len() {
                break;
            }
            out.extend_from_slice(&b[e + 2..e + 2 + n]);
            i = e + 2 + n + 2;
        }
        b = out;
    }
    Ok((status, b))
}

type Part<'a> = (&'a str, Option<&'a str>, Option<&'a str>, &'a [u8]);

fn multipart(parts: &[Part]) -> (String, Vec<u8>) {
    let b = format!("----cbtest{}", &new_guid_hex()[..12]);
    let mut out = Vec::new();
    for (name, file, ct, data) in parts {
        out.extend_from_slice(format!("--{b}\r\nContent-Disposition: form-data; name=\"{name}\"").as_bytes());
        if let Some(f) = file {
            out.extend_from_slice(format!("; filename=\"{f}\"").as_bytes());
        }
        out.extend_from_slice(b"\r\n");
        if let Some(c) = ct {
            out.extend_from_slice(format!("Content-Type: {c}\r\n").as_bytes());
        }
        out.extend_from_slice(b"\r\n");
        out.extend_from_slice(data);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(format!("--{b}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={b}"), out)
}

fn utf16z(s: &str) -> Vec<u8> {
    let mut v: Vec<u8> = s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    v.extend_from_slice(&[0, 0]);
    v
}

fn test_png() -> Vec<u8> {
    let mut rgba = Vec::new();
    for i in 0..(24 * 16u32) {
        rgba.extend_from_slice(&[(i * 7) as u8, (i * 3) as u8, 160, 255]);
    }
    clipboard_windows::clip::image::png_encode(&rgba, 24, 16, false)
}

struct Tester {
    o: PhoneTestOptions,
    core: Option<Arc<AppCore>>,
    clip: Option<WindowsClipboardAdapter>,
    saved: Option<ClipContent>,
    preflight_ok: bool,
    phone_ok: bool,
    results: Vec<StepResult>,
    started: Instant,
}

impl Tester {
    fn say(&self, line: &str) {
        if !self.o.json {
            emit(&self.o.sink, line);
        }
    }

    fn ask(&self, q: &str) -> Option<bool> {
        if self.o.non_interactive {
            return None;
        }
        emit_part(&self.o.sink, &format!("{q} [y/n] "));
        let mut l = String::new();
        std::io::stdin().lock().read_line(&mut l).ok()?;
        Some(l.trim().eq_ignore_ascii_case("y") || l.trim().eq_ignore_ascii_case("yes"))
    }

    fn wait_enter(&self, prompt: &str) {
        emit_part(&self.o.sink, &format!("{prompt} Press Enter when done. "));
        let mut l = String::new();
        let _ = std::io::stdin().lock().read_line(&mut l);
    }

    fn record(&mut self, n: u32, name: &str, outcome: Outcome, measured: Value) {
        if self.o.json {
            emit(&self.o.sink, &json!({"step": n, "name": name, "result": outcome.word(), "hint": outcome.hint(), "measured": measured}).to_string());
        } else {
            let tail = if outcome.hint().is_empty() { String::new() } else { format!(": {}", outcome.hint()) };
            emit(&self.o.sink, &format!("  {}{tail}", outcome.word()));
        }
        self.results.push(StepResult { n, name: name.into(), outcome, measured });
    }

    fn clip(&self) -> &WindowsClipboardAdapter {
        self.clip.as_ref().unwrap()
    }

    async fn put(&self, c: ClipContent) -> CbResult<()> {
        self.clip().restore_content(c).await.map(|_| ())
    }

    async fn phone_json(&self, method: &str, path: &str, body: &[u8], ctype: Option<&str>) -> CbResult<(Value, u128)> {
        let t = Instant::now();
        let (status, b) = phone_http(self.o.usbmux, method, path, body, ctype, Duration::from_secs(20)).await?;
        let v: Value = serde_json::from_slice(&b).map_err(|_| CbError::Other(format!("phone answered HTTP {status} without JSON")))?;
        Ok((v, t.elapsed().as_millis()))
    }

    async fn receive_item(&self, path: &str) -> CbResult<Vec<u8>> {
        let (s, b) = phone_http(self.o.usbmux, "GET", path, &[], None, Duration::from_secs(20)).await?;
        if s != 200 {
            return Err(CbError::Other(format!("item download HTTP {s}")));
        }
        Ok(b)
    }

    async fn capture(&self) -> CbResult<ClipContent> {
        Ok(self.clip().capture().await?.content)
    }

    async fn run_step(&mut self, n: u32) -> (Outcome, Value) {
        if n != 1 && n != 14 && n != 15 && !self.phone_ok {
            return (Outcome::Skip("preflight failed, see above".into()), json!({}));
        }
        match n {
            1 => self.step_pairing().await,
            2 => self.step_status(BridgeMode::Wired).await,
            3 => {
                let text = "Tetherly phone test ✓ 1\r\nline two";
                let c = ClipContent::new(vec![ClipItem::single(ClipRepresentation::from_text(text, uti::PLAIN_TEXT, false))]);
                self.pc_to_phone(c, "text", text.as_bytes().to_vec()).await
            }
            4 => self.step_pc_rich().await,
            5 => {
                let png = test_png();
                let c = ClipContent::new(vec![ClipItem::single(ClipRepresentation::from_bytes(uti::PNG, png.clone(), None, None, false))]);
                self.pc_to_phone(c, "image", png).await
            }
            6 => {
                let data: Vec<u8> = (0..300 * 1024u32).map(|i| (i * 13 % 251) as u8).collect();
                let c = ClipContent::new(vec![ClipItem::single(ClipRepresentation::from_bytes(
                    "com.adobe.pdf",
                    data.clone(),
                    Some("phone test.pdf".into()),
                    None,
                    false,
                ))]);
                self.pc_to_phone(c, "file", data).await
            }
            7 => {
                let text = "Sent from the phone test ✓";
                let (ct, body) = multipart(&[("text", None, None, text.as_bytes())]);
                let r = self.phone_to_pc(&ct, &body).await;
                self.verify_pc(r, |c| {
                    let e = win_std(c, 13).ok_or("CF_UNICODETEXT missing")?;
                    (e == utf16z(text)).then_some(()).ok_or("text bytes differ")
                })
                .await
            }
            8 => {
                let html = "<p>Phone <b>bold</b> ✓</p>";
                let (ct, body) = multipart(&[("file", None, Some("text/html"), html.as_bytes())]);
                let r = self.phone_to_pc(&ct, &body).await;
                self.verify_pc(r, |c| {
                    let e = win_reg(c, "HTML Format").ok_or("HTML Format missing")?;
                    (clipboard_windows::clip::shell::extract_fragment(&e).as_deref() == Some(html.as_bytes())).then_some(()).ok_or("HTML fragment differs")
                })
                .await
            }
            9 => {
                let png = test_png();
                let (ct, body) = multipart(&[("file", Some("photo.png"), Some("image/png"), &png)]);
                let r = self.phone_to_pc(&ct, &body).await;
                self.verify_pc(r, |c| {
                    let e = win_reg(c, "PNG").ok_or("PNG format missing")?;
                    if e != png {
                        return Err("PNG bytes differ");
                    }
                    win_std(c, 8).map(|_| ()).ok_or("CF_DIB missing")
                })
                .await
            }
            10 => {
                let data: Vec<u8> = (0..200 * 1024u32).map(|i| (i * 31 % 253) as u8).collect();
                let (ct, body) = multipart(&[("file", Some("phone test.pdf"), Some("application/pdf"), &data)]);
                let r = self.phone_to_pc(&ct, &body).await;
                self.verify_pc(r, |c| {
                    let drop = win_std(c, 15).ok_or("CF_HDROP missing")?;
                    let paths = clipboard_windows::clip::shell::parse_drop_files(&drop);
                    let p = paths.first().ok_or("no file in CF_HDROP")?;
                    if paths.len() != 1 {
                        return Err("more than one file in CF_HDROP");
                    }
                    // exact name: a file left by an earlier run must not make this one "phone test (2).pdf"
                    if std::path::Path::new(p).file_name().and_then(|n| n.to_str()) != Some("phone test.pdf") {
                        return Err("file name differs");
                    }
                    (std::fs::read(p).ok().as_deref() == Some(&data[..])).then_some(()).ok_or("file bytes differ")
                })
                .await
            }
            11 => self.step_universal_send().await,
            12 | 13 => self.step_wireless(n).await,
            14 => self.step_state(),
            15 => self.step_stop().await,
            _ => (Outcome::Skip("no such step".into()), json!({})),
        }
    }

    async fn step_pairing(&mut self) -> (Outcome, Value) {
        let core = self.core.clone().unwrap();
        if core.controller.token().is_some() {
            return (Outcome::Pass, json!({"paired": core.controller.state().pairing == clipboard_windows::app::controller::PairingState::Paired}));
        }
        if self.o.non_interactive {
            return (Outcome::Skip("no pairing code; wired works without it, wireless steps will skip. Run clipboard pair".into()), json!({}));
        }
        let url = core.build_pairing_url().to_url();
        if let Some(q) = platform::qr_terminal(&url) {
            emit_part(&self.o.sink, &q);
        }
        emit(&self.o.sink, "Scan this code in the Tetherly app on the phone (Pair with a PC).");
        match self.ask("Did the app show the PC as paired?") {
            Some(true) => (Outcome::Pass, json!({})),
            _ => (Outcome::Fail("pairing not confirmed. Run clipboard pair and scan again".into()), json!({})),
        }
    }

    async fn step_status(&self, mode: BridgeMode) -> (Outcome, Value) {
        match self.phone_json("GET", "/bridge-status", &[], None).await {
            Err(e) => (Outcome::Fail(format!("phone app call failed: {e}")), json!({})),
            Ok((v, ms)) => {
                let m = json!({"ms": ms, "mode": v["mode"], "reachable": v["reachable"]});
                if v["reachable"] != true {
                    return (Outcome::Fail(format!("phone says {}", v["message"].as_str().unwrap_or("PC not reachable"))), m);
                }
                if v["mode"] != mode.wire_name() {
                    return (Outcome::Fail(format!("phone reached the PC in {} mode", v["mode"])), m);
                }
                // measured 34 ms; the phone's own probe window is 500 ms per mode
                if ms > 1500 {
                    return (Outcome::Fail(format!("took {ms} ms, expected under 1500 ms")), m);
                }
                (Outcome::Pass, m)
            }
        }
    }

    async fn pc_to_phone(&self, c: ClipContent, kind: &str, expect: Vec<u8>) -> (Outcome, Value) {
        if let Err(e) = self.put(c).await {
            return (Outcome::Fail(format!("could not set the Windows clipboard: {e}")), json!({}));
        }
        let (v, ms) = match self.phone_json("POST", "/receive", &[], None).await {
            Ok(x) => x,
            Err(e) => return (Outcome::Fail(format!("phone app call failed: {e}")), json!({})),
        };
        let mut m = json!({"ms": ms, "status": v["status"]});
        match v["status"].as_str() {
            Some("ready") => {}
            Some("needs_foreground") => {
                return (Outcome::Skip("the phone wants the foreground path (setting keep Windows formats is always); bytes not checked".into()), m);
            }
            _ => return (Outcome::Fail(format!("phone says {}", v["message"].as_str().unwrap_or("unexpected reply"))), m),
        }
        let Some(item) = v["items"].as_array().and_then(|a| a.iter().find(|i| i["kind"] == kind)) else {
            return (Outcome::Fail(format!("no {kind} item in the phone's reply")), m);
        };
        let path = item["url"]
            .as_str()
            .and_then(|u| u.find("/receive/").map(|i| u[i..].to_string()))
            .unwrap_or_else(|| format!("/receive/item/{}", item["index"]));
        match self.receive_item(&path).await {
            Err(e) => (Outcome::Fail(format!("item download failed: {e}")), m),
            Ok(b) => {
                m["bytes"] = json!(b.len());
                if b == expect { (Outcome::Pass, m) } else { (Outcome::Fail("bytes on the phone differ from the PC clipboard".into()), m) }
            }
        }
    }

    async fn step_pc_rich(&self) -> (Outcome, Value) {
        let c = ClipContent::new(vec![ClipItem::new(vec![
            ClipRepresentation::from_text("<p>PC <b>bold</b> ✓</p>", uti::HTML, false),
            ClipRepresentation::from_bytes(uti::RTF, br"{\rtf1\ansi PC {\b bold}\par}".to_vec(), None, None, false),
            ClipRepresentation::from_text("PC bold ✓", uti::PLAIN_TEXT, false),
        ])]);
        if let Err(e) = self.put(c).await {
            return (Outcome::Fail(format!("could not set the Windows clipboard: {e}")), json!({}));
        }
        let (v, ms) = match self.phone_json("POST", "/receive", &[], None).await {
            Ok(x) => x,
            Err(e) => return (Outcome::Fail(format!("phone app call failed: {e}")), json!({})),
        };
        let m = json!({"ms": ms, "status": v["status"]});
        // rich text has several native reps, so the manifest asks for the foreground path
        if v["status"] != "needs_foreground" {
            return (Outcome::Fail(format!("expected needs_foreground, phone said {}", v["status"])), m);
        }
        if self.o.non_interactive {
            return (Outcome::Pass, m);
        }
        emit(&self.o.sink, "Rich text (PC bold) is on the Windows clipboard. On the phone, run Tetherly's Get Clipboard action,");
        emit(&self.o.sink, "then paste into Notes.");
        match self.ask("Does Notes show \"PC bold\" with bold formatting?") {
            Some(true) => (Outcome::Pass, m),
            _ => (Outcome::Fail("rich text did not arrive formatted; check the Get Clipboard action and the app's result card".into()), m),
        }
    }

    async fn phone_to_pc(&self, ct: &str, body: &[u8]) -> Result<(Value, u128), String> {
        let (v, ms) = self.phone_json("POST", "/send", body, Some(ct)).await.map_err(|e| format!("phone app call failed: {e}"))?;
        if v["status"] != "sent" {
            return Err(format!("phone says {}", v["message"].as_str().unwrap_or(v["status"].as_str().unwrap_or("unexpected reply"))));
        }
        if v["mode"] != "wired" && v["mode"] != "wireless" {
            return Err("phone did not say which transport it used".into());
        }
        Ok((v, ms))
    }

    async fn verify_pc(&self, r: Result<(Value, u128), String>, check: impl Fn(&ClipContent) -> Result<(), &'static str>) -> (Outcome, Value) {
        let (v, ms) = match r {
            Ok(x) => x,
            Err(h) => return (Outcome::Fail(h), json!({})),
        };
        let m = json!({"ms": ms, "mode": v["mode"], "phone_ms": v["ms"]});
        match self.capture().await {
            Err(e) => (Outcome::Fail(format!("could not read the Windows clipboard: {e}")), m),
            Ok(c) => match check(&c) {
                Ok(()) => (Outcome::Pass, m),
                Err(h) => (Outcome::Fail(h.into()), m),
            },
        }
    }

    async fn step_universal_send(&self) -> (Outcome, Value) {
        if self.o.non_interactive {
            return (Outcome::Skip("needs a person (action on the phone)".into()), json!({}));
        }
        let before = unsafe { windows::Win32::System::DataExchange::GetClipboardSequenceNumber() };
        self.wait_enter("On the phone, copy a word in bold from Notes, then run Tetherly's Set Clipboard action.");
        let deadline = Instant::now() + Duration::from_secs(30);
        while unsafe { windows::Win32::System::DataExchange::GetClipboardSequenceNumber() } == before && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let c = match self.capture().await {
            Ok(c) => c,
            Err(e) => return (Outcome::Fail(format!("could not read the Windows clipboard: {e}")), json!({})),
        };
        let has_html = win_reg(&c, "HTML Format").is_some();
        let has_rtf = win_reg(&c, "Rich Text Format").is_some();
        let m = json!({"html": has_html, "rtf": has_rtf});
        if has_html || has_rtf {
            (Outcome::Pass, m)
        } else {
            (Outcome::Fail("no HTML or RTF on the Windows clipboard; check the Set Clipboard action's result".into()), m)
        }
    }

    async fn step_wireless(&mut self, n: u32) -> (Outcome, Value) {
        let core = self.core.clone().unwrap();
        let s = core.settings();
        if s.lan_interface.is_none() || core.controller.token().is_none() {
            return (Outcome::Skip("wireless is not set up (no network interface chosen or no pairing)".into()), json!({}));
        }
        if core.pairing_host().is_loopback() {
            return (Outcome::Skip("the chosen network interface is not up".into()), json!({}));
        }
        core.controller.set_mode(BridgeMode::Wireless).await;
        let r = if core.controller.state().run_state != RunState::Running {
            (Outcome::Fail("the wireless server did not start; the port may be in use".into()), json!({}))
        } else if n == 12 {
            let (o, m) = self.step_status(BridgeMode::Wireless).await;
            match o {
                Outcome::Fail(h) => {
                    (Outcome::Fail(format!("{h}. Check the firewall rule (Set up with the firewall option) and that the network has no client isolation")), m)
                }
                o => (o, m),
            }
        } else {
            let text = "Wireless phone test ✓";
            let (ct, body) = multipart(&[("text", None, None, text.as_bytes())]);
            let r = self.phone_to_pc(&ct, &body).await;
            let (o, m) = self.verify_pc(r, |c| win_std(c, 13).filter(|e| *e == utf16z(text)).map(|_| ()).ok_or("text did not arrive")).await;
            if o != Outcome::Pass {
                (o, m)
            } else {
                let back = "Wireless PC test ✓";
                let c = ClipContent::new(vec![ClipItem::single(ClipRepresentation::from_text(back, uti::PLAIN_TEXT, false))]);
                self.pc_to_phone(c, "text", back.as_bytes().to_vec()).await
            }
        };
        core.controller.set_mode(BridgeMode::Wired).await;
        r
    }

    fn step_state(&self) -> (Outcome, Value) {
        let Some(core) = &self.core else { return (Outcome::Skip("not started".into()), json!({})) };
        let st = core.controller.state();
        let m = json!({"mode": st.mode.wire_name(), "run_state": format!("{:?}", st.run_state)});
        if !self.phone_ok {
            return (Outcome::Skip("preflight failed, the transport was not started".into()), m);
        }
        if st.run_state == RunState::Running && st.mode == BridgeMode::Wired {
            (Outcome::Pass, m)
        } else {
            (Outcome::Fail(format!("transport is {:?}", st.run_state)), m)
        }
    }

    async fn step_stop(&mut self) -> (Outcome, Value) {
        let t = Instant::now();
        let mut hint = None;
        if let Some(core) = self.core.take() {
            if tokio::time::timeout(Duration::from_secs(5), core.controller.dispose()).await.is_err() {
                hint = Some("services did not stop within 5 s".to_string());
            }
            core.factory.dispose();
            if core.controller.is_service_running(BridgeMode::Wired) || core.controller.is_service_running(BridgeMode::Wireless) {
                hint = Some("a transport is still running".into());
            }
        }
        if let Some(saved) = self.saved.take() {
            match self.clip().restore_content(saved).await {
                Ok(r) if r.mismatches.iter().any(|m| m != "verify: clipboard busy") => {
                    hint = Some("your clipboard was put back with differences".into())
                }
                Err(_) => hint = Some("could not put your clipboard back".into()),
                _ => {}
            }
        }
        let m = json!({"ms": t.elapsed().as_millis()});
        match hint {
            None => (Outcome::Pass, m),
            Some(h) => (Outcome::Fail(h), m),
        }
    }
}

fn win_entry<'a>(c: &'a ClipContent, f: impl Fn(&WinFormatDescriptor) -> bool) -> Option<Vec<u8>> {
    let r: &'a ClipRepresentation = c
        .items
        .first()?
        .reps
        .iter()
        .find(|r| r.descriptor.as_ref().is_some_and(|d| d.source == WinFormatSource::Clipboard && d.status == WinEntryStatus::Ok && f(d)))?;
    r.read_all().ok().map(|b| b.to_vec())
}

fn win_std(c: &ClipContent, id: u32) -> Option<Vec<u8>> {
    win_entry(c, |d| d.kind == WinFormatKind::Standard && d.format_id == id)
}

fn win_reg(c: &ClipContent, name: &str) -> Option<Vec<u8>> {
    win_entry(c, |d| d.kind == WinFormatKind::Registered && d.name == name)
}

pub fn report_dir() -> PathBuf {
    let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    local.join("Tetherly").join("phone-test")
}

pub async fn run(o: PhoneTestOptions) -> i32 {
    let checks = preflight(o.usbmux, o.imaging_dir.clone(), &o.instance_name).await;
    if o.preflight_only {
        for c in &checks {
            if o.json {
                emit(&o.sink, &json!({"check": c.id, "install": c.install, "ok": c.ok, "detail": c.detail}).to_string());
            } else {
                emit(&o.sink, &format!("{:<8} {:<22} {}", if c.ok { "ok" } else { "missing" }, c.id, c.detail));
            }
        }
        return if checks.iter().all(|c| c.ok) { 0 } else { 1 };
    }
    let mut t = Tester { o, core: None, clip: None, saved: None, preflight_ok: false, phone_ok: false, results: Vec::new(), started: Instant::now() };
    t.say("Tetherly clipboard phone test. It drives the Tetherly app on the phone through the cable, puts test content on");
    t.say("the Windows clipboard and puts yours back at the end.");
    t.say("");
    t.say("Preflight:");
    for c in &checks {
        if t.o.json {
            emit(&t.o.sink, &json!({"check": c.id, "install": c.install, "ok": c.ok, "detail": c.detail}).to_string());
        } else {
            emit(&t.o.sink, &format!("  {:<8} {}", if c.ok { "ok" } else { "missing" }, c.detail));
        }
    }
    t.preflight_ok = checks.iter().all(|c| c.ok);
    t.phone_ok = t.preflight_ok;
    let pre_hint = checks.iter().find(|c| !c.ok).map(|c| c.detail.clone()).unwrap_or_default();
    t.results.push(StepResult {
        n: 0,
        name: "Preflight".into(),
        outcome: if t.preflight_ok { Outcome::Pass } else { Outcome::Fail(pre_hint) },
        measured: Value::Object(checks.iter().map(|c| (c.id.to_string(), json!(c.ok))).collect()),
    });

    let single = platform::SingleInstance::acquire(&t.o.instance_name);
    if t.phone_ok && single.is_first {
        let core = clipboard_windows::app::open_core(None, t.o.imaging_dir.clone(), None);
        core.controller.set_mode(BridgeMode::Wired).await;
        // sessions ride the data link (service "clipboard"); this process has its own link
        if let Err(e) = link_up().await {
            t.say(&format!("The data link did not come up on the cable: {e}"));
            t.phone_ok = false;
        }
        core.start().await;
        if core.controller.state().run_state != RunState::Running {
            t.phone_ok = false;
        }
        t.core = Some(core);
        match WindowsClipboardAdapter::new(CaptureOptions::default(), RestoreOptions::default(), None) {
            Ok(a) => {
                t.saved = a.capture().await.ok().map(|r| r.content);
                t.clip = Some(a);
            }
            Err(_) => t.phone_ok = false,
        }
    } else if t.phone_ok {
        t.phone_ok = false;
    }
    if t.core.is_none() {
        t.core = Some(clipboard_windows::app::open_core(None, t.o.imaging_dir.clone(), None));
    }

    let first = t.o.step.or(t.o.from).unwrap_or(1);
    for (n, name, human) in STEPS {
        if n < first || t.o.step.is_some_and(|s| s != n) {
            continue;
        }
        if !t.o.json {
            emit(&t.o.sink, "");
            emit(&t.o.sink, &format!("Step {n}. {name}"));
        }
        let (outcome, measured) =
            if human && t.o.non_interactive { (Outcome::Skip("needs a person".into()), json!({})) } else { t.run_step(n).await };
        t.record(n, name, outcome, measured);
    }
    if t.core.is_some() && t.results.iter().all(|r| r.n != 15) {
        let _ = t.step_stop().await;
    }
    if let Some(a) = t.clip.take() {
        a.dispose();
    }
    drop(single);

    let failed = t.results.iter().filter(|r| matches!(r.outcome, Outcome::Fail(_))).count();
    if !t.o.json {
        emit(&t.o.sink, "");
        emit(&t.o.sink, &format!("{:<4} {:<46} {:<5} hint", "step", "name", "result"));
        for r in &t.results {
            emit(&t.o.sink, &format!("{:<4} {:<46} {:<5} {}", r.n, r.name, r.outcome.word(), r.outcome.hint()));
        }
    }
    let dir = t.o.report_dir.clone().unwrap_or_else(report_dir);
    let file = dir.join(format!("clipboard-{}.json", chrono::Local::now().format("%Y%m%d-%H%M%S")));
    let report = json!({
        "feature": "clipboard",
        "started": chrono::Local::now().to_rfc3339(),
        "elapsed_ms": t.started.elapsed().as_millis(),
        "steps": t.results.iter().map(|r| json!({"step": r.n, "name": r.name, "result": r.outcome.word(), "hint": r.outcome.hint(), "measured": r.measured})).collect::<Vec<_>>(),
    });
    let written = std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&file, serde_json::to_vec_pretty(&report).unwrap()));
    if t.o.json {
        emit(&t.o.sink, &json!({"report": file.to_string_lossy(), "failed": failed}).to_string());
    } else if written.is_ok() {
        emit(&t.o.sink, &format!("Report: {}", file.display()));
    }
    if failed == 0 { 0 } else { 1 }
}
