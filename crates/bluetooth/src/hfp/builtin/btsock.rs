//! Raw Win32 `AF_BTH` RFCOMM socket to the iPhone's Hands-Free AG. Unlike WinRT
//! `RfcommDeviceService`, it may connect to the system-reserved HFP UUID 0x111F.

use windows::Devices::Bluetooth::BluetoothDevice;
use windows::Win32::Devices::Bluetooth::{AF_BTH, BTHPROTO_RFCOMM, SOCKADDR_BTH};
use windows::Win32::Networking::WinSock::{
    closesocket, connect, recv, send, setsockopt, shutdown, socket, WSAGetLastError, WSAStartup,
    SD_BOTH, SEND_RECV_FLAGS, SOCKADDR, SOCKET, SOCK_STREAM, WSADATA,
};

use crate::com::{ensure_mta, fmt_err};

type S<T> = Result<T, String>;

const HFP_AG_UUID: windows_core::GUID =
    windows_core::GUID::from_u128(0x0000111f_0000_1000_8000_00805f9b34fb);

fn we<T>(ctx: &str, r: windows_core::Result<T>) -> S<T> {
    r.map_err(|err| fmt_err(ctx, &err))
}

/// One RFCOMM connect to the phone at a time, across features (HFP here, PBAP in
/// `phone_windows::pbap`). Each connect by service class runs an SDP query and opens L2CAP
/// channels on the one ACL, and pages the phone first when no classic link is up.
static TURN: std::sync::Mutex<bool> = std::sync::Mutex::new(false);
static TURN_CV: std::sync::Condvar = std::sync::Condvar::new();

/// At most this many classic connects start in any [`BURST_WINDOW`], HFP and PBAP together.
/// After bursts of short sessions (10 refused PBAP pulls in 38 s on 20 Dec; 16 HFP checks in
/// 133 s on 25 Dec) the phone answered every connect with WSA 10055 for as long as they kept
/// coming, while a page still worked (0.4 to 3.9 s per try: the phone refusing, not this PC).
pub const BURST_MAX: usize = 8;
pub const BURST_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);
/// A connect waits at most this long for a fragile LE link ([`crate::link::le_fragile`]) to get
/// its longer supervision timeout before it may page.
pub const LE_SETTLE_MAX: std::time::Duration = std::time::Duration::from_secs(8);
static STARTS: std::sync::Mutex<std::collections::VecDeque<std::time::Instant>> =
    std::sync::Mutex::new(std::collections::VecDeque::new());

/// Pure: how long until another connect may start, given the recent starts (oldest first).
pub fn burst_wait(starts: &std::collections::VecDeque<std::time::Instant>, now: std::time::Instant) -> std::time::Duration {
    let recent: Vec<std::time::Instant> = starts.iter().copied().filter(|t| now.saturating_duration_since(*t) < BURST_WINDOW).collect();
    if recent.len() < BURST_MAX {
        return std::time::Duration::ZERO;
    }
    (recent[recent.len() - BURST_MAX] + BURST_WINDOW).saturating_duration_since(now)
}

/// Held for one `connect()` call; dropping it lets the next one start. `Send`, so the thread that
/// runs a blocking connect can own it.
#[must_use]
pub struct ConnectTurn(());

impl Drop for ConnectTurn {
    fn drop(&mut self) {
        *TURN.lock().unwrap_or_else(|e| e.into_inner()) = false;
        TURN_CV.notify_one();
    }
}

