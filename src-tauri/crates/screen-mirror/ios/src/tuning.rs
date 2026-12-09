//! The ingest side's thread plans (the rest of the tuning is screen-mirror-windows').

use crate::options::Options;
use tetherly_windows::cpu::Role;
use tetherly_windows::thread::{HotGuard, HotThread, Mmcss};

pub fn with_options(mut h: HotThread, o: &Options, mmcss_switch: bool) -> HotThread {
    if !o.pin_threads {
        h.cpus.clear();
    }
    if mmcss_switch && !o.mmcss {
        h.mmcss = Mmcss::None;
    }
    h
}

pub fn hot_usb_out(o: &Options) -> HotThread {
    with_options(HotThread::spinning().role(Role::MirrorUsbOut), o, true)
}

pub fn log_hot(thread: &str, g: &HotGuard) {
    let r = g.report();
    if r.contains("failed") || r.contains("refused") {
        crate::warn!("{thread} thread: {r}");
    } else {
        crate::verbose!("{thread} thread: {r}");
    }
}
