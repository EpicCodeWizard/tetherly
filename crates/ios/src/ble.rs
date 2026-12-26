//! The Bluetooth column of general info: the iPhone's own GATT services (battery, device
//! information, current time) through `bluetooth::native`, no Tetherly app involved. The watcher
//! is event driven; link events only prompt it to look for the phone again when none was found.

use tokio::sync::mpsc::UnboundedSender;

use crate::Event;
use crate::log::Logger;

/// Part of the paired phone's Bluetooth name, as the data link uses.
pub const PHONE_NAME_HINT: &str = "iphone";

#[cfg(windows)]
pub async fn run(tx: UnboundedSender<Event>, log: Logger) {
    use bluetooth::native::{Update, Watcher};
    use datalink::{Event as LinkEvent, Link};
    use tokio::sync::broadcast::error::RecvError;

    // the mock phone's runs (TETHERLY_NO_BLUETOOTH): no reads from a real phone paired with this PC
    if std::env::var_os("TETHERLY_NO_BLUETOOTH").is_some_and(|v| !v.is_empty() && v != "0") {
        let _ = tx.send(Event::Ble(None));
        return std::future::pending::<()>().await;
    }
    let (utx, mut urx) = tokio::sync::mpsc::unbounded_channel();
    // dropped with this task (Monitor shutdown aborts it), which stops the worker thread
    let watcher = Watcher::start(PHONE_NAME_HINT, move |u| {
        let _ = utx.send(u);
    });
    let mut events = Link::global().events();
    let mut link_open = true;
    loop {
        tokio::select! {
            u = urx.recv() => {
                let e = match u {
                    Some(Update::Status(s)) => {
                        log.log("bluetooth: phone services read");
                        Event::Ble(Some(s))
                    }
                    Some(Update::Down(why)) => {
                        log.log(format!("bluetooth: {why}"));
                        Event::Ble(None)
                    }
                    None => return,
                };
                if tx.send(e).is_err() {
                    return;
                }
            }
            e = events.recv(), if link_open => match e {
                Ok(LinkEvent::Active { .. } | LinkEvent::Up { .. } | LinkEvent::Availability { .. })
                | Err(RecvError::Lagged(_)) => watcher.rescan(),
                Ok(_) => {}
                Err(RecvError::Closed) => link_open = false,
            },
        }
    }
}

#[cfg(not(windows))]
pub async fn run(tx: UnboundedSender<Event>, _log: Logger) {
    let _ = tx.send(Event::Ble(None));
    std::future::pending::<()>().await
}
