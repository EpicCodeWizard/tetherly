#!/usr/bin/env node
// Fails when this repo and the tetherly-ios checkout disagree on what they share:
// - the clipboard test vectors copied into src-tauri/crates/tests/data/clipboard/vectors
//   (byte for byte against tetherly-ios/protocol/test-vectors)
// - the URL scheme, the Windows clipboard type prefix and the app's bundle IDs
// - an ios-pin.json SHA-256 that isn't one
// The iOS checkout is TETHERLY_IOS_DIR, else ../tetherly-ios. In CI it is the tag in ios-pin.json.
// With --latest-tag <tag>, a pin older than the newest iOS release is reported as a warning.

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const appDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const iosDir = process.env.TETHERLY_IOS_DIR
  ? path.resolve(process.env.TETHERLY_IOS_DIR)
  : path.resolve(appDir, "..", "tetherly-ios");
const inCI = !!process.env.GITHUB_ACTIONS;
const problems = [];
const warnings = [];

const read = (dir, rel) => fs.readFileSync(path.join(dir, rel), "utf8");
const fail = (msg) => problems.push(msg);
const warn = (msg) => warnings.push(msg);

// the first capture of `re` in `rel` under `dir`, or a recorded problem
function grab(dir, rel, re, what) {
  let text;
  try {
    text = read(dir, rel);
  } catch {
    fail(`${what}: ${rel} is missing`);
    return null;
  }
  const m = text.match(re);
  if (!m) fail(`${what}: not found in ${rel}`);
  return m ? m[1] : null;
}

if (!fs.existsSync(path.join(iosDir, "Package.swift"))) {
  console.error(`check-ios-sync: no tetherly-ios checkout at ${iosDir} (set TETHERLY_IOS_DIR)`);
  process.exit(1);
}

// clipboard test vectors, byte for byte
const deskVectors = path.join(appDir, "src-tauri/crates/tests/data/clipboard/vectors");
const iosVectors = path.join(iosDir, "protocol/test-vectors");
for (const name of fs.readdirSync(deskVectors).sort()) {
  const mine = path.join(deskVectors, name);
  if (!fs.statSync(mine).isFile()) continue;
  const theirs = path.join(iosVectors, name);
  if (!fs.existsSync(theirs)) {
    fail(`vector ${name}: in this repo but not in tetherly-ios/protocol/test-vectors`);
  } else if (!fs.readFileSync(mine).equals(fs.readFileSync(theirs))) {
    fail(`vector ${name}: differs from tetherly-ios/protocol/test-vectors/${name} (copy it over)`);
  }
}

// URL scheme: the desktop's pairing links against the iOS app's registered scheme
const pairScheme = grab(appDir, "src-tauri/crates/clipboard/ios/src/app/pairing.rs",
  /PAIR_PREFIX:\s*&str\s*=\s*"([a-z][a-z0-9+.-]*):\/\//, "clipboard pairing scheme");
const flowScheme = grab(appDir, "src-tauri/src/pairflow.rs",
  /format!\(\s*"([a-z][a-z0-9+.-]*):\/\/pair\?/, "setup pairing scheme");
const plist = (() => { try { return read(iosDir, "Info.plist"); } catch { fail("Info.plist missing in tetherly-ios"); return ""; } })();
const schemesBlock = plist.match(/<key>CFBundleURLSchemes<\/key>\s*<array>([\s\S]*?)<\/array>/);
const iosSchemes = schemesBlock ? [...schemesBlock[1].matchAll(/<string>([^<]+)<\/string>/g)].map((m) => m[1]) : [];
if (!iosSchemes.length) fail("URL scheme: tetherly-ios Info.plist registers no CFBundleURLSchemes");
for (const [what, s] of [["clipboard pairing", pairScheme], ["setup pairing", flowScheme]]) {
  if (s && iosSchemes.length && !iosSchemes.includes(s)) {
    fail(`URL scheme: ${what} uses ${s}:// but the iPhone app registers ${iosSchemes.join(", ")}`);
  }
}

// Windows clipboard type prefix
const deskPrefix = grab(appDir, "src-tauri/crates/clipboard/ios/src/core/model.rs",
  /WIN_UTI_PREFIX:\s*&str\s*=\s*"([^"]+)"/, "clipboard type prefix (desktop)");
const iosPrefix = grab(iosDir, "Sources/ClipboardCore/Model.swift",
  /windowsPrefix\s*=\s*"([^"]+)"/, "clipboard type prefix (iOS)");
if (deskPrefix && iosPrefix && deskPrefix !== iosPrefix) {
  fail(`clipboard type prefix: desktop ${deskPrefix}, iOS ${iosPrefix}`);
}

// bundle IDs: what the installer signs against what the app is built with
const deskBundle = grab(appDir, "src-tauri/crates/sideload/src/bundleid.rs",
  /const PLAIN:\s*&str\s*=\s*"([^"]+)"/, "bundle ID (desktop)");
const yml = (() => { try { return read(iosDir, "xtool.yml"); } catch { fail("xtool.yml missing in tetherly-ios"); return ""; } })();
const ymlIds = [...yml.matchAll(/^\s*bundleID:\s*(\S+)\s*$/gm)].map((m) => m[1]);
if (deskBundle && ymlIds.length && ymlIds[0] !== deskBundle) {
  fail(`bundle ID: the installer expects ${deskBundle}, tetherly-ios builds ${ymlIds[0]}`);
}
for (const id of ymlIds.slice(1)) {
  if (deskBundle && !id.startsWith(`${deskBundle}.`)) fail(`bundle ID: extension ${id} is not under ${deskBundle}`);
}

// the pin
let pin = null;
try {
  pin = JSON.parse(read(appDir, "ios-pin.json"));
} catch {
  fail("ios-pin.json is missing or not JSON");
}
if (pin && !/^[0-9a-f]{64}$/.test(String(pin.sha256))) fail(`ios-pin.json: sha256 is not a SHA-256 (${pin.sha256})`);
const latestIdx = process.argv.indexOf("--latest-tag");
const latest = latestIdx > 0 ? process.argv[latestIdx + 1] : null;
if (pin && latest && latest !== pin.tag) {
  warn(`ios-pin.json pins ${pin.tag} but the newest tetherly-ios release is ${latest}; desktop builds still bundle ${pin.tag}`);
}

for (const w of warnings) console.log(inCI ? `::warning::${w}` : `warning: ${w}`);
if (problems.length) {
  for (const p of problems) console.log(inCI ? `::error::${p}` : `error: ${p}`);
  console.log(`check-ios-sync: ${problems.length} problem(s) against ${iosDir}`);
  process.exit(1);
}
console.log(`check-ios-sync: in sync with ${iosDir}${pin ? ` (pin ${pin.tag})` : ""}`);
