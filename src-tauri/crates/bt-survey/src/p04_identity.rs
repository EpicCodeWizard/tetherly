//! Protocol 4: identity. Read only, no prompts: AEP properties, containers, the classic and LE
//! device objects, Class of Device, the Win32 record, device nodes, cached and live SDP, RFCOMM
//! services and the full LE GATT table. LMP version and raw EIR are not readable from user mode.

use crate::device::Phone;
use crate::log::{Ctx, Status};
use crate::util::Fail;
use crate::winrt::{hs, inspect_text, w, wait};
use crate::{cod, gatt, sdpdump, sysinfo, Opts};
use bluetooth::addr::format_bt_address;
use std::time::Duration;
use windows::core::HSTRING;
use windows::Devices::Bluetooth::{BluetoothDevice, BluetoothLEDevice};
use windows::Devices::Enumeration::{DeviceInformation, DeviceInformationKind};

const AEP_PROPS: &[&str] = &[
    "System.Devices.Aep.IsConnected",
    "System.Devices.Aep.IsPaired",
    "System.Devices.Aep.IsPresent",
    "System.Devices.Aep.SignalStrength",
    "System.Devices.Aep.ContainerId",
    "System.Devices.Aep.ProtocolId",
    "System.Devices.Aep.DeviceAddress",
    "System.Devices.Aep.CanPair",
    "System.Devices.Aep.Manufacturer",
    "System.Devices.Aep.ModelName",
    "System.Devices.Aep.ModelId",
    "System.Devices.Aep.Category",
    "System.Devices.Aep.Bluetooth.Cod.Major",
    "System.Devices.Aep.Bluetooth.Cod.Minor",
    "System.Devices.Aep.Bluetooth.Cod.Services.Audio",
    "System.Devices.Aep.Bluetooth.Cod.Services.Capturing",
    "System.Devices.Aep.Bluetooth.Cod.Services.Information",
    "System.Devices.Aep.Bluetooth.Cod.Services.LimitedDiscovery",
    "System.Devices.Aep.Bluetooth.Cod.Services.Networking",
    "System.Devices.Aep.Bluetooth.Cod.Services.ObjectXfer",
    "System.Devices.Aep.Bluetooth.Cod.Services.Positioning",
    "System.Devices.Aep.Bluetooth.Cod.Services.Rendering",
    "System.Devices.Aep.Bluetooth.Cod.Services.Telephony",
    "System.Devices.Aep.Bluetooth.Le.Appearance",
    "System.Devices.Aep.Bluetooth.Le.Appearance.Category",
    "System.Devices.Aep.Bluetooth.Le.Appearance.Subcategory",
    "System.Devices.Aep.Bluetooth.Le.AddressType",
    "System.Devices.Aep.Bluetooth.Le.IsConnectable",
    "System.ItemNameDisplay",
];

fn props_text(di: &DeviceInformation, keys: &[&str]) -> Vec<String> {
    let Ok(p) = di.Properties() else { return vec!["(no properties)".into()] };
    keys.iter()
        .map(|k| {
            let v = match p.Lookup(&hs(k)) {
                Ok(v) => inspect_text(&v),
                Err(_) => "absent".into(),
            };
            format!("{k} = {v}")
        })
        .collect()
}

