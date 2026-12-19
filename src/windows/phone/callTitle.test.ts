// node --test src/windows/phone/callTitle.test.ts
import { test } from "node:test";
import assert from "node:assert/strict";
import { PLACEHOLDER_AFTER_MS, callTitle, elapsedSecs } from "./callTitle.ts";

const base = { conference: false, name: "", number: "", ringing: false, activeMs: null };

test("a name or number shows at once", () => {
  assert.equal(callTitle({ ...base, name: "Ana", number: "(408) 555-0169", activeMs: 0 }), "Ana");
  assert.equal(callTitle({ ...base, number: "(408) 555-0169", activeMs: 0 }), "(408) 555-0169");
  assert.equal(callTitle({ ...base, conference: true, name: "Ana" }), "Conference");
});

test("no Call before 2 s of an active call", () => {
  assert.equal(callTitle({ ...base, activeMs: 0 }), "");
  assert.equal(callTitle({ ...base, activeMs: PLACEHOLDER_AFTER_MS - 1 }), "");
  assert.equal(callTitle({ ...base, activeMs: PLACEHOLDER_AFTER_MS }), "Call");
});

test("no Call when the call is not active", () => {
  assert.equal(callTitle({ ...base, activeMs: null }), "");
  assert.equal(callTitle({ ...base, ringing: true }), "Unknown");
});

test("the timer counts from the call start", () => {
  assert.equal(elapsedSecs(1000, 1000), 0);
  assert.equal(elapsedSecs(1000, 62_999), 61);
  assert.equal(elapsedSecs(5000, 1000), 0, "a clock step back never shows a negative time");
});
