//! The hw microphone as a USB device: a USB Audio Class 1 (or 2) microphone served over USB/IP on
//! 127.0.0.1 for usbip-win2, so Windows' own usbaudio(2).sys creates the endpoint.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddrV4, TcpListener, TcpStream};
use std::os::windows::io::AsRawSocket;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Networking::WinSock::{
    POLLRDNORM, SO_EXCLUSIVEADDRUSE, SOCKET, SOL_SOCKET, WSAPOLLFD, WSAPoll, setsockopt,
};
use windows::Win32::System::Services::{
    CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatus, SC_MANAGER_CONNECT,
    SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_STATUS,
};
use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, SetWaitableTimer,
    TIMER_ALL_ACCESS, WaitForSingleObject,
};
use windows::core::w;

use crate::console::{EV_HW, Ev, from_wide, hot_event};
use crate::frame_types::HwTiming;
use crate::hwout::{ATTACH_TIMEOUT, Ctx, HwState, Ready, hw_state, jitter_config, pull_ring, set_hw_state};
use crate::ipc;
use crate::jitter::JitterBuffer;
use crate::pcm;
use crate::qpc::{qpc, qpc_freq};

/// usbipd-win (phones and WSL) holds 3240.
pub const PORT: u16 = 3241;
pub const BUS_ID: &str = "1-1";
/// Bump with any descriptor or string change: it goes into the serial.
pub const DESCRIPTOR_VERSION: i32 = 2;
/// The same for the class 2 descriptors.
pub const UAC2_DESCRIPTOR_VERSION: i32 = 4;
pub const BRAND: &str = "Tether";
pub const RATE: u32 = 48000;
pub const FRAMES_PER_PACKET: u32 = RATE / 1000;
pub const PACKET_BYTES: u32 = FRAMES_PER_PACKET * 2;
pub const UAC2_FRAMES_PER_PACKET: u32 = RATE / 8000;
/// One spare frame, as asynchronous endpoints declare.
pub const UAC2_MAX_PACKET: u32 = (UAC2_FRAMES_PER_PACKET + 1) * 2;
const CLOCK_ID: u8 = 0x10;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UsbClass {
    /// USB Audio Class 1, full speed, 1 ms packets (usbaudio.sys).
    #[default]
    Uac1,
    /// USB Audio Class 2, high speed, 125 us packets (usbaudio2.sys).
    Uac2,
}

impl UsbClass {
    pub fn from_option(v: u8) -> UsbClass {
        if v == 2 {
            UsbClass::Uac2
        } else {
            UsbClass::Uac1
        }
    }
    pub fn packet_us(self) -> u32 {
        match self {
            UsbClass::Uac1 => 1000,
            UsbClass::Uac2 => 125,
        }
    }
    pub fn frames_per_packet(self) -> u32 {
        match self {
            UsbClass::Uac1 => FRAMES_PER_PACKET,
            UsbClass::Uac2 => UAC2_FRAMES_PER_PACKET,
        }
    }
    /// USB_SPEED_FULL or USB_SPEED_HIGH.
    pub fn speed(self) -> u32 {
        match self {
            UsbClass::Uac1 => 2,
            UsbClass::Uac2 => 3,
        }
    }
    pub fn protocol(self) -> u8 {
        match self {
            UsbClass::Uac1 => 0,
            UsbClass::Uac2 => 0x20,
        }
    }
}
/// Runs "usbip attach" elevated: an unelevated attach can crash the PC (usbip-win2 #113).
pub const ATTACH_TASK: &str = "\\ContinuityMicrophone\\Attach USB microphone";
pub const SETUP_TASK: &str = "\\ContinuityMicrophone\\Set up USB microphone";

/// usbaudio.sys uses the terminal string, usbaudio2.sys the terminal type and function string.
pub fn endpoint_name(product: &str, class: UsbClass) -> String {
    let phone = if product.is_empty() {
        "iPhone"
    } else {
        product
    };
    match class {
        UsbClass::Uac1 => format!("{phone} Microphone ({BRAND})"),
        UsbClass::Uac2 => format!("Microphone ({phone} {BRAND})"),
    }
}

/// pid.codes shared test VID/PID.
pub const VID: u16 = 0x1209;
pub const PID: u16 = 0x0001;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn string_descriptor(s: &str) -> Vec<u8> {
    let units: Vec<u16> = s.encode_utf16().collect();
    let mut d = vec![0u8; 2 + units.len() * 2];
    d[0] = d.len().min(254) as u8;
    d[1] = 3;
    let mut i = 0;
    while i < units.len() && 2 + i * 2 + 1 < 254 {
        d[2 + i * 2] = units[i] as u8;
        d[3 + i * 2] = (units[i] >> 8) as u8;
        i += 1;
    }
    let n = d[0] as usize;
    d.resize(n, 0);
    d
}

fn hex(p: &[u8]) -> String {
    p.iter().take(16).map(|b| format!("{b:02X}")).collect()
}

fn system_dir() -> String {
    let mut buf = [0u16; 260];
    let n = unsafe { GetSystemDirectoryW(Some(&mut buf)) } as usize;
    from_wide(&buf[..n.min(buf.len())])
}

/// Waits up to 10 s; None if it could not start.
fn run_hidden(exe: &str, args: &[&str]) -> Option<u32> {
    run_hidden_within(exe, args, Duration::from_secs(10)).map(|c| c.unwrap_or(1))
}

