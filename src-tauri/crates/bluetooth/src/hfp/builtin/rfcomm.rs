//! RFCOMM-AT engine over WinRT `RfcommDeviceService` + `StreamSocket` to the
//! Hands-Free AG (0x111F). Current Windows refuses that reserved UUID; the raw
//! socket in `btsock` is the working path.

use windows::Devices::Bluetooth::Rfcomm::{RfcommDeviceService, RfcommServiceId};
use windows::Networking::Sockets::StreamSocket;
use windows::Storage::Streams::{DataReader, DataWriter, InputStreamOptions};
use windows_core::HSTRING;

use crate::com::{block_action, block_op, ensure_mta, fmt_err};

const HFP_AG_SHORT_ID: u32 = 0x0000_111F;

type S<T> = Result<T, String>;

fn e<T>(ctx: &str, r: windows_core::Result<T>) -> S<T> {
    r.map_err(|err| fmt_err(ctx, &err))
}

pub struct RfcommAtEngine {
    _socket: StreamSocket,
    writer: DataWriter,
    reader: DataReader,
}

impl RfcommAtEngine {
    /// `device` matches id or name exactly; `None` takes the first.
    pub fn connect(device: Option<&str>) -> S<RfcommAtEngine> {
        ensure_mta();

        let service_id = e("FromShortId", RfcommServiceId::FromShortId(HFP_AG_SHORT_ID))?;
        let selector = e(
            "GetDeviceSelector",
            RfcommDeviceService::GetDeviceSelector(&service_id),
        )?;
        let collection = e("FindAllAsync", crate::devices::find_all(&selector))?;
        if collection.is_empty() {
            return Err("no phone advertising the Hands-Free AG service found".into());
        }
        let mut chosen = None;
        for (i, d) in collection.iter().enumerate() {
            let id = e("Id", d.Id())?;
            let name = e("Name", d.Name())?;
            let matches = device
                .map(|spec| {
                    id.to_string().eq_ignore_ascii_case(spec)
                        || name.to_string().eq_ignore_ascii_case(spec)
                })
                .unwrap_or(i == 0);
            if matches {
                chosen = Some(id);
                break;
            }
        }
        let id = chosen.ok_or_else(|| "requested device not found".to_string())?;

        let service = e(
            "RfcommDeviceService::FromIdAsync",
            block_op(e("FromIdAsync", RfcommDeviceService::FromIdAsync(&id))?),
        )
        .map_err(|msg| {
            format!(
                "{msg}\n    -> the in-box Windows HFP driver is holding this channel. Free it by \
                 unchecking 'Hands-Free Telephony' for the phone in Control Panel > Devices and \
                 Printers > (iPhone) > Properties > Services, then retry."
            )
        })?;

        // DeniedBySystem here or on connect: the in-box HFP profile owns the channel
        let _access = e(
            "RequestAccessAsync",
            block_op(e("RequestAccessAsync", service.RequestAccessAsync())?),
        )?;

        let socket = e("StreamSocket::new", StreamSocket::new())?;
        let host = e("ConnectionHostName", service.ConnectionHostName())?;
        let svc = e("ConnectionServiceName", service.ConnectionServiceName())?;
        e(
            "connect",
            block_action(e("ConnectAsync", socket.ConnectAsync(&host, &svc))?),
        )?;

        let out_stream = e("OutputStream", socket.OutputStream())?;
        let in_stream = e("InputStream", socket.InputStream())?;
        let writer = e(
            "CreateDataWriter",
            DataWriter::CreateDataWriter(&out_stream),
        )?;
        let reader = e("CreateDataReader", DataReader::CreateDataReader(&in_stream))?;
        e(
            "InputStreamOptions",
            reader.SetInputStreamOptions(InputStreamOptions::Partial),
        )?;

        Ok(RfcommAtEngine {
            _socket: socket,
            writer,
            reader,
        })
    }

    /// Writes and flushes.
    pub fn write(&self, bytes: &[u8]) -> S<()> {
        e("WriteBytes", self.writer.WriteBytes(bytes))?;
        e(
            "StoreAsync",
            block_op(e("StoreAsync", self.writer.StoreAsync())?),
        )?;
        Ok(())
    }

    /// Whatever is available, up to `max`; may be empty.
    pub fn read(&self, max: u32) -> S<Vec<u8>> {
        let loaded = e(
            "LoadAsync",
            block_op(e("LoadAsync", self.reader.LoadAsync(max))?),
        )?;
        let mut buf = vec![0u8; loaded as usize];
        if loaded > 0 {
            e("ReadBytes", self.reader.ReadBytes(&mut buf))?;
        }
        Ok(buf)
    }
}

/// Every device advertising 0x111F as (id, name); one may not be claimed by the in-box driver.
pub fn list_ag_devices() -> S<Vec<(String, String)>> {
    ensure_mta();
    let service_id = e("FromShortId", RfcommServiceId::FromShortId(HFP_AG_SHORT_ID))?;
    let selector = e(
        "GetDeviceSelector",
        RfcommDeviceService::GetDeviceSelector(&service_id),
    )?;
    let collection = e("FindAllAsync", crate::devices::find_all(&selector))?;
    let mut out = Vec::new();
    for d in collection {
        out.push((
            e("Id", d.Id())?.to_string(),
            e("Name", d.Name())?.to_string(),
        ));
    }
    Ok(out)
}

pub fn hfp_ag_service_name() -> HSTRING {
    HSTRING::from("Hands-Free Audio Gateway (0x111F)")
}
