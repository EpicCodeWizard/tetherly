export type StateName =
  | "stopped"
  | "starting"
  | "running"
  | "stopping"
  | "exited"
  | "crashed"
  | "not_stopped";

export interface Status {
  id: string;
  state: StateName;
  code?: number | null;
  note?: string;
  message?: string;
  last_line: string | null;
}

export interface ActionSpec {
  id: string;
  label: string;
  kind: { type: "call" | "tool" };
  input: string | null;
}

export interface CommandSpec {
  id: string;
  label: string;
  input: string | null;
}

export interface Feature {
  id: string;
  feature: string;
  label: string;
  group: string;
  kind: "toggle";
  actions: ActionSpec[];
  commands: CommandSpec[];
  note: string;
  available: boolean;
  /** Why it cannot run on this Windows (an API it needs is missing). */
  unavailable: string | null;
  /** Has a settings form. */
  settings: boolean;
  status: Status;
}

export interface SettingField {
  id: string;
  label: string;
  kind: "text" | "number" | "bool" | "select";
  value: string;
  /** [value, label] */
  options: [string, string][];
  note: string;
}

export interface ActionResult {
  sent: string | null;
  code: number | null;
  timed_out: boolean;
  stdout: string;
  stderr: string;
}

export interface StateChange {
  id: string;
  state: StateName;
  code?: number | null;
  note?: string;
  message?: string;
}

// feature events (a pairing code), sent together at most ten times a second
export interface BatchItem {
  id: string;
  kind: string;
  json: string;
}

export interface UpdateInfo {
  current: string;
  available: string | null;
  notes: string | null;
}

// connectivity watcher (src-tauri/src/connectivity.rs, linkprobe::watch)
export type SoftKind = "connect_bluetooth" | "run_standard";

export interface ConnectivityState {
  facts: { wired: boolean; bluetooth: boolean; wifi: boolean };
  decision: { hard: boolean; connect_bluetooth: boolean; auto_check: boolean };
  checking: boolean;
  auto:
    | { result: "activated"; profile_id: string; name: string; method: string }
    | { result: "none_work"; message: string }
    | { result: "skipped"; reason: string }
    | null;
  open: SoftKind[];
  network_label: string;
  reason: string;
  at_ms: number;
}

export interface ModalEvent {
  kind: SoftKind;
  show: boolean;
  network_label: string;
}
