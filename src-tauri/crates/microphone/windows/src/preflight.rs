//! The setup checks (the window's Check setup, and the guided phone test's preflight): what is
//! installed, and whether the data link reaches the phone and its microphone answers.

use windows::Win32::System::Registry::{KEY_WOW64_32KEY, KEY_WOW64_64KEY};

use crate::vmic::{dll_candidates, query_com_server};
use crate::{ids, usbip, wire};

#[derive(Clone, Debug)]
pub struct Check {
    pub group: &'static str,
    pub name: &'static str,
    pub ok: bool,
    pub required: bool,
    pub detail: String,
    pub hint: String,
}

fn ds_dll_status(x86: bool) -> (bool, String) {
    let view = if x86 {
        KEY_WOW64_32KEY
    } else {
        KEY_WOW64_64KEY
    };
    let m = query_com_server(ids::DS_FILTER_CLSID_STR, view);
    if m.present && m.file_exists {
        return (true, format!("registered machine-wide: {}", m.path));
    }
    match dll_candidates(x86).into_iter().find(|p| p.exists()) {
        Some(p) => (
            true,
            format!(
                "{} (registered per user while the receiver runs)",
                p.display()
            ),
        ),
        None => (
            false,
            "continuitymicrophone_ds.dll not found and not registered".into(),
        ),
    }
}

fn usbip_version() -> String {
    let exe = usbip::usbip_exe();
    if !std::path::Path::new(&exe).exists() {
        return String::new();
    }
    usbip::capture(&exe, &["--version"])
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_string()
}

/// What Check setup shows (`setup::check` reports the same items).
pub fn install_checks(need_sw: bool, need_hw: bool) -> Vec<Check> {
    let mut v = Vec::new();
    let (ok, detail) = ds_dll_status(false);
    v.push(Check {
        group: "install",
        name: "ds_filter_x64",
        ok,
        required: need_sw,
        detail,
        hint: "run Set up".into(),
    });
    let (ok, detail) = ds_dll_status(true);
    v.push(Check {
        group: "install",
        name: "ds_filter_x86",
        ok,
        required: false,
        detail,
        hint: "run Set up (32-bit DirectShow apps need it)".into(),
    });
    let ver = usbip_version();
    let running = usbip::client_installed();
    let ok = running
        && !ver.is_empty()
        && crate::install::version_ge(&ver, crate::install::USBIP_VERSION);
    v.push(Check {
        group: "install",
        name: "usbip_win2",
        ok,
        required: need_hw,
        detail: if ok {
            format!("usbip-win2 {ver}, usbip2_ude running")
        } else if ver.is_empty() {
            "usbip-win2 not installed".into()
        } else {
            format!(
                "usbip-win2 {ver}{}",
                if running {
                    ""
                } else {
                    ", usbip2_ude not running"
                }
            )
        },
        hint: format!(
            "install usbip-win2 {} (Set up says where to get it), then run Set up",
            crate::install::USBIP_VERSION
        ),
    });
    let ok = usbip::attach_task_installed();
    v.push(Check {
        group: "install",
        name: "attach_task",
        ok,
        required: need_hw,
        detail: if ok {
            usbip::ATTACH_TASK.into()
        } else {
            "the attach task is missing".into()
        },
        hint: "run Set up".into(),
    });
    let ok = crate::install::task_exists(usbip::SETUP_TASK);
    v.push(Check {
        group: "install",
        name: "setup_task",
        ok,
        required: false,
        detail: if ok {
            usbip::SETUP_TASK.into()
        } else {
            "not installed (optional: turns Windows' capture effects off)".into()
        },
        hint: "run Set up".into(),
    });
    let ok = crate::install::task_exists(crate::relay::RELAY_TASK);
    v.push(Check {
        group: "install",
        name: "relay_task",
        ok,
        required: false,
        detail: if ok {
            crate::relay::RELAY_TASK.into()
        } else {
            "not installed (optional: Apple's USB relay at HIGH priority while streaming)".into()
        },
        hint: "run Set up".into(),
    });
    v.push(Check {
        group: "install",
        name: "kernel_driver",
        ok: true,
        required: false,
        detail: "driver/ is not installed: it is unsigned and this PC has Secure Boot on; the USB microphone needs no driver of ours".into(),
        hint: String::new(),
    });
    v
}

/// The phone that answered: the data link's phone id and the transport it came over.
pub struct PhoneSeen {
    pub id: String,
    pub transport: String,
}

/// Whether the data link reaches the phone and its microphone service answers with Hello.
/// `_udid` is kept for the callers: the link, not the cable, picks the phone.
pub fn phone_checks(_udid: &str) -> (Vec<Check>, Option<(PhoneSeen, wire::Hello)>) {
    let mut v = Vec::new();
    let link = datalink::Link::global();
    let active = link.active();
    v.push(Check {
        group: "phone",
        name: "link",
        ok: active.is_some(),
        required: true,
        detail: match &active {
            Some(t) => format!("connected over {t}"),
            None => "the phone is not connected".into(),
        },
        hint: "connect the phone in Tetherly (cable, Wi-Fi or Bluetooth) and open Tetherly on it".into(),
    });
    let Some(active) = active else { return (v, None) };
    let mut sb = crate::sideband::Sideband::default();
    let hello = link
        .open(crate::app::SERVICE, datalink::Priority::Interactive)
        .map_err(|e| e.to_string())
        .and_then(|ch| sb.handshake_channel(ch, 3000));
    sb.stop();
    v.push(Check {
        group: "phone",
        name: "app_streaming",
        ok: hello.is_ok(),
        required: true,
        detail: match &hello {
            Ok(h) => format!(
                "microphone on \"{}\": {} {} ch at {} Hz",
                h.device_name,
                wire::format_name(h.info.format as u8),
                h.info.channels,
                h.info.sample_rate
            ),
            Err(e) => e.clone(),
        },
        hint: "open Tetherly on the phone and turn the microphone on".into(),
    });
    let seen = PhoneSeen {
        id: link.status().phone_id.unwrap_or_default(),
        transport: active.to_string(),
    };
    (v, hello.ok().map(|h| (seen, h)))
}
