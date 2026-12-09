//! Reads the app's JSON lines from the phone's "status" service on the data link, only while Wi-Fi
//! is the link's active transport: on the cable the general info comes from lockdown (AMDS) and on
//! Bluetooth from the phone's own GATT services, never from the app. Opens the channel again when
//! it moves or ends, and reports the active transport for the source choice ([`follow`]).

use datalink::{ChannelStatus, Event as LinkEvent, Kind, Link, OpenError, Priority};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::sync::broadcast;
use tokio::sync::mpsc::UnboundedSender;

use crate::Event;
use crate::log::Logger;
use crate::status::{PhoneStatus, SERVICE, Via};

const MAX_LINE: usize = 1 << 20;

pub async fn run(tx: UnboundedSender<Event>, log: Logger) {
    let link = Link::global();
    let mut events = link.events();
    let mut wait = false;
    loop {
        // a failed open or a channel that ended without data waits for the link to change
        if wait && !next_link_event(&mut events).await {
            return;
        }
        if link.active().map(|t| t.kind) != Some(Kind::Wifi) {
            log.log("link: status app not used (Wi-Fi is not the active transport)");
            if tx.send(Event::App(None)).is_err() {
                return;
            }
            wait = true;
            continue;
        }
        let ch = match link.open_async(SERVICE, Priority::Interactive).await {
            Ok(ch) => ch,
            Err(e) => {
                log.log(format!("link: {}", open_error(&e)));
                if tx.send(Event::App(None)).is_err() {
                    return;
                }
                wait = true;
                continue;
            }
        };
        let via = Via::of(&ch.transport);
        if via != Via::Wifi {
            // the active transport changed between the check and the open
            drop(ch);
            if tx.send(Event::App(None)).is_err() {
                return;
            }
            wait = false;
            if !next_link_event(&mut events).await {
                return;
            }
            continue;
        }
        log.log(format!("link: connected ({})", ch.transport));
        let status = ch.status_watch();
        let got = match read_app(ch, via, &tx, &log).await {
            Ok(got) => got,
            Err(Closed) => return,
        };
        if tx.send(Event::App(None)).is_err() {
            return;
        }
        wait = !got && *status.borrow() != ChannelStatus::Moved;
    }
}

/// Sends the link's active transport now and on every change.
pub async fn follow(tx: UnboundedSender<Event>) {
    let link = Link::global();
    let mut events = link.events();
    let mut last = None;
    loop {
        let now = link.active().map(|t| Via::of(&t));
        if last != Some(now) {
            if tx.send(Event::Transport(now)).is_err() {
                return;
            }
            last = Some(now);
        }
        if !next_link_event(&mut events).await {
            return;
        }
    }
}

fn open_error(e: &OpenError) -> String {
    match e {
        OpenError::NoTransport => "the phone is not connected".into(),
        OpenError::Bandwidth => "status is not available on this connection".into(),
        OpenError::UnknownService(_) => "the phone app does not offer status".into(),
        other => other.to_string(),
    }
}

/// False once the link is gone.
async fn next_link_event(events: &mut broadcast::Receiver<LinkEvent>) -> bool {
    loop {
        match events.recv().await {
            Ok(LinkEvent::Active { .. } | LinkEvent::Up { .. } | LinkEvent::Down { .. } | LinkEvent::Availability { .. }) => return true,
            Ok(_) => {}
            Err(broadcast::error::RecvError::Lagged(_)) => return true,
            Err(broadcast::error::RecvError::Closed) => return false,
        }
    }
}

struct Closed;

fn send(tx: &UnboundedSender<Event>, e: Event) -> Result<(), Closed> {
    tx.send(e).map_err(|_| Closed)
}

/// Ok(true) when at least one line arrived before the channel ended.
async fn read_app(ch: datalink::Channel, via: Via, tx: &UnboundedSender<Event>, log: &Logger) -> Result<bool, Closed> {
    let mut reader = BufReader::new(ch);
    let mut buf = Vec::new();
    let mut got = false;
    loop {
        buf.clear();
        // the link's keepalive ends the channel when the phone goes quiet, so no timer here
        match (&mut reader).take(MAX_LINE as u64).read_until(b'\n', &mut buf).await {
            Err(e) => {
                log.log(format!("link: channel lost ({e})"));
                return Ok(got);
            }
            Ok(0) => {
                let why = match reader.get_ref().status() {
                    ChannelStatus::Moved => "moved to another transport",
                    _ => "closed",
                };
                log.log(format!("link: channel {why}"));
                return Ok(got);
            }
            Ok(_) => {
                got = true;
                let line = String::from_utf8_lossy(&buf);
                if let Ok(st) = PhoneStatus::parse(line.trim_end_matches(['\r', '\n']), via) {
                    send(tx, Event::App(Some(st)))?;
                }
            }
        }
    }
}
