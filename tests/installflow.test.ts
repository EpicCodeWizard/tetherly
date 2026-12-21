// node --test tests/installflow.test.ts (Node 23+ strips the types)
import { test } from "node:test";
import assert from "node:assert/strict";

import { initial, reduce, percentAfter, cableOf, type Action, type DevicesReport, type Flow } from "../src/windows/installflow.ts";

const run = (actions: Action[], from: Flow = initial) => actions.reduce(reduce, from);

const phone = (state: "ready" | "locked" | "not_trusted"): DevicesReport => ({
  outcome: "ok",
  message: "",
  devices: [{ udid: "u1", name: "Sam's iPhone", state, outcome: state === "ready" ? "ok" : "phone_locked", developer_mode: true }],
});
const none: DevicesReport = { outcome: "no_cable", message: "", devices: [] };

test("the cable comes first, and a locked or untrusted phone asks for Trust", () => {
  let s = run([{ type: "devices", report: none }]);
  assert.equal(s.stage, "cable");
  s = reduce(s, { type: "devices", report: phone("not_trusted") });
  assert.equal(s.stage, "cable");
  assert.ok(s.cable.trust && s.cable.text.includes("Trust"));
  s = reduce(s, { type: "devices", report: phone("ready") });
  assert.equal(s.stage, "signin");
  assert.equal(s.cable.device?.udid, "u1");
});

test("a stored session skips the sign in, and another Apple ID can still be used", () => {
  const s = run([{ type: "accounts", list: [{ apple_id: "a@b.c", has_session: true }] }, { type: "devices", report: phone("ready") }]);
  assert.equal(s.stage, "ready");
  assert.equal(s.account, "a@b.c");
  const other = reduce(s, { type: "use_other_id" });
  assert.equal(other.stage, "signin");
  assert.equal(other.account, null);
  // an account with no session does not count
  assert.equal(run([{ type: "accounts", list: [{ apple_id: "x", has_session: false }] }]).account, null);
});

test("sign in with a code, then a wrong password and a wrong code go back to the form", () => {
  let s = run([{ type: "devices", report: phone("ready") }, { type: "signin_start" }]);
  assert.ok(s.signingIn);
  s = reduce(s, { type: "progress", event: { op: "sign_in", kind: "two_factor", method: "device", phones: [{ id: 1, last_two: "42" }] } });
  assert.equal(s.stage, "code");
  assert.equal(s.code?.phones[0].last_two, "42");
  const ok = reduce(s, { type: "signin_done", report: { outcome: "ok", message: "Signed in", account: { apple_id: "a@b.c", has_session: true } }, apple_id: "A@b.c" });
  assert.equal(ok.stage, "ready");
  assert.equal(ok.account, "a@b.c");
  assert.equal(ok.code, null);
  const badCode = reduce(s, { type: "signin_done", report: { outcome: "two_factor_failed", message: "", account: null }, apple_id: "a@b.c" });
  assert.equal(badCode.stage, "signin");
  assert.match(badCode.error, /code/);
  const badPw = reduce(s, { type: "signin_done", report: { outcome: "bad_password", message: "", account: null }, apple_id: "a@b.c" });
  assert.match(badPw.error, /password/);
});

test("the install bar follows the steps, bytes and percent, and never goes back", () => {
  let s = run([{ type: "accounts", list: [{ apple_id: "a", has_session: true }] }, { type: "devices", report: phone("ready") }, { type: "install_start" }]);
  assert.equal(s.stage, "installing");
  const ev = (e: Action) => (s = reduce(s, e));
  ev({ type: "progress", event: { op: "install", kind: "step", step: "sign", title: "Sign the app", status: "started" } });
  assert.equal(s.percent, 15);
  assert.equal(s.stepTitle, "Sign the app");
  ev({ type: "progress", event: { op: "install", kind: "upload", sent: 50, total: 100 } });
  assert.equal(s.percent, 50);
  ev({ type: "progress", event: { op: "install", kind: "step", step: "device", title: "Register the iPhone", status: "ok" } });
  assert.equal(s.percent, 50, "an earlier step does not pull the bar back");
  ev({ type: "progress", event: { op: "install", kind: "install", percent: 100 } });
  assert.equal(s.percent, 100);
  // the cable polls while installing change nothing but the cable
  ev({ type: "devices", report: none });
  assert.equal(s.stage, "installing");
  assert.equal(percentAfter(10, { op: "install", kind: "log" }), 10);
});

