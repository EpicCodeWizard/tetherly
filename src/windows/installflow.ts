// The "Install Tetherly on your iPhone" step's state, kept pure so tests can drive it
// (tests/installflow.test.ts). The screen is InstallApp.tsx; the calls are sideloadcmds.rs.

import { t } from "../i18n/index.ts";

// sideload::Outcome
export type Outcome =
  | "ok"
  | "needs_sign_in"
  | "bad_password"
  | "two_factor_failed"
  | "anisette_rejected"
  | "account_banned"
  | "needs_developer_mode"
  | "app_id_limit"
  | "three_app_limit"
  | "bundle_id_unavailable"
  | "no_cable"
  | "phone_locked"
  | "apple_service_missing"
  | "no_ipa"
  | "not_installed"
  | "cancelled"
  | "failed";

export interface DeviceInfo {
  udid: string;
  name: string;
  state: "ready" | "locked" | "not_trusted" | "unknown";
  outcome: Outcome;
  developer_mode: boolean | null;
}
export interface DevicesReport {
  outcome: Outcome;
  message: string;
  devices: DeviceInfo[];
}
/** sideload::AccountSummary: an Apple ID saved on this PC. No session: Apple ended it and only
 * the email is left, for the form. */
export interface Account {
  apple_id: string;
  has_session: boolean;
}
export interface SignInReport {
  outcome: Outcome;
  message: string;
  account: Account | null;
}
export interface InstallReport {
  outcome: Outcome;
  message: string;
  installed: boolean;
  failed_step: string | null;
}
export interface Phone {
  id: number;
  last_two: string;
}
// sideload::Progress, the kinds this screen reads
export type Progress =
  | { op: string; kind: "step"; step: string; title: string; status: "started" | "ok" | "skipped" | "failed" }
  | { op: string; kind: "upload"; sent: number; total: number }
  | { op: string; kind: "install"; percent: number }
  | { op: string; kind: "two_factor"; method: "device" | "sms" | "voice"; phones: Phone[] }
  | { op: string; kind: "log" | "finished" };

export type Stage = "cable" | "signin" | "code" | "ready" | "installing" | "done";

export interface Cable {
  /** the phone install uses: on the cable and trusted */
  device: DeviceInfo | null;
  text: string;
  /** locked or not trusted: show the Trust This Computer hint */
  trust: boolean;
}

export interface Flow {
  stage: Stage;
  cable: Cable;
  /** the Apple ID with a saved session */
  account: string | null;
  /** the email to put in the sign-in form: a saved Apple ID whose session Apple ended */
  prefill: string;
  signingIn: boolean;
  code: { method: "device" | "sms" | "voice"; phones: Phone[] } | null;
  percent: number;
  stepTitle: string;
  error: string;
  /** installed, and iOS wants Developer Mode before it opens */
  devMode: boolean;
}

export const initial: Flow = {
  stage: "cable",
  cable: { device: null, text: t("install.cable.looking"), trust: false },
  account: null,
  prefill: "",
  signingIn: false,
  code: null,
  percent: 0,
  stepTitle: "",
  error: "",
  devMode: false,
};

export type Action =
  | { type: "devices"; report: DevicesReport }
  | { type: "accounts"; list: Account[] }
  | { type: "signin_start" }
  | { type: "progress"; event: Progress }
  | { type: "signin_done"; report: SignInReport; apple_id: string }
  | { type: "install_start" }
  | { type: "install_done"; report: InstallReport }
  | { type: "use_other_id" }
  | { type: "error"; text: string };

export function cableOf(r: DevicesReport): Cable {
  if (r.outcome === "apple_service_missing") return { device: null, text: t("install.cable.serviceMissing"), trust: false };
  if (r.outcome !== "ok" || !r.devices.length) return { device: null, text: t("install.cable.plugIn"), trust: false };
  const d = r.devices.find((x) => x.outcome === "ok") ?? r.devices[0];
  const name = d.name || t("install.cable.defaultName");
  if (d.state === "locked") return { device: null, text: t("install.cable.unlock", { name }), trust: true };
  if (d.state === "not_trusted") return { device: null, text: t("install.cable.unlockTrust", { name }), trust: true };
  return { device: d, text: t("install.cable.connected", { name }), trust: false };
}

function sameDevice(a: DeviceInfo | null, b: DeviceInfo | null): boolean {
  if (a === b) return true;
  if (!a || !b) return false;
  return a.udid === b.udid && a.name === b.name && a.state === b.state && a.outcome === b.outcome && a.developer_mode === b.developer_mode;
}

export function sameCable(a: Cable, b: Cable): boolean {
  return a.text === b.text && a.trust === b.trust && sameDevice(a.device, b.device);
}