fn aeps(ctx: Ctx, step: &str, label: &str, selector: windows_core::Result<HSTRING>, phone: &Phone) -> Vec<String> {
    let mut containers = Vec::new();
    let sel = match w("selector", selector) {
        Ok(s) => s,
        Err(f) => {
            ctx.fail(step, label, &f);
            return containers;
        }
    };
    let props: windows_collections::IIterable<HSTRING> = AEP_PROPS.iter().map(|p| hs(p)).collect::<Vec<_>>().into();
    let req = format!("FindAllAsync({label}, AssociationEndpoint, Aep properties)");
    let r = w(&req, DeviceInformation::FindAllAsyncWithKindAqsFilterAndAdditionalProperties(&sel, &props, DeviceInformationKind::AssociationEndpoint))
        .and_then(|op| wait(op, Duration::from_secs(30), &req));
    let coll = match r {
        Ok(c) => c,
        Err(f) => {
            ctx.fail(step, &req, &f);
            return containers;
        }
    };
    let list: Vec<DeviceInformation> = coll.into_iter().collect();
    ctx.ok(step, &req, &[], &format!("{} endpoints", list.len()));
    let addr = phone.addr_text().replace(':', "").to_lowercase();
    let le = phone.le_addr().map(|a| format!("{a:012x}"));
    for di in list {
        let name = di.Name().map(|n| n.to_string()).unwrap_or_default();
        let id = di.Id().map(|n| n.to_string()).unwrap_or_default();
        let idl = id.replace(':', "").to_lowercase();
        let mine = (!addr.is_empty() && idl.contains(&addr)) || le.as_ref().map(|l| idl.contains(l)).unwrap_or(false) || name == phone.name;
        if !mine {
            crate::log::text_only(&format!("    other endpoint {name:?} {id}"));
            continue;
        }
        let lines = props_text(&di, AEP_PROPS);
        ctx.ok(step, &format!("{label} endpoint {name:?}"), &[], &id);
        for l in &lines {
            crate::log::line(&format!("            {l}"));
            if l.starts_with("System.Devices.Aep.ContainerId = Guid:") {
                containers.push(l.trim_start_matches("System.Devices.Aep.ContainerId = Guid:").to_string());
            }
        }
    }
    containers
}

fn inquiry(ctx: Ctx, phone: &Phone) {
    // an inquiry with the iPhone's Settings > Bluetooth screen open shows its EIR-derived fields
    let req = "FindAllAsync(BluetoothDevice unpaired, AssociationEndpoint) inquiry";
    let Ok(sel) = BluetoothDevice::GetDeviceSelectorFromPairingState(false) else { return };
    let props: windows_collections::IIterable<HSTRING> = AEP_PROPS.iter().map(|p| hs(p)).collect::<Vec<_>>().into();
    let r = w(req, DeviceInformation::FindAllAsyncWithKindAqsFilterAndAdditionalProperties(&sel, &props, DeviceInformationKind::AssociationEndpoint))
        .and_then(|op| wait(op, Duration::from_secs(25), req));
    match r {
        Ok(c) => {
            let v: Vec<DeviceInformation> = c.into_iter().collect();
            ctx.ok("eir", req, &[], &format!("{} unpaired classic endpoints answered (a paired phone is not listed here)", v.len()));
            for di in v {
                let name = di.Name().map(|n| n.to_string()).unwrap_or_default();
                crate::log::text_only(&format!("    inquiry result {name:?}: {}", props_text(&di, AEP_PROPS).join("; ")));
                if name == phone.name {
                    ctx.ok("eir", "inquiry result for the phone", &[], &props_text(&di, AEP_PROPS).join("; "));
                }
            }
        }
        Err(f) => ctx.fail("eir", req, &f),
    }
    ctx.unreachable("eir", "raw EIR bytes (Complete Local Name 0x09, UUID lists, Device ID 0x10, TX power 0x0A)", "Windows keeps only derived fields; raw EIR needs an HCI trace (btvs/ETW BthPort)");
    ctx.unreachable("lmp", "HCI_Read_Remote_Version_Information (LMP version, subversion, manufacturer) and LMP feature pages", "no user-mode WinRT or Win32 API; only HCI/ETW traces or kernel IOCTL_BTH_GET_DEVICE_INFO");
}

