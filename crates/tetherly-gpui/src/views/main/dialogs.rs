//! The main window's dialogs (repair, Apple's service, Pair Bluetooth, the
//! speaker's AirPlay note, admin, a switch card's help), drawn with the shared `ui::Modal`.

use gpui_kit::prelude::*;
use gpui_kit::*;

use super::MainView;
use super::types::{AdminState, DriverView, Step};
use crate::core;
use crate::core::types::mirror;
use crate::i18n::{has, t, tf, tk};
use crate::theme;
use crate::ui::motion::{self, ease, ms};
use crate::ui::css::{self, Css};
use crate::ui::{Button, Icon, Look, Modal};

/// The three rows of setup that need Bluetooth (the steps Repair Bluetooth shows).
const BT_ROWS: [&str; 3] = ["pair", "notifications", "contacts"];

/// `adminItems`: one line per missing step (id, label, what it needs); an unknown id under its
/// own name.
pub fn admin_items(missing: &[String]) -> Vec<(String, SharedString, SharedString)> {
    let mut seen: Vec<&String> = Vec::new();
    missing
        .iter()
        .filter(|id| {
            if seen.contains(id) {
                false
            } else {
                seen.push(id);
                true
            }
        })
        .map(|id| {
            // setup ids are kebab case, en.json keys camel case
            let mut camel = String::new();
            let mut up = false;
            for c in id.chars() {
                if c == '-' {
                    up = true;
                } else if up {
                    camel.extend(c.to_uppercase());
                    up = false;
                } else {
                    camel.push(c);
                }
            }
            let label = format!("admin.items.{camel}.label");
            let needs = format!("admin.items.{camel}.needs");
            if has(&label) { (id.clone(), tk(&label), tk(&needs)) } else { (id.clone(), SharedString::from(id.clone()), SharedString::default()) }
        })
        .collect()
}

/// `adminNote`: why the step did not run, with the failed steps' messages.
fn admin_note(a: &AdminState) -> SharedString {
    let key = format!("admin.outcome.{}", if a.outcome.is_empty() { "ran" } else { &a.outcome });
    let why = if has(&key) { tk(&key) } else { t("admin.outcome.failed") };
    if a.detail.is_empty() { why } else { tf("admin.note", &[("why", &why), ("detail", &a.detail)]) }
}

/// The step's state on the right.
fn step_state_text(s: &Step) -> SharedString {
    if s.state == "needs" && s.detail.as_deref().is_some_and(|d| d.contains("this PC")) {
        return t("setup.stepState.needsYou");
    }
    if s.state == "skipped" && s.id == "file_access" {
        return t("setup.stepState.skippedFiles");
    }
    match s.state.as_str() {
        "running" => t("setup.stepState.running"),
        "done" => t("setup.stepState.done"),
        "needs" => t("setup.stepState.needs"),
        "skipped" => t("setup.stepState.skipped"),
        _ => t("setup.stepState.waiting"),
    }
}

impl MainView {
    pub(super) fn bt_rows(&self) -> Vec<Step> {
        if !self.bt_started {
            return Vec::new();
        }
        self.progress.as_ref().map(|p| p.steps.iter().filter(|s| BT_ROWS.contains(&s.id.as_str())).cloned().collect()).unwrap_or_default()
    }

    fn bt_flags(&self) -> (bool, bool, bool, bool) {
        let p = self.progress.as_ref();
        let running = self.bt_started && p.is_some_and(|p| p.running);
        let waiting = running && p.is_some_and(|p| p.repair_wait);
        let ok = self.bt_started && !running && p.is_some_and(|p| p.finished && p.ok);
        let failed = self.bt_started && !running && p.is_some_and(|p| p.finished && !p.ok);
        (running, waiting, ok, failed)
    }

