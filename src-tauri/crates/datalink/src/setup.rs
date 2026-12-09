//! The functions the onboarding UI calls. The order: connect wired or Bluetooth; the background
//! probe follows by itself (or on [`start_background_probe`]); switching is automatic from then on.

use crate::link::{Link, Status};

pub use crate::probe::{set_hooks, Hooks};

/// Brings the cable transport up (phone on USB, Tetherly open on it).
pub async fn connect_wired() -> Result<Status, String> {
    let l = Link::global();
    l.runtime()
        .spawn(async move {
            // a `--tool` child with the app running uses the app's link as it is
            if crate::share::decide(l, false).await.is_some() {
                return Ok(());
            }
            l.start();
            l.try_wired().await
        })
        .await
        .map_err(|e| e.to_string())??;
    Ok(l.status())
}

/// Brings the Bluetooth transport up (phone paired, Tetherly in the foreground).
pub async fn connect_bluetooth() -> Result<Status, String> {
    let l = Link::global();
    l.runtime()
        .spawn(async move {
            // a `--tool` child with the app running uses the app's link as it is
            if crate::share::decide(l, false).await.is_some() {
                return Ok(());
            }
            l.start();
            l.try_bluetooth().await
        })
        .await
        .map_err(|e| e.to_string())??;
    Ok(l.status())
}

/// Runs the background probe now (it also starts by itself when wired or Bluetooth comes up).
/// Progress arrives as `probe` events.
pub fn start_background_probe() -> Result<(), String> {
    let l = Link::global();
    if l.status().transports.is_empty() {
        return Err("connect by cable or Bluetooth first".into());
    }
    l.runtime().spawn(async move {
        let _ = crate::probe::run(l, false).await;
    });
    Ok(())
}
