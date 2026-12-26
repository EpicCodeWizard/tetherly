//! The session's elevated helper: one administrator prompt per app session at most, then the
//! app's admin steps run with no further prompt.
//!
//! # Shape
//!
//! The helper is this exe, `tetherly.exe --tool elevated-helper --parent <pid> --boot <handle>`,
//! started with the "runas" verb by the first admin step of the session (the startup setup
//! batch when there is one, else the first runtime need). No service and no scheduled task: it
//! lives exactly as long as the app. It waits on the parent's process handle and exits the
//! moment the parent ends, and it serves one client connection; when that closes it exits too.
//! Every admin step that would otherwise start with its own prompt goes through
//! [`tetherly_windows::elevate::run_self_elevated`], whose broker ([`client::broker`]) maps the
//! step's `--tool` arguments onto the [`proto::Action`] allowlist and sends it here. The helper
//! runs the step as a child of itself (this exe, same arguments as before, inheriting its
//! elevation), waits, and replies with the exit code. Anything not on the allowlist, a helper
//! that failed to start or refused the step, keeps its own prompt as before.
//!
//! What runs through it: the startup and Set up batches (with the firewall rules, the
//! microphone's usbip-win2 install and the phone back on Apple's driver after a crash),
//! Uninstall, the libusb0 switch when the phone is plugged in (own driver only), the screen
//! mirror's driver takeover at Start and the phone back on Apple's driver when it stops
//! (`RestoreAppleDriver`), starting a stopped Apple Mobile Device Service (`StartAppleService`),
//! the phone-calls setup during pairing, the A2DP sink on/off for the audio-only Screen
//! window and calls, and the netsh hosted network's start and stop (`HostedNetworkStart`, whose
//! only argument is a hand-over token; the name and passphrase stay in a file in the step's own
//! `Tetherly\handoff` folder).
//!
//! # Threat model
//!
//! Protected: the elevated token. The attacker is any other code on the machine that is not
//! already elevated: other users' processes, network clients, Low-integrity and AppContainer
//! processes, and Medium processes of this user that are not the Tetherly process that started
//! the helper. They must not get the helper to do anything, or anything beyond the allowlist.
//!
//! Out of scope: code that already runs inside the parent (it could click Set up itself), and an
//! administrator. Same-user Medium code can open the parent with full access and inject into it;
//! UAC is not a security boundary against that, so the helper's guarantee is the narrower one:
//! even such code gets only the allowlisted steps, with arguments the helper picks.
//!
//! Measures:
//! - Transport: a named pipe with a fresh random 128-bit name per session, created with
//!   FILE_FLAG_FIRST_PIPE_INSTANCE (no squatting: the create fails if the name exists), one
//!   instance, PIPE_REJECT_REMOTE_CLIENTS, and a protected DACL that lists only this logon's SID
//!   (read and write-data; no FILE_CREATE_PIPE_INSTANCE), denies NETWORK, and carries a Medium
//!   no-write-up label (Low and AppContainer cannot write). The parent opens it with
//!   SECURITY_IDENTIFICATION, so the elevated server cannot impersonate it.
//! - Bootstrap: the key and pipe name are not on any command line. The parent writes them into an
//!   anonymous pipe and passes only the read end's handle number; the helper, after checking the
//!   parent's image, duplicates that handle out of the parent with DUPLICATE_CLOSE_SOURCE (one
//!   time) and reads them. The number means nothing outside the parent.
//! - Mutual identity: the helper accepts a client only if GetNamedPipeClientProcessId is exactly
//!   the parent pid it holds a handle to (so the pid cannot be recycled) and that process's
//!   image, read through its handle in kernel form, is the helper's own image. At most
//!   [`server`]'s limit of wrong clients are logged and dropped, then it exits; one client is
//!   ever accepted. The parent checks GetNamedPipeServerProcessId is the pid it launched.
//! - Authentication: a per-session random 256-bit key. Every request carries a monotonic counter
//!   (exactly last + 1) and HMAC-SHA256 over its body under a request domain; replies are MACed
//!   under a reply domain and echo the counter. MACs are checked in constant time before the
//!   JSON is parsed. Any failure ends the session.
//! - Authorization: [`proto::Action`] is a closed enum with typed, fixed-list arguments, parsed
//!   with deny_unknown_fields; no path, command line, registry key or device id comes from the
//!   client. The helper runs only its own exe, writes logs to its own known-folder logs path,
//!   and the steps find their devices (Apple's vendor ids) and bundled files (with their hash
//!   and signature checks) themselves.
//! - Hardening: 4 KB request limit checked from the header before reading, 5 s to deliver a
//!   body, per-action timeouts after which the step is killed, one request at a time, process
//!   mitigations (no dynamic code, no extension points, Microsoft-signed DLLs only, no remote or
//!   Low-label images), and the safe DLL search order from `main`. Every request and result is
//!   logged to `%LOCALAPPDATA%\Tetherly\logs\elevated-helper.log`.

pub mod client;
pub mod proto;
pub mod server;
pub mod win;

