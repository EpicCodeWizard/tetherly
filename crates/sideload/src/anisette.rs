//! Anisette from a Mac-based anisette v3 server, with one identity for every Apple request.
//!
//! Since late 2026 GrandSlam checks that every request of a sign-in describes the same computer
//! (the `-29004` and `-22410` errors), so this module is the only place that decides the identity:
//! the client info, the User-Agent and the device id (with `X-Apple-I-MD-LU`, both derived from
//! one random 16-byte identifier). The lookup and provisioning requests here, and plume_core's
//! login, 2FA and token requests (through `AnisetteData::user_agent` and the headers this source
//! returns), all send that one identity.
//!
//! Each server keeps its own registration (`%LOCALAPPDATA%\Tetherly\sideload\anisette\<tag>\
//! registration.dpapi`, DPAPI encrypted) together with the identity it was made with. A changed
//! server URL, client info or User-Agent registers a new device; so does `-45061` from the server.
//! Files from before identities were saved (`state.plist`) are discarded at the next start.
//!
//! Android-based anisette is not used at all: Apple has refused it since 2026-10-12.

use crate::config::{AnisetteConfig, Paths};
use crate::keystore::Protect;
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use plume_core::auth::anisette_data::{set_anisette_source, set_header_overrides, AnisetteSource, HeaderOverrides, USER_AGENT_KEY};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub type LogFn = Arc<dyn Fn(String) + Send + Sync>;

/// The client info that signed in on 2026-12-25 with mac-ani.jkcoxson.com and a new registration
/// (the guide's tested row). `client_info` in sideload.json replaces it; `"server"` uses the
/// server's own, rewritten by [`sanitize_client_info`].
pub const DEFAULT_CLIENT_INFO: &str = "<MacBookPro13,3> <Mac OS X;26.6;25F84> <com.apple.AuthKit/1 (com.apple.akd/1.0)>";

/// The User-Agent when the server advertises none.
const FALLBACK_USER_AGENT: &str = "akd/1.0 CFNetwork/1408.0.4 Darwin/22.5.0";

const AKD_PROCESS: &str = "<com.apple.AuthKit/1 (com.apple.akd/1.0)>";
const LOOKUP_URL: &str = "https://gsa.apple.com/grandslam/GsService2/lookup";

pub struct ConfiguredSource {
    pub cfg: AnisetteConfig,
    pub paths: Paths,
    pub log: LogFn,
}

type Headers = HashMap<String, String>;

/// How many servers to rotate past before the walk starts. [`next_server`] moves it on when Apple
/// refuses the headers one server produced, so the next sign-in attempt starts somewhere else.
static FIRST_SERVER: AtomicUsize = AtomicUsize::new(0);

/// The server whose headers were handed out last, and where its registration lives: a resync or
/// a reset after a refused login applies to that one.
static LAST: Mutex<Option<(PathBuf, String)>> = Mutex::new(None);

/// Start the next walk one server further down the list.
pub fn next_server() {
    FIRST_SERVER.fetch_add(1, Ordering::Relaxed);
}

/// What the server, the client info and the User-Agent say this computer is. Saved with the
/// registration; any change registers a new device.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub server: String,
    pub client_info: String,
    pub user_agent: String,
}

/// `GET /v3/client_info`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct ServedInfo {
    #[serde(default)]
    pub client_info: String,
    #[serde(default)]
    pub user_agent: String,
}

/// GSA's edge answers 503 to a client info with `<macOS;...>` in it (mac-ani.jkcoxson.com has sent
/// that since mid-December) and to one naming `com.apple.dt.Xcode`; `<Mac OS X;...>` with the akd
/// process passes.
pub fn sanitize_client_info(info: &str) -> String {
    use std::sync::OnceLock;
    static XCODE: OnceLock<regex::Regex> = OnceLock::new();
    let re = XCODE.get_or_init(|| regex::Regex::new(r"<[^<>]*com\.apple\.dt\.Xcode[^<>]*>").expect("xcode pattern"));
    let s = info.trim().replace("<macOS;", "<Mac OS X;");
    re.replace_all(&s, AKD_PROCESS).into_owned()
}

/// The identity used with `server`: the configured client info (the tested default when none is
/// set, the server's own for `"server"`) and the configured User-Agent, else the server's.
pub fn choose_identity(server: &str, cfg: &AnisetteConfig, served: &ServedInfo) -> Identity {
    let client_info = match cfg.client_info.as_deref().map(str::trim) {
        None | Some("") => DEFAULT_CLIENT_INFO.to_string(),
        Some(s) if s.eq_ignore_ascii_case("server") && !served.client_info.trim().is_empty() => sanitize_client_info(&served.client_info),
        Some(s) if s.eq_ignore_ascii_case("server") => DEFAULT_CLIENT_INFO.to_string(),
        Some(s) => sanitize_client_info(s),
    };
    let user_agent = match cfg.user_agent.as_deref().map(str::trim) {
        Some(ua) if !ua.is_empty() => ua.to_string(),
        _ if !served.user_agent.trim().is_empty() => served.user_agent.trim().to_string(),
        _ => FALLBACK_USER_AGENT.to_string(),
    };
    Identity { server: server.trim_end_matches('/').to_string(), client_info, user_agent }
}