/// Waits up to `limit`; None if it could not start, Some(None) if it still runs (left running).
fn run_hidden_within(exe: &str, args: &[&str], limit: Duration) -> Option<Option<u32>> {
    if !trusted(exe) {
        return None;
    }
    let mut child = Command::new(exe)
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let start = Instant::now();
    loop {
        if let Ok(Some(st)) = child.try_wait() {
            return Some(Some(st.code().unwrap_or(1) as u32));
        }
        if start.elapsed() > limit {
            return Some(None);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn schtasks() -> String {
    format!("{}\\schtasks.exe", system_dir())
}

pub fn client_installed() -> bool {
    unsafe {
        let Ok(scm) = OpenSCManagerW(None, None, SC_MANAGER_CONNECT) else {
            return false;
        };
        let mut running = false;
        if let Ok(s) = OpenServiceW(scm, w!("usbip2_ude"), SERVICE_QUERY_STATUS) {
            let mut st = SERVICE_STATUS::default();
            running =
                QueryServiceStatus(s, &mut st).is_ok() && st.dwCurrentState == SERVICE_RUNNING;
            let _ = CloseServiceHandle(s);
        }
        let _ = CloseServiceHandle(scm);
        running
    }
}

pub fn attach_task_installed() -> bool {
    run_hidden(&schtasks(), &["/query", "/tn", ATTACH_TASK]) == Some(0)
}

/// Returns at once; the client connects within about a second.
pub fn run_attach_task() -> Result<(), String> {
    // a scheduled task runs without our environment: a test copy (TETHERLY_INSTANCE) never uses it
    if tetherly_windows::instance::active() {
        return Err("TETHERLY_INSTANCE is set (test copy): no attach task".into());
    }
    match run_hidden(&schtasks(), &["/run", "/tn", ATTACH_TASK]) {
        None => Err("could not start schtasks.exe to run the attach task".into()),
        Some(0) => Ok(()),
        Some(code) => Err(format!(
            "the attach task did not start (exit code {code}); run install"
        )),
    }
}

pub fn run_setup_task() {
    if tetherly_windows::instance::active() {
        return;
    }
    let _ = run_hidden(&schtasks(), &["/run", "/tn", SETUP_TASK]);
}

pub fn capture(exe: &str, args: &[&str]) -> String {
    if !trusted(exe) {
        return String::new();
    }
    match Command::new(exe)
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .output()
    {
        Ok(o) => {
            let mut s = String::from_utf8_lossy(&o.stdout).into_owned();
            s += &String::from_utf8_lossy(&o.stderr);
            s
        }
        Err(_) => String::new(),
    }
}

pub fn usbip_exe() -> String {
    tetherly_windows::setup::sys::program_files()
        .join("USBip")
        .join("usbip.exe")
        .to_string_lossy()
        .into_owned()
}

/// usbip.exe runs only from Program Files and only with usbip-win2's signature (checked once
/// per path per process). schtasks.exe is Windows' own, from the system folder (admin-only
/// writes); it never carries usbip-win2's signature, so checking it for one would fail every
/// task query and run.
fn trusted(exe: &str) -> bool {
    use std::collections::HashMap;
    use std::sync::OnceLock;
    if exe.eq_ignore_ascii_case(&schtasks()) {
        return true;
    }
    static SEEN: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();
    let mut seen = SEEN.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    *seen.entry(exe.to_string()).or_insert_with(|| {
        match tetherly_windows::setup::sys::signed_by(std::path::Path::new(exe), crate::install::USBIP_SIGNER) {
            Ok(()) => true,
            Err(e) => {
                crate::log_info!("not running {exe}: {e}");
                false
            }
        }
    })
}

/// Closing our socket alone leaves the device for 15 to 20 s while the client retries.
pub fn detach(port: u16) {
    let known = VHCI_PORT.lock().unwrap_or_else(|e| e.into_inner()).filter(|(server, _)| *server == port).map(|(_, p)| p);
    // "Port 01: device in use ..." followed by "-> usbip://127.0.0.1:3241/1-1".
    let found = known.or_else(|| port_for(&capture(&usbip_exe(), &["port"]), port));
    if let Some(p) = found {
        let ps = p.to_string();
        let r = run_hidden_within(&usbip_exe(), &["detach", "-p", &ps], DETACH_WAIT);
        match r {
            Some(Some(0)) => {}
            // Windows was still setting the device up: the detach goes through once it is done
            Some(None) => crate::log_info!("USB microphone: usbip detach -p {p} is still running after {} ms; not waiting for it", DETACH_WAIT.as_millis()),
            other => crate::log_warn!("USB microphone: usbip detach -p {p} failed (exit code {})", other.flatten().unwrap_or(1)),
        }
    }
}

/// How long a stop waits for `usbip detach`. It takes 40 to 200 ms; while Windows is still
/// installing the device it took over 10 s, longer than the row's whole stop timeout.
const DETACH_WAIT: Duration = Duration::from_millis(500);

/// The running session's number; bumped when one starts and when it ends.
static SESSION: AtomicU64 = AtomicU64::new(0);
/// (our server port, the vhci port our device sits on) while a session runs: looked up in the
/// background when the session starts, so a stop does not pay for `usbip port` (50 to 400 ms).
static VHCI_PORT: Mutex<Option<(u16, i32)>> = Mutex::new(None);

fn remember_vhci_port(sid: u64, port: u16) {
    // the port is listed once the import is through; the second look covers a slow one
    for wait in [Duration::from_millis(300), Duration::from_secs(2)] {
        std::thread::sleep(wait);
        if SESSION.load(Ordering::SeqCst) != sid {
            return;
        }
        if let Some(p) = port_for(&capture(&usbip_exe(), &["port"]), port) {
            let mut g = VHCI_PORT.lock().unwrap_or_else(|e| e.into_inner());
            if SESSION.load(Ordering::SeqCst) == sid {
                *g = Some((port, p));
            }
            return;
        }
    }
}

/// Ends the server's wait on its listener (200 ms at a time) with a connection that says
/// nothing, so a stop is seen at once. Call after the stop flag is set.
pub fn wake_listener(port: u16) {
    let addr = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, port));
    let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(100));
}

pub fn port_for(out: &str, port: u16) -> Option<i32> {
    let ours = format!("usbip://127.0.0.1:{port}/{BUS_ID}");
    let mut current = -1;
    for line in out.split('\n') {
        if let Some(rest) = line.strip_prefix("Port ") {
            current = atoi(rest);
        }
        if current > 0 && line.contains(&ours) {
            return Some(current);
        }
    }
    None
}

fn atoi(s: &str) -> i32 {
    let s = s.trim_start();
    let d: String = s.chars().take_while(|c| c.is_ascii_digit()).collect();
    d.parse().unwrap_or(0)
}

/// Windows keys a device and its name by serial; usbip-win2 takes at most 15 characters.
pub fn serial_for(udid: &str) -> String {
    let key = if udid.is_empty() { "synthetic" } else { udid };
    let mut h: u64 = 1469598103934665603; // FNV-1a
    for c in key.bytes() {
        h = (h ^ c as u64).wrapping_mul(1099511628211);
    }
    format!("{:012X}", h & 0xFFFF_FFFF_FFFF)
}

pub struct Identity {
    /// the phone's name (the terminal's name is "<it> Microphone")
    pub product: String,
    pub serial: String,
}

/// Descriptors and endpoint 0, no I/O.
pub struct Device {
    dev: Vec<u8>,
    cfg: Vec<u8>,
    strings: Vec<Vec<u8>>,
    config: u8,
    alt: u8,
    rate: u32,
    /// 1/256 dB
    volume: i16,
    mute: bool,
    gain: Arc<AtomicU32>,
    class: UsbClass,
}

impl Device {
    pub fn new(id: &Identity) -> Self {
        Self::with_class(id, UsbClass::Uac1)
    }

