//! Stand-in feature for the host tests, never in the registry. Each variant row picks a [`Mode`].

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

use tetherly_windows::Ctx;

use crate::feature::{CommandCall, Feature, Kind, Spec};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Normal,
    /// Ready, then panics.
    Panic,
    /// Takes this long to return after the stop request.
    SlowStop(Duration),
    /// Returns this code before ready (like "another instance is running").
    Code(i32),
    /// Never reports ready; returns 0 when stopped.
    NoReady,
    /// Ready, then logs this many lines as fast as it can, then runs normally.
    Flood(usize),
    /// Ready, then sends a latency event every 50 ms.
    Latency,
}

pub struct Dummy {
    pub id: &'static str,
    pub variants: Vec<(&'static str, Mode)>,
    pub requires: Vec<&'static str>,
    pub exit_notes: Vec<(i32, &'static str)>,
    pub stop_timeout: Duration,
    pub realtime: bool,
    pub runs: AtomicUsize,
}

impl Dummy {
    pub fn new(id: &'static str, mode: Mode) -> Self {
        Dummy {
            id,
            variants: vec![(id, mode)],
            requires: Vec::new(),
            exit_notes: Vec::new(),
            stop_timeout: Duration::from_secs(3),
            realtime: false,
            runs: AtomicUsize::new(0),
        }
    }

    pub fn variant(mut self, row: &'static str, mode: Mode) -> Self {
        self.variants.push((row, mode));
        self
    }

    pub fn requires(mut self, id: &'static str) -> Self {
        self.requires.push(id);
        self
    }

    pub fn exit_note(mut self, code: i32, note: &'static str) -> Self {
        self.exit_notes.push((code, note));
        self
    }

    pub fn stop_timeout(mut self, d: Duration) -> Self {
        self.stop_timeout = d;
        self
    }

    pub fn realtime(mut self) -> Self {
        self.realtime = true;
        self
    }
}

impl Feature for Dummy {
    fn spec(&self) -> Spec {
        let mut s = Spec::new(self.id, "Test", Kind::Toggle).stop_timeout(self.stop_timeout);
        if self.realtime {
            s = s.realtime();
        }
        for (row, _) in &self.variants {
            s = s.variant(row, row, "");
        }
        for r in &self.requires {
            s = s.requires(r);
        }
        for (c, n) in &self.exit_notes {
            s = s.exit_note(*c, n);
        }
        s.command("echo", "Echo", Some("Text"))
            .command("boom", "Boom", None)
            .call("hello", "Hello", None)
            .call("fail", "Fail", None)
            .call("hang", "Hang", None)
            .call("say", "Say", Some("Text"))
    }

    fn run(&self, variant: &str, ctx: Ctx, commands: Receiver<CommandCall>) -> i32 {
        let n = self.runs.fetch_add(1, Ordering::SeqCst) + 1;
        let mode = self
            .variants
            .iter()
            .find(|(r, _)| *r == variant)
            .map(|(_, m)| *m)
            .unwrap_or(Mode::Normal);
        ctx.out(&format!("dummy {variant} run {n}"));
        ctx.err("dummy on stderr");
        match mode {
            Mode::Code(c) => return c,
            Mode::NoReady => {
                ctx.stop.wait_forever();
                return 0;
            }
            _ => {}
        }
        ctx.ready("dummy");
        ctx.event("status", &format!("{{\"run\":{n}}}"));
        if mode == Mode::Panic {
            panic!("dummy panic");
        }
        if let Mode::Flood(n) = mode {
            for i in 0..n {
                ctx.out(&format!("flood {i}"));
            }
            ctx.out("flood done");
        }
        let mut seq = 0u64;
        while !ctx.stop.is_stopped() {
            if mode == Mode::Latency {
                seq += 1;
                let st =
                    logging::latency::Stage::new("dummy stage", 1000 + seq, 2000 + seq, 3000, 60);
                ctx.event(
                    logging::latency::KIND,
                    &logging::latency::json("dummy", &[st]),
                );
                std::thread::sleep(Duration::from_millis(40));
            }
            match commands.recv_timeout(Duration::from_millis(10)) {
                Ok(c) if c.id == "echo" => {
                    let text = c.input.unwrap_or_default();
                    ctx.out(&format!("got {text}"));
                    ctx.event("status", &format!("{{\"echo\":\"{text}\"}}"));
                }
                Ok(c) if c.id == "boom" => panic!("boom"),
                Ok(_) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        if let Mode::SlowStop(d) = mode {
            std::thread::sleep(d);
        }
        ctx.out("bye");
        0
    }

    fn action(&self, id: &str, input: Option<&str>) -> Result<String, String> {
        match id {
            "hello" => Ok("hello from dummy".into()),
            "fail" => Err("dummy failed".into()),
            "hang" => {
                std::thread::sleep(Duration::from_secs(3));
                Ok("late".into())
            }
            "say" => Ok(format!("said {}", input.unwrap_or_default())),
            _ => Err(format!("unknown action: {id}")),
        }
    }
}
