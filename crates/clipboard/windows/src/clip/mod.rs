//! Windows clipboard capture and restore.

pub mod adapter;
pub mod capture;
pub mod classifier;
pub mod data_object;
pub mod handles;
pub use image_utils::clipboard::image;
pub mod placement;
pub mod restore;
pub mod restore_cfhtml;
pub mod restore_files;
pub mod restore_plan;
pub mod shell;
pub mod sta;
