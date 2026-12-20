#!/usr/bin/env node
// Puts the iPhone app, unsigned, at src-tauri/resources/ios/Tetherly.ipa with its stamp
// Tetherly.ipa.json. Two sources:
//
// - a tetherly-ios checkout (TETHERLY_IOS_DIR, or ../tetherly-ios next to this repo): built with
//   xtool (https://github.com/xtool-org/xtool) in WSL (distro archlinux), incremental on the
//   stamp's source hash;
// - otherwise, or with --pinned (CI), the Tetherly.ipa asset of the tetherly-ios release pinned in
//   ios-pin.json by tag and SHA-256: downloaded and refused unless the hash matches. The IPA is
//   never committed.
//
// The app signs the IPA itself at install time, with the user's Apple ID and anisette (crate
// sideload), so nothing here signs anything.
//
// TETHERLY_SKIP_IOS_BUILD=1 skips this and keeps whatever IPA is there. --force rebuilds even when
// the stamp matches.
//
// The source hash must match crates/ipa-stamp/src/lib.rs byte for byte.

import { createHash } from "node:crypto";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const here = path.dirname(fileURLToPath(import.meta.url));
const appDir = path.resolve(here, "..");
const iosDir = process.env.TETHERLY_IOS_DIR ? path.resolve(process.env.TETHERLY_IOS_DIR) : path.resolve(appDir, "..", "tetherly-ios");
const pinFile = path.join(appDir, "ios-pin.json");
const ipa = path.join(appDir, "src-tauri", "resources", "ios", "Tetherly.ipa");
const sidecar = `${ipa}.json`;
const DISTRO = process.env.TETHERLY_WSL_DISTRO || "archlinux";
const FORMAT = 1;

// the source hash (same rules as ipa-stamp)

const ROOT_FILES = ["Package.swift", "xtool.yml", "Info.plist", "Share-Info.plist"];
const ROOT_DIRS = ["Sources", "Resources"];
const SKIP_DIRS = new Set([".build", ".git", "xtool", ".swiftpm"]);
const TEXT_EXT = new Set(["swift", "plist", "yml", "yaml", "h", "c", "m", "mm", "json", "strings", "entitlements", "txt", "md", "modulemap", "xcprivacy"]);

function collect(root, dir, out) {
  for (const e of fs.readdirSync(dir, { withFileTypes: true })) {
    const p = path.join(dir, e.name);
    if (e.isDirectory()) {
      if (!SKIP_DIRS.has(e.name)) collect(root, p, out);
    } else if (e.isFile() && !e.name.startsWith(".")) {
      out.push([path.relative(root, p).split(path.sep).join("/"), p]);
    }
  }
}

export function normalize(rel, data) {
  const dot = rel.lastIndexOf(".");
  const ext = (dot >= 0 ? rel.slice(dot + 1) : rel).toLowerCase();
  if (!TEXT_EXT.has(ext)) return data;
  const v = Buffer.allocUnsafe(data.length);
  let n = 0;
  for (let i = 0; i < data.length; i++) {
    if (data[i] === 13) {
      v[n++] = 10;
      if (data[i + 1] === 10) i++;
    } else {
      v[n++] = data[i];
    }
  }
  return v.subarray(0, n);
}

export function sourceFiles(root) {
  const files = [];
  for (const f of ROOT_FILES) {
    const p = path.join(root, f);
    if (fs.statSync(p, { throwIfNoEntry: false })?.isFile()) files.push([f, p]);
  }
  for (const d of ROOT_DIRS) {
    const p = path.join(root, d);
    if (fs.statSync(p, { throwIfNoEntry: false })?.isDirectory()) collect(root, p, files);
  }
  if (files.length === 0) throw new Error(`${root} holds no iOS sources`);
  files.sort((a, b) => Buffer.compare(Buffer.from(a[0]), Buffer.from(b[0])));
  return files;
}

export function hashSources(root) {
  const h = createHash("sha256");
  const nul = Buffer.from([0]);
  for (const [rel, p] of sourceFiles(root)) {
    h.update(Buffer.from(rel));
    h.update(nul);
    h.update(normalize(rel, fs.readFileSync(p)));
    h.update(nul);
  }
  return h.digest("hex");
}

export function readStamp(file) {
  try {
    return JSON.parse(fs.readFileSync(file, "utf8").replace(/^﻿/, ""));
  } catch {
    return null;
  }
}

/// "fresh" | "missing" | "unstamped" | "stale"
export function verdict(ipaExists, stamp, current) {
  if (!ipaExists) return "missing";
  if (!stamp || typeof stamp.hash !== "string") return "unstamped";
  return stamp.format === FORMAT && stamp.hash === current ? "fresh" : "stale";
}

// the WSL build

