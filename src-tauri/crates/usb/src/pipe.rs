//! A blocking byte pipe to the phone over a TCP socket (a usbmux Connect, or a loopback test
//! server): its timeouts and socket buffers as options, and an abort slot another thread can use
//! to fail every blocked call at once.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream};
use std::time::Duration;

/// Lets another thread fail a pipe's blocked call at once. After `abort`, every later
/// registration shuts its socket straight away.
#[derive(Clone, Default)]
pub struct AbortSlot(std::sync::Arc<std::sync::Mutex<AbortState>>);

#[derive(Default)]
pub struct AbortState {
    aborted: bool,
    next: u64,
    /// Raw handles; valid because a guard is always dropped before its socket closes.
    socks: Vec<(u64, u64)>,
}

/// Must be dropped before the socket.
pub struct AbortGuard {
    slot: AbortSlot,
    id: u64,
}

impl Drop for AbortGuard {
    fn drop(&mut self) {
        let mut g = self.slot.0.lock().unwrap_or_else(|e| e.into_inner());
        g.socks.retain(|(id, _)| *id != self.id);
    }
}

/// On Windows a shutdown alone does not wake a blocked recv; CancelIoEx does.
fn kill_socket(raw: u64) {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Networking::WinSock::{SD_BOTH, SOCKET, shutdown};
    use windows::Win32::System::IO::CancelIoEx;
    unsafe {
        let _ = shutdown(SOCKET(raw as usize), SD_BOTH);
        let _ = CancelIoEx(HANDLE(raw as usize as *mut _), None);
    }
}

impl AbortSlot {
    /// None (and `s` shut) once aborted.
    pub fn register(&self, s: &TcpStream) -> Option<AbortGuard> {
        use std::os::windows::io::AsRawSocket;
        let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if g.aborted {
            kill_socket(s.as_raw_socket());
            return None;
        }
        g.next += 1;
        let id = g.next;
        g.socks.push((id, s.as_raw_socket()));
        Some(AbortGuard {
            slot: self.clone(),
            id,
        })
    }

    pub fn abort(&self) {
        let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        g.aborted = true;
        for (_, raw) in g.socks.drain(..) {
            kill_socket(raw);
        }
    }

    pub fn aborted(&self) -> bool {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).aborted
    }
}

/// Why a call failed, in the words of the log.
pub fn io_failure(e: &std::io::Error) -> &'static str {
    use std::io::ErrorKind as K;
    match e.kind() {
        K::UnexpectedEof => "closed by the phone",
        K::ConnectionReset => "reset by the phone",
        K::ConnectionAborted => "aborted on this PC",
        K::TimedOut | K::WouldBlock => "timed out",
        K::BrokenPipe => "closed by the phone",
        K::NotConnected => "not connected",
        _ => "failed",
    }
}

/// Per-feature socket settings.
#[derive(Clone, Copy, Debug)]
pub struct PipeOptions {
    /// Read and write timeout, so a dropped device fails a call instead of hanging it.
    pub timeout_ms: u32,
    /// SO_RCVBUF and SO_SNDBUF.
    pub buffer: usize,
    /// SO_RCVBUF while paced behind live streams on the cable.
    pub paced_buffer: usize,
    pub nodelay: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipeError {
    NotConnected,
    Io,
}

pub struct Pipe {
    // field order is drop order: the guard goes before the socket closes
    guard: Option<AbortGuard>,
    pub stream: Option<TcpStream>,
    abort: Option<AbortSlot>,
    pub failure: &'static str,
    pub options: PipeOptions,
}

impl Pipe {
    pub fn new(options: PipeOptions) -> Self {
        Pipe {
            guard: None,
            stream: None,
            abort: None,
            failure: "",
            options,
        }
    }

    pub fn open_tcp(&mut self, addr: Ipv4Addr, port: u16) -> Result<(), PipeError> {
        if self.abort.as_ref().is_some_and(AbortSlot::aborted) {
            return Err(PipeError::NotConnected);
        }
        let s = TcpStream::connect(SocketAddr::V4(SocketAddrV4::new(addr, port)))
            .map_err(|_| PipeError::NotConnected)?;
        if self.options.nodelay {
            let _ = s.set_nodelay(true);
        }
        self.adopt(s);
        Ok(())
    }

    pub fn set_abort(&mut self, slot: AbortSlot) {
        self.abort = Some(slot);
    }

    pub fn abort_slot(&self) -> Option<&AbortSlot> {
        self.abort.as_ref()
    }

    /// Takes over a connected socket and applies the options.
    pub fn adopt(&mut self, s: TcpStream) {
        let ms = Some(Duration::from_millis(self.options.timeout_ms as u64));
        let _ = s.set_read_timeout(ms);
        let _ = s.set_write_timeout(ms);
        let sr = socket2::SockRef::from(&s);
        let _ = sr.set_recv_buffer_size(self.options.buffer);
        let _ = sr.set_send_buffer_size(self.options.buffer);
        self.guard = self.abort.as_ref().and_then(|a| a.register(&s));
        self.failure = "";
        self.stream = Some(s);
    }

    #[inline]
    pub fn send(&mut self, data: &[u8]) -> Result<(), PipeError> {
        let s = self.stream.as_mut().ok_or(PipeError::NotConnected)?;
        s.write_all(data).map_err(|e| {
            self.failure = io_failure(&e);
            PipeError::Io
        })
    }

    #[inline]
    pub fn recv(&mut self, out: &mut [u8]) -> Result<(), PipeError> {
        let s = self.stream.as_mut().ok_or(PipeError::NotConnected)?;
        s.read_exact(out).map_err(|e| {
            self.failure = io_failure(&e);
            PipeError::Io
        })
    }

    /// At least one byte, whatever has arrived.
    #[inline]
    pub fn recv_some(&mut self, out: &mut [u8]) -> Result<usize, PipeError> {
        let s = self.stream.as_mut().ok_or(PipeError::NotConnected)?;
        if out.is_empty() {
            return Ok(0);
        }
        loop {
            match s.read(out) {
                Ok(0) => {
                    self.failure = "closed by the phone";
                    return Err(PipeError::Io);
                }
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    self.failure = io_failure(&e);
                    return Err(PipeError::Io);
                }
            }
        }
    }

    pub fn set_timeout(&mut self, ms: u32) {
        if let Some(s) = &self.stream {
            let _ = s.set_read_timeout(Some(Duration::from_millis(ms.max(1) as u64)));
        }
    }

    pub fn set_paced(&mut self, on: bool) {
        if let Some(s) = &self.stream {
            let _ = socket2::SockRef::from(s).set_recv_buffer_size(if on {
                self.options.paced_buffer
            } else {
                self.options.buffer
            });
        }
    }

    pub fn close(&mut self) {
        self.guard = None; // before the socket closes
        if let Some(s) = self.stream.take() {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }
}
