//! A phone side of the coordination protocol built from the same engine: the fake phone of the
//! end-to-end tests, and a reference for the iOS app's implementation of the contract.

use crate::coord::{unix_ms, Conn, Msg, WireProfile};
use crate::diff::Diff;
use crate::engine::{Dir, Engine, Event, Role, Status};
use crate::methods::{MethodId, Set};
use crate::rtc;
use crate::same::Same;
use crate::side::SideOpts;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// What the fake phone ended with.
#[derive(Debug, Default, Clone)]
pub struct PhoneOutcome {
    pub chosen: Option<(Option<String>, Option<String>)>,
    pub results: std::collections::BTreeMap<MethodId, crate::engine::MethodState>,
    pub measured: Vec<MethodId>,
    /// The profiles this phone holds after the session (see [`PhoneProfiles`]).
    pub profiles: Vec<WireProfile>,
    pub active_profile: Option<String>,
    /// Ids of the `forget_profile` messages it got.
    pub forgotten: Vec<String>,
    /// The session was a reconnect (no probe engines were started).
    pub reconnect: bool,
}

/// The phone app's profile store, shared by every session of one fake phone.
#[derive(Debug, Default)]
pub struct PhoneProfiles {
    pub list: Mutex<Vec<WireProfile>>,
    pub active: Mutex<Option<String>>,
    pub forgotten: Mutex<Vec<String>>,
}

impl PhoneProfiles {
    fn put(&self, p: WireProfile) {
        let mut l = self.list.lock().unwrap();
        if p.active {
            *self.active.lock().unwrap() = Some(p.id.clone());
        }
        match l.iter_mut().find(|x| x.id == p.id) {
            Some(x) => *x = p,
            None => l.push(p),
        }
    }

    /// The PC's list replaces the phone's.
    fn replace(&self, list: Vec<WireProfile>, active: Option<String>) {
        *self.list.lock().unwrap() = list;
        *self.active.lock().unwrap() = active;
    }

    fn forget(&self, id: &str) {
        self.list.lock().unwrap().retain(|p| p.id != id);
        let mut a = self.active.lock().unwrap();
        if a.as_deref() == Some(id) {
            *a = None;
        }
        self.forgotten.lock().unwrap().push(id.to_string());
    }

    fn snapshot(&self, out: &mut PhoneOutcome) {
        out.profiles = self.list.lock().unwrap().clone();
        out.active_profile = self.active.lock().unwrap().clone();
        out.forgotten = self.forgotten.lock().unwrap().clone();
    }

    /// Answers the profile messages; true when `m` was one.
    async fn handle<S: AsyncRead + AsyncWrite + Send>(&self, conn: &Conn<S>, m: &Msg) -> bool {
        match m {
            Msg::Profile(p) => {
                self.put(p.clone());
                let _ = conn.send(&Msg::ProfileAck { id: p.id.clone(), ok: true, detail: "stored".into() }).await;
                true
            }
            Msg::Profiles { list, active } => {
                self.replace(list.clone(), active.clone());
                let _ = conn.send(&Msg::Ack { of: "profiles".into(), method: None, ok: Some(true), detail: Some(format!("{} stored", list.len())) }).await;
                true
            }
            Msg::ForgetProfile { id } => {
                self.forget(id);
                let _ = conn.send(&Msg::Ack { of: "forget_profile".into(), method: None, ok: Some(true), detail: None }).await;
                true
            }
            _ => false,
        }
    }
}

/// Serves one coordination session on `stream` (the phone app's port 47130).
pub async fn serve<S>(stream: S, opts: SideOpts, cancel: CancellationToken) -> PhoneOutcome
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    serve_with(stream, opts, cancel, Arc::new(PhoneProfiles::default())).await
}

fn phone_hello() -> Msg {
    Msg::Hello { v: crate::coord::VERSION, role: "phone".into(), profiles: Some(crate::coord::PROFILES_VERSION), mode: None }
}

