//! The phone tester offline: a fake usbmuxd for the app's control API, the data link's fake phone
//! for the clipboard channel, and a fake iOS app; touches and restores the real clipboard.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tetherly_tests::clipboard::phone_test::{PhoneTestOptions, run};
use clipboard_windows::core::*;
use clipboard_windows::http::mapping;
use clipboard_windows::usbmux::client::{PValue, encode_message, get_int, get_string, read_message, swap_port};
use datalink::testing::{FakePhone, Service};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

async fn fake_mux(control: u16) -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (mut s, _) = l.accept().await.unwrap();
            tokio::spawn(async move {
                let Ok(Some((m, tag))) = read_message(&mut s).await else { return };
                let result = |n: i64| vec![("MessageType".into(), PValue::Str("Result".into())), ("Number".into(), PValue::Int(n))];
                let dev = |extra: Vec<(String, PValue)>| {
                    let mut v = extra;
                    v.push(("DeviceID".into(), PValue::Int(7)));
                    v.push(("Properties".into(), PValue::Dict(vec![("ConnectionType".into(), PValue::Str("USB".into()))])));
                    v
                };
                match get_string(&m, "MessageType") {
                    Some("Listen") => {
                        s.write_all(&encode_message(result(0), tag)).await.unwrap();
                        s.write_all(&encode_message(dev(vec![("MessageType".into(), PValue::Str("Attached".into()))]), 0)).await.unwrap();
                        let mut b = [0u8; 16];
                        let _ = s.read(&mut b).await;
                    }
                    Some("ListDevices") => {
                        let r = vec![("DeviceList".into(), PValue::Array(vec![PValue::Dict(dev(vec![]))]))];
                        s.write_all(&encode_message(r, tag)).await.unwrap();
                    }
                    Some("Connect") => {
                        // only the control API; sessions ride the data link
                        let target = match swap_port(get_int(&m, "PortNumber").unwrap() as u16) {
                            47432 => control,
                            _ => 1,
                        };
                        match TcpStream::connect(("127.0.0.1", target)).await {
                            Ok(mut up) => {
                                s.write_all(&encode_message(result(0), tag)).await.unwrap();
                                let _ = tokio::io::copy_bidirectional(&mut s, &mut up).await;
                            }
                            Err(_) => {
                                let _ = s.write_all(&encode_message(result(3), tag)).await;
                            }
                        }
                    }
                    _ => {}
                }
            });
        }
    });
    addr
}

async fn wired_run(svc: &tokio::sync::Mutex<Service>, intent: u8, send: Option<ClipContent>) -> CbResult<(Option<ClipContent>, Option<BridgeStatus>)> {
    let a = tokio::time::timeout(Duration::from_secs(3), async { svc.lock().await.next().await })
        .await
        .map_err(|_| CbError::Timeout("PC timed out".into()))?
        .ok_or_else(|| CbError::Other("service gone".into()))?;
    let (r, w) = tokio::io::split(a.io);
    let (mut r, mut w) = (FrameReader::new(r, None), FrameWriter::new(w));
    w.write_hello(&Hello { intent, role: Hello::ROLE_PHONE, features: 3, token_hash: [0; 32] }).await?;
    match intent {
        Hello::INTENT_SEND => {
            write_bundle(&mut w, &send.unwrap()).await?;
            let h = r.read_header().await?.ok_or_else(|| CbError::truncated("ack"))?;
            assert_eq!(h.ty, FrameType::Ack);
            Ok((None, None))
        }
        Hello::INTENT_RECEIVE => {
            r.read_header().await?;
            r.read_hello().await?;
            let c = read_bundle(&mut r, &std::env::temp_dir()).await?;
            w.write_control(FrameType::Ack, 0).await?;
            w.flush().await?;
            Ok((Some(c), None))
        }
        _ => {
            w.write_control(FrameType::StatusRequest, 0).await?;
            r.read_header().await?;
            let p = r.read_payload().await?;
            Ok((None, Some(status_json_parse(&p)?)))
        }
    }
}

struct FakeApp {
    wired: tokio::sync::Mutex<Service>,
    received: Mutex<Vec<ClipRepresentation>>,
    gate: tokio::sync::Mutex<()>,
}

