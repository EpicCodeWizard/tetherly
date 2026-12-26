//! The status bar's Settings dialog: every action that is not a
//! card, one row each, grouped by where it acts; the hosted network's row and its join dialog.

use std::sync::Arc;
use std::time::Duration;

use gpui_kit::base::input::{Input, InputEditorStyle, InputEvent, InputState};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::MainView;
use super::types::NetDetails;
use crate::core;
use crate::core::store;
use crate::core::types::{Feature, StateName, mirror};
use crate::i18n::{has, t, tf, tk};
use crate::theme::{self, metrics};
use crate::ui::css::{self, Css};
use crate::ui::{Button, Look, Modal, Switch};
use crate::ui::tooltip::Tip;

/// `features::SETTINGS_ROWS`: rows with their own toggle here; the cards run everything else.
const HOSTED: &str = "hosted-network";

/// A row command's text field (`.srow-input input`): 160 x 28, 6 radius, a strong border on the
/// page colour, 12 px. Enter sends.
pub struct RowInput {
    input: Entity<InputState>,
    disabled: bool,
    _sub: Subscription,
}

pub struct RowSubmit(pub String);
impl EventEmitter<RowSubmit> for RowInput {}

impl RowInput {
    fn new(placeholder: SharedString, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        let sub = cx.subscribe_in(&input, window, |this: &mut Self, _, e: &InputEvent, _, cx| match e {
            InputEvent::PressEnter { .. } => this.submit(cx),
            // the button's disabled state follows the text
            InputEvent::Change => cx.notify(),
            _ => {}
        });
        RowInput { input, disabled: false, _sub: sub }
    }

    fn value(&self, cx: &App) -> String {
        self.input.read(cx).value().trim().to_string()
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        let v = self.value(cx);
        // the field takes at most 32 characters
        let v: String = v.chars().take(32).collect();
        if !v.is_empty() && !self.disabled {
            cx.emit(RowSubmit(v));
        }
    }

    fn clear(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |s, cx| s.set_value(String::new(), window, cx));
    }

    fn set_disabled(&mut self, d: bool, cx: &mut Context<Self>) {
        if self.disabled != d {
            self.disabled = d;
            self.input.update(cx, |s, cx| s.set_disabled(d, cx));
            cx.notify();
        }
    }
}

impl Render for RowInput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let a = theme::theme(cx).app.clone();
        self.input.update(cx, |s, _| {
            s.set_editor_style(InputEditorStyle { foreground: a.fg, muted_foreground: a.muted, caret: a.fg, selection: a.tether.opacity(0.3), ..Default::default() })
        });
        let focused = self.input.read(cx).focus_handle(cx).is_focused(window);
        div()
            .id("row-input")
            .w(px(160.))
            .h(px(28.))
            .px(px(8.))
            .flex()
            .items_center()
            .overflow_hidden()
            .rounded(metrics::R_SM)
            .border_1()
            .border_color(a.line_strong)
            .bg(a.bg)
            .text_size(px(12.))
            .text_color(a.fg)
            .when(self.disabled, |d| d.opacity(0.6))
            .when(focused, |d| d.shadow(theme::ring(a.surface, a.tether)))
            .child(div().w_full().child(Input::new(&self.input)))
    }
}

/// `.settings-modal .srow-btn`: 32 high, 16 padding, 13 px 600; the primary one in the logo's blue.
fn row_btn(id: impl Into<ElementId>, label: SharedString, primary: bool, disabled: bool, cx: &App) -> Stateful<Div> {
    let a = &theme::theme(cx).app;
    let (bg, hover, fg, border) = if primary { (a.tether_fill, a.tether_fill_hover, theme::hex(0xffffff), a.tether_fill) } else { (theme::transparent(), a.hover, a.fg, a.line_strong) };
    let ring = theme::ring(a.surface, a.tether);
    let el = div()
        .id(id)
        .h(px(32.))
        .px(px(16.))
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .rounded(metrics::R_SM)
        .border_1()
        .border_color(border)
        .bg(bg)
        .text_color(fg)
        .font_weight(FontWeight::SEMIBOLD)
        .whitespace_nowrap()
        .child(css::line(13., 13. * 1.45, label));
    if disabled { el.opacity(0.6) } else { el.tab_index(0).cursor_pointer().hover(move |s| s.bg(hover).border_color(if primary { hover } else { border })).focus_visible(move |s| s.shadow(ring.clone())) }
}

