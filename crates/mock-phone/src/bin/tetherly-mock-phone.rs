//! `tetherly-mock-phone`: the mock iPhone on its own, or Tetherly launched against it.
//!
//! ```text
//! tetherly-mock-phone serve                 run the mock; prints the ports and the variables
//! tetherly-mock-phone launch [--exe PATH] [--profile DIR] [--fresh] [--instance ID] [-- app args]
//!                                           run the mock and Tetherly against it in a profile
//!                                           of its own; ends when Tetherly exits. `--instance`
//!                                           (or TETHERLY_INSTANCE) runs a side-by-side test copy
//!                                           with that id; every mock port is a free one anyway
//! tetherly-mock-phone ctl <port> <command>  one control command (see `ctl` in the crate)
//! ```
//! The mock is configured by `TETHERLY_MOCK_*` variables (see `config.rs`).

use mock_phone::{Config, MockPhone};
use std::io::{BufRead, Write};
use std::path::PathBuf;

fn usage() -> i32 {
    eprintln!("usage: tetherly-mock-phone serve | launch [--exe PATH] [--profile DIR] [--fresh] [--instance ID] [-- app args] | ctl <port> <command>");
    2
}

fn start() -> std::sync::Arc<MockPhone> {
    let cfg = match Config::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("config: {e}");
            std::process::exit(2);
        }
    };
    match MockPhone::start(cfg) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("cannot start the mock phone: {e}");
            std::process::exit(1);
        }
    }
}

fn describe(m: &MockPhone) {
    println!("mock iPhone \"{}\" ({}) on the cable", m.device_name(), m.cfg.udid);
    println!("usbmux  127.0.0.1:{}", m.usbmux_port);
    println!("control 127.0.0.1:{}", m.ctl_port);
    println!("files   {}", m.files.root.display());
    println!("contacts {}, photos {}, shape {:?}", m.contacts.len(), m.photos.len(), m.shaper.get());
    println!("run Tetherly with:");
    for (k, v) in m.app_env() {
        println!("  set {k}={v}");
    }
}

/// The tetherly.exe built beside this tool (same target folder and profile).
fn default_exe() -> Option<PathBuf> {
    let me = std::env::current_exe().ok()?;
    let p = me.parent()?.join("tetherly.exe");
    p.exists().then_some(p)
}

/// A profile of its own for the app: Roaming and Local app data under `dir`, setup complete in
/// wired mode, so nothing of the real profile (pairing, links, settings) is read or changed.
fn profile(dir: &PathBuf, fresh: bool) -> std::io::Result<(PathBuf, PathBuf)> {
    if fresh {
        let _ = std::fs::remove_dir_all(dir);
    }
    let roaming = dir.join("Roaming");
    let local = dir.join("Local");
    std::fs::create_dir_all(roaming.join("Tetherly"))?;
    std::fs::create_dir_all(local.join("Tetherly"))?;
    let setup = roaming.join("Tetherly").join("setup.json");
    if !setup.exists() {
        std::fs::write(&setup, r#"{"complete":true,"wired":true,"ios_app":true}"#)?;
    }
    Ok((roaming, local))
}

fn launch(args: &[String]) -> i32 {
    let mut exe = default_exe();
    let mut dir: Option<PathBuf> = None;
    let mut fresh = false;
    let mut app_args = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--exe" => exe = it.next().map(PathBuf::from),
            "--profile" => {
                if let Some(d) = it.next() {
                    dir = Some(PathBuf::from(d));
                }
            }
            "--fresh" => fresh = true,
            "--instance" => match it.next() {
                // before anything reads it (the id is read once); the app inherits it
                Some(id) => std::env::set_var(tetherly_windows::instance::ENV, id),
                None => return usage(),
            },
            "--" => {
                app_args.extend(it.by_ref().cloned());
            }
            _ => return usage(),
        }
    }
    if let Ok(v) = std::env::var(tetherly_windows::instance::ENV) {
        if tetherly_windows::instance::id().is_none() {
            eprintln!("{}={v:?}: not [A-Za-z0-9_-]{{1,32}}", tetherly_windows::instance::ENV);
            return 2;
        }
    }
    let dir = dir.unwrap_or_else(|| mock_phone::temp_root().join("profile"));
    let Some(exe) = exe.filter(|e| e.exists()) else {
        eprintln!("no tetherly.exe beside this tool: build it (cargo build -p tetherly --profile fast) or pass --exe");
        return 1;
    };
    let (roaming, local) = match profile(&dir, fresh) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("profile {}: {e}", dir.display());
            return 1;
        }
    };
    let m = start();
    describe(&m);
    println!("profile {}", dir.display());
    if let Some(id) = tetherly_windows::instance::id() {
        println!("instance {id}");
    }
    println!("starting {}", exe.display());
    let mut cmd = std::process::Command::new(&exe);
    cmd.args(&app_args).env("APPDATA", &roaming).env("LOCALAPPDATA", &local);
    for (k, v) in m.app_env() {
        cmd.env(k, v);
    }
    let code = match cmd.spawn() {
        Ok(mut child) => {
            println!("tetherly pid {}", child.id());
            let _ = std::io::stdout().flush();
            child.wait().map(|s| s.code().unwrap_or(0)).unwrap_or(1)
        }
        Err(e) => {
            eprintln!("{}: {e}", exe.display());
            1
        }
    };
    println!("tetherly exited ({code}); stats {}", serde_json::to_string(&m.stats.snapshot()).unwrap_or_default());
    m.stop();
    code
}

fn ctl(args: &[String]) -> i32 {
    let (Some(port), rest) = (args.first(), &args[1.min(args.len())..]) else { return usage() };
    let Ok(mut s) = std::net::TcpStream::connect(("127.0.0.1", port.parse::<u16>().unwrap_or(0))) else {
        eprintln!("no mock phone on 127.0.0.1:{port}");
        return 1;
    };
    let _ = writeln!(s, "{}", rest.join(" "));
    let mut line = String::new();
    let _ = std::io::BufReader::new(s).read_line(&mut line);
    print!("{line}");
    if line.starts_with("error") { 1 } else { 0 }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match args.first().map(String::as_str) {
        Some("serve") | None => {
            let m = start();
            describe(&m);
            println!("type a control command, or quit");
            let _ = std::io::stdout().flush();
            let stdin = std::io::stdin();
            let mut quit = false;
            for line in stdin.lock().lines() {
                let Ok(line) = line else { break };
                if line.trim() == "quit" {
                    quit = true;
                    break;
                }
                let out = m.runtime().block_on(mock_phone::ctl::command(&m, &line));
                println!("{out}");
                let _ = std::io::stdout().flush();
            }
            // stdin closed (run in the background): serve until killed
            if !quit && std::env::var_os("TETHERLY_MOCK_EXIT_ON_EOF").is_none() {
                loop {
                    std::thread::park();
                }
            }
            m.stop();
            0
        }
        Some("launch") => launch(&args[1..]),
        Some("ctl") => ctl(&args[1..]),
        _ => usage(),
    };
    std::process::exit(code);
}