fn classic(ctx: Ctx, d: &BluetoothDevice) -> Option<u32> {
    let c = d.ClassOfDevice().ok();
    let raw = c.as_ref().and_then(|c| c.RawValue().ok());
    ctx.ok(
        "classic",
        "BluetoothDevice members",
        &[],
        &format!(
            "Name {:?} DeviceId {:?} BluetoothAddress {} ConnectionStatus {} HostName {:?} access {:?} WasSecureConnectionUsedForPairing {:?}",
            d.Name().map(|n| n.to_string()).unwrap_or_default(),
            d.DeviceId().map(|n| n.to_string()).unwrap_or_default(),
            d.BluetoothAddress().map(format_bt_address).unwrap_or_default(),
            crate::device::status_text(d.ConnectionStatus()),
            d.HostName().and_then(|h| h.RawName()).map(|h| h.to_string()).ok(),
            d.DeviceAccessInformation().and_then(|a| a.CurrentStatus()).ok(),
            d.WasSecureConnectionUsedForPairing().ok()
        ),
    );
    if let (Some(c), Some(raw)) = (c, raw) {
        ctx.ok(
            "cod",
            "BluetoothDevice.ClassOfDevice",
            &raw.to_le_bytes()[..3],
            &format!(
                "WinRT MajorClass {:?} MinorClass {:?} ServiceCapabilities 0x{:X}; decoded {}",
                c.MajorClass().map(|m| m.0).ok(),
                c.MinorClass().map(|m| m.0).ok(),
                c.ServiceCapabilities().map(|s| s.0).unwrap_or(0),
                cod::describe(raw)
            ),
        );
    }
    raw
}

fn le(ctx: Ctx, d: &BluetoothLEDevice) {
    let a = d.Appearance().ok();
    ctx.ok(
        "le",
        "BluetoothLEDevice members",
        &[],
        &format!(
            "Name {:?} DeviceId {:?} BluetoothAddress {} AddressType {:?} ConnectionStatus {} access {:?} Appearance raw 0x{:04X} category 0x{:X} subcategory 0x{:X} paired {:?} protection {:?}",
            d.Name().map(|n| n.to_string()).unwrap_or_default(),
            d.DeviceId().map(|n| n.to_string()).unwrap_or_default(),
            d.BluetoothAddress().map(format_bt_address).unwrap_or_default(),
            d.BluetoothAddressType().map(|t| t.0).ok(),
            crate::device::status_text(d.ConnectionStatus()),
            d.DeviceAccessInformation().and_then(|a| a.CurrentStatus()).ok(),
            a.as_ref().and_then(|a| a.RawValue().ok()).unwrap_or(0),
            a.as_ref().and_then(|a| a.Category().ok()).unwrap_or(0),
            a.as_ref().and_then(|a| a.SubCategory().ok()).unwrap_or(0),
            bluetooth::devices::le_paired(d),
            d.DeviceInformation().and_then(|i| i.Pairing()).and_then(|p| p.ProtectionLevel()).ok()
        ),
    );
}

