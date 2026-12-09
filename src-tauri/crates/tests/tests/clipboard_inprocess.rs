//! api::run as the host runs it, with a private data folder and instance name.

use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use clipboard_windows::api::{self, Mode, Options};
use tetherly_windows::{Ctx, Host, Stream};

struct Capture {
    lines: Mutex<Vec<String>>,
    ready: Mutex<Option<mpsc::Sender<String>>>,
}

impl Host for Capture {
    fn log(&self, _s: Stream, line: &str) {
        self.lines.lock().unwrap().push(line.to_string());
    }
    fn ready(&self, detail: &str) {
        if let Some(tx) = self.ready.lock().unwrap().as_ref() {
            let _ = tx.send(detail.to_string());
        }
    }
}

fn start(opts: Options) -> (std::thread::JoinHandle<i32>, tetherly_windows::Controller, mpsc::Receiver<String>, Arc<Capture>) {
    let (tx, rx) = mpsc::channel();
    let cap = Arc::new(Capture { lines: Mutex::new(Vec::new()), ready: Mutex::new(Some(tx)) });
    let (ctx, ctl) = Ctx::new(cap.clone());
    let h = std::thread::spawn(move || api::run(opts, ctx));
    (h, ctl, rx, cap)
}

#[test]
fn run_stop_run_again_already_running_and_stop_while_waiting() {
    let data = tempfile::tempdir().unwrap();
    let dd = Some(data.path().to_path_buf());
    let instance = format!("ClipBridge.inproc.{}", std::process::id());
    let opts = |mode| Options { mode, data_dir: dd.clone(), instance_name: Some(instance.clone()), ..Default::default() };

    // wireless twice: runtime, STA thread and mutex must all be released in between (the
    // wireless HTTP server is gone: wireless rides the data link now)
    for round in 0..2 {
        let (h, ctl, ready, cap) = start(opts(Mode::Wireless));
        assert_eq!(ready.recv_timeout(Duration::from_secs(20)).unwrap(), "wireless", "round {round}");
        let t = Instant::now();
        ctl.stop.stop();
        assert_eq!(h.join().unwrap(), 0);
        assert!(t.elapsed() < Duration::from_secs(5), "stop took {:?}", t.elapsed());
        assert!(cap.lines.lock().unwrap().iter().any(|l| l == "stopped"));
    }

    let (held_tx, held_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let inst2 = instance.clone();
    let holder = std::thread::spawn(move || {
        let g = clipboard_windows::app::platform::SingleInstance::acquire(&inst2);
        held_tx.send(g.is_first).unwrap();
        let _ = release_rx.recv();
        drop(g);
    });
    assert!(held_rx.recv().unwrap());
    let (h, _ctl, _ready, cap) = start(opts(Mode::Wireless));
    assert_eq!(h.join().unwrap(), api::ALREADY_RUNNING);
    assert!(cap.lines.lock().unwrap().iter().any(|l| l.contains("already running")));
    release_tx.send(()).unwrap();
    holder.join().unwrap();

    // no link up in this process: the service waits for the link until stopped
    let (h, ctl, ready, _cap) = start(opts(Mode::Wired));
    assert_eq!(ready.recv_timeout(Duration::from_secs(20)).unwrap(), "wired");
    std::thread::sleep(Duration::from_millis(300));
    let t = Instant::now();
    ctl.stop.stop();
    assert_eq!(h.join().unwrap(), 0);
    assert!(t.elapsed() < Duration::from_secs(5), "stop took {:?}", t.elapsed());
}
