//! Setup's first step: put the Tetherly app on the iPhone over the cable (core's
//! `sideloadcmds`), or skip it with "Already installed". Also Settings > Reinstall.

use std::time::Duration;

use gpui_kit::base::input::{Input, InputEditorStyle, InputEvent, InputState};
use gpui_kit::prelude::*;
use gpui_kit::*;
use tetherly_core::pairflow::StepState;
use tetherly_core::sideloadcmds as sl;
use tetherly_core::uiwin::MAIN;

use super::installflow::{Account, Action, CodeMethod, DevicesReport, Flow, InstallReport, Progress, ProgressKind, SignInReport, Stage};
use super::marks::{Spinners, StepMark};
use super::otp::{Otp, OtpEvent};
use super::{Frac, LH12, LH13, Measure, foot_at, footer, heading, intro, pair_btn, pair_btn_at, para, screen, steps_box, text_w, tline};
use crate::core::bus::{self, Sub};
use crate::core::types::mirror;
use crate::i18n::{t, tf};
use crate::theme::{self, metrics};
use crate::ui::motion::{self, ease, ms};
use crate::ui::css;
use crate::{core, windows};

// fast while looking for the phone; slow once found, just to notice an unplug
const POLL: Duration = Duration::from_millis(1500);
const WATCH: Duration = Duration::from_millis(5000);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallEvent {
    /// Installed, or "Already installed": on to the QR code (or back, after a reinstall).
    Continue,
    Close,
}

pub struct InstallScreen {
    flow: Flow,
    closable: bool,
    email: Entity<InputState>,
    password: Entity<InputState>,
    otp: Entity<Otp>,
    /// a fresh sign in goes straight on to the install once the phone is ready
    auto_install: bool,
    prefilled: String,
    otp_focused: bool,
    /// the poll's speed now: None while installing or done
    polling: Option<Duration>,
    poll: Option<Task<()>>,
    poll_busy: bool,
    spin: Spinners,
    measure: Measure,
    _subs: Vec<Subscription>,
    _bus: Vec<Sub>,
}

impl EventEmitter<InstallEvent> for InstallScreen {}

fn input_style(window: &Window, cx: &App) -> InputEditorStyle {
    let c = theme::colors(window, cx);
    let a = &theme::theme(cx).app;
    // chromium's placeholder grey, the same in both themes
    InputEditorStyle { foreground: c.fg, muted_foreground: theme::hex(0x757575), caret: a.tether, selection: a.tether.opacity(0.3), ..Default::default() }
}

impl InstallScreen {
    /// `closable`: a Close button (the reinstall flow, or setup opened by the user).
    pub fn new(closable: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let email = cx.new(|cx| InputState::new(window, cx).placeholder(t("install.signin.appleId")));
        let password = cx.new(|cx| InputState::new(window, cx).placeholder(t("install.signin.password")).masked(true));
        let otp = cx.new(Otp::new);
        let subs = vec![
            cx.subscribe_in(&email, window, |this: &mut Self, _, e: &InputEvent, window, cx| match e {
                InputEvent::PressEnter { .. } => this.sign_in(window, cx),
                InputEvent::Change => cx.notify(),
                _ => {}
            }),
            cx.subscribe_in(&password, window, |this: &mut Self, _, e: &InputEvent, window, cx| match e {
                InputEvent::PressEnter { .. } => this.sign_in(window, cx),
                InputEvent::Change => cx.notify(),
                _ => {}
            }),
            cx.subscribe(&otp, |this: &mut Self, _, e: &OtpEvent, cx| match e {
                OtpEvent::Complete(code) => this.answer("code", Some(code.clone()), None, cx),
                OtpEvent::Submit(code) if !code.trim().is_empty() => this.answer("code", Some(code.trim().to_string()), None, cx),
                OtpEvent::Change => cx.notify(),
                _ => {}
            }),
        ];
        let e = cx.entity();
        let bus = vec![bus::on_entity(&e, "sideload://progress", |this: &mut Self, p: Progress, cx| this.dispatch(Action::Progress(p), cx))];
        let mut this = InstallScreen {
            flow: Flow::default(),
            closable,
            email,
            password,
            otp,
            auto_install: false,
            prefilled: String::new(),
            otp_focused: false,
            polling: None,
            poll: None,
            poll_busy: false,
            spin: Spinners::default(),
            measure: Measure::default(),
            _subs: subs,
            _bus: bus,
        };
        // subscribed first, then the saved Apple IDs
        cx.spawn(async move |this, cx| {
            let list = core::call(|_| mirror::<Vec<Account>, _>(&sl::sideload_account_list()).unwrap_or_default()).await;
            if let Ok(list) = list {
                let _ = this.update(cx, |s, cx| s.dispatch(Action::Accounts(list), cx));
            }
        })
        .detach();
        this.sync_poll(cx);
        this
    }