/// `X-Mme-Device-Id`: the identifier as a lowercase UUID (the isideload row of the guide: device
/// id and local user id both from the same 16 raw bytes, both lowercase).
pub fn device_id(identifier: &[u8; 16]) -> String {
    let h: String = identifier.iter().map(|b| format!("{b:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

/// `X-Apple-I-MD-LU`: lowercase hex of SHA-256 of the 16 raw bytes.
pub fn md_lu(identifier: &[u8; 16]) -> String {
    Sha256::digest(identifier).iter().map(|b| format!("{b:02x}")).collect()
}

/// A provisioned device of one server, with the identity it was provisioned with.
#[derive(Clone, Serialize, Deserialize)]
pub struct Registration {
    pub identity: Identity,
    /// base64 of the 16-byte identifier
    identifier: String,
    /// base64 of `adi_pb`
    adi_pb: String,
}

impl std::fmt::Debug for Registration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Registration").field("identity", &self.identity).finish_non_exhaustive()
    }
}

fn b64() -> base64::engine::GeneralPurpose {
    base64::engine::general_purpose::STANDARD
}

impl Registration {
    fn identifier(&self) -> [u8; 16] {
        let v = b64().decode(self.identifier.trim()).unwrap_or_default();
        v.try_into().unwrap_or([0; 16])
    }
}

/// Why a saved registration cannot be used with `now`; None: keep it.
pub fn stale_reason(saved: Option<&Identity>, now: &Identity) -> Option<&'static str> {
    match saved {
        None => Some("no registration yet"),
        Some(s) if s.server != now.server => Some("the anisette server changed"),
        Some(s) if s.client_info != now.client_info => Some("the client info changed"),
        Some(s) if s.user_agent != now.user_agent => Some("the User-Agent changed"),
        Some(_) => None,
    }
}

/// The registration file of one server's folder.
struct RegFile {
    dir: PathBuf,
    crypto: Box<dyn Protect>,
}

fn crypto() -> Box<dyn Protect> {
    #[cfg(windows)]
    return Box::new(crate::keystore::Dpapi::ANISETTE);
    #[cfg(not(windows))]
    return Box::new(Plain);
}

#[cfg(not(windows))]
struct Plain;
#[cfg(not(windows))]
impl Protect for Plain {
    fn protect(&self, d: &[u8]) -> Result<Vec<u8>, String> {
        Ok(d.to_vec())
    }
    fn unprotect(&self, d: &[u8]) -> Result<Vec<u8>, String> {
        Ok(d.to_vec())
    }
}

const REG_FILE: &str = "registration.dpapi";
const LEGACY_FILE: &str = "state.plist";

impl RegFile {
    fn new(dir: PathBuf) -> RegFile {
        RegFile { dir, crypto: crypto() }
    }

    fn load(&self) -> Option<Registration> {
        let blob = std::fs::read(self.dir.join(REG_FILE)).ok()?;
        let clear = self.crypto.unprotect(&blob).ok()?;
        serde_json::from_slice(&clear).ok()
    }

    fn save(&self, r: &Registration) -> Result<(), String> {
        std::fs::create_dir_all(&self.dir).map_err(|e| format!("cannot create {}: {e}", self.dir.display()))?;
        let clear = serde_json::to_vec(r).map_err(|e| e.to_string())?;
        let blob = self.crypto.protect(&clear)?;
        let _ = std::fs::remove_file(self.dir.join(LEGACY_FILE));
        std::fs::write(self.dir.join(REG_FILE), blob).map_err(|e| format!("cannot save the anisette registration: {e}"))
    }

    fn delete(&self) -> bool {
        let a = std::fs::remove_file(self.dir.join(REG_FILE)).is_ok();
        let b = std::fs::remove_file(self.dir.join(LEGACY_FILE)).is_ok();
        a || b
    }
}

/// The server folders under `anisette\` (not `local`, which held Android libraries).
fn server_dirs(paths: &Paths) -> Vec<PathBuf> {
    let root = paths.data.join("anisette");
    let Ok(rd) = std::fs::read_dir(&root) else { return vec![] };
    rd.flatten().map(|e| e.path()).filter(|p| p.is_dir() && p.file_name().is_some_and(|n| n != "local")).collect()
}

