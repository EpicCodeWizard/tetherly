//! tetherly-gpui: Tetherly's desktop UI in GPUI (gpui-fast) over tetherly-core.
//! See phase2/GPUI-DESIGN.md for the architecture and who owns which file.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
// the shared modules are an api for the window views; the placeholders use only part of it
#![allow(dead_code)]
// gpui-kit's element macros nest deeply inside #[test] expansion
#![recursion_limit = "256"]

extern crate gpui_kit as gpui;

mod app_install;
mod assets;
mod autostart;
mod core;
mod fonts;
mod i18n;
mod shell;
mod theme;
mod tray;
mod ui;
mod update;
mod views;
mod windows;

fn main() {
    // before any DLL loads: nothing from PATH or the current directory
    let _ = tetherly_windows::dll::harden_process();
    // DirectComposition stays on: the plain HWND swap chain presented about half the frames
    // while scrolling (phase2/GPUI-SPEED.md). TETHERLY_GPUI_DCOMP=0 turns it off for A/B;
    // read once by gpui-fast, set while this is the only thread
    if std::env::var("TETHERLY_GPUI_DCOMP").as_deref() == Ok("0") {
        unsafe { std::env::set_var("GPUI_DISABLE_DIRECT_COMPOSITION", "1") };
    }
    // an elevated setup step or a tool run: no window
    if let Some(code) = tetherly_core::tool_mode() {
        std::process::exit(code);
    }
    tetherly_core::boottrace::mark("main begins");
    // the main window paints at once with a loading state; the startup checks, the GPU warm start
    // and the admin prompt follow its first frame. TETHERLY_GPUI_EARLY=0: the window waits for
    // them (A/B)
    tetherly_core::app::configure(tetherly_core::app::StartupOpts {
        early_main: std::env::var("TETHERLY_GPUI_EARLY").as_deref() != Ok("0"),
    });
    let boot = tetherly_core::app::boot();
    tetherly_core::boottrace::mark("core booted");
    let (ui, rx) = shell::GpuiShell::new();
    let app = tetherly_core::App::new(ui);
    core::set_app(app.clone());
    views::register_all();
    tetherly_core::boottrace::mark("gpui app made");
    let application = gpui_kit::application();
    // the platform (OLE, DirectWrite); the graphics device comes at run, before the callback
    tetherly_core::boottrace::mark("gpui platform made");

    application.with_assets(assets::Assets).run(move |cx| {
        tetherly_core::boottrace::mark("gpui running");
        gpui_kit::init(cx);
        fonts::register(cx);
        theme::init(cx);
        core::store::init(cx);
        shell::drain(rx, cx);
        // before core starts: with --background the icon is the only way in
        tray::init(cx);
        // the host and every watcher; the main window comes through the shell's build
        let core_app = app.clone();
        cx.spawn(async move |cx| {
            shell::with_ui(cx, move || {
                let _host = tetherly_core::app::start(&core_app, boot);
            });
            cx.update(core::store::load);
        })
        .detach();
    });
    std::process::exit(0);
}