/// `tetherly.exe --tool elevated-helper ...`
pub const VERB: &str = "elevated-helper";

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use super::client::Session;
    use super::proto::{self, Action, KEY_LEN, Status};
    use super::server::{self, Expect};
    use super::win::{self, Owned, Pipe};

    fn own_handle() -> Owned {
        use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE};
        Owned(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, false, std::process::id()) }.unwrap())
    }

    /// The server on a thread of this (unelevated) process, with the real pipe and DACL.
    fn start(expect_pid: u32, key: [u8; KEY_LEN]) -> (String, std::thread::JoinHandle<(i32, Vec<String>)>) {
        let token = proto::hex(&rand::random::<[u8; 16]>());
        let name = proto::pipe_name(&token);
        let pipe = Pipe::create_server(&name, &win::pipe_sddl(&win::logon_sid().unwrap())).unwrap();
        // the name is taken: a second instance fails
        assert!(Pipe::create_server(&name, &win::pipe_sddl(&win::logon_sid().unwrap())).is_err());
        let expect = Expect { client_pid: expect_pid, image: win::own_image().unwrap() };
        let h = std::thread::spawn(move || {
            let lines = Arc::new(std::sync::Mutex::new(Vec::new()));
            let l2 = lines.clone();
            let code = server::serve(
                &pipe,
                key,
                &expect,
                Duration::from_secs(5),
                &move |s| l2.lock().unwrap().push(s.to_string()),
                &|a| match a {
                    Action::Ping {} => (Status::Ran, 0, "pong".into()),
                    _ => (Status::Ran, 7, "fake step".into()),
                },
            );
            let v = lines.lock().unwrap().clone();
            (code, v)
        });
        (name, h)
    }

    /// A client that is not the parent pid is rejected and logged; nothing runs.
    #[test]
    #[ignore = "uses real named pipes; run with --ignored"]
    fn wrong_client_is_rejected() {
        let key = [3u8; KEY_LEN];
        // "parent" is pid 4 (System): this process is not it
        let (name, h) = start(4, key);
        let r = Session::connect(&name, key, own_handle(), Instant::now() + Duration::from_secs(5));
        assert!(r.is_err());
        let (code, log) = h.join().unwrap();
        assert_eq!(code, server::EXIT_NO_CLIENT);
        assert!(log.iter().any(|l| l.contains("rejected client: pid")), "{log:?}");
        assert!(!log.iter().any(|l| l.contains("accepted")), "{log:?}");
    }

    /// The right pid with the wrong key: the session closes at the first request.
    #[test]
    #[ignore = "uses real named pipes; run with --ignored"]
    fn wrong_key_closes_the_session() {
        let (name, h) = start(std::process::id(), [3u8; KEY_LEN]);
        let r = Session::connect(&name, [4u8; KEY_LEN], own_handle(), Instant::now() + Duration::from_secs(5));
        assert!(r.is_err());
        let (code, log) = h.join().unwrap();
        assert_eq!(code, server::EXIT_AUTH, "{log:?}");
        assert!(log.iter().any(|l| l.contains("bad MAC")), "{log:?}");
    }

    /// The parent with the key: ping, then one replayed frame ends the session.
    #[test]
    #[ignore = "uses real named pipes; run with --ignored"]
    fn parent_is_served_and_replay_ends_it() {
        let key = [5u8; KEY_LEN];
        let (name, h) = start(std::process::id(), key);
        let pipe = Pipe::open_client(&name).unwrap();
        assert_eq!(pipe.server_pid().unwrap(), std::process::id());
        let mut auth = proto::ClientAuth::new(key);
        let (n, f) = auth.seal_request(&Action::A2dpSink { on: true });
        pipe.write_all(&f, None).unwrap();
        let reply = pipe.read_frame(proto::MAX_REPLY, Some(Duration::from_secs(5)), Duration::from_secs(5)).unwrap();
        let reply = auth.open_reply(&reply, n).unwrap();
        assert_eq!((reply.status, reply.code), (Status::Ran, 7));
        pipe.write_all(&f, None).unwrap();
        let (code, log) = h.join().unwrap();
        assert_eq!(code, server::EXIT_AUTH, "{log:?}");
        assert!(log.iter().any(|l| l.contains("replay")), "{log:?}");
    }

    /// The key and token reach the helper through the handle number once; the number is spent.
    #[test]
    #[ignore = "uses real pipes and handle duplication; run with --ignored"]
    fn boot_handle_is_one_time() {
        use windows::Win32::System::Threading::{OpenProcess, PROCESS_DUP_HANDLE, PROCESS_QUERY_LIMITED_INFORMATION};
        let (key, token, boot) = super::client::boot_pipe().unwrap();
        let me = Owned(
            unsafe { OpenProcess(PROCESS_DUP_HANDLE | PROCESS_QUERY_LIMITED_INFORMATION, false, std::process::id()) }
                .unwrap(),
        );
        let got = server::read_boot(me.0, boot.0 as usize).unwrap();
        assert_eq!(&got[..KEY_LEN], &key);
        assert_eq!(&got[KEY_LEN..], token.as_bytes());
        assert!(proto::valid_pipe_token(&token));
        assert!(server::read_boot(me.0, boot.0 as usize).is_err());
    }
}