/// [`serve`] with a profile store that outlives the session (a reconnect and the probe after it).
/// A `hello` with `mode: "reconnect"` is answered without starting any probe engine: the session
/// takes profiles until the PC says `bye`.
pub async fn serve_with<S>(stream: S, opts: SideOpts, cancel: CancellationToken, profiles: Arc<PhoneProfiles>) -> PhoneOutcome
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let conn = Arc::new(Conn::new(stream));
    let first = tokio::select! {
        m = conn.recv() => m,
        _ = cancel.cancelled() => return PhoneOutcome::default(),
    };
    let Ok(Some(first)) = first else { return PhoneOutcome::default() };
    if matches!(&first, Msg::Hello { mode: Some(m), .. } if m == "reconnect") {
        let mut out = PhoneOutcome { reconnect: true, ..Default::default() };
        let _ = conn.send(&phone_hello()).await;
        loop {
            let m = tokio::select! {
                m = conn.recv() => m,
                _ = cancel.cancelled() => break,
            };
            let Ok(Some(m)) = m else { break };
            if profiles.handle(&conn, &m).await {
                continue;
            }
            if matches!(m, Msg::Bye) {
                break;
            }
        }
        profiles.snapshot(&mut out);
        return out;
    }
    let (etx, mut erx) = mpsc::unbounded_channel();
    let eng = Engine::new(Role::Phone, None, etx, cancel.clone());
    let so = Arc::new(opts);
    {
        let conn = conn.clone();
        tokio::spawn(async move {
            while let Some(ev) = erx.recv().await {
                match ev {
                    Event::Result { id, dir, status, detail, iface } => {
                        if status == Status::Na && detail.is_empty() {
                            continue;
                        }
                        let _ = conn
                            .send(&Msg::Result {
                                method: id.name.clone(),
                                set: id.set.as_str().into(),
                                dir: if dir == Dir::Out { "out" } else { "in" }.into(),
                                ok: matches!(status, Status::Ok | Status::Relay),
                                detail,
                                iface,
                                status: Some(crate::probe::status_word(status).into()),
                                relay: (status == Status::Relay).then_some(true),
                            })
                            .await;
                    }
                    Event::Log(_) | Event::Attempt { .. } => {}
                }
            }
        });
    }
    let table = so.adapters.clone().unwrap_or_else(crate::netinfo::adapters);
    let shared = table.iter().find(|a| a.ip.is_ipv4()).cloned();
    let same = match shared {
        Some(sh) => Some(Same::start(eng.clone(), so.clone(), None, sh, &table).await),
        None => None,
    };
    let diff = Diff::start(eng.clone(), so.clone(), None, &table).await;
    let mut out = PhoneOutcome::default();
    let mut pending = Some(first);
    loop {
        let m = match pending.take() {
            Some(m) => Ok(Some(m)),
            None => tokio::select! {
                m = conn.recv() => m,
                _ = cancel.cancelled() => break,
            },
        };
        let Ok(Some(m)) = m else { break };
        if profiles.handle(&conn, &m).await {
            continue;
        }
        match m {
            Msg::Hello { .. } => {
                let _ = conn.send(&phone_hello()).await;
                // each set's details go the moment they are ready, the offers on their own
                if let Some(s) = &same {
                    let _ = conn.send(&Msg::Blob { side: "phone".into(), data: serde_json::json!({ "same": s.blob(None) }) }).await;
                    let (conn, eng, s) = (conn.clone(), eng.clone(), s.clone());
                    tokio::spawn(async move {
                        if let Ok((r, sdp)) = rtc::offer(eng, Set::Same, &s.rtc_opts()).await {
                            *s.rtc.lock().await = Some(r);
                            let _ = conn.send(&Msg::Rtc { set: "same".into(), sdp }).await;
                        }
                    });
                }
                let (conn, eng, diff) = (conn.clone(), eng.clone(), diff.clone());
                tokio::spawn(async move {
                    diff.setup().await;
                    let _ = conn.send(&Msg::Blob { side: "phone".into(), data: serde_json::json!({ "diff": diff.blob(None) }) }).await;
                    if let Ok((r, sdp)) = rtc::offer(eng, Set::Diff, &diff.rtc_opts()).await {
                        *diff.rtc.lock().await = Some(r);
                        let _ = conn.send(&Msg::Rtc { set: "diff".into(), sdp }).await;
                    }
                });
            }
            Msg::Blob { side, data } if side == "pc" => {
                if let (Some(s), true) = (&same, data["same"].is_object()) {
                    s.set_peer(data["same"].clone());
                }
                if data["diff"].is_object() {
                    diff.set_peer(data["diff"].clone());
                }
            }
            Msg::Rtc { set, sdp } => {
                let slot = match Set::parse(&set) {
                    Some(Set::Same) => same.as_ref().map(|s| &s.rtc),
                    Some(Set::Diff) => Some(&diff.rtc),
                    None => None,
                };
                if let Some(slot) = slot {
                    if let Some(r) = slot.lock().await.as_ref() {
                        let _ = rtc::set_answer(r, &sdp).await;
                    }
                }
            }
            Msg::Clock { pc_ms, .. } => {
                let _ = conn.send(&Msg::Clock { pc_ms, phone_ms: Some(unix_ms()) }).await;
            }
            Msg::Run { id, secs, set, .. } => {
                let (conn, same, diff) = (conn.clone(), same.clone(), diff.clone());
                let (do_same, do_diff) = (set != "diff", set != "same");
                tokio::spawn(async move {
                    let window = Duration::from_secs(secs.saturating_sub(10).clamp(15, 90));
                    let a = async {
                        if let (Some(s), true) = (same, do_same) {
                            s.run_out().await
                        }
                    };
                    let b = async {
                        if do_diff {
                            diff.run_out(window).await
                        }
                    };
                    tokio::join!(a, b);
                    let _ = conn.send(&Msg::Done { id }).await;
                });
            }
            Msg::Measure { method, set, secs, round, .. } => {
                let Some(set) = Set::parse(&set) else { continue };
                let id = MethodId::new(set, &method);
                out.measured.push(id.clone());
                eng.measure_reset(&id);
                let (conn, eng) = (conn.clone(), eng.clone());
                tokio::spawn(async move {
                    // the phone opens the method and sends; the PC measures after this reply
                    if round.is_some() {
                        let reliable = id.info().is_some_and(|i| i.reliable);
                        let m = match eng.link(&id) {
                            Some(l) => {
                                let d = crate::measure::run_round(&eng, &id, &l, reliable, &crate::measure::RoundCfg::standard().scaled(secs)).await;
                                crate::measure::Measured { ok: !d.idle.is_empty(), detail: "round".into(), reliable, secs: d.secs, round: Some(d), ..Default::default() }
                            }
                            None => crate::measure::Measured { detail: "no open channel for this method".into(), reliable, ..Default::default() },
                        };
                        let _ = conn.send(&Msg::Metrics { method: id.name.clone(), set: id.set.as_str().into(), side: "phone".into(), m }).await;
                        return;
                    }
                    let m = crate::measure::run_side(&eng, &id, eng.link(&id), secs, None).await;
                    let _ = conn.send(&Msg::Metrics { method: id.name.clone(), set: id.set.as_str().into(), side: "phone".into(), m }).await;
                });
            }
            Msg::Choose { method, set, .. } => {
                let method = method.filter(|m| !m.is_empty() && m != "none");
                let set = set.filter(|_| method.is_some());
                let _ = conn.send(&Msg::Ack { of: "choose".into(), method: method.clone(), ok: Some(true), detail: None }).await;
                out.chosen = Some((method, set));
            }
            Msg::Bye => break,
            _ => {}
        }
    }
    out.results = eng.results();
    profiles.snapshot(&mut out);
    cancel.cancel();
    out
}
