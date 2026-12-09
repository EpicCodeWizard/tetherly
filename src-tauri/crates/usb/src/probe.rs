//! --usb-probe: what can be learned about the phone without owning it. Descriptors come from
//! the parent hub, which works with any driver bound and needs no elevation.

use windows::Win32::Devices::DeviceAndDriverInstallation::*;
use windows::Win32::Devices::Properties::*;
use windows::Win32::Devices::Usb::*;
use windows::Win32::Foundation::*;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::IO::DeviceIoControl;
use windows::core::{HSTRING, PCWSTR};

#[derive(Clone, Debug, Default)]
pub struct AppleUsbDevice {
    pub instance_id: String,
    pub serial: String,
    pub service: String,
    pub upper_filters: String,
    pub lower_filters: String,
    pub location: String,
    pub controller: String,
    pub hub_instance: String,
    pub product: String,
    pub speed: String,
    pub note: String,
    pub pid: u16,
    pub bcd_device: u16,
    pub port: u32,
    pub num_configs: u8,
    pub active_config: u8,
    pub configs: Vec<Vec<u8>>,
}

fn dev_prop(di: u32, key: &DEVPROPKEY) -> String {
    unsafe {
        let mut t = DEVPROPTYPE::default();
        let mut sz = 0u32;
        let _ = CM_Get_DevNode_PropertyW(di, key, &mut t, None, &mut sz, 0);
        if sz == 0 {
            return String::new();
        }
        let mut b = vec![0u8; sz as usize + 4];
        if CM_Get_DevNode_PropertyW(di, key, &mut t, Some(b.as_mut_ptr()), &mut sz, 0) != CR_SUCCESS
        {
            return String::new();
        }
        let w: Vec<u16> = b
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        if t == DEVPROP_TYPE_STRING {
            return String::from_utf16_lossy(&w)
                .split('\0')
                .next()
                .unwrap_or("")
                .to_string();
        }
        if t == DEVPROP_TYPE_STRING_LIST {
            return String::from_utf16_lossy(&w)
                .split('\0')
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(",");
        }
        if t == DEVPROP_TYPE_UINT32 {
            return u32::from_le_bytes(b[..4].try_into().unwrap()).to_string();
        }
        String::new()
    }
}

fn instance_id(di: u32) -> String {
    let mut b = [0u16; 512];
    unsafe {
        if CM_Get_Device_IDW(di, &mut b, 0) != CR_SUCCESS {
            return String::new();
        }
    }
    String::from_utf16_lossy(&b)
        .split('\0')
        .next()
        .unwrap_or("")
        .to_string()
}

fn hub_path(hub: u32) -> String {
    let id = HSTRING::from(instance_id(hub));
    unsafe {
        let mut len = 0u32;
        if CM_Get_Device_Interface_List_SizeW(
            &mut len,
            &GUID_DEVINTERFACE_USB_HUB,
            &id,
            CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
        ) != CR_SUCCESS
            || len < 2
        {
            return String::new();
        }
        let mut b = vec![0u16; len as usize];
        if CM_Get_Device_Interface_ListW(
            &GUID_DEVINTERFACE_USB_HUB,
            &id,
            &mut b,
            CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
        ) != CR_SUCCESS
        {
            return String::new();
        }
        String::from_utf16_lossy(&b)
            .split('\0')
            .next()
            .unwrap_or("")
            .to_string()
    }
}

fn get_descriptor(hub: HANDLE, port: u32, ty: u8, index: u8, lang: u16) -> Option<Vec<u8>> {
    // USB_DESCRIPTOR_REQUEST (packed): ConnectionIndex u32, SetupPacket[8], Data[]
    let mut req = vec![0u8; 12 + 4096];
    req[0..4].copy_from_slice(&port.to_le_bytes());
    req[4] = 0x80;
    req[5] = 6; // GET_DESCRIPTOR
    req[6..8].copy_from_slice(&(((ty as u16) << 8) | index as u16).to_le_bytes());
    req[8..10].copy_from_slice(&lang.to_le_bytes());
    req[10..12].copy_from_slice(&4096u16.to_le_bytes());
    let mut got = 0u32;
    let len = req.len() as u32;
    let p = req.as_mut_ptr() as *mut _;
    unsafe {
        DeviceIoControl(
            hub,
            IOCTL_USB_GET_DESCRIPTOR_FROM_NODE_CONNECTION,
            Some(p),
            len,
            Some(p),
            len,
            Some(&mut got),
            None,
        )
    }
    .ok()?;
    if got as usize <= 12 {
        return None;
    }
    Some(req[12..got as usize].to_vec())
}

