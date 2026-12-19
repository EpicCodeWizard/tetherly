//! Valeria over USB with libusb0 as the phone's function driver. T0 owns the queued bulk-IN
//! reads into the session's mirrored ring; replies go to a spinning OUT thread.

use super::{FrameSink, IngestSource, StatusFn};
use crate::options::{Options, UsbPoll, UsbWait};
use crate::qpc::{freq, qpc, ticks_to_us};
use crate::spsc::SpscRing;
use crate::tuning;
use crate::usb::apple_device::*;
use crate::usb::libusb0::{self, Handle, TIMED_OUT};
use crate::usb::lockdown::{load_pair_record, schannel::LockdownClient};
use crate::usb::csmuxd::MuxdChannel;
use crate::usb::probe::describe_config;
use crate::usb::link::{ByteChannel, UsbmuxLink};
use crate::usb::user_poll::{self, Poll, UserRead, Win32Port};
use crate::valeria::packets::write_ping;
use crate::valeria::session::{Io, ReplySink, State, ValeriaSession, ValeriaStats};
use crate::valeria::vrec::{VrecHandle, VrecWriter};
use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

fn env_u(n: &str, d: u32) -> u32 {
    std::env::var(n)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(d)
}

#[derive(Clone, Copy)]
struct Msg {
    len: u32,
    b: [u8; 508], // HPD1 219, HPA1 337, everything else <= 62 bytes
}

impl Default for Msg {
    fn default() -> Self {
        Msg {
            len: 0,
            b: [0; 508],
        }
    }
}

struct Slot {
    ctx: *mut c_void,
    busy: bool,
    buf: Box<[u8; 512]>,
}

unsafe impl Send for Slot {}

#[derive(Default)]
struct RepliesShared {
    ring: SpscRing<Msg, 256>,
    stop: AtomicBool,
    spinning: AtomicBool,
    sent: AtomicU64,
    errors: AtomicU64,
    dropped: AtomicU64,
}

const SLOTS: usize = 32;

/// Spinning OUT thread: T0 only copies into a ring, so an OUT stall never blocks reads.
#[derive(Default)]
struct UsbReplies {
    sh: Arc<RepliesShared>,
    thread: Option<std::thread::JoinHandle<Vec<Slot>>>,
}

impl UsbReplies {
    fn init(&mut self, h: Handle, ep_out: u8, rec: Option<VrecHandle>, o: &Options) -> bool {
        let a = libusb0::api();
        let mut slots = Vec::with_capacity(SLOTS);
        for _ in 0..SLOTS {
            let mut ctx: *mut c_void = std::ptr::null_mut();
            if unsafe { (a.usb_bulk_setup_async)(h, &mut ctx, ep_out) } < 0 {
                free_slots(slots);
                return false;
            }
            slots.push(Slot {
                ctx,
                busy: false,
                buf: Box::new([0; 512]),
            });
        }
        self.sh.stop.store(false, Ordering::SeqCst);
        self.sh.spinning.store(true, Ordering::SeqCst);
        let sh = self.sh.clone();
        let o = o.clone();
        self.thread = std::thread::Builder::new()
            .name("usb-out".into())
            .spawn(move || out_loop(&sh, slots, rec, &o))
            .ok();
        self.thread.is_some()
    }

    fn destroy(&mut self) {
        self.sh.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            self.sh.ring.notify();
            if let Ok(slots) = t.join() {
                free_slots(slots);
            }
        }
        while self.sh.ring.pop().is_some() {}
    }
}

fn free_slots(slots: Vec<Slot>) {
    let a = libusb0::api();
    for mut s in slots {
        if s.ctx.is_null() {
            continue;
        }
        unsafe {
            if s.busy && (a.usb_reap_async)(s.ctx, 200) == TIMED_OUT {
                (a.usb_cancel_async)(s.ctx);
            }
            if s.busy {
                (a.usb_reap_async)(s.ctx, 200); // never free an OVERLAPPED still in flight
            }
            (a.usb_free_async)(&mut s.ctx);
        }
    }
}