    pub fn with_class(id: &Identity, class: UsbClass) -> Self {
        let (dev, cfg) = match class {
            UsbClass::Uac1 => Self::uac1_descriptors(),
            UsbClass::Uac2 => Self::uac2_descriptors(),
        };
        let phone = if id.product.is_empty() {
            "iPhone"
        } else {
            &id.product
        };
        let mut strings = vec![
            vec![4, 3, 0x09, 0x04],
            string_descriptor(BRAND),
            string_descriptor(BRAND),
            string_descriptor(&id.serial),
            string_descriptor(&format!("{phone} Microphone")),
        ];
        if class == UsbClass::Uac2 {
            strings.push(string_descriptor(&format!("{phone} {BRAND}")));
        }
        Self {
            dev,
            cfg,
            strings,
            config: 0,
            alt: 0,
            rate: RATE,
            volume: 0,
            mute: false,
            gain: Arc::new(AtomicU32::new(1.0f32.to_bits())),
            class,
        }
    }

    fn uac1_descriptors() -> (Vec<u8>, Vec<u8>) {
        let dev = vec![
            18,
            1,
            0x00,
            0x02, // USB 2.0
            0,
            0,
            0,
            64, // class per interface, ep0 64 bytes
            VID as u8,
            (VID >> 8) as u8,
            PID as u8,
            (PID >> 8) as u8, //
            0x01,
            0x01, // bcdDevice 1.01
            1,
            2,
            3,
            1,
        ];
        let (pkt_lo, pkt_hi) = (PACKET_BYTES as u8, (PACKET_BYTES >> 8) as u8);
        let (r0, r1, r2) = (RATE as u8, (RATE >> 8) as u8, (RATE >> 16) as u8);
        #[rustfmt::skip]
        let mut cfg: Vec<u8> = vec![
            9, 2, 0, 0, 2, 1, 0, 0x80, 50, // configuration (length patched below), bus powered 100 mA
            // Interface 0: audio control
            9, 4, 0, 0, 0, 1, 1, 0, 0,
            9, 0x24, 1, 0x00, 0x01, 39, 0, 1, 1, // header: UAC 1.0, 39 bytes, streaming interface 1
            12, 0x24, 2, 1, 0x01, 0x02, 0, 1, 0, 0, 0, 4, // input terminal 1: microphone, mono, string 4
            // feature unit 3: else Windows adds a software level that starts at -20 dB
            9, 0x24, 6, 3, 1, 1, 0x03, 0x00, 0,
            9, 0x24, 3, 2, 0x01, 0x01, 0, 3, 0, // output terminal 2: USB streaming, from 3
            // Interface 1: audio streaming. Alt 0 has no bandwidth; alt 1 streams.
            9, 4, 1, 0, 0, 1, 2, 0, 0,
            9, 4, 1, 1, 1, 1, 2, 0, 0,
            7, 0x24, 1, 2, 1, 0x01, 0x00, // general: terminal 2, PCM
            11, 0x24, 2, 1, 1, 2, 16, 1, r0, r1, r2, // format type I: mono, 16-bit, 48 kHz
            9, 5, 0x81, 0x05, pkt_lo, pkt_hi, 1, 0, 0, // iso IN, asynchronous, 1 ms
            7, 0x25, 1, 0, 0, 0, 0, // iso endpoint general
        ];
        let n = cfg.len();
        cfg[2] = n as u8;
        cfg[3] = (n >> 8) as u8;
        (dev, cfg)
    }

    fn uac2_descriptors() -> (Vec<u8>, Vec<u8>) {
        let dev = vec![
            18,
            1,
            0x00,
            0x02, // USB 2.0
            0xEF,
            0x02,
            0x01,
            64, // miscellaneous / common class / interface association, ep0 64 bytes
            VID as u8,
            (VID >> 8) as u8,
            PID as u8,
            (PID >> 8) as u8, //
            0x01,
            0x02, // bcdDevice 2.01
            1,
            2,
            3,
            1,
        ];
        let (mp_lo, mp_hi) = (UAC2_MAX_PACKET as u8, (UAC2_MAX_PACKET >> 8) as u8);
        let ac_total: u16 = 9 + 8 + 17 + 14 + 12;
        #[rustfmt::skip]
        let mut cfg: Vec<u8> = vec![
            9, 2, 0, 0, 2, 1, 0, 0x80, 50, // configuration (length patched below), bus powered 100 mA
            8, 0x0B, 0, 2, 1, 0, 0x20, 5, // interface association: interfaces 0 and 1, audio, IP 2.0
            // Interface 0: audio control
            9, 4, 0, 0, 0, 1, 1, 0x20, 5,
            9, 0x24, 1, 0x00, 0x02, 0x03, ac_total as u8, (ac_total >> 8) as u8, 0, // header: ADC 2.0, microphone
            8, 0x24, 0x0A, CLOCK_ID, 0x01, 0x01, 0, 0, // clock source: internal fixed, frequency read-only
            17, 0x24, 2, 1, 0x01, 0x02, 0, CLOCK_ID, 1, 0, 0, 0, 0, 0, 0, 0, 4, // input terminal 1: microphone, mono
            14, 0x24, 6, 3, 1, 0x0F, 0, 0, 0, 0, 0, 0, 0, 0, // feature unit 3: master mute and volume
            12, 0x24, 3, 2, 0x01, 0x01, 0, 3, CLOCK_ID, 0, 0, 0, // output terminal 2: USB streaming, from 3
            // Interface 1: audio streaming. Alt 0 has no bandwidth; alt 1 streams.
            9, 4, 1, 0, 0, 1, 2, 0x20, 5,
            9, 4, 1, 1, 1, 1, 2, 0x20, 5,
            16, 0x24, 1, 2, 0, 1, 0x01, 0, 0, 0, 1, 0, 0, 0, 0, 0, // general: terminal 2, PCM, 1 ch
            6, 0x24, 2, 1, 2, 16, // format type I: 2-byte subslot, 16 bits
            7, 5, 0x81, 0x05, mp_lo, mp_hi, 1, // iso IN, asynchronous, every microframe
            8, 0x25, 1, 0, 0, 0, 0, 0, // iso endpoint general
        ];
        let n = cfg.len();
        cfg[2] = n as u8;
        cfg[3] = (n >> 8) as u8;
        (dev, cfg)
    }

    pub fn class(&self) -> UsbClass {
        self.class
    }

