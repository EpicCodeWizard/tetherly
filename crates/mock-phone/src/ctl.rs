//! The control port: one command per line on 127.0.0.1, one line back (JSON or `ok`/`error`).
//! The same commands work in process through [`command`].
//!
//! ```text
//! stats                          counters (usbmux, carriers, bytes, opens per service, ...)
//! log                            the last lines of what happened
//! unplug | plug                  the cable out / in (a new device id each time)
//! replug [ms]                    out, wait (default 500 ms), in
//! flap <n> [ms]                  n replugs, ms apart (default 300): a reconnect storm
//! drop                           every connection ends, the phone stays plugged in
//! app open|closed                the Tetherly app opens / closes on the phone
//! mute on|off                    the phone stops / starts answering pings
//! shape [k=v ...]                show or change the cable: latency_ms jitter_ms mbps up_mbps
//!                                down_mbps stall stall_ms drop_after_ms connect_ms refuse
//! profile <name>                 ideal | usb2 | usb3 | slow | flaky
//! battery <pct> [charging|unplugged]
//! name <text>                    the device name lockdown reports
//! copy <text>                    the phone copies text (the PC's clipboard gets it)
//! paste                          the phone pastes: returns the PC's clipboard text
//! contacts add|del|edit <n>      a live change on the phone
//! photos add|del <n>             new or deleted photos (a `changed` notice)
//! files touch <name>             writes a file at the drive's root (the watch reports it)
//! ```

use crate::config::Shape;
use crate::MockPhone;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

pub async fn run(m: Arc<MockPhone>, l: TcpListener) {
    loop {
        let Ok((c, _)) = l.accept().await else { return };
        let m = m.clone();
        tokio::spawn(async move {
            let (r, mut w) = c.into_split();
            let mut lines = BufReader::new(r).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let out = command(&m, &line).await;
                if w.write_all(format!("{out}\n").as_bytes()).await.is_err() {
                    return;
                }
            }
        });
    }
}

fn shape_json(s: &Shape) -> String {
    serde_json::to_string(s).unwrap_or_default()
}

fn set_shape(s: &mut Shape, args: &[&str]) -> Result<(), String> {
    for a in args {
        let (k, v) = a.split_once('=').ok_or_else(|| format!("{a}: want key=value"))?;
        let f: f64 = v.parse().map_err(|_| format!("{a}: not a number"))?;
        match k {
            "latency_ms" => s.latency_us = (f * 1000.0) as u64,
            "jitter_ms" => s.jitter_us = (f * 1000.0) as u64,
            "mbps" => {
                s.up_mbps = f;
                s.down_mbps = f;
            }
            "up_mbps" => s.up_mbps = f,
            "down_mbps" => s.down_mbps = f,
            "stall" => s.stall_prob = f,
            "stall_ms" => s.stall_ms = f as u64,
            "drop_after_ms" => s.drop_after_ms = f as u64,
            "connect_ms" => s.connect_ms = f as u64,
            "refuse" => s.refuse_prob = f,
            _ => return Err(format!("no shape key {k}")),
        }
    }
    Ok(())
}

