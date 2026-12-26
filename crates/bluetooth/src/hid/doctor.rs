//! Doctor: adapter, radios, advertising smoke test, bonds, report map size.

use super::ble::{self, GattServer};
use super::report_map;
use super::{AdapterReport, DoctorReport, GattConfig, TargetInfo};

pub fn report(config: &GattConfig) -> DoctorReport {
    let map = report_map::build_for(config.consumer, config.hires_scroll, config.mouse);

    let adapter = ble::on_winrt(ble::get_adapter_info)
        .map(|a| AdapterReport {
            name: a.name.clone(),
            address: a.address_string(),
            peripheral_supported: a.peripheral_supported,
            central_supported: a.central_supported,
            low_energy_supported: a.low_energy_supported,
            powered_on: a.powered_on,
        })
        .map_err(|e| e.to_string());
    let radios = ble::on_winrt(|| Ok(crate::adapter::list_radios()?)).unwrap_or_default();
    let targets = ble::on_winrt(ble::targets::list_targets).unwrap_or_default();

    let advertising_test = advertising_smoke_test(config, &map);

    DoctorReport {
        adapter,
        radios,
        advertising_test,
        report_map_bytes: map.len(),
        targets: targets.iter().map(TargetInfo::from).collect(),
    }
}

fn advertising_smoke_test(config: &GattConfig, map: &[u8]) -> std::result::Result<(), String> {
    let config = config.clone();
    let map = map.to_vec();
    ble::on_winrt(move || {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let server = GattServer::start(&config, &map, tx, None)?;
        server.stop();
        Ok(())
    })
    .map_err(|e| e.to_string())
}

