//! "Add to Photos": files from the picker or a drop, into the library or an
//! album (a new one named here), and the New album alert of Collections.

use std::sync::Arc;

use gpui_kit::base::input::{Input, InputEditorStyle, InputEvent, InputState};
use gpui_kit::prelude::*;
use gpui_kit::*;
use tetherly_core::features::photos as api;
use tetherly_core::uiwin::PHOTOS;

use super::data::{Album, AlbumKind, bg_try, num};
use super::widgets::{self, Glass};
use crate::i18n::{t, tf};
use crate::theme::{self, PhotosColors};
use crate::ui::{Icon, Tip};
use crate::windows;

/// The "New album" choice.
const NEW: &str = "\u{0}new";
const MAX_TITLE: usize = 120;

pub enum SheetEvent {
    Close,
    Started,
    AlbumCreated,
}

fn file_name(p: &str) -> String {
    p.rsplit(['\\', '/']).next().unwrap_or(p).to_string()
}

fn title_input(placeholder: SharedString, window: &mut Window, cx: &mut App) -> Entity<InputState> {
    cx.new(|cx| InputState::new(window, cx).placeholder(placeholder).validate(|t, _| t.chars().count() <= MAX_TITLE))
}

fn input_box(input: &Entity<InputState>, p: &PhotosColors, window: &Window, cx: &mut App, right_pad: f32) -> Div {
    let style = InputEditorStyle { foreground: p.label, muted_foreground: p.label3, caret: p.blue, selection: p.blue.opacity(0.3), ..Default::default() };
    input.update(cx, |s, _| s.set_editor_style(style));
    let focused = input.read(cx).focus_handle(cx).is_focused(window);
    div()
        .flex_1()
        .min_w_0()
        .h(px(36.))
        .pl(px(8.))
        .pr(px((right_pad - 2.).max(0.)))
        .rounded(px(10.))
        .bg(p.fill3)
        .flex()
        .items_center()
        .text_size(px(17.))
        .line_height(px(22.))
        .text_color(p.label)
        // the ring as a border: a spread shadow would tint the whole translucent field
        .border_2()
        .border_color(if focused { p.blue } else { theme::transparent() })
        .child(div().w_full().child(Input::new(input)))
}

/// `.ph-btn-primary`: the blue capsule, 36 high.
fn primary(id: &'static str, label: AnyElement, disabled: bool, p: &PhotosColors) -> Stateful<Div> {
    let blue = p.blue;
    div()
        .id(id)
        .h(px(36.))
        .min_w(px(64.))
        .px(px(18.))
        .rounded(px(18.))
        .bg(blue)
        .text_color(theme::hex(0xffffff))
        .text_size(px(17.))
        .line_height(px(22.))
        .font_weight(FontWeight::SEMIBOLD)
        .flex()
        .items_center()
        .justify_center()
        .when(disabled, |d| d.opacity(0.35))
        .when(!disabled, |d| d.shadow(vec![theme::inset(0., 0.5, 0., 0., theme::hexa(0xffffff, 0.35)), theme::shadow(0., 4., 14., 0., blue.opacity(0.3))]))
        .child(label)
}

pub struct UploadSheet {
    albums: Vec<Album>,
    pub paths: Vec<String>,
    album: String,
    title: Entity<InputState>,
    busy: bool,
    err: SharedString,
    focus: FocusHandle,
    _subs: Vec<Subscription>,
}

impl EventEmitter<SheetEvent> for UploadSheet {}

impl UploadSheet {
    pub fn new(albums: Vec<Album>, target: Arc<str>, paths: Vec<String>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let title = title_input(t("photos.upload.albumName"), window, cx);
        let subs = vec![
            cx.subscribe_in(&title, window, |this: &mut Self, _, e: &InputEvent, window, cx| match e {
                InputEvent::PressEnter { .. } if this.ready(cx) => this.start(window, cx),
                InputEvent::Change => cx.notify(),
                _ => {}
            }),
        ];
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        UploadSheet {
            albums: albums.into_iter().filter(|a| a.kind == AlbumKind::User).collect(),
            paths,
            album: target.to_string(),
            title,
            busy: false,
            err: SharedString::default(),
            focus,
            _subs: subs,
        }
    }