fn usb_string(hub: HANDLE, port: u32, idx: u8) -> String {
    if idx == 0 {
        return String::new();
    }
    let Some(d) = get_descriptor(hub, port, 3, idx, 0x0409) else {
        return String::new();
    };
    let n = (d[0] as usize).min(d.len());
    if n < 2 {
        return String::new();
    }
    let w: Vec<u16> = d[2..n]
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    String::from_utf16_lossy(&w)
}

fn speed_name(s: u8) -> &'static str {
    match s {
        0 => "low (1.5 Mbit/s)",
        1 => "full (12 Mbit/s)",
        2 => "high (480 Mbit/s)",
        3 => "super (5 Gbit/s+)",
        _ => "?",
    }
}

pub fn find_apple_devices(with_descriptors: bool) -> Vec<AppleUsbDevice> {
    let mut out = Vec::new();
    unsafe {
        let Ok(set) = SetupDiGetClassDevsW(
            Some(&GUID_DEVINTERFACE_USB_DEVICE),
            PCWSTR::null(),
            None,
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        ) else {
            return out;
        };
        let mut dd = SP_DEVINFO_DATA {
            cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32,
            ..Default::default()
        };
        let mut i = 0;
        while SetupDiEnumDeviceInfo(set, i, &mut dd).is_ok() {
            i += 1;
            let id = instance_id(dd.DevInst);
            let up = id.to_ascii_uppercase();
            if !up.starts_with("USB\\VID_05AC&PID_") || up.contains("&MI_") {
                continue;
            }
            let mut d = AppleUsbDevice {
                instance_id: id.clone(),
                pid: u16::from_str_radix(id.get(17..21).unwrap_or("0"), 16).unwrap_or(0),
                serial: id.rsplit('\\').next().unwrap_or("").to_string(),
                service: dev_prop(dd.DevInst, &DEVPKEY_Device_Service),
                upper_filters: dev_prop(dd.DevInst, &DEVPKEY_Device_UpperFilters),
                lower_filters: dev_prop(dd.DevInst, &DEVPKEY_Device_LowerFilters),
                location: dev_prop(dd.DevInst, &DEVPKEY_Device_LocationInfo),
                ..Default::default()
            };
            let mut hub = 0u32;
            let _ = CM_Get_Parent(&mut hub, dd.DevInst, 0);
            let mut cur = hub;
            let mut ctrl = 0u32;
            while cur != 0 {
                if instance_id(cur).to_ascii_uppercase().starts_with("PCI\\") {
                    ctrl = cur;
                    break;
                }
                let mut upd = 0u32;
                if CM_Get_Parent(&mut upd, cur, 0) != CR_SUCCESS {
                    break;
                }
                cur = upd;
            }
            if ctrl != 0 {
                d.controller = dev_prop(ctrl, &DEVPKEY_Device_FriendlyName);
            }
            d.hub_instance = instance_id(hub);
            if let Some(p) = d.location.find("Port_#") {
                d.port = d.location[p + 6..]
                    .chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect::<String>()
                    .parse()
                    .unwrap_or(0);
            }
            if with_descriptors && d.port != 0 {
                let hp = HSTRING::from(hub_path(hub));
                match CreateFileW(
                    &hp,
                    GENERIC_WRITE.0,
                    FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAGS_AND_ATTRIBUTES(0),
                    None,
                ) {
                    Ok(h) => {
                        // USB_NODE_CONNECTION_INFORMATION_EX (packed): index u32, device descriptor
                        // [18], current config u8, speed u8, is hub u8, address u16, pipes u32, ...
                        let mut buf = vec![0u8; 64 + 32 * 16];
                        buf[0..4].copy_from_slice(&d.port.to_le_bytes());
                        let mut got = 0u32;
                        let len = buf.len() as u32;
                        let p = buf.as_mut_ptr() as *mut _;
                        if DeviceIoControl(
                            h,
                            IOCTL_USB_GET_NODE_CONNECTION_INFORMATION_EX,
                            Some(p),
                            len,
                            Some(p),
                            len,
                            Some(&mut got),
                            None,
                        )
                        .is_ok()
                        {
                            let desc = &buf[4..22];
                            d.speed = speed_name(buf[23]).into();
                            d.active_config = buf[22];
                            d.num_configs = desc[17];
                            d.bcd_device = u16::from_le_bytes([desc[12], desc[13]]);
                            d.product = usb_string(h, d.port, desc[15]);
                            for c in 0..d.num_configs {
                                if let Some(cfg) = get_descriptor(h, d.port, 2, c, 0) {
                                    d.configs.push(cfg);
                                }
                            }
                        }
                        let _ = CloseHandle(h);
                    }
                    Err(e) => {
                        d.note = format!("cannot open the parent hub ({})", e.code().0 & 0xFFFF)
                    }
                }
            }
            out.push(d);
        }
        let _ = SetupDiDestroyDeviceInfoList(set);
    }
    out
}

