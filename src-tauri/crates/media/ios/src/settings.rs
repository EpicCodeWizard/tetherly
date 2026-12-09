//! The media part of the resolved settings (`notifications_ios::config::Settings::media`).

use crate::ams::client::ConnParamPolicy;
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct MediaSettings {
    pub enabled: bool,
    pub seek: bool,
    pub conn_params: ConnParamPolicy,
    pub latency_report: bool,
    pub record: Option<PathBuf>,
    pub bench: Option<u32>,
}

impl Default for MediaSettings {
    fn default() -> Self {
        MediaSettings {
            enabled: true,
            seek: true,
            conn_params: ConnParamPolicy::Always,
            latency_report: false,
            record: None,
            bench: None,
        }
    }
}
