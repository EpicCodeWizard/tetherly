//! Command line. The `///` comments on clap items are the `--help` text.

use clap::{Parser, Subcommand};

#[derive(Parser, Debug)]
#[command(
    name = "hfpcli",
    about = "Hands-Free call control for iPhone over the PC's built-in Bluetooth",
    long_about = "Turns a Windows PC into a Bluetooth Hands-Free call controller for an iPhone: \
                  dial, answer, hang up, hold, merge, DTMF. Call audio stays on the phone."
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<TopSub>,

    /// Bonded/paired phone to use (default: last connected).
    #[arg(long, global = true)]
    pub device: Option<String>,

    /// Log level.
    #[arg(long, global = true, value_parser = ["error", "warn", "info", "debug", "trace"])]
    pub log: Option<String>,

    /// Echo every AT line (>> / <<) to the console (RFCOMM-AT).
    #[arg(long = "log-at", global = true)]
    pub log_at: bool,

    /// Built-in console under a supervisor: no prompt, and a single `ready`
    /// line on stdout once the phone is connected. Commands still come in on
    /// stdin; closing stdin exits.
    #[arg(long, global = true)]
    pub headless: bool,
}

/// Top-level subcommands.
#[derive(Subcommand, Debug, PartialEq, Eq)]
pub enum TopSub {
    /// Connect via the built-in stack, dial, and enter the console in-call.
    Dial {
        /// The number to dial.
        number: String,
    },
    /// Toggle the call over HFP: if a call is active, end it (AT+CHUP);
    /// otherwise redial the last number (AT+BLDN). One-shot: connects, acts,
    /// and exits, so it's easy to bind to a hotkey or button.
    Toggle,
    /// Connect via the built-in stack, print status, and exit.
    Status,
    /// Guide through pairing the iPhone in Windows Bluetooth settings.
    Pair,
    /// List phones Windows has paired that expose Hands-Free.
    Devices,
    /// Forget a device (removes our saved selection; Windows keeps the pairing).
    Forget {
        /// Address or name.
        addr: String,
    },
    /// Diagnose the built-in engine: enumerate, try RFCOMM-AT, print details.
    Diag,
    /// Connect and print the raw AG stream for a while (to observe incoming calls).
    Monitor {
        /// How many seconds to monitor (default 120).
        #[arg(long)]
        secs: Option<u64>,
        /// Auto-answer the first incoming call (send ATA), then hang up at the end.
        #[arg(long = "auto-answer")]
        auto_answer: bool,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn builtin_dial_is_top_level() {
        let cli = Cli::parse_from(["hfpcli", "dial", "+15551234567"]);
        assert_eq!(
            cli.command,
            Some(TopSub::Dial {
                number: "+15551234567".into()
            })
        );
    }

    #[test]
    fn toggle_is_top_level_builtin() {
        let cli = Cli::parse_from(["hfpcli", "toggle"]);
        assert_eq!(cli.command, Some(TopSub::Toggle));
    }

    #[test]
    fn no_dongle_or_audio_subcommands() {
        for argv in [&["hfpcli", "usb"][..], &["hfpcli", "audio"], &["hfpcli", "--advertise-audio"]] {
            assert!(Cli::try_parse_from(argv).is_err(), "{argv:?}");
        }
    }

    #[test]
    fn no_command_is_builtin_repl() {
        let cli = Cli::parse_from(["hfpcli"]);
        assert!(cli.command.is_none());
    }
}
