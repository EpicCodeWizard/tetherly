//! Glyphs: Framework7 Icons (MIT, assets/icons/f7) and the app's own line glyphs
//! (assets/icons/line). Drawn as one-colour masks in the text colour.

use gpui_kit::{Hsla, Pixels, SharedString, Styled, Svg, svg};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Icon {
    // controls
    Checkmark,
    UpDown,
    Warning,
    Search,
    Clear,
    // cards and links
    Screen,
    Bell,
    Music,
    Clipboard,
    Folder,
    Photos,
    Mic,
    Phone,
    Camera,
    Gear,
    Window,
    Speaker,
    Cable,
    Bluetooth,
    Wifi,
    // caption buttons
    Minimize,
    Maximize,
    Restore,
    Close,
    /// Any other Framework7 glyph by its file name: `F7("chevron_left")`. The file must be in
    /// assets/icons/f7 (copy it from node_modules/framework7-icons/svg).
    F7(&'static str),
}

impl Icon {
    pub fn path(self) -> SharedString {
        let f7 = |n: &str| SharedString::from(format!("icons/f7/{n}.svg"));
        let line = |n: &'static str| SharedString::new_static(n);
        match self {
            Icon::Checkmark => f7("checkmark"),
            Icon::UpDown => f7("chevron_up_chevron_down"),
            Icon::Warning => f7("exclamationmark_triangle_fill"),
            Icon::Search => f7("search"),
            Icon::Clear => f7("xmark_circle_fill"),
            Icon::Screen => f7("device_phone_portrait"),
            Icon::Bell => f7("bell"),
            Icon::Music => f7("music_note"),
            Icon::Clipboard => f7("doc_on_clipboard"),
            Icon::Folder => f7("folder"),
            Icon::Photos => f7("photo"),
            Icon::Mic => f7("mic"),
            Icon::Phone => f7("phone"),
            Icon::Camera => f7("videocam"),
            Icon::Gear => f7("gear_alt"),
            Icon::Window => f7("macwindow"),
            Icon::Speaker => f7("speaker_2"),
            Icon::Cable => line("icons/line/cable.svg"),
            Icon::Bluetooth => line("icons/line/bluetooth.svg"),
            Icon::Wifi => line("icons/line/wifi.svg"),
            Icon::Minimize => line("icons/line/minimize.svg"),
            Icon::Maximize => line("icons/line/maximize.svg"),
            Icon::Restore => line("icons/line/restore.svg"),
            Icon::Close => line("icons/line/close.svg"),
            Icon::F7(n) => f7(n),
        }
    }

    /// The glyph at `size`, in `color`.
    pub fn el(self, size: Pixels, color: Hsla) -> Svg {
        svg().path(self.path()).size(size).flex_shrink_0().text_color(color)
    }
}