    fn dispatch(&mut self, a: Action, cx: &mut Context<Self>) {
        // Apple refused the code and asks again: the boxes start empty
        let again = matches!(&a, Action::Progress(p) if matches!(p.kind, ProgressKind::TwoFactor { retry: true, .. }));
        if self.flow.reduce(a) {
            self.after_change(cx);
            cx.notify();
        }
        if again {
            self.otp.update(cx, |o, cx| o.clear(cx));
        }
    }

    fn after_change(&mut self, cx: &mut Context<Self>) {
        self.sync_poll(cx);
        if self.flow.stage == Stage::Ready && self.auto_install && let Some(account) = self.flow.account.clone() {
            self.auto_install = false;
            self.install(account, cx);
        }
        if self.flow.stage != Stage::Code {
            self.otp_focused = false;
        }
    }

    /// The cable: polled fast while looking, slowly while waiting on the user, never during or
    /// after the install; a hidden main window skips the call.
    fn sync_poll(&mut self, cx: &mut Context<Self>) {
        let want = match self.flow.stage {
            Stage::Installing | Stage::Done => None,
            Stage::Cable => Some(POLL),
            _ => Some(WATCH),
        };
        if want == self.polling {
            return;
        }
        self.polling = want;
        self.poll = want.map(|every| {
            cx.spawn(async move |this, cx| {
                let mut first = true;
                loop {
                    if !first {
                        cx.background_executor().timer(every).await;
                    }
                    first = false;
                    if !windows::is_visible(MAIN) {
                        continue;
                    }
                    let go = this.update(cx, |s, _| !std::mem::replace(&mut s.poll_busy, true));
                    match go {
                        Ok(true) => {}
                        Ok(false) => continue,
                        Err(_) => break,
                    }
                    let report = core::call_async(|_, _| async {
                        let r = sl::sideload_devices_watch().await;
                        mirror::<DevicesReport, _>(&r)
                    })
                    .await;
                    let alive = this.update(cx, |s, cx| {
                        s.poll_busy = false;
                        if let Ok(r) = report {
                            s.dispatch(Action::Devices(r), cx);
                        }
                    });
                    if alive.is_err() {
                        break;
                    }
                }
            })
        });
    }

    fn install(&mut self, account: String, cx: &mut Context<Self>) {
        let Some(udid) = self.flow.cable.device.as_ref().map(|d| d.udid.clone()) else { return };
        self.dispatch(Action::InstallStart, cx);
        cx.spawn(async move |this, cx| {
            let r = core::call_async(move |app, _| async move {
                let r = sl::sideload_install_app(app, account, udid, None, None).await?;
                mirror::<InstallReport, _>(&r)
            })
            .await;
            let _ = this.update(cx, |s, cx| match r {
                Ok(r) => s.dispatch(Action::InstallDone(r), cx),
                Err(e) => s.dispatch(Action::Error(e.into()), cx),
            });
        })
        .detach();
    }

