//! DEVELOPER TOOL, not part of onboarding: `tetherly.exe --tool linkprobe <subcommand>`.
//! Runs the same code paths as the Tauri commands in `linkprofiles.rs`, from a console, so the
//! wireless setup can be tried before any UI exists.
//!
//! ```text
//! create-profile --name X --transport ble|cable|auto [--secs 60] [--measure-secs 5]
//!                 [--mode quick|standard|thorough|ultraquick]
//! list-methods   --transport ble|cable|auto [--secs 60]
//!                 (ultraquick: only which methods connect; nothing measured, chosen or saved;
//!                 `create-profile --mode ultraquick` runs this too)
//! list-profiles
//! firewall-setup      (run elevated)
//! firewall-remove     (run elevated)
//! ```
//!
//! Output goes to the console that started it (a release build has no console of its own, so it
//! attaches to the parent's; with redirected handles it writes to those). Progress events are one
//! JSON line each, then `{"final": ...}` and a table.

use linkprobe::profiles::ProfileStore;
use linkprobe::{Outcome, TransportChoice};
use std::io::Write;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

fn out_handle() -> Box<dyn Write + Send> {
    use windows::Win32::System::Console::{AttachConsole, GetStdHandle, ATTACH_PARENT_PROCESS, STD_OUTPUT_HANDLE};
    // SAFETY: plain console calls; the handle is only tested, not used.
    unsafe {
        let h = GetStdHandle(STD_OUTPUT_HANDLE).ok().filter(|h| !h.is_invalid());
        if h.is_some() {
            return Box::new(std::io::stdout());
        }
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
    match std::fs::OpenOptions::new().write(true).open("CONOUT$") {
        Ok(f) => Box::new(f),
        Err(_) => Box::new(std::io::sink()),
    }
}

fn opt(args: &[String], name: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == name).map(|w| w[1].clone())
}

fn f1(v: Option<f64>) -> String {
    v.map(|x| format!("{x:.1}")).unwrap_or_else(|| "-".into())
}

pub fn run(args: &[String]) -> i32 {
    let out = Arc::new(std::sync::Mutex::new(out_handle()));
    let say = {
        let out = out.clone();
        move |s: &str| {
            let mut o = out.lock().unwrap_or_else(|e| e.into_inner());
            let _ = writeln!(o, "{s}");
            let _ = o.flush();
        }
    };
    let Some((sub, rest)) = args.split_first() else {
        say("usage: --tool linkprobe create-profile|list-methods|list-profiles|firewall-setup|firewall-remove");
        return 2;
    };
    match sub.as_str() {
        "list-profiles" => {
            for p in ProfileStore::system().summaries() {
                say(&serde_json::to_string(&p).unwrap_or_default());
            }
            0
        }
        "firewall-setup" | "firewall-remove" => {
            let s2 = say.clone();
            let sink: Box<dyn Fn(&str) + Send + Sync> = Box::new(move |l| s2(l));
            let verb = if sub == "firewall-setup" { "setup" } else { "uninstall" };
            if !tetherly_windows::elevate::is_elevated() {
                say("not elevated: the firewall step needs an administrator console");
            }
            if sub == "firewall-setup" {
                tetherly_windows::setup::run_tool("linkprobe", verb, rest, Some(sink), linkprobe::setup::install)
            } else {
                tetherly_windows::setup::run_tool("linkprobe", verb, rest, Some(sink), linkprobe::setup::uninstall)
            }
        }
        "list-methods" => list_methods(rest, &say),
        "create-profile" if opt(rest, "--mode").as_deref() == Some("ultraquick") => list_methods(rest, &say),
        "create-profile" => {
            let name = opt(rest, "--name").unwrap_or_else(|| "Dev test".into());
            let Some(choice) = transport(rest, &say) else { return 2 };
            let mut opts = crate::linkprofiles::probe_opts();
            if let Some(s) = opt(rest, "--secs").and_then(|s| s.parse().ok()) {
                opts.secs = s;
            }
            if let Some(s) = opt(rest, "--measure-secs").and_then(|s| s.parse().ok()) {
                opts.measure_secs = s;
            }
            match opt(rest, "--mode").as_deref() {
                Some("quick") => opts.mode = Some(linkprobe::MeasureMode::Quick),
                Some("standard") => opts.mode = Some(linkprobe::MeasureMode::Standard),
                Some("thorough") => opts.mode = Some(linkprobe::MeasureMode::Thorough),
                Some(o) => {
                    say(&format!("unknown mode {o}: use quick, standard, thorough or ultraquick"));
                    return 2;
                }
                None => {}
            }
            let Some(rt) = runtime(&say) else { return 1 };
            let s2 = say.clone();
            let progress = Arc::new(move |p: linkprobe::Progress| s2(&serde_json::to_string(&p).unwrap_or_default()));
            let created = rt.block_on(ProfileStore::system().create(&name, Some(choice), opts, progress, CancellationToken::new()));
            let c = match created {
                Ok(c) => c,
                Err(e) => {
                    say(&format!("{{\"final\":{{\"error\":{}}}}}", serde_json::json!(e)));
                    return 1;
                }
            };
            say(&format!("{{\"final\":{{\"outcome\":{},\"message\":{},\"profile\":{}}}}}", serde_json::json!(c.outcome), serde_json::json!(c.message), serde_json::to_string(&c.profile).unwrap_or_default()));
            let sel = c.report.selection.as_ref();
            say("");
            say(&format!(
                "{:<5} {:<14} {:<6} {:<12} {:<6} {:>9} {:>6} {:>6} {:>7} {:>7} {:>6} {:>6} {:>5} {:>6}",
                "set", "method", "worked", "pc out", "phone", "mbit/s", "idle50", "idle99", "load50", "bloat", "loss%", "knee", "conf", "rounds"
            ));
            let plan = sel.and_then(|s| s.plan.as_ref());
            for m in &c.report.methods {
                let met = m.metrics.as_ref();
                let ext = met.and_then(|x| x.ext.as_ref().or(x.ext_rev.as_ref()));
                let idle = ext.and_then(|e| e.idle);
                let sat = ext.and_then(|e| e.sat);
                let capped = ext.is_some_and(|e| e.capped) || ext.and_then(|e| e.fit.as_ref()).is_some_and(|f| f.sender_capped);
                let knee = ext.and_then(|e| e.fit.as_ref()).map(|f| format!("{}{:.0}", if f.censored { ">" } else { "" }, f.knee_mbps)).unwrap_or_else(|| "-".into());
                let conf = plan.and_then(|p| p.picks.iter().find(|k| k.primary == format!("{}:{}", m.set.as_str(), m.method)).map(|k| k.confidence));
                say(&format!(
                    "{:<5} {:<14} {:<6} {:<12} {:<6} {:>9} {:>6} {:>6} {:>7} {:>7} {:>6} {:>6} {:>5} {:>6}{}{}{}",
                    m.set.as_str(),
                    m.method,
                    if m.worked { "yes" } else { "no" },
                    m.pc_out.as_ref().map(|d| format!("{:?}", d.status)).unwrap_or_else(|| "-".into()),
                    m.phone_out.as_ref().map(|d| if d.ok { "ok" } else { "fail" }).unwrap_or("-"),
                    format!("{}{}", if capped { ">=" } else { "" }, f1(met.and_then(|x| x.mbps))),
                    f1(idle.map(|r| r.p50).or(met.and_then(|x| x.rtt_ms_p50))),
                    f1(idle.map(|r| r.p99).or(met.and_then(|x| x.rtt_ms_p99))),
                    f1(sat.map(|r| r.p50)),
                    f1(sat.zip(idle).map(|(s, i)| (s.p50 - i.p50).max(0.0))),
                    f1(met.and_then(|x| x.loss.map(|l| l * 100.0))),
                    knee,
                    conf.map(|c| format!("{c:.2}")).unwrap_or_else(|| "-".into()),
                    ext.map(|e| e.rounds.to_string()).unwrap_or_else(|| "-".into()),
                    if sel.and_then(|s| s.chosen.as_ref()).is_some_and(|id| id.set == m.set && id.name == m.method) { "  <- chosen" } else { "" },
                    if sel.and_then(|s| s.media.as_ref()).is_some_and(|id| id.set == m.set && id.name == m.method) { "  <- media" } else { "" },
                    if capped { "  (capped: lower bound)" } else { "" },
                ));
            }
            if let Some(p) = plan {
                say("");
                say("per-class plan (live video, live audio, interactive, message, bulk):");
                for l in linkprobe::linkxfer::plan::render(p).lines() {
                    say(l);
                }
            }
            for n in &c.report.notes {
                say(&format!("note: {n}"));
            }
            if matches!(c.outcome, Outcome::LinkChosen | Outcome::NetworkUnavailable) { 0 } else { 1 }
        }
        other => {
            say(&format!("unknown subcommand {other}"));
            2
        }
    }
}

