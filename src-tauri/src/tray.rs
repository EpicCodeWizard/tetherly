//! The notification-area icon. Closing the main window leaves Tetherly running here; a left click
//! opens the window again, a right click shows Windows' own menu with Open window and Close (red,
//! see [`crate::traymenu_win`]).

use tauri::{
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle,
};

pub fn setup(app: &AppHandle) {
    let mut b = TrayIconBuilder::with_id("tetherly")
        .tooltip("Tetherly")
        .show_menu_on_left_click(false)
        .on_tray_icon_event(|tray, event| {
            let app = tray.app_handle();
            match event {
                TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } => {
                    crate::open_main(app);
                }
                TrayIconEvent::Click { button: MouseButton::Right, button_state: MouseButtonState::Up, position, .. } => {
                    menu(app, position.x.round() as i32, position.y.round() as i32);
                }
                _ => {}
            }
        });
    if let Some(icon) = app.default_window_icon() {
        b = b.icon(icon.clone());
    }
    if let Err(e) = b.build(app) {
        eprintln!("no tray icon: {e}");
    }
}

/// Runs on the main thread (tray events do), where the menu's own loop runs until a choice.
#[cfg(windows)]
fn menu(app: &AppHandle, x: i32, y: i32) {
    use crate::traymenu_win::{show, Pick};
    match show(x, y, i18n::t("tray.open"), i18n::t("tray.close")) {
        Some(Pick::Open) => crate::open_main(app),
        Some(Pick::Close) => crate::quit(app),
        None => {}
    }
}

#[cfg(not(windows))]
fn menu(_app: &AppHandle, _x: i32, _y: i32) {}
