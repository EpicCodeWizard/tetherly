//! Config file and the resolved `Settings` the app runs on.
//! Precedence: built-in defaults < config file < CLI flags.

use crate::cli::Cli;
use crate::error::{AppError, AppResult};
use serde::Deserialize;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct FilterConfig {
    pub allow_app: Vec<String>,
    pub deny_app: Vec<String>,
    pub allow_category: Vec<String>,
    pub deny_category: Vec<String>,
}

/// All fields optional so a partial file is valid.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ConfigFile {
    pub json: Option<bool>,
    pub replay: Option<bool>,
    pub quiet_modify: Option<bool>,
    pub dismiss_sends_negative: Option<bool>,
    pub show_silent: Option<bool>,
    pub max_title_len: Option<u16>,
    pub max_subtitle_len: Option<u16>,
    pub max_message_len: Option<u16>,
    pub redact: Option<bool>,
    pub icon_map: Option<PathBuf>,
    pub fetch_icons: Option<bool>,
    /// percent of the icon's shorter side, 0 square, 50 circle
    pub icon_corner_percent: Option<u8>,
    pub group_by_app: Option<bool>,
    /// 0 info, 1 debug, 2+ trace
    pub verbose: Option<u8>,
    pub media: Option<bool>,
    /// toasts only; ANCS stays subscribed
    pub notifications: Option<bool>,
    pub seek: Option<bool>,
    /// "always" | "playing" | "off"
    pub conn_params: Option<String>,
    pub latency_report: Option<bool>,
    pub icon_wait_ms: Option<u32>,
    /// "toast" | "overlay"
    pub presenter: Option<String>,
    pub overlay_timeout_ms: Option<u32>,
    pub overlay_over_fullscreen: Option<bool>,
    pub overlay_click_through: Option<bool>,
    pub app_name_cache: Option<bool>,
    pub filter: FilterConfig,
}

pub use media_ios::settings::MediaSettings;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Presenter {
    #[default]
    Toast,
    /// our own topmost popup, no animation
    Overlay,
}