    pub fn device_descriptor(&self) -> &[u8] {
        &self.dev
    }
    pub fn config_descriptor(&self) -> &[u8] {
        &self.cfg
    }
    pub fn streaming_alt(&self) -> u8 {
        self.alt
    }
    /// Windows' slider level: 1.0 at 0 dB, 0 when muted.
    pub fn gain(&self) -> f32 {
        f32::from_bits(self.gain.load(Ordering::Relaxed))
    }
    pub fn gain_handle(&self) -> Arc<AtomicU32> {
        self.gain.clone()
    }
    pub fn sample_rate(&self) -> u32 {
        self.rate
    }

    fn update_gain(&mut self) {
        let v = self.volume.clamp(-60 * 256, 0);
        let g = if self.mute {
            0.0
        } else {
            10f32.powf(v as f32 / 256.0 / 20.0)
        };
        self.gain.store(g.to_bits(), Ordering::Relaxed);
    }

    /// False = stall.
    pub fn control(&mut self, s: &[u8], out: &[u8], input: &mut Vec<u8>) -> bool {
        let (rt, req) = (s[0], s[1]);
        let value = u16::from_le_bytes([s[2], s[3]]);
        let index = u16::from_le_bytes([s[4], s[5]]);
        let length = u16::from_le_bytes([s[6], s[7]]) as usize;
        input.clear();
        let reply = |input: &mut Vec<u8>, d: &[u8]| {
            input.extend_from_slice(&d[..d.len().min(length)]);
            true
        };
        match rt & 0x60 {
            0x00 => match req {
                6 => {
                    let (ty, idx) = ((value >> 8) as u8, value as u8 as usize);
                    match ty {
                        1 => reply(input, &self.dev.clone()),
                        2 => reply(input, &self.cfg.clone()),
                        3 if idx < self.strings.len() => reply(input, &self.strings[idx].clone()),
                        // device qualifier: a high-speed device must answer it
                        6 if self.class == UsbClass::Uac2 => {
                            reply(input, &[10, 6, 0x00, 0x02, 0xEF, 0x02, 0x01, 64, 0, 0])
                        }
                        _ => false, // device qualifier (full speed only), BOS, MS OS strings
                    }
                }
                5 => true, // SET_ADDRESS
                9 => {
                    self.config = value as u8;
                    self.alt = 0;
                    true
                }
                8 => reply(input, &[self.config]),
                0 => reply(input, &[0, 0]), // GET_STATUS
                11 => {
                    // SET_INTERFACE
                    if index & 0xFF == 1 && value <= 1 {
                        self.alt = value as u8;
                        return true;
                    }
                    index & 0xFF == 0 && value == 0
                }
                10 => reply(input, &[if index & 0xFF == 1 { self.alt } else { 0 }]), // GET_INTERFACE
                1 | 3 => true, // CLEAR_FEATURE, SET_FEATURE
                _ => false,
            },
            0x20 if self.class == UsbClass::Uac2 => {
                self.control_uac2(rt, req, value, index, out, input, length)
            }
            0x20 => {
                // feature unit 3: mute (1) and volume (2), master channel
                if rt & 0x1F == 1 && index == 0x0300 && value & 0xFF == 0 {
                    let cs = (value >> 8) as u8;
                    if cs == 1 {
                        if req == 0x01 && !out.is_empty() {
                            self.mute = out[0] != 0;
                            self.update_gain();
                            return true;
                        }
                        if req == 0x81 {
                            return reply(input, &[self.mute as u8]);
                        }
                    } else if cs == 2 {
                        if req == 0x01 && out.len() >= 2 {
                            self.volume = i16::from_le_bytes([out[0], out[1]]);
                            self.update_gain();
                            return true;
                        }
                        // CUR, MIN -60 dB, MAX 0 dB, RES 1 dB
                        let v: i16 = match req {
                            0x81 => self.volume,
                            0x82 => -60 * 256,
                            0x83 => 0,
                            0x84 => 256,
                            _ => 1,
                        };
                        if (0x81..=0x84).contains(&req) {
                            return reply(input, &v.to_le_bytes());
                        }
                    }
                    return false;
                }
                // sampling frequency (UAC1 5.2.3.2.3.1)
                if rt & 0x1F == 2 && (value >> 8) == 1 {
                    if req == 0x01 && out.len() >= 3 {
                        self.rate = out[0] as u32 | (out[1] as u32) << 8 | (out[2] as u32) << 16;
                        return true;
                    }
                    if (0x81..=0x84).contains(&req) {
                        let r = if req == 0x84 { 0 } else { RATE };
                        return reply(input, &[r as u8, (r >> 8) as u8, (r >> 16) as u8]);
                    }
                }
                false
            }
            _ => false,
        }
    }
}

impl Device {
    #[allow(clippy::too_many_arguments)]
    fn control_uac2(
        &mut self,
        rt: u8,
        req: u8,
        value: u16,
        index: u16,
        out: &[u8],
        input: &mut Vec<u8>,
        length: usize,
    ) -> bool {
        let reply = |input: &mut Vec<u8>, d: &[u8]| {
            input.extend_from_slice(&d[..d.len().min(length)]);
            true
        };
        let (entity, iface, cs, cn) = (
            (index >> 8) as u8,
            index as u8,
            (value >> 8) as u8,
            value as u8,
        );
        let get = rt & 0x80 != 0;
        if rt & 0x1F != 1 || iface != 0 || cn != 0 {
            return false;
        }
        match (entity, cs, req, get) {
            // clock source: frequency and validity
            (CLOCK_ID, 1, 1, true) => reply(input, &RATE.to_le_bytes()),
            (CLOCK_ID, 1, 2, true) => {
                let mut r = vec![1, 0];
                for v in [RATE, RATE, 0] {
                    r.extend_from_slice(&v.to_le_bytes());
                }
                reply(input, &r)
            }
            (CLOCK_ID, 1, 1, false) => {
                out.len() >= 4 && u32::from_le_bytes([out[0], out[1], out[2], out[3]]) == RATE
            }
            (CLOCK_ID, 2, 1, true) => reply(input, &[1]),
            // volume in 1/256 dB, -60..0 dB in 1 dB steps
            (3, 1, 1, true) => reply(input, &[self.mute as u8]),
            (3, 1, 1, false) if !out.is_empty() => {
                self.mute = out[0] != 0;
                self.update_gain();
                true
            }
            (3, 2, 1, true) => reply(input, &self.volume.to_le_bytes()),
            (3, 2, 1, false) if out.len() >= 2 => {
                self.volume = i16::from_le_bytes([out[0], out[1]]);
                self.update_gain();
                true
            }
            (3, 2, 2, true) => {
                let mut r = vec![1, 0];
                for v in [-60i16 * 256, 0, 256] {
                    r.extend_from_slice(&v.to_le_bytes());
                }
                reply(input, &r)
            }
            _ => false,
        }
    }
}

