//! The background probe: started when wired or Bluetooth comes up. It first tries the saved
//! profile's wifi transports (no probe), else runs `linkprobe` over the transport that is up, saves
//! the profile, and brings up one wifi transport per working method that can carry data.

use crate::link::{Event, Link, ProbeProgress};
use crate::transport::{carriage, Kind, TransportId, WifiTarget};
use crate::{store, wire::DATA_PORT};
use linkprobe::methods::MethodId;
use linkprobe::profiles::{ProfileDraft, ProfileStore};
use linkprobe::{Outcome, ProbeOpts, ProbeReport, StoredLink, TransportChoice};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

/// What the app supplies: probe options with its Bluetooth connector, and its profile job lock so
/// the probe never collides with a profile create or reconnect (and `profile_cancel` stops it).
#[derive(Clone)]
pub struct Hooks {
    pub probe_opts: Arc<dyn Fn() -> ProbeOpts + Send + Sync>,
    /// None: another job holds the phone's coordination port.
    pub job_lock: Arc<dyn Fn() -> Option<(Box<dyn Send>, CancellationToken)> + Send + Sync>,
}

impl Default for Hooks {
    fn default() -> Self {
        Hooks { probe_opts: Arc::new(ProbeOpts::default), job_lock: Arc::new(|| Some((Box::new(()) as Box<dyn Send>, CancellationToken::new()))) }
    }
}

static HOOKS: Mutex<Option<Hooks>> = Mutex::new(None);

pub fn set_hooks(h: Hooks) {
    *HOOKS.lock().unwrap_or_else(|e| e.into_inner()) = Some(h);
}

fn hooks() -> Hooks {
    HOOKS.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_default()
}

/// The slower direction's goodput the probe measured, else its legacy throughput.
fn goodput(m: Option<&linkprobe::Metrics>) -> Option<f64> {
    let m = m?;
    let g = [m.ext.as_ref(), m.ext_rev.as_ref()].into_iter().flatten().filter_map(|e| e.goodput_mbps).reduce(f64::min);
    g.or(m.mbps)
}

fn target(id: MethodId, peer: &str, link: Option<&StoredLink>, mbps: Option<f64>) -> Option<WifiTarget> {
    carriage(&id)?;
    let mut addr: SocketAddr = peer.parse().ok()?;
    addr.set_port(DATA_PORT);
    let same = link.filter(|l| l.method == id);
    Some(WifiTarget {
        method: id,
        addr,
        local_ip: same.and_then(|l| l.local_ip.as_deref()).and_then(|s| s.parse().ok()),
        if_index: same.and_then(|l| l.if_index),
        probe_mbps: mbps,
    })
}

/// Every working method that can carry data, fastest first, one per phone address (several
/// methods reach the same address, and their carriers would be the same TCP connection).
pub fn targets_from_report(r: &ProbeReport) -> Vec<WifiTarget> {
    let mut v: Vec<WifiTarget> = r
        .methods
        .iter()
        .filter(|m| m.worked && m.reliable)
        .filter_map(|m| target(MethodId::new(m.set, &m.method), m.peer_addr.as_deref()?, r.link.as_ref(), goodput(m.metrics.as_ref())))
        .collect();
    v.sort_by(|a, b| b.probe_mbps.unwrap_or(0.0).total_cmp(&a.probe_mbps.unwrap_or(0.0)));
    let mut seen = std::collections::HashSet::new();
    v.retain(|t| seen.insert(t.addr));
    v
}

fn net_key(k: &linkprobe::NetworkKey) -> String {
    format!("{}|{}", k.nlm_id.clone().unwrap_or_default(), k.signature.clone().unwrap_or_default())
}

/// `auto`: started by a transport coming up or a network change; a network already probed in
/// this run is not probed again then (only its saved wifi transports are tried).
pub async fn run(link: &'static Link, auto: bool) -> Result<(), String> {
    {
        let mut st = link.st();
        if st.probe_running {
            return Ok(());
        }
        st.probe_running = true;
    }
    let r = run_inner(link, auto).await;
    link.st().probe_running = false;
    if let Err(e) = &r {
        let p = ProbeProgress::Skipped { reason: e.clone() };
        link.st().last_probe = Some(p.clone());
        link.emit(Event::Probe { progress: p });
    }
    r
}

