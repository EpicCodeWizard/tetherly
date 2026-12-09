//! The hub behind the `bluetooth` crate's [`AmsLink`] interface, so the GATT
//! transport and the ANCS driver can drive it without depending on this crate.

use super::client::{AmsChar, AmsHub, AmsTransport, GattError};
use super::model::ConnParams;
use bluetooth::ancs::ams_link::AmsLink;
use std::any::Any;
use std::sync::Arc;
use std::time::Instant;

impl AmsLink for AmsHub {
    fn begin_connection(&self) -> u64 {
        AmsHub::begin_connection(self)
    }
    fn current_epoch(&self) -> u64 {
        AmsHub::current_epoch(self)
    }
    fn set_no_media_service(&self, epoch: u64) {
        AmsHub::set_no_media_service(self, epoch)
    }
    fn attach(
        &self,
        transport: Arc<dyn AmsTransport>,
        guard: Option<Box<dyn Any + Send + Sync>>,
        epoch: u64,
    ) -> Result<(), GattError> {
        AmsHub::attach(self, transport, guard, epoch)
    }
    fn suspend(&self) {
        AmsHub::suspend(self)
    }
    fn detach(&self) {
        AmsHub::detach(self)
    }
    fn set_phone_name(&self, name: Option<String>) {
        AmsHub::set_phone_name(self, name)
    }
    fn set_mtu(&self, mtu: u16) {
        AmsHub::set_mtu(self, mtu)
    }
    fn set_conn_params(&self, c: Option<ConnParams>) {
        AmsHub::set_conn_params(self, c)
    }
    fn on_notify(&self, ch: AmsChar, bytes: &[u8], t_rx: Instant) {
        AmsHub::on_notify(self, ch, bytes, t_rx)
    }
}

impl AmsHub {
    /// This hub as the `bluetooth` crate's [`AmsLink`].
    pub fn link(&self) -> Arc<dyn AmsLink> {
        Arc::new(self.clone())
    }
}