// Runs inside WSL. $1 the tetherly-ios checkout, $2 the .part file to write (both WSL paths).
const BASH = String.raw`
set -uo pipefail
IOS="$1"
PART="$2"
for t in xtool zip unzip rsync; do
  command -v "$t" >/dev/null || { echo "build-ios: '$t' is not installed in WSL $WSL_DISTRO_NAME" >&2; exit 11; }
done
BUILD="$HOME/build/tetherly-ios"
LOG="$HOME/build/tetherly-ios-build.log"
mkdir -p "$BUILD" || exit 12
# .build (SwiftPM's cache) and xtool (the output) stay: excluded paths are not deleted
rsync -a --delete --exclude .build --exclude xtool "$IOS/" "$BUILD/" || { echo "build-ios: rsync from $IOS failed" >&2; exit 12; }
cd "$BUILD" || exit 12
APP="$BUILD/xtool/Tetherly.app"
ok=0
for i in 1 2 3; do
  rm -rf "$APP"
  echo "build-ios: xtool dev build -c release (try $i, log $LOG)"
  timeout 1800 xtool dev build -c release </dev/null >"$LOG" 2>&1
  code=$?
  tr '\r' '\n' <"$LOG" | grep -E 'error:|warning: unable|Build complete' | tail -8
  if [ $code -eq 0 ] && [ -f "$APP/Info.plist" ]; then ok=1; break; fi
  echo "build-ios: try $i failed (exit $code); last lines:" >&2
  tr '\r' '\n' <"$LOG" | grep -v '^\s*$' | tail -12 >&2
done
[ $ok = 1 ] || { echo "build-ios: xtool build failed 3 times" >&2; exit 13; }

STAGE=$(mktemp -d) || exit 14
trap 'rm -rf "$STAGE"' EXIT
mkdir -p "$STAGE/Payload" && cp -a "$APP" "$STAGE/Payload/" || exit 14
# unsigned: the app signs every bundle fresh with the user's certificate at install
find "$STAGE/Payload" \( -name _CodeSignature -o -name embedded.mobileprovision -o -name CodeResources \) -prune -exec rm -rf {} +
A="$STAGE/Payload/Tetherly.app"
[ -f "$A/Info.plist" ] && [ -f "$A/Tetherly" ] || { echo "build-ios: Tetherly.app has no Info.plist or executable" >&2; exit 15; }
chmod 755 "$A/Tetherly"
n=0
for x in "$A"/PlugIns/*.appex; do
  [ -f "$x/Info.plist" ] || continue
  n=$((n+1))
  b="$x/$(basename "$x" .appex)"
  [ -f "$b" ] && chmod 755 "$b"
done
[ $n -ge 1 ] || { echo "build-ios: no app extension under PlugIns (the share extension is missing)" >&2; exit 15; }
(cd "$STAGE" && zip -qry -X Tetherly.ipa Payload) || { echo "build-ios: zip failed" >&2; exit 16; }
cp "$STAGE/Tetherly.ipa" "$PART" || exit 16
echo "build-ios: packed $(du -h "$PART" | cut -f1) with $n extension(s)"
`;

function wsl(args, opts = {}) {
  return spawnSync("wsl.exe", ["-d", DISTRO, "--", ...args], { encoding: "utf8", windowsHide: true, ...opts });
}

// wsl.exe passes arguments through a shell, which eats backslashes: forward slashes go in.
function toWsl(p) {
  const r = wsl(["wslpath", "-u", p.split(path.sep).join("/")]);
  const out = (r.stdout || "").trim();
  if (r.status !== 0 || !out.startsWith("/")) fail(`wslpath could not map ${p}: ${(r.stderr || "").trim()}`);
  return out;
}

function fail(msg) {
  console.error(`\nbuild-ios: ${msg}\n`);
  console.error("Set TETHERLY_SKIP_IOS_BUILD=1 to build the PC app with the IPA that is there (dev builds).");
  process.exit(1);
}

function now() {
  return new Date().toISOString().replace(/\.\d{3}Z$/, "Z");
}

function bundleVersion() {
  try {
    const t = fs.readFileSync(path.join(iosDir, "Info.plist"), "utf8");
    const m = t.match(/<key>CFBundleShortVersionString<\/key>\s*<string>([^<]*)<\/string>/);
    return m && !m[1].includes("$(") ? m[1] : "";
  } catch {
    return "";
  }
}

async function download(url, sha256, dest) {
  const r = await fetch(url, { redirect: "follow" });
  if (!r.ok) fail(`${url}: HTTP ${r.status}`);
  const data = Buffer.from(await r.arrayBuffer());
  const got = createHash("sha256").update(data).digest("hex");
  if (got !== sha256) fail(`${url}: SHA-256 is ${got}, ios-pin.json expects ${sha256}`);
  fs.mkdirSync(path.dirname(dest), { recursive: true });
  fs.writeFileSync(`${dest}.part`, data);
  fs.renameSync(`${dest}.part`, dest);
}