    pub fn add_paths(&mut self, more: Vec<String>, cx: &mut Context<Self>) {
        for p in more {
            if !self.paths.contains(&p) {
                self.paths.push(p);
            }
        }
        cx.notify();
    }

    fn options(&self) -> Vec<(String, SharedString, SharedString)> {
        let mut v = vec![(String::new(), t("photos.library"), t("photos.recents"))];
        for a in &self.albums {
            let name: SharedString = if a.title.is_empty() { t("photos.untitled") } else { a.title.clone().into() };
            v.push((a.id.to_string(), name, num(a.count).into()));
        }
        v.push((NEW.to_string(), t("photos.newAlbum"), SharedString::default()));
        v
    }

    fn ready(&self, cx: &App) -> bool {
        !self.paths.is_empty() && !self.busy && (self.album != NEW || !self.title.read(cx).value().trim().is_empty())
    }

    fn choose(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        self.album = id;
        if self.album == NEW {
            self.title.update(cx, |s, cx| s.focus(window, cx));
        }
        cx.notify();
    }

    fn pick(&mut self, cx: &mut Context<Self>) {
        self.err = SharedString::default();
        let owner = windows::hwnd(PHOTOS).unwrap_or(0);
        cx.spawn(async move |this, cx| {
            let r = bg_try(api::photos_pick(owner)).await;
            let _ = this.update(cx, |s, cx| {
                match r {
                    Ok(got) => s.add_paths(got, cx),
                    Err(e) => s.err = e.into(),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if !self.ready(cx) {
            return;
        }
        self.err = SharedString::default();
        self.busy = true;
        let album = self.album.clone();
        let title = self.title.read(cx).value().to_string();
        let paths = self.paths.clone();
        cx.spawn(async move |this, cx| {
            let mut id = album.clone();
            if album == NEW {
                match bg_try(api::photos_create_album(title)).await {
                    Ok(v) => {
                        id = v["id"].as_str().unwrap_or_default().to_string();
                        let _ = this.update(cx, |_, cx| cx.emit(SheetEvent::AlbumCreated));
                    }
                    Err(e) => {
                        let _ = this.update(cx, |s, cx| {
                            s.err = e.into();
                            s.busy = false;
                            cx.notify();
                        });
                        return;
                    }
                }
            }
            let target = if id.is_empty() { None } else { Some(id) };
            let r = bg_try(api::photos_upload(paths, target)).await;
            let _ = this.update(cx, |s, cx| match r {
                Ok(_) => cx.emit(SheetEvent::Started),
                Err(e) => {
                    s.err = e.into();
                    s.busy = false;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn key(&mut self, e: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        match e.keystroke.key.as_str() {
            "escape" => {
                cx.emit(SheetEvent::Close);
                cx.stop_propagation();
            }
            k @ ("down" | "right" | "up" | "left") => {
                // arrows move the choice, as in a radio group; not while typing a name
                if self.title.read(cx).focus_handle(cx).is_focused(window) {
                    return;
                }
                let opts = self.options();
                let at = opts.iter().position(|o| o.0 == self.album).unwrap_or(0) as isize;
                let step = if k == "down" || k == "right" { 1 } else { -1 };
                let n = opts.len() as isize;
                let next = opts[((at + step + n) % n) as usize].0.clone();
                self.choose(next, window, cx);
                cx.stop_propagation();
            }
            _ => {}
        }
    }
}

impl Render for UploadSheet {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = theme::theme(cx).photos.clone();
        let red = theme::colors(window, cx).red;
        let vp = window.viewport_size();
        let (vw, vh) = (f32::from(vp.width), f32::from(vp.height));
        let ready = self.ready(cx);
        let glass = Glass::plain(&p, true);
        let fade = crate::ui::motion::appear(window, cx, "ph-sheet-in", crate::ui::motion::dur::modal());

        let head = div()
            .flex()
            .items_center()
            .mb(px(16.))
            .child(
                div().flex_1().child(
                    widgets::circle("ph-sheet-close", 36., &glass, Icon::F7("xmark"), 14.)
                        .tip(t("photos.upload.cancelTip"))
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(SheetEvent::Close))),
                ),
            )
            .child(div().text_size(px(17.)).line_height(px(22.)).font_weight(FontWeight::SEMIBOLD).child(t("photos.upload.title")))
            .child(
                div().flex_1().flex().justify_end().child(
                    primary(
                        "ph-sheet-add",
                        if self.busy { widgets::spinner("ph-sheet-spin", 14., theme::hex(0xffffff)).into_any_element() } else { t("photos.upload.add").into_any_element() },
                        !ready,
                        &p,
                    )
                    .when(ready, |d| d.on_click(cx.listener(|s, _, window, cx| s.start(window, cx)))),
                ),
            );

        let n = self.paths.len();
        let (blue, label3) = (p.blue, p.label3);
        let drop = div()
            .id("ph-drop")
            .w_full()
            .border(px(1.5))
            .border_color(label3)
            .hover(move |s| s.border_color(blue))
            .bg(p.raised)
            .rounded(px(26.))
            .p(px(22.))
            .flex()
            .flex_col()
            .items_center()
            .gap(px(2.))
            .text_size(px(15.))
            .line_height(px(20.))
            .child(div().mb(px(6.)).child(Icon::F7("square_arrow_up").el(px(26.), blue)))
            .child(div().text_size(px(17.)).line_height(px(22.)).font_weight(FontWeight::SEMIBOLD).child(if n > 0 {
                if n == 1 { tf("photos.upload.fileOne", &[("count", &n)]) } else { tf("photos.upload.fileMany", &[("count", &n)]) }
            } else {
                t("photos.upload.choose")
            }))
            .child(div().text_color(p.label2).child(if n > 0 { t("photos.upload.chooseMore") } else { t("photos.upload.orDrop") }))
            .on_click(cx.listener(|s, _, _, cx| s.pick(cx)));

        let files = (n > 0).then(|| {
            let (fill, raised) = (p.fill, p.raised);
            let rows = self.paths.iter().take(200).enumerate().map(|(i, path)| {
                let name = file_name(path);
                let path2 = path.clone();
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .px(px(16.))
                    .py(px(6.))
                    .child(div().id(("ph-file", i)).min_w_0().truncate().child(name).tip(path.clone()))
                    .child(
                        div()
                            .id(("ph-file-x", i))
                            .flex_shrink_0()
                            .size(px(18.))
                            .rounded_full()
                            .bg(fill)
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(Icon::F7("xmark").el(px(11.), raised))
                            .on_click(cx.listener(move |s, _, _, cx| {
                                s.paths.retain(|x| x != &path2);
                                cx.notify();
                            })),
                    )
            });
            div()
                .id("ph-files")
                .mt(px(10.))
                .py(px(4.))
                .max_h(px(130.))
                .overflow_y_scroll()
                .bg(p.raised)
                .rounded(px(18.))
                .text_size(px(15.))
                .line_height(px(20.))
                .children(rows)
                .when(n > 200, |d| d.child(div().px(px(16.)).py(px(6.)).text_color(p.label2).child(tf("photos.upload.andMore", &[("n", &(n - 200))]))))
        });

        let opts = self.options();
        let on = p.on;
        let sep = p.sep;
        let mut list = div().id("ph-list").bg(p.raised).rounded(px(24.)).overflow_hidden().max_h(px(236.)).overflow_y_scroll();
        for (k, (id, name, note)) in opts.into_iter().enumerate() {
            let chosen = self.album == id;
            let is_new = id == NEW;
            let id2 = id.clone();
            list = list.child(
                div()
                    .id(("ph-choice", k))
                    .relative()
                    .w_full()
                    .min_h(px(44.))
                    .px(px(16.))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .text_size(px(17.))
                    .line_height(px(22.))
                    .hover(move |s| s.bg(on))
                    .when(k > 0, |d| d.child(div().absolute().top_0().left(px(16.)).right_0().h(px(0.33)).bg(sep)))
                    .when(is_new, |d| d.child(Icon::F7("plus").el(px(15.), blue)))
                    .child(div().flex_1().min_w_0().truncate().child(name))
                    .when(!note.is_empty(), |d| d.child(div().text_color(p.label2).child(note)))
                    .child(div().w(px(20.)).flex().justify_center().when(chosen, |d| d.child(Icon::Checkmark.el(px(16.), blue))))
                    .on_click(cx.listener(move |s, _, window, cx| s.choose(id2.clone(), window, cx))),
            );
        }
        if self.album == NEW {
            let has = !self.title.read(cx).value().is_empty();
            let (label3, raised) = (p.label3, p.raised);
            list = list.child(
                div()
                    .relative()
                    .w_full()
                    .px(px(16.))
                    .pt(px(6.))
                    .pb(px(8.))
                    .flex()
                    .items_center()
                    .child(div().absolute().top_0().left(px(16.)).right_0().h(px(0.33)).bg(sep))
                    .child(input_box(&self.title, &p, window, cx, 32.))
                    .when(has, |d| {
                        d.child(
                            div()
                                .id("ph-title-clear")
                                .absolute()
                                .right(px(24.))
                                .top(px(15.))
                                .size(px(18.))
                                .rounded_full()
                                .bg(label3)
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(Icon::F7("xmark").el(px(9.), raised))
                                .on_click(cx.listener(|s, _, window, cx| {
                                    s.title.update(cx, |i, cx| i.set_value("", window, cx));
                                    cx.notify();
                                })),
                        )
                    }),
            );
        }
        let group = div()
            .mt(px(18.))
            .child(div().ml(px(16.)).mb(px(7.)).text_size(px(13.)).line_height(px(18.)).text_color(p.label2).child(t("photos.upload.addTo")))
            .child(list)
            .child(div().mt(px(7.)).mx(px(16.)).text_size(px(13.)).line_height(px(18.)).text_color(p.label2).child(t("photos.upload.liveHint")));

        let sheet = div()
            .id("ph-sheet")
            .track_focus(&self.focus)
            .w(px(540f32.min(vw - 40.)))
            .max_h(px(vh - 80.))
            .overflow_y_scroll()
            .bg(p.bg2)
            .rounded(px(34.))
            .pt(px(16.))
            .px(px(16.))
            .pb(px(20.))
            .mt(px(4. * (1. - fade)))
            .shadow(vec![theme::shadow(0., 30., 80., 0., theme::hexa(0, 0.3))])
            .text_color(p.label)
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(head)
            .child(drop)
            .children(files)
            .child(group)
            .when(!self.err.is_empty(), |d| d.child(div().mt(px(10.)).mx(px(4.)).text_size(px(15.)).line_height(px(20.)).text_color(red).child(self.err.clone())));

        div()
            .id("ph-scrim")
            .absolute()
            .inset_0()
            .occlude()
            .bg(theme::hexa(0, 0.2 * fade))
            .opacity(fade.max(0.01))
            .flex()
            .items_center()
            .justify_center()
            .on_key_down(cx.listener(|s, e: &KeyDownEvent, window, cx| s.key(e, window, cx)))
            .on_mouse_down(MouseButton::Left, cx.listener(|_, _, _, cx| cx.emit(SheetEvent::Close)))
            .child(sheet)
    }
}

/// A name for a new album on its own (Collections, "New album").
pub struct NewAlbumSheet {
    title: Entity<InputState>,
    busy: bool,
    err: SharedString,
    _subs: Vec<Subscription>,
}

impl EventEmitter<SheetEvent> for NewAlbumSheet {}

impl NewAlbumSheet {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let title = title_input(t("photos.upload.titlePlaceholder"), window, cx);
        title.update(cx, |s, cx| s.focus(window, cx));
        let subs = vec![cx.subscribe_in(&title, window, |this: &mut Self, _, e: &InputEvent, _, cx| match e {
            InputEvent::PressEnter { .. } => this.make(cx),
            InputEvent::Change => cx.notify(),
            _ => {}
        })];
        NewAlbumSheet { title, busy: false, err: SharedString::default(), _subs: subs }
    }

    fn make(&mut self, cx: &mut Context<Self>) {
        let title = self.title.read(cx).value().to_string();
        if title.trim().is_empty() || self.busy {
            return;
        }
        self.busy = true;
        self.err = SharedString::default();
        cx.spawn(async move |this, cx| {
            let r = bg_try(api::photos_create_album(title)).await;
            let _ = this.update(cx, |s, cx| match r {
                Ok(_) => {
                    cx.emit(SheetEvent::AlbumCreated);
                    cx.emit(SheetEvent::Close);
                }
                Err(e) => {
                    s.err = e.into();
                    s.busy = false;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }
}

impl Render for NewAlbumSheet {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = theme::theme(cx).photos.clone();
        let red = theme::colors(window, cx).red;
        let can = !self.title.read(cx).value().trim().is_empty() && !self.busy;
        let fade = crate::ui::motion::appear(window, cx, "ph-alert-in", crate::ui::motion::dur::modal());
        let (fill, blue) = (p.fill2, p.blue);
        let button = |id: &'static str, label: SharedString, strong: bool, disabled: bool| {
            div()
                .id(id)
                .flex_1()
                .h(px(48.))
                .rounded(px(24.))
                .bg(if strong { blue } else { fill })
                .text_color(if strong { theme::hex(0xffffff) } else { p.label })
                .text_size(px(17.))
                .font_weight(if strong { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                .flex()
                .items_center()
                .justify_center()
                .when(disabled, |d| d.opacity(0.35))
                .child(label)
        };
        let mut panel_shadow = vec![p.glass_rim.clone()];
        panel_shadow.push(theme::shadow(0., 30., 80., 0., theme::hexa(0, 0.3)));
        let panel = div()
            .id("ph-alert")
            .w(px(300.))
            .bg(p.alert_bg)
            .rounded(px(34.))
            .pt(px(22.))
            .px(px(18.))
            .pb(px(18.))
            .mt(px(4. * (1. - fade)))
            .shadow(panel_shadow)
            .text_color(p.label)
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(div().mx(px(4.)).text_size(px(17.)).line_height(px(22.)).font_weight(FontWeight::SEMIBOLD).child(t("photos.newAlbum")))
            .child(div().mx(px(4.)).mt(px(4.)).mb(px(14.)).text_size(px(15.)).line_height(px(20.)).text_color(p.label2).child(t("photos.upload.enterName")))
            .child(div().flex().child(input_box(&self.title, &p, window, cx, 10.)))
            .when(!self.err.is_empty(), |d| d.child(div().mt(px(10.)).mx(px(4.)).text_size(px(15.)).line_height(px(20.)).text_color(red).child(self.err.clone())))
            .child(
                div()
                    .flex()
                    .gap(px(10.))
                    .mt(px(18.))
                    .child(button("ph-alert-cancel", t("common.cancel"), false, false).on_click(cx.listener(|_, _, _, cx| cx.emit(SheetEvent::Close))))
                    .child(button("ph-alert-save", t("photos.upload.save"), true, !can).when(can, |d| d.on_click(cx.listener(|s, _, _, cx| s.make(cx))))),
            );
        div()
            .id("ph-alert-scrim")
            .absolute()
            .inset_0()
            .occlude()
            .bg(theme::hexa(0, 0.2 * fade))
            .flex()
            .items_center()
            .justify_center()
            .on_key_down(cx.listener(|_, e: &KeyDownEvent, _, cx| {
                if e.keystroke.key == "escape" {
                    cx.emit(SheetEvent::Close);
                    cx.stop_propagation();
                }
            }))
            .on_mouse_down(MouseButton::Left, cx.listener(|_, _, _, cx| cx.emit(SheetEvent::Close)))
            .child(panel)
    }
}