async fn run_inner(link: &'static Link, auto: bool) -> Result<(), String> {
    let via = {
        let st = link.st();
        if st.sessions.keys().any(|t| t.kind == Kind::Wifi) && auto {
            return Ok(());
        }
        if st.sessions.contains_key(&TransportId::of(Kind::Wired)) {
            Kind::Wired
        } else if st.sessions.contains_key(&TransportId::of(Kind::Bluetooth)) {
            Kind::Bluetooth
        } else {
            return Err("connect by cable or Bluetooth first".into());
        }
    };
    let store = ProfileStore::system();
    let s2 = store.clone();
    let (net, existing) = tokio::task::spawn_blocking(move || (s2.current_network(), s2.for_current_network())).await.map_err(|e| e.to_string())?;
    let key = net_key(&net);

    // later starts: the saved profile's wifi transports, no probe
    if let Some((p, _)) = &existing {
        link.set_profile(&p.id);
        if let Some(l) = &p.link {
            let mut targets = store::profile(&p.id).wifi;
            if targets.is_empty() {
                targets.extend(l.peer_addr.as_deref().filter(|_| l.client == "pc").and_then(|a| target(l.method.clone(), a, Some(l), goodput(l.metrics.as_ref()))));
            }
            let up = link.bring_up_wifi(targets, &l.pc_token).await;
            if !up.is_empty() {
                let pr = ProbeProgress::Revalidated { wifi: up };
                link.st().last_probe = Some(pr.clone());
                link.emit(Event::Probe { progress: pr });
                return Ok(());
            }
        }
    }
    if auto && link.st().probed_nets.contains(&key) {
        return Ok(());
    }

    let h = hooks();
    let (guard, cancel) = (h.job_lock)().ok_or("another profile job is running")?;
    let mut opts = (h.probe_opts)();
    opts.choice = if via == Kind::Wired { TransportChoice::Wired } else { TransportChoice::Bluetooth };
    let draft = match &existing {
        Some((p, _)) => ProfileDraft { id: p.id.clone(), name: p.name.clone(), created_ms: p.created_ms, transport: p.transport, net: store.network_source() },
        None => {
            let name = if net.label.trim().is_empty() { "This network".to_string() } else { net.label.clone() };
            ProfileDraft::new(&name, store.network_source())?
        }
    };
    opts.profile = Some(draft);
    link.emit(Event::Probe { progress: ProbeProgress::Started { via } });
    let progress: linkprobe::ProgressFn = Arc::new(move |p| link.emit(Event::Probe { progress: ProbeProgress::Linkprobe { progress: p } }));
    let report = linkprobe::probe(opts, progress, cancel).await;
    drop(guard);
    if matches!(report.outcome, Outcome::LinkChosen | Outcome::NetworkUnavailable) {
        link.st().probed_nets.insert(key);
        if let Some(p) = report.profile.clone() {
            let id = p.id.clone();
            let s2 = store.clone();
            tokio::task::spawn_blocking(move || s2.upsert(p, true)).await.map_err(|e| e.to_string())??;
            link.set_profile(&id);
        }
    }
    let mut up = Vec::new();
    let pid = link.st().profile_id.clone();
    if let (Some(l), Some(pid)) = (report.link.as_ref(), pid) {
        let targets = targets_from_report(&report);
        up = link.bring_up_wifi(targets.clone(), &l.pc_token).await;
        let keep: Vec<WifiTarget> = targets.into_iter().filter(|t| up.iter().any(|u| u.name == t.method.to_string())).collect();
        store::update(|f| f.profiles.entry(pid).or_default().wifi = keep);
    }
    let pr = ProbeProgress::Finished { outcome: report.outcome, message: report.message.clone(), wifi: up.clone() };
    link.st().last_probe = Some(pr.clone());
    link.emit(Event::Probe { progress: pr });
    // no wireless method carries data: Bluetooth is the wireless transport
    if up.is_empty() && via == Kind::Wired {
        let _ = link.try_bluetooth().await;
    }
    Ok(())
}