/// USB/IP framing (big-endian).
pub mod wire {
    pub const VERSION: u16 = 0x0111;
    pub const OP_REQ_DEVLIST: u16 = 0x8005;
    pub const OP_REP_DEVLIST: u16 = 0x0005;
    pub const OP_REQ_IMPORT: u16 = 0x8003;
    pub const OP_REP_IMPORT: u16 = 0x0003;
    pub const CMD_SUBMIT: u32 = 1;
    pub const CMD_UNLINK: u32 = 2;
    pub const RET_SUBMIT: u32 = 3;
    pub const RET_UNLINK: u32 = 4;
    pub const HEADER_BYTES: usize = 48;
    pub const EPIPE: i32 = -32;
    pub const ECONNRESET: i32 = -104;

    pub fn put16(p: &mut [u8], v: u16) {
        p[..2].copy_from_slice(&v.to_be_bytes());
    }
    pub fn put32(p: &mut [u8], v: u32) {
        p[..4].copy_from_slice(&v.to_be_bytes());
    }
    pub fn get16(p: &[u8]) -> u16 {
        u16::from_be_bytes([p[0], p[1]])
    }
    pub fn get32(p: &[u8]) -> u32 {
        u32::from_be_bytes([p[0], p[1], p[2], p[3]])
    }

    /// The 312-byte usbip_usb_device record (OP_REP_DEVLIST and OP_REP_IMPORT).
    pub fn device_record() -> Vec<u8> {
        device_record_for(super::UsbClass::Uac1)
    }

    pub fn device_record_for(class: super::UsbClass) -> Vec<u8> {
        let mut r = vec![0u8; 312];
        let path = b"/sys/devices/continuitymicrophone/1-1\0";
        r[..path.len()].copy_from_slice(path);
        r[256..260].copy_from_slice(b"1-1\0");
        put32(&mut r[288..], 1); // busnum
        put32(&mut r[292..], 1); // devnum
        put32(&mut r[296..], class.speed()); // USB_SPEED_FULL or USB_SPEED_HIGH
        put16(&mut r[300..], super::VID);
        put16(&mut r[302..], super::PID);
        put16(&mut r[304..], 0x0100);
        r[306] = 0; // class, subclass, protocol: per interface
        r[309] = 1; // bConfigurationValue
        r[310] = 1; // bNumConfigurations
        r[311] = 2; // bNumInterfaces
        r
    }

    pub fn devlist_reply() -> Vec<u8> {
        devlist_reply_for(super::UsbClass::Uac1)
    }

    pub fn devlist_reply_for(class: super::UsbClass) -> Vec<u8> {
        let mut rep = vec![0u8; 12];
        put16(&mut rep[0..], VERSION);
        put16(&mut rep[2..], OP_REP_DEVLIST);
        put32(&mut rep[8..], 1);
        rep.extend_from_slice(&device_record_for(class));
        let p = class.protocol();
        rep.extend_from_slice(&[1, 1, p, 0, 1, 2, p, 0]);
        rep
    }

    /// Status 1 and no record when `busid` is not ours.
    pub fn import_reply(busid: &[u8; 32]) -> Vec<u8> {
        import_reply_for(busid, super::UsbClass::Uac1)
    }

    pub fn import_reply_for(busid: &[u8; 32], class: super::UsbClass) -> Vec<u8> {
        let mut rep = vec![0u8; 8];
        put16(&mut rep[0..], VERSION);
        put16(&mut rep[2..], OP_REP_IMPORT);
        let n = busid.iter().take(31).position(|&c| c == 0).unwrap_or(31);
        if &busid[..n] != super::BUS_ID.as_bytes() {
            put32(&mut rep[4..], 1);
            return rep;
        }
        rep.extend_from_slice(&device_record_for(class));
        rep
    }

    #[allow(clippy::too_many_arguments)]
    pub fn ret_submit(
        seq: u32,
        status: i32,
        actual: u32,
        data: &[u8],
        start_frame: u32,
        packets: u32,
        desc: &[u8],
    ) -> Vec<u8> {
        let mut m = vec![0u8; HEADER_BYTES + data.len() + desc.len()];
        put32(&mut m[0..], RET_SUBMIT);
        put32(&mut m[4..], seq);
        put32(&mut m[20..], status as u32);
        put32(&mut m[24..], actual);
        put32(&mut m[28..], start_frame);
        put32(&mut m[32..], packets);
        m[HEADER_BYTES..HEADER_BYTES + data.len()].copy_from_slice(data);
        m[HEADER_BYTES + data.len()..].copy_from_slice(desc);
        m
    }

    pub fn ret_unlink(seq: u32, status: i32) -> [u8; HEADER_BYTES] {
        let mut m = [0u8; HEADER_BYTES];
        put32(&mut m[0..], RET_UNLINK);
        put32(&mut m[4..], seq);
        put32(&mut m[20..], status as u32);
        m
    }

    /// actual = min(requested, 1 ms) in whole frames, status 0; returns the total frames.
    pub fn complete_iso_descriptors(desc: &mut [u8], packets: u32) -> u32 {
        complete_iso_descriptors_for(desc, packets, super::FRAMES_PER_PACKET)
    }

    pub fn complete_iso_descriptors_for(desc: &mut [u8], packets: u32, max_frames: u32) -> u32 {
        let mut total = 0;
        for i in 0..packets as usize {
            let frames = (get32(&desc[i * 16 + 4..]) / 2).min(max_frames);
            put32(&mut desc[i * 16 + 8..], frames * 2);
            put32(&mut desc[i * 16 + 12..], 0);
            total += frames;
        }
        total
    }
}

use wire::*;

