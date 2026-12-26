//! The state several windows read, kept current from core's events: one entity for the process.
//! A view reads it with `store::get(cx).read(cx)` and redraws on change with
//! `cx.observe(&store::get(cx), |_, _, cx| cx.notify())`. Window-specific state (photos, phone
//! lists, pairing progress) stays in that window's own entities.
//!
//! Load order: subscribe first, then fetch, so nothing sent meanwhile is lost.

use std::collections::HashMap;

use gpui_kit::{App, AppContext, Context, Entity, Global};

use super::bus::{self, Sub};
use super::types::{Cards, DataLinkBatch, DataLinkStatus, Feature, Gate, IdentityView, StateChange, StateName, mirror};

#[derive(Default)]
pub struct Store {
    /// `list_features`, gates replaced by `features://gate`.
    pub features: Vec<Feature>,
    /// Each row's state, from `feature-state`.
    pub states: HashMap<String, StateName>,
    pub cards: Option<Cards>,
    /// `ui://windows`: the labels of the open feature windows.
    pub open: Vec<String>,
    /// The phone's display name (`ui://identity`), None when none is known.
    pub name: Option<String>,
    /// The data link's status (`datalink://batch`, `datalink_status`).
    pub link: Option<DataLinkStatus>,
    /// The first load finished (the main window may say ui_ready).
    pub loaded: bool,
    /// Bumped by every status a batch brings; a fetch answer older than one seen is dropped.
    link_version: u64,
    _subs: Vec<Sub>,
}

struct StoreGlobal(Entity<Store>);
impl Global for StoreGlobal {}

pub fn get(cx: &App) -> Entity<Store> {
    cx.global::<StoreGlobal>().0.clone()
}

impl Store {
    pub fn state(&self, row: &str) -> StateName {
        self.states.get(row).copied().unwrap_or_default()
    }

    pub fn feature(&self, feature: &str) -> Option<&Feature> {
        self.features.iter().find(|f| f.feature == feature)
    }

    pub fn row(&self, id: &str) -> Option<&Feature> {
        self.features.iter().find(|f| f.id == id)
    }

    /// An authenticated Bluetooth session with the phone, on any gate.
    pub fn phone_bt(&self) -> bool {
        self.features.iter().any(|f| f.link.as_ref().is_some_and(|g| g.phone_bt))
    }

    /// The iPhone is on the cable.
    pub fn phone_wired(&self) -> bool {
        self.features.iter().any(|f| f.link.as_ref().is_some_and(|g| g.phone_wired))
    }

    pub fn link_up(&self) -> bool {
        self.link.as_ref().is_some_and(|l| l.link_up())
    }

    pub fn window_open(&self, label: &str) -> bool {
        self.open.iter().any(|l| l == label)
    }

    fn apply_gates(&mut self, gates: Vec<Gate>) {
        let by: HashMap<String, Gate> = gates.into_iter().map(|g| (g.feature.clone(), g)).collect();
        for f in &mut self.features {
            if let Some(g) = by.get(&f.feature) {
                f.link = Some(g.clone());
            }
        }
    }
}

/// Once, before the first window (views may read it while the host starts).
pub fn init(cx: &mut App) {
    let store = cx.new(|_| Store::default());
    cx.set_global(StoreGlobal(store.clone()));
    store.update(cx, |s, cx| {
        let e = cx.entity();
        s._subs = vec![
            bus::on_entity(&e, "feature-state", |s: &mut Store, c: StateChange, cx| {
                if s.states.get(&c.id) != Some(&c.state) {
                    s.states.insert(c.id, c.state);
                    cx.notify();
                }
            }),
            bus::on_entity(&e, "features://gate", |s: &mut Store, g: Vec<Gate>, cx| {
                s.apply_gates(g);
                cx.notify();
            }),
            bus::on_entity(&e, "ui://cards", |s: &mut Store, c: Cards, cx| {
                s.cards = Some(c);
                cx.notify();
            }),
            bus::on_entity(&e, "ui://windows", |s: &mut Store, w: Vec<String>, cx| {
                s.open = w;
                cx.notify();
            }),
            bus::on_entity(&e, "ui://identity", |s: &mut Store, id: IdentityView, cx| {
                s.name = id.display.filter(|n| !n.is_empty());
                cx.notify();
            }),
            bus::on_entity(&e, "datalink://batch", |s: &mut Store, b: DataLinkBatch, cx| {
                if let Some(status) = b.status {
                    s.link_version += 1;
                    s.link = Some(status);
                    cx.notify();
                }
            }),
        ];
    });
}

/// Once the host exists: the first values.
pub fn load(cx: &mut App) {
    get(cx).update(cx, |s, cx| fetch(s.link_version, cx));
}

/// The first values, off the UI thread.
fn fetch(version: u64, cx: &mut Context<Store>) {
    cx.spawn(async move |this, cx| {
        let got = super::call(|host| {
            let features: Vec<Feature> = mirror(&tetherly_core::app::list_features(host)).unwrap_or_default();
            let cards: Option<Cards> = mirror(&tetherly_core::uiwin::cards_get()).ok();
            let open = tetherly_core::uiwin::windows_open();
            let id: Option<IdentityView> = mirror(&tetherly_core::uiwin::phone_identity(host)).ok();
            let link: Option<DataLinkStatus> = mirror(&tetherly_core::datalinkcmds::datalink_status()).ok();
            (features, cards, open, id, link)
        })
        .await;
        let _ = this.update(cx, |s, cx| {
            match got {
                Ok((features, cards, open, id, link)) => {
                    s.states = features.iter().map(|f| (f.id.clone(), f.status.state)).collect();
                    s.features = features;
                    if s.cards.is_none() {
                        s.cards = cards;
                    }
                    s.open = open;
                    if let Some(name) = id.and_then(|i| i.display).filter(|n| !n.is_empty()) {
                        s.name = Some(name);
                    }
                    // a batch's status that came in meanwhile is newer
                    if s.link_version == version {
                        s.link = link;
                    }
                }
                Err(e) => eprintln!("store: {e}"),
            }
            s.loaded = true;
            cx.notify();
        });
    })
    .detach();
}