fn transport(args: &[String], say: &dyn Fn(&str)) -> Option<TransportChoice> {
    match opt(args, "--transport").as_deref() {
        Some("ble") => Some(TransportChoice::Bluetooth),
        Some("cable") => Some(TransportChoice::Wired),
        Some("auto") | None => Some(TransportChoice::Auto),
        Some(o) => {
            say(&format!("unknown transport {o}: use ble, cable or auto"));
            None
        }
    }
}

fn runtime(say: &dyn Fn(&str)) -> Option<tokio::runtime::Runtime> {
    match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(r) => Some(r),
        Err(e) => {
            say(&format!("cannot start the runtime: {e}"));
            None
        }
    }
}

/// Ultraquick: which methods connect, nothing else. No profile, no stored link, no measurement.
fn list_methods(rest: &[String], say: &(impl Fn(&str) + Clone + Send + Sync + 'static)) -> i32 {
    let Some(choice) = transport(rest, say) else { return 2 };
    let mut opts = crate::linkprofiles::probe_opts();
    opts.choice = choice;
    if let Some(s) = opt(rest, "--secs").and_then(|s| s.parse().ok()) {
        opts.secs = s;
    }
    let Some(rt) = runtime(say) else { return 1 };
    let s2 = say.clone();
    let progress = Arc::new(move |p: linkprobe::Progress| s2(&serde_json::to_string(&p).unwrap_or_default()));
    let r = rt.block_on(linkprobe::list_methods(opts, progress, CancellationToken::new()));
    say(&format!("{{\"final\":{{\"outcome\":{},\"message\":{}}}}}", serde_json::json!(r.outcome), serde_json::json!(r.message)));
    say("");
    say(&format!("{:<5} {:<14} {:<6} {:<12} {:<6}  {}", "set", "method", "works", "pc out", "phone", "description"));
    for m in &r.methods {
        say(&format!(
            "{:<5} {:<14} {:<6} {:<12} {:<6}  {}",
            m.set.as_str(),
            m.method,
            if m.worked { "yes" } else { "no" },
            m.pc_out.as_ref().map(|d| format!("{:?}", d.status)).unwrap_or_else(|| "-".into()),
            m.phone_out.as_ref().map(|d| if d.ok { "ok" } else { "fail" }).unwrap_or("-"),
            m.desc,
        ));
    }
    for n in &r.notes {
        say(&format!("note: {n}"));
    }
    if matches!(r.outcome, Outcome::MethodsListed | Outcome::NetworkUnavailable) { 0 } else { 1 }
}
