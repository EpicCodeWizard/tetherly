//! Plain-text pairing steps shown while no iPhone is bonded. No QR code: iOS has
//! no scan-to-pair for Bluetooth accessories.

pub fn render(advertised_name: &str) -> String {
    let mut out = String::new();
    out.push('\n');
    out.push_str("  ┌─ Pair your iPhone ───────────────────────────────┐\n");
    out.push('\n');
    out.push_str("  No iPhone is bonded yet. To pair (a few taps on the phone):\n");
    out.push_str("    1. On the iPhone open Settings > Bluetooth.\n");
    out.push_str(&format!(
        "    2. Tap \"{advertised_name}\" under Other Devices.\n"
    ));
    out.push_str("    3. When a 6-digit code appears here, confirm it matches and\n");
    out.push_str("       allow notification sharing on the phone.\n");
    out.push('\n');
    out.push_str("  Already bonded via Settings? Just keep this running: it will\n");
    out.push_str("  connect automatically as soon as the iPhone is in range.\n");
    out.push('\n');
    out.push_str("  Waiting for the iPhone…  (Ctrl+C to quit)\n");
    out.push_str("  └──────────────────────────────────────────────────┘\n");
    out
}

/// Stderr, so stdout stays pure NDJSON under `--json`.
pub fn print(advertised_name: &str) {
    let text = render(advertised_name);
    crate::console::err_text(text.strip_suffix('\n').unwrap_or(&text));
}

/// The 6-digit confirmation prompt for the ConfirmPinMatch ceremony.
pub fn render_pin_prompt(pin: &str) -> String {
    format!(
        "\n  ╔═══════════════════════════════╗\n  \
         ║   Pairing code:  {pin:<12}  ║\n  \
         ╚═══════════════════════════════╝\n  \
         Does this match the code on your iPhone? [y/N] "
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_includes_name_and_steps() {
        let s = render("ancs-bridge");
        assert!(s.contains("ancs-bridge"));
        assert!(s.contains("Settings > Bluetooth"));
        assert!(s.to_lowercase().contains("automatically"));
    }

    #[test]
    fn pin_prompt_shows_code() {
        let s = render_pin_prompt("123456");
        assert!(s.contains("123456"));
    }
}
