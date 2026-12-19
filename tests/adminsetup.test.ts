// node --test tests/adminsetup.test.ts (Node 23+ strips the types)
import { test } from "node:test";
import assert from "node:assert/strict";

import { ADMIN_TEXT, adminHeld, adminItems, adminNote, needsAdmin, type AdminState } from "../src/windows/adminsetup.ts";

const state = (over: Partial<AdminState>): AdminState => ({
  missing: [],
  blocked: [],
  outcome: "ran",
  detail: "",
  ask: false,
  busy: false,
  ...over,
});

test("the modal lists exactly the missing parts, in the batch's order", () => {
  const items = adminItems(["microphone", "airplay", "linkprobe-firewall"]);
  assert.deepEqual(
    items.map((i) => i.label),
    ["iPhone microphone", "Screen mirroring over AirPlay", "Wi-Fi links"],
  );
  assert.match(items[0].needs, /usbip-win2/);
  assert.equal(items[2].needs, "firewall rules");
  // only what failed: AirPlay alone
  assert.deepEqual(adminItems(["airplay"]).map((i) => i.id), ["airplay"]);
});

test("an unknown step shows under its own name, and repeats once", () => {
  assert.deepEqual(adminItems(["new-thing", "new-thing"]), [{ id: "new-thing", label: "new-thing", needs: "" }]);
});

test("the note says why, with the failed steps", () => {
  assert.equal(adminNote({ outcome: "declined", detail: "" }), ADMIN_TEXT.outcome.declined);
  assert.equal(adminNote({ outcome: "ran", detail: "microphone: no driver" }), `${ADMIN_TEXT.outcome.ran} microphone: no driver`);
  assert.match(adminNote({ outcome: "unavailable", detail: "" }), /UAC is off/);
});

test("cards wait only for their own blocked feature", () => {
  assert.equal(adminHeld(["microphone"], "microphone"), ADMIN_TEXT.cardHeld);
  assert.equal(adminHeld(["microphone"], "camera"), null);
  assert.equal(adminHeld(undefined, "microphone"), null);
});

test("Retry admin shows only while something is missing", () => {
  assert.equal(needsAdmin(null), false);
  assert.equal(needsAdmin(state({})), false);
  assert.equal(needsAdmin(state({ missing: ["linkprobe-firewall"] })), true);
});

test("the text has no dashes or emojis", () => {
  const all = JSON.stringify(ADMIN_TEXT);
  assert.doesNotMatch(all, /[–—]| - /);
  assert.doesNotMatch(all, /\p{Extended_Pictographic}/u);
});
