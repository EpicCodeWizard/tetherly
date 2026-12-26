//! Photos (Windows side): the phone's photo library over the data link's "photos" service
//! (protocol in `photos-ios`). Listing and change notices on an interactive channel, thumbnails
//! on a bulk channel with a disk cache, each download or upload job on its own bulk channel.
//! Nothing here looks at the cable or Bluetooth: the link picks the transport, and a channel
//! that ends `moved` is opened again through it.

pub mod api;
pub mod cache;
pub mod dialog;
pub mod jobs;
pub mod settings;

pub use api::{run, Photos};
