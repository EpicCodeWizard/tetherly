//! The feature table types and the `Feature` trait the adapters in `features/` implement.

use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use serde::Serialize;
use tetherly_windows::Ctx;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Toggle,
}

/// One row in the UI. A feature runs at most one of its variants at a time.
#[derive(Debug, Clone, Serialize)]
pub struct Variant {
    /// Row id, unique across all features.
    pub id: &'static str,
    pub label: &'static str,
    pub note: &'static str,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ActionKind {
    Call,
    /// The feature (and what it requires) stops, then `tetherly.exe --tool <feature> <verb>` runs
    /// elevated, hidden, and is waited for.
    Tool {
        verb: &'static str,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct ActionSpec {
    pub id: &'static str,
    pub label: &'static str,
    pub kind: ActionKind,
    /// Placeholder of a text field whose value is passed along.
    pub input: Option<&'static str>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CommandSpec {
    pub id: &'static str,
    pub label: &'static str,
    pub input: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandCall {
    pub id: String,
    pub input: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Spec {
    /// Feature id, also the name `--tool` takes.
    pub id: &'static str,
    pub group: &'static str,
    pub kind: Kind,
    /// Empty: one row named after the feature.
    pub variants: Vec<Variant>,
    /// Started first and waited for until ready; left running afterwards.
    pub requires: Vec<&'static str>,
    /// Shown when `run` returns that code before `ready`.
    pub exit_notes: Vec<(i32, &'static str)>,
    #[serde(skip)]
    pub stop_timeout: Duration,
    pub actions: Vec<ActionSpec>,
    pub commands: Vec<CommandSpec>,
    /// Hold `tetherly_windows::process::realtime` while it runs. HIGH priority class, never REALTIME.
    pub realtime: bool,
    /// Not listed in the window; only started through another feature's `requires`.
    pub hidden: bool,
    /// Variant rows kept out of the window until their backend exists.
    pub hidden_rows: Vec<&'static str>,
    /// Has a settings form ([`Feature::settings`]).
    pub settings: bool,
}

/// One field of a feature's settings form.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SettingField {
    pub id: String,
    pub label: String,
    /// `text`, `number`, `bool` or `select`; a text field's options are suggestions.
    pub kind: String,
    pub value: String,
    /// (value, label)
    pub options: Vec<(String, String)>,
    pub note: String,
}

impl Spec {
    pub fn new(id: &'static str, group: &'static str, kind: Kind) -> Self {
        Spec {
            id,
            group,
            kind,
            variants: Vec::new(),
            requires: Vec::new(),
            exit_notes: Vec::new(),
            stop_timeout: Duration::from_secs(5),
            actions: Vec::new(),
            commands: Vec::new(),
            realtime: false,
            hidden: false,
            hidden_rows: Vec::new(),
            settings: false,
        }
    }

    pub fn with_settings(mut self) -> Self {
        self.settings = true;
        self
    }

    pub fn realtime(mut self) -> Self {
        self.realtime = true;
        self
    }

    pub fn hidden(mut self) -> Self {
        self.hidden = true;
        self
    }

    /// Keeps one variant row out of the window; it can still be started by id.
    pub fn hide_row(mut self, id: &'static str) -> Self {
        self.hidden_rows.push(id);
        self
    }

    pub fn variant(mut self, id: &'static str, label: &'static str, note: &'static str) -> Self {
        self.variants.push(Variant { id, label, note });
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

    pub fn call(
        mut self,
        id: &'static str,
        label: &'static str,
        input: Option<&'static str>,
    ) -> Self {
        self.actions.push(ActionSpec {
            id,
            label,
            kind: ActionKind::Call,
            input,
        });
        self
    }

    /// An action that runs `tetherly.exe --tool <feature> <verb>` elevated.
    pub fn tool(mut self, id: &'static str, label: &'static str, verb: &'static str) -> Self {
        self.actions.push(ActionSpec {
            id,
            label,
            kind: ActionKind::Tool { verb },
            input: None,
        });
        self
    }

    /// Set up (`--tool <feature> setup`), then Uninstall (`--tool <feature> uninstall`).
    pub fn setup_actions(self) -> Self {
        self.tool("setup", i18n::t("settings.action.setUp"), "setup")
            .tool("uninstall", i18n::t("settings.action.uninstall"), "uninstall")
    }

    pub fn command(
        mut self,
        id: &'static str,
        label: &'static str,
        input: Option<&'static str>,
    ) -> Self {
        self.commands.push(CommandSpec { id, label, input });
        self
    }

    pub fn rows(&self) -> Vec<Variant> {
        if self.variants.is_empty() {
            vec![Variant {
                id: self.id,
                label: self.id,
                note: "",
            }]
        } else {
            self.variants.clone()
        }
    }

    pub fn note_for_exit(&self, code: i32) -> Option<&'static str> {
        self.exit_notes
            .iter()
            .find(|(c, _)| *c == code)
            .map(|(_, n)| *n)
    }
}

/// Every method may be called from any worker thread, never the UI thread.
pub trait Feature: Send + Sync + 'static {
    fn spec(&self) -> Spec;

    fn available(&self) -> bool {
        true
    }

    /// Runs row `variant` until `ctx.stop` fires or it ends; returns the standalone exe's exit code.
    fn run(&self, variant: &str, ctx: Ctx, commands: Receiver<CommandCall>) -> i32;

    fn action(&self, id: &str, _input: Option<&str>) -> Result<String, String> {
        Err(format!("unknown action: {id}"))
    }

    /// A `--tool` verb to run elevated (and wait for) before row `row` starts, ahead of what it
    /// requires; None when nothing needs doing.
    fn before_start(&self, _row: &str) -> Option<&'static str> {
        None
    }

    /// Row `row`'s start failed after [`Feature::before_start`] ran (its step, a required row or
    /// the spawn); no state event follows for the row.
    fn start_failed(&self, _row: &str) {}

    /// `tetherly.exe --tool <feature> <args>`: setup steps that need their own (elevated) process.
    fn tool(&self, _args: &[String], _ctx: Ctx) -> Option<i32> {
        None
    }

    /// The settings form, read fresh each time.
    fn settings(&self) -> Vec<SettingField> {
        Vec::new()
    }

    /// Changes and saves one setting; returns the form as it is now.
    fn set_setting(&self, id: &str, _value: &str) -> Result<Vec<SettingField>, String> {
        Err(format!("unknown setting: {id}"))
    }
}

/// Calls that do not parse are logged through `ctx` and dropped.
pub fn typed_commands<C: Send + 'static>(
    name: &str,
    calls: Receiver<CommandCall>,
    ctx: Ctx,
    parse: impl Fn(&CommandCall) -> Result<C, String> + Send + 'static,
) -> Receiver<C> {
    let (tx, rx) = mpsc::channel();
    let _ = std::thread::Builder::new()
        .name(format!("commands-{name}"))
        .spawn(move || {
            for call in calls {
                match parse(&call) {
                    Ok(c) => {
                        if tx.send(c).is_err() {
                            break;
                        }
                    }
                    Err(e) => ctx.err(&format!("{}: {e}", call.id)),
                }
            }
        });
    rx
}
