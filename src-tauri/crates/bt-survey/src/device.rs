//! Radio check (read only) and finding the paired iPhone: the classic `BluetoothDevice` and its
//! LE counterpart, with a pick list when several match and `--device` to choose up front.

use crate::console;
use crate::log::{Ctx, SETUP};
use crate::util::Fail;
use crate::winrt::{inspect_text, w};
use bluetooth::addr::format_bt_address;
use windows::core::HSTRING;
use windows::Devices::Bluetooth::{BluetoothConnectionStatus, BluetoothDevice, BluetoothLEDevice};
use windows::Devices::Enumeration::DeviceInformation;

pub struct Phone {
    pub name: String,
    /// Classic (BR/EDR) address; the LE identity address when there is no classic record.
    pub addr: u64,
    pub classic_id: Option<HSTRING>,
    pub classic: Option<BluetoothDevice>,
    pub le_id: Option<HSTRING>,
    pub le: Option<BluetoothLEDevice>,
}

impl Phone {
    pub fn addr_text(&self) -> String {
        format_bt_address(self.addr)
    }
    pub fn le_addr(&self) -> Option<u64> {
        self.le.as_ref().and_then(|d| d.BluetoothAddress().ok())
    }
    /// The address as it appears in device instance IDs (12 hex digits).
    pub fn addr_hex(&self) -> String {
        format!("{:012X}", self.addr)
    }
}

/// Reads the radio state; while it is not On, asks the user to switch it on themselves.
/// Never changes the radio. False if the user gives up (types q, or input ends).
pub fn radio_gate() -> bool {
    loop {
        let st = bluetooth::adapter::radio_state();
        match st {
            Ok(bluetooth::adapter::RadioState::On) => {
                SETUP.ok("radio", "Radio.State (read only)", &[], "Bluetooth radio is On");
                return true;
            }
            Ok(s) => {
                SETUP.fail("radio", "Radio.State (read only)", &Fail::new(format!("RADIO_{s}"), "Bluetooth is not on"));
                SETUP.say("This tool never turns Bluetooth on. Turn it on yourself (Settings > Bluetooth & devices, or Action Center).");
            }
            Err(e) => SETUP.fail("radio", "Radio.GetRadiosAsync", &Fail::hr(&e)),
        }
        match console::stall_line("Turn Bluetooth on, then press Enter to check again (or type q and Enter to quit).") {
            None => return false,
            Some(l) if l.trim().eq_ignore_ascii_case("q") => return false,
            Some(_) => {}
        }
    }
}

/// Prints the adapter: address, roles, LE and classic support, secure connections.
pub fn print_adapter(ctx: Ctx) {
    match bluetooth::adapter::default_adapter() {
        Ok(Some(a)) => {
            ctx.ok(
                "adapter",
                "BluetoothAdapter::GetDefaultAsync",
                &[],
                &format!(
                    "address {} classic {:?} LE {:?} central {:?} peripheral {:?} LE secure connections {:?} classic secure connections {:?} extended advertising {:?} max advertisement data {:?}",
                    a.BluetoothAddress().map(format_bt_address).unwrap_or_default(),
                    a.IsClassicSupported().ok(),
                    a.IsLowEnergySupported().ok(),
                    a.IsCentralRoleSupported().ok(),
                    a.IsPeripheralRoleSupported().ok(),
                    a.AreLowEnergySecureConnectionsSupported().ok(),
                    a.AreClassicSecureConnectionsSupported().ok(),
                    a.IsExtendedAdvertisingSupported().ok(),
                    a.MaxAdvertisementDataLength().ok(),
                ),
            );
        }
        Ok(None) => ctx.fail("adapter", "BluetoothAdapter::GetDefaultAsync", &Fail::new("NO_ADAPTER", "no Bluetooth adapter")),
        Err(e) => ctx.fail("adapter", "BluetoothAdapter::GetDefaultAsync", &Fail::hr(&e)),
    }
}

pub fn status_text(s: windows_core::Result<BluetoothConnectionStatus>) -> &'static str {
    match s {
        Ok(BluetoothConnectionStatus::Connected) => "Connected",
        Ok(_) => "Disconnected",
        Err(_) => "unknown",
    }
}

struct Cand {
    id: HSTRING,
    name: String,
    addr: u64,
    cod: u32,
    dev: BluetoothDevice,
}

