//! Best-effort BLE advertisement so a new phone can find the PC. A paired phone
//! does not need it: Windows connects to the phone itself.

use super::error::AppResult;
use crate::com::{buffer_from_bytes, hs};
use windows::core::GUID;
use windows::Devices::Bluetooth::Advertisement::{
    BluetoothLEAdvertisementDataSection, BluetoothLEAdvertisementDataTypes,
    BluetoothLEAdvertisementPublisher, BluetoothLEAdvertisementPublisherStatus,
};
use windows::Devices::Bluetooth::GenericAttributeProfile::{
    GattCharacteristicProperties, GattLocalCharacteristicParameters, GattServiceProvider,
    GattServiceProviderAdvertisementStatus, GattServiceProviderAdvertisingParameters,
};

use super::ancs_ids::uuid;

pub struct Peripheral {
    provider: GattServiceProvider,
    /// Usually `None`: Windows reserves AD 0x15 and Local Name for itself.
    publisher: Option<BluetoothLEAdvertisementPublisher>,
    advertised_name: String,
}

impl Peripheral {
    pub fn advertised_name(&self) -> &str {
        &self.advertised_name
    }

    pub fn start() -> AppResult<Self> {
        // hosting under the ANCS UUID gets that UUID into the advertisement
        let ancs_service_uuid = GUID::from_u128(uuid::ANCS_SERVICE);

        let create = GattServiceProvider::CreateAsync(ancs_service_uuid)?.join()?;
        let provider = create.ServiceProvider()?;

        // placeholder so the service is well formed
        let ch_params = GattLocalCharacteristicParameters::new()?;
        ch_params.SetCharacteristicProperties(
            GattCharacteristicProperties::Read | GattCharacteristicProperties::Notify,
        )?;
        let ch_uuid = GUID::from_u128(0x7f2a1001_9a3d_4b6e_8b00_a11c50000001);
        let _ = provider
            .Service()?
            .CreateCharacteristicAsync(ch_uuid, &ch_params)?
            .join()?;

        let adv_params = GattServiceProviderAdvertisingParameters::new()?;
        adv_params.SetIsConnectable(true)?;
        adv_params.SetIsDiscoverable(true)?;
        // service data puts the service UUID on the air (per WinRT docs); some adapters reject it
        if let Ok(data) = buffer_from_bytes(&[0x00]) {
            if let Err(e) = adv_params.SetServiceData(&data) {
                tracing::debug!(error = %e, "adapter rejected advertisement ServiceData");
            }
        }
        let status = start_advertising_settled(&provider, &adv_params)?;

        // reserved AD type and Local Name: expect E_INVALIDARG (0x80070057)
        let publisher = match try_start_solicitation() {
            Ok(pubr) => Some(pubr),
            Err(e) => {
                tracing::debug!(
                    error = %e,
                    "solicitation advertisement not published (Windows reserves this AD type; expected)"
                );
                None
            }
        };

        if status
            == Some(GattServiceProviderAdvertisementStatus::StartedWithoutAllAdvertisementData)
        {
            // payload over the 31-byte legacy budget; harmless
            tracing::debug!("advertisement started without all data (payload trimmed; harmless)");
        } else if status != Some(GattServiceProviderAdvertisementStatus::Started) {
            tracing::warn!(
                status = ?status.map(|s| s.0),
                "Bluetooth advertising did not start; a phone that is already paired will \
                 still connect, but pairing a new phone from its Settings may not find this PC"
            );
        }
        if let Some(publisher) = &publisher {
            if let Ok(status) = publisher.Status() {
                if status == BluetoothLEAdvertisementPublisherStatus::Aborted {
                    tracing::debug!("solicitation advertisement aborted (expected on Windows)");
                }
            }
        }

        Ok(Peripheral {
            provider,
            publisher,
            advertised_name: super::ADVERTISED_NAME.to_string(),
        })
    }

    /// Leaves the radio itself untouched.
    pub fn stop(&self) {
        if let Some(publisher) = &self.publisher {
            if let Err(e) = publisher.Stop() {
                tracing::debug!("publisher stop error: {e}");
            }
        }
        if let Err(e) = self.provider.StopAdvertising() {
            tracing::debug!("provider stop-advertising error: {e}");
        }
    }
}

impl Drop for Peripheral {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Retries on `Aborted`: a radio just switched on can abort the first start.
fn start_advertising_settled(
    provider: &GattServiceProvider,
    adv_params: &GattServiceProviderAdvertisingParameters,
) -> AppResult<Option<GattServiceProviderAdvertisementStatus>> {
    let mut status = None;
    for attempt in 0..4 {
        provider.StartAdvertisingWithParameters(adv_params)?;
        status = wait_for_advertisement(provider);
        if status == Some(GattServiceProviderAdvertisementStatus::Started)
            || status
                == Some(GattServiceProviderAdvertisementStatus::StartedWithoutAllAdvertisementData)
        {
            return Ok(status);
        }
        tracing::debug!(attempt, ?status, "advertisement did not start; retrying");
        let _ = provider.StopAdvertising();
        std::thread::sleep(std::time::Duration::from_millis(500 * (attempt + 1)));
    }
    Ok(status)
}

/// `Aborted` is not terminal: the stack reports it for the first ~100 ms before `Started`.
fn wait_for_advertisement(
    provider: &GattServiceProvider,
) -> Option<GattServiceProviderAdvertisementStatus> {
    let mut last = None;
    for _ in 0..40 {
        match provider.AdvertisementStatus() {
            Ok(s) => {
                last = Some(s);
                if s == GattServiceProviderAdvertisementStatus::Started
                    || s == GattServiceProviderAdvertisementStatus::StartedWithoutAllAdvertisementData
                {
                    return Some(s);
                }
            }
            Err(e) => tracing::debug!("advertisement status read error: {e}"),
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    last
}

fn try_start_solicitation() -> AppResult<BluetoothLEAdvertisementPublisher> {
    let publisher = BluetoothLEAdvertisementPublisher::new()?;
    let advertisement = publisher.Advertisement()?;
    advertisement.SetLocalName(&hs(super::ADVERTISED_NAME))?;

    let sol_type = BluetoothLEAdvertisementDataTypes::ServiceSolicitation128BitUuids()?;
    let uuid_le = uuid_to_le_bytes(uuid::ANCS_SERVICE);
    let section = BluetoothLEAdvertisementDataSection::new()?;
    section.SetDataType(sol_type)?;
    section.SetData(&buffer_from_bytes(&uuid_le)?)?;
    advertisement.DataSections()?.Append(&section)?;

    publisher.Start()?;
    Ok(publisher)
}

fn uuid_to_le_bytes(uuid: u128) -> Vec<u8> {
    uuid.to_le_bytes().to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ancs_uuid_le_bytes_order() {
        // ANCS 7905F431-...-4B1E122D00D0
        let le = uuid_to_le_bytes(uuid::ANCS_SERVICE);
        assert_eq!(le.len(), 16);
        assert_eq!(le[0], 0xD0);
        assert_eq!(le[15], 0x79);
    }
}
