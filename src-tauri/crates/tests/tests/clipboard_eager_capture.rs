//! Eager capture against the real clipboard, changed by clip.exe (our own writes are read on request).

use std::sync::Arc;
use std::time::{Duration, Instant};

use clipboard_windows::clip::adapter::WindowsClipboardAdapter;
use clipboard_windows::clip::capture::CaptureOptions;
use clipboard_windows::clip::restore_plan::RestoreOptions;
use clipboard_windows::core::*;

fn set_text_from_another_process(s: &str) {
    let ok = std::process::Command::new("cmd").args(["/c", &format!("echo {s}| clip")]).status().map(|st| st.success()).unwrap_or(false);
    assert!(ok, "clip.exe failed");
}

fn plain(c: &ClipContent) -> String {
    let r = c.items[0].reps.iter().find(|r| r.descriptor.is_none() && r.uti == uti::PLAIN_TEXT).expect("plain text");
    String::from_utf8(r.read_all().unwrap().to_vec()).unwrap()
}

async fn wait(what: &str, f: impl Fn() -> bool) {
    let t = Instant::now();
    while !f() {
        assert!(t.elapsed() < Duration::from_secs(5), "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[test]
fn eager_capture_answers_from_the_latest_change() {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let spill = tempfile::tempdir().unwrap();
    let opts = CaptureOptions { spill_directory: Some(spill.path().to_path_buf()), ..Default::default() };
    let a = Arc::new(WindowsClipboardAdapter::new(opts.clone(), RestoreOptions::default(), None).unwrap());
    let saved = rt.block_on(a.capture()).expect("save the user's clipboard");
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        rt.block_on(async {
            a.enable_eager(64 * 1024 * 1024);
            tokio::time::sleep(Duration::from_millis(500)).await;
            for (i, text) in ["eager one", "eager two"].into_iter().enumerate() {
                let before = a.eager_captures();
                set_text_from_another_process(text);
                wait("the eager capture", || a.eager_captures() > before).await;
                let got = a.read().await.unwrap();
                assert_eq!(plain(&got).trim_end(), text);
                assert_eq!(a.eager_hits(), i as u64 + 1, "answered from the capture taken on the change");
                let mut bg = clipboard_windows::clip::placement::background();
                bg.sort_unstable();
                assert_eq!(clipboard_windows::clip::placement::last("capture"), Some(bg), "eager capture on the efficiency cores");
            }
        });
        // over the limit: nothing is kept and the request captures
        let small = Arc::new(WindowsClipboardAdapter::new(opts.clone(), RestoreOptions::default(), None).unwrap());
        rt.block_on(async {
            small.enable_eager(4);
            set_text_from_another_process("too big for four bytes");
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(small.eager_captures(), 0);
            let got = small.read().await.unwrap();
            assert_eq!(plain(&got).trim_end(), "too big for four bytes");
            assert_eq!(small.eager_hits(), 0);
            assert_eq!(clipboard_windows::clip::placement::last("capture"), Some(Vec::new()), "a requested capture stays unpinned");
        });
        small.dispose();
    }));
    let restored = rt.block_on(a.restore_content(saved.content.clone()));
    a.dispose();
    assert!(restored.is_ok() || saved.content.items.is_empty(), "restoring the saved clipboard failed");
    if let Err(p) = result {
        std::panic::resume_unwind(p);
    }
}
