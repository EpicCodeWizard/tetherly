//! WebRTC data channels (webrtc, webrtcu). The phone offers two channels in its blob
//! (`rtc_offer`: "rel" reliable+ordered, "unrel" unordered with maxRetransmits 0); the PC
//! answers in its blob (`rtc_answer`), non-trickle: the SDP carries every candidate.

use crate::engine::{Engine, Link, LinkTx};
use crate::methods::{MethodId, Set};
use std::net::IpAddr;
use std::sync::Arc;
use webrtc::api::setting_engine::SettingEngine;
use webrtc::api::APIBuilder;
use webrtc::data_channel::data_channel_init::RTCDataChannelInit;
use webrtc::data_channel::data_channel_message::DataChannelMessage;
use webrtc::data_channel::RTCDataChannel;
use webrtc::ice::mdns::MulticastDnsMode;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::peer_connection::RTCPeerConnection;

#[derive(Clone, Debug, Default)]
pub struct RtcOpts {
    /// `stun:host:port` URLs; empty in the same-network set (host candidates only).
    pub ice_servers: Vec<String>,
    /// Only these local addresses become candidates (the shared adapter); None: all.
    pub only_ips: Option<Vec<IpAddr>>,
    pub loopback: bool,
}

pub fn method_of(label: &str) -> &'static str {
    if label == "rel" {
        "webrtc"
    } else {
        "webrtcu"
    }
}

async fn new_pc(opts: &RtcOpts) -> Result<Arc<RTCPeerConnection>, String> {
    let mut se = SettingEngine::default();
    se.set_ice_multicast_dns_mode(MulticastDnsMode::Disabled);
    se.set_include_loopback_candidate(opts.loopback);
    if let Some(ips) = opts.only_ips.clone() {
        se.set_ip_filter(Box::new(move |ip| ips.contains(&ip)));
    }
    let api = APIBuilder::new().with_setting_engine(se).build();
    let cfg = RTCConfiguration {
        ice_servers: if opts.ice_servers.is_empty() {
            vec![]
        } else {
            vec![RTCIceServer { urls: opts.ice_servers.clone(), ..Default::default() }]
        },
        ..Default::default()
    };
    api.new_peer_connection(cfg).await.map(Arc::new).map_err(|e| e.to_string())
}

fn hook(eng: Arc<Engine>, set: Set, dc: Arc<RTCDataChannel>, pc: Arc<RTCPeerConnection>) {
    let m = method_of(dc.label());
    let id = MethodId::new(set, m);
    let d2 = dc.clone();
    let e2 = eng.clone();
    let id2 = id.clone();
    dc.on_open(Box::new(move || {
        Box::pin(async move {
            e2.log(format!("[webrtc] data channel '{}' open", d2.label()));
            e2.keep_link(&id2, Link { tx: LinkTx::Rtc(d2), addr: "data channel".into(), iface: None });
        })
    }));
    let d3 = dc.clone();
    dc.on_message(Box::new(move |msg: DataChannelMessage| {
        let eng = eng.clone();
        let dc = d3.clone();
        let pc = pc.clone();
        Box::pin(async move {
            let text = String::from_utf8_lossy(&msg.data).into_owned();
            let via = format!("datachannel:{} [{}]", dc.label(), pair_of(&pc).await);
            let tx = LinkTx::Rtc(dc);
            eng.dispatch(set, &text, &via, &move |s| tx.send_now(s));
        })
    }));
}

pub struct Rtc {
    pub pc: Arc<RTCPeerConnection>,
}

impl Rtc {
    /// The nominated pair, `host->srflx 1.2.3.4:5000` style; contains "relay" for TURN.
    pub async fn pair(&self) -> String {
        pair_of(&self.pc).await
    }

    pub async fn close(&self) {
        let _ = self.pc.close().await;
    }
}

async fn pair_of(pc: &RTCPeerConnection) -> String {
    match pc.sctp().transport().ice_transport().get_selected_candidate_pair().await {
        Some(p) => format!("{p}"),
        None => "pair?".into(),
    }
}

async fn local_sdp(pc: &RTCPeerConnection, desc: RTCSessionDescription) -> Result<String, String> {
    let mut gathered = pc.gathering_complete_promise().await;
    pc.set_local_description(desc).await.map_err(|e| e.to_string())?;
    let _ = tokio::time::timeout(std::time::Duration::from_secs(15), gathered.recv()).await;
    pc.local_description().await.map(|d| d.sdp).ok_or_else(|| "no local description".into())
}

/// The PC's side: answer the phone's offer.
pub async fn answer(eng: Arc<Engine>, set: Set, offer_sdp: &str, opts: &RtcOpts) -> Result<(Rtc, String), String> {
    let pc = new_pc(opts).await?;
    let (e2, p2) = (eng.clone(), pc.clone());
    pc.on_data_channel(Box::new(move |dc| {
        hook(e2.clone(), set, dc, p2.clone());
        Box::pin(async {})
    }));
    let offer = RTCSessionDescription::offer(offer_sdp.to_string()).map_err(|e| e.to_string())?;
    pc.set_remote_description(offer).await.map_err(|e| e.to_string())?;
    let ans = pc.create_answer(None).await.map_err(|e| e.to_string())?;
    let sdp = local_sdp(&pc, ans).await?;
    Ok((Rtc { pc }, sdp))
}

/// The phone's side (fake phone in tests): two channels and an offer.
pub async fn offer(eng: Arc<Engine>, set: Set, opts: &RtcOpts) -> Result<(Rtc, String), String> {
    let pc = new_pc(opts).await?;
    let rel = pc.create_data_channel("rel", None).await.map_err(|e| e.to_string())?;
    let init = RTCDataChannelInit { ordered: Some(false), max_retransmits: Some(0), ..Default::default() };
    let unrel = pc.create_data_channel("unrel", Some(init)).await.map_err(|e| e.to_string())?;
    hook(eng.clone(), set, rel, pc.clone());
    hook(eng, set, unrel, pc.clone());
    let off = pc.create_offer(None).await.map_err(|e| e.to_string())?;
    let sdp = local_sdp(&pc, off).await?;
    Ok((Rtc { pc }, sdp))
}

/// How long a webrtc test waits for its session: the offer and the answer come in `rtc`
/// messages after the blobs, once gathered, so the test's turn may come first.
pub const SESSION_WAIT: std::time::Duration = std::time::Duration::from_secs(20);

/// Waits until `slot` holds a session (true) or [`SESSION_WAIT`] passed or `cancel` fired.
pub async fn wait_session(slot: &tokio::sync::Mutex<Option<Rtc>>, cancel: &tokio_util::sync::CancellationToken) -> bool {
    let until = tokio::time::Instant::now() + SESSION_WAIT;
    loop {
        if slot.lock().await.is_some() {
            return true;
        }
        if tokio::time::Instant::now() >= until || cancel.is_cancelled() {
            return false;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
}

pub async fn set_answer(rtc: &Rtc, sdp: &str) -> Result<(), String> {
    let a = RTCSessionDescription::answer(sdp.to_string()).map_err(|e| e.to_string())?;
    rtc.pc.set_remote_description(a).await.map_err(|e| e.to_string())
}
