import { invoke } from "@tauri-apps/api/core";
import { t } from "../../i18n";

// src-tauri/src/phonewin.rs and phone_windows::pbap::index
export type CallKind = "missed" | "received" | "dialed";

export interface Favorite {
  name: string;
  number: string;
  label: string;
  contactId: string | null;
  hasPhoto: boolean;
}

export interface Recent {
  number: string;
  name: string;
  label: string;
  kind: CallKind;
  at: string | null;
  times: string[];
  count: number;
  contactId: string | null;
  hasPhoto: boolean;
}

export interface Who {
  name: string;
  contactId: string | null;
  hasPhoto: boolean;
  label: string | null;
}

// phone_windows::api::call_json
export type LineState = "active" | "held" | "dialing" | "alerting" | "incoming" | "waiting";
export interface Line {
  idx: number;
  dir: "in" | "out";
  state: LineState;
  mpty: boolean;
  number: string;
  name: string | null;
  /** when the line went active (Unix ms), from the backend */
  since?: number | null;
}
export interface CallEvent {
  phase: "disconnected" | "connecting" | "idle" | "ringing" | "in-call";
  number: string | null;
  name: string | null;
  held: number;
  setup?: number;
  canMerge?: boolean;
  canSwap?: boolean;
  /** when an in-call not listed yet went active (Unix ms) */
  since?: number | null;
  calls?: Line[];
}

// contacts_windows::api
export interface Summary {
  id: string;
  name: string;
  organization: string;
  phone: string | null;
  email: string | null;
  has_photo: boolean;
}
export interface Page {
  total: number;
  offset: number;
  items: Summary[];
  count: number;
  state: { phase: string; message: string | null };
}
export interface LabeledValue {
  label: string;
  value: string;
}
export interface Contact {
  id: string;
  name: string;
  given_name: string;
  family_name: string;
  organization: string;
  job_title: string;
  phones: LabeledValue[];
  emails: LabeledValue[];
  addresses: { label: string; street: string; city: string; state: string; postal_code: string; country: string }[];
  birthday: string | null;
  note: string | null;
  has_photo: boolean;
}

export const ROW = "phone";

/** One call-control command on the phone row (HFP). */
export function command(action: string, input?: string) {
  return invoke("run_action", { id: ROW, action, input: input ?? null });
}

const photos = new Map<string, Promise<string | null>>();
/** answers already in, so a row scrolled back into view shows its photo on the first paint */
const settled = new Map<string, string | null>();
export function photo(id: string): Promise<string | null> {
  let p = photos.get(id);
  if (!p) {
    p = invoke<string | null>("contacts_photo", { id }).catch(() => null);
    photos.set(id, p);
    void p.then((u) => photos.get(id) === p && settled.set(id, u));
  }
  return p;
}
/** The photo if it is already loaded; undefined while unknown. */
export function photoNow(id: string): string | null | undefined {
  return settled.get(id);
}
export function forgetPhotos(ids?: string[]) {
  if (!ids) {
    photos.clear();
    settled.clear();
  } else {
    for (const id of ids) {
      photos.delete(id);
      settled.delete(id);
    }
  }
}

export const digitsOf = (s: string) => s.replace(/\D/g, "");

/** US numbers as the iPhone shows them; anything else as given. */
export function formatNumber(n: string): string {
  const d = digitsOf(n);
  const plus = n.trim().startsWith("+");
  if (d.length === 10 && !plus) return `(${d.slice(0, 3)}) ${d.slice(3, 6)}-${d.slice(6)}`;
  if (d.length === 11 && d[0] === "1") return `${plus ? "+1 " : "1 "}(${d.slice(1, 4)}) ${d.slice(4, 7)}-${d.slice(7)}`;
  return n.trim();
}

/** As typed on the keypad: grows into the US format. */
export function formatTyped(s: string): string {
  if (/[^\d]/.test(s.replace(/^\+/, "")) || s.startsWith("+") || s.length < 4) return s;
  if (s[0] === "1" && s.length > 1) {
    const r = s.slice(1);
    if (r.length <= 3) return `1 (${r}`;
    if (r.length <= 6) return `1 (${r.slice(0, 3)}) ${r.slice(3)}`;
    if (r.length <= 10) return `1 (${r.slice(0, 3)}) ${r.slice(3, 6)}-${r.slice(6)}`;
    return s;
  }
  if (s.length <= 7) return `${s.slice(0, 3)}-${s.slice(3)}`;
  if (s.length <= 10) return `(${s.slice(0, 3)}) ${s.slice(3, 6)}-${s.slice(6)}`;
  return s;
}

/** iOS labels are lower case except iPhone. */
export function labelText(l: string | null | undefined): string {
  if (!l) return "";
  return l === "iPhone" || l === "iphone" ? "iPhone" : l.toLowerCase();
}

const DAY = 86400000;
function startOfDay(d: Date) {
  return new Date(d.getFullYear(), d.getMonth(), d.getDate()).getTime();
}
export function parseAt(at: string | null): Date | null {
  if (!at) return null;
  const d = new Date(at);
  return isNaN(d.getTime()) ? null : d;
}

/** Recents' right column: time today, Yesterday, weekday this week, else M/D/YY. */
export function whenText(at: string | null, now = new Date()): string {
  const d = parseAt(at);
  if (!d) return "";
  const days = Math.round((startOfDay(now) - startOfDay(d)) / DAY);
  if (days <= 0) return d.toLocaleTimeString([], { hour: "numeric", minute: "2-digit" });
  if (days === 1) return t("phone.dates.yesterday");
  if (days < 7) return d.toLocaleDateString([], { weekday: "long" });
  return `${d.getMonth() + 1}/${d.getDate()}/${String(d.getFullYear()).slice(2)}`;
}

export function dayHeading(d: Date, now = new Date()): string {
  const days = Math.round((startOfDay(now) - startOfDay(d)) / DAY);
  if (days <= 0) return t("phone.dates.today");
  if (days === 1) return t("phone.dates.yesterday");
  return d.toLocaleDateString([], { month: "long", day: "numeric", year: "numeric" });
}

export function initials(name: string): string {
  const w = name.trim().split(/\s+/).filter((x) => /\p{L}/u.test(x[0] ?? ""));
  if (!w.length) return "";
  return ((w[0][0] ?? "") + (w.length > 1 ? w[w.length - 1][0] : "")).toUpperCase();
}

export function mmss(secs: number): string {
  const h = Math.floor(secs / 3600);
  const m = Math.floor((secs % 3600) / 60);
  const s = secs % 60;
  const p = (n: number) => String(n).padStart(2, "0");
  return h ? `${h}:${p(m)}:${p(s)}` : `${p(m)}:${p(s)}`;
}

export const ONLY_ON_PHONE = t("phone.onlyOnPhone");
/** Over the cable or Wi-Fi alone the window is contacts only (featuregate.rs `CALLS_NEED_BT`). */
export const CALLS_NEED_BT = t("phone.callsNeedBt");
