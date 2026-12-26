//! Files on the drive the host serves itself are skipped, decided from the path text so nothing is opened.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

use clipboard_windows::clip::capture::{is_excluded, set_excluded_roots};

#[test]
fn excluded_roots_match_by_text_and_log() {
    assert!(!is_excluded(r"P:\DCIM\a.jpg"), "nothing is excluded until a run installs roots");

    let roots = Arc::new(RwLock::new(vec![PathBuf::from(r"P:\")]));
    let lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = lines.clone();
    set_excluded_roots(Some((roots.clone(), Arc::new(move |l: &str| sink.lock().unwrap().push(l.to_string())))));

    assert!(is_excluded(r"P:\DCIM\a.jpg"));
    assert!(is_excluded(r"p:/dcim/b.jpg"));
    assert!(is_excluded(r"\\?\P:\Notes\c.txt"));
    assert!(!is_excluded(r"C:\Users\a.txt"));
    assert!(!is_excluded(r"PX:\a.txt"));
    assert_eq!(lines.lock().unwrap().len(), 3);
    assert!(lines.lock().unwrap()[0].contains(r"P:\DCIM\a.jpg"));

    // the host changes the list while the bridge runs (drive unmounted, or mounted on X:)
    *roots.write().unwrap() = vec![PathBuf::from("X:")];
    assert!(!is_excluded(r"P:\DCIM\a.jpg"));
    assert!(is_excluded(r"X:\a.txt"));

    set_excluded_roots(None);
    assert!(!is_excluded(r"X:\a.txt"));
}
