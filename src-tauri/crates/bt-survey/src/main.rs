//! bt-survey: a Windows 11 developer diagnostic that tests how many of ten iPhone Bluetooth
//! profiles this PC can reach, sends every request from the research notes' test plans, and
//! dumps everything received. Not part of tetherly.exe and never bundled.
//!
//! Never turns a radio on. Every change to phone or PC state is behind a y/N prompt (default
//! No), and PC changes are restored at the end, on error and on Ctrl+C.

mod at;
mod cod;
mod console;
mod coreaudio;
mod device;
mod gatt;
mod log;
mod obex;
mod sdp;
mod sdpdump;
mod sock;
mod sysinfo;
mod textfmt;
mod util;
mod winrt;

mod p01_ancs;
mod p02_ams;
mod p03_continuity;
mod p04_identity;
mod p05_battery;
mod p06_hfp;
mod p07_pbap;
mod p08_map;
mod p09_a2dp;
mod p10_avrcp;

use log::{Ctx, Status, SETUP};
use std::path::PathBuf;

/// Command-line options.
#[derive(Clone, Debug)]
pub struct Opts {
    /// Live window length in seconds.
    pub window: u64,
    pub device: Option<String>,
    pub out: Option<PathBuf>,
    pub only: Vec<usize>,
    pub skip: Vec<usize>,
}

pub struct Proto {
    pub id: usize,
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub what: &'static str,
    pub user: &'static str,
    pub run: fn(Ctx, &device::Phone, &Opts),
}

pub const PROTOS: &[Proto] = &[
    Proto {
        id: 1,
        name: "ANCS",
        aliases: &["ancs", "notifications"],
        what: "Apple Notification Center Service over LE GATT: the phone's notifications, their attributes, app names and actions.",
        user: "Allow notifications for this PC on the iPhone (Settings > Bluetooth > (i) > Share System Notifications). Keep the phone unlocked.",
        run: p01_ancs::run,
    },
    Proto {
        id: 2,
        name: "AMS",
        aliases: &["ams", "media"],
        what: "Apple Media Service over LE GATT: now playing (player, queue, track), supported remote commands.",
        user: "Play something in Apple Music (or any player) on the phone. Keep the phone unlocked.",
        run: p02_ams::run,
    },
    Proto {
        id: 3,
        name: "Continuity / Instant Hotspot adverts",
        aliases: &["continuity", "hotspot", "adverts", "advertisements"],
        what: "Passive and active BLE advertisement scan, decoding every Apple 0x004C Continuity type (0x0E Instant Hotspot included).",
        user: "Nothing. Keep the phone next to the PC. 0x0E appears only when a Mac or iPad on the same iCloud account opens its Wi-Fi menu.",
        run: p03_continuity::run,
    },
    Proto {
        id: 4,
        name: "Identity (name, CoD, EIR, SDP, GATT)",
        aliases: &["identity", "sdp", "gap", "cod", "eir", "gatt"],
        what: "Everything Windows exposes about the phone: device properties, Class of Device, SDP records (cached and live), RFCOMM services, LE GATT table.",
        user: "Nothing.",
        run: p04_identity::run,
    },
    Proto {
        id: 5,
        name: "Battery, Current Time, Device Information",
        aliases: &["battery", "bas", "cts", "dis", "time"],
        what: "Battery Service 0x180F, Current Time Service 0x1805 and Device Information 0x180A over LE GATT, with a short notification window.",
        user: "Nothing. Plugging or unplugging the charger during the 10 s window shows battery notifications.",
        run: p05_battery::run,
    },
    Proto {
        id: 6,
        name: "HFP + Apple AT commands",
        aliases: &["hfp", "handsfree", "calls", "at"],
        what: "Hands-Free over RFCOMM to the phone's Audio Gateway: SLC, every query, Apple XAPL/APLSIRI/IPHONEACCEV, live call events.",
        user: "Windows' own hands-free driver usually holds this channel. Freeing it needs admin and a yes at the prompt. Have a second phone ready to call this one.",
        run: p06_hfp::run,
    },
    Proto {
        id: 7,
        name: "PBAP",
        aliases: &["pbap", "contacts", "phonebook"],
        what: "Phone Book Access over OBEX/RFCOMM: sizes, full vCard pulls, listings, entries, call history, app parameter probes.",
        user: "Turn on Sync Contacts for this PC on the iPhone (Settings > Bluetooth > (i)). Close Phone Link.",
        run: p07_pbap::run,
    },
    Proto {
        id: 8,
        name: "MAP",
        aliases: &["map", "messages", "sms"],
        what: "Message Access over OBEX/RFCOMM: folders, listings, every message, notification registration with an optional MNS listener.",
        user: "Turn on Show Notifications for this PC on the iPhone (Settings > Bluetooth > (i)). Close Phone Link. Have a second phone ready to text this one.",
        run: p08_map::run,
    },
    Proto {
        id: 9,
        name: "A2DP",
        aliases: &["a2dp", "audio", "stream"],
        what: "Phone-to-PC audio through AudioPlaybackConnection, the hidden A2DP SNK endpoint, levels and session state. AVDTP itself is out of reach.",
        user: "Make sure the PC shows Connected in the iPhone's Bluetooth settings, then route audio to the PC and play music.",
        run: p09_a2dp::run,
    },
    Proto {
        id: 10,
        name: "AVRCP with BIP cover art",
        aliases: &["avrcp", "bip", "coverart", "remote"],
        what: "AVRCP and BIP SDP records, direct L2CAP and RFCOMM attempts (expected to fail), the full PDU catalogue, and Windows media sessions.",
        user: "Keep music streaming to the PC from the A2DP step. Follow the prompts in the window.",
        run: p10_avrcp::run,
    },
];