fn resp(status: u16, ctype: &str, body: Vec<u8>) -> Vec<u8> {
    let mut r = format!("HTTP/1.1 {status} OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).into_bytes();
    r.extend_from_slice(&body);
    r
}

fn json_resp(v: Value) -> Vec<u8> {
    resp(200, "application/json; charset=utf-8", serde_json::to_vec(&v).unwrap())
}

impl FakeApp {
    async fn handle(&self, method: &str, path: &str, ctype: &str, body: Vec<u8>) -> Vec<u8> {
        let _g = self.gate.lock().await;
        match (method, path) {
            ("GET", "/healthz") => json_resp(json!({"status": "ok", "protocol": 2})),
            ("GET", "/bridge-status") => match wired_run(&self.wired, Hello::INTENT_STATUS, None).await {
                Ok((_, Some(s))) => json_resp(json!({"status": "ok", "reachable": true, "mode": s.mode, "pcName": s.pc_name, "protocol": 2})),
                _ => json_resp(json!({"status": "error", "reachable": false, "message": "PC not reachable (wired)"})),
            },
            ("POST", "/send") => {
                let boundary = mapping::parse_content_type(ctype).1.unwrap();
                let stream = futures_util::stream::once(async move { Ok::<_, std::io::Error>(bytes::Bytes::from(body)) });
                let mut mp = multer::Multipart::new(stream, boundary);
                let mut items = Vec::new();
                while let Some(f) = mp.next_field().await.unwrap() {
                    let name = f.name().unwrap_or("").to_string();
                    let file = f.file_name().map(str::to_string);
                    let ct = f.content_type().map(|m| m.to_string());
                    let data = f.bytes().await.unwrap();
                    if name == "text" && file.is_none() {
                        items.insert(0, ClipItem::single(ClipRepresentation::from_bytes(uti::PLAIN_TEXT, data, None, None, false)));
                    } else {
                        let u = mapping::uti_for(ct.as_deref(), file.as_deref());
                        // as the phone app: pictures travel unnamed, named photos and files keep their name
                        let n = if mapping::is_image_uti(&u) && !mapping::is_photo_uti(&u) { None } else { file };
                        items.push(ClipItem::single(ClipRepresentation::from_bytes(u, data, n, None, false)));
                    }
                }
                let n = items.len();
                match wired_run(&self.wired, Hello::INTENT_SEND, Some(ClipContent::new(items))).await {
                    Ok(_) => json_resp(json!({"status": "sent", "items": n, "mode": "wired", "ms": 5})),
                    Err(_) => json_resp(json!({"status": "error", "error": "no_pc", "message": "PC not reachable (wired)"})),
                }
            }
            ("POST", "/receive") => {
                let Ok((Some(c), _)) = wired_run(&self.wired, Hello::INTENT_RECEIVE, None).await else {
                    return json_resp(json!({"status": "error", "error": "no_pc", "message": "PC not reachable (wired)"}));
                };
                if BundleManifest::from_content(&c).unwrap().needs_foreground() {
                    return json_resp(json!({"status": "needs_foreground", "url": "tetherly://receive?apply=1", "since": 0}));
                }
                let items = mapping::simple_items(&c);
                let best: Vec<ClipRepresentation> = items.iter().map(|i| mapping::ranked_native(i)[0].clone()).collect();
                let list: Vec<Value> = best
                    .iter()
                    .enumerate()
                    .map(|(i, r)| json!({"index": i, "kind": mapping::kind_of(r), "uti": r.uti, "name": r.file_name, "size": r.length, "url": format!("http://127.0.0.1:47432/receive/item/{i}")}))
                    .collect();
                *self.received.lock().unwrap() = best;
                json_resp(json!({"status": "ready", "count": list.len(), "items": list, "mode": "wired", "ms": 5, "runId": 1}))
            }
            ("GET", p) if p.starts_with("/receive/item/") => {
                let i: usize = p["/receive/item/".len()..].parse().unwrap();
                let r = self.received.lock().unwrap().get(i).cloned();
                match r {
                    Some(r) => resp(200, "application/octet-stream", r.read_all().unwrap().to_vec()),
                    None => resp(404, "application/json", b"{}".to_vec()),
                }
            }
            _ => resp(404, "application/json", br#"{"status":"error"}"#.to_vec()),
        }
    }
}

async fn fake_app(wired: Service) -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let app = Arc::new(FakeApp { wired: tokio::sync::Mutex::new(wired), received: Mutex::new(Vec::new()), gate: tokio::sync::Mutex::new(()) });
    tokio::spawn(async move {
        loop {
            let (mut s, _) = l.accept().await.unwrap();
            let app = app.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 65536];
                let (head, body) = loop {
                    let n = s.read(&mut chunk).await.unwrap();
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..p]).into_owned();
                        let len: usize = head
                            .lines()
                            .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap()))
                            .unwrap_or(0);
                        while buf.len() < p + 4 + len {
                            let n = s.read(&mut chunk).await.unwrap();
                            buf.extend_from_slice(&chunk[..n]);
                        }
                        break (head, buf[p + 4..p + 4 + len].to_vec());
                    }
                };
                let mut first = head.lines().next().unwrap().split(' ');
                let (m, path) = (first.next().unwrap().to_string(), first.next().unwrap().to_string());
                let ctype = head
                    .lines()
                    .find_map(|l| l.to_ascii_lowercase().starts_with("content-type:").then(|| l[13..].trim().to_string()))
                    .unwrap_or_default();
                let out = app.handle(&m, &path, &ctype, body).await;
                let _ = s.write_all(&out).await;
                let _ = s.shutdown().await;
            });
        }
    });
    port
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn phone_test_against_fake_phone() {
    let data = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    // single test in this binary, so changing the environment races nothing
    #[allow(unused_unsafe)]
    unsafe {
        std::env::set_var("TETHERLY_CLIPBOARD_DATA_DIR", data.path())
    };
    std::fs::create_dir_all(data.path().join("roaming")).unwrap();
    std::fs::create_dir_all(data.path().join("local").join("logs")).unwrap();
    // the link is up on the fake phone, so the tester does not bring up the cable
    let phone = FakePhone::start().unwrap();
    let control = fake_app(phone.serve(clipboard_windows::usbmux::wired::SERVICE)).await;
    let mux = fake_mux(control).await;
    let opts = |step: Option<u32>| PhoneTestOptions {
        step,
        from: None,
        non_interactive: true,
        json: true,
        preflight_only: false,
        usbmux: Some(mux),
        report_dir: Some(reports.path().to_path_buf()),
        imaging_dir: None,
        instance_name: format!("Tetherly.Clipboard.phonetest.{}", std::process::id()),
        sink: None,
    };
    let files = data.path().join("local").join("files");
    std::fs::create_dir_all(&files).unwrap();
    let step10: Vec<u8> = (0..200 * 1024u32).map(|i| (i * 31 % 253) as u8).collect();
    std::fs::write(files.join("phone test.pdf"), &step10).unwrap();
    let code = run(opts(None)).await;
    let file = std::fs::read_dir(reports.path()).unwrap().flatten().next().unwrap().path();
    let report: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let results: Vec<(u64, String)> =
        report["steps"].as_array().unwrap().iter().map(|s| (s["step"].as_u64().unwrap(), s["result"].as_str().unwrap().to_string())).collect();
    let expect: Vec<(u64, &str)> = vec![
        (0, "PASS"),
        (1, "SKIP"),
        (2, "PASS"),
        (3, "PASS"),
        (4, "PASS"),
        (5, "PASS"),
        (6, "PASS"),
        (7, "PASS"),
        (8, "PASS"),
        (9, "PASS"),
        (10, "PASS"),
        (11, "SKIP"),
        (12, "SKIP"),
        (13, "SKIP"),
        (14, "PASS"),
        (15, "PASS"),
    ];
    let got: Vec<(u64, &str)> = results.iter().map(|(n, r)| (*n, r.as_str())).collect();
    assert_eq!(got, expect, "{report:#}");
    assert_eq!(code, 0);
    assert!(file.file_name().unwrap().to_string_lossy().starts_with("clipboard-"));

    // a file left by an earlier run must be reused, not arrive as "phone test (2).pdf"
    let names: Vec<String> = std::fs::read_dir(&files).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    assert_eq!(names, ["phone test.pdf"]);

    let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    let mut o = opts(Some(3));
    o.usbmux = Some(dead);
    assert_eq!(run(o).await, 1);
}
