//! The app's updater, compatible with earlier releases (their latest.json and .sig files): the
//! `update_check` and `update_install` behaviour, `update://progress` events (percent, or null while the size is
//! unknown; 100 means installing), and every feature stopped before the installer takes over.
//!
//! Main's status bar calls [`check`] once per window load and [`install`] from its Update button:
//! ```ignore
//! cx.spawn(async move |this, cx| { let u = crate::update::check().await; ... }).detach();
//! ```

use serde::Serialize;

use crate::core;
use crate::i18n;

#[path = "update_net.rs"]
mod net;

pub const CURRENT: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone, Debug, Serialize)]
pub struct UpdateInfo {
    pub current: String,
    pub available: Option<String>,
    pub notes: Option<String>,
}

/// Asks the release endpoint for a newer signed build. Downloads nothing.
pub async fn check() -> Result<UpdateInfo, String> {
    let r = core::call(|_| net::check(CURRENT)).await?.inspect_err(|e| {
        // quiet: the window shows nothing on a failed check
        eprintln!("update check: {e}");
    })?;
    Ok(UpdateInfo {
        current: CURRENT.to_string(),
        available: r.as_ref().map(|r| r.version.clone()),
        notes: r.and_then(|r| r.notes),
    })
}

/// Downloads and verifies the newest build, stops every feature and starts its installer, then
/// this process exits. Resolves only when there was nothing newer after all, or on a failure.
pub async fn install() -> Result<String, String> {
    core::call(|host| install_blocking(host)).await?
}

fn install_blocking(host: &tetherly_core::host::Host) -> Result<String, String> {
    let Some(r) = net::check(CURRENT)? else {
        return Ok(i18n::t("settings.update.upToDate").to_string());
    };
    let app = core::app();
    let bytes = net::download(&r, |pct| {
        let _ = app.emit("update://progress", pct);
    })
    .inspect_err(|e| eprintln!("update download: {e}"))?;
    net::verify(&bytes, &r.signature, &r.version).inspect_err(|e| eprintln!("update signature: {e}"))?;
    let path = net::save(&bytes, &r.version)?;
    let _ = app.emit("update://progress", Some(100u8));
    // features must be down before the installer swaps the exe and the DLLs they use
    tetherly_core::app::stop_for_exit(host);
    tetherly_core::app::mark_shutdown_done();
    if let Err(e) = net::launch(&path) {
        // everything is stopped by now; a restart here could lose the single-instance race
        eprintln!("update install: {e}");
        return Err(i18n::tf("settings.update.installFailed", &[("error", &e)]).to_string());
    }
    crate::tray::remove();
    // the installer waits for this exe to go before it replaces it
    std::process::exit(0);
}