/// Waits up to `wait` for the turn, the burst budget and a settled LE link. None: another
/// connect still runs, or the budget frees up only after `wait`.
pub fn connect_turn(wait: std::time::Duration) -> Option<ConnectTurn> {
    use std::time::{Duration, Instant};
    let deadline = Instant::now() + wait;
    let mut busy = TURN.lock().unwrap_or_else(|e| e.into_inner());
    while *busy {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return None;
        }
        busy = TURN_CV.wait_timeout(busy, left).unwrap_or_else(|e| e.into_inner()).0;
    }
    *busy = true;
    drop(busy);
    let turn = ConnectTurn(());
    let now = Instant::now();
    let pause = {
        let mut starts = STARTS.lock().unwrap_or_else(|e| e.into_inner());
        while starts.front().is_some_and(|t| now.saturating_duration_since(*t) >= BURST_WINDOW) {
            starts.pop_front();
        }
        burst_wait(&starts, now)
    };
    if !pause.is_zero() {
        crate::btlog::log(serde_json::json!({ "classic": "paced", "wait_ms": pause.as_millis() as u64, "why": "too many connects to the phone in a minute" }));
        if now + pause > deadline {
            return None;
        }
        std::thread::sleep(pause);
    }
    let settle_end = (Instant::now() + LE_SETTLE_MAX).min(deadline);
    let t0 = Instant::now();
    while crate::link::le_fragile() && Instant::now() < settle_end {
        std::thread::sleep(Duration::from_millis(200));
    }
    if t0.elapsed() >= Duration::from_millis(200) {
        crate::btlog::log(serde_json::json!({ "classic": "held for LE", "ms": t0.elapsed().as_millis() as u64, "fragile": crate::link::le_fragile() }));
    }
    STARTS.lock().unwrap_or_else(|e| e.into_inner()).push_back(Instant::now());
    Some(turn)
}

/// HFP waits this long for a PBAP connect to finish before giving up on this try.
const HFP_TURN_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

fn hfp_turn() -> S<ConnectTurn> {
    connect_turn(HFP_TURN_WAIT).ok_or_else(|| "another Bluetooth connect to the iPhone is still running".to_string())
}

/// Drops the classic (BR/EDR) ACL to `bt_addr`, and with it every L2CAP and RFCOMM channel on it:
/// `IOCTL_BTH_DISCONNECT_DEVICE` on the local radio (bthioctl.h, Windows Vista and later). Never
/// touches the pairing or its key; the next connect pages the phone again. Ok(false): it was not
/// connected.
pub fn disconnect_classic(bt_addr: u64) -> S<bool> {
    use windows::Win32::Devices::Bluetooth::{BluetoothFindFirstRadio, BluetoothFindRadioClose, BLUETOOTH_FIND_RADIO_PARAMS};
    use windows::Win32::Foundation::{CloseHandle, ERROR_DEVICE_NOT_CONNECTED, HANDLE};
    use windows::Win32::System::IO::DeviceIoControl;
    // CTL_CODE(FILE_DEVICE_BLUETOOTH 0x41, 0x03, METHOD_BUFFERED, FILE_ANY_ACCESS)
    const IOCTL_BTH_DISCONNECT_DEVICE: u32 = 0x0041_000C;
    let p = BLUETOOTH_FIND_RADIO_PARAMS { dwSize: std::mem::size_of::<BLUETOOTH_FIND_RADIO_PARAMS>() as u32 };
    let mut radio = HANDLE::default();
    // SAFETY: sized structs and an 8-byte input buffer; the radio handle is closed here
    unsafe {
        let find = BluetoothFindFirstRadio(&p, &mut radio).map_err(|e| fmt_err("BluetoothFindFirstRadio", &e))?;
        let _ = BluetoothFindRadioClose(find);
        let addr = bt_addr.to_le_bytes();
        let mut ret = 0u32;
        let r = DeviceIoControl(radio, IOCTL_BTH_DISCONNECT_DEVICE, Some(addr.as_ptr().cast()), addr.len() as u32, None, 0, Some(&mut ret), None);
        let _ = CloseHandle(radio);
        match r {
            Ok(()) => Ok(true),
            Err(e) if e.code() == ERROR_DEVICE_NOT_CONNECTED.to_hresult() => Ok(false),
            Err(e) => Err(fmt_err("IOCTL_BTH_DISCONNECT_DEVICE", &e)),
        }
    }
}

#[derive(Clone, Copy)]
pub struct RawSock(pub SOCKET);
// SAFETY: integer handle; Winsock allows concurrent send and recv, our only cross-thread use.
unsafe impl Send for RawSock {}
unsafe impl Sync for RawSock {}