/// One-time migration: registrations saved before identities were stored (`state.plist`, made
/// by omnisette with the server's raw client info) cannot be checked against the identity in use,
/// so they go. Returns how many were removed.
pub fn discard_legacy(paths: &Paths) -> usize {
    server_dirs(paths).into_iter().filter(|d| std::fs::remove_file(d.join(LEGACY_FILE)).is_ok()).count()
}

/// Deletes every server's registration ("Reset sign-in data"). Returns how many were removed.
pub fn reset_all(paths: &Paths) -> usize {
    server_dirs(paths).into_iter().filter(|d| RegFile::new(d.clone()).delete()).count()
}

/// Deletes the registration of the server used last, after Apple refused a login with it
/// (`-29004`, `-22410`, `-45061`). True when there was one.
pub fn reset_last() -> bool {
    let last = LAST.lock().unwrap_or_else(|e| e.into_inner()).clone();
    last.is_some_and(|(dir, _)| RegFile::new(dir).delete())
}

/// The server used last, for the log.
pub fn last_server() -> Option<String> {
    LAST.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|(_, s)| s.clone())
}

/// The machine data `/v3/get_headers` returns.
#[derive(Clone, PartialEq, Eq)]
pub struct MdHeaders {
    pub md: String,
    pub md_m: String,
    pub rinfo: String,
}

impl std::fmt::Debug for MdHeaders {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MdHeaders([redacted])")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HeadersError {
    /// `-45061`: the server does not know this `adi_pb`; register again.
    NotProvisioned(String),
    Other(String),
}

/// Reads `/v3/get_headers`: `result` first, so a server error shows its own message instead of a
/// missing header.
pub fn parse_get_headers(v: &serde_json::Value) -> Result<MdHeaders, HeadersError> {
    let field = |k: &str| v.get(k).and_then(|x| x.as_str()).map(str::to_string);
    let message = field("message").unwrap_or_default();
    match v.get("result").and_then(|r| r.as_str()) {
        Some("Headers") => {
            let need = |k: &str| field(k).filter(|s| !s.is_empty()).ok_or_else(|| HeadersError::Other(format!("the anisette server sent no {k}")));
            Ok(MdHeaders { md: need("X-Apple-I-MD")?, md_m: need("X-Apple-I-MD-M")?, rinfo: field("X-Apple-I-MD-RINFO").unwrap_or_else(|| "17106176".into()) })
        }
        Some("GetHeadersError") if message.contains("-45061") => Err(HeadersError::NotProvisioned(message)),
        Some(r) => Err(HeadersError::Other(if message.is_empty() { format!("the anisette server answered {r}") } else { format!("{r}: {message}") })),
        None => Err(HeadersError::Other("the anisette server's answer has no result".into())),
    }
}

/// `X-Apple-I-Client-Time`: UTC, whole seconds, with `Z`.
fn client_time() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// Every anisette and identity header of one request, from the identity and the registration
/// only. `User-Agent` rides along for plume_core, which sends it as the request's User-Agent.
pub fn build_headers(identity: &Identity, identifier: &[u8; 16], md: &MdHeaders) -> Headers {
    HashMap::from([
        ("X-Apple-I-Client-Time".to_string(), client_time()),
        ("X-Apple-I-SRL-NO".to_string(), "0".to_string()),
        ("X-Apple-I-TimeZone".to_string(), "UTC".to_string()),
        ("X-Apple-Locale".to_string(), "en_US".to_string()),
        ("X-Apple-I-MD-RINFO".to_string(), md.rinfo.clone()),
        ("X-Apple-I-MD-LU".to_string(), md_lu(identifier)),
        ("X-Mme-Device-Id".to_string(), device_id(identifier)),
        ("X-Apple-I-MD".to_string(), md.md.clone()),
        ("X-Apple-I-MD-M".to_string(), md.md_m.clone()),
        ("X-Mme-Client-Info".to_string(), identity.client_info.clone()),
        (USER_AGENT_KEY.to_string(), identity.user_agent.clone()),
    ])
}

/// The client for the anisette server, whose certificate is a public one. A short connect timeout
/// so a dead server fails fast.
fn server_client(timeout_secs: u64) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(timeout_secs.max(5)))
        .build()
        .map_err(|e| e.to_string())
}

pub async fn served_info(http: &reqwest::Client, server: &str) -> Result<ServedInfo, String> {
    let r = http.get(format!("{server}/v3/client_info")).send().await.map_err(|e| format!("client_info: {e}"))?;
    let status = r.status();
    if !status.is_success() {
        return Err(format!("client_info: HTTP {}", status.as_u16()));
    }
    r.json::<ServedInfo>().await.map_err(|e| format!("client_info: {e}"))
}