impl ReplySink for UsbReplies {
    fn send(&mut self, p: &[u8]) -> bool {
        if p.len() > 508 {
            return false;
        }
        let mut m = Msg {
            len: p.len() as u32,
            b: [0; 508],
        };
        m.b[..p.len()].copy_from_slice(p);
        if !self.sh.ring.push(m) {
            self.sh.dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        if !self.sh.spinning.load(Ordering::Relaxed) {
            self.sh.ring.notify();
        }
        true
    }
}

fn out_loop(
    sh: &RepliesShared,
    mut slots: Vec<Slot>,
    rec: Option<VrecHandle>,
    o: &Options,
) -> Vec<Slot> {
    let hot = tetherly_windows::thread::hot(&tuning::hot_usb_out(o));
    tuning::log_hot("usb-out", &hot);
    let a = libusb0::api();
    let mut next = 0usize;
    let mut idle_since = qpc();
    let free_slot = |slots: &mut Vec<Slot>, next: &mut usize| -> Option<usize> {
        for k in 0..SLOTS {
            let i = (*next + k) % SLOTS;
            let s = &mut slots[i];
            if s.busy {
                let r = unsafe { (a.usb_reap_async_nocancel)(s.ctx, 0) };
                if r == TIMED_OUT {
                    continue;
                }
                if r < 0 {
                    sh.errors.fetch_add(1, Ordering::Relaxed);
                }
                s.busy = false;
            }
            *next = (*next + k + 1) % SLOTS;
            return Some(i);
        }
        None
    };
    while !sh.stop.load(Ordering::Relaxed) {
        let Some(m) = sh.ring.pop() else {
            // spin while traffic is recent (a NEED per frame); park after 1 s of silence
            if qpc() - idle_since > freq() {
                sh.spinning.store(false, Ordering::Relaxed);
                sh.ring.wait_briefly(5);
                sh.spinning.store(true, Ordering::Relaxed);
            } else {
                std::hint::spin_loop();
            }
            continue;
        };
        idle_since = qpc();
        let mut si = None;
        for _ in 0..200_000 {
            si = free_slot(&mut slots, &mut next);
            if si.is_some() || sh.stop.load(Ordering::Relaxed) {
                break;
            }
            std::hint::spin_loop();
        }
        let Some(si) = si else {
            sh.dropped.fetch_add(1, Ordering::Relaxed);
            continue;
        };
        let s = &mut slots[si];
        let n = m.len as usize;
        s.buf[..n].copy_from_slice(&m.b[..n]);
        if unsafe { (a.usb_submit_async)(s.ctx, s.buf.as_mut_ptr() as *mut _, n as i32) } < 0 {
            sh.errors.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        s.busy = true;
        sh.sent.fetch_add(1, Ordering::Relaxed);
        if let Some(r) = &rec {
            r.record(1, &m.b[..n], qpc());
        }
    }
    slots
}

struct Read {
    ctx: *mut c_void,
    win: *mut u8,
    user: Option<UserRead>,
}

pub struct ValeriaUsbSource {
    opt: Options,
    session: Option<ValeriaSession>,
    stats: Option<Arc<ValeriaStats>>,
    replies: UsbReplies,
    mux: UsbmuxLink,
    rec: VrecWriter,
    reads: Vec<Read>,
    h: Handle,
    dev: *mut libusb0::Device,
    user_port: Option<Win32Port>,
    layout: QtLayout,
    serial: String,
    xfer: u32,
    qd: u32,
    claimed: bool,
    kicked_after_ping: bool,
    kicks: u32,
    pending_connect: bool,
    last_retry_err: String,
    screen_w: u32,
    screen_h: u32,
    short_reads: Arc<AtomicU64>,
    force_reconnect_s: u32,
    stop: *const AtomicBool,
}

unsafe impl Send for ValeriaUsbSource {}

impl Default for ValeriaUsbSource {
    fn default() -> Self {
        ValeriaUsbSource {
            opt: Options::default(),
            session: None,
            stats: None,
            replies: UsbReplies::default(),
            mux: UsbmuxLink::default(),
            rec: VrecWriter::new(),
            reads: Vec::new(),
            h: std::ptr::null_mut(),
            dev: std::ptr::null_mut(),
            user_port: None,
            layout: QtLayout::default(),
            serial: String::new(),
            xfer: 65536,
            qd: 6,
            claimed: false,
            kicked_after_ping: false,
            kicks: 0,
            pending_connect: false,
            last_retry_err: String::new(),
            screen_w: 0,
            screen_h: 0,
            short_reads: Arc::new(AtomicU64::new(0)),
            force_reconnect_s: env_u("VS_FORCE_RECONNECT_S", 0),
            stop: std::ptr::null(),
        }
    }
}

impl ValeriaUsbSource {
    fn stop_requested(&self) -> bool {
        crate::log::quit()
            || (!self.stop.is_null() && unsafe { (*self.stop).load(Ordering::Relaxed) })
    }

    fn sess(&mut self) -> &mut ValeriaSession {
        self.session.as_mut().unwrap()
    }

    fn connect(&mut self) -> Result<(), String> {
        let a = libusb0::api();
        self.kicks = 0;
        self.kicked_after_ping = false;
        self.claimed = false;
        if self.stop_requested() {
            return Err("stopped".into());
        }
        // csmuxd shares this lock; without it, it reattaches its usbmux link mid-change
        let mut cfg_lock = UsbConfigLock::default();
        let tandem = muxd_running();
        let mut d = open_apple(&self.opt.udid)?;
        self.serial = d.serial.clone();
        crate::info!(
            "phone: serial {}, PID 0x{:04X}, {} configurations",
            self.serial,
            d.product_id(),
            d.num_configs
        );
        // the phone sends PING only right after activation; a stale configuration stays silent
        if qt_of(&d).found {
            crate::info!(
                "QuickTime configuration already exposed (stale session): switching it off first"
            );
            d = self.switch_mode(d, false)?;
        }
        d = self.switch_mode(d, true)?;
        let q = qt_of(&d);
        for c in &d.configs {
            let mut x = false;
            crate::verbose!("{}", describe_config(c, &mut x));
        }
        self.layout = q;
        self.h = d.h;
        self.dev = d.dev;
        crate::info!(
            "QuickTime AV interface: configuration {}, interface {} alt {}, bulk IN 0x{:02X} (max packet {}), OUT 0x{:02X}",
            q.config_value,
            q.iface,
            q.alt,
            q.ep_in,
            q.mps_in,
            q.ep_out
        );
        // always idle -> QuickTime so the phone rebuilds its capture pipeline
        if env_u("VS_IDLE_CFG", 1) != 0 {
            let idle = if q.config_value > 1 {
                q.config_value - 1
            } else {
                1
            };
            crate::info!("set configuration {idle} (idle): {}", unsafe {
                (a.usb_set_configuration)(self.h, idle as i32)
            });
        }
        let r = unsafe { (a.usb_set_configuration)(self.h, q.config_value as i32) };
        if r < 0 {
            return Err(format!(
                "usb_set_configuration({}): {r} {}",
                q.config_value,
                a.last_error()
            ));
        }
        // iOS streams only after a paired lockdown session: ours, or through csmuxd
        let mut via_muxd = MuxdChannel::default();
        let mut have_channel = false;
        let mut use_muxd = false;
        if tandem {
            cfg_lock.release();
            let mut cl = String::new();
            if via_muxd.connect(&self.serial, 62078, 8000, &mut cl) {
                have_channel = true;
                use_muxd = true;
            }
            crate::info!(
                "{cl}-> {}",
                if have_channel {
                    "lockdownd reached through csmuxd"
                } else {
                    "lockdown through csmuxd FAILED"
                }
            );
        } else if env_u("VS_MUX", 1) != 0 && q.mux_iface != 0xFF {
            let (mut ml, mut cl) = (String::new(), String::new());
            let ok = self
                .mux
                .open(self.h, q.mux_iface, q.mux_in, q.mux_out, &mut ml);
            crate::info!(
                "{ml}-> {}",
                if ok {
                    "usbmux link up"
                } else {
                    "usbmux link FAILED"
                }
            );
            if ok && env_u("VS_LOCKDOWN", 1) != 0 {
                if self.mux.connect(62078, &mut cl) {
                    have_channel = true;
                } else {
                    crate::warn!("lockdown: connect to lockdownd failed ({cl})");
                }
            }
        }
        if have_channel {
            let mut udid = self.serial.clone();
            if udid.len() == 24 {
                udid.insert(8, '-');
            }
            match load_pair_record(&udid) {
                Err(e) => crate::warn!("lockdown: {e}"),
                Ok(pr) => {
                    let ch: &mut dyn ByteChannel = if use_muxd {
                        &mut via_muxd
                    } else {
                        &mut self.mux
                    };
                    let mut ld = LockdownClient::default();
                    let mut lg = String::new();
                    let sok = ld.start_session(ch, &pr, &mut lg);
                    let (mut ver, mut name, mut sw, mut sh) = Default::default();
                    if sok {
                        // four TLS round trips whose answers do not change for the same phone: reuse on reconnect
                        if let Some(v) = device_values_cached(&self.serial) {
                            (ver, name, sw, sh) = v;
                        } else {
                            ver = ld.get_value("ProductVersion", None).unwrap_or_default();
                            name = ld.get_value("ProductType", None).unwrap_or_default();
                            sw = ld
                                .get_value("ScreenWidth", Some("com.apple.mobile.iTunes"))
                                .unwrap_or_default();
                            sh = ld
                                .get_value("ScreenHeight", Some("com.apple.mobile.iTunes"))
                                .unwrap_or_default();
                            if !sw.is_empty() && !sh.is_empty() {
                                cache_device_values(
                                    &self.serial,
                                    (ver.clone(), name.clone(), sw.clone(), sh.clone()),
                                );
                            }
                        }
                    }
                    ld.close();
                    drop(ld);
                    if !sw.is_empty() && !sh.is_empty() {
                        self.screen_w = sw.trim().parse().unwrap_or(0);
                        self.screen_h = sh.trim().parse().unwrap_or(0);
                    }
                    let detail = if sok {
                        format!("paired session OK ({name}, iOS {ver}, screen {sw}x{sh})")
                    } else {
                        format!("FAILED: {lg}")
                    };
                    crate::info!(
                        "lockdown: {}{detail}",
                        if crate::log::verbose() {
                            lg.as_str()
                        } else {
                            ""
                        }
                    );
                    if self.screen_w != 0 && self.opt.req_width == 0 {
                        let (mut w, mut h) = (self.screen_w, self.screen_h);
                        let o = &self.opt;
                        if o.fit_w != 0 && o.fit_h != 0 && !o.valeria_flag {
                            let s = (o.fit_w as f64 / w as f64)
                                .min(o.fit_h as f64 / h as f64)
                                .min(1.0)
                                * o.size_scale;
                            w = (((w as f64 * s) as u32) & !1).max(16);
                            h = (((h as f64 * s) as u32) & !1).max(16);
                        }
                        let (fw, fh) = (o.fit_w, o.fit_h);
                        let native = w == self.screen_w;
                        self.sess().set_display_size(w, h);
                        crate::info!(
                            "requesting {w}x{h} from the phone ({})",
                            if native {
                                "native".to_string()
                            } else {
                                format!(
                                    "fits the {fw}x{fh} viewport; --size native for full resolution"
                                )
                            }
                        );
                    }
                }
            }
        }
        drop(via_muxd);
        let r = unsafe { (a.usb_claim_interface)(self.h, q.iface as i32) };
        if r < 0 {
            return Err(format!(
                "usb_claim_interface({}): {r} {}",
                q.iface,
                a.last_error()
            ));
        }
        self.claimed = true;
        unsafe {
            if q.alt != 0 {
                (a.usb_set_altinterface)(self.h, q.alt as i32);
            }
            if env_u("VS_CLEAR_HALT", 1) != 0 {
                (a.usb_clear_halt)(self.h, q.ep_in as u32);
                (a.usb_clear_halt)(self.h, q.ep_out as u32);
            }
        }
        let rec = self.rec.handle();
        if !self.replies.init(self.h, q.ep_out, rec, &self.opt) {
            return Err(format!("bulk OUT async setup failed: {}", a.last_error()));
        }
        self.reads = (0..self.qd)
            .map(|_| Read {
                ctx: std::ptr::null_mut(),
                win: std::ptr::null_mut(),
                user: None,
            })
            .collect();
        self.user_port = None;
        if self.opt.usb_poll == UsbPoll::User {
            match unsafe {
                user_poll::device_handle(self.h as *const c_void, self.dev as *const c_void)
            } {
                Some(handle) => {
                    let mut ok = true;
                    for rd in self.reads.iter_mut() {
                        match UserRead::new(q.ep_in, 0, true) {
                            Ok(u) => rd.user = Some(u),
                            Err(e) => {
                                crate::warn!("--usb-poll user: {e}; using libusb0's reap");
                                ok = false;
                                break;
                            }
                        }
                    }
                    if ok {
                        self.user_port = Some(Win32Port(handle));
                    } else {
                        self.reads.iter_mut().for_each(|r| r.user = None);
                    }
                }
                None => crate::warn!(
                    "--usb-poll user: libusb0's device handle layout is not the expected one; using libusb0's reap"
                ),
            }
        }
        if self.user_port.is_none() {
            for rd in self.reads.iter_mut() {
                if unsafe { (a.usb_bulk_setup_async)(self.h, &mut rd.ctx, q.ep_in) } < 0 {
                    return Err(format!("bulk IN async setup failed: {}", a.last_error()));
                }
            }
        }
        crate::info!(
            "USB: {} bulk reads of {} KB queued at all times, wait mode {}, {}",
            self.qd,
            self.xfer / 1024,
            if self.opt.usb_wait == UsbWait::Spin {
                "spin"
            } else {
                "blocking reap"
            },
            if self.user_port.is_some() {
                "own ioctls, completion tested in user mode"
            } else {
                "libusb0 reap"
            }
        );
        Ok(())
    }

    /// Vendor request 0x52 (wIndex 2 on, 0 off), then wait for re-enumeration, resending every 10 s.
    fn switch_mode(&mut self, d: OpenDev, on: bool) -> Result<OpenDev, String> {
        let a = libusb0::api();
        let t0 = qpc();
        let widx = if on { 2 } else { 0 };
        let r =
            unsafe { (a.usb_control_msg)(d.h, 0x40, 0x52, 0, widx, std::ptr::null_mut(), 0, 1000) };
        crate::info!(
            "QuickTime {} request (0x40/0x52 wIndex {widx}): {r}{}",
            if on { "enable" } else { "disable" },
            if r < 0 {
                format!(" ({}, usually harmless)", a.last_error())
            } else {
                String::new()
            }
        );
        if !on {
            // as qvh: SetConfiguration(normal) after the disable; safe with libusb0 and no Apple filters
            crate::info!("  set configuration 1: {}", unsafe {
                (a.usb_set_configuration)(d.h, 1)
            });
        }
        unsafe { (a.usb_close)(d.h) };
        let deadline = t0 + 75 * freq();
        let mut next_resend = t0 + 10 * freq();
        let mut next_note = t0 + 5 * freq();
        let mut reset = false;
        let mut e2 = String::new();
        // the re-enumerated phone shows up within a bus scan; 25 ms rather than 100 saves up to 75 ms
        let poll =
            std::time::Duration::from_millis(env_u("VS_ENUM_POLL_MS", 25).clamp(5, 1000) as u64);
        while qpc() < deadline {
            std::thread::sleep(poll);
            if self.stop_requested() {
                return Err("stopped".into());
            }
            let n = match open_apple(&self.serial) {
                Ok(n) => n,
                Err(e) => {
                    e2 = e;
                    continue;
                }
            };
            if !on && !reset && qt_of(&n).found && qpc() - t0 > 3 * freq() {
                // still in QuickTime mode: a port reset makes it re-enumerate (like a replug)
                let rr = unsafe { (a.usb_reset)(n.h) };
                crate::info!(
                    "  phone still exposes the QuickTime configuration after 3 s; USB port reset: {rr}"
                );
                reset = true;
                unsafe { (a.usb_close)(n.h) };
                continue;
            }
            if qt_of(&n).found == on {
                crate::info!(
                    "phone re-enumerated {} ({} configurations) after {:.0} ms",
                    if on {
                        "in QuickTime mode"
                    } else {
                        "in normal mode"
                    },
                    n.num_configs,
                    ticks_to_us((qpc() - t0) as i64) / 1000.0
                );
                if !on {
                    for _ in 0..env_u("VS_SETTLE_MS", 1000) / 50 {
                        if self.stop_requested() {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                }
                return Ok(n);
            }
            if qpc() > next_resend {
                unsafe {
                    (a.usb_control_msg)(n.h, 0x40, 0x52, 0, widx, std::ptr::null_mut(), 0, 1000)
                };
                crate::info!("  still waiting; request resent");
                next_resend = qpc() + 10 * freq();
            }
            if qpc() > next_note {
                crate::info!(
                    "  waiting for the phone to re-enumerate (keep it unlocked with the screen on) ..."
                );
                next_note = qpc() + 15 * freq();
            }
            unsafe { (a.usb_close)(n.h) };
        }
        Err(format!(
            "the phone did not re-enumerate {} within 75 s ({e2}). Unlock it, keep the screen on, and retry; unplugging and replugging also resets it.",
            if on {
                "in QuickTime mode"
            } else {
                "in normal mode"
            }
        ))
    }

    fn stream_once(&mut self, stop: &AtomicBool, sink: &mut dyn FrameSink) -> Result<(), String> {
        let mut session = self.session.take().expect("session");
        let r = self.stream_inner(&mut session, stop, sink);
        self.session = Some(session);
        r
    }

    fn submit_with(&mut self, session: &mut ValeriaSession, i: usize) -> bool {
        let xfer = self.xfer;
        let Some(w) = session.next_read_window(xfer) else {
            return false;
        };
        self.reads[i].win = w;
        if let (Some(port), Some(u)) = (&self.user_port, self.reads[i].user.as_mut()) {
            return match unsafe { u.submit(port, w, xfer) } {
                Ok(()) => true,
                Err(e) => {
                    crate::error!("bulk read ioctl failed: Windows error {e}");
                    false
                }
            };
        }
        unsafe {
            (libusb0::api().usb_submit_async)(self.reads[i].ctx, w as *mut _, xfer as i32) >= 0
        }
    }

    #[inline]
    fn reap(&mut self, i: usize, wait_ms: i32) -> i32 {
        if let Some(u) = self.reads[i].user.as_mut() {
            let p = if wait_ms == 0 {
                u.poll()
            } else {
                u.wait(wait_ms as u32)
            };
            return match p {
                Poll::Pending => TIMED_OUT,
                Poll::Done(n) => n as i32,
                Poll::Failed(st) => {
                    crate::verbose!("bulk read finished with NTSTATUS 0x{:08X}", st as u32);
                    -5 // -EIO, as libusb0 maps a failed transfer
                }
            };
        }
        unsafe { (libusb0::api().usb_reap_async_nocancel)(self.reads[i].ctx, wait_ms) }
    }

    fn stream_inner(
        &mut self,
        session: &mut ValeriaSession,
        stop: &AtomicBool,
        sink: &mut dyn FrameSink,
    ) -> Result<(), String> {
        let a = libusb0::api();
        for i in 0..self.reads.len() {
            if !self.submit_with(session, i) {
                let e = format!("submitting bulk reads failed: {}", a.last_error());
                self.cleanup(); // never leave queued IRPs writing into a ring about to be reset
                return Err(e);
            }
        }
        // as macOS QuickTime: clear halt on IN then OUT, after queuing reads to catch the PING
        if env_u("VS_RAW_CLEAR", 1) != 0 {
            let (ei, eo) = (self.layout.ep_in, self.layout.ep_out);
            let r1 = unsafe {
                (a.usb_control_msg)(
                    self.h,
                    0x02,
                    0x01,
                    0,
                    ei as i32,
                    std::ptr::null_mut(),
                    0,
                    1000,
                )
            };
            let r2 = unsafe {
                (a.usb_control_msg)(
                    self.h,
                    0x02,
                    0x01,
                    0,
                    eo as i32,
                    std::ptr::null_mut(),
                    0,
                    1000,
                )
            };
            crate::info!("CLEAR_FEATURE(ENDPOINT_HALT) IN 0x{ei:02X}: {r1}, OUT 0x{eo:02X}: {r2}");
        }
        let start = qpc();
        let mut stopping = false;
        let mut stop_deadline = 0u64;
        let mut i = 0usize;
        let wait_ms = if self.opt.usb_wait == UsbWait::Spin {
            0
        } else {
            20
        };
        let mut idle_spins = 0u32;
        let qd = self.reads.len();
        loop {
            let r = self.reap(i, wait_ms);
            let now = qpc();
            if r == TIMED_OUT {
                if wait_ms == 0 {
                    idle_spins = idle_spins.wrapping_add(1);
                    if idle_spins & 1023 != 0 {
                        continue;
                    }
                }
                session.tick(
                    now,
                    &mut Io {
                        sink: &mut *sink,
                        replies: Some(&mut self.replies),
                    },
                );
                if self.force_reconnect_s != 0
                    && now - start > self.force_reconnect_s as u64 * freq()
                    && !stopping
                {
                    self.force_reconnect_s = 0;
                    self.cleanup();
                    return Err("forced reconnect (VS_FORCE_RECONNECT_S)".into());
                }
                if !stopping && stop.load(Ordering::Relaxed) {
                    stopping = true;
                    stop_deadline = now + (3.5 * freq() as f64) as u64;
                    session.begin_stop(&mut Io {
                        sink: &mut *sink,
                        replies: Some(&mut self.replies),
                    });
                }
                if stopping && (session.stopped() || now > stop_deadline) {
                    break;
                }
                if !stopping && session.stopped() {
                    self.cleanup();
                    return Err("the phone ended the screen capture session".into());
                }
                // handshake kick: a new configuration can expose its pipes before iOS starts the endpoint.
                // Vendor request 0x40/0x40 wValue=wIndex=0x6400, then a PING, once per stage.
                let st = session.state();
                let no_ping = st == State::WaitPing && now - start > freq();
                let no_sync = st == State::Handshake
                    && session.stats().syncs.load(Ordering::Relaxed) == 0
                    && now - start > 3 * freq();
                if (no_ping && self.kicks == 0)
                    || (no_sync && self.kicks < 2 && !self.kicked_after_ping)
                {
                    let kr = unsafe {
                        (a.usb_control_msg)(
                            self.h,
                            0x40,
                            0x40,
                            0x6400,
                            0x6400,
                            std::ptr::null_mut(),
                            0,
                            1000,
                        )
                    };
                    let mut ping = [0u8; 16];
                    write_ping(&mut ping, self.opt.ping_a);
                    self.replies.send(&ping);
                    crate::warn!(
                        "handshake stalled ({}); sent the 0x40/0x40/0x6400 kick ({kr}) and a PING",
                        if no_ping {
                            "no PING after 1 s"
                        } else {
                            "PING but no SYNC after 3 s"
                        }
                    );
                    self.kicks += 1;
                    if no_sync {
                        self.kicked_after_ping = true;
                    }
                }
                if session.state() == State::WaitPing && now - start > 5 * freq() && !stopping {
                    self.cleanup();
                    return Err("the phone exposed its QuickTime interface but never started the session (no PING). Its capture service is probably stuck after an interrupted session: restart the iPhone, unlock it, and retry. (Also check it is unlocked with the screen on.)".into());
                }
                continue;
            }
            if r < 0 {
                let e = format!(
                    "bulk read failed: {r} {} (phone unplugged or locked?)",
                    a.last_error()
                );
                self.cleanup();
                return Err(e);
            }
            let win = self.reads[i].win;
            if self.rec.is_open() {
                self.rec.record(
                    0,
                    unsafe { std::slice::from_raw_parts(win, r as usize) },
                    now,
                );
            }
            if !session.on_read_complete(
                win,
                r as u32,
                now,
                &mut Io {
                    sink: &mut *sink,
                    replies: Some(&mut self.replies),
                },
            ) {
                let e = format!("protocol: {}", session.last_error());
                self.cleanup();
                return Err(e);
            }
            if (r as u32) < self.xfer {
                self.short_reads.fetch_add(1, Ordering::Relaxed);
            }
            if !stopping && stop.load(Ordering::Relaxed) {
                stopping = true;
                stop_deadline = now + (3.5 * freq() as f64) as u64;
                session.begin_stop(&mut Io {
                    sink: &mut *sink,
                    replies: Some(&mut self.replies),
                });
            }
            if stopping && (session.stopped() || now > stop_deadline) {
                break;
            }
            if !stopping && session.stopped() {
                self.cleanup();
                return Err("the phone ended the screen capture session".into());
            }
            if !self.submit_with(session, i) {
                let e = format!("resubmitting a bulk read failed: {}", a.last_error());
                self.cleanup();
                return Err(e);
            }
            i = (i + 1) % qd;
        }
        crate::info!(
            "screen capture session stopped ({})",
            if session.stopped() {
                "device released its clocks"
            } else {
                "timeout"
            }
        );
        self.cleanup();
        Ok(())
    }

    fn cleanup(&mut self) {
        if self.h.is_null() {
            return;
        }
        let a = libusb0::api();
        self.mux.close();
        if let Some(port) = self.user_port.take() {
            for rd in self.reads.iter_mut() {
                if let Some(u) = rd.user.as_mut()
                    && !u.cancel_and_wait(&port, 200)
                {
                    crate::warn!("a bulk read did not finish after cancel; its request is leaked");
                }
            }
        }
        for rd in self.reads.iter_mut() {
            if !rd.ctx.is_null() {
                unsafe {
                    (a.usb_cancel_async)(rd.ctx);
                    (a.usb_reap_async)(rd.ctx, 200); // the IRP must be finished before its OVERLAPPED is freed
                    (a.usb_free_async)(&mut rd.ctx);
                }
            }
        }
        self.reads.clear();
        self.replies.destroy();
        unsafe {
            if self.claimed {
                (a.usb_release_interface)(self.h, self.layout.iface as i32);
            }
            let _cfg = UsbConfigLock::default(); // csmuxd reattaches after the reset, not in the middle of it
            // back to normal mode so the next start skips the ~6 s stale-configuration cycle
            let r = (a.usb_control_msg)(self.h, 0x40, 0x52, 0, 0, std::ptr::null_mut(), 0, 1000);
            let sc = (a.usb_set_configuration)(self.h, 1);
            let rr = (a.usb_reset)(self.h);
            crate::verbose!(
                "screen capture mode off: disable {r}, configuration 1 {sc}, port reset {rr}"
            );
            (a.usb_close)(self.h);
        }
        self.h = std::ptr::null_mut();
        self.claimed = false;
    }
}

impl IngestSource for ValeriaUsbSource {
    fn open(&mut self, o: &Options, _sink: &mut dyn FrameSink) -> Result<(), String> {
        self.opt = o.clone();
        libusb0::load()?;
        self.xfer = ((o.usb_xfer_kb * 1024) & !511).max(512);
        self.qd = o.usb_queue_depth.min(32);
        let s = ValeriaSession::new(o.session_config(), 32 << 20)
            .map_err(|e| format!("session init: {e}"))?;
        self.stats = Some(s.stats().clone());
        self.session = Some(s);
        if let Some(p) = &o.record_path {
            self.rec.open(p, self.xfer)?;
            crate::info!("recording the USB session to {}", p.display());
        }
        // an absent, locked or busy phone is not an error: run() keeps retrying
        if let Err(e) = self.connect() {
            self.cleanup();
            if self.stop_requested() {
                return Err(e);
            }
            crate::warn!("phone not ready yet: {e}");
            crate::info!("waiting for the phone (plug it in / unlock it; Ctrl+C to quit) ...");
            self.last_retry_err = e;
            self.pending_connect = true;
        }
        Ok(())
    }

    fn run(&mut self, stop: &AtomicBool, sink: &mut dyn FrameSink) -> Result<(), String> {
        self.stop = stop as *const AtomicBool;
        let mut need_connect = std::mem::take(&mut self.pending_connect);
        loop {
            if !need_connect {
                match self.stream_once(stop, sink) {
                    Ok(()) => return Ok(()),
                    Err(e) => {
                        if stop.load(Ordering::SeqCst) {
                            return Ok(());
                        }
                        crate::warn!("connection to the phone lost: {e}");
                        crate::info!(
                            "reconnecting (unlock the phone if it is locked; Ctrl+C to quit) ..."
                        );
                        self.last_retry_err.clear();
                    }
                }
            }
            need_connect = false;
            self.sess().reset_for_replay();
            let t0 = qpc();
            while !stop.load(Ordering::SeqCst) {
                match self.connect() {
                    Ok(()) => {
                        crate::info!(
                            "connected ({:.0} ms after the first attempt)",
                            ticks_to_us((qpc() - t0) as i64) / 1000.0
                        );
                        break;
                    }
                    Err(e) => {
                        self.cleanup();
                        if e != self.last_retry_err {
                            crate::info!("  still waiting: {e}");
                        }
                        self.last_retry_err = e;
                        for _ in 0..2 {
                            if stop.load(Ordering::SeqCst) {
                                break;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(50));
                        }
                    }
                }
            }
            if stop.load(Ordering::SeqCst) {
                return Ok(());
            }
        }
    }

    fn status_fn(&self) -> StatusFn {
        let stats = self.stats.clone();
        let short = self.short_reads.clone();
        let rs = self.replies.sh.clone();
        Box::new(move || {
            let mut s = stats.as_ref().map(|s| s.status()).unwrap_or_default();
            s += &format!(
                " | usb short {} out {}",
                short.load(Ordering::Relaxed),
                rs.sent.load(Ordering::Relaxed)
            );
            let (e, d) = (
                rs.errors.load(Ordering::Relaxed),
                rs.dropped.load(Ordering::Relaxed),
            );
            if e != 0 || d != 0 {
                s += &format!(" OUT-ERR {e}/{d}");
            }
            s
        })
    }

    fn bytes_in_fn(&self) -> Option<Box<dyn Fn() -> u64 + Send>> {
        let s = self.stats.clone()?;
        Some(Box::new(move || s.bytes_in.load(Ordering::Relaxed)))
    }

    fn close(&mut self) {
        if libusb0::load().is_ok() {
            self.cleanup();
        }
        self.rec.close();
    }
}

type DeviceValues = (String, String, String, String);
static DEVICE_VALUES: std::sync::Mutex<Vec<(String, DeviceValues)>> =
    std::sync::Mutex::new(Vec::new());

fn device_values_cached(serial: &str) -> Option<DeviceValues> {
    let v = DEVICE_VALUES.lock().unwrap_or_else(|e| e.into_inner());
    v.iter().find(|(s, _)| s == serial).map(|(_, d)| d.clone())
}

fn cache_device_values(serial: &str, d: DeviceValues) {
    let mut v = DEVICE_VALUES.lock().unwrap_or_else(|e| e.into_inner());
    v.retain(|(s, _)| s != serial);
    v.push((serial.to_string(), d));
}

pub fn run_usb_restore(o: &Options) -> i32 {
    let a = match libusb0::load() {
        Ok(a) => a,
        Err(e) => {
            crate::error!("{e}");
            return 1;
        }
    };
    let d = match open_apple(&o.udid) {
        Ok(d) => d,
        Err(e) => {
            crate::error!("{e}");
            return 1;
        }
    };
    if !qt_of(&d).found {
        crate::info!(
            "phone {} is in normal mode ({} configurations); nothing to restore",
            d.serial,
            d.num_configs
        );
        unsafe { (a.usb_close)(d.h) };
        return 0;
    }
    let r = unsafe { (a.usb_control_msg)(d.h, 0x40, 0x52, 0, 0, std::ptr::null_mut(), 0, 1000) };
    unsafe { (a.usb_close)(d.h) };
    crate::info!("QuickTime disable request sent ({r}); the phone re-enumerates in normal mode");
    0
}