test("the install ends done, or back at the step that needs fixing", () => {
  const base = run([{ type: "accounts", list: [{ apple_id: "a", has_session: true }] }, { type: "devices", report: phone("ready") }, { type: "install_start" }]);
  const done = reduce(base, { type: "install_done", report: { outcome: "needs_developer_mode", message: "", installed: true, failed_step: null } });
  assert.equal(done.stage, "done");
  assert.ok(done.devMode);
  const limit = reduce(base, { type: "install_done", report: { outcome: "app_id_limit", message: "", installed: false, failed_step: "app_ids" } });
  assert.equal(limit.stage, "ready");
  assert.match(limit.error, /app IDs/);
  const session = reduce(base, { type: "install_done", report: { outcome: "needs_sign_in", message: "", installed: false, failed_step: null } });
  assert.equal(session.stage, "signin");
  assert.equal(session.account, null);
  const locked = reduce(base, { type: "install_done", report: { outcome: "phone_locked", message: "", installed: false, failed_step: null } });
  assert.equal(locked.stage, "cable");
  const sign = reduce(base, { type: "install_done", report: { outcome: "failed", message: "bad entitlement", installed: false, failed_step: "sign" } });
  assert.equal(sign.error, "Signing failed: bad entitlement");
  const cancelled = reduce(base, { type: "install_done", report: { outcome: "cancelled", message: "Cancelled", installed: false, failed_step: null } });
  assert.equal(cancelled.error, "");
});

test("the phone leaving before the install goes back to the cable step", () => {
  const s = run([{ type: "accounts", list: [{ apple_id: "a", has_session: true }] }, { type: "devices", report: phone("ready") }, { type: "devices", report: none }]);
  assert.equal(s.stage, "cable");
  assert.match(cableOf({ outcome: "apple_service_missing", message: "", devices: [] }).text, /iPhone service/);
});

test("a poll or progress event that changes nothing returns the same state", () => {
  const s = run([{ type: "devices", report: phone("ready") }]);
  assert.equal(reduce(s, { type: "devices", report: phone("ready") }), s);
  const waiting = run([{ type: "devices", report: none }]);
  assert.equal(reduce(waiting, { type: "devices", report: none }), waiting);
  assert.notEqual(reduce(waiting, { type: "devices", report: phone("locked") }), waiting);
  let i = run([{ type: "accounts", list: [{ apple_id: "a", has_session: true }] }, { type: "devices", report: phone("ready") }, { type: "install_start" }]);
  i = reduce(i, { type: "progress", event: { op: "install", kind: "step", step: "sign", title: "Sign the app", status: "started" } });
  assert.equal(reduce(i, { type: "progress", event: { op: "install", kind: "log" } }), i);
  assert.equal(reduce(i, { type: "progress", event: { op: "install", kind: "step", step: "sign", title: "Sign the app", status: "started" } }), i);
});

test("a saved Apple ID whose session ended prefills the form, and an expired session falls back to it", () => {
  const ended = run([{ type: "accounts", list: [{ apple_id: "a@b.c", has_session: false }] }, { type: "devices", report: phone("ready") }]);
  assert.equal(ended.account, null);
  assert.equal(ended.prefill, "a@b.c");
  assert.equal(ended.stage, "signin");

  let s = run([{ type: "accounts", list: [{ apple_id: "a@b.c", has_session: true }] }, { type: "devices", report: phone("ready") }, { type: "install_start" }]);
  s = reduce(s, { type: "install_done", report: { outcome: "needs_sign_in", message: "", installed: false, failed_step: null } });
  assert.equal(s.stage, "signin");
  assert.equal(s.account, null);
  assert.equal(s.prefill, "a@b.c");
  assert.match(s.error, /password/);
  // signing in again goes back to ready, and signing out clears the prefill
  const back = reduce(s, { type: "signin_done", report: { outcome: "ok", message: "", account: { apple_id: "a@b.c", has_session: true } }, apple_id: "a@b.c" });
  assert.equal(back.stage, "ready");
  assert.equal(reduce(back, { type: "use_other_id" }).prefill, "");
});
