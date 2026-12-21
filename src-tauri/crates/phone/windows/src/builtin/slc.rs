//! The SLC handshake over the raw and WinRT RFCOMM sockets. The sockets live in
//! `bluetooth::hfp::builtin`; the profile stays here.

use crate::profile::at::AtParser;
use crate::profile::slc::{Slc, SlcAction, SlcConfig};

use super::btsock::BtRfcommSocket;
use super::rfcomm::RfcommAtEngine;

type S<T> = Result<T, String>;

pub trait RunSlc {
    /// Returns the readable transcript.
    fn run_slc(&self, config: SlcConfig) -> S<Vec<String>>;
}

impl RunSlc for BtRfcommSocket {
    fn run_slc(&self, config: SlcConfig) -> S<Vec<String>> {
        let mut slc = Slc::new(config);
        let mut parser = AtParser::new();
        let mut log = Vec::new();

        let first = slc.begin();
        log.push(format!(">> {}", String::from_utf8_lossy(&first).trim()));
        self.send(&first)?;

        let mut buf = [0u8; 512];
        for _ in 0..64 {
            let n = self.recv(&mut buf)?;
            if n == 0 {
                break;
            }
            for line in parser.push(&buf[..n]) {
                log.push(format!("<< {line:?}"));
                for action in slc.handle(&line) {
                    match action {
                        SlcAction::Send(b) => {
                            log.push(format!(">> {}", String::from_utf8_lossy(&b).trim()));
                            self.send(&b)?;
                        }
                        SlcAction::Established => {
                            log.push(">> SLC ESTABLISHED".into());
                            return Ok(log);
                        }
                        SlcAction::InCall => return Err("a call is in progress".into()),
                        SlcAction::Failed(msg) => return Err(msg),
                    }
                }
            }
        }
        Ok(log)
    }
}

impl RunSlc for RfcommAtEngine {
    fn run_slc(&self, config: SlcConfig) -> S<Vec<String>> {
        let mut slc = Slc::new(config);
        let mut parser = AtParser::new();
        let mut log = Vec::new();

        let first = slc.begin();
        log.push(format!(">> {}", String::from_utf8_lossy(&first).trim()));
        self.write(&first)?;

        for _ in 0..64 {
            let bytes = self.read(512)?;
            if bytes.is_empty() {
                continue;
            }
            for line in parser.push(&bytes) {
                log.push(format!("<< {line:?}"));
                for action in slc.handle(&line) {
                    match action {
                        SlcAction::Send(b) => {
                            log.push(format!(">> {}", String::from_utf8_lossy(&b).trim()));
                            self.write(&b)?;
                        }
                        SlcAction::Established => {
                            log.push(">> SLC established".into());
                            return Ok(log);
                        }
                        SlcAction::InCall => return Err("a call is in progress".into()),
                        SlcAction::Failed(msg) => return Err(msg),
                    }
                }
            }
        }
        Ok(log)
    }
}
