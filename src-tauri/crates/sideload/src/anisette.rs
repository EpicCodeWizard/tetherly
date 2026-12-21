//! Anisette from the servers in `sideload.json`, in order.
//!
//! Impactor's own choice is fixed in code (Android libraries, then one built-in server). This
//! replaces it: [`install`] hands plume_core a source that walks `anisette.servers` and puts the
//! `client_info` and `xcode_version` overrides in place. Each server keeps its own provisioned
//! state (`%LOCALAPPDATA%\Tetherly\sideload\anisette\<tag>\state.plist`) because a device identity
//! made by one server means nothing to another.
//!
//! The local provider (Apple's Android libraries) is off by default. Nothing in this app downloads
//! those libraries and Apple rejected what they generate from 2026-10-12, so with `local: true`
//! it only works if you placed the libraries yourself.

use crate::config::{AnisetteConfig, Paths};
use omnisette::anisette_headers_provider::AnisetteHeadersProvider;
use omnisette::remote_anisette_v3::RemoteAnisetteProviderV3;
use plume_core::auth::anisette_data::{set_anisette_source, set_header_overrides, AnisetteSource, HeaderOverrides};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

pub type LogFn = Arc<dyn Fn(String) + Send + Sync>;

pub struct ConfiguredSource {
    pub cfg: AnisetteConfig,
    pub paths: Paths,
    pub log: LogFn,
}

type Headers = HashMap<String, String>;

/// How many servers to rotate past before the walk starts. [`next_server`] moves it on when Apple
/// refuses the headers one server produced, so the next sign-in attempt starts somewhere else.
static FIRST_SERVER: AtomicUsize = AtomicUsize::new(0);

/// Start the next walk one server further down the list.
pub fn next_server() {
    FIRST_SERVER.fetch_add(1, Ordering::Relaxed);
}

/// GSA's edge answers 503 to a client info with `<macOS;...>` in it, which is what
/// mac-ani.jkcoxson.com sends; `<Mac OS X;...>` passes (xtool #535 does the same rewrite).
pub fn sanitize_client_info(info: &str) -> String {
    info.replace("<macOS;", "<Mac OS X;")
}

fn sanitize(mut headers: Headers) -> Headers {
    for (k, v) in headers.iter_mut() {
        if k.eq_ignore_ascii_case("X-Mme-Client-Info") {
            *v = sanitize_client_info(v);
        }
    }
    headers
}

/// One try: a task of its own so a panic inside the library is only that server's failure.
async fn guarded<F>(secs: u64, fut: F) -> Result<Headers, String>
where
    F: Future<Output = Result<Headers, String>> + Send + 'static,
{
    match tokio::time::timeout(Duration::from_secs(secs), tokio::spawn(fut)).await {
        Err(_) => Err(format!("no answer within {secs} s")),
        Ok(Err(e)) if e.is_panic() => Err("the anisette library panicked on the reply".into()),
        Ok(Err(e)) => Err(e.to_string()),
        Ok(Ok(r)) => r,
    }
}

