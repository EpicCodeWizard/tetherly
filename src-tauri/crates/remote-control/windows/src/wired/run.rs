//! The wired forwarding loop: capture -> translator -> Indigo events, plus toggle and teardown.
//! Same hotkey, commands and `hid` events as the Bluetooth loop; every exit path lifts all keys,
//! buttons and the finger.

use std::time::Instant;

use tetherly_windows::Ctx;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::watch;

use super::input::{fold_moves, Action, Translator, Tuning};
use super::session::Session;
use crate::api::Command;
use crate::capture::{Capture, CaptureOpts, CaptureSignal};
use crate::config::{Config, Hotkey, Mode};
use crate::coordinator::{event, forwarding_event, remap_shift_as_fn};
use crate::error::Result;

pub enum End {
    /// `ctx.stop` fired.
    Stopped,
    /// The phone left the cable.
    Detached,
    /// The tunnel or HID service went away.
    Lost(String),
}

async fn send_all(session: &mut Session, actions: Vec<Action>) -> std::result::Result<(), String> {
    for a in fold_moves(actions) {
        session.send(&a).await?;
    }
    Ok(())
}

/// `attached` fires on every usbmux attach/detach; `is_attached` reads the current set.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run(
    mut session: Session,
    config: &Config,
    exclusive_requested: bool,
    ctx: &Ctx,
    stop_rx: &mut UnboundedReceiver<()>,
    cmd_rx: &mut UnboundedReceiver<Command>,
    attached: &mut watch::Receiver<u64>,
    is_attached: &dyn Fn() -> bool,
) -> Result<End> {
    let hotkey = Hotkey::parse(&config.hotkey)?;
    let (capture, mut capture_rx) = Capture::start(CaptureOpts {
        hotkey,
        exclusive: false,
        sidescroll_units: config.sidescroll_units,
        scroll_units: config.scroll_units,
        boost: config.tuning,
    })?;
    let tuning = Tuning { width_per_count: config.wired_pointer_speed.clamp(0.05, 20.0) as f64 / 1200.0, ..Tuning::default() };
    let mut tr = Translator::new(tuning, config.keyboard, config.mouse);

    let ios = session.probe.ios_version.clone();
    ctx.out(&format!(
        "[\u{2713}] Wired: the phone{} is controlled over the cable (Apple's developer HID service).",
        ios.as_deref().map(|v| format!(" (iOS {v})")).unwrap_or_default()
    ));
    if let Some(e) = &session.gate_error {
        ctx.err(&format!("Screen-sharing stream not started ({e}); the phone may ignore the input."));
    }
    event(
        ctx,
        serde_json::json!({
            "event": "connected",
            "transport": "wired",
            "target": session.probe.udid,
            "ios": ios,
            "gated": session.gated(),
        }),
    );

    let excl_for = |automatic: bool| config.mode == Mode::Exclusive && (!automatic || exclusive_requested);
    if config.auto_start {
        capture.set_exclusive(excl_for(true));
        capture.set_capture(true);
        forwarding_event(ctx, true);
    } else {
        ctx.out(&format!("Press {} to START/STOP forwarding your keyboard/mouse.", config.hotkey));
    }
    if !ctx.stop.is_stopped() {
        ctx.ready("");
    }

    let toggle = |tr: &mut Translator, on: bool| -> Vec<Action> {
        if on {
            capture.set_exclusive(excl_for(false));
            capture.set_capture(true);
            forwarding_event(ctx, true);
            Vec::new()
        } else {
            capture.set_capture(false);
            capture.set_exclusive(false);
            forwarding_event(ctx, false);
            tr.release_all()
        }
    };

    let end = loop {
        let deadline = tr.deadline();
        let lift = async move {
            match deadline {
                Some(d) => tokio::time::sleep_until(d.into()).await,
                None => std::future::pending().await,
            }
        };
        let actions = tokio::select! {
            biased;
            Some(()) = stop_rx.recv() => break End::Stopped,
            changed = attached.changed() => {
                if changed.is_err() || !is_attached() {
                    break End::Detached;
                }
                continue;
            }
            sig = capture_rx.recv() => {
                let mut out = Vec::new();
                let mut next = Some(sig);
                while let Some(sig) = next {
                    match sig {
                        CaptureSignal::Input(ev, _) => {
                            let ev = if config.shift_as_fn { remap_shift_as_fn(ev) } else { ev };
                            out.extend(tr.handle(ev, Instant::now()));
                        }
                        CaptureSignal::ToggleCapture => {
                            let on = !capture.is_capturing();
                            out.extend(toggle(&mut tr, on));
                        }
                    }
                    next = capture_rx.try_recv();
                }
                out
            }
            Some(cmd) = cmd_rx.recv() => {
                let on = capture.is_capturing();
                match cmd {
                    Command::StartForwarding if !on => toggle(&mut tr, true),
                    Command::StopForwarding if on => toggle(&mut tr, false),
                    Command::Toggle => toggle(&mut tr, !on),
                    _ => Vec::new(),
                }
            }
            _ = lift => tr.on_deadline(Instant::now()),
        };
        if let Err(e) = send_all(&mut session, actions).await {
            break End::Lost(e);
        }
    };

    let was_capturing = capture.is_capturing();
    capture.set_capture(false);
    capture.set_exclusive(false);
    if !matches!(end, End::Lost(_)) {
        let _ = send_all(&mut session, tr.release_all()).await;
    }
    capture.stop();
    if was_capturing {
        forwarding_event(ctx, false);
    }
    session.close().await;
    event(ctx, serde_json::json!({ "event": "disconnected", "transport": "wired" }));
    Ok(end)
}
