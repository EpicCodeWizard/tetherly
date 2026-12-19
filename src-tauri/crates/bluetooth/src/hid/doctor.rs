//! `blehid doctor`: adapter, radios, advertising smoke test, bonds, report map size.
//! `report` gathers; `render_*` format what the exe prints.

use std::fmt::Write;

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

/// `doctor --dump-report-map`, human or JSON, without the final newline.
pub fn render_report_map(map: &[u8], json: bool) -> String {
    if json {
        let hex: Vec<String> = map.iter().map(|b| format!("{b:02x}")).collect();
        format!("{}\n", serde_json::json!({ "report_map": hex }))
    } else {
        format!("HID Report Map ({} bytes):\n{}", map.len(), report_map::hex_dump(map))
    }
}

/// The `--json` output, one line.
pub fn render_json(r: &DoctorReport) -> String {
    let adapter_json = match &r.adapter {
        Ok(a) => serde_json::json!({
            "name": a.name,
            "address": a.address,
            "peripheral_supported": a.peripheral_supported,
            "central_supported": a.central_supported,
            "low_energy_supported": a.low_energy_supported,
            "powered_on": a.powered_on,
        }),
        Err(e) => serde_json::json!({ "error": e }),
    };
    let targets_json: Vec<_> = r
        .targets
        .iter()
        .map(|t| {
            serde_json::json!({
                "name": t.name,
                "address": t.address,
                "bonded": t.bonded,
                "connected": t.connected,
            })
        })
        .collect();
    serde_json::json!({
        "adapter": adapter_json,
        "radios": r.radios,
        "advertising_test": r.advertising_test.as_ref().map(|_| "ok".to_string())
            .unwrap_or_else(|e| e.clone()),
        "report_map_bytes": r.report_map_bytes,
        "targets": targets_json,
    })
    .to_string()
}

/// The human output, every line newline-terminated.
pub fn render_text(r: &DoctorReport) -> String {
    let mut o = String::new();
    let _ = writeln!(o, "blehid doctor\n=============\n");
    match &r.adapter {
        Ok(a) => {
            check(&mut o, a.powered_on, &format!("Adapter present & powered: {}", a.name));
            check(&mut o, a.low_energy_supported, "Bluetooth LE supported");
            check(
                &mut o,
                a.peripheral_supported,
                "LE Peripheral role supported (required to advertise as HID)",
            );
            let _ = writeln!(o, "    address: {}", a.address);
            let _ = writeln!(o, "    central role: {}", yesno(a.central_supported));
            if !a.peripheral_supported {
                let _ = writeln!(
                    o,
                    "\n    \u{2717} This adapter cannot advertise in the peripheral role.\n\
                     \u{2192} Use an external USB BLE dongle whose radio supports the peripheral\n\
                     role (many CSR8510 / recent Realtek / Intel USB adapters do). Built-in\n\
                     adapters that only support the central role cannot host HOGP."
                );
            }
        }
        Err(e) => check(&mut o, false, &format!("Adapter: {e}")),
    }

    let _ = writeln!(o, "\nRadios:");
    for radio in &r.radios {
        let _ = writeln!(o, "    - {radio}");
    }

    match &r.advertising_test {
        Ok(()) => check(&mut o, true, "Advertising smoke test (stood up GATT server + advertised)"),
        Err(e) => check(&mut o, false, &format!("Advertising smoke test failed: {e}")),
    }

    let _ = writeln!(o, "\nBonded / connected targets ({}):", r.targets.len());
    if r.targets.is_empty() {
        let _ = writeln!(o, "    (none yet: pair from the target's Bluetooth settings)");
    }
    for t in &r.targets {
        let _ = writeln!(
            o,
            "    - {:<24} {}   {}{}",
            t.name,
            t.address,
            if t.bonded { "bonded" } else { "not bonded" },
            if t.connected { ", connected" } else { "" },
        );
    }

    let _ = writeln!(
        o,
        "\nReport map: {} bytes (run `blehid doctor --dump-report-map` to view)",
        r.report_map_bytes
    );

    let _ = writeln!(o, "\nPermissions / limitations:");
    let _ = writeln!(o, "    - Runs in user mode; no admin required for the default path.");
    let _ = writeln!(o, "    - Cannot capture the local Secure Attention Sequence (Ctrl+Alt+Del),");
    let _ = writeln!(o, "      the UAC secure desktop, or the lock screen.");
    let _ = writeln!(o, "    - Input to elevated windows may not be suppressible unless blehid is elevated.");
    o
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

fn check(o: &mut String, ok: bool, msg: &str) {
    let mark = if ok { "[\u{2713}]" } else { "[\u{2717}]" };
    let _ = writeln!(o, "{mark} {msg}");
}

fn yesno(b: bool) -> &'static str {
    if b {
        "yes"
    } else {
        "no"
    }
}
