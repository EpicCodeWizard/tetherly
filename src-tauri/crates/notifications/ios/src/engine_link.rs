//! The engine behind the `bluetooth` driver's [`AncsEngine`] interface.

use crate::engine::{Engine, EngineActions};
use crate::notify_latency::Exchange;
use bluetooth::ancs::driver::AncsEngine;
use std::time::Duration;

impl AncsEngine for Engine {
    type Actions = EngineActions;

    fn write(actions: &EngineActions) -> Option<Vec<u8>> {
        actions.write.clone()
    }
    fn response_complete(actions: &EngineActions) -> bool {
        actions.response_complete
    }
    fn on_notification_source(&mut self, bytes: &[u8]) -> EngineActions {
        Engine::on_notification_source(self, bytes)
    }
    fn on_data_source(&mut self, bytes: &[u8]) -> EngineActions {
        Engine::on_data_source(self, bytes)
    }
    fn on_command_timeout(&mut self) -> EngineActions {
        Engine::on_command_timeout(self)
    }
    fn on_command_written(&mut self) -> EngineActions {
        Engine::on_command_written(self)
    }
    fn on_command_error(&mut self, detail: &str) -> EngineActions {
        Engine::on_command_error(self, detail)
    }
    fn in_flight_info(&self) -> Option<(u32, Exchange)> {
        Engine::in_flight_info(self)
    }
    fn in_flight_expects_response(&self) -> bool {
        Engine::in_flight_expects_response(self)
    }
    fn command_timeout(&self) -> Duration {
        Engine::command_timeout(self)
    }
}
