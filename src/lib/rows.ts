import type { BatchItem, Feature, StateChange, StateName, Status } from "./types";

export interface RowState {
  state: StateName;
  code: number | null;
  note: string | null;
  /** What the user should see: a pairing code or an action's result. */
  notice: string;
  /** The latest structured status event (general info's snapshot), shown by the row's panel. */
  status?: Record<string, unknown>;
}

export type Rows = Record<string, RowState>;

export type RowMsg =
  | { type: "init"; features: Feature[] }
  | { type: "status"; id: string; status: Status }
  | { type: "state"; change: StateChange }
  | { type: "notice"; id: string; text: string }
  | { type: "batch"; items: BatchItem[] };

export const isLive = (s: StateName) =>
  s === "starting" || s === "running" || s === "stopping" || s === "not_stopped";

export function statusText(r: RowState): string {
  if (r.state === "crashed") return r.note ? `Crashed: ${r.note}` : "Crashed";
  if (r.state === "not_stopped") return "Did not stop";
  if (r.state === "exited" && r.note) return r.note;
  if (r.state === "exited") return r.code == null ? "Exited" : `Exited with code ${r.code}`;
  return r.state[0].toUpperCase() + r.state.slice(1);
}

function fromStatus(s: Status, prev?: RowState): RowState {
  return {
    state: s.state,
    code: s.code ?? null,
    note: s.note ?? s.message ?? null,
    notice: prev?.notice ?? "",
    status: prev?.status,
  };
}

function pinText(json: string): string {
  try {
    const pin = JSON.parse(json).pin;
    if (pin) return `Pairing code ${pin}: press Accept pin if the phone shows the same code.`;
  } catch {
    // shown as it came
  }
  return json;
}

// a feature's latest runtime line (AirPlay), as {"text": ...}
function statusLine(json: string): string {
  try {
    const t = JSON.parse(json).text;
    if (typeof t === "string") return t;
  } catch {
    // shown as it came
  }
  return json;
}

// phone calls' {"phase", "number", "name"}: the caller, named from the PC's contacts copy
function callText(json: string): string {
  try {
    const c = JSON.parse(json);
    const who = c.name && c.number ? `${c.name} (${c.number})` : (c.name ?? c.number ?? "Unknown caller");
    if (c.phase === "ringing") return `Incoming call: ${who}`;
    if (c.phase === "in-call") return c.number || c.name ? `In call: ${who}` : "In call";
  } catch {
    // not a call event
  }
  return "";
}

// a structured status (an object without "text") goes to the row's panel instead of the notice
function statusObject(json: string): Record<string, unknown> | null {
  try {
    const v = JSON.parse(json);
    if (v && typeof v === "object" && !Array.isArray(v) && typeof v.text !== "string") return v;
  } catch {
    // not structured
  }
  return null;
}

export function reduceRows(rows: Rows, msg: RowMsg): Rows {
  switch (msg.type) {
    case "init": {
      const next: Rows = {};
      for (const f of msg.features) next[f.id] = fromStatus(f.status);
      return next;
    }
    case "status":
      return { ...rows, [msg.id]: fromStatus(msg.status, rows[msg.id]) };
    case "state": {
      const c = msg.change;
      const row = rows[c.id];
      if (!row) return rows;
      return {
        ...rows,
        [c.id]: { ...row, state: c.state, code: c.code ?? null, note: c.note ?? c.message ?? null },
      };
    }
    case "notice": {
      const row = rows[msg.id];
      return row ? { ...rows, [msg.id]: { ...row, notice: msg.text } } : rows;
    }
    case "batch": {
      let next = rows;
      for (const item of msg.items) {
        const row = next[item.id];
        if (row && item.kind === "call") {
          if (next === rows) next = { ...rows };
          next[item.id] = { ...row, notice: callText(item.json) };
          continue;
        }
        if (!row || (item.kind !== "pin" && item.kind !== "status")) continue;
        if (next === rows) next = { ...rows };
        const obj = item.kind === "status" ? statusObject(item.json) : null;
        next[item.id] = obj
          ? { ...row, status: obj }
          : { ...row, notice: item.kind === "pin" ? pinText(item.json) : statusLine(item.json) };
      }
      return next;
    }
  }
}