    /// Closes the Repair Bluetooth dialog shortly after a run that worked (its checks show first).
    pub(super) fn bt_progress_changed(&mut self, cx: &mut Context<Self>) {
        let (_, _, ok, _) = self.bt_flags();
        if self.bt_dialog && ok && self.bt_close_task.is_none() {
            self.bt_close_task = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(std::time::Duration::from_millis(900)).await;
                let _ = this.update(cx, |this, cx| {
                    this.bt_dialog = false;
                    this.bt_close_task = None;
                    cx.notify();
                });
            }));
        }
    }

    fn bt_start(&mut self, cx: &mut Context<Self>) {
        self.bt_err = SharedString::default();
        self.bt_started = false;
        self.bt_close_task = None;
        self.run(
            cx,
            core::call(|_| tetherly_core::pairflow::pair_bluetooth_now(core::app().clone()).and_then(|p| mirror::<super::types::Progress, _>(&p))),
            |this, r, cx| {
                match r.and_then(|r| r) {
                    Ok(p) => {
                        this.progress = Some(p);
                        this.bt_started = true;
                        this.bt_progress_changed(cx);
                    }
                    Err(e) => this.bt_err = e.into(),
                }
                cx.notify();
            },
        );
        cx.notify();
    }

    fn bt_cancel(&mut self, cx: &mut Context<Self>) {
        let (running, ..) = self.bt_flags();
        if running {
            core::send(|_| tetherly_core::pairflow::pair_cancel());
        }
        self.bt_dialog = false;
        self.bt_close_task = None;
        cx.notify();
    }

    fn repair_confirm(&mut self, cx: &mut Context<Self>) {
        self.repair_busy = true;
        self.repair_err = SharedString::default();
        self.repair_prog = None;
        // on success the backend emits pair://needed, which opens setup
        self.run(cx, core::call_async(|app, _| tetherly_core::pairflow::pair_remove_iphone(app)), |this, r, cx| {
            match r {
                Ok(()) => this.repair = false,
                Err(e) => {
                    this.repair_err = e.into();
                    this.repair_busy = false;
                }
            }
            cx.notify();
        });
        cx.notify();
    }

    fn apple_run(&mut self, which: u8, cx: &mut Context<Self>) {
        self.apple_busy = true;
        self.apple_err = SharedString::default();
        self.run(
            cx,
            core::call_async(move |_, _| async move {
                let v = match which {
                    0 => tetherly_core::wired::usb_driver_continue().await,
                    1 => tetherly_core::wired::usb_driver_launch_app().await,
                    _ => tetherly_core::wired::usb_driver_install_app().await,
                };
                v.and_then(|v| mirror::<DriverView, _>(&v))
            }),
            |this, r, cx| {
                this.apple_busy = false;
                match r {
                    Ok(v) => this.set_driver(v, cx),
                    Err(e) => this.apple_err = e.into(),
                }
                cx.notify();
            },
        );
        cx.notify();
    }

    /// Every dialog that shows now, in stacking order.
    pub(super) fn dialogs(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let a = theme::theme(cx).app.clone();
        let mut out = Vec::new();
        // a dialog's text column: 440 (or the window less 48) less the padding
        let col = 440f32.min(f32::from(window.viewport_size().width) - 48.) - 40.;
        let err_el = |text: SharedString| css::block(12., 12. * 1.45, text).mt(px(12.)).text_color(a.red);
        let note_el = |text: SharedString| css::para(window, 12., 12. * 1.45, FontWeight::NORMAL, text, col).mt(px(12.)).text_color(a.fg);

        // Apple's usbmux is down and could not start in the background: stays until one works
        if let Some(view) = self.driver.clone().filter(|d| d.ask && !d.own_driver) {
            let waiting = self.apple_busy || view.busy;
            let body = format!(
                "{} {}",
                if view.store_app { t("main.appleService.bodyStoreApp") } else { t("main.appleService.bodyNoApp") },
                t("main.appleService.bodyOr")
            );
            let primary = if view.store_app {
                Button::new("apple-launch", if waiting { t("main.appleService.opening") } else { t("main.appleService.launch") })
                    .look(Look::ModalPrimary)
                    .disabled(waiting)
                    .on_click(cx.listener(|this, _, _, cx| this.apple_run(1, cx)))
            } else {
                Button::new("apple-install", t("main.appleService.install"))
                    .look(Look::ModalPrimary)
                    .disabled(self.apple_busy)
                    .on_click(cx.listener(|this, _, _, cx| this.apple_run(2, cx)))
            };
            out.push(
                Modal::new("apple-service", &self.f_apple)
                    .title(t("main.appleService.title"))
                    .body(body)
                    .persistent(true)
                    .when(!view.note.is_empty(), |m| m.child(note_el(view.note.clone().into())))
                    .when(!self.apple_err.is_empty(), |m| m.child(err_el(self.apple_err.clone())))
                    .action(
                        Button::new("apple-continue", t("main.appleService.continue"))
                            .disabled(waiting)
                            .tooltip(t("main.appleService.continueTip"))
                            .on_click(cx.listener(|this, _, _, cx| this.apple_run(0, cx))),
                    )
                    .action(primary)
                    .into_any_element(),
            );
        }

        // the admin step was declined, failed or is not available
        if let Some(admin) = self.admin.clone().filter(|a| a.modal()) {
            let items = admin_items(&admin.missing);
            let list = div().mt(px(10.)).pl(px(18.)).flex().flex_col().gap(px(4.)).children(items.into_iter().map(|(id, label, needs)| {
                let needs_text: SharedString = if needs.is_empty() { SharedString::default() } else { tf("admin.needs", &[("needs", &needs)]) };
                let full = format!("{label}{needs_text}");
                let styled = StyledText::new(full).with_highlights(vec![
                    (0..label.len(), HighlightStyle { color: Some(a.fg), font_weight: Some(FontWeight::SEMIBOLD), ..Default::default() }),
                    (label.len()..label.len() + needs_text.len(), HighlightStyle { color: Some(a.muted), ..Default::default() }),
                ]);
                div()
                    .id(SharedString::from(format!("admin-item-{id}")))
                    .relative()
                    .css_text(13., 13. * 1.45)
                    // the list's disc marker, drawn
                    .child(div().absolute().left(px(-12.)).top(px(7.)).size(px(4.)).rounded_full().bg(a.fg))
                    .child(styled)
            }));
            // nothing to set up: only the session's prompt, which saves a prompt per later step
            let (title, body) = if admin.needs() { (t("admin.title"), t("admin.intro")) } else { (t("admin.session.title"), t("admin.session.body")) };
            let busy = admin.busy;
            out.push(
                Modal::new("admin", &self.f_admin)
                    .title(title)
                    .body(body)
                    .when(admin.needs(), |m| m.child(list))
                    .when(!busy, |m| m.child(note_el(admin_note(&admin))))
                    .action(Button::new("admin-continue", t("admin.continueWithout")).on_click(cx.listener(|this, _, _, cx| this.dismiss_admin(cx))))
                    .action(
                        Button::new("admin-retry", if busy { t("admin.retrying") } else { t("admin.tryAgain") })
                            .look(Look::ModalPrimary)
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| this.retry_admin(cx))),
                    )
                    .on_close(cx.listener(|this, _, _, cx| this.dismiss_admin(cx)))
                    .into_any_element(),
            );
        }

        // the speaker went to AirPlay: the phone has to pick this PC, or use the cable
        if self.airplay_note {
            out.push(
                Modal::new("speaker-airplay", &self.f_airplay)
                    .title(t("main.speakerAirplay.title"))
                    .body(t("main.speakerAirplay.body"))
                    .action(Button::new("airplay-ok", t("main.speakerAirplay.ok")).look(Look::ModalPrimary).on_click(cx.listener(|this, _, _, cx| {
                        this.airplay_note = false;
                        cx.notify();
                    })))
                    .on_close(cx.listener(|this, _, _, cx| {
                        this.airplay_note = false;
                        cx.notify();
                    }))
                    .into_any_element(),
            );
        }

        if self.settings {
            out.extend(self.settings_dialogs(window, cx));
        }

        if self.bt_dialog {
            out.push(self.bt_dialog_el(cx));
        }

        // pairing a different iPhone removes this one from the PC first, so it asks
        if self.repair {
            let phone = self.phone();
            let pc = self.pc_name();
            let busy = self.repair_busy;
            let mut m = Modal::new("repair", &self.f_repair)
                .title(t("main.repairDialog.title"))
                .body(tf("main.repairDialog.body", &[("phone", &phone), ("pc", &pc)]))
                .persistent(busy);
            if busy {
                let (step, of, key) = self.repair_prog.as_ref().map(|p| (p.step, p.of.max(1), p.key.clone())).unwrap_or((1, 1, "stopping".into()));
                let target = (step.saturating_sub(1)) as f32 / of as f32;
                let frac = motion::tween(window, cx, "repair-bar", target, ms(300), ease::css_out).clamp(0., 1.);
                let k = format!("main.repairDialog.steps.{key}");
                let step_text = if has(&k) { tk(&k) } else { t("main.repairDialog.steps.stopping") };
                m = m.child(
                    div()
                        .mt(px(16.))
                        .child(div().h(px(4.)).rounded(px(2.)).bg(a.line_strong).overflow_hidden().child(div().h_full().w(relative(frac)).bg(a.red)))
                        .child(div().mt(px(8.)).text_size(px(12.)).text_color(a.muted).child(step_text)),
                );
            }
            if !self.repair_err.is_empty() {
                m = m.child(err_el(self.repair_err.clone()));
            }
            out.push(
                m.action(Button::new("repair-cancel", t("common.cancel")).disabled(busy).on_click(cx.listener(|this, _, _, cx| {
                    this.repair = false;
                    cx.notify();
                })))
                .action(
                    Button::new("repair-go", if busy { t("main.repairDialog.clearing") } else { t("main.repairDialog.confirm") })
                        .look(Look::ModalDanger)
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, _, cx| this.repair_confirm(cx))),
                )
                .on_close(cx.listener(|this, _, _, cx| {
                    if !this.repair_busy {
                        this.repair = false;
                        cx.notify();
                    }
                }))
                .into_any_element(),
            );
        }

        // last: it answers the click that turned its card on, over anything already open
        if let Some(el) = self.card_help_el(cx) {
            out.push(el);
        }
        out
    }

    /// A switch card was turned on: what it does, OK and "Don't show again".
    fn card_help_el(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let h = self.card_help?;
        let (title, body) = super::cards::help_text(super::cards::CARDS[h.index].id)?;
        let a = theme::theme(cx).app.clone();
        let ring = theme::ring(a.surface, a.tether);
        let (box_bg, box_line) = if h.hide { (a.tether_fill, a.tether_fill) } else { (a.surface, a.line_strong) };
        let check = div()
            .id("card-help-hide")
            .flex()
            .items_center()
            .gap(px(8.))
            .px(px(2.))
            .py(px(2.))
            .rounded(theme::metrics::R_SM)
            // the ring is a spread shadow: it needs a fill over it
            .bg(a.surface)
            .cursor_pointer()
            .tab_index(0)
            .focus_visible(move |s| s.shadow(ring.clone()))
            .on_click(cx.listener(|this, e: &ClickEvent, _, cx| {
                // Enter is the dialog's OK; Space and the pointer tick the box
                if matches!(e, ClickEvent::Keyboard(KeyboardClickEvent { button: KeyboardButton::Enter, .. })) {
                    return;
                }
                if let Some(h) = this.card_help.as_mut() {
                    h.hide = !h.hide;
                    cx.notify();
                }
            }))
            .child(
                div()
                    .size(px(16.))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(4.))
                    .border_1()
                    .border_color(box_line)
                    .bg(box_bg)
                    .when(h.hide, |d| d.child(Icon::Checkmark.el(px(11.), a.on_fill))),
            )
            .child(css::line(13., 13. * 1.45, t("cardHelp.dontShowAgain")).text_color(a.fg));
        Some(
            Modal::new("card-help", &self.f_card_help)
                .title(title)
                .body(body)
                // as wide as its text, not the dialog
                .child(div().mt(px(16.)).flex().child(check))
                .action(Button::new("card-help-ok", t("cardHelp.ok")).look(Look::ModalPrimary).on_click(cx.listener(|this, _, _, cx| this.close_card_help(cx))))
                .on_enter(cx.listener(|this, _, _, cx| this.close_card_help(cx)))
                .on_close(cx.listener(|this, _, _, cx| this.close_card_help(cx)))
                .into_any_element(),
        )
    }

    /// "Repair Bluetooth": a small setup screen as a dialog; nothing runs until Repair.
    fn bt_dialog_el(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let a = theme::theme(cx).app.clone();
        let (running, waiting, _ok, failed) = self.bt_flags();
        let p = self.progress.clone().unwrap_or_default();
        let body = if !self.bt_started {
            t("main.btDialog.intro")
        } else if waiting {
            tf("main.btDialog.forget", &[("pc", &self.pc_name())])
        } else {
            t("main.btDialog.keepOpen")
        };
        let rows = self.bt_rows();
        // `p.modal-body`: no margin of its own
        let muted_p = |text: String| css::block(13., 13. * 1.45, text).text_color(a.muted);
        let mut m = Modal::new("bt-dialog", &self.f_bt).width(px(520.)).title(t("main.btDialog.title")).body(body);
        if running && !waiting && let Some(n) = p.repair_note.clone() {
            m = m.child(muted_p(n));
        }
        if !rows.is_empty() && !waiting {
            m = m.child(
                div()
                    .mt(px(14.))
                    .py(px(4.))
                    .rounded(theme::metrics::R_LG)
                    .bg(a.surface)
                    .border_1()
                    .border_color(a.line)
                    .children(rows.iter().enumerate().map(|(i, s)| self.step_row(s, i > 0, cx))),
            );
        }
        if running && !waiting && let Some(h) = p.repair_hint.clone() {
            m = m.child(muted_p(h));
        }
        if !self.bt_err.is_empty() || failed {
            let text = if self.bt_err.is_empty() { t("main.btDialog.failed") } else { self.bt_err.clone() };
            m = m.child(css::block(12., 12. * 1.45, text).mt(px(12.)).text_color(a.red));
        }
        m = m.action(Button::new("bt-close", if running { t("common.cancel") } else { t("common.close") }).on_click(cx.listener(|this, _, _, cx| this.bt_cancel(cx))));
        if !self.bt_started && self.bt_err.is_empty() {
            m = m.action(Button::new("bt-repair", t("main.btDialog.repair")).look(Look::ModalPrimary).on_click(cx.listener(|this, _, _, cx| this.bt_start(cx))));
        }
        if waiting {
            m = m.action(
                Button::new("bt-continue", t("common.continue"))
                    .look(Look::ModalPrimary)
                    .on_click(|_, _, _| core::send(|_| tetherly_core::pairflow::pair_repair_go())),
            );
        }
        if failed || (!self.bt_err.is_empty() && !running) {
            m = m.action(Button::new("bt-again", t("common.tryAgain")).look(Look::ModalPrimary).on_click(cx.listener(|this, _, _, cx| this.bt_start(cx))));
        }
        m.persistent(false).on_close(cx.listener(|this, _, _, cx| this.bt_cancel(cx))).into_any_element()
    }

    /// One setup step.
    fn step_row(&self, s: &Step, divider: bool, cx: &mut Context<Self>) -> AnyElement {
        let a = theme::theme(cx).app.clone();
        let mark_px = if s.sub { 14. } else { 20. };
        let mark = match s.state.as_str() {
            "done" => div()
                .relative()
                .size(px(mark_px))
                .flex_shrink_0()
                .child(svg().path("icons/main/mark_circle.svg").absolute().size(px(mark_px)).text_color(a.muted))
                .child(svg().path("icons/main/mark_check.svg").absolute().size(px(mark_px)).text_color(a.surface)),
            "needs" => div()
                .relative()
                .size(px(mark_px))
                .flex_shrink_0()
                .child(svg().path("icons/main/mark_circle.svg").absolute().size(px(mark_px)).text_color(a.tether_fill))
                .child(svg().path("icons/main/mark_needs.svg").absolute().size(px(mark_px)).text_color(a.on_fill)),
            "running" => div().size(px(mark_px)).flex_shrink_0().child(super::super::setup::spinner(px(mark_px), super::super::setup::SpinStyle::theme(cx))),
            _ => div().size(px(mark_px)).flex_shrink_0().child(svg().path("icons/main/dot_ring.svg").size(px(mark_px)).text_color(a.line_strong)),
        };
        let needs = s.state == "needs";
        let quiet = s.state == "skipped" || s.state == "waiting";
        let title_c = if s.sub || quiet { a.muted } else { a.fg };
        let right: AnyElement = if s.action.as_deref() == Some("grant_off") && s.state != "done" {
            let id = s.id.clone();
            Button::new(SharedString::from(format!("skip-{}", s.id)), t("setup.continueWithout"))
                .look(Look::Pair)
                .on_click(cx.listener(move |this, _, _, cx| {
                    let id = id.clone();
                    this.run(
                        cx,
                        core::call(move |_| {
                            serde_json::from_value::<tetherly_core::pairflow::StepId>(serde_json::Value::String(id))
                                .map(tetherly_core::pairflow::pair_skip)
                                .map_err(|e| e.to_string())
                        }),
                        |this, r, cx| {
                            if let Err(e) = r.and_then(|r| r) {
                                this.bt_err = e.into();
                                cx.notify();
                            }
                        },
                    );
                }))
                .into_any_element()
        } else {
            div()
                .text_size(px(12.))
                .whitespace_nowrap()
                .text_color(if needs { a.tether_ink } else { a.muted })
                .when(needs, |d| d.font_weight(FontWeight(650.)))
                .child(step_state_text(s))
                .into_any_element()
        };
        div()
            .flex()
            .items_center()
            .gap(px(12.))
            .when(!s.sub, |d| d.px(px(16.)).py(px(12.)).min_h(px(48.)))
            .when(s.sub, |d| d.pt(px(4.)).pb(px(4.)).pr(px(16.)).pl(px(48.)))
            .when(divider && !s.sub, |d| d.border_t_1().border_color(a.line))
            .child(mark)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .text_size(px(if s.sub { 12. } else { 13. }))
                            .text_color(title_c)
                            .when(needs && !s.sub, |d| d.font_weight(FontWeight(650.)))
                            .child(s.title.clone()),
                    )
                    .when_some(s.detail.clone().filter(|d| !d.is_empty()), |d, detail| d.child(div().text_size(px(12.)).text_color(a.muted).child(detail))),
            )
            .child(right)
            .into_any_element()
    }
}
