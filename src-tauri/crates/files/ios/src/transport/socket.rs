//! The blocking TCP base every TetherFS pipe shares: `usb::pipe` with TetherFS's socket
//! settings, its results as `FsError`.

use std::net::{Ipv4Addr, TcpStream};

use super::{AbortSlot, DEFAULT_RECV_TIMEOUT_MS, IoResult, Transport};
use crate::error::FsError;
use usb::pipe::{Pipe, PipeOptions};

/// 4 MiB socket buffers, two cable pieces while paced, 20 s timeouts, TCP_NODELAY.
pub const OPTIONS: PipeOptions = PipeOptions {
    timeout_ms: DEFAULT_RECV_TIMEOUT_MS,
    buffer: 4 << 20,
    paced_buffer: 64 << 10,
    nodelay: true,
};

pub struct SocketTransport {
    pipe: Pipe,
}

impl Default for SocketTransport {
    fn default() -> Self {
        SocketTransport {
            pipe: Pipe::new(OPTIONS),
        }
    }
}

impl SocketTransport {
    pub fn open_tcp(&mut self, addr: Ipv4Addr, port: u16) -> IoResult {
        Ok(self.pipe.open_tcp(addr, port)?)
    }

    pub fn set_abort(&mut self, slot: AbortSlot) {
        self.pipe.set_abort(slot);
    }

    /// Bounded timeouts, so a dropped device fails an operation instead of hanging it.
    pub fn adopt(&mut self, s: TcpStream) {
        self.pipe.adopt(s);
    }

    #[inline]
    pub fn raw_send(&mut self, data: &[u8]) -> IoResult {
        Ok(self.pipe.send(data)?)
    }

    #[inline]
    pub fn raw_recv(&mut self, out: &mut [u8]) -> IoResult {
        Ok(self.pipe.recv(out)?)
    }

    #[inline]
    pub fn raw_recv_some(&mut self, out: &mut [u8]) -> Result<usize, FsError> {
        Ok(self.pipe.recv_some(out)?)
    }

    pub fn set_timeout(&mut self, ms: u32) {
        self.pipe.set_timeout(ms);
    }

    pub fn set_paced(&mut self, on: bool) {
        self.pipe.set_paced(on);
    }

    pub fn close_socket(&mut self) {
        self.pipe.close();
    }

    pub fn connected(&self) -> bool {
        self.pipe.stream.is_some()
    }

    pub fn failure(&self) -> &'static str {
        self.pipe.failure
    }
}

/// 127.0.0.1:port, where the fake TetherFS server stands in for the phone.
pub struct LoopbackTcpTransport {
    port: u16,
    sock: SocketTransport,
    wired: bool,
}

impl LoopbackTcpTransport {
    pub fn new(port: u16) -> Self {
        Self { port, sock: SocketTransport::default(), wired: false }
    }

    /// Stands in for the cable: paced behind live streams like usbmux.
    pub fn new_wired(port: u16) -> Self {
        Self { wired: true, ..Self::new(port) }
    }
}

impl Transport for LoopbackTcpTransport {
    fn connect(&mut self) -> IoResult {
        self.sock.open_tcp(Ipv4Addr::LOCALHOST, self.port)
    }
    fn send_all(&mut self, data: &[u8]) -> IoResult {
        self.sock.raw_send(data)
    }
    fn recv_all(&mut self, out: &mut [u8]) -> IoResult {
        self.sock.raw_recv(out)
    }
    fn recv_some(&mut self, out: &mut [u8]) -> Result<usize, FsError> {
        self.sock.raw_recv_some(out)
    }
    fn close(&mut self) {
        self.sock.close_socket();
    }
    fn connected(&self) -> bool {
        self.sock.connected()
    }
    fn set_recv_timeout_ms(&mut self, ms: u32) {
        self.sock.set_timeout(ms);
    }
    fn wired(&self) -> bool {
        self.wired
    }
    fn set_paced(&mut self, on: bool) {
        self.sock.set_paced(on);
    }
    fn set_abort(&mut self, slot: AbortSlot) {
        self.sock.set_abort(slot);
    }
    fn failure(&self) -> &'static str {
        self.sock.failure()
    }
}