/// Caller closes the socket.
pub fn connect_raw(bt_addr: u64) -> S<RawSock> {
    let sock = open_raw()?;
    match connect_open(sock, bt_addr) {
        Ok(()) => Ok(sock),
        Err(e) => {
            close_raw(sock);
            Err(e)
        }
    }
}

/// Split from [`connect_open`] so another thread can close it to abort a blocking connect.
pub fn open_raw() -> S<RawSock> {
    // once per process: a WSAStartup per connect only grew Winsock's count (never cleaned up)
    static WSA: std::sync::OnceLock<i32> = std::sync::OnceLock::new();
    unsafe {
        let rc = *WSA.get_or_init(|| {
            let mut wsadata = WSADATA::default();
            WSAStartup(0x0202, &mut wsadata)
        });
        if rc != 0 {
            return Err(format!("WSAStartup failed ({rc})"));
        }
        let sock = we(
            "socket(AF_BTH, RFCOMM)",
            socket(AF_BTH as i32, SOCK_STREAM, BTHPROTO_RFCOMM as i32),
        )?;
        Ok(RawSock(sock))
    }
}

/// On failure the socket stays open for the caller to close.
pub fn connect_open(s: RawSock, bt_addr: u64) -> S<()> {
    let _turn = hfp_turn()?;
    let sock = s.0;
    unsafe {
        let addr = SOCKADDR_BTH {
            addressFamily: AF_BTH,
            btAddr: bt_addr,
            serviceClassId: HFP_AG_UUID,
            port: 0,
        };
        let t0 = std::time::Instant::now();
        let rc = connect(
            sock,
            &addr as *const SOCKADDR_BTH as *const SOCKADDR,
            std::mem::size_of::<SOCKADDR_BTH>() as i32,
        );
        if rc != 0 {
            let werr = WSAGetLastError().0;
            return Err(format!("RFCOMM connect failed (WSA error {werr}) after {} ms", t0.elapsed().as_millis()));
        }
        Ok(())
    }
}

pub fn send_raw(s: RawSock, data: &[u8]) -> S<()> {
    unsafe {
        if send(s.0, data, SEND_RECV_FLAGS(0)) < 0 {
            return Err(format!("send failed (WSA {})", WSAGetLastError().0));
        }
    }
    Ok(())
}

pub fn recv_raw(s: RawSock, buf: &mut [u8]) -> S<usize> {
    unsafe {
        let n = recv(s.0, buf, SEND_RECV_FLAGS(0));
        if n < 0 {
            return Err(format!("recv failed (WSA {})", WSAGetLastError().0));
        }
        Ok(n as usize)
    }
}

/// Ends the RFCOMM channel without freeing the handle: a blocked [`recv_raw`] returns, and the
/// owner still closes it once with [`close_raw`].
pub fn shutdown_raw(s: RawSock) {
    unsafe {
        let _ = shutdown(s.0, SD_BOTH);
    }
}

pub fn close_raw(s: RawSock) {
    unsafe {
        let _ = closesocket(s.0);
    }
}

/// After `ms` milliseconds of silence, [`recv_raw`] returns an error instead of blocking.
pub fn set_recv_timeout(s: RawSock, ms: u32) -> S<()> {
    // SO_RCVTIMEO on Windows takes a DWORD of milliseconds
    const SOL_SOCKET_: i32 = 0xffff;
    const SO_RCVTIMEO_: i32 = 0x1006;
    unsafe {
        let v = ms.to_ne_bytes();
        if setsockopt(s.0, SOL_SOCKET_, SO_RCVTIMEO_, Some(&v)) != 0 {
            return Err(format!(
                "setsockopt(SO_RCVTIMEO) failed (WSA {})",
                WSAGetLastError().0
            ));
        }
    }
    Ok(())
}

