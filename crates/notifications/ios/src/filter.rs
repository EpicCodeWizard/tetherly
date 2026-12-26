//! App and category filters for toasts, and popup flood control. Neither ever
//! suppresses logging.

use crate::config::Settings;
use crate::model::NotificationRecord;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// A non-empty allow-list wins; otherwise the deny-list blocks. App and category
/// are separate gates and both must pass.
#[derive(Debug, Clone)]
pub struct Filter {
    enabled: bool,
    allow_app: Vec<String>,
    deny_app: Vec<String>,
    allow_category: Vec<String>,
    deny_category: Vec<String>,
}

impl Filter {
    pub fn from_settings(s: &Settings) -> Self {
        Filter {
            enabled: s.notifications,
            allow_app: s.allow_app.clone(),
            deny_app: s.deny_app.clone(),
            allow_category: s.allow_category.iter().map(|c| c.to_lowercase()).collect(),
            deny_category: s.deny_category.iter().map(|c| c.to_lowercase()).collect(),
        }
    }

    fn app_passes(&self, app_id: &str) -> bool {
        if !self.allow_app.is_empty() {
            return self.allow_app.iter().any(|a| a == app_id);
        }
        !self.deny_app.iter().any(|a| a == app_id)
    }

    fn category_passes(&self, category: &str) -> bool {
        let category = category.to_lowercase();
        if !self.allow_category.is_empty() {
            return self.allow_category.contains(&category);
        }
        !self.deny_category.contains(&category)
    }

    pub fn allows(&self, rec: &NotificationRecord) -> bool {
        self.enabled && self.app_passes(&rec.app_id) && self.category_passes(&rec.category.name())
    }
}

/// At most `max` popups per rolling `window`; excess toasts still post, popup-suppressed.
#[derive(Debug)]
pub struct FloodControl {
    max: usize,
    window: Duration,
    recent: VecDeque<Instant>,
}

impl FloodControl {
    pub fn new() -> Self {
        FloodControl {
            max: 5,
            window: Duration::from_secs(10),
            recent: VecDeque::new(),
        }
    }

    #[cfg(test)]
    pub fn with_params(max: usize, window: Duration) -> Self {
        FloodControl {
            max,
            window,
            recent: VecDeque::new(),
        }
    }

    fn evict(&mut self, now: Instant) {
        while let Some(&front) = self.recent.front() {
            if now.duration_since(front) > self.window {
                self.recent.pop_front();
            } else {
                break;
            }
        }
    }

    /// A refused popup does not take a slot.
    pub fn allow_popup_at(&mut self, now: Instant) -> bool {
        self.evict(now);
        if self.recent.len() < self.max {
            self.recent.push_back(now);
            true
        } else {
            false
        }
    }

    pub fn allow_popup(&mut self) -> bool {
        self.allow_popup_at(Instant::now())
    }
}

impl Default for FloodControl {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ancs::NotificationSourceEvent;

    fn record(app_id: &str, category_byte: u8) -> NotificationRecord {
        let ev = NotificationSourceEvent::parse(&[0, 0, category_byte, 1, 1, 0, 0, 0]).unwrap();
        let mut r = NotificationRecord::from_source(&ev);
        r.app_id = app_id.to_string();
        r
    }

    fn settings() -> Settings {
        Settings {
            json: false,
            replay: false,
            quiet_modify: false,
            dismiss_sends_negative: false,
            show_silent: false,
            redact: false,
            max_title_len: 255,
            max_subtitle_len: 255,
            max_message_len: 4096,
            icon_map_path: std::path::PathBuf::from("app-icons.json"),
            fetch_icons: false,
            icon_corner_percent: 0,
            group_by_app: false,
            allow_app: vec![],
            deny_app: vec![],
            allow_category: vec![],
            deny_category: vec![],
            verbose: 0,
            notifications: true,
            media: Default::default(),
            icon_wait_ms: 0,
            presenter: Default::default(),
            overlay: Default::default(),
            app_name_cache: false,
        }
    }

    #[test]
    fn notifications_off_blocks_all() {
        let mut s = settings();
        s.notifications = false;
        assert!(!Filter::from_settings(&s).allows(&record("com.apple.MobileSMS", 4)));
    }

    #[test]
    fn deny_app_blocks() {
        let mut s = settings();
        s.deny_app = vec!["com.bad".into()];
        let f = Filter::from_settings(&s);
        assert!(!f.allows(&record("com.bad", 4)));
        assert!(f.allows(&record("com.good", 4)));
    }

    #[test]
    fn allow_app_wins_over_deny() {
        let mut s = settings();
        s.allow_app = vec!["com.only".into()];
        s.deny_app = vec!["com.only".into()];
        let f = Filter::from_settings(&s);
        assert!(f.allows(&record("com.only", 4)));
        assert!(!f.allows(&record("com.other", 4)));
    }

    #[test]
    fn category_filter_case_insensitive() {
        let mut s = settings();
        s.deny_category = vec!["SOCIAL".into()];
        let f = Filter::from_settings(&s);
        assert!(!f.allows(&record("com.x", 4)));
        assert!(f.allows(&record("com.x", 6)));
    }

    #[test]
    fn flood_control_caps_popups() {
        let start = Instant::now();
        let mut fc = FloodControl::with_params(2, Duration::from_secs(10));
        assert!(fc.allow_popup_at(start));
        assert!(fc.allow_popup_at(start));
        assert!(!fc.allow_popup_at(start));
        assert!(fc.allow_popup_at(start + Duration::from_secs(11)));
    }
}
