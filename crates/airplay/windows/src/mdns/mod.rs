//! Discovery: `<name>._airplay._tcp` and `<MAC>@<name>._raop._tcp` on every adapter the phone
//! can reach ([`ifaces`]), through Windows' DnsServiceRegister ([`windns`]) and, where that
//! fails, our own responder ([`dns`]). Adapters are rescanned every few seconds, so turning on
//! the Mobile hotspot after Start works.

pub mod dns;
pub mod ifaces;
pub mod windns;

use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const RESCAN: Duration = Duration::from_secs(5);

/// What gets advertised.
#[derive(Clone, Debug)]
pub struct ServiceSet {
    pub name: String,
    /// The name in the RAOP label, shortened so `<12 hex>@<name>` fits 63 bytes.
    pub raop_name: String,
    /// The device id as 12 uppercase hex digits (the RAOP instance prefix).
    pub mac_hex: String,
    pub port: u16,
    pub airplay_txt: Vec<(String, String)>,
    pub raop_txt: Vec<(String, String)>,
    /// Whether `_raop._tcp` is advertised. With audio hidden it stays on by default (its `ft`
    /// carries the same reduced bits as `_airplay._tcp` and /info): with no RAOP service either,
    /// iOS left the receiver out of Screen Mirroring. `TETHERLY_AIRPLAY_HIDE=raop|both` drops it.
    pub raop: bool,
    /// Host label prefix; the interface index is appended.
    pub host_base: String,
}

impl ServiceSet {
    pub fn raop_instance(&self) -> String {
        format!("{}@{}", self.mac_hex, self.raop_name)
    }

    pub fn advert(&self, ip: Ipv4Addr, host: &str) -> dns::Advert {
        let txt = |v: &[(String, String)]| v.iter().map(|(k, x)| format!("{k}={x}")).collect();
        dns::Advert {
            host: format!("{host}.local"),
            ip,
            services: std::iter::once(dns::Service { instance: self.name.clone(), service_type: dns::AIRPLAY.into(), port: self.port, txt: txt(&self.airplay_txt) })
                .chain(self.raop.then(|| dns::Service { instance: self.raop_instance(), service_type: dns::RAOP.into(), port: self.port, txt: txt(&self.raop_txt) }))
                .collect(),
        }
    }
}

pub type LogFn = Arc<dyn Fn(&str) + Send + Sync>;

enum Way {
    Windows(Vec<windns::Registration>),
    Own(Arc<AtomicBool>, JoinHandle<()>),
}

impl Way {
    fn end(self) {
        match self {
            Way::Windows(regs) => drop(regs),
            Way::Own(stop, t) => {
                stop.store(true, Ordering::Relaxed);
                let _ = t.join();
            }
        }
    }
}

fn advertise_on(set: &ServiceSet, i: &ifaces::Iface, use_windows: bool, log: &LogFn) -> Way {
    let host = format!("{}-{}", set.host_base, i.index);
    if use_windows {
        // Windows publishes no address record for a made-up host name, so the SRV target is
        // the PC's own .local name, which Windows mDNS answers on every interface
        let pc = windns::machine_host().unwrap_or_else(|| host.clone());
        let a = windns::Registration::register(&set.name, "_airplay._tcp", &pc, i.ip, set.port, &set.airplay_txt, i.index);
        let r = if set.raop { windns::Registration::register(&set.raop_instance(), "_raop._tcp", &pc, i.ip, set.port, &set.raop_txt, i.index).map(Some) } else { Ok(None) };
        match (a, r) {
            (Ok(a), Ok(r)) => {
                log(&format!("advertising on {} ({}) through Windows as {pc}.local{}", i.friendly, i.ip, if set.raop { "" } else { " (no audio service)" }));
                return Way::Windows(std::iter::once(a).chain(r).collect());
            }
            (a, r) => {
                let why = a.err().or(r.err()).unwrap_or_default();
                log(&format!("Windows mDNS registration on {} failed ({why}); using the built-in responder", i.friendly));
            }
        }
    }
    let advert = set.advert(i.ip, &host);
    let stop = Arc::new(AtomicBool::new(false));
    let s2 = stop.clone();
    let log2 = log.clone();
    let name = i.friendly.clone();
    let t = std::thread::Builder::new()
        .name("airplay-mdns".into())
        .spawn(move || {
            if let Err(e) = dns::respond(&advert, &s2) {
                log2(&format!("discovery on {name} failed: {e}"));
            }
        })
        .expect("mdns thread");
    log(&format!("advertising on {} ({}) with the built-in responder", i.friendly, i.ip));
    Way::Own(stop, t)
}

/// Advertises until dropped.
pub struct Advertiser {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Advertiser {
    /// `use_windows` false skips DnsServiceRegister (tests of the fallback).
    pub fn start(set: ServiceSet, use_windows: bool, log: LogFn) -> Advertiser {
        let stop = Arc::new(AtomicBool::new(false));
        let s2 = stop.clone();
        let thread = std::thread::Builder::new()
            .name("airplay-advertise".into())
            .spawn(move || {
                let mut live: HashMap<Ipv4Addr, Way> = HashMap::new();
                let mut next = Instant::now();
                let mut warned_none = false;
                while !s2.load(Ordering::Relaxed) {
                    if Instant::now() >= next {
                        next = Instant::now() + RESCAN;
                        let want = ifaces::choose(&ifaces::list());
                        let gone: Vec<Ipv4Addr> = live.keys().filter(|ip| !want.iter().any(|w| w.ip == **ip)).copied().collect();
                        for ip in gone {
                            if let Some(w) = live.remove(&ip) {
                                w.end();
                                log(&format!("stopped advertising on {ip}"));
                            }
                        }
                        for i in &want {
                            live.entry(i.ip).or_insert_with(|| advertise_on(&set, i, use_windows, &log));
                        }
                        if want.is_empty() && !warned_none {
                            log("no network the phone can reach: turn on the Mobile hotspot or join the phone's Wi-Fi");
                        }
                        warned_none = want.is_empty();
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                for (_, w) in live.drain() {
                    w.end();
                }
            })
            .expect("advertise thread");
        Advertiser { stop, thread: Some(thread) }
    }
}

impl Drop for Advertiser {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