fn error_text(code: Option<&str>) -> SharedString {
    match code {
        Some(c) if !c.is_empty() => {
            let k = format!("main.hostedNetwork.errors.{c}");
            if has(&k) { tk(&k) } else { SharedString::from(c.to_string()) }
        }
        _ => SharedString::default(),
    }
}

fn backend_text(b: &str) -> SharedString {
    let k = format!("main.hostedNetwork.backend.{b}");
    if has(&k) { tk(&k) } else { SharedString::from(b.to_string()) }
}

/// The row's state line (`stateText`).
fn state_text(row: StateName, d: Option<&NetDetails>) -> SharedString {
    let Some(view) = d.map(|d| &d.view).filter(|_| row.live()) else { return t("main.hostedNetwork.states.stopped") };
    if row != StateName::Running {
        return if row == StateName::Starting { t("main.hostedNetwork.states.starting") } else { t("main.hostedNetwork.states.stopping") };
    }
    let k = format!("main.hostedNetwork.states.{}", view.state);
    let s = if has(&k) { tk(&k) } else { SharedString::from(view.state.clone()) };
    let backend = view.backend.clone().or_else(|| view.probed.clone().filter(|p| p == "unsupported"));
    match backend {
        Some(b) => SharedString::from(format!("{s}, {}", backend_text(&b))),
        None => s,
    }
}

/// A line's width as Chromium measures it.
fn text_width(window: &Window, text: &SharedString, size: f32, weight: FontWeight) -> f32 {
    let font = Font { weight, ..gpui_kit::font(crate::fonts::TEXT) };
    let run = TextRun { len: text.len(), font, color: Hsla::default(), background_color: None, underline: None, strikethrough: None };
    f32::from(window.text_system().shape_line(text.clone(), px(size), &[run], None).width)
}

impl MainView {
    /// A Settings row's content width: the dialog (440, or the window less 48), its padding, the
    /// scrollbar's gutter when it scrolls, the row's border and padding.
    fn srow_inner(&self, window: &Window) -> f32 {
        let vw = f32::from(window.viewport_size().width);
        let gutter = if css::overflows(&self.settings_scroll, window) { css::GUTTER } else { 0. };
        440f32.min(vw - 48.) - 40. - gutter - 30.
    }

    /// The network's view and saved credentials: read when Settings opens and on every
    /// `hosted-network` batch.
    pub(super) fn refresh_hosted(&mut self, cx: &mut Context<Self>) {
        self.run(
            cx,
            core::call_async(|_, _| async { tetherly_core::features::hosted_network::hosted_network_state().await.and_then(|s| mirror::<NetDetails, _>(&s)) }),
            |this, r, cx| match r {
                Ok(d) => {
                    if this.hosted.as_ref().map(|h| &h.qr_svg) != Some(&d.qr_svg) {
                        this.hosted_qr = (!d.qr_svg.is_empty()).then(|| Arc::new(Image::from_bytes(ImageFormat::Svg, d.qr_svg.clone().into_bytes())));
                    }
                    if this.hosted.as_ref() != Some(&d) {
                        this.hosted = Some(d);
                        cx.notify();
                    }
                }
                Err(e) => eprintln!("hosted network state: {e}"),
            },
        );
    }

    /// Start at sign-in reads the shell's autostart entry (the Run value), off the UI thread.
    pub(super) fn load_signin(&mut self, cx: &mut Context<Self>) {
        self.signin_err = SharedString::default();
        self.run(cx, core::call(|_| crate::autostart::is_enabled()), |this, r, cx| {
            match r.and_then(|r| r) {
                Ok(on) => this.signin_on = Some(on),
                Err(e) => {
                    this.signin_on = None;
                    this.signin_err = tf("statusbar.startAtSignInFailed", &[("error", &e)]);
                }
            }
            cx.notify();
        });
    }