pub async fn get_headers(http: &reqwest::Client, server: &str, reg: &Registration, sim: Option<&str>) -> Result<MdHeaders, HeadersError> {
    let id = reg.identifier();
    let mut body = serde_json::json!({ "identifier": reg.identifier, "adi_pb": reg.adi_pb });
    if let Some(sim) = sim {
        body["sim"] = sim.into();
        body["device_id"] = device_id(&id).into();
        body["md_lu"] = md_lu(&id).into();
    }
    let r = http.post(format!("{server}/v3/get_headers")).json(&body).send().await.map_err(|e| HeadersError::Other(format!("get_headers: {e}")))?;
    let status = r.status().as_u16();
    let text = r.text().await.map_err(|e| HeadersError::Other(format!("get_headers: {e}")))?;
    match serde_json::from_str::<serde_json::Value>(&text) {
        Ok(v) => parse_get_headers(&v),
        Err(_) => Err(HeadersError::Other(format!("get_headers: HTTP {status}, not JSON"))),
    }
}

/// Headers of the provisioning requests to Apple: the identity, nothing else.
fn apple_request(b: reqwest::RequestBuilder, identity: &Identity, identifier: &[u8; 16]) -> reqwest::RequestBuilder {
    b.header("X-Mme-Client-Info", &identity.client_info)
        .header("User-Agent", &identity.user_agent)
        .header("Content-Type", "text/x-xml-plist")
        .header("Accept", "*/*")
        .header("X-Apple-I-MD-LU", md_lu(identifier))
        .header("X-Mme-Device-Id", device_id(identifier))
        .header("X-Apple-I-Client-Time", client_time())
        .header("X-Apple-I-TimeZone", "UTC")
        .header("X-Apple-Locale", "en_US")
}

/// The `Response` dictionary of a provisioning answer, after its `Status` is checked.
fn apple_response(step: &str, status: u16, text: &str) -> Result<plist::Dictionary, String> {
    let v: plist::Value = plist::from_bytes(text.as_bytes()).map_err(|_| format!("{step}: HTTP {status}, not a plist"))?;
    let resp = v.as_dictionary().and_then(|d| d.get("Response")).and_then(|r| r.as_dictionary()).cloned().ok_or_else(|| format!("{step}: HTTP {status}, no Response"))?;
    plume_core::auth::account::check_error(&resp).map_err(|e| format!("{step}: {e}"))?;
    Ok(resp)
}

async fn apple_post(apple: &reqwest::Client, step: &str, url: &str, identity: &Identity, identifier: &[u8; 16], request: plist::Dictionary) -> Result<plist::Dictionary, String> {
    let mut body = plist::Dictionary::new();
    body.insert("Header".into(), plist::Value::Dictionary(plist::Dictionary::new()));
    body.insert("Request".into(), plist::Value::Dictionary(request));
    let mut buf = Vec::new();
    plist::to_writer_xml(&mut buf, &plist::Value::Dictionary(body)).map_err(|e| e.to_string())?;
    let r = apple_request(apple.post(url), identity, identifier).body(buf).send().await.map_err(|e| format!("{step}: {e}"))?;
    let status = r.status().as_u16();
    let text = r.text().await.map_err(|e| format!("{step}: {e}"))?;
    apple_response(step, status, &text)
}