impl Presenter {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "toast" => Some(Presenter::Toast),
            "overlay" => Some(Presenter::Overlay),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OverlaySettings {
    pub timeout_ms: u32,
    pub over_fullscreen: bool,
    pub click_through: bool,
}

impl Default for OverlaySettings {
    fn default() -> Self {
        OverlaySettings {
            timeout_ms: 5000,
            over_fullscreen: false,
            click_through: false,
        }
    }
}

/// No `Option`s here, so downstream code never re-derives precedence.
#[derive(Debug, Clone)]
pub struct Settings {
    pub json: bool,
    pub replay: bool,
    pub quiet_modify: bool,
    pub dismiss_sends_negative: bool,
    pub show_silent: bool,
    pub redact: bool,
    pub max_title_len: u16,
    pub max_subtitle_len: u16,
    pub max_message_len: u16,
    pub icon_map_path: PathBuf,
    pub fetch_icons: bool,
    /// 0..=50 percent of the icon's shorter side
    pub icon_corner_percent: u8,
    pub group_by_app: bool,
    pub allow_app: Vec<String>,
    pub deny_app: Vec<String>,
    pub allow_category: Vec<String>,
    pub deny_category: Vec<String>,
    pub verbose: u8,
    pub notifications: bool,
    pub media: MediaSettings,
    /// how long `IconCache::resolve` waits on a first-time fetch, 0 never
    pub icon_wait_ms: u32,
    pub presenter: Presenter,
    pub overlay: OverlaySettings,
    pub app_name_cache: bool,
}

impl Settings {
    /// Clap can't tell an absent `bool` flag from `false`, so a plain bool is
    /// on when either the flag or the file sets it.
    pub fn resolve(cli: &Cli, file: &ConfigFile) -> Self {
        let bool_or = |cli_val: bool, file_val: Option<bool>| cli_val || file_val.unwrap_or(false);

        // file entries first, then CLI, deduplicated
        let merge = |file_list: &[String], cli_list: &[String]| -> Vec<String> {
            let mut out: Vec<String> = Vec::new();
            for s in file_list.iter().chain(cli_list.iter()) {
                if !out.iter().any(|e| e == s) {
                    out.push(s.clone());
                }
            }
            out
        };

        let icon_map_path = cli
            .icon_map
            .clone()
            .or_else(|| file.icon_map.clone())
            .unwrap_or_else(|| PathBuf::from("app-icons.json"));
        let fetch_icons = !cli.no_icon_fetch && file.fetch_icons.unwrap_or(true);
        // clamp at a full circle so a bad value can't distort the mask
        let icon_corner_percent = cli
            .icon_corner_percent
            .or(file.icon_corner_percent)
            .unwrap_or(18)
            .min(50);

        Settings {
            json: bool_or(cli.json, file.json),
            replay: bool_or(cli.replay, file.replay),
            quiet_modify: bool_or(cli.quiet_modify, file.quiet_modify),
            dismiss_sends_negative: bool_or(cli.dismiss_negative, file.dismiss_sends_negative),
            show_silent: bool_or(cli.show_silent, file.show_silent),
            redact: bool_or(cli.redact, file.redact),
            max_title_len: cli.max_title_len.or(file.max_title_len).unwrap_or(255),
            max_subtitle_len: cli
                .max_subtitle_len
                .or(file.max_subtitle_len)
                .unwrap_or(255),
            max_message_len: cli.max_message_len.or(file.max_message_len).unwrap_or(4096),
            icon_map_path,
            fetch_icons,
            icon_corner_percent,
            group_by_app: bool_or(cli.group_by_app, file.group_by_app),
            allow_app: merge(&file.filter.allow_app, &cli.allow_app),
            deny_app: merge(&file.filter.deny_app, &cli.deny_app),
            allow_category: merge(&file.filter.allow_category, &cli.allow_category),
            deny_category: merge(&file.filter.deny_category, &cli.deny_category),
            verbose: if cli.verbose > 0 {
                cli.verbose
            } else {
                file.verbose.unwrap_or(0)
            },
            notifications: !cli.no_notifications && file.notifications.unwrap_or(true),
            media: Self::resolve_media(cli, file),
            icon_wait_ms: cli
                .icon_wait_ms
                .or(file.icon_wait_ms)
                .unwrap_or(DEFAULT_FETCH_WAIT_MS),
            presenter: cli
                .presenter
                .as_deref()
                .or(file.presenter.as_deref())
                .map(|s| {
                    Presenter::parse(s).unwrap_or_else(|| {
                        tracing::warn!("unknown presenter {s:?}; using toast");
                        Presenter::Toast
                    })
                })
                .unwrap_or_default(),
            overlay: OverlaySettings {
                timeout_ms: cli
                    .overlay_timeout_ms
                    .or(file.overlay_timeout_ms)
                    .unwrap_or(5000)
                    .clamp(500, 120_000),
                over_fullscreen: bool_or(cli.overlay_over_fullscreen, file.overlay_over_fullscreen),
                click_through: bool_or(cli.overlay_click_through, file.overlay_click_through),
            },
            app_name_cache: !cli.no_app_name_cache && file.app_name_cache.unwrap_or(true),
        }
    }

    fn resolve_media(cli: &Cli, file: &ConfigFile) -> MediaSettings {
        use bluetooth::ancs::ams_link::ConnParamPolicy;
        let d = MediaSettings::default();
        let conn_params = cli
            .conn_params
            .as_deref()
            .or(file.conn_params.as_deref())
            .map(|s| {
                ConnParamPolicy::parse(s).unwrap_or_else(|| {
                    tracing::warn!("unknown conn_params {s:?}; using always");
                    ConnParamPolicy::Always
                })
            })
            .unwrap_or(d.conn_params);
        MediaSettings {
            enabled: !cli.no_media && file.media.unwrap_or(true),
            seek: !cli.no_seek && file.seek.unwrap_or(true),
            conn_params,
            latency_report: cli.latency_report || file.latency_report.unwrap_or(false),
            record: cli.ams_record.clone(),
            bench: cli.ams_bench,
        }
    }

    pub fn attribute_limits(&self) -> crate::ancs::AttributeLimits {
        crate::ancs::AttributeLimits {
            title: self.max_title_len,
            subtitle: self.max_subtitle_len,
            message: self.max_message_len,
        }
    }