pub(crate) fn server_loop(ctx: &Ctx, ready: Ready) {
    let fail = |ready: &Ready| {
        let _ = ready.send(Err(format!(
            "USB microphone: cannot listen on 127.0.0.1:{} (in use?)",
            ctx.opt.usbip_port
        )));
    };
    let Ok(sock) = socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    ) else {
        return fail(&ready);
    };
    let one = 1i32.to_ne_bytes();
    unsafe {
        setsockopt(
            SOCKET(sock.as_raw_socket() as usize),
            SOL_SOCKET,
            SO_EXCLUSIVEADDRUSE,
            Some(&one),
        );
    }
    // a test copy (TETHERLY_INSTANCE) takes any free port: its attach task never runs
    let addr = SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, tetherly_windows::instance::port(ctx.opt.usbip_port));
    if sock.bind(&addr.into()).is_err() || sock.listen(4).is_err() {
        return fail(&ready);
    }
    let listener: TcpListener = sock.into();
    let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
    let class = UsbClass::from_option(ctx.opt.usb_class);
    let mut dev = Device::with_class(
        &Identity {
            product: ctx.ep.product.clone(),
            serial: ctx.ep.serial.clone(),
        },
        class,
    );
    let info = match class {
        UsbClass::Uac1 => format!(
            "\"{}\", USB Audio Class 1 over USB/IP 127.0.0.1:{port}, {RATE} Hz 1 ch int16, 1 ms packets",
            ctx.ep.name
        ),
        UsbClass::Uac2 => {
            format!(
                "\"{}\", USB Audio Class 2 (high speed) over USB/IP 127.0.0.1:{port}, {RATE} Hz 1 ch int16, 125 us packets",
                ctx.ep.name
            )
        }
    };
    ctx.stats.device_rate.store(RATE, Ordering::SeqCst);
    let _ = ready.send(Ok((info, port)));
    if ctx.opt.usbip_attach {
        set_hw_state(HwState::Attaching);
        if let Err(e) = run_attach_task() {
            crate::log_warn!("USB microphone: {e}");
            set_hw_state(HwState::Failed(i18n::tf("mic.backend.attachTaskFailed", &[("error", &e)])));
        }
    }
    let _mm = crate::hot::raise_audio_thread(
        &ctx.opt,
        tetherly_windows::cpu::Role::UsbipPacing,
        "usb microphone",
    );
    let raw = SOCKET(listener.as_raw_socket() as usize);
    while !ctx.stop.load(Ordering::Relaxed) {
        let mut fds = [WSAPOLLFD {
            fd: raw,
            events: POLLRDNORM,
            revents: Default::default(),
        }];
        if unsafe { WSAPoll(fds.as_mut_ptr(), 1, 200) } <= 0 {
            if let (HwState::Attaching, held) = hw_state()
                && held > ATTACH_TIMEOUT
            {
                let why = i18n::tf("mic.backend.attachTimeout", &[("port", &port), ("secs", &ATTACH_TIMEOUT.as_secs())]);
                crate::log_warn!("USB microphone: {why}");
                set_hw_state(HwState::Failed(why));
            }
            continue;
        }
        let Ok((c, _)) = listener.accept() else {
            continue;
        };
        session(ctx, c, &mut dev, port);
    }
}

struct IsoUrb {
    seq: u32,
    packets: u32,
    /// per packet: offset, length, actual, status (16 bytes)
    desc: Vec<u8>,
}

struct Pending {
    q: Mutex<VecDeque<IsoUrb>>,
    cv: Condvar,
}

