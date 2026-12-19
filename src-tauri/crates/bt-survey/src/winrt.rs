//! WinRT helpers: waiting on async operations with a timeout, buffers, property values and GUIDs.

use crate::util::{Fail, R};
use std::time::{Duration, Instant};
use windows::core::{IInspectable, Interface, GUID, HSTRING};
use windows::Foundation::{IPropertyValue, PropertyType};
use windows::Storage::Streams::IBuffer;
use windows_future::{AsyncStatus, IAsyncAction, IAsyncOperation};

/// Waits for an async operation; cancels it and fails with TIMEOUT after `timeout`.
pub fn wait<T: windows_core::RuntimeType + 'static>(op: IAsyncOperation<T>, timeout: Duration, what: &str) -> R<T> {
    let t0 = Instant::now();
    loop {
        match op.Status() {
            Ok(AsyncStatus::Started) => {
                if t0.elapsed() >= timeout {
                    let _ = op.Cancel();
                    return Err(Fail::timeout(what, timeout.as_secs_f64()));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(AsyncStatus::Completed) => return op.GetResults().map_err(|e| Fail::hr_ctx(what, &e)),
            Ok(AsyncStatus::Canceled) => return Err(Fail::new("CANCELED", format!("{what}: canceled"))),
            Ok(_) => {
                let code = op.ErrorCode().map(|h| h.0).unwrap_or(0);
                let e = windows_core::Error::from_hresult(windows_core::HRESULT(code));
                return Err(Fail::hr_ctx(what, &e));
            }
            Err(e) => return Err(Fail::hr_ctx(what, &e)),
        }
    }
}

pub fn wait_action(op: IAsyncAction, timeout: Duration, what: &str) -> R<()> {
    let t0 = Instant::now();
    loop {
        match op.Status() {
            Ok(AsyncStatus::Started) => {
                if t0.elapsed() >= timeout {
                    let _ = op.Cancel();
                    return Err(Fail::timeout(what, timeout.as_secs_f64()));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(AsyncStatus::Completed) => return op.GetResults().map_err(|e| Fail::hr_ctx(what, &e)),
            Ok(AsyncStatus::Canceled) => return Err(Fail::new("CANCELED", format!("{what}: canceled"))),
            Ok(_) => {
                let code = op.ErrorCode().map(|h| h.0).unwrap_or(0);
                let e = windows_core::Error::from_hresult(windows_core::HRESULT(code));
                return Err(Fail::hr_ctx(what, &e));
            }
            Err(e) => return Err(Fail::hr_ctx(what, &e)),
        }
    }
}

/// [`wait`] for operations with progress (stream reads and writes).
pub fn wait_progress<T: windows_core::RuntimeType + 'static, P: windows_core::RuntimeType + 'static>(
    op: windows_future::IAsyncOperationWithProgress<T, P>,
    timeout: Duration,
    what: &str,
) -> R<T> {
    let t0 = Instant::now();
    loop {
        match op.Status() {
            Ok(AsyncStatus::Started) => {
                if t0.elapsed() >= timeout {
                    let _ = op.Cancel();
                    return Err(Fail::timeout(what, timeout.as_secs_f64()));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(AsyncStatus::Completed) => return op.GetResults().map_err(|e| Fail::hr_ctx(what, &e)),
            Ok(AsyncStatus::Canceled) => return Err(Fail::new("CANCELED", format!("{what}: canceled"))),
            Ok(_) => {
                let code = op.ErrorCode().map(|h| h.0).unwrap_or(0);
                let e = windows_core::Error::from_hresult(windows_core::HRESULT(code));
                return Err(Fail::hr_ctx(what, &e));
            }
            Err(e) => return Err(Fail::hr_ctx(what, &e)),
        }
    }
}

/// An OBEX link over a WinRT `StreamSocket` (the MNS server side, and WinRT RFCOMM clients).
pub struct StreamLink {
    pub sock: windows::Networking::Sockets::StreamSocket,
    buf: Vec<u8>,
}

impl StreamLink {
    pub fn new(sock: windows::Networking::Sockets::StreamSocket) -> StreamLink {
        StreamLink { sock, buf: Vec::new() }
    }
}

impl crate::obex::Link for StreamLink {
    fn send(&mut self, b: &[u8]) -> R<()> {
        let out = w("OutputStream", self.sock.OutputStream())?;
        let buf = buffer(b)?;
        wait_progress(w("WriteAsync", out.WriteAsync(&buf))?, Duration::from_secs(30), "WriteAsync")?;
        Ok(())
    }
    fn recv_exact(&mut self, n: usize, deadline: Instant) -> R<Vec<u8>> {
        let input = w("InputStream", self.sock.InputStream())?;
        while self.buf.len() < n {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Fail::new("TIMEOUT", format!("got {} of {n} bytes", self.buf.len())));
            }
            let b = w("Buffer", windows::Storage::Streams::Buffer::Create(8192))?;
            let op = w("ReadAsync", input.ReadAsync(&b, 8192, windows::Storage::Streams::InputStreamOptions::Partial))?;
            let got = wait_progress(op, left, "ReadAsync")?;
            let v = bytes(&got);
            if v.is_empty() {
                return Err(Fail::new("CLOSED", "the peer closed the stream"));
            }
            self.buf.extend(v);
        }
        Ok(self.buf.drain(..n).collect())
    }
    fn close(&mut self) {
        let _ = self.sock.Close();
    }
}

/// Plain `windows::core::Result` into [`R`] with context.
pub fn w<T>(what: &str, r: windows_core::Result<T>) -> R<T> {
    r.map_err(|e| Fail::hr_ctx(what, &e))
}

pub fn bytes(buf: &IBuffer) -> Vec<u8> {
    bluetooth::com::bytes_from_buffer(buf).unwrap_or_default()
}

pub fn buffer(b: &[u8]) -> R<IBuffer> {
    w("Buffer", bluetooth::com::buffer_from_bytes(b))
}

pub fn hs(s: &str) -> HSTRING {
    HSTRING::from(s)
}

/// The Bluetooth base UUID with a 16-bit number.
pub fn uuid16(short: u16) -> GUID {
    GUID::from_u128(((short as u128) << 96) | 0x0000_1000_8000_0080_5F9B_34FB)
}

pub fn guid_text(g: &GUID) -> String {
    bluetooth::native::uuid_text(g.to_u128())
}

pub fn short_of(g: &GUID) -> Option<u16> {
    bluetooth::native::short_of(g.to_u128())
}

/// Any boxed WinRT property value as text (`type:value`).
pub fn inspect_text(v: &IInspectable) -> String {
    let Ok(pv) = v.cast::<IPropertyValue>() else {
        if let Ok(s) = v.cast::<windows::Foundation::IStringable>() {
            return s.ToString().map(|h| h.to_string()).unwrap_or_default();
        }
        return "object".into();
    };
    let t = pv.Type().unwrap_or(PropertyType::Empty);
    let r: windows_core::Result<String> = (|| {
        Ok(match t {
            PropertyType::Empty => "empty".into(),
            PropertyType::String => format!("String:{}", pv.GetString()?),
            PropertyType::Boolean => format!("Boolean:{}", pv.GetBoolean()?),
            PropertyType::UInt8 => format!("UInt8:{}", pv.GetUInt8()?),
            PropertyType::Int16 => format!("Int16:{}", pv.GetInt16()?),
            PropertyType::UInt16 => format!("UInt16:{} (0x{:04X})", pv.GetUInt16()?, pv.GetUInt16()?),
            PropertyType::Int32 => format!("Int32:{}", pv.GetInt32()?),
            PropertyType::UInt32 => format!("UInt32:{} (0x{:08X})", pv.GetUInt32()?, pv.GetUInt32()?),
            PropertyType::Int64 => format!("Int64:{}", pv.GetInt64()?),
            PropertyType::UInt64 => format!("UInt64:{} (0x{:X})", pv.GetUInt64()?, pv.GetUInt64()?),
            PropertyType::Double => format!("Double:{}", pv.GetDouble()?),
            PropertyType::Guid => format!("Guid:{{{:?}}}", pv.GetGuid()?),
            PropertyType::DateTime => format!("DateTime:{} (100 ns since 1601)", pv.GetDateTime()?.UniversalTime),
            PropertyType::StringArray => {
                let mut a = windows_core::Array::<HSTRING>::new();
                pv.GetStringArray(&mut a)?;
                format!("StringArray:[{}]", a.iter().map(|h| h.to_string()).collect::<Vec<_>>().join(", "))
            }
            PropertyType::UInt8Array => {
                let mut a = windows_core::Array::<u8>::new();
                pv.GetUInt8Array(&mut a)?;
                format!("UInt8Array:{}", crate::util::hex(&a))
            }
            PropertyType::GuidArray => {
                let mut a = windows_core::Array::<GUID>::new();
                pv.GetGuidArray(&mut a)?;
                format!("GuidArray:[{}]", a.iter().map(|g| format!("{{{g:?}}}")).collect::<Vec<_>>().join(", "))
            }
            other => format!("{other:?}"),
        })
    })();
    r.unwrap_or_else(|e| format!("unreadable ({})", Fail::hr(&e)))
}
