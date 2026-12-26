//! The windows' views. Each folder belongs to one implementer (see GPUI-DESIGN.md, file
//! ownership); a folder registers its window factories in its `register()`, so adding a window
//! never touches this file.

pub mod av;
pub mod gallery;
pub mod main;
pub mod phone;
pub mod photos;
pub mod setup;

/// Before the app runs: every window's factory.
pub fn register_all() {
    main::register();
    phone::register();
    photos::register();
    av::register();
}