/// Runs one control command.
pub async fn command(m: &Arc<MockPhone>, line: &str) -> String {
    let w: Vec<&str> = line.split_whitespace().collect();
    let n = |i: usize, d: usize| w.get(i).and_then(|v| v.parse().ok()).unwrap_or(d);
    let r: Result<String, String> = match w.as_slice() {
        [] => Ok(String::new()),
        ["stats"] => Ok(serde_json::to_string(&m.stats.snapshot()).unwrap_or_default()),
        ["log"] => {
            let l = m.stats.log.lock().unwrap_or_else(|e| e.into_inner());
            Ok(serde_json::to_string(&l[l.len().saturating_sub(50)..]).unwrap_or_default())
        }
        ["unplug"] => {
            m.unplug();
            Ok("ok".into())
        }
        ["plug"] => {
            m.plug();
            Ok("ok".into())
        }
        ["replug", ..] => {
            m.unplug();
            tokio::time::sleep(Duration::from_millis(n(1, 500) as u64)).await;
            m.plug();
            Ok("ok".into())
        }
        ["flap", ..] => {
            let (times, ms) = (n(1, 5), n(2, 300) as u64);
            for _ in 0..times {
                m.unplug();
                tokio::time::sleep(Duration::from_millis(ms / 2)).await;
                m.plug();
                tokio::time::sleep(Duration::from_millis(ms / 2)).await;
            }
            Ok("ok".into())
        }
        ["drop"] => {
            m.drop_carriers();
            Ok("ok".into())
        }
        ["app", "open"] => {
            m.set_app(true);
            Ok("ok".into())
        }
        ["app", "closed"] => {
            m.set_app(false);
            Ok("ok".into())
        }
        ["mute", on] => {
            m.phone.mute.store(*on == "on", Ordering::Relaxed);
            Ok("ok".into())
        }
        ["shape"] => Ok(shape_json(&m.shaper.get())),
        ["shape", args @ ..] => {
            let mut s = m.shaper.get();
            set_shape(&mut s, args).map(|_| {
                m.shaper.set(s);
                shape_json(&s)
            })
        }
        ["profile", p] => match Shape::profile(p) {
            Some(s) => {
                m.shaper.set(s);
                Ok(shape_json(&s))
            }
            None => Err(format!("no profile {p}")),
        },
        ["battery", pct, rest @ ..] => match pct.parse::<u8>() {
            Ok(v) => {
                m.battery.store(v.min(100), Ordering::Relaxed);
                if let Some(c) = rest.first() {
                    m.charging.store(*c == "charging", Ordering::Relaxed);
                }
                Ok("ok".into())
            }
            Err(_) => Err("battery <0-100>".into()),
        },
        ["name", ..] => {
            m.set_device_name(line.trim_start()[4..].trim());
            Ok("ok".into())
        }
        ["copy", ..] => {
            let text = line.trim_start()[4..].trim();
            m.clipboard.copy_text(text).await.map(|d| format!("{{\"ack_us\":{}}}", d.as_micros()))
        }
        ["paste"] => {
            let spill = crate::temp_root().join("paste");
            let _ = std::fs::create_dir_all(&spill);
            m.clipboard.paste(&spill).await.map(|(c, d)| {
                let text = crate::services::clipboard::Clipboard::text_of(&c).unwrap_or_default();
                serde_json::json!({"text": text, "items": c.items.len(), "us": d.as_micros() as u64}).to_string()
            })
        }
        ["contacts", op, ..] => {
            let k = n(2, 1);
            match *op {
                "add" => m.contacts.add(k),
                "del" => m.contacts.delete(k),
                "edit" => m.contacts.edit(k),
                _ => return "error contacts add|del|edit <n>".into(),
            }
            Ok(format!("{{\"contacts\":{},\"g\":{}}}", m.contacts.len(), m.contacts.generation()))
        }
        ["photos", "add", ..] => {
            let ids = m.photos.add(n(2, 1));
            Ok(serde_json::json!({"added": ids, "photos": m.photos.len()}).to_string())
        }
        ["photos", "del", ..] => {
            let ids = m.photos.remove(n(2, 1));
            Ok(serde_json::json!({"removed": ids, "photos": m.photos.len()}).to_string())
        }
        ["files", "touch", name] => {
            let p = m.files.root.join(name);
            std::fs::write(&p, format!("touched {:?}\n", std::time::SystemTime::now())).map(|_| "ok".into()).map_err(|e| e.to_string())
        }
        _ => Err(format!("unknown command: {line}")),
    };
    match r {
        Ok(s) => s,
        Err(e) => format!("error {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shape_keys() {
        let mut s = Shape::default();
        set_shape(&mut s, &["latency_ms=1.5", "mbps=100", "stall=0.01", "refuse=0.2"]).unwrap();
        assert_eq!((s.latency_us, s.up_mbps, s.down_mbps, s.stall_prob, s.refuse_prob), (1500, 100.0, 100.0, 0.01, 0.2));
        assert!(set_shape(&mut s, &["nope=1"]).is_err());
        assert!(set_shape(&mut s, &["latency_ms"]).is_err());
    }
}
