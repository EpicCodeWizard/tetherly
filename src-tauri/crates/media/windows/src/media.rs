//! Bring-up and teardown of the AMS media bridge: hub, recorder, logger, SMTC
//! thread and bench. Nothing leaves the process except the media flyout.

use crate::ams::client::{AmsHub, HubConfig};
use media_ios::settings::MediaSettings;

/// The toast icon cache as the flyout uses it (`notifications_windows::icons::IconCache`).
pub trait AppIcons: Send + Sync + 'static {
    fn fetch_enabled(&self) -> bool;
    /// App Store search by app name.
    fn search_bundle_id(&self, name: &str) -> Result<Option<String>, String>;
    fn resolve(&self, bundle: &str) -> Option<String>;
}

pub struct MediaRuntime {
    pub hub: AmsHub,
    latency_report: bool,
    smtc: Option<crate::smtc::SmtcHandle>,
}

impl MediaRuntime {
    /// Start everything media-related, or `None` when disabled.
    pub fn start(
        m: &MediaSettings,
        shutdown: tokio::sync::watch::Sender<bool>,
        icons: impl AppIcons,
    ) -> Option<Self> {
        if !m.enabled {
            return None;
        }
        let hub = AmsHub::new(HubConfig {
            conn_params: m.conn_params,
            ..Default::default()
        });
        if let Some(path) = &m.record {
            match crate::ams::record::Recorder::create(path, &hub) {
                Ok(()) => tracing::info!("recording AMS notifications to {}", path.display()),
                Err(e) => tracing::warn!("cannot record AMS to {}: {e}", path.display()),
            }
        }
        crate::ams::logger::spawn(hub.clone());
        if let Some(n) = m.bench {
            let h = hub.clone();
            tokio::spawn(async move {
                let cfg = crate::ams::bench::BenchConfig::new(n);
                tracing::info!("AMS bench: waiting for a player, then {n} TogglePlayPause echoes");
                match crate::ams::bench::run(&h, &cfg).await {
                    Ok(r) => logging::console::NOTIFICATIONS.err_text(&format!(
                        "\n{}",
                        crate::ams::bench::format_result(&h, &r)
                    )),
                    Err(e) => logging::console::NOTIFICATIONS.err_text(&format!(
                        "\nAMS bench failed: {e}"
                    )),
                }
                let _ = shutdown.send(true);
            });
        }
        // AMS gives only the player's name: map it to a bundle id via ANCS, else
        // an App Store search, then reuse the toast icon cache
        let (h, ic) = (hub.clone(), icons);
        let resolver: crate::smtc::IconResolver = std::sync::Arc::new(move |name: &str| {
            let bundle = h.bundle_for_app(name).or_else(|| {
                if !ic.fetch_enabled() {
                    return None;
                }
                ic.search_bundle_id(name).unwrap_or_else(|e| {
                    tracing::debug!("App Store search for {name:?} failed: {e}");
                    None
                })
            });
            let Some(bundle) = bundle else {
                tracing::info!("no app icon found for player {name:?}; using the apple icon");
                return None;
            };
            tracing::info!(player = name, bundle, "player app identified");
            ic.resolve(&bundle)
                .map(std::path::PathBuf::from)
                .filter(|p| p.is_file())
        });
        let smtc = crate::smtc::spawn(
            hub.clone(),
            crate::smtc::SmtcOptions {
                seek: m.seek,
                icon: Some(resolver),
            },
        );
        Some(MediaRuntime {
            hub,
            latency_report: m.latency_report,
            smtc,
        })
    }

    pub fn hub(&self) -> AmsHub {
        self.hub.clone()
    }

    pub fn stop(mut self) {
        if let Some(s) = self.smtc.take() {
            s.stop();
        }
        self.hub.shutdown();
        self.hub.join_workers(std::time::Duration::from_secs(3));
        if self.latency_report {
            logging::console::NOTIFICATIONS.err_text(&format!(
                "\nAMS latency report\n{}\nAMS counters: {:?}",
                self.hub.latency().format_report(),
                self.hub.metrics()
            ));
        }
    }
}
