//! The main window's place: saved on every move, resize and close, used when it is built next.
//! Size and position are the normal (restored) ones in logical pixels; maximized and full screen
//! are flags on top, so un-maximizing after a restart goes back to the size before.
//! `%LOCALAPPDATA%\Tetherly\window-main.json`.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq)]
pub struct Place {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    #[serde(default)]
    pub maximized: bool,
    #[serde(default)]
    pub fullscreen: bool,
}

/// Monitor work areas in logical pixels: (x, y, w, h).
pub type Area = (f64, f64, f64, f64);

fn path() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("Tetherly").join("window-main.json"))
}

pub fn load() -> Option<Place> {
    serde_json::from_slice(&std::fs::read(path()?).ok()?).ok()
}

fn store(p: &Place) {
    let Some(f) = path() else { return };
    if let Some(d) = f.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    if let Ok(b) = serde_json::to_vec(p) {
        let _ = std::fs::write(f, b);
    }
}

/// Usable when at least this much of the title bar area is on some monitor: a monitor unplugged
/// since must not leave the window off screen.
const VISIBLE: f64 = 120.0;

pub fn on_screen(p: &Place, areas: &[Area], min: (f64, f64)) -> bool {
    p.w >= min.0
        && p.h >= min.1
        && areas.iter().any(|&(x, y, w, h)| {
            let across = (p.x + p.w).min(x + w) - p.x.max(x);
            // the top 40 px, where the window is grabbed
            let down = (p.y + 40.0).min(y + h) - p.y.max(y);
            across >= VISIBLE && down >= 20.0
        })
}

/// What a shell reads off the main window for [`save`]. `rect`: outer position and inner size in
/// logical pixels, None when it could not be read.
#[derive(Clone, Copy, Debug, Default)]
pub struct Observed {
    pub minimized: bool,
    pub visible: bool,
    pub maximized: bool,
    pub fullscreen: bool,
    pub rect: Option<(f64, f64, f64, f64)>,
}

/// From the window events (main only). Minimized or hidden: nothing changes.
pub fn save(w: Observed) {
    if w.minimized || !w.visible {
        return;
    }
    let maximized = w.maximized;
    let fullscreen = w.fullscreen;
    let mut p = load().unwrap_or_default();
    p.maximized = maximized;
    p.fullscreen = fullscreen;
    if !maximized && !fullscreen {
        if let Some((x, y, width, height)) = w.rect {
            p.x = x;
            p.y = y;
            p.w = width;
            p.h = height;
        }
    }
    if load() != Some(p) {
        store(&p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: Area = (0.0, 0.0, 1920.0, 1040.0);

    fn at(x: f64, y: f64) -> Place {
        Place { x, y, w: 1000.0, h: 700.0, ..Default::default() }
    }

    #[test]
    fn a_window_on_a_monitor_is_kept_and_one_off_every_monitor_is_not() {
        assert!(on_screen(&at(100.0, 100.0), &[SCREEN], (520.0, 380.0)));
        // mostly off the right edge, title bar still reachable
        assert!(on_screen(&at(1700.0, 100.0), &[SCREEN], (520.0, 380.0)));
        // on a second monitor that is gone now
        assert!(!on_screen(&at(2500.0, 100.0), &[SCREEN], (520.0, 380.0)));
        // title bar above the top
        assert!(!on_screen(&at(100.0, -600.0), &[SCREEN], (520.0, 380.0)));
        // smaller than the window allows
        assert!(!on_screen(&Place { w: 200.0, ..at(100.0, 100.0) }, &[SCREEN], (520.0, 380.0)));
    }
}