/** Short, actionable text for how a call ended. */
export function errorText(o: Outcome, message: string, failedStep?: string | null): string {
  switch (o) {
    case "bad_password":
      return t("install.error.badPassword");
    case "two_factor_failed":
      return t("install.error.twoFactorFailed");
    case "needs_sign_in":
      return t("install.error.needsSignIn");
    case "phone_locked":
      return t("install.error.phoneLocked");
    case "no_cable":
      return t("install.error.noCable");
    case "app_id_limit":
      return t("install.error.appIdLimit");
    case "three_app_limit":
      return t("install.error.threeAppLimit");
    case "account_banned":
      return t("install.error.accountBanned");
    case "cancelled":
      return "";
    default:
      return failedStep === "sign" ? t("install.error.signingFailed", { message }) : message;
  }
}

// how much of the bar each install step fills (upload and install take the time)
const WEIGHTS: [string, number][] = [
  ["device", 3],
  ["cert", 4],
  ["app_ids", 4],
  ["profiles", 4],
  ["sign", 15],
  ["upload", 40],
  ["install", 30],
];

function before(step: string): number {
  let sum = 0;
  for (const [id, w] of WEIGHTS) {
    if (id === step) return sum;
    sum += w;
  }
  return -1;
}

function weight(step: string): number {
  return WEIGHTS.find(([id]) => id === step)?.[1] ?? 0;
}

/** The bar after one install event: it never goes back. */
export function percentAfter(p: number, e: Progress): number {
  let next = p;
  if (e.kind === "step" && before(e.step) >= 0) next = before(e.step) + (e.status === "started" ? 0 : weight(e.step));
  else if (e.kind === "upload" && e.total > 0) next = before("upload") + (weight("upload") * e.sent) / e.total;
  else if (e.kind === "install") next = before("install") + (weight("install") * e.percent) / 100;
  return Math.max(p, Math.min(100, Math.round(next)));
}

export function reduce(s: Flow, a: Action): Flow {
  switch (a.type) {
    case "devices": {
      const cable = cableOf(a.report);
      if (s.stage === "cable" && cable.device) return { ...s, cable, stage: s.account ? "ready" : "signin", error: "" };
      // the phone went away before the install started
      if (s.stage === "ready" && !cable.device) return { ...s, cable, stage: "cable" };
      // a poll that changes nothing keeps the same object, so nothing re-renders
      if (sameCable(s.cable, cable)) return s;
      return { ...s, cable };
    }
    case "accounts": {
      if (s.account) return s;
      const acct = a.list.find((x) => x.has_session)?.apple_id ?? null;
      if (!acct) return a.list[0] && !s.prefill ? { ...s, prefill: a.list[0].apple_id } : s;
      return { ...s, account: acct, stage: s.stage === "signin" ? "ready" : s.stage };
    }
    case "signin_start":
      return { ...s, signingIn: true, error: "" };
    case "progress": {
      const e = a.event;
      if (e.kind === "two_factor" && e.op === "sign_in") return { ...s, stage: "code", code: { method: e.method, phones: e.phones }, signingIn: false };
      if (s.stage !== "installing" || (e.op !== "install" && e.op !== "refresh")) return s;
      const stepTitle = e.kind === "step" && e.status === "started" && before(e.step) >= 0 ? e.title : s.stepTitle;
      const percent = percentAfter(s.percent, e);
      if (percent === s.percent && stepTitle === s.stepTitle) return s;
      return { ...s, stepTitle, percent };
    }
    case "signin_done": {
      const r = a.report;
      if (r.outcome === "ok") {
        const account = r.account?.apple_id ?? a.apple_id;
        return { ...s, account, signingIn: false, code: null, error: "", stage: s.cable.device ? "ready" : "cable" };
      }
      return { ...s, signingIn: false, code: null, stage: "signin", error: errorText(r.outcome, r.message) };
    }
    case "install_start":
      return { ...s, stage: "installing", percent: 0, stepTitle: "", error: "" };
    case "install_done": {
      const r = a.report;
      if (r.installed || r.outcome === "ok") return { ...s, stage: "done", percent: 100, devMode: r.outcome === "needs_developer_mode", error: "" };
      const error = errorText(r.outcome, r.message, r.failed_step);
      // Apple refused the saved session: the backend deleted it and kept the email
      if (r.outcome === "needs_sign_in")
        return { ...s, stage: "signin", account: null, prefill: s.account ?? s.prefill, error: s.account ? t("install.error.sessionExpired") : error };
      if (r.outcome === "bad_password") return { ...s, stage: "signin", account: null, prefill: s.account ?? s.prefill, error };
      if (r.outcome === "no_cable" || r.outcome === "phone_locked") return { ...s, stage: "cable", cable: { ...s.cable, device: null }, error };
      return { ...s, stage: s.cable.device ? "ready" : "cable", error };
    }
    // signs out too: the saved email and session are deleted (InstallApp.tsx)
    case "use_other_id":
      return { ...s, account: null, prefill: "", stage: s.stage === "ready" ? "signin" : s.stage, error: "" };
    case "error":
      return { ...s, signingIn: false, error: a.text };
  }
}