impl ConfiguredSource {
    pub async fn headers(&self) -> Result<Headers, String> {
        let mut failures = Vec::new();
        if self.cfg.local {
            let dir = self.paths.anisette_local();
            let r = guarded(self.cfg.timeout_secs, async move {
                let conf = omnisette::AnisetteConfiguration::new().set_configuration_path(dir);
                let mut p = omnisette::AnisetteHeaders::get_ssc_anisette_headers_provider(conf).map_err(|e| e.to_string())?;
                p.provider.get_authentication_headers().await.map_err(|e| e.to_string())
            })
            .await;
            match r {
                Ok(h) => {
                    (self.log)("anisette: local provider".into());
                    return Ok(h);
                }
                Err(e) => failures.push(format!("local: {e}")),
            }
        }
        let n = self.cfg.servers.len().max(1);
        let first = FIRST_SERVER.load(Ordering::Relaxed) % n;
        for url in self.cfg.servers.iter().cycle().skip(first).take(self.cfg.servers.len()) {
            let state = self.paths.anisette_state(url);
            let u = url.clone();
            let r = guarded(self.cfg.timeout_secs, async move {
                let mut p = RemoteAnisetteProviderV3::new(u, state, "0".to_string());
                p.get_authentication_headers().await.map_err(|e| e.to_string())
            })
            .await;
            match r {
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
}

impl AnisetteSource for ConfiguredSource {
    fn fetch(&self) -> Pin<Box<dyn Future<Output = Result<Headers, String>> + Send>> {
        let me = ConfiguredSource { cfg: self.cfg.clone(), paths: self.paths.clone(), log: self.log.clone() };
        Box::pin(async move { me.headers().await.map(sanitize) })
    }
}

/// Makes plume_core use the configured servers and overrides for everything that follows.
pub fn install(cfg: &AnisetteConfig, paths: &Paths, log: LogFn) {
    set_anisette_source(Some(Arc::new(ConfiguredSource { cfg: cfg.clone(), paths: paths.clone(), log })));
    set_header_overrides(Some(HeaderOverrides { client_info: cfg.client_info.as_deref().map(sanitize_client_info), xcode_version: cfg.xcode_version.clone() }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_client_info_is_rewritten_and_others_are_left_alone() {
        let jk = "<Mac15,7> <macOS;27.0;26A5378j> <com.apple.AuthKit/1 (com.apple.akd/1.0)>";
        let h = sanitize(HashMap::from([("X-Mme-Client-Info".to_string(), jk.to_string()), ("X-Apple-I-MD".to_string(), "<macOS;".to_string())]));
        assert_eq!(h["X-Mme-Client-Info"], "<Mac15,7> <Mac OS X;27.0;26A5378j> <com.apple.AuthKit/1 (com.apple.akd/1.0)>");
        assert_eq!(h["X-Apple-I-MD"], "<macOS;");
        let old = "<MacBookPro13,3> <Mac OS X;10.12.6;16G29> <com.apple.AuthKit/1 (com.apple.akd/1.0)>";
        assert_eq!(sanitize_client_info(old), old);
    }

    // GSA's edge answers 403 when X-MMe-Client-Info arrives lowercased
    #[test]
    fn client_info_header_keeps_its_case() {
        use plume_core::auth::anisette_data::AnisetteData;
        let info = "<MacBookPro13,3> <Mac OS X;10.12.6;16G29> <com.apple.AuthKit/1 (com.apple.akd/1.0)>";
        let data = AnisetteData {
            base_headers: HashMap::from([("X-Mme-Client-Info".to_string(), info.to_string()), ("X-Apple-Locale".to_string(), "en_US".to_string())]),
            generated_at: std::time::SystemTime::now(),
            config: plume_core::AnisetteConfiguration::default(),
        };
        assert_eq!(data.get_header("x-mme-client-info").unwrap(), info);
        assert_eq!(data.get_header("x-apple-locale").unwrap(), "en_US");
    }

    #[tokio::test]
    async fn with_no_reachable_source_the_error_names_every_one() {
        let cfg = AnisetteConfig { servers: vec!["http://127.0.0.1:1".into(), "http://127.0.0.1:2".into()], local: false, timeout_secs: 5, ..AnisetteConfig::default() };
        let lines = Arc::new(std::sync::Mutex::new(Vec::new()));
        let l = lines.clone();
        let src = ConfiguredSource { cfg, paths: Paths::under(&std::env::temp_dir().join(format!("sideload-anisette-{}", std::process::id()))), log: Arc::new(move |s| l.lock().unwrap().push(s)) };
        let e = src.headers().await.unwrap_err();
        assert!(e.starts_with("all 2 anisette sources failed"), "{e}");
        assert!(e.contains("127.0.0.1:1") && e.contains("127.0.0.1:2"), "{e}");
        assert_eq!(lines.lock().unwrap().len(), 2);
        // and it classifies as the anisette outcome
        assert_eq!(crate::outcome::classify(&format!("Anisette source error: {e}")), crate::outcome::Outcome::AnisetteRejected);
    }
}