    fn signin_toggle(&mut self, on: bool, cx: &mut Context<Self>) {
        self.signin_err = SharedString::default();
        // optimistic; a failure puts the switch back
        let was = self.signin_on;
        self.signin_on = Some(on);
        self.run(cx, core::call(move |_| if on { crate::autostart::enable() } else { crate::autostart::disable() }), move |this, r, cx| {
            if let Err(e) = r.and_then(|r| r) {
                this.signin_on = was;
                this.signin_err = tf("statusbar.startAtSignInFailed", &[("error", &e)]);
            }
            cx.notify();
        });
        cx.notify();
    }

    fn hosted_toggle(&mut self, on: bool, cx: &mut Context<Self>) {
        self.hosted_err = SharedString::default();
        self.hosted_busy = true;
        self.run(cx, core::call_async(move |_, host| tetherly_core::app::row_set(host, HOSTED.to_string(), on)), |this, r, cx| {
            this.hosted_busy = false;
            if let Err(e) = r {
                this.hosted_err = e.into();
            }
            cx.notify();
        });
        cx.notify();
    }

    fn hosted_run(&mut self, action: &'static str, input: Option<String>, cx: &mut Context<Self>) {
        self.hosted_err = SharedString::default();
        self.run(cx, core::call_async(move |_, host| tetherly_core::app::run_action(host, HOSTED.to_string(), action.to_string(), input)), |this, r, cx| {
            if let Err(e) = r {
                this.hosted_err = e.into();
                cx.notify();
            }
        });
        cx.notify();
    }

