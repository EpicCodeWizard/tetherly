//! The shared controls: [`titlebar::TitleBar`], [`button::Button`] with [`button::Look`],
//! [`switch::Switch`], [`slider::SliderState`], [`select::SelectState`],
//! [`text_field::TextFieldState`], [`text_field::SearchFieldState`], [`tooltip::tip`],
//! [`modal::Modal`] and [`icon::Icon`]. Every window builds on these; window-specific pieces
//! (cards, phone rows, photo cells) live with their window.

pub mod button;
// chromium's line boxes, for the main window's text
pub mod css;
// letter-spaced text broken as chromium breaks it (the av windows and their controls)
pub mod spaced;
pub mod icon;
pub mod modal;
pub mod motion;
pub mod select;
pub mod slider;
pub mod switch;
pub mod text_field;
pub mod titlebar;
pub mod tooltip;

pub use button::{Button, Look};
pub use icon::Icon;
pub use modal::{Modal, ModalLook};
pub use select::{Choice, SelectEvent, SelectState};
pub use slider::{SliderEvent, SliderState};
pub use switch::Switch;
pub use text_field::{SearchFieldState, TextFieldEvent, TextFieldState};
pub use titlebar::TitleBar;
pub use tooltip::Tip;
