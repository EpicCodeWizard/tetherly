//! camera, Windows side: the iPhone's camera as two Windows webcams (DirectShow and Media
//! Foundation). NVDEC decode, the shared-memory publisher, the virtual cameras, install, the
//! data link channels and `api::run`.

#[macro_use]
extern crate camera_ios;

pub mod api;
pub mod app;
pub mod decoder;
pub mod env_check;
pub mod install;
pub mod link;
pub mod mf_gpu;
pub mod options;
pub mod pipeline;
pub mod publisher;
pub mod setup;
pub mod telemetry;
pub mod tuning;
pub mod vcam;

pub use camera_ios::{arena, assembler, clock_sync, frame_types, log, sideband, spsc};
pub use tetherly_windows::precise_sleep;
pub use h264_config::{headers as h264, nal_scan};
pub use usb::{lockdown, net_guard, plist};

/// The shared usbmux client with the camera's settings.
pub mod usbmux {
    pub use usb::usbmux::*;
    use usb::plist::Layout;

    /// AMDS on 127.0.0.1:27015 (`CAMERAFY_TEST_AMDS_PORT` for a loopback fake), requests named
    /// camerafy, no socket timeouts.
    pub const CLIENT: Client = Client {
        port: Port::Env("CAMERAFY_TEST_AMDS_PORT"),
        ident: Ident {
            prog_name: "camerafy",
            client_version: "camerafy-1.0",
            order: KeyOrder::TypeFirst,
            lib_version: Some(3),
            layout: Layout::Compact,
        },
        app: "camerafy",
        conn_refused_hint: "ConnRefused (nothing listening on that port on the phone: is the camerafy app running in the foreground?)",
        daemon: "AMDS",
        not_listening: |_| "Apple Mobile Device Service is not listening on 127.0.0.1:27015. Install the Apple Devices app from the Microsoft Store (or iTunes), connect the iPhone by cable and unlock it.".into(),
        io_timeout: None,
        max_frame: 16 << 20,
    };

    /// What the USB-only check allows: TCP to the AMDS loopback port.
    pub fn net_policy() -> usb::net_guard::Policy {
        usb::net_guard::Policy::new(CLIENT.port())
    }
}

pub use camera_ipc as ipc;