/// Registers a new device with the server: the anisette v3 provisioning session, with Apple's
/// lookup, `midStartProvisioning` and `midFinishProvisioning` sent with `identity`.
pub async fn provision(server: &str, identity: &Identity) -> Result<Registration, String> {
    let identifier: [u8; 16] = rand::random();
    let apple = plume_core::client().map_err(|e| e.to_string())?;

    let r = apple_request(apple.get(LOOKUP_URL), identity, &identifier).send().await.map_err(|e| format!("lookup: {e}"))?;
    let status = r.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(format!("lookup: HTTP {status}"));
    }
    let text = r.text().await.map_err(|e| format!("lookup: {e}"))?;
    let urls = plist::from_bytes::<plist::Value>(text.as_bytes()).ok().and_then(|v| v.as_dictionary()?.get("urls")?.as_dictionary().cloned()).ok_or("lookup: no urls")?;
    let url = |k: &str| urls.get(k).and_then(|v| v.as_string()).map(str::to_string).ok_or(format!("lookup: no {k}"));
    let (start_url, end_url) = (url("midStartProvisioning")?, url("midFinishProvisioning")?);

    let ws_url = match server.strip_prefix("https://") {
        Some(rest) => format!("wss://{rest}/v3/provisioning_session"),
        None => format!("ws://{}/v3/provisioning_session", server.trim_start_matches("http://")),
    };
    // the graph has both rustls providers, so tungstenite cannot pick one itself (linkprobe
    // installs the same one; a second install is a no-op)
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (mut ws, _) = tokio_tungstenite::connect_async(ws_url.as_str()).await.map_err(|e| format!("provisioning session: {e}"))?;
    use tokio_tungstenite::tungstenite::Message;
    let send = |v: serde_json::Value| Message::Text(v.to_string().into());
    while let Some(msg) = ws.next().await {
        let msg = msg.map_err(|e| format!("provisioning session: {e}"))?;
        let text = match msg {
            Message::Text(t) => t.to_string(),
            Message::Close(_) => break,
            _ => continue,
        };
        let v: serde_json::Value = serde_json::from_str(&text).map_err(|_| "provisioning session: not JSON".to_string())?;
        match v.get("result").and_then(|r| r.as_str()).unwrap_or("") {
            "GiveIdentifier" => ws.send(send(serde_json::json!({ "identifier": b64().encode(identifier) }))).await.map_err(|e| e.to_string())?,
            "GiveStartProvisioningData" => {
                let resp = apple_post(&apple, "midStartProvisioning", &start_url, identity, &identifier, plist::Dictionary::new()).await?;
                let spim = resp.get("spim").and_then(|v| v.as_string()).ok_or("midStartProvisioning: no spim")?;
                ws.send(send(serde_json::json!({ "spim": spim }))).await.map_err(|e| e.to_string())?;
            }
            "GiveEndProvisioningData" => {
                let cpim = v.get("cpim").and_then(|c| c.as_str()).ok_or("provisioning session: no cpim")?;
                let mut req = plist::Dictionary::new();
                req.insert("cpim".into(), plist::Value::String(cpim.into()));
                let resp = apple_post(&apple, "midFinishProvisioning", &end_url, identity, &identifier, req).await?;
                let get = |k: &str| resp.get(k).and_then(|v| v.as_string()).map(str::to_string).ok_or(format!("midFinishProvisioning: no {k}"));
                ws.send(send(serde_json::json!({ "ptm": get("ptm")?, "tk": get("tk")? }))).await.map_err(|e| e.to_string())?;
            }
            "ProvisioningSuccess" => {
                let adi_pb = v.get("adi_pb").and_then(|a| a.as_str()).ok_or("provisioning session: no adi_pb")?;
                let _ = ws.close(None).await;
                return Ok(Registration { identity: identity.clone(), identifier: b64().encode(identifier), adi_pb: adi_pb.trim().to_string() });
            }
            other => {
                let m = v.get("message").and_then(|m| m.as_str()).unwrap_or("");
                return Err(format!("provisioning session: {other} {m}").trim().to_string());
            }
        }
    }
    Err("provisioning session: the server closed it before ProvisioningSuccess".into())
}

/// One try: a task of its own so a panic inside a library is only that server's failure.
async fn guarded<F>(secs: u64, fut: F) -> Result<Headers, String>
where
    F: Future<Output = Result<Headers, String>> + Send + 'static,
{
    match tokio::time::timeout(Duration::from_secs(secs), tokio::spawn(fut)).await {
        Err(_) => Err(format!("no answer within {secs} s")),
        Ok(Err(e)) if e.is_panic() => Err("the anisette code panicked on the reply".into()),
        Ok(Err(e)) => Err(e.to_string()),
        Ok(Ok(r)) => r,
    }
}

/// The headers of one server: its registration for the identity in use (made when missing or
/// stale), then `/v3/get_headers`; `-45061` registers again once.
async fn from_server(cfg: AnisetteConfig, dir: PathBuf, server: String, sim: Option<String>, log: LogFn) -> Result<Headers, String> {
    let http = server_client(cfg.timeout_secs)?;
    let served = served_info(&http, &server).await?;
    let identity = choose_identity(&server, &cfg, &served);
    let file = RegFile::new(dir.clone());
    let saved = file.load();
    let mut reg = match (stale_reason(saved.as_ref().map(|r| &r.identity), &identity), saved) {
        (None, Some(r)) => r,
        (why, _) => {
            log(format!("anisette: registering a new device with {server} ({}); identity {}", why.unwrap_or("no registration yet"), identity.client_info));
            let r = provision(&server, &identity).await?;
            file.save(&r)?;
            r
        }
    };
    let md = match get_headers(&http, &server, &reg, sim.as_deref()).await {
        Ok(m) => m,
        Err(HeadersError::NotProvisioned(m)) => {
            log(format!("anisette: {server} does not know this device ({m}); registering again"));
            reg = provision(&server, &identity).await?;
            file.save(&reg)?;
            get_headers(&http, &server, &reg, sim.as_deref()).await.map_err(|e| match e {
                HeadersError::NotProvisioned(m) | HeadersError::Other(m) => m,
            })?
        }
        Err(HeadersError::Other(m)) => return Err(m),
    };
    *LAST.lock().unwrap_or_else(|e| e.into_inner()) = Some((dir, server));
    Ok(build_headers(&identity, &reg.identifier(), &md))
}

