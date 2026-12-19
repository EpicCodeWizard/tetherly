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
  /** The data link gate now; updated by `features://gate`. */
  link: Gate;
  /** Has a settings form. */
  settings: boolean;
  status: Status;
}

// featuregate::Gate, one per feature (src-tauri/src/featuregate.rs)
export interface Gate {
  feature: string;
  service: string | null;
  requires: "any" | "bluetooth" | "bluetooth_and_fast" | "bluetooth_or_fast" | "wired" | "wifi" | "any_link" | "fast";
  link: "native" | "ready" | "no_transport" | "bandwidth" | "needs_cable" | "needs_bluetooth" | "needs_wifi";
  transport: TransportId | null;
  allowed: boolean;
  reason: string | null;
  /** The card is available: the phone is connected on every link it needs. */
  ready: boolean;
  held: string | null;
  /** An authenticated Bluetooth session with the phone (ANCS, remote control, calls or the data link). */
  phone_bt: boolean;
  /** this PC's Bluetooth radio is on */
  bt_radio: boolean;
  /** the iPhone is on the cable: on USB under Apple's driver or Tetherly's, or the link's cable up */
  phone_wired: boolean;
  /** Available but cut down, and why: Phone without Bluetooth is contacts only, the screen has no remote control. */
  limited: string | null;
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

// data link (src-tauri/crates/datalink, app/docs/datalink.md): the source of truth for what
// reaches the phone
export type LinkKind = "wired" | "wifi" | "bluetooth";
export interface TransportId {
  kind: LinkKind;
  name?: string;
}
export type Reach = "idle" | "searching" | "up" | "unreachable";

export interface TransportInfo {
  transport: TransportId | null;
  class: "high" | "low" | null;
  active: boolean;
  mbps: number | null;
  measured: boolean;
  cached?: boolean;
  // in the ordered list of links (Wi-Fi: from the moment it is up until a failed speed test)
  listed?: boolean;
  testing: boolean;
  speed_deferred?: boolean;
}

// datalink::Workflow: each event runs only its own; search runs when nothing is up
export type Workflow = "wired" | "bluetooth" | "wifi" | "search";

// datalink::Step
export type WorkflowStep =
  | { step: "switch" }
  | { step: "check"; kind: LinkKind }
  | { step: "probe"; via: LinkKind }
  | { step: "methods"; saved: number; testing: number; tested: number }
  | { step: "search"; attempt: number };

export interface WorkflowInfo {
  workflow: Workflow;
  running: boolean;
  step: WorkflowStep | null;
  runs: number;
  last: string | null;
  // the run (going or last) was the background retry's
  retry?: boolean;
}

// datalink::RetryInfo: the background retry of Bluetooth or Wi-Fi
export interface RetryInfo {
  workflow: Workflow;
  next_at_ms: number | null;
  paused: string | null;
  tries: number;
  last_at_ms: number | null;
  last: string | null;
}

export type ProbeOutcome = "link_chosen" | "network_unavailable" | "methods_listed" | "failed" | "cancelled";

// linkprobe::Progress
export type LinkprobeProgress =
  | { kind: "phase"; phase: string; message: string }
  | { kind: "transport"; via: "cable" | "bluetooth" | "data_link" }
  | { kind: "method"; side: string; set: string; method: string; dir: "out" | "in"; status: "ok" | "relay" | "fail" | "na"; detail: string; if: string | null }
  | {
      kind: "metrics";
      set: string;
      method: string;
      // ext / ext_rev: each direction's goodput when measured (linkxfer::measured::Ext)
      metrics: { mbps: number | null; ext?: { goodput_mbps?: number | null } | null; ext_rev?: { goodput_mbps?: number | null } | null };
    }
  // a method's place in the PC's testing queue (five at a time, the rest wait in order)
  | { kind: "attempt"; set: string; method: string; state: "queued" | "testing" | "done" }
  // the PC reached the phone with it: it goes to the speed queue now
  | { kind: "works"; set: string; method: string; peer_addr: string }
  | { kind: "usable"; set: string; method: string; peer_addr: string }
  | { kind: "log"; line: string }
  | { kind: "finished"; outcome: ProbeOutcome; message: string };

// datalink::ProbeProgress
export type ProbeProgress =
  | { step: "started"; via: LinkKind; methods?: number }
  | { step: "revalidated"; wifi: TransportId[] }
  | { step: "linkprobe"; progress: LinkprobeProgress }
  | { step: "finished"; outcome: ProbeOutcome; message: string; wifi: TransportId[]; probed?: number }
  | { step: "skipped"; reason: string }
  | { step: "resumed"; via: LinkKind; attempt: number; reason: string; left: number }
  | { step: "cached"; methods: number; worked: number }
  | { step: "waiting"; via: LinkKind; reason: string };

export interface PhoneNet {
  wifi: boolean;
  cellular: boolean;
  wired: boolean;
  bluetooth: boolean;
  wifi_net?: string | null;
  /** the phone's Bluetooth manager state: on, off, resetting, unauthorized, unsupported, unknown */
  ble?: string | null;
  /** a PC is subscribed to the phone's Tetherly service */
  ble_central?: boolean | null;
  /** bumped on every Bluetooth change the phone sees */
  ble_seq?: number | null;
}

export interface DataLinkStatus {
  active: TransportId | null;
  transports: TransportInfo[];
  connecting: TransportId[];
  errors: Record<string, string>;
  probe_running: boolean;
  last_probe: ProbeProgress | null;
  reach: Reach;
  rechecking: boolean;
  phone_net: PhoneNet | null;
  probe_pending?: boolean;
  // most preferred first: the cable and Wi-Fi by speed, then Bluetooth
  links?: TransportId[];
  // a probe run ended on this pair of networks: its result stands until the network changes
  probe_done?: boolean;
  /** the probe waits for the phone to answer over the link in use */
  probe_waiting?: boolean;
  workflows?: WorkflowInfo[];
  retries?: RetryInfo[];
  // Bluetooth pairing runs: what to do on the iPhone
  bluetooth_pairing?: string | null;
  bluetooth_bonded?: boolean;
}

export type DataLinkEvent =
  | { kind: "probe"; progress: ProbeProgress }
  | { kind: "reach"; reach: Reach }
  | { kind: string; [k: string]: unknown };
