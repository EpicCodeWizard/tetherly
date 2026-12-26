//! The functions the onboarding UI calls. The order: connect wired or Bluetooth; the Wi-Fi workflow
//! (the probe) follows by itself (or on [`start_background_probe`]); switching is automatic from
//! then on. Once anything is saved (a profile's wifi targets, a Bluetooth link that came up), the
//! app's [`auto_start`] at launch brings the link up without any of them.

use crate::link::{Link, Status, Workflow};

pub use crate::probe::{set_hold as hold_probe, set_hooks, Hooks};

/// The app's launch: the link starts and runs the search (wired if the phone is on USB, Bluetooth
/// if it is known, every saved wifi target); once something is up the Wi-Fi workflow probes over
/// it. Hints work from then on. Not for `--tool` children.
pub fn auto_start() {
    let l = Link::global();
    let _g = l.runtime().enter();
    l.start();
    l.kick(Workflow::Search, false);
}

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
            l.try_wired().await?;
            // onboarding: the probe follows the first link
            l.kick(Workflow::Wifi, false);
            Ok::<(), String>(())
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
            l.try_bluetooth().await?;
            l.kick(Workflow::Wifi, false);
            Ok::<(), String>(())
        })
        .await
        .map_err(|e| e.to_string())??;
    Ok(l.status())
}

/// The manual probe: the Wi-Fi workflow with every wifi method probed and every speed tested again
/// whatever is cached. Progress arrives as `workflow` and `probe` events and in the status.
pub fn start_background_probe() -> Result<(), String> {
    let l = Link::global();
    let _g = l.runtime().enter();
    l.start();
    crate::probe::run(l, true)
}