    fn sign_in(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.flow.stage != Stage::SignIn || self.flow.signing_in {
            return;
        }
        let id = self.email.read(cx).value().trim().to_string();
        let password = self.password.read(cx).value().to_string();
        if id.is_empty() || password.is_empty() {
            return;
        }
        self.dispatch(Action::SignInStart, cx);
        let apple_id = id.clone();
        cx.spawn_in(window, async move |this, cx| {
            let r = core::call_async(move |app, _| async move {
                let r = sl::sideload_account_sign_in(app, id, password).await?;
                mirror::<SignInReport, _>(&r)
            })
            .await;
            let _ = this.update_in(cx, move |s, window, cx| match r {
                Ok(report) => {
                    // the password is used for this sign in only
                    if report.outcome == super::installflow::Outcome::Ok {
                        s.auto_install = true;
                        s.password.update(cx, |p, cx| p.set_value("", window, cx));
                    }
                    s.otp.update(cx, |o, cx| o.clear(cx));
                    s.dispatch(Action::SignInDone(report, apple_id), cx);
                }
                Err(e) => s.dispatch(Action::Error(e.into()), cx),
            });
        })
        .detach();
    }

    fn answer(&mut self, kind: &'static str, code: Option<String>, phone_id: Option<u32>, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let r = core::call(move |_| sl::sideload_two_factor_answer(sl::Answer { kind: kind.into(), code, phone_id })).await.and_then(|r| r);
            if let Err(e) = r {
                let _ = this.update(cx, |s, cx| s.dispatch(Action::Error(e.into()), cx));
            }
        })
        .detach();
    }

    fn sign_out(&mut self, account: String, window: &mut Window, cx: &mut Context<Self>) {
        self.dispatch(Action::UseOtherId, cx);
        self.email.update(cx, |e, cx| e.set_value("", window, cx));
        self.password.update(cx, |p, cx| p.set_value("", window, cx));
        self.prefilled.clear();
        let app = core::app().clone();
        core::send(move |_| {
            let _ = sl::sideload_account_sign_out(app, account);
        });
    }

    /// "Reset sign-in data": the anisette device registrations and the saved sessions go, so the
    /// next sign-in registers a new device (sideload's `reset_sign_in_data`).
    fn reset_data(&mut self, cx: &mut Context<Self>) {
        if self.flow.signing_in || self.flow.stage != Stage::SignIn {
            return;
        }
        let app = core::app().clone();
        cx.spawn(async move |this, cx| {
            let r = core::call(move |_| sl::sideload_reset_sign_in_data(app)).await.and_then(|r| r);
            let _ = this.update(cx, |s, cx| match r {
                Ok(_) => s.dispatch(Action::Error(t("install.signin.resetDone")), cx),
                Err(e) => s.dispatch(Action::Error(e.into()), cx),
            });
        })
        .detach();
    }

    fn finish(&mut self, how: &'static str, cx: &mut Context<Self>) {
        if self.flow.stage == Stage::Installing || self.flow.signing_in || self.flow.stage == Stage::Code {
            core::send(|_| sl::sideload_cancel());
        }
        cx.spawn(async move |this, cx| {
            let _ = core::call(move |_| tetherly_core::pairflow::pair_app_done(how.into())).await;
            let _ = this.update(cx, |_, cx| cx.emit(InstallEvent::Continue));
        })
        .detach();
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        core::send(|_| sl::sideload_cancel());
        cx.emit(InstallEvent::Close);
    }

    fn field(&self, input: &Entity<InputState>, disabled: bool, window: &Window, cx: &App) -> Div {
        let c = theme::colors(window, cx);
        let a = &theme::theme(cx).app;
        let focused = input.read(cx).focus_handle(cx).is_focused(window);
        div()
            .h(px(32.))
            .px(px(10.))
            .min_w_0()
            .flex_grow(1.)
            .flex_shrink(1.)
            .flex_basis(px(180.))
            .flex()
            .items_center()
            .overflow_hidden()
            .rounded(metrics::R_SM)
            .border_1()
            .border_color(c.line_strong)
            .bg(c.bg)
            .text_size(px(13.))
            .text_color(c.fg)
            .when(disabled, |d| d.opacity(0.6))
            // outline 2 px, offset 1
            .when(focused, |d| d.shadow(vec![theme::shadow(0., 0., 0., 1., c.surface), theme::shadow(0., 0., 0., 3., a.tether)]))
            .child(div().w_full().child(Input::new(input)))
    }
}

/// `.pair-step-detail`: 12 px muted, broken at `width` once it is known.
fn detail(window: &Window, text: impl Into<SharedString>, muted: Hsla, width: Option<f32>, f: Frac) -> Div {
    div().text_color(muted).child(para(window, 12., FontWeight::NORMAL, text, width, f))
}

