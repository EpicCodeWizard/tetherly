//! The Tetherly iPhone app's data link services, phone side.
//!
//! Simulated: `_speed`, `_probe`, `_pair`, `assistive`, `status`, `clipboard`, `files`,
//! `contacts`, `photos`, `camera` (when an H.264 clip is there), `microphone`. Not offered:
//! `screen` (the screen mirror is Apple's USB capture, not the data link).

pub mod clipboard;
pub mod contacts;
pub mod files;
pub mod media;
pub mod misc;
pub mod photos;

use crate::MockPhone;
use std::sync::Arc;

pub fn register(m: &Arc<MockPhone>) {
    let p = &m.phone;
    p.serve(datalink::wire::SPEED_SERVICE, Arc::new(misc::speed));
    p.serve(datalink::wire::PROBE_SERVICE, Arc::new(misc::probe));
    p.serve("_pair", Arc::new(misc::pair(m.clone())));
    p.serve("assistive", Arc::new(misc::assistive(m.clone())));
    p.serve("status", Arc::new(misc::status(m.clone())));
    p.serve("clipboard", Arc::new(clipboard::handler(m.clone())));
    p.serve("files", Arc::new(files::handler(m.clone())));
    p.serve(contacts_ios::wire::SERVICE, Arc::new(contacts::handler(m.clone())));
    p.serve(photos_ios::SERVICE, Arc::new(photos::handler(m.clone())));
    if m.cfg.camera {
        if let Some(clip) = m.cfg.h264_path().and_then(|p| std::fs::read(p).ok()) {
            p.serve("camera", Arc::new(media::camera(m.clone(), Arc::new(clip))));
        }
    }
    if m.cfg.microphone {
        p.serve("microphone", Arc::new(media::microphone(m.clone())));
    }
}
