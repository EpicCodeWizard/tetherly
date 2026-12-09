//! The phone's contacts on the PC. [`sync`] keeps a [`store::Store`] in step with the phone over
//! the data link's `contacts` service (list on an `interactive` channel, thumbnails on a `bulk`
//! one); the store is cached on disk so the list shows at once on the next start. [`api`] is what
//! the host and the Tauri commands call. Wire format: `contacts_ios::wire`.

pub mod api;
pub mod store;
pub mod sync;

pub use api::{lookup_number, Contact, Page, Summary};
pub use store::{Change, Store, SyncState};