const HELP: &str = "bt-survey: tests which iPhone Bluetooth profiles this Windows PC can reach and dumps everything received.

Usage: bt-survey [options]

Options:
  --device <name or address>  The paired iPhone to use (part of its name, or AA:BB:CC:DD:EE:FF).
  --only <list>               Run only these protocols (numbers or names, comma separated).
  --skip <list>               Skip these protocols.
  --window <secs>             Length of each live window (default 60).
  --out <dir>                 Output folder (default %LOCALAPPDATA%\\Tetherly\\bt-survey\\<timestamp>).
  -h, --help                  Show this help.

Protocols, in run order:
  1 ancs        Apple Notification Center Service (LE GATT)
  2 ams         Apple Media Service (LE GATT)
  3 continuity  Apple Continuity advertisements, 0x0E Instant Hotspot included
  4 identity    Name, Class of Device, EIR, SDP and GATT identity
  5 battery     Battery Service, Current Time and Device Information
  6 hfp         Hands-Free Profile with Apple AT commands
  7 pbap        Phone Book Access Profile
  8 map         Message Access Profile
  9 a2dp        A2DP audio into the PC
 10 avrcp       AVRCP and BIP cover art

The tool never turns Bluetooth or Wi-Fi on. Anything that changes the phone or the PC asks
first (default No) and is undone at the end, on error and on Ctrl+C.
Output: survey.log (text), survey.jsonl (one JSON object per event), plus dump files.";

fn parse_list(s: &str) -> Result<Vec<usize>, String> {
    let mut v = Vec::new();
    for part in s.split(',').map(|p| p.trim().to_lowercase()).filter(|p| !p.is_empty()) {
        if let Ok(n) = part.parse::<usize>() {
            if (1..=10).contains(&n) {
                v.push(n);
                continue;
            }
            return Err(format!("protocol number {n} is not 1 to 10"));
        }
        match PROTOS.iter().find(|p| p.aliases.contains(&part.as_str()) || p.name.to_lowercase() == part) {
            Some(p) => v.push(p.id),
            None => return Err(format!("unknown protocol {part:?}")),
        }
    }
    Ok(v)
}

fn parse_args() -> Result<Option<Opts>, String> {
    let mut o = Opts { window: 60, device: None, out: None, only: vec![], skip: vec![] };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    let val = |i: usize, name: &str| -> Result<String, String> { args.get(i + 1).cloned().ok_or(format!("{name} needs a value")) };
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" | "/?" => return Ok(None),
            "--device" => {
                o.device = Some(val(i, "--device")?);
                i += 1;
            }
            "--only" => {
                o.only = parse_list(&val(i, "--only")?)?;
                i += 1;
            }
            "--skip" => {
                o.skip = parse_list(&val(i, "--skip")?)?;
                i += 1;
            }
            "--window" => {
                o.window = val(i, "--window")?.parse().map_err(|_| "--window needs a number of seconds".to_string())?;
                o.window = o.window.clamp(5, 3600);
                i += 1;
            }
            "--out" => {
                o.out = Some(PathBuf::from(val(i, "--out")?));
                i += 1;
            }
            other => return Err(format!("unknown option {other:?}; see --help")),
        }
        i += 1;
    }
    Ok(Some(o))
}

fn selected(o: &Opts, id: usize) -> bool {
    (o.only.is_empty() || o.only.contains(&id)) && !o.skip.contains(&id)
}

