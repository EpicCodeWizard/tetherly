//! The bridge as the host runs it, beside a live tray: private data dir and instance, wireless mode
//! saved, served over the data link's fake phone (the old 127.0.0.1 HTTP listener is gone).

use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use clipboard_windows::api::{self, ConfigChange, Mode, Options};
use clipboard_windows::core::*;
use tetherly_tests::clipboard::fake;
use tetherly_windows::{Ctx, Host, Stream};

struct Capture {
    lines: Mutex<Vec<String>>,
    ready: mpsc::Sender<String>,
}

impl Host for Capture {
    fn log(&self, _s: Stream, line: &str) {
        self.lines.lock().unwrap().push(line.to_string());
    }
    fn ready(&self, detail: &str) {
        let _ = self.ready.send(detail.to_string());
    }
}

#[test]
fn run_wireless_until_stopped() {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let mut phone = fake::phone();

    let data = tempfile::tempdir().unwrap();
    let change = ConfigChange { pc_name: Some("RUN-STOP-PC".into()), lan_interface: Some(None), ..Default::default() };
    api::configure(change, Some(data.path().to_path_buf())).unwrap();

    let (tx, rx) = mpsc::channel();
    let cap = Arc::new(Capture { lines: Mutex::new(Vec::new()), ready: tx });
    let (ctx, ctl) = Ctx::new(cap.clone());
    let opts = Options {
        mode: Mode::Wireless,
        data_dir: Some(data.path().to_path_buf()),
        instance_name: Some(format!("ClipBridge.test.{}", std::process::id())),
        ..Default::default()
    };
    let h = std::thread::spawn(move || api::run(opts, ctx));
    assert_eq!(rx.recv_timeout(Duration::from_secs(20)).unwrap(), "wireless");

    // a status session on the channel the bridge opened: the saved name comes back (the link
    // service answers "wired" in either mode; the mode is checked in settings.json below)
    let st = rt.block_on(async {
        let (mut r, mut w) = phone.accept_within(Duration::from_secs(10)).await.expect("the bridge opened the clipboard channel");
        w.write_hello(&Hello { intent: Hello::INTENT_STATUS, role: Hello::ROLE_PHONE, features: 3, token_hash: Hello::hash_token(None) })
            .await
            .unwrap();
        w.write_control(FrameType::StatusRequest, 0).await.unwrap();
        w.flush().await.unwrap();
        let hd = r.read_header().await.unwrap().expect("status reply");
        assert_eq!(hd.ty, FrameType::StatusReply);
        status_json_parse(&r.read_payload().await.unwrap()).unwrap()
    });
    assert_eq!((st.pc_name.as_str(), st.protocol), ("RUN-STOP-PC", 2));

    ctl.stop.stop();
    assert_eq!(h.join().unwrap(), 0);
    assert!(cap.lines.lock().unwrap().iter().any(|l| l.contains("stopped")));

    // stopped: any channel the bridge still had open ends, and it opens no new one
    rt.block_on(async {
        for _ in 0..4 {
            let Some((mut r, _w)) = phone.accept_within(Duration::from_millis(800)).await else { return };
            let end = tokio::time::timeout(Duration::from_secs(5), r.read_header()).await.expect("a channel left open after stop");
            assert!(!matches!(end, Ok(Some(_))), "data on a channel after stop");
        }
        panic!("the bridge kept opening channels after stop");
    });

    let settings = std::fs::read_to_string(data.path().join("roaming").join("settings.json")).unwrap();
    assert!(settings.contains("\"Mode\": \"Wireless\""));
}
