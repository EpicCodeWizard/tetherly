//! The command API in one place: every type a command takes or returns, so a shell needs no
//! feature crate of its own. The commands themselves are the plain functions of each module,
//! named as the UI calls them (`photos_list`, `pair_start`, ...); see `RESTRUCTURE.md`.

pub use contacts_windows::{Contact, Page};
pub use datalink::Status as LinkStatus;
pub use linkprobe::profiles::{ProfileMatch, ProfileSummary};
pub use linkprobe::watch::{SoftKind, WatchState};
pub use linkprobe::reconnect::ReconnectOutcome;
pub use linkprobe::{NetworkKey, TransportChoice};
pub use phone_windows::pbap::index::{Favorite, Recent, Who};
pub use photos_windows::api::ThumbRef;
pub use serde_json::Value;
pub use sideload::{
    AccountSummary, DeveloperModeReport, DevicesReport, InstallOptions, InstallReport, OpReport, RefreshStatus,
    SignInReport,
};

pub use crate::avsettings::AvSettings;
pub use crate::features::hosted_network::HostedNetworkState;
pub use crate::host::{ActionResult, Host, Row};
pub use crate::linkprofiles::{CreateResult, ListResult};
pub use crate::pairflow::{AppStep, GrantsView, PairQr, PairStatus, Progress, StepId};
pub use crate::phonelink::Status as PhoneLinkStatus;
pub use crate::phonewin::Rows;
pub use crate::setup_batch::AdminState;
pub use crate::sideloadcmds::Answer;
pub use crate::uiwin::{Cards, Identity};
pub use crate::wired::DriverView;