/// The paired classic iPhone for HFP and PBAP: (48-bit address, name). Only paired records, so
/// Windows holds the link key setup's bridging made and a connect authenticates with it, never
/// with a new pairing. A connected one first (the bridged record is connected while the phone is
/// around), then the first by name.
pub fn iphone_bt_address() -> S<Option<(u64, String)>> {
    ensure_mta();
    let selector = we(
        "GetDeviceSelectorFromPairingState",
        BluetoothDevice::GetDeviceSelectorFromPairingState(true),
    )?;
    let devs = we("FindAllAsync", crate::devices::find_all(&selector))?;
    let mut found: Vec<(u64, String, bool)> = Vec::new();
    for d in devs {
        let name = we("Name", d.Name())?.to_string();
        if !name.to_lowercase().contains("iphone") {
            continue;
        }
        let id = we("Id", d.Id())?;
        let bd = we("BluetoothDevice::FromIdAsync", crate::devices::open_classic(&id))?;
        let addr = we("BluetoothAddress", bd.BluetoothAddress())?;
        found.push((addr, name, crate::devices::classic_connected(&bd)));
    }
    let pick = pick_classic(&found);
    let line = serde_json::json!({
        "classic_target": pick.map(|(a, _)| crate::addr::format_bt_address(a)),
        "candidates": found.len(),
        "connected": pick.is_some_and(|(a, _)| found.iter().any(|f| f.0 == a && f.2)),
        "pairing": "never: paired records only",
    });
    // read every 5 s by the setup check: logged on change only, so the classic link's drops stand out
    static LAST: std::sync::Mutex<Option<serde_json::Value>> = std::sync::Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if last.as_ref() != Some(&line) {
        *last = Some(line.clone());
        drop(last);
        crate::btlog::log(line);
    }
    Ok(pick.map(|(a, n)| (a, n.to_string())))
}

/// A connected record first, then the first.
pub fn pick_classic(found: &[(u64, String, bool)]) -> Option<(u64, &str)> {
    found.iter().find(|f| f.2).or(found.first()).map(|f| (f.0, f.1.as_str()))
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    #[test]
    fn one_rfcomm_connect_at_a_time() {
        let first = super::connect_turn(Duration::from_secs(1)).expect("free");
        let t0 = Instant::now();
        assert!(super::connect_turn(Duration::from_millis(50)).is_none());
        assert!(t0.elapsed() >= Duration::from_millis(50));
        // handed over from another thread, as the PBAP connect thread does
        let h = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            drop(first);
        });
        let second = super::connect_turn(Duration::from_secs(5));
        assert!(second.is_some());
        h.join().unwrap();
        drop(second);
        assert!(super::connect_turn(Duration::ZERO).is_some());
    }

    #[test]
    fn connects_are_budgeted_per_minute() {
        use std::collections::VecDeque;
        let t = Instant::now();
        let mut starts: VecDeque<Instant> = VecDeque::new();
        // the 25 Dec in-call checks came every 6 to 9 s, PBAP's refused pulls every 2 to 5 s
        for i in 0..super::BURST_MAX as u64 {
            assert_eq!(super::burst_wait(&starts, t + Duration::from_secs(i)), Duration::ZERO);
            starts.push_back(t + Duration::from_secs(i));
        }
        let now = t + Duration::from_secs(super::BURST_MAX as u64);
        assert_eq!(super::burst_wait(&starts, now), super::BURST_WINDOW - Duration::from_secs(super::BURST_MAX as u64));
        // the oldest ages out of the window
        assert_eq!(super::burst_wait(&starts, t + super::BURST_WINDOW), Duration::ZERO);
        // the backoff's 30 s pace never meets the budget
        let paced: VecDeque<Instant> = (0..20).map(|i| t + Duration::from_secs(30 * i)).collect();
        assert_eq!(super::burst_wait(&paced, t + Duration::from_secs(600)), Duration::ZERO);
    }

    #[test]
    fn the_connected_iphone_is_the_target() {
        let f = vec![(1u64, "iPhone old".to_string(), false), (2, "iPhone".to_string(), true)];
        assert_eq!(super::pick_classic(&f), Some((2, "iPhone")));
        assert_eq!(super::pick_classic(&f[..1]), Some((1, "iPhone old")));
        assert_eq!(super::pick_classic(&[]), None);
    }
}
