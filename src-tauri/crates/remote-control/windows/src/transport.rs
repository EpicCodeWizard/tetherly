//! Picks the input path: wired native while the phone is on the cable and its developer HID
//! service opens, Bluetooth (the BLE HID peripheral) otherwise. Cable changes come from usbmux
//! Listen events; nothing polls. A phone that cannot do wired is not retried until it is
//! plugged in again.

use std::sync::Arc;
use std::time::Duration;

use tetherly_windows::Ctx;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};
use tokio_util::sync::CancellationToken;
use usb::plist::Layout;
use usb::usbmux::aio::{ident, DeviceWatcher, UsbmuxClient};
use usb::usbmux::{Ident, KeyOrder};

use crate::api::Command;
use crate::config::{Config, Transport};
use crate::coordinator::{self, event, Real};
use crate::error::Result;
use crate::wired::run::End;
use crate::wired::{OpenError, Session};

const IDENT: Ident = ident("tetherly_remote_control", KeyOrder::TypeFirst, Layout::Compact);
/// Between Listen sessions when the Apple Mobile Device Service is down.
const LISTEN_RETRY: Duration = Duration::from_secs(2);

fn transport_event(ctx: &Ctx, transport: &str, reason: Option<&str>, probe: Option<&crate::wired::Probe>) {
    event(ctx, serde_json::json!({ "event": "transport", "transport": transport, "reason": reason, "wired": probe }));
}

pub(crate) async fn run(
    config: Config,
    headless: bool,
    exclusive_requested: bool,
    ctx: &Ctx,
    mut stop_rx: UnboundedReceiver<()>,
    mut cmd_rx: UnboundedReceiver<Command>,
) -> Result<()> {
    let mode = config.transport;
    let watcher = DeviceWatcher::new();
    let client = Arc::new(UsbmuxClient::new(None, IDENT, Duration::from_secs(3)));
    let ct = CancellationToken::new();
    let _cancel = ct.clone().drop_guard();
    tokio::spawn(watcher.clone().run(client.clone(), LISTEN_RETRY, ct));
    let mut changes = watcher.subscribe();
    // seed before the first Listen event lands
    let seeded = client.list_devices().await.map(|d| d.iter().any(|d| d.is_usb())).unwrap_or(false);
    let mut seen_change = false;
    let attached = |seen_change: bool, w: &DeviceWatcher| if seen_change { !w.attached().is_empty() } else { seeded };
    // the attach generation wired last failed in
    let mut blocked: Option<u64> = None;

    loop {
        let generation = *changes.borrow_and_update();
        seen_change |= generation > 0;
        let on_cable = attached(seen_change, &watcher);

        if on_cable && mode != Transport::Bluetooth && blocked != Some(generation) {
            ctx.out("Phone on the cable: opening wired control\u{2026}");
            let opened = tokio::select! {
                o = Session::open(None, config.wired_media_gate) => Some(o),
                Some(()) = stop_rx.recv() => None,
            };
            match opened {
                None => return Ok(()),
                Some(Ok(session)) => {
                    transport_event(ctx, "wired", None, Some(&session.probe));
                    let is_attached = || !watcher.attached().is_empty();
                    let end = crate::wired::run::run(
                        session,
                        &config,
                        exclusive_requested,
                        ctx,
                        &mut stop_rx,
                        &mut cmd_rx,
                        &mut changes,
                        &is_attached,
                    )
                    .await?;
                    match end {
                        End::Stopped => return Ok(()),
                        End::Detached => {
                            seen_change = true;
                            continue;
                        }
                        End::Lost(e) => {
                            ctx.err(&format!("Wired control ended: {e}"));
                            blocked = Some(*changes.borrow());
                        }
                    }
                }
                Some(Err(e)) => {
                    let probe = match &e {
                        OpenError::Unavailable(p) => Some(p.clone()),
                        OpenError::Failed(_) => None,
                    };
                    ctx.out(&format!("Wired control unavailable: {e}"));
                    transport_event(ctx, "bluetooth", Some(&e.to_string()), probe.as_ref());
                    blocked = Some(generation);
                }
            }
        }

        if mode == Transport::Wired {
            tokio::select! {
                Some(()) = stop_rx.recv() => return Ok(()),
                r = changes.changed() => if r.is_err() { return Ok(()) },
            }
            seen_change = true;
            continue;
        }

        // Bluetooth until stop, or until the phone arrives on the cable
        if mode == Transport::Auto {
            transport_event(ctx, "bluetooth", None, None);
        }
        let (child_stop, child_stop_rx) = unbounded_channel::<()>();
        let (child_cmd, child_cmd_rx) = unbounded_channel::<Command>();
        let ble = coordinator::run(&Real, config.clone(), headless, exclusive_requested, ctx, child_stop_rx, child_cmd_rx);
        tokio::pin!(ble);
        let (mut stopping, mut switching) = (false, false);
        let result = loop {
            tokio::select! {
                r = &mut ble => break r,
                Some(()) = stop_rx.recv(), if !stopping => {
                    stopping = true;
                    let _ = child_stop.send(());
                }
                Some(c) = cmd_rx.recv() => {
                    let _ = child_cmd.send(c);
                }
                r = changes.changed(), if !stopping && !switching && mode == Transport::Auto => {
                    seen_change = true;
                    if r.is_ok() && !watcher.attached().is_empty() {
                        switching = true;
                        let _ = child_stop.send(());
                    }
                }
            }
        };
        match result {
            _ if stopping => return Ok(()),
            Ok(()) if switching => continue,
            Ok(()) => return Ok(()),
            Err(e) if mode == Transport::Bluetooth => return Err(e),
            Err(e) => {
                // no usable Bluetooth: wait for the cable instead of ending the feature
                ctx.err(&format!("Bluetooth control unavailable: {e:#}"));
                if switching {
                    continue;
                }
                tokio::select! {
                    Some(()) = stop_rx.recv() => return Ok(()),
                    r = changes.changed() => if r.is_err() { return Err(e) },
                }
                seen_change = true;
            }
        }
    }
}