pub fn describe_config(c: &[u8], has_qt: &mut bool) -> String {
    if c.len() < 9 {
        return "  (short descriptor)".into();
    }
    let mut s = format!(
        "  configuration {}: {} interface(s), attributes 0x{:02X}, max power {} mA\n",
        c[5],
        c[4],
        c[7],
        c[8] as u32 * 2
    );
    let mut o = 0usize;
    while o + 2 <= c.len() && c[o] >= 2 {
        let (len, ty) = (c[o] as usize, c[o + 1]);
        if o + len > c.len() {
            break;
        }
        if ty == 4 && len >= 9 {
            let qt = c[o + 5] == 0xFF && c[o + 6] == 0x2A;
            if qt {
                *has_qt = true;
            }
            let what = if qt {
                "  <-- QuickTime screen capture (AV)"
            } else if c[o + 5] == 0xFF && c[o + 6] == 0xFE {
                "  (usbmux)"
            } else if c[o + 5] == 6 {
                "  (PTP/MTP still image)"
            } else if c[o + 5] == 2 || c[o + 5] == 10 {
                "  (CDC network)"
            } else {
                ""
            };
            s += &format!(
                "    interface {} alt {}: class {:02X}/{:02X}/{:02X}, {} endpoint(s){}\n",
                c[o + 2],
                c[o + 3],
                c[o + 5],
                c[o + 6],
                c[o + 7],
                c[o + 4],
                what
            );
        } else if ty == 5 && len >= 7 {
            let mps = c[o + 4] as u16 | ((c[o + 5] as u16) << 8);
            let tt = ["control", "isoch", "bulk", "interrupt"][(c[o + 3] & 3) as usize];
            s += &format!(
                "      endpoint 0x{:02X} {} {}, max packet {}\n",
                c[o + 2],
                if c[o + 2] & 0x80 != 0 { "IN " } else { "OUT" },
                tt,
                mps & 0x7FF
            );
        }
        o += len;
    }
    s
}

pub fn run_usb_probe() -> i32 {
    let devs = find_apple_devices(true);
    if devs.is_empty() {
        logging::info!(logging::console::mirror();
            "no Apple USB device present (VID 05AC). Plug the phone in, unlock it, tap Trust."
        );
        return 1;
    }
    for d in &devs {
        logging::info!(logging::console::mirror(); "Apple device {}", d.instance_id);
        logging::info!(logging::console::mirror();
            "  product \"{}\", PID 0x{:04X}, bcdDevice 0x{:04X}, serial {}",
            d.product,
            d.pid,
            d.bcd_device,
            d.serial
        );
        logging::info!(logging::console::mirror();
            "  link speed {}, {}, controller: {}",
            d.speed,
            d.location,
            d.controller
        );
        logging::info!(logging::console::mirror();
            "  driver: service '{}', upper filters '{}', lower filters '{}'",
            d.service,
            d.upper_filters,
            d.lower_filters
        );
        logging::info!(logging::console::mirror();
            "  configurations: {}, active configuration value: {}",
            d.num_configs,
            d.active_config
        );
        let mut qt = false;
        for c in &d.configs {
            logging::info!(logging::console::mirror(); "{}", describe_config(c, &mut qt));
        }
        if !d.note.is_empty() {
            logging::warn!(logging::console::mirror(); "{}", d.note);
        }
        logging::info!(logging::console::mirror();
            "  QuickTime screen-capture configuration exposed: {}",
            if qt {
                "YES"
            } else {
                "no (the phone must first get vendor request 0x52)"
            }
        );
        let mut verdict = match d.service.as_str() {
            "usbccgp" => "Apple composite stack (usbccgp)".to_string(),
            "libusb0" => "libusb-win32 function driver: usable by ContinuityScreen".to_string(),
            "WinUSB" | "WINUSB" => {
                "WinUSB function driver (cannot select a non-first configuration)".to_string()
            }
            "WUDFWpdMtp" => {
                "Windows MTP/WPD driver (photo import); no Apple Mobile Device Support installed"
                    .to_string()
            }
            s => format!("service '{s}'"),
        };
        if d.upper_filters.contains("libusb0") {
            verdict += ", libusb0 upper filter present";
        }
        logging::info!(logging::console::mirror(); "  driver verdict: {verdict}");
    }
    0
}