    fn copy(&mut self, which: &'static str, text: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.copied = Some(which);
        self.copied_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(1500)).await;
            let _ = this.update(cx, |this, cx| {
                this.copied = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn ensure_rename(&mut self, placeholder: SharedString, window: &mut Window, cx: &mut Context<Self>) -> Entity<RowInput> {
        if let Some(r) = &self.rename {
            return r.clone();
        }
        let r = cx.new(|cx| RowInput::new(placeholder, window, cx));
        let sub = cx.subscribe_in(&r, window, |this: &mut Self, input, e: &RowSubmit, window, cx| {
            let v = e.0.clone();
            input.update(cx, |i, cx| i.clear(window, cx));
            this.hosted_run("rename", Some(v), cx);
        });
        self._obs.push(sub);
        self.rename = Some(r.clone());
        r
    }

    /// A row with one button that opens another screen or dialog (`ActionRow`).
    #[allow(clippy::too_many_arguments)]
    fn action_row(&self, id: &'static str, label: SharedString, note: SharedString, button: SharedString, disabled: bool, on: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let a = theme::theme(cx).app.clone();
        // the note wraps beside the button: the row less its padding, the gap and the button
        let text_w = self.srow_inner(window) - 16. - (text_width(window, &button, 13., FontWeight::SEMIBOLD) + 34.);
        let btn = row_btn(id, button, false, disabled, cx);
        let btn = if disabled {
            btn
        } else {
            btn.on_click(cx.listener(move |this, _, window, cx| {
                // each action closes Settings first: its own dialog or screen takes over
                this.close_settings(cx);
                on(this, window, cx);
            }))
        };
        srow(&a).child(div().flex().items_center().gap(px(16.)).child(row_text(label, None, vec![note], text_w, window, &a)).child(btn)).into_any_element()
    }

    fn hosted_row(&mut self, f: &Feature, row: StateName, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let a = theme::theme(cx).app.clone();
        let d = self.hosted.clone();
        let view = d.as_ref().map(|d| d.view.clone());
        let live = row.live();
        let running = row == StateName::Running;
        let up = running && view.as_ref().is_some_and(|v| v.up());
        let working = view.as_ref().is_some_and(|v| v.working());
        let mut notes = Vec::new();
        if !f.note.is_empty() {
            notes.push(SharedString::from(f.note.clone()));
        }
        if let Some(u) = f.unavailable.clone().filter(|u| !u.is_empty()) {
            notes.push(u.into());
        }
        let shown_err = if !self.hosted_err.is_empty() {
            self.hosted_err.clone()
        } else if running && !working {
            error_text(view.as_ref().and_then(|v| v.error.as_deref()))
        } else {
            SharedString::default()
        };
        let label = SharedString::from(f.label.clone());
        let switch = Switch::new("hn-switch", live)
            .scale(0.8)
            .disabled(self.hosted_busy || !f.available || row == StateName::Stopping)
            .on_change(cx.listener(|this, on: &bool, _, cx| this.hosted_toggle(*on, cx)));
        let mut el = srow(&a).child(div().flex().items_start().gap(px(16.)).child(row_text(label, Some(state_text(row, d.as_ref())), notes, self.srow_inner(window) - 16. - 63. * 0.8, window, &a)).child(switch));
        if running {
            let cmd_label = |id: &str| f.commands.iter().find(|c| c.id == id).map(|c| SharedString::from(c.label.clone())).unwrap_or_default();
            let mut actions = div().flex().flex_wrap().items_center().gap(px(8.)).mt(px(12.));
            actions = if up {
                let b = row_btn("hn-stop", cmd_label("stop"), false, working, cx);
                actions.child(if working { b } else { b.on_click(cx.listener(|this, _, _, cx| this.hosted_run("stop", None, cx))) })
            } else {
                let off = working || view.as_ref().is_some_and(|v| v.probed.as_deref() == Some("unsupported"));
                let b = row_btn("hn-start", cmd_label("start"), true, off, cx);
                actions.child(if off {
                    b
                } else {
                    b.on_click(cx.listener(|this, _, window, cx| {
                        this.hosted_modal = true;
                        window.focus(&this.f_hosted, cx);
                        this.hosted_run("start", None, cx);
                    }))
                })
            };
            actions = actions.child(
                row_btn("hn-show", t("main.hostedNetwork.show"), false, false, cx)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.refresh_hosted(cx);
                        this.hosted_modal = true;
                        window.focus(&this.f_hosted, cx);
                        cx.notify();
                    }))
                    .tip(t("main.hostedNetwork.showTip")),
            );
            for c in f.commands.iter().filter(|c| c.id != "start" && c.id != "stop") {
                let label = SharedString::from(c.label.clone());
                if let Some(ph) = c.input.clone() {
                    // the only input command today is rename
                    let input = self.ensure_rename(ph.into(), window, cx);
                    input.update(cx, |i, cx| i.set_disabled(working, cx));
                    let empty = input.read(cx).value(cx).is_empty();
                    let off = working || empty;
                    let b = row_btn(SharedString::from(format!("hn-{}", c.id)), label, false, off, cx);
                    let b = if off {
                        b
                    } else {
                        let input = input.clone();
                        b.on_click(cx.listener(move |_, _, _, cx| input.update(cx, |i, cx| i.submit(cx))))
                    };
                    actions = actions.child(div().flex().items_center().gap(px(6.)).child(input).child(b));
                } else {
                    let id: &'static str = if c.id == "new-password" { "new-password" } else { "rename" };
                    let b = row_btn(SharedString::from(format!("hn-{}", c.id)), label, false, working, cx);
                    actions = actions.child(if working { b } else { b.on_click(cx.listener(move |this, _, _, cx| this.hosted_run(id, None, cx))) });
                }
            }
            el = el.child(actions);
        }
        if !shown_err.is_empty() {
            el = el.child(css::block(12., 12. * 1.45, shown_err).mt(px(10.)).text_color(a.red));
        }
        el.into_any_element()
    }

    fn signin_row(&mut self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let a = theme::theme(cx).app.clone();
        let on = self.signin_on;
        let mut el = srow(&a).child(
            div()
                .flex()
                .items_start()
                .gap(px(16.))
                .child(row_text(t("statusbar.startAtSignIn"), None, vec![t("statusbar.startAtSignInTip")], self.srow_inner(window) - 16. - 63. * 0.8, window, &a))
                .child(
                    Switch::new("signin-switch", on.unwrap_or(false))
                        .scale(0.8)
                        .disabled(on.is_none())
                        .on_change(cx.listener(|this, on: &bool, _, cx| this.signin_toggle(*on, cx))),
                ),
        );
        if !self.signin_err.is_empty() {
            el = el.child(css::block(12., 12. * 1.45, self.signin_err.clone()).mt(px(10.)).text_color(a.red));
        }
        el.into_any_element()
    }

    /// The Settings dialog and, over it, the hosted network's join dialog.
    pub(super) fn settings_dialogs(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let a = theme::theme(cx).app.clone();
        let (hosted_feature, hosted_state) = {
            let s = store::get(cx).read(cx);
            (s.row(HOSTED).cloned(), s.state(HOSTED))
        };
        let group = |text: SharedString| css::line(12., 12. * 1.45, text).mt(px(20.)).mb(px(8.)).font_weight(FontWeight::SEMIBOLD).text_color(a.muted);
        let phone_known = self.snap.name.is_some();
        let bt_busy = self.bt_running() || self.bt_dialog;
        let mut iphone_rows = vec![
            self.action_row(
                "s-repair-bt",
                t("statusbar.repairBluetooth"),
                t("main.settingsDialog.repairBluetoothNote"),
                t("main.settingsDialog.repairBluetoothButton"),
                !phone_known || bt_busy,
                |this, window, cx| this.open_bt_dialog(window, cx),
                window,
                cx,
            ),
            self.action_row(
                "s-reinstall",
                t("main.settingsDialog.reinstall"),
                t("main.settingsDialog.reinstallNote"),
                t("main.settingsDialog.reinstallButton"),
                false,
                |this, _, cx| {
                    this.reinstall = true;
                    cx.notify();
                },
                window,
                cx,
            ),
            self.action_row("s-pair-new", t("statusbar.pairNew"), t("main.settingsDialog.pairNewNote"), t("main.settingsDialog.pairNewButton"), false, |this, window, cx| this.pair_new(window, cx), window, cx),
        ];
        if !crate::app_install::enabled() {
            // s-reinstall
            iphone_rows.remove(1);
        }
        let mut pc_rows = vec![self.signin_row(window, cx)];
        if let Some(f) = hosted_feature.as_ref() {
            pc_rows.push(self.hosted_row(f, hosted_state, window, cx));
        }
        let rows = |items: Vec<AnyElement>| div().flex().flex_col().gap(px(8.)).max_w(px(760.)).children(items);
        let mut out = vec![
            // `.modal` comes after `.settings-modal` in the bundle, so the dialog is 440 wide
            Modal::new("settings", &self.f_settings)
                .max_height_inset(px(48.))
                .scroll_handle(&self.settings_scroll)
                .title(t("main.settingsDialog.title"))
                .child(group(t("main.settingsDialog.iphone")))
                .child(rows(iphone_rows))
                .child(group(t("main.settingsDialog.pc")))
                .child(rows(pc_rows))
                .action(Button::new("settings-done", t("main.settingsDialog.done")).look(Look::ModalPrimary).on_click(cx.listener(|this, _, _, cx| this.close_settings(cx))))
                .on_close(cx.listener(|this, _, _, cx| {
                    // a dialog opened from here handles its own keys
                    if this.hosted_modal {
                        return;
                    }
                    this.close_settings(cx);
                }))
                .into_any_element(),
        ];
        if self.hosted_modal
            && let Some(d) = self.hosted.clone().filter(|d| !d.name.is_empty())
        {
            out.push(self.hosted_modal_el(&d, hosted_state == StateName::Running, cx));
        }
        out
    }

    /// The network's name, password and join QR code (ScreenExtend's Wi-Fi QR dialog).
    fn hosted_modal_el(&mut self, d: &NetDetails, running: bool, cx: &mut Context<Self>) -> AnyElement {
        let a = theme::theme(cx).app.clone();
        let view = &d.view;
        let up = running && view.up();
        let starting = running && view.state == "starting";
        let error = if running && !starting && !up { error_text(view.error.as_deref()) } else { SharedString::default() };
        let name = SharedString::from(d.name.clone());
        let body = if starting {
            t("main.hostedNetwork.modal.starting")
        } else if up {
            t("main.hostedNetwork.modal.body")
        } else {
            t("main.hostedNetwork.modal.notRunning")
        };
        let mut rows: Vec<(SharedString, SharedString, Option<(&'static str, String)>)> = vec![
            (t("main.hostedNetwork.modal.network"), name.clone(), Some(("name", d.name.clone()))),
            (t("main.hostedNetwork.modal.password"), d.password.clone().into(), Some(("password", d.password.clone()))),
            (t("main.hostedNetwork.modal.security"), t("main.hostedNetwork.modal.securityValue"), None),
        ];
        if up && let Some(b) = view.backend.as_deref() {
            rows.push((t("main.hostedNetwork.modal.createdWith"), backend_text(b), None));
        }
        if up && let Some(ip) = view.host_ipv4.clone() {
            rows.push((t("main.hostedNetwork.modal.address"), ip.into(), None));
        }
        let copied = self.copied;
        let ink = a.tether_ink;
        let details = div().mt(px(16.)).flex().flex_col().gap(px(6.)).css_text(13., 13. * 1.45).text_left().children(rows.into_iter().map(|(label, value, copy)| {
            div()
                .flex()
                .items_start()
                .justify_between()
                .gap(px(16.))
                .child(div().flex_shrink_0().text_color(a.muted).child(label))
                .child(
                    div()
                        .flex()
                        .items_start()
                        .gap(px(8.))
                        .min_w_0()
                        .child(div().min_w_0().font_weight(FontWeight::SEMIBOLD).text_right().child(value))
                        .when_some(copy, |el, (which, text)| {
                            let aria = if which == "name" { t("main.hostedNetwork.modal.copyName") } else { t("main.hostedNetwork.modal.copyPassword") };
                            el.child(
                                div()
                                    .id(which)
                                    .flex_shrink_0()
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(ink)
                                    .cursor_pointer()
                                    .tab_index(0)
                                    .hover(|s| s.underline())
                                    .on_click(cx.listener(move |this, _, _, cx| this.copy(which, text.clone(), cx)))
                                    .child(if copied == Some(which) { t("main.hostedNetwork.modal.copied") } else { t("main.hostedNetwork.modal.copy") })
                                    .tip(aria),
                            )
                        }),
                )
        }));
        let qr = div()
            .mt(px(16.))
            .mx_auto()
            .size(px(216.))
            .flex()
            .items_center()
            .justify_center()
            .overflow_hidden()
            .rounded(metrics::R_MD)
            .bg(theme::hex(0xffffff))
            .shadow(vec![theme::shadow(0., 0., 0., 1., a.line)])
            // not on the air yet: the code is there, but nothing answers it
            .when(!up, |d| d.opacity(0.35))
            .when_some(self.hosted_qr.clone(), |d, img_src| d.child(img(ImageSource::Image(img_src)).size(px(216.))))
            .id("hn-qr")
            .tip(tf("main.hostedNetwork.modal.qrLabel", &[("name", &name)]));
        Modal::new("hosted-network", &self.f_hosted)
            .width(px(380.))
            .centered()
            .title(tf("main.hostedNetwork.modal.title", &[("name", &name)]))
            .body(body)
            .when(up && view.state == "advertised", |m| m.child(css::block(12., 12. * 1.45, t("main.hostedNetwork.modal.advertisedNote")).mt(px(12.)).text_color(a.fg)))
            .when(!error.is_empty(), |m| m.child(css::block(12., 12. * 1.45, error.clone()).mt(px(12.)).text_left().text_color(a.red)))
            .child(qr)
            .child(details)
            .actions_fill()
            .action(Button::new("hn-done", t("main.hostedNetwork.modal.done")).look(Look::ModalPrimary).full_width().on_click(cx.listener(|this, _, window, cx| {
                this.hosted_modal = false;
                window.focus(&this.f_settings, cx);
                cx.notify();
            })))
            .on_close(cx.listener(|this, _, window, cx| {
                this.hosted_modal = false;
                window.focus(&this.f_settings, cx);
                cx.notify();
            }))
            .into_any_element()
    }
}

/// `.srow`: 12/14 padding, 10 radius, the surface with a line border.
fn srow(a: &theme::AppColors) -> Div {
    div().px(px(14.)).py(px(12.)).rounded(metrics::R_MD).bg(a.surface).border_1().border_color(a.line)
}

/// `.srow-text`: the label, an optional state line and the notes.
fn row_text(label: SharedString, state: Option<SharedString>, notes: Vec<SharedString>, w: f32, window: &Window, a: &theme::AppColors) -> Div {
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(2.))
        .child(css::line(13., 13. * 1.45, label).font_weight(FontWeight::SEMIBOLD))
        .when_some(state, |d, s| d.child(css::line(12., 12. * 1.45, s).text_color(a.fg)))
        .children(notes.into_iter().map(|n| css::para(window, 12., 12. * 1.35, FontWeight::NORMAL, n, w).text_color(a.muted)))
}