impl Render for InstallScreen {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let a = theme::theme(cx).app.clone();
        let c = theme::colors(window, cx).clone();
        let style = input_style(window, cx);
        self.email.update(cx, |s, _| s.set_editor_style(style.clone()));
        self.password.update(cx, |s, _| s.set_editor_style(style));

        let s = self.flow.clone();
        // a saved Apple ID whose session ended: its email goes back in the form
        if !s.prefill.is_empty() && s.prefill != self.prefilled {
            self.prefilled = s.prefill.clone();
            let v = s.prefill.clone();
            self.email.update(cx, |e, cx| e.set_value(v, window, cx));
        }
        let signing = s.signing_in;
        self.email.update(cx, |e, cx| e.set_disabled(signing, cx));
        self.password.update(cx, |e, cx| e.set_disabled(signing, cx));
        if s.stage == Stage::Code && !self.otp_focused {
            self.otp_focused = true;
            let handle = self.otp.read(cx).focus_handle();
            window.focus(&handle, cx);
        }

        // the loader only while the PC works; a step that waits on the user is a still mark
        let cable_state = if s.stage == Stage::Cable { StepState::Needs } else { StepState::Done };
        let sign_state = if s.account.is_some() {
            StepState::Done
        } else if s.stage == Stage::Cable {
            StepState::Waiting
        } else if s.signing_in {
            StepState::Running
        } else {
            StepState::Needs
        };
        let install_state = match s.stage {
            Stage::Done => StepState::Done,
            Stage::Installing => StepState::Running,
            Stage::Ready => StepState::Needs,
            _ => StepState::Waiting,
        };
        let mut running = Vec::new();
        if sign_state == StepState::Running {
            running.push("sign");
        }
        if install_state == StepState::Running {
            running.push("install");
        }
        self.spin.keep(&running);
        let sign_spin = (sign_state == StepState::Running).then(|| self.spin.get("sign", px(20.), cx));
        let install_spin = (install_state == StepState::Running).then(|| self.spin.get("install", px(20.), cx));

        // the list is the screen's width; rows and forms both leave 66 of it for text
        let frac = motion::tween(window, cx, "inst-bar", s.percent as f32 / 100., ms(250), ease::out);
        let f = Frac::of(window, &self.measure);
        let w = f.width(&self.measure);
        let text_wd = w.map(|w| (w - 66.).max(0.));
        let title = |text: SharedString, st: StepState| {
            let weight = if st == StepState::Needs { FontWeight::BOLD } else { FontWeight::NORMAL };
            div().when(matches!(st, StepState::Waiting | StepState::Skipped), |d| d.text_color(c.muted)).child(tline(window, 13., weight, text, f))
        };
        let row = || div().flex().items_center().gap(px(12.));
        let block = |first: bool| {
            div()
                .flex()
                .flex_col()
                .gap(px(10.))
                .px(px(16.))
                .py(px(12.))
                .min_h(px(48.))
                .when(!first, |d| d.border_t_1().border_color(c.line))
        };
        let form = || div().flex().flex_wrap().items_center().gap(px(8.)).pl(px(32.));

        // 1. the cable (a plain row: centred, not a block)
        let mut cable_text = s.cable.text.to_string();
        if s.stage == Stage::Cable && s.cable.trust {
            cable_text.push_str(&t("install.cable.trustHint"));
        }
        let cable = row()
            .px(px(16.))
            .py(px(12.))
            .min_h(px(48.))
            .child(StepMark::new(cable_state))
            .child(div().flex_1().min_w_0().flex().flex_col().child(title(t("install.cable.title"), cable_state)).child(detail(window, cable_text, c.muted, text_wd, f)));