fn session(ctx: &Ctx, c: TcpStream, dev: &mut Device, port: u16) {
    let _ = c.set_nodelay(true);
    let mut rs = match c.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    };
    let mut op = [0u8; 8];
    if rs.read_exact(&mut op).is_err() {
        return;
    }
    let code = get16(&op[2..]);
    let class = dev.class();
    let Ok(mut ws) = c.try_clone() else { return };
    if code == OP_REQ_DEVLIST {
        let _ = ws.write_all(&devlist_reply_for(class));
        return;
    }
    if code != OP_REQ_IMPORT {
        return;
    }
    let mut busid = [0u8; 32];
    if rs.read_exact(&mut busid).is_err() {
        return;
    }
    busid[31] = 0;
    let rep = import_reply_for(&busid, class);
    if ws.write_all(&rep).is_err() || rep.len() == 8 {
        return;
    }
    crate::log_info!("USB microphone: attached; Windows sees \"{}\"", ctx.ep.name);
    set_hw_state(HwState::Attached);
    let sid = SESSION.fetch_add(1, Ordering::SeqCst) + 1;
    if ctx.opt.usbip_attach {
        std::thread::spawn(run_setup_task); // it waits for the endpoint itself
        std::thread::spawn(move || remember_vhci_port(sid, port));
    }

    let pending = Arc::new(Pending {
        q: Mutex::new(VecDeque::new()),
        cv: Condvar::new(),
    });
    // the reader's two handles on the socket, for the cancel at the end. Both stay open until
    // this function returns (`rs` shared, `ws` in `sender`), so the numbers stay theirs
    let rs = Arc::new(rs);
    let (rs_raw, ws_raw) = (rs.as_raw_socket(), ws.as_raw_socket());
    let sender = Arc::new(Mutex::new(ws));
    let alive = Arc::new(AtomicBool::new(true));
    let restart = Arc::new(AtomicBool::new(true));
    let gain = dev.gain_handle();

    let reply = |sender: &Mutex<TcpStream>, m: &[u8]| sender.lock().unwrap().write_all(m).is_ok();

    std::thread::scope(|scope| {
        let reader = {
            let (pending, sender, alive, restart, rs) = (
                pending.clone(),
                sender.clone(),
                alive.clone(),
                restart.clone(),
                rs.clone(),
            );
            let dev = &mut *dev;
            scope.spawn(move || {
                let _w = crate::console::WorkerGuard;
                let mut rs: &TcpStream = &rs;
                let mut h = [0u8; HEADER_BYTES];
                let mut out = Vec::new();
                let mut input = Vec::new();
                while alive.load(Ordering::SeqCst) {
                    if rs.read_exact(&mut h).is_err() {
                        break;
                    }
                    let (cmd, seq, dir, ep) = (get32(&h), get32(&h[4..]), get32(&h[12..]), get32(&h[16..]));
                    if cmd == CMD_SUBMIT {
                        let (len, np) = (get32(&h[24..]), get32(&h[32..]));
                        let iso = np != 0 && np != 0xFFFF_FFFF;
                        if len > (1 << 20) || (iso && np > 1024) {
                            break; // not a sane request
                        }
                        out.resize(if dir == 0 { len as usize } else { 0 }, 0);
                        if !out.is_empty() && rs.read_exact(&mut out).is_err() {
                            break;
                        }
                        let mut desc = vec![0u8; if iso { np as usize * 16 } else { 0 }];
                        if !desc.is_empty() && rs.read_exact(&mut desc).is_err() {
                            break;
                        }
                        if ep == 0 {
                            let before = dev.streaming_alt();
                            let ok = dev.control(&h[40..48], &out, &mut input);
                            if dev.streaming_alt() != before {
                                restart.store(true, Ordering::SeqCst);
                                // Windows opens the interface only while an app records
                                ctx.stats.usb_streaming.store(dev.streaming_alt() != 0, Ordering::SeqCst);
                                crate::log_verbose!(
                                    "USB microphone: streaming {}",
                                    if dev.streaming_alt() != 0 { "starts" } else { "stops" }
                                );
                            }
                            if !ok {
                                crate::log_verbose!(
                                    "USB microphone: stalled request {:02X} {:02X} {:02X}{:02X} {:02X}{:02X}",
                                    h[40], h[41], h[43], h[42], h[45], h[44]
                                );
                            } else if h[40] & 0x60 == 0x20 {
                                crate::log_verbose!(
                                    "USB microphone: class request {:02X} {:02X} {:02X}{:02X} {:02X}{:02X} data {} gain {:.3}",
                                    h[40], h[41], h[43], h[42], h[45], h[44], hex(&out), dev.gain()
                                );
                            }
                            let actual = if !ok { 0 } else if dir == 1 { input.len().min(len as usize) as u32 } else { len };
                            let data: &[u8] = if dir == 1 { &input[..actual as usize] } else { &[] };
                            let m = ret_submit(seq, if ok { 0 } else { EPIPE }, actual, data, 0, np, &[]);
                            if !reply(&sender, &m) {
                                break;
                            }
                        } else if ep == 1 && dir == 1 && iso {
                            pending.q.lock().unwrap().push_back(IsoUrb { seq, packets: np, desc });
                            pending.cv.notify_one();
                        } else if !reply(&sender, &ret_submit(seq, EPIPE, 0, &[], 0, np, &desc)) {
                            break;
                        }
                    } else if cmd == CMD_UNLINK {
                        let target = get32(&h[20..]);
                        let found = {
                            let mut q = pending.q.lock().unwrap();
                            match q.iter().position(|u| u.seq == target) {
                                Some(i) => {
                                    q.remove(i);
                                    true
                                }
                                None => false,
                            }
                        };
                        if !reply(&sender, &ret_unlink(seq, if found { ECONNRESET } else { 0 })) {
                            break;
                        }
                    } else {
                        break;
                    }
                }
                alive.store(false, Ordering::SeqCst);
                pending.cv.notify_all();
            })
        };

        complete_loop(ctx, class, &pending, &sender, &alive, &restart, &gain);

        alive.store(false, Ordering::SeqCst);
        ctx.stats.usb_streaming.store(false, Ordering::SeqCst);
        let _ = c.shutdown(Shutdown::Both);
        pending.cv.notify_all();
        // a client that has not closed its end (its detach still under way) leaves the reader
        // in a read or write that a shutdown does not end on Windows: cancel until it is out,
        // or a stop waits as long as the detach takes (over 10 s was seen)
        while !reader.is_finished() {
            for raw in [rs_raw, ws_raw] {
                unsafe {
                    let _ = windows::Win32::System::IO::CancelIoEx(windows::Win32::Foundation::HANDLE(raw as usize as *mut _), None);
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let _ = reader.join();
    });
    // the vhci port went with the session
    SESSION.fetch_add(1, Ordering::SeqCst);
    *VHCI_PORT.lock().unwrap_or_else(|e| e.into_inner()) = None;
    crate::log_info!("USB microphone: detached");
    // the attach task runs usbip with --once: nothing reconnects on its own
    if !ctx.stop.load(Ordering::SeqCst) {
        set_hw_state(HwState::Failed(i18n::t("mic.backend.detached").into()));
    }
}

/// A transfer is filled when its last packet would have been captured, so queueing adds no delay.
#[allow(clippy::too_many_arguments)]
fn complete_loop(
    ctx: &Ctx,
    class: UsbClass,
    pending: &Pending,
    sender: &Mutex<TcpStream>,
    alive: &AtomicBool,
    restart: &AtomicBool,
    gain: &AtomicU32,
) {
    let cfg = jitter_config(&ctx.opt);
    let mut jb = JitterBuffer::default();
    let rh = ctx.publ.header();
    let ring = ctx.publ.ring_ptr();
    let st = &ctx.stats;
    let mut seen_seq = 0u32;
    let (mut read_pos, mut last_underruns) = (0u64, 0u64);
    let mut configured = false;
    let ms_ticks = qpc_freq() / 1000;
    let packet_ticks = qpc_freq() as f64 * class.packet_us() as f64 / 1e6;
    let mut timeline = 0u64;
    // a microframe need not be a whole number of ticks
    let mut carry = 0f64;
    let mut frame_no = 0u32;
    let timer = unsafe {
        CreateWaitableTimerExW(
            None,
            None,
            CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
            TIMER_ALL_ACCESS.0,
        )
    }
    .ok();
    let mut tmp: Vec<f32> = Vec::new();
    let mut data: Vec<u8> = Vec::new();
    while alive.load(Ordering::SeqCst) && !ctx.stop.load(Ordering::Relaxed) {
        let (seq, packets) = {
            let q = pending.q.lock().unwrap();
            let (q, _) = pending
                .cv
                .wait_timeout_while(q, Duration::from_millis(50), |q| {
                    q.is_empty() && alive.load(Ordering::SeqCst)
                })
                .unwrap();
            match q.front() {
                Some(u) => (u.seq, u.packets),
                None => continue,
            }
        };
        let now = qpc();
        if restart.swap(false, Ordering::SeqCst) || timeline + 20 * ms_ticks < now {
            // new stream, or the host is 20 ms behind: restart from the newest audio
            timeline = now;
            if configured {
                read_pos = rh.write_frame.load(Ordering::Acquire);
                jb.reset();
            }
        }
        let span = packets as f64 * packet_ticks + carry;
        let due = timeline + span as u64;
        if due > now {
            let li = -(((due - now) as u128 * 10_000_000 / qpc_freq() as u128) as i64);
            match timer {
                Some(t) if unsafe { SetWaitableTimer(t, &li, 0, None, None, false) }.is_ok() => unsafe {
                    WaitForSingleObject(t, 1000);
                },
                _ => std::thread::sleep(Duration::from_millis((due - now) / ms_ticks)),
            }
        }
        let mut u = {
            let mut q = pending.q.lock().unwrap();
            match q.front() {
                Some(f) if f.seq == seq => q.pop_front().unwrap(),
                _ => continue, // unlinked while waiting
            }
        };
        timeline = due;
        carry = span.fract();

        let fs = rh.format_seq.load(Ordering::Acquire);
        let (sr, sc) = (
            rh.sample_rate.load(Ordering::Relaxed),
            rh.channels.load(Ordering::Relaxed),
        );
        if fs != seen_seq && sr != 0 && sc != 0 {
            seen_seq = fs;
            jb.configure(sr, sc, RATE, 1, &cfg);
            read_pos = rh.write_frame.load(Ordering::Acquire);
            configured = true;
        }
        if configured {
            pull_ring(rh, ring, &mut jb, &mut read_pos, st);
        }

        let total = complete_iso_descriptors_for(&mut u.desc, u.packets, class.frames_per_packet());
        tmp.resize(total as usize, 0.0);
        let silent = if configured {
            jb.render(&mut tmp, total)
        } else {
            tmp.fill(0.0);
            0
        };
        data.resize(total as usize * 2, 0);
        let g = f32::from_bits(gain.load(Ordering::Relaxed));
        for (i, &x) in tmp.iter().enumerate() {
            let v = (x * g).clamp(-1.0, 1.0);
            data[i * 2..i * 2 + 2].copy_from_slice(&pcm::to_s16(v).to_le_bytes());
        }
        let start = if class == UsbClass::Uac2 {
            frame_no >> 3
        } else {
            frame_no
        };
        let m = ret_submit(
            u.seq,
            0,
            data.len() as u32,
            &data,
            start,
            u.packets,
            &u.desc,
        );
        if !sender.lock().unwrap().write_all(&m).is_ok() {
            break;
        }
        // 11-bit frame number of 1 ms frames; 8 microframes each at high speed
        frame_no = match class {
            UsbClass::Uac1 => (frame_no + u.packets) & 0x7FF,
            UsbClass::Uac2 => (frame_no + u.packets) & 0x3FFF,
        };
        let written = qpc();

        st.periods.fetch_add(1, Ordering::Relaxed);
        st.period_frames.store(total, Ordering::SeqCst);
        if jb.underruns() != last_underruns {
            last_underruns = jb.underruns();
            st.underruns.store(last_underruns, Ordering::SeqCst);
            st.underrun_frames
                .fetch_add(silent as u64, Ordering::SeqCst);
            hot_event(EV_HW, Ev::HwUnderrun, silent, 0);
        }
        st.fill_ms.store(jb.fill_ms() as f32);
        st.ppm.store(jb.ppm() as f32);
        st.target_ms.store(jb.target_ms() as f32);
        if configured
            && jb.primed()
            && let Some(e) = ipc::packet_at(rh, read_pos - jb.fill_frames())
        {
            ctx.timing.push(HwTiming {
                written_qpc: written,
                published_qpc: e.published_qpc,
                capture_qpc: e.capture_qpc,
                padding_frames: 0,
                written_frames: total,
                device_rate: RATE,
                underrun_frames: silent,
                fill_ms: jb.fill_ms() as f32,
                ppm: jb.ppm() as f32,
            });
        }
    }
    if let Some(t) = timer {
        unsafe {
            let _ = CloseHandle(t);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schtasks_is_trusted_without_usbip_signature() {
        // a usbip-win2 signature check on schtasks.exe would hide the attach task
        assert!(trusted(&schtasks()));
        assert!(run_hidden(&schtasks(), &["/query", "/tn", r"\NoSuchTetherlyTask"]).is_some());
    }

    /// A real USB microphone comes and goes: usbip-win2 and the attach task must be installed
    /// and no other Tetherly may run (hold the agents' app lock). Each round stops a given time
    /// after the attach (Windows may still be setting the device up, when `usbip detach` hangs),
    /// starts again at once and checks the new device stays attached.
    /// `cargo test -p microphone-windows --profile fast -- --ignored --nocapture stress_stop_after_attach`
    #[test]
    #[ignore]
    fn stress_stop_after_attach_then_start() {
        use crate::api::{self, Mics, Options, Synthetic};
        use tetherly_windows::{Ctx, Host, Stream};

        #[derive(Default)]
        struct Lines(Mutex<Vec<String>>);
        impl Host for Lines {
            fn log(&self, _s: Stream, line: &str) {
                self.0.lock().unwrap().push(line.to_string());
            }
            fn ready(&self, _detail: &str) {}
        }
        let opts = || Options {
            synthetic: Some(Synthetic::default()),
            mics: Mics::Hw,
            mmcss: false,
            amds_boost: false,
            on_demand: false,
            ..Default::default()
        };
        let start = || {
            let lines = Arc::new(Lines::default());
            let (ctx, ctl) = Ctx::new(lines.clone());
            let t = std::thread::spawn(move || api::run(opts(), ctx));
            (t, ctl, lines)
        };
        let attached = |secs: u64| {
            let t = Instant::now();
            while t.elapsed() < Duration::from_secs(secs) {
                if matches!(hw_state().0, HwState::Attached) {
                    return Some(t.elapsed());
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            None
        };
        let usb = |l: &Lines| l.0.lock().unwrap().iter().filter(|l| l.contains("USB microphone") || l.contains("usbip")).cloned().collect::<Vec<_>>();
        let ms = |d: Duration| d.as_secs_f64() * 1e3;
        let mut bad = Vec::new();
        for hold in [0u64, 100, 300, 600, 1500, 4000] {
            let (t, ctl, first) = start();
            let Some(up) = attached(25) else {
                ctl.stop.stop();
                let _ = t.join();
                panic!("hold {hold}: the first start did not attach: {:?}", usb(&first));
            };
            std::thread::sleep(Duration::from_millis(hold));
            let s = Instant::now();
            ctl.stop.stop();
            let rc = t.join().unwrap();
            let stop = s.elapsed();
            let (t, ctl, second) = start();
            // the old session's state is gone once the new server listens
            std::thread::sleep(Duration::from_millis(50));
            let again = attached(25);
            // an old detach still on its way, or the old client coming back, would end it now
            let w = Instant::now();
            let mut lost = None;
            while w.elapsed() < Duration::from_secs(20) && lost.is_none() {
                if !matches!(hw_state().0, HwState::Attached) {
                    lost = Some(w.elapsed());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let s2 = Instant::now();
            ctl.stop.stop();
            let rc2 = t.join().unwrap();
            println!(
                "stress hold {hold} ms: attach {:.0} ms, stop {:.0} ms (exit {rc}), attach again {}, lost {}, stop {:.0} ms (exit {rc2})",
                ms(up),
                ms(stop),
                again.map_or("never".into(), |d| format!("{:.0} ms", ms(d))),
                lost.map_or("no".into(), |d| format!("after {:.0} ms", ms(d))),
                ms(s2.elapsed()),
            );
            for l in usb(&first) {
                println!("  first: {l}");
            }
            for l in usb(&second) {
                println!("  second: {l}");
            }
            if stop > Duration::from_secs(3) || again.is_none() || lost.is_some() || rc != 0 || rc2 != 0 {
                bad.push(hold);
            }
            std::thread::sleep(Duration::from_secs(4));
        }
        assert!(bad.is_empty(), "rounds that went wrong (hold ms): {bad:?}");
    }
}
