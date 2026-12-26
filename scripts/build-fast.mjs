#!/usr/bin/env node
// The fast test build with the current iPhone app inside: builds the IPA (build-ios.mjs), then
// tetherly.exe with `cargo build -p tetherly-gpui --profile fast`, then puts Tetherly.ipa next to
// the exe (<exe folder>\ios), where Settings > Reinstall the iPhone app installs it from. The
// phone never goes over USB/IP. (The crate's build.rs copies the IPA there too.)
//
//   node scripts/build-fast.mjs
//
// Uses CARGO_TARGET_DIR like any cargo build; the exe lands in <target>\fast. Plain Node, no
// packages: no npm install needed.

import { spawnSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const appDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const target = process.env.CARGO_TARGET_DIR ? path.resolve(process.env.CARGO_TARGET_DIR) : path.join(appDir, "target");
const exeDir = path.join(target, "fast");
const ipa = path.join(appDir, "resources", "ios", "Tetherly.ipa");

// a CL=/std:c++20 left in the environment breaks the C builds of FFmpeg's shims and libopus
const env = { ...process.env };
delete env.CL;

function run(cmd, args, cwd = appDir) {
  const r = spawnSync(cmd, args, { cwd, stdio: "inherit", shell: true, env });
  if (r.status !== 0) process.exit(r.status ?? 1);
}

run("node", ["scripts/build-ios.mjs"]);
run("cargo", ["build", "-p", "tetherly-gpui", "--profile", "fast"]);

fs.mkdirSync(path.join(exeDir, "ios"), { recursive: true });
for (const f of [ipa, `${ipa}.json`]) {
  if (fs.existsSync(f)) fs.copyFileSync(f, path.join(exeDir, "ios", path.basename(f)));
}
console.log(`build-fast: ${path.join(exeDir, "tetherly.exe")} with ${path.join(exeDir, "ios", "Tetherly.ipa")}`);
