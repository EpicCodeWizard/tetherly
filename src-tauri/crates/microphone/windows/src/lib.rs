//! The iPhone's microphone as Windows microphones, over the data link (`datalink`): a DirectShow audio
//! capture filter (a C++ DLL in native/ds_filter, fed through shared memory) and a USB Audio
//! Class 1 device emulated over USB/IP for usbip-win2 and Windows' usbaudio.sys. `api::run` is
//! the feature's entry point.

// index loops and check!(!(a < b)) follow the C++ reference (native/cpp_ref)
#![allow(clippy::needless_range_loop, clippy::neg_cmp_op_on_partial_ord)]

// the phone side and the shared support code, under the paths the Windows side has always used
pub use microphone_ios::{
    clock_sync, console, frame_types, hot, log_error, log_info, log_verbose, log_warn, options,
    pcm, qpc, rng, sideband, spsc, wire,
};
pub use usb::{lockdown, net_guard, plist};

/// The shared usbmux client with the microphone's settings.
pub mod usbmux {
    pub use usb::usbmux::*;
    use std::sync::atomic::{AtomicU16, Ordering};
    use usb::plist::Layout;

    /// 0: the usbmux service in use (`usb::usbmux::port`, Apple's or csmuxd's).
    static PORT: AtomicU16 = AtomicU16::new(0);

    /// Only the test flag --usbmux-port moves the port, never the host; 0 follows the PC's mode.
    pub fn set_port(p: u16) {
        PORT.store(p, Ordering::SeqCst);
    }

    pub fn port() -> u16 {
        CLIENT.port()
    }

    /// usbmux on 127.0.0.1:`port()`, requests named continuitymicrophone.
    pub const CLIENT: Client = Client {
        port: Port::Shared(&PORT),
        ident: Ident {
            prog_name: "continuitymicrophone",
            client_version: "continuitymicrophone-1.0",
            order: KeyOrder::TypeFirst,
            lib_version: Some(3),
            layout: Layout::Compact,
        },
        app: "ContinuityMicrophone",
        conn_refused_hint: "ConnRefused (nothing listening on that port on the phone: is the Continuity Microphone app open on the phone?)",
        daemon: "usbmuxd",
        not_listening: |port| format!("nothing is listening on 127.0.0.1:{port}. Start Apple Mobile Device Service (Apple Devices app or iTunes) or csmuxd.exe, connect the iPhone by cable and unlock it."),
        io_timeout: None,
        max_frame: 16 << 20,
    };

    /// What the USB-only check allows: TCP to usbmuxd and our USB/IP server on 127.0.0.1.
    pub fn net_policy() -> usb::net_guard::Policy {
        usb::net_guard::Policy::new(port()).with_local_server(crate::usbip::PORT)
    }
}

pub mod api;
pub mod app;
pub mod demand;
pub mod ds_check;
pub mod env_check;
pub mod hwout;
pub mod ids;
pub mod install;
pub mod ipc;
pub mod jitter;
pub mod measure_usb;
pub mod preflight;
pub mod publisher;
pub mod relay;
pub mod setup;
pub mod telemetry;
pub mod tuning;
pub mod usbip;
pub mod vmic;

pub mod ingest {
    //! The receive thread (microphone-ios) publishing into the shared ring.
    pub use microphone_ios::ingest::*;

    pub type Ingest = microphone_ios::ingest::Ingest<crate::publisher::Publisher>;
}