fn summary(opts: &Opts) {
    let st = log::stats();
    let mut lines = vec![
        String::new(),
        "Summary".to_string(),
        format!("{:<3} {:<44} {:<12} {:>5} {:>6} {:>11} {:>6}  {}", "#", "Protocol", "Status", "OK", "Failed", "Unreachable", "Events", "First error"),
    ];
    for p in PROTOS {
        let s = st.get(p.id).cloned().unwrap_or_default();
        let (status, why) = match (&s.status, s.ran, selected(opts, p.id)) {
            (_, false, false) => (Status::Skipped, "not selected".to_string()),
            (_, false, true) => (Status::Skipped, "not reached".to_string()),
            (Some((st, why)), true, _) => (*st, why.clone()),
            (None, true, _) if s.ok == 0 => (Status::Unavailable, String::new()),
            (None, true, _) => (Status::Partial, String::new()),
        };
        lines.push(format!(
            "{:<3} {:<44} {:<12} {:>5} {:>6} {:>11} {:>6}  {}",
            p.id,
            p.name.chars().take(44).collect::<String>(),
            status.text(),
            s.ok,
            s.fail,
            s.unreachable,
            s.events,
            s.first_err.clone().unwrap_or_else(|| "-".into())
        ));
        if !why.is_empty() {
            lines.push(format!("    {why}"));
        }
    }
    for l in &lines {
        log::line(l);
    }
    log::save_file("summary.txt", lines.join("\r\n").as_bytes());
}

fn default_out() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    base.join("Tetherly").join("bt-survey").join(sysinfo::local_stamp())
}

fn main() {
    let opts = match parse_args() {
        Ok(Some(o)) => o,
        Ok(None) => {
            println!("{HELP}");
            return;
        }
        Err(e) => {
            eprintln!("bt-survey: {e}");
            std::process::exit(2);
        }
    };
    let _ = util::start();
    let dir = opts.out.clone().unwrap_or_else(default_out);
    if let Err(e) = log::init(&dir) {
        eprintln!("bt-survey: {e}; logging to the console only");
    }
    console::init_input();
    console::install_ctrl_c();
    bluetooth::com::ensure_mta();

    log::line("bt-survey: iPhone Bluetooth profile survey (dev diagnostic, not part of tetherly.exe)");
    SETUP.say(&format!("Output folder: {}", dir.display()));
    SETUP.say(&format!("Windows {}", sysinfo::windows_version()));
    SETUP.say(&format!("Running as administrator: {}", if sysinfo::is_admin() { "yes" } else { "no" }));
    SETUP.say(&sysinfo::phone_link_text());
    SETUP.say("This tool never turns Bluetooth or Wi-Fi on. Steps that would change the phone or the PC ask first.");

    if !device::radio_gate() {
        SETUP.say("Bluetooth is not on; nothing to test.");
        summary(&opts);
        log::flush();
        return;
    }
    device::print_adapter(SETUP);

    console::stall(
        "Connect the iPhone over Bluetooth: it must be paired in Windows Settings > Bluetooth & devices, unlocked, and near the PC (Bluetooth on, Settings > Bluetooth open helps).",
    );
    let phone = match device::discover(opts.device.as_deref()) {
        Some(p) => p,
        None => {
            SETUP.fail("discover", "find the iPhone", &util::Fail::new("NOT_FOUND", "no paired iPhone; every protocol will log why it cannot run"));
            device::Phone { name: opts.device.clone().unwrap_or_else(|| "iPhone".into()), addr: 0, classic_id: None, classic: None, le_id: None, le: None }
        }
    };
    device::verify(&phone);
    console::stall("Check the device found above.");

    for p in PROTOS {
        if !selected(&opts, p.id) {
            continue;
        }
        let ctx = Ctx::new(p.id, p.name);
        ctx.mark_ran();
        log::line("");
        log::line(&format!("==================== {} / 10: {} ====================", p.id, p.name));
        log::line(&format!("What it does: {}", p.what));
        log::line(&format!("What you may need to do: {}", p.user));
        let run = p.run;
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(ctx, &phone, &opts)));
        if let Err(e) = r {
            let msg = e.downcast_ref::<String>().cloned().or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default();
            ctx.fail("run", "protocol test", &util::Fail::new("PANIC", msg));
        }
        console::run_all_cleanup();
        log::flush();
        // interactive protocols stall before moving on; read-only ones (3, 4, 5) do not
        if ![3, 4, 5].contains(&p.id) {
            console::stall(&format!("Protocol {} ({}) is done.", p.id, p.name));
        }
    }

    console::run_all_cleanup();
    summary(&opts);
    log::line(&format!("Full log: {}", dir.join("survey.log").display()));
    log::line(&format!("JSON lines: {}", dir.join("survey.jsonl").display()));
    log::flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_lists() {
        assert_eq!(parse_list("1, ams,hotspot").unwrap(), vec![1, 2, 3]);
        assert_eq!(parse_list("pbap,10").unwrap(), vec![7, 10]);
        assert!(parse_list("11").is_err());
        assert!(parse_list("nope").is_err());
        let o = Opts { window: 60, device: None, out: None, only: vec![1, 2], skip: vec![2] };
        assert!(selected(&o, 1) && !selected(&o, 2) && !selected(&o, 3));
    }
}
