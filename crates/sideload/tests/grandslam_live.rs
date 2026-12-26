//! Live checks against Apple and the default anisette server that need no Apple ID. Ignored by
//! default; run with `cargo test -p sideload --test grandslam_live -- --ignored --test-threads 1`.
//! They print only status codes, error codes, the server and the client info: never headers,
//! `adi_pb` or tokens. The registration goes to a temporary folder, never the real store.

use sideload::anisette::{self, ConfiguredSource, DEFAULT_CLIENT_INFO};
use sideload::config::{AnisetteConfig, Paths};
use std::sync::Arc;

fn temp_paths(name: &str) -> Paths {
    let dir = std::env::temp_dir().join(format!("sideload-live-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    Paths::under(&dir)
}

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
}

/// Apple's root is trusted for GrandSlam on Windows (no SEC_E_UNTRUSTED_ROOT).
#[test]
#[ignore]
fn certificate_check() {
    rt().block_on(async {
        let c = plume_core::client().unwrap();
        let r = c.get("https://gsa.apple.com/grandslam/GsService2/lookup").send().await;
        match r {
            Ok(r) => println!("certificate check: HTTP {}", r.status().as_u16()),
            Err(e) => panic!("certificate check failed: {e:?}"),
        }
    });
}

/// The default client info gets past GSA's filter: not 403 or 503. (curl's form request gets 401;
/// with the login's plist content type and a junk body the answer past the filter is 404.)
#[test]
#[ignore]
fn client_info_filter() {
    rt().block_on(async {
        let c = plume_core::client().unwrap();
        // the headers a login sends; with no User-Agent at all GSA answers 503
        let r = c
            .post("https://gsa.apple.com/grandslam/GsService2")
            .header("X-Mme-Client-Info", DEFAULT_CLIENT_INFO)
            .header("User-Agent", "akd/1.0 CFNetwork/1408.0.4 Darwin/22.5.0")
            .header("Content-Type", "text/x-xml-plist")
            .body("t")
            .send()
            .await
            .unwrap();
        let status = r.status().as_u16();
        println!("client info filter: HTTP {status} for {DEFAULT_CLIENT_INFO}");
        assert!(!matches!(status, 403 | 503), "the filter refused it");
    });
}

/// A new device registration with the default server into a temporary folder, then one first
/// login request with an address that cannot exist: a normal account error is expected, not
/// -29004.
#[test]
#[ignore]
fn fresh_registration_and_fake_address_login() {
    let paths = temp_paths("prov");
    let cfg = AnisetteConfig::default();
    let log: anisette::LogFn = Arc::new(|l: String| println!("  log: {l}"));
    rt().block_on(async {
        let src = ConfiguredSource { cfg: cfg.clone(), paths: paths.clone(), log: log.clone() };
        let h = src.headers().await.expect("registration and get_headers");
        println!("registration: ok with {} ({} headers), client info {}", cfg.servers[0], h.len(), h["X-Mme-Client-Info"]);
        assert!(anisette::has_registration(&paths.anisette_state(&cfg.servers[0])));

        anisette::install(&cfg, &paths, log.clone());
        let r = plume_core::auth::Account::login(
            || Ok(("test-noone@example.invalid".to_string(), "not-a-password".to_string())),
            |_| Err("no code for a fake address".to_string()),
            plume_core::AnisetteConfiguration::default(),
        )
        .await;
        match r {
            Ok(_) => panic!("a fake address signed in"),
            Err(plume_core::Error::AuthSrpWithMessage(code, m)) => {
                println!("first login request: GrandSlam error {code} ({m})");
                assert_ne!(code, -29004, "the identity or registration is refused");
            }
            Err(e) => panic!("first login request: {e}"),
        }
    });
    let _ = std::fs::remove_dir_all(paths.data.parent().unwrap());
}