        // 2. the Apple ID
        let email_v = self.email.read(cx).value();
        let pw_v = self.password.read(cx).value();
        let can_sign = !signing && !email_v.trim().is_empty() && !pw_v.is_empty();
        let mut sign = block(false).child(
            row()
                .child(StepMark::new(sign_state).spin(sign_spin))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(title(t("install.signin.title"), sign_state))
                        .child(detail(window, t("install.signin.detail"), c.muted, text_wd, f)),
                ),
        );
        if s.stage == Stage::SignIn {
            let label = if signing { t("install.signin.signingIn") } else { t("install.signin.signIn") };
            // the button ends the form's first row, 17 in from the list's right edge
            let bw = text_w(window, 13., FontWeight::BOLD, &label) + 34.;
            let mut btn = pair_btn_at("signin", label, true, !can_sign, w.map(|_| f.end(17. + bw)), window, cx);
            if can_sign {
                btn = btn.on_click(cx.listener(|this, _, window, cx| this.sign_in(window, cx)));
            }
            sign = sign.child(
                form()
                    .child(self.field(&self.email, signing, window, cx))
                    .child(self.field(&self.password, signing, window, cx))
                    .child(btn)
                    .child(detail(window, t("install.signin.accountNote"), c.muted, text_wd, f).w_full())
                    .child(
                        div()
                            .id("create-id")
                            .relative()
                            .flex()
                            .cursor_pointer()
                            .text_color(a.tether)
                            .child(tline(window, 13., FontWeight::NORMAL, t("install.signin.createAppleId"), f))
                            // chromium's underline: one row clear below the baseline (13 down the line box)
                            .child(div().absolute().left_0().right_0().top(px(14.)).h(px(1.)).bg(a.tether))
                            .on_click(|_, _, _| core::send(|_| {
                                let _ = tetherly_core::win::open_apple_id_page();
                            })),
                    )
                    .child(pair_btn("reset-data", t("install.signin.resetData"), false, signing, window, cx).on_click(cx.listener(|this, _, _, cx| this.reset_data(cx)))),
            );
        }
        if s.stage == Stage::Code
            && let Some(code) = s.code.clone()
        {
            let prompt = match code.method {
                CodeMethod::Device => t("install.signin.codeDevice"),
                CodeMethod::Sms => t("install.signin.codeSms"),
                CodeMethod::Voice => t("install.signin.codeVoice"),
            };
            let typed = self.otp.read(cx).value().trim().to_string();
            let phone = (code.method == CodeMethod::Device).then(|| code.phones.first().cloned()).flatten();
            let ready = typed.len() >= super::otp::LEN;
            let mut verify = pair_btn("verify", t("install.signin.verify"), true, !ready, window, cx);
            if ready {
                verify = verify.on_click(cx.listener(move |this, _, _, cx| this.answer("code", Some(typed.clone()), None, cx)));
            }
            sign = sign.child(
                form()
                    .child(detail(window, prompt, c.muted, text_wd, f).w_full())
                    .child(self.otp.clone())
                    .child(verify)
                    .when_some(phone, |d, p| {
                        d.child(
                            pair_btn("text-code", tf("install.signin.textCode", &[("digits", &p.last_two)]), false, false, window, cx)
                                .on_click(cx.listener(move |this, _, _, cx| this.answer("sms", None, Some(p.id), cx))),
                        )
                    }),
            );
        }
        if let Some(account) = s.account.clone().filter(|_| s.stage != Stage::Done) {
            sign = sign.child(
                form()
                    .child(detail(window, tf("install.signin.signedInAs", &[("account", &account)]), c.muted, text_wd, f).w_full())
                    .when(s.stage != Stage::Installing, |d| {
                        d.child(pair_btn("signout", t("install.signin.signOut"), false, false, window, cx).on_click(cx.listener(move |this, _, window, cx| this.sign_out(account.clone(), window, cx))))
                    }),
            );
        }

        // 3. the install
        let installing = s.stage == Stage::Installing;
        let step_title: SharedString = if s.step_title.is_empty() { t("install.app.starting") } else { s.step_title.clone().into() };
        let percent: SharedString = tf("install.app.percent", &[("percent", &s.percent)]);
        let pct_w = text_w(window, 12., FontWeight::NORMAL, &percent);
        let mut inst = block(false).child(
            row()
                .child(StepMark::new(install_state).spin(install_spin))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(title(t("install.app.title"), install_state))
                        .when(installing, |d| d.child(detail(window, step_title, c.muted, text_wd.map(|w| w - pct_w - 12.), f))),
                )
                .when(installing, |d| d.child(div().flex_shrink_0().text_color(c.muted).child(css::line_exact(window, 12., LH12, FontWeight::NORMAL, percent.clone())))),
        );
        if installing {
            inst = inst.child(
                div().ml(px(32.)).h(px(6.)).rounded(px(3.)).bg(c.line).overflow_hidden().child(div().h_full().w(relative(frac.clamp(0., 1.))).bg(a.tether_fill)),
            );
        }
        if s.stage == Stage::Done {
            let dev = s.dev_mode || s.cable.device.as_ref().is_some_and(|d| d.developer_mode == Some(false));
            let done_w = text_wd;
            let mut done = div()
                .pl(px(32.))
                .flex()
                .flex_col()
                .child(div().mb(px(6.)).child(para(window, 13., FontWeight::NORMAL, t("install.app.openTrust"), done_w, f)))
                .child(div().mb(px(6.)).child(para(window, 13., FontWeight::BOLD, t("install.app.trustPath"), done_w, f)));
            if dev {
                // one run of text with a bold path inside: wrapped by layout
                let text = format!("{}{}{}", t("install.app.devModeBefore"), t("install.app.devModePath"), t("install.app.devModeAfter"));
                let start = t("install.app.devModeBefore").len();
                let end = start + t("install.app.devModePath").len();
                let bold = HighlightStyle { font_weight: Some(FontWeight::BOLD), ..Default::default() };
                done = done.child(div().mb(px(6.)).child(css::block(13., LH13, StyledText::new(text).with_highlights([(start..end, bold)]))));
            }
            inst = inst.child(done);
        }

        // the footer, each label at its fractional x
        let (l_continue, l_cancel, l_skip, l_close) = (t("install.continue"), t("common.cancel"), t("install.alreadyInstalled"), t("common.close"));
        let l_install = if s.error.is_empty() { t("install.install") } else { t("common.tryAgain") };
        let ready = s.stage == Stage::Ready && s.account.is_some();
        let mut btns: Vec<(&SharedString, bool)> = Vec::new();
        if s.stage == Stage::Done {
            btns.push((&l_continue, true));
        } else {
            if installing {
                btns.push((&l_cancel, false));
            }
            btns.push((&l_skip, false));
            if ready {
                btns.push((&l_install, true));
            }
        }
        if self.closable {
            btns.push((&l_close, false));
        }
        let mut at = foot_at(window, w, f, &btns).into_iter();
        let mut foot = footer(&s.error, window, cx);
        if s.stage == Stage::Done {
            foot = foot.child(pair_btn_at("continue", l_continue.clone(), true, false, at.next().flatten(), window, cx).on_click(cx.listener(|this, _, _, cx| this.finish("installed", cx))));
        } else {
            if installing {
                foot = foot.child(pair_btn_at("cancel", l_cancel.clone(), false, false, at.next().flatten(), window, cx).on_click(|_, _, _| core::send(|_| sl::sideload_cancel())));
            }
            foot = foot.child(pair_btn_at("skip", l_skip.clone(), false, false, at.next().flatten(), window, cx).on_click(cx.listener(|this, _, _, cx| this.finish("skipped", cx))));
            if ready && let Some(account) = s.account.clone() {
                foot = foot.child(pair_btn_at("install", l_install.clone(), true, false, at.next().flatten(), window, cx).on_click(cx.listener(move |this, _, _, cx| this.install(account.clone(), cx))));
            }
        }
        if self.closable {
            foot = foot.child(pair_btn_at("close", l_close.clone(), false, false, at.next().flatten(), window, cx).on_click(cx.listener(|this, _, _, cx| this.close(cx))));
        }

        // the step fades in as setup switches to it
        let fade = motion::appear(window, cx, "install-in", motion::dur::swap());
        css::text_mode(
            self.measure.text_mode(),
            screen(&self.measure)
                .opacity(fade)
                .child(div().flex().flex_col().child(heading(t("install.title"), window, f)).child(intro(t("install.intro"), w, window, cx, f)))
                .child(steps_box(window, cx).child(cable).child(sign).child(inst))
                .child(foot),
        )
    }
}