    pub fn log_level(&self) -> &'static str {
        match self.verbose {
            // libraries (HTTP, TLS) stay at info so -v is readable; the old ancs_bridge target is
            // now these crates (`bluetooth` for the link, its shared COM, device and link code)
            0 => "info",
            1 => "info,bluetooth=debug,notifications_ios=debug,notifications_windows=debug,media_ios=debug,media_windows=debug",
            _ => "info,bluetooth=trace,notifications_ios=trace,notifications_windows=trace,media_ios=trace,media_windows=trace",
        }
    }
}

/// How long the first toast from a new app waits for its icon (`icon_wait_ms`).
/// `notifications_windows::icons` re-exports it.
pub const DEFAULT_FETCH_WAIT_MS: u32 = 5000;

pub fn default_config_path() -> PathBuf {
    let base = std::env::var("APPDATA").unwrap_or_else(|_| ".".to_string());
    Path::new(&base).join("ancs-bridge").join("config.toml")
}

/// A missing file is an error only when `--config` named it.
pub fn load(cli: &Cli) -> AppResult<ConfigFile> {
    let (path, explicit) = match &cli.config {
        Some(p) => (p.clone(), true),
        None => (default_config_path(), false),
    };

    match std::fs::read_to_string(&path) {
        Ok(text) => toml::from_str::<ConfigFile>(&text)
            .map_err(|e| AppError::Config(format!("failed to parse {}: {e}", path.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if explicit {
                Err(AppError::Config(format!(
                    "config file not found: {}",
                    path.display()
                )))
            } else {
                Ok(ConfigFile::default())
            }
        }
        Err(e) => Err(AppError::Config(format!(
            "failed to read {}: {e}",
            path.display()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn cli_from(args: &[&str]) -> Cli {
        let mut v = vec!["ancs-bridge"];
        v.extend_from_slice(args);
        Cli::parse_from(v)
    }

    #[test]
    fn parses_example_config() {
        let toml = r#"
dismiss_sends_negative = true
max_message_len = 8192

[filter]
deny_app = ["com.burbn.instagram"]
"#;
        let cfg: ConfigFile = toml::from_str(toml).unwrap();
        assert_eq!(cfg.dismiss_sends_negative, Some(true));
        assert_eq!(cfg.max_message_len, Some(8192));
        assert_eq!(cfg.filter.deny_app, vec!["com.burbn.instagram"]);
    }

    #[test]
    fn shipped_example_config_parses() {
        // deny_unknown_fields: every uncommented key must be known
        let text = include_str!("../../windows/config.example.toml");
        let cfg: ConfigFile =
            toml::from_str(text).expect("config.example.toml must parse against ConfigFile");
        assert_eq!(cfg.dismiss_sends_negative, Some(true));
        assert_eq!(cfg.max_message_len, Some(8192));
        assert_eq!(cfg.filter.deny_app, vec!["com.burbn.instagram"]);
    }

    #[test]
    fn icon_defaults_and_fetch_toggle() {
        let s = Settings::resolve(&cli_from(&[]), &ConfigFile::default());
        assert_eq!(s.icon_map_path, std::path::PathBuf::from("app-icons.json"));
        assert!(s.fetch_icons);
        assert!(
            !Settings::resolve(&cli_from(&["--no-icon-fetch"]), &ConfigFile::default()).fetch_icons
        );
        let s = Settings::resolve(
            &cli_from(&["--icon-map", "C:/x/map.json"]),
            &ConfigFile::default(),
        );
        assert_eq!(s.icon_map_path, std::path::PathBuf::from("C:/x/map.json"));
    }

    #[test]
    fn verbosity_resolves_cli_over_file() {
        let file = ConfigFile {
            verbose: Some(1),
            ..Default::default()
        };
        assert_eq!(
            Settings::resolve(&cli_from(&[]), &file).log_level(),
            "info,bluetooth=debug,notifications_ios=debug,notifications_windows=debug,media_ios=debug,media_windows=debug"
        );
        assert_eq!(
            Settings::resolve(&cli_from(&["-vv"]), &file).log_level(),
            "info,bluetooth=trace,notifications_ios=trace,notifications_windows=trace,media_ios=trace,media_windows=trace"
        );
        assert_eq!(
            Settings::resolve(&cli_from(&[]), &ConfigFile::default()).log_level(),
            "info"
        );
    }

    #[test]
    fn all_bool_flags_resolve_from_file() {
        let file = ConfigFile {
            json: Some(true),
            replay: Some(true),
            quiet_modify: Some(true),
            dismiss_sends_negative: Some(true),
            show_silent: Some(true),
            redact: Some(true),
            ..Default::default()
        };
        let s = Settings::resolve(&cli_from(&[]), &file);
        assert!(
            s.json
                && s.replay
                && s.quiet_modify
                && s.dismiss_sends_negative
                && s.show_silent
                && s.redact
        );
    }

    #[test]
    fn cli_overrides_file() {
        let file = ConfigFile {
            max_message_len: Some(8192),
            ..Default::default()
        };
        let cli = cli_from(&["--max-message-len", "1024"]);
        let s = Settings::resolve(&cli, &file);
        assert_eq!(s.max_message_len, 1024);
    }

    #[test]
    fn file_value_used_when_flag_absent() {
        let file = ConfigFile {
            dismiss_sends_negative: Some(true),
            ..Default::default()
        };
        let cli = cli_from(&[]);
        let s = Settings::resolve(&cli, &file);
        assert!(s.dismiss_sends_negative);
    }

    #[test]
    fn filters_merge_file_and_cli() {
        let file = ConfigFile {
            filter: FilterConfig {
                deny_app: vec!["com.a".into()],
                ..Default::default()
            },
            ..Default::default()
        };
        let cli = cli_from(&["--deny-app", "com.b"]);
        let s = Settings::resolve(&cli, &file);
        assert_eq!(s.deny_app, vec!["com.a", "com.b"]);
    }

    #[test]
    fn latency_options_resolve() {
        let s = Settings::resolve(&cli_from(&[]), &ConfigFile::default());
        assert_eq!(s.icon_wait_ms, 5000);
        assert_eq!(s.presenter, Presenter::Toast);
        assert_eq!(s.overlay, OverlaySettings::default());
        assert!(s.app_name_cache);
        assert!(
            !Settings::resolve(&cli_from(&["--no-app-name-cache"]), &ConfigFile::default())
                .app_name_cache
        );
        let file = ConfigFile {
            presenter: Some("overlay".into()),
            icon_wait_ms: Some(3000),
            overlay_timeout_ms: Some(10),
            overlay_over_fullscreen: Some(true),
            ..Default::default()
        };
        let s = Settings::resolve(&cli_from(&[]), &file);
        assert_eq!(s.presenter, Presenter::Overlay);
        assert_eq!(s.icon_wait_ms, 3000);
        assert_eq!(s.overlay.timeout_ms, 500);
        assert!(s.overlay.over_fullscreen && !s.overlay.click_through);
        let s = Settings::resolve(
            &cli_from(&[
                "--presenter",
                "toast",
                "--icon-wait-ms",
                "5",
                "--overlay-click-through",
            ]),
            &file,
        );
        assert_eq!(s.presenter, Presenter::Toast);
        assert_eq!(s.icon_wait_ms, 5);
        assert!(s.overlay.click_through);
        let s = Settings::resolve(&cli_from(&["--presenter", "bogus"]), &ConfigFile::default());
        assert_eq!(s.presenter, Presenter::Toast);
    }

    #[test]
    fn media_settings_resolve() {
        use bluetooth::ancs::ams_link::ConnParamPolicy;
        let s = Settings::resolve(&cli_from(&[]), &ConfigFile::default());
        assert!(s.media.enabled);
        assert!(s.media.seek);
        assert_eq!(s.media.conn_params, ConnParamPolicy::Always);
        let s = Settings::resolve(
            &cli_from(&["--conn-params", "playing"]),
            &ConfigFile::default(),
        );
        assert_eq!(s.media.conn_params, ConnParamPolicy::WhilePlaying);
        let file = ConfigFile {
            conn_params: Some("always".into()),
            ..Default::default()
        };
        let s = Settings::resolve(&cli_from(&["--conn-params", "off"]), &file);
        assert_eq!(s.media.conn_params, ConnParamPolicy::Off);
        let s = Settings::resolve(&cli_from(&[]), &file);
        assert_eq!(s.media.conn_params, ConnParamPolicy::Always);
        let s = Settings::resolve(&cli_from(&["--no-media"]), &file);
        assert!(!s.media.enabled);
        assert!(s.notifications);
        let s = Settings::resolve(&cli_from(&["--no-seek"]), &file);
        assert!(!s.media.seek);
    }
}