fn classic_candidates() -> Vec<Cand> {
    let sel = match w("GetDeviceSelectorFromPairingState(true)", BluetoothDevice::GetDeviceSelectorFromPairingState(true)) {
        Ok(s) => s,
        Err(f) => {
            SETUP.fail("discover", "BluetoothDevice::GetDeviceSelectorFromPairingState(true)", &f);
            return vec![];
        }
    };
    let infos: Vec<DeviceInformation> = match bluetooth::devices::find_all(&sel) {
        Ok(v) => v,
        Err(e) => {
            SETUP.fail("discover", "DeviceInformation::FindAllAsync(paired classic)", &Fail::hr(&e));
            return vec![];
        }
    };
    let mut out = Vec::new();
    for di in infos {
        let Ok(id) = di.Id() else { continue };
        let name = di.Name().map(|n| n.to_string()).unwrap_or_default();
        match bluetooth::devices::open_classic(&id) {
            Ok(dev) => {
                let addr = dev.BluetoothAddress().unwrap_or(0);
                let cod = dev.ClassOfDevice().and_then(|c| c.RawValue()).unwrap_or(0);
                out.push(Cand { id, name, addr, cod, dev });
            }
            Err(e) => SETUP.fail("discover", &format!("BluetoothDevice::FromIdAsync({name})"), &Fail::hr(&e)),
        }
    }
    out
}

/// Finds the phone (classic plus LE). `None` if nothing usable was found.
pub fn discover(device_arg: Option<&str>) -> Option<Phone> {
    let all = classic_candidates();
    SETUP.say(&format!("Paired classic Bluetooth devices: {}", all.len()));
    for c in &all {
        SETUP.say(&format!(
            "  {} [{}] CoD 0x{:06X} {}",
            c.name,
            format_bt_address(c.addr),
            c.cod,
            status_text(c.dev.ConnectionStatus())
        ));
    }
    let want_addr = device_arg.and_then(bluetooth::addr::BtAddr::parse).map(|a| a.0);
    let mut cands: Vec<Cand> = all
        .into_iter()
        .filter(|c| match (device_arg, want_addr) {
            (_, Some(a)) => c.addr == a,
            (Some(n), None) => c.name.to_lowercase().contains(&n.to_lowercase()),
            (None, None) => c.name.to_lowercase().contains("iphone") || ((c.cod >> 8) & 0x1F == 2 && (c.cod >> 2) & 0x3F == 3),
        })
        .collect();

    let chosen = if cands.len() > 1 {
        SETUP.say("Several devices match:");
        for (i, c) in cands.iter().enumerate() {
            SETUP.say(&format!("  {}: {} [{}]", i + 1, c.name, format_bt_address(c.addr)));
        }
        let a = console::ask("Type the number of the iPhone to test and press Enter (default 1).");
        let i = a.parse::<usize>().ok().filter(|i| *i >= 1 && *i <= cands.len()).unwrap_or(1);
        Some(cands.swap_remove(i - 1))
    } else {
        cands.pop()
    };

    let mut phone = match chosen {
        Some(c) => Phone { name: c.name, addr: c.addr, classic_id: Some(c.id), classic: Some(c.dev), le_id: None, le: None },
        None => {
            SETUP.fail("discover", "find paired iPhone (classic)", &Fail::new("NOT_FOUND", "no paired classic device matches"));
            Phone { name: device_arg.unwrap_or("iPhone").to_string(), addr: want_addr.unwrap_or(0), classic_id: None, classic: None, le_id: None, le: None }
        }
    };
    find_le(&mut phone, device_arg);
    if phone.classic.is_none() && phone.le.is_none() {
        return None;
    }
    if phone.addr == 0 {
        phone.addr = phone.le_addr().unwrap_or(0);
    }
    Some(phone)
}