impl ConfiguredSource {
    pub async fn headers(&self) -> Result<Headers, String> {
        if self.cfg.local {
            (self.log)("anisette: local (Android) anisette is no longer used; Apple refuses it".into());
        }
        let mut failures = Vec::new();
        let n = self.cfg.servers.len().max(1);
        let first = FIRST_SERVER.load(Ordering::Relaxed) % n;
        for url in self.cfg.servers.iter().cycle().skip(first).take(self.cfg.servers.len()) {
            let fut = from_server(self.cfg.clone(), self.paths.anisette_state(url), url.clone(), None, self.log.clone());
            match guarded(self.cfg.timeout_secs, fut).await {
                Ok(h) => {
                    (self.log)(format!("anisette: {url}"));
                    return Ok(h);
                }
                Err(e) => {
                    (self.log)(format!("anisette: {url} failed: {e}"));
                    failures.push(format!("{url}: {e}"));
                }
            }
        }
        Err(format!("all {} anisette sources failed ({})", failures.len(), failures.join("; ")))
    }

    /// New headers from the server used last, after GrandSlam asked for a resync.
    pub async fn resync(&self, sim: String) -> Result<Headers, String> {
        let last = LAST.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let Some((dir, server)) = last else { return Err("no anisette server to resync".into()) };
        (self.log)(format!("anisette: GrandSlam asked for a resync; asking {server}"));
        guarded(self.cfg.timeout_secs, from_server(self.cfg.clone(), dir, server, Some(sim), self.log.clone())).await
    }
}

impl AnisetteSource for ConfiguredSource {
    fn fetch(&self) -> Pin<Box<dyn Future<Output = Result<Headers, String>> + Send>> {
        let me = ConfiguredSource { cfg: self.cfg.clone(), paths: self.paths.clone(), log: self.log.clone() };
        Box::pin(async move { me.headers().await })
    }

    fn resync(&self, sim: String) -> Pin<Box<dyn Future<Output = Result<Headers, String>> + Send>> {
        let me = ConfiguredSource { cfg: self.cfg.clone(), paths: self.paths.clone(), log: self.log.clone() };
        Box::pin(async move { me.resync(sim).await })
    }
}

/// Makes plume_core use the configured servers for everything that follows. The client info is
/// not an override any more: the source returns the identity it provisioned with, and plume_core
/// sends that as is.
pub fn install(cfg: &AnisetteConfig, paths: &Paths, log: LogFn) {
    let n = discard_legacy(paths);
    if n > 0 {
        log(format!("anisette: discarded {n} registration(s) saved without their identity; a new device is registered at the next sign-in"));
    }
    set_anisette_source(Some(Arc::new(ConfiguredSource { cfg: cfg.clone(), paths: paths.clone(), log })));
    set_header_overrides(Some(HeaderOverrides { client_info: None, xcode_version: cfg.xcode_version.clone() }));
}

