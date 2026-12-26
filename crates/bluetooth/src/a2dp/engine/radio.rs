//! The sink's view of the Bluetooth radio: [`crate::adapter`] with speaker errors. Read only;
//! switching Bluetooth on or off is the user's call.

use crate::a2dp::engine::error::Result;
use crate::a2dp::engine::winrt::Ctx;
use crate::a2dp::model::RadioState;
use crossbeam_channel::Sender;
use windows::Devices::Radios::Radio;

/// `Absent` if there is no radio.
pub fn state() -> Result<RadioState> {
    crate::adapter::radio_state().ctx("Radio::GetRadiosAsync")
}

pub fn name() -> Result<Option<String>> {
    crate::adapter::radio_name().ctx("Radio::GetRadiosAsync")
}

/// Posts `true` when the radio is On. Keep the returned `Radio` alive or the subscription ends.
pub fn subscribe_state(tx: Sender<bool>) -> Result<Option<(Radio, i64)>> {
    crate::adapter::subscribe_radio_state(move |on| {
        let _ = tx.try_send(on);
    })
    .ctx("radio.StateChanged")
}
