//! This PC's side of a settings window (`usePcSettings`): the settings file through
//! `av_settings_get` / `av_settings_set`, and whether the hardware device is set up. Shared by the
//! preview (its status reads the hardware device) and the settings list.

use gpui_kit::*;
use serde_json::Value;
use tetherly_core::avsettings;

use super::AvKind;
use super::model::{HwDevice, PcAnswer};
use crate::core;
use crate::core::types::mirror;

pub struct PcState {
    kind: AvKind,
    pub settings: Option<Value>,
    pub hw: Option<HwDevice>,
    pub error: Option<String>,
    /// A change restarted the running row; cleared once it runs again.
    pub restarting: bool,
}

impl PcState {
    pub fn new(kind: AvKind, cx: &mut Context<Self>) -> Self {
        let mut s = PcState { kind, settings: None, hw: None, error: None, restarting: false };
        s.reload(cx);
        s
    }

    pub fn which(&self) -> Option<&str> {
        let key = if self.kind == AvKind::Camera { "cams" } else { "mics" };
        self.settings.as_ref().and_then(|s| s.get(key)).and_then(Value::as_str)
    }

    pub fn reload(&mut self, cx: &mut Context<Self>) {
        let feature = self.kind.feature().to_string();
        cx.spawn(async move |this, cx| {
            let r = core::call_async(move |_, host| async move { avsettings::av_settings_get(&host, feature).await.and_then(|a| mirror::<PcAnswer, _>(&a)) }).await;
            let _ = this.update(cx, |s, cx| {
                match r {
                    Ok(a) => {
                        let hw = a.hw;
                        if s.settings.as_ref() != Some(&a.settings) || s.hw != hw {
                            s.settings = Some(a.settings);
                            s.hw = hw;
                            cx.notify();
                        }
                    }
                    Err(e) => {
                        s.error = Some(e);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub fn set(&mut self, key: &str, value: Value, cx: &mut Context<Self>) {
        if self.error.take().is_some() {
            cx.notify();
        }
        let feature = self.kind.feature().to_string();
        let key = key.to_string();
        cx.spawn(async move |this, cx| {
            let r = core::call_async(move |_, host| async move { avsettings::av_settings_set(&host, feature, key, value).await.and_then(|a| mirror::<PcAnswer, _>(&a)) }).await;
            let _ = this.update(cx, |s, cx| {
                match r {
                    Ok(a) => {
                        s.settings = Some(a.settings);
                        if a.live {
                            s.restarting = true;
                        }
                    }
                    Err(e) => s.error = Some(e),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn done_restarting(&mut self, cx: &mut Context<Self>) {
        if self.restarting {
            self.restarting = false;
            cx.notify();
        }
    }
}