/// True when `dir` holds a registration (reads nothing secret).
pub fn has_registration(dir: &Path) -> bool {
    dir.join(REG_FILE).exists()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn served(ci: &str, ua: &str) -> ServedInfo {
        ServedInfo { client_info: ci.into(), user_agent: ua.into() }
    }

    const JK: &str = "<Mac15,7> <macOS;27.0;26A5378j> <com.apple.AuthKit/1 (com.apple.akd/1.0)>";

    #[test]
    fn client_info_rewrite_fixes_the_spelling_and_the_xcode_process_only() {
        assert_eq!(sanitize_client_info(JK), "<Mac15,7> <Mac OS X;27.0;26A5378j> <com.apple.AuthKit/1 (com.apple.akd/1.0)>");
        assert_eq!(sanitize_client_info("<Mac15,7> <Mac OS X;26.6;25F84> <com.apple.dt.Xcode/3594.4.19>"), "<Mac15,7> <Mac OS X;26.6;25F84> <com.apple.AuthKit/1 (com.apple.akd/1.0)>");
        assert_eq!(sanitize_client_info(DEFAULT_CLIENT_INFO), DEFAULT_CLIENT_INFO);
        assert!(!DEFAULT_CLIENT_INFO.contains("macOS;") && !DEFAULT_CLIENT_INFO.contains("com.apple.dt.Xcode"));
    }

    #[test]
    fn identity_defaults_to_the_tested_client_info_with_the_servers_user_agent() {
        let cfg = AnisetteConfig::default();
        let id = choose_identity("https://mac-ani.jkcoxson.com/", &cfg, &served(JK, "akd/1.0 CFNetwork/1 Darwin/25.0.0"));
        assert_eq!(id.server, "https://mac-ani.jkcoxson.com");
        assert_eq!(id.client_info, DEFAULT_CLIENT_INFO);
        assert_eq!(id.user_agent, "akd/1.0 CFNetwork/1 Darwin/25.0.0");
        // "server" takes the server's, rewritten; overrides are rewritten too
        let cfg = AnisetteConfig { client_info: Some("server".into()), user_agent: Some("akd/1.0 X".into()), ..AnisetteConfig::default() };
        let id = choose_identity("https://s", &cfg, &served(JK, ""));
        assert_eq!(id.client_info, "<Mac15,7> <Mac OS X;27.0;26A5378j> <com.apple.AuthKit/1 (com.apple.akd/1.0)>");
        assert_eq!(id.user_agent, "akd/1.0 X");
        let cfg = AnisetteConfig { client_info: Some(JK.into()), ..AnisetteConfig::default() };
        assert!(!choose_identity("https://s", &cfg, &served("", "")).client_info.contains("macOS;"));
        assert_eq!(choose_identity("https://s", &AnisetteConfig::default(), &served("", "")).user_agent, FALLBACK_USER_AGENT);
    }

    #[test]
    fn every_header_comes_from_the_one_identity_and_identifier() {
        let id: [u8; 16] = [0xab, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0xff];
        let ident = Identity { server: "https://s".into(), client_info: DEFAULT_CLIENT_INFO.into(), user_agent: "akd/1.0 UA".into() };
        let md = MdHeaders { md: "otp".into(), md_m: "mid".into(), rinfo: "17106176".into() };
        let h = build_headers(&ident, &id, &md);
        assert_eq!(h["X-Mme-Device-Id"], "ab010203-0405-0607-0809-0a0b0c0d0eff");
        assert_eq!(h["X-Apple-I-MD-LU"], md_lu(&id));
        assert_eq!(h["X-Apple-I-MD-LU"].len(), 64);
        assert_eq!(h["X-Apple-I-MD-LU"], h["X-Apple-I-MD-LU"].to_lowercase());
        assert_eq!(h["X-Mme-Client-Info"], DEFAULT_CLIENT_INFO);
        assert_eq!(h[USER_AGENT_KEY], "akd/1.0 UA");
        assert!(h["X-Apple-I-Client-Time"].ends_with('Z'));
        // the provisioning requests carry the same device id, local user id, client info and UA
        let req = apple_request(reqwest::Client::new().get("https://example.invalid"), &ident, &id).build().unwrap();
        let hv = |k: &str| req.headers().get(k).unwrap().to_str().unwrap().to_string();
        assert_eq!(hv("X-Mme-Device-Id"), h["X-Mme-Device-Id"]);
        assert_eq!(hv("X-Apple-I-MD-LU"), h["X-Apple-I-MD-LU"]);
        assert_eq!(hv("X-Mme-Client-Info"), h["X-Mme-Client-Info"]);
        assert_eq!(hv("User-Agent"), h[USER_AGENT_KEY]);
    }

    #[test]
    fn plume_core_sends_the_sources_client_info_and_user_agent_as_they_are() {
        use plume_core::auth::anisette_data::AnisetteData;
        // with a source installed, plume_core must not rewrite the client info
        install(&AnisetteConfig { servers: vec!["http://127.0.0.1:1".into()], ..AnisetteConfig::default() }, &Paths::under(&std::env::temp_dir().join(format!("sideload-ani-pc-{}", std::process::id()))), Arc::new(|_| {}));
        let id = [7u8; 16];
        let ident = Identity { server: "https://s".into(), client_info: "<MacBookPro13,3> <Mac OS X;26.6;25F84> <com.apple.AuthKit/1 (com.apple.akd/1.0)>".into(), user_agent: "akd/1.0 UA".into() };
        let base = build_headers(&ident, &id, &MdHeaders { md: "o".into(), md_m: "m".into(), rinfo: "r".into() });
        let data = AnisetteData { base_headers: base, generated_at: std::time::SystemTime::now(), config: plume_core::AnisetteConfiguration::default() };
        assert_eq!(data.get_header("x-mme-client-info").unwrap(), ident.client_info);
        assert_eq!(data.user_agent(), "akd/1.0 UA");
        // the User-Agent is never a cpd field or an extra header
        assert!(!data.generate_headers(true, true, true).keys().any(|k| k.eq_ignore_ascii_case("user-agent")));
        assert!(!data.to_plist(true, false, false).keys().any(|k| k.eq_ignore_ascii_case("user-agent")));
        assert_eq!(data.generate_headers(false, true, true)["X-Mme-Device-Id"], device_id(&id));
    }

    #[test]
    fn a_registration_is_kept_only_for_the_same_server_client_info_and_user_agent() {
        let a = Identity { server: "https://s".into(), client_info: DEFAULT_CLIENT_INFO.into(), user_agent: "ua".into() };
        assert_eq!(stale_reason(Some(&a), &a), None);
        assert_eq!(stale_reason(None, &a), Some("no registration yet"));
        assert_eq!(stale_reason(Some(&Identity { server: "https://t".into(), ..a.clone() }), &a), Some("the anisette server changed"));
        assert_eq!(stale_reason(Some(&Identity { client_info: JK.into(), ..a.clone() }), &a), Some("the client info changed"));
        assert_eq!(stale_reason(Some(&Identity { user_agent: "other".into(), ..a.clone() }), &a), Some("the User-Agent changed"));
    }

    #[test]
    fn registrations_round_trip_encrypted_and_legacy_files_are_discarded() {
        let dir = std::env::temp_dir().join(format!("sideload-ani-reg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let paths = Paths::under(&dir);
        let d1 = paths.anisette_state("https://a");
        let d2 = paths.anisette_state("https://b");
        std::fs::create_dir_all(&d2).unwrap();
        std::fs::write(d2.join(LEGACY_FILE), "old").unwrap();
        std::fs::create_dir_all(paths.anisette_local()).unwrap();
        std::fs::write(paths.anisette_local().join("keep.txt"), "x").unwrap();
        let reg = Registration { identity: Identity { server: "https://a".into(), client_info: DEFAULT_CLIENT_INFO.into(), user_agent: "ua".into() }, identifier: b64().encode([9u8; 16]), adi_pb: b64().encode(b"secret-adi-pb") };
        RegFile::new(d1.clone()).save(&reg).unwrap();
        let blob = std::fs::read(d1.join(REG_FILE)).unwrap();
        assert!(!String::from_utf8_lossy(&blob).contains(&reg.adi_pb), "the file is encrypted");
        let back = RegFile::new(d1.clone()).load().unwrap();
        assert_eq!(back.identity, reg.identity);
        assert_eq!(back.identifier(), [9u8; 16]);
        assert!(!format!("{back:?}").contains(&reg.adi_pb));
        assert_eq!(discard_legacy(&paths), 1);
        assert_eq!(discard_legacy(&paths), 0);
        assert!(has_registration(&d1));
        assert_eq!(reset_all(&paths), 1);
        assert!(!has_registration(&d1));
        assert!(paths.anisette_local().join("keep.txt").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn get_headers_errors_are_read_before_the_headers() {
        let ok = serde_json::json!({"result": "Headers", "X-Apple-I-MD": "a", "X-Apple-I-MD-M": "b", "X-Apple-I-MD-RINFO": "17106176"});
        assert_eq!(parse_get_headers(&ok).unwrap(), MdHeaders { md: "a".into(), md_m: "b".into(), rinfo: "17106176".into() });
        let lost = serde_json::json!({"result": "GetHeadersError", "message": "ADI error -45061"});
        assert_eq!(parse_get_headers(&lost), Err(HeadersError::NotProvisioned("ADI error -45061".into())));
        let other = serde_json::json!({"result": "GetHeadersError", "message": "ADI error -45054"});
        assert_eq!(parse_get_headers(&other), Err(HeadersError::Other("GetHeadersError: ADI error -45054".into())));
        let missing = serde_json::json!({"result": "Headers", "X-Apple-I-MD": "a"});
        assert_eq!(parse_get_headers(&missing), Err(HeadersError::Other("the anisette server sent no X-Apple-I-MD-M".into())));
        assert!(matches!(parse_get_headers(&serde_json::json!({"x": 1})), Err(HeadersError::Other(_))));
    }

    #[tokio::test]
    async fn with_no_reachable_source_the_error_names_every_one() {
        let cfg = AnisetteConfig { servers: vec!["http://127.0.0.1:1".into(), "http://127.0.0.1:2".into()], timeout_secs: 5, ..AnisetteConfig::default() };
        let lines = Arc::new(std::sync::Mutex::new(Vec::new()));
        let l = lines.clone();
        let src = ConfiguredSource { cfg, paths: Paths::under(&std::env::temp_dir().join(format!("sideload-anisette-{}", std::process::id()))), log: Arc::new(move |s| l.lock().unwrap().push(s)) };
        let e = src.headers().await.unwrap_err();
        assert!(e.starts_with("all 2 anisette sources failed"), "{e}");
        assert!(e.contains("127.0.0.1:1") && e.contains("127.0.0.1:2"), "{e}");
        assert_eq!(lines.lock().unwrap().len(), 2);
        assert_eq!(crate::outcome::classify(&format!("Anisette source error: {e}")), crate::outcome::Outcome::AnisetteRejected);
    }
}