/// ios-pin.json: {"repo", "tag", "asset", "sha256"}. The IPA is the release asset
/// https://github.com/<repo>/releases/download/<tag>/<asset>, refused unless its SHA-256 matches.
export function readPin(text) {
  const pin = JSON.parse(text.replace(/^\uFEFF/, ""));
  for (const k of ["repo", "tag", "asset", "sha256"]) {
    if (typeof pin[k] !== "string" || pin[k].trim() === "") throw new Error(`ios-pin.json has no "${k}"`);
  }
  const sha256 = pin.sha256.trim().toLowerCase();
  if (!/^[0-9a-f]{64}$/.test(sha256)) {
    throw new Error(
      `ios-pin.json has no SHA-256 for ${pin.asset} of ${pin.repo} ${pin.tag} yet (it says "${pin.sha256}"). ` +
        `Put the hash from that release's SHA256SUMS.txt in "sha256"; the build never bundles an unverified IPA.`,
    );
  }
  return { ...pin, sha256, url: `https://github.com/${pin.repo}/releases/download/${pin.tag}/${pin.asset}` };
}

async function fetchPinned() {
  let pin;
  try {
    pin = readPin(fs.readFileSync(pinFile, "utf8"));
  } catch (e) {
    fail(e.message);
  }
  const have = fs.existsSync(ipa) && createHash("sha256").update(fs.readFileSync(ipa)).digest("hex") === pin.sha256;
  if (have) {
    console.log(`build-ios: Tetherly.ipa already matches the pinned release ${pin.tag}`);
    return;
  }
  console.log(`build-ios: downloading ${pin.url}`);
  await download(pin.url, pin.sha256, ipa);
  // a stamp from a local build describes some other IPA
  fs.rmSync(sidecar, { force: true });
  console.log(`build-ios: wrote ${ipa} (${(fs.statSync(ipa).size / 1048576).toFixed(1)} MB, ${pin.repo} ${pin.tag}, SHA-256 checked)`);
}

async function main() {
  const force = process.argv.includes("--force");
  if (process.env.TETHERLY_SKIP_IOS_BUILD === "1") {
    const has = fs.existsSync(ipa);
    console.warn(`build-ios: TETHERLY_SKIP_IOS_BUILD=1: the iPhone app is not built; ${has ? "the existing IPA is bundled as it is" : "there is no IPA to bundle"}`);
    return;
  }
  if (force && process.argv.includes("--pinned")) fail("--force and --pinned do not go together");
  if (process.argv.includes("--pinned") || !fs.existsSync(iosDir)) {
    if (!process.argv.includes("--pinned")) console.log(`build-ios: no tetherly-ios checkout at ${iosDir}: using the release pinned in ios-pin.json`);
    return fetchPinned();
  }
  // libopus is fetched into the checkout, not stored in it; the source hash covers it
  if (!fs.existsSync(path.join(iosDir, "Sources", "COpus", "include", "opus.h"))) {
    console.log("build-ios: fetching libopus into the tetherly-ios checkout");
    const f = wsl(["bash", "-l", toWsl(path.join(iosDir, "scripts", "fetch-opus.sh"))], { stdio: "inherit" });
    if (f.status !== 0) fail("scripts/fetch-opus.sh failed in the tetherly-ios checkout");
  }
  const current = hashSources(iosDir);
  const v = verdict(fs.existsSync(ipa), readStamp(sidecar), current);
  if (v === "fresh" && !force) {
    console.log(`build-ios: Tetherly.ipa is up to date (${current.slice(0, 12)})`);
    return;
  }
  console.log(`build-ios: Tetherly.ipa is ${force ? "forced" : v}: building the iPhone app with xtool in WSL ${DISTRO}`);

  const probe = wsl(["true"]);
  if (probe.error) fail(`wsl.exe could not run (${probe.error.message}). Install WSL with the ${DISTRO} distro and xtool.`);
  if (probe.status !== 0) fail(`WSL distro ${DISTRO} did not start (exit ${probe.status}): ${(probe.stderr || probe.stdout || "").replace(/\0/g, "").trim()}`);

  const script = path.join(os.tmpdir(), `tetherly-build-ios-${process.pid}.sh`);
  fs.writeFileSync(script, BASH.replace(/\r\n/g, "\n"));
  const part = `${ipa}.part`;
  fs.mkdirSync(path.dirname(ipa), { recursive: true });
  fs.rmSync(part, { force: true });
  let r;
  try {
    r = wsl(["bash", "-l", toWsl(script), toWsl(iosDir), toWsl(part)], { stdio: "inherit" });
  } finally {
    fs.rmSync(script, { force: true });
  }
  if (r.error) fail(`wsl.exe failed: ${r.error.message}`);
  if (r.status !== 0 || !fs.existsSync(part)) {
    fs.rmSync(part, { force: true });
    fail(`the iPhone app build failed (exit ${r.status}). The old IPA was not touched${v === "fresh" ? "" : " and is not bundled: build.rs refuses it"}.`);
  }
  // sources edited during the build: the stamp must describe what was built
  const after = hashSources(iosDir);
  if (after !== current) {
    fs.rmSync(part, { force: true });
    fail("the iOS sources changed while they were being built; run the build again");
  }
  fs.renameSync(part, ipa);
  const stamp = { format: FORMAT, hash: current, bundle_version: bundleVersion(), built_at: now() };
  fs.writeFileSync(sidecar, JSON.stringify(stamp, null, 2));
  console.log(`build-ios: wrote ${ipa} (${(fs.statSync(ipa).size / 1048576).toFixed(1)} MB, unsigned, sources ${current.slice(0, 12)})`);
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  await main();
}