/// The LE record: same address (CTKD identity address), else same name, else the ANCS probe.
fn find_le(phone: &mut Phone, device_arg: Option<&str>) {
    let mut named: Vec<(HSTRING, BluetoothLEDevice, String)> = Vec::new();
    for paired in [true, false] {
        for di in bluetooth::devices::find_le_by_pairing(paired).unwrap_or_default() {
            let Ok(id) = di.Id() else { continue };
            let name = di.Name().map(|n| n.to_string()).unwrap_or_default();
            let Ok(dev) = bluetooth::devices::open_le(&id) else { continue };
            let a = dev.BluetoothAddress().unwrap_or(0);
            if phone.addr != 0 && a == phone.addr {
                SETUP.ok("discover", "LE counterpart by address", &[], &format!("{name} [{}] paired {paired}", format_bt_address(a)));
                phone.le_id = Some(id);
                phone.le = Some(dev);
                return;
            }
            let hint = device_arg.map(|s| s.to_lowercase()).unwrap_or_else(|| phone.name.to_lowercase());
            if !hint.is_empty() && (name.to_lowercase() == hint || (device_arg.is_none() && name.to_lowercase().contains("iphone"))) {
                named.push((id, dev, name));
            }
        }
    }
    named.sort_by_key(|(_, d, _)| (!bluetooth::devices::le_connected(d), bluetooth::devices::le_paired(d) != Some(true)));
    if let Some((id, dev, name)) = named.into_iter().next() {
        SETUP.ok("discover", "LE counterpart by name", &[], &format!("{name} [{}]", dev.BluetoothAddress().map(format_bt_address).unwrap_or_default()));
        phone.le_id = Some(id);
        phone.le = Some(dev);
        return;
    }
    if device_arg.is_some() && phone.classic.is_none() {
        SETUP.fail("discover", "LE counterpart", &Fail::new("NOT_FOUND", "no LE record matches --device"));
        return;
    }
    SETUP.say("No LE record by address or name; probing bonded LE devices for ANCS (bluetooth::ancs::pairing::find_bonded).");
    match bluetooth::ancs::pairing::find_bonded() {
        Ok(Some(c)) => {
            if let Ok(dev) = bluetooth::devices::open_le(&c.id) {
                SETUP.ok("discover", "LE counterpart by ANCS probe", &[], &format!("{} [{}]", c.name, dev.BluetoothAddress().map(format_bt_address).unwrap_or_default()));
                phone.le_id = Some(c.id.clone());
                phone.le = Some(dev);
            }
        }
        Ok(None) => SETUP.fail("discover", "LE counterpart", &Fail::new("NOT_FOUND", "no LE record for the phone; LE protocols (1, 2, 5) will fail")),
        Err(e) => SETUP.fail("discover", "LE counterpart (ANCS probe)", &Fail::new("ANCS_PROBE", e.to_string())),
    }
}

/// Prints what was found and whether each link is up. Takes the LE session to open the link.
pub fn verify(phone: &Phone) {
    SETUP.say(&format!("Phone: {} [{}]", phone.name, phone.addr_text()));
    if let Some(d) = &phone.classic {
        SETUP.ok(
            "verify",
            "classic BluetoothDevice",
            &[],
            &format!(
                "name {:?} address {} ConnectionStatus {} CoD {} access {:?} secure connections used for pairing {:?} paired {:?}",
                d.Name().map(|n| n.to_string()).unwrap_or_default(),
                d.BluetoothAddress().map(format_bt_address).unwrap_or_default(),
                status_text(d.ConnectionStatus()),
                d.ClassOfDevice().and_then(|c| c.RawValue()).map(|v| format!("0x{v:06X}")).unwrap_or_default(),
                d.DeviceAccessInformation().and_then(|a| a.CurrentStatus()).ok(),
                d.WasSecureConnectionUsedForPairing().ok(),
                d.DeviceInformation().and_then(|i| i.Pairing()).and_then(|p| p.IsPaired()).ok(),
            ),
        );
    } else {
        SETUP.fail("verify", "classic BluetoothDevice", &Fail::new("NOT_FOUND", "no classic record; classic protocols (6 to 10) will fail"));
    }
    if let Some(d) = &phone.le {
        let session = crate::gatt::session(SETUP, d);
        let up = crate::gatt::wait_connected(d, 10);
        SETUP.ok(
            "verify",
            "LE BluetoothLEDevice",
            &[],
            &format!(
                "name {:?} address {} type {:?} ConnectionStatus {} (after up to 10 s with a maintained session) paired {:?} protection {:?} access {:?} appearance 0x{:04X}",
                d.Name().map(|n| n.to_string()).unwrap_or_default(),
                d.BluetoothAddress().map(format_bt_address).unwrap_or_default(),
                d.BluetoothAddressType().ok(),
                if up { "Connected" } else { "Disconnected" },
                bluetooth::devices::le_paired(d),
                d.DeviceInformation().and_then(|i| i.Pairing()).and_then(|p| p.ProtectionLevel()).ok(),
                d.DeviceAccessInformation().and_then(|a| a.CurrentStatus()).ok(),
                d.Appearance().and_then(|a| a.RawValue()).unwrap_or(0),
            ),
        );
        drop(session);
    }
    if let Some(id) = &phone.classic_id {
        if let Ok(di) = DeviceInformation::CreateFromIdAsync(id).and_then(|op| op.join()) {
            if let Ok(props) = di.Properties() {
                for kv in props {
                    let k = kv.Key().map(|k| k.to_string()).unwrap_or_default();
                    let v = kv.Value().map(|v| inspect_text(&v)).unwrap_or_else(|_| "null".into());
                    crate::log::text_only(&format!("    classic property {k} = {v}"));
                }
            }
        }
    }
}