pub fn run(ctx: Ctx, phone: &Phone, _opts: &Opts) {
    ctx.say("Read only. No prompts.");
    crate::device::print_adapter(ctx);

    // 2-3: AEPs and containers
    let mut containers = aeps(ctx, "aep", "paired classic", BluetoothDevice::GetDeviceSelectorFromPairingState(true), phone);
    containers.extend(aeps(ctx, "aep", "paired LE", BluetoothLEDevice::GetDeviceSelectorFromPairingState(true), phone));
    containers.extend(aeps(ctx, "aep", "all LE", BluetoothLEDevice::GetDeviceSelector(), phone));
    containers.sort();
    containers.dedup();
    if containers.len() == 1 {
        ctx.ok("container", "ContainerId shared by the phone's classic and LE endpoints", &[], &containers[0]);
    } else if containers.len() > 1 {
        ctx.say(&format!("Different ContainerIds for the phone's endpoints: {containers:?}"));
    }
    for c in &containers {
        let id = format!("{{{}}}", c.trim_matches(|x| x == '{' || x == '}'));
        let keys = ["System.Devices.Manufacturer", "System.Devices.ModelName", "System.Devices.Category", "System.Devices.Connected", "System.Devices.Paired"];
        let props: windows_collections::IIterable<HSTRING> = keys.iter().map(|p| hs(p)).collect::<Vec<_>>().into();
        let req = format!("CreateFromIdAsync({id}, DeviceContainer)");
        match w(&req, DeviceInformation::CreateFromIdAsyncWithKindAndAdditionalProperties(&hs(&id), &props, DeviceInformationKind::DeviceContainer))
            .and_then(|op| wait(op, Duration::from_secs(15), &req))
        {
            Ok(di) => ctx.ok("container", &req, &[], &format!("{:?}: {}", di.Name().map(|n| n.to_string()).unwrap_or_default(), props_text(&di, &keys).join("; "))),
            Err(f) => ctx.fail("container", &req, &f),
        }
    }

    // 4: classic object and CoD
    let mut cod_raw = None;
    match &phone.classic {
        Some(d) => cod_raw = classic(ctx, d),
        None => ctx.fail("classic", "BluetoothDevice", &Fail::new("NOT_FOUND", "no classic record for the phone")),
    }

    // 5: Win32 cross-check
    if phone.addr != 0 {
        match sysinfo::win32_device(phone.addr) {
            Ok(i) => {
                let agree = cod_raw.map(|c| c == i.cod).unwrap_or(true);
                ctx.ok(
                    "win32",
                    "BluetoothGetDeviceInfo",
                    &[],
                    &format!(
                        "name {:?} CoD 0x{:06X} ({}) connected {} remembered {} authenticated {} last seen {} last used {}; {}",
                        i.name,
                        i.cod,
                        cod::describe(i.cod),
                        i.connected,
                        i.remembered,
                        i.authenticated,
                        i.last_seen,
                        i.last_used,
                        if agree { "CoD matches WinRT" } else { "CoD differs from WinRT" }
                    ),
                );
            }
            Err(f) => ctx.fail("win32", "BluetoothGetDeviceInfo", &f),
        }
    }

    // 6: device nodes
    if phone.addr != 0 {
        let a = phone.addr_hex();
        let mut ids = sysinfo::find_ids("BTHENUM", &[&a]);
        if let Some(la) = phone.le_addr() {
            ids.extend(sysinfo::find_ids("BTHLE", &[&format!("{la:012X}")]));
            ids.extend(sysinfo::find_ids("BTHLEDEVICE", &[&format!("{la:012X}")]));
        }
        ctx.ok("devnode", "CM_Get_Device_ID_List (BTHENUM, BTHLE, BTHLEDEVICE) for the phone's address", &[], &format!("{} nodes", ids.len()));
        for id in ids {
            let st = sysinfo::devnode_status(&id).map(|(s, p)| format!("status 0x{s:X} problem {p}")).unwrap_or_else(|f| f.to_string());
            ctx.ok("devnode", &id, &[], &st);
            for (k, v) in sysinfo::node_props(&id) {
                crate::log::line(&format!("            {k} = {v}"));
            }
        }
    }

    // 7-8: SDP cached and live
    let cached = sdpdump::cached(ctx, "sdp-cached", phone);
    let live = sdpdump::live(ctx, "sdp-live", phone, 0x0100);
    let key = |s: &crate::sdp::Summary| (s.classes.clone(), s.rfcomm, s.psm);
    let ck: Vec<_> = cached.iter().map(|(s, _)| key(s)).collect();
    let lk: Vec<_> = live.iter().map(|(s, _)| key(s)).collect();
    let only_live = lk.iter().filter(|k| !ck.contains(k)).count();
    let only_cached = ck.iter().filter(|k| !lk.contains(k)).count();
    ctx.say(&format!("SDP diff: {} cached, {} live, {only_live} only live, {only_cached} only cached", ck.len(), lk.len()));
    let has_di = live.iter().chain(cached.iter()).any(|(s, _)| s.classes.iter().any(|u| crate::sdp::short(*u) == Some(0x1200)));
    ctx.say(&format!("Device ID (PnP 0x1200) record: {}", if has_di { "present" } else { "absent" }));

    // 9: RFCOMM services
    sdpdump::rfcomm(ctx, "rfcomm", phone, None);

    // 10-11: LE object and GATT table
    match &phone.le {
        Some(d) => {
            le(ctx, d);
            let _s = gatt::session(ctx, d);
            gatt::wait_connected(d, 10);
            let table = gatt::dump_table(ctx, "gatt", d, true);
            ctx.save("gatt_table.txt", table.as_bytes());
            for (s, n) in [(0x1800u16, "Generic Access"), (0x1801, "Generic Attribute")] {
                if let Some(svc) = gatt::service(ctx, "gatt-system", d, crate::winrt::uuid16(s), 0) {
                    for c in gatt::chars(ctx, "gatt-system", &svc) {
                        let _ = gatt::read(ctx, "gatt-system", &format!("{n}/{}", gatt::cuuid(&c)), &c, |v| format!("{:?}", String::from_utf8_lossy(v)));
                    }
                }
            }
            for (name, uuid) in [
                ("Continuity D0611E78", 0xD0611E78_BBB4_4591_A5F8_487910AE4366u128),
                ("9FA480E0", 0x9FA480E0_4967_4542_9390_D343DC5D04AEu128),
                ("ANCS", 0x7905F431_B5CE_4E99_A40F_4B1E122D00D0u128),
                ("AMS", 0x89D3502B_0F36_433A_8EF4_C502AD55F8DCu128),
            ] {
                let present = table.contains(&bluetooth::native::uuid_text(uuid));
                ctx.say(&format!("Apple GATT service {name}: {}", if present { "listed" } else { "not listed" }));
            }
            let model = table.lines().skip_while(|l| !l.contains("characteristic 2A24")).find(|l| l.contains("value")).unwrap_or("").to_string();
            ctx.say(&format!("Expected 2A24 iPhone14,8 for a 14 Plus; got: {}", if model.is_empty() { "not read" } else { model.trim() }));
        }
        None => ctx.fail("le", "BluetoothLEDevice", &Fail::new("NOT_FOUND", "no LE record for the phone")),
    }

    // EIR via inquiry and the unreadable parts
    inquiry(ctx, phone);

    // 12: expectations
    let mas = live.iter().chain(cached.iter()).find(|(s, _)| s.classes.iter().any(|u| crate::sdp::short(*u) == Some(0x1132)));
    let iap = live.iter().chain(cached.iter()).find(|(s, _)| s.classes.iter().any(|u| crate::sdp::uuid_name(*u).contains("Wireless iAP")));
    ctx.say(&format!(
        "Expected values: CoD 0x7A020C -> {}; MAP MAS RFCOMM 2 v1.4 -> {}; Wireless iAP RFCOMM 1 -> {}",
        cod_raw.map(|c| if c == 0x7A020C { "match".to_string() } else { format!("0x{c:06X}") }).unwrap_or_else(|| "not read".into()),
        mas.map(|(s, _)| format!("RFCOMM {:?} profiles {:?}", s.rfcomm, s.profiles.iter().map(|p| format!("v0x{:04X}", p.1)).collect::<Vec<_>>())).unwrap_or_else(|| "not found".into()),
        iap.map(|(s, _)| format!("RFCOMM {:?}", s.rfcomm)).unwrap_or_else(|| "not found".into())
    ));
    let (ok, _) = ctx.counts();
    if cod_raw.is_some() && (!cached.is_empty() || !live.is_empty()) {
        ctx.set_status(Status::Available, "identity, CoD and SDP read");
    } else if ok > 0 {
        ctx.set_status(Status::Partial, "some identity data read");
    }
}
