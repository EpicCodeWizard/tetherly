import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

import type { ConnectivityState } from "../lib/types";

interface ProfileMatch {
  profile: { name: string; method: string | null };
}

// Pinned above everything (prompts included): which of the three ways to the phone are up and
// which one is in use. Order: cable, then the saved network link, then Bluetooth.
export default function ConnectionStatus() {
  const [s, setS] = useState<ConnectivityState | null>(null);
  const [link, setLink] = useState<ProfileMatch | null>(null);
  const [probing, setProbing] = useState(false);
  const [probeNote, setProbeNote] = useState("");

  useEffect(() => {
    let alive = true;
    const apply = (next: ConnectivityState) => {
      if (!alive) return;
      setS(next);
      invoke<ProfileMatch | null>("profile_for_current_network")
        .then((m) => alive && setLink(m))
        .catch(() => alive && setLink(null));
    };
    const off = listen<ConnectivityState>("connectivity://state", (ev) => apply(ev.payload));
    off
      .then(() => invoke<ConnectivityState>("connectivity_state"))
      .then(apply)
      .catch(() => {});
    return () => {
      alive = false;
      void off.then((f) => f());
    };
  }, []);

  async function runProbe() {
    if (!s) return;
    setProbing(true);
    setProbeNote("Link probe running. This takes 2 to 4 minutes; keep Tetherly open on the phone.");
    try {
      const r = await invoke<{ message: string }>("connectivity_run_standard", { name: s.network_label || "Link probe" });
      setProbeNote(`Link probe: ${r.message}`);
    } catch (e) {
      setProbeNote(`Link probe failed: ${String(e)}`);
    } finally {
      setProbing(false);
    }
  }

  if (!s) return null;
  const f = s.facts;
  const method = link?.profile.method;
  const using = f.wired
    ? "Cable"
    : f.wifi && method
      ? `Network link: ${method}`
      : f.bluetooth
        ? "Bluetooth"
        : "None";
  const time = new Date(s.at_ms).toLocaleTimeString();

  return (
    <div className="conn-bar" role="status" aria-live="polite">
      <div className="conn-using">
        <span className={`dot ${using === "None" ? "exited" : "running"}`} />
        <strong>Using: {using}</strong>
        {s.checking && <span className="note">checking</span>}
        <button className="conn-probe" disabled={probing || (!f.wired && !f.bluetooth)} onClick={() => void runProbe()}>
          {probing ? "Probing" : "Run link probe"}
        </button>
      </div>
      <div className="conn-facts">
        <Fact on={f.wired} name="Cable" />
        <Fact on={f.bluetooth} name="Bluetooth" />
        <Fact on={f.wifi} name={method ? `Network (${method})` : "Network"} />
      </div>
      <div className="note">
        {s.network_label || "No network"} · updated {time} ({s.reason})
        {s.auto && " · " + autoText(s.auto)}
      </div>
      {probeNote && <div className="note">{probeNote}</div>}
    </div>
  );
}

function Fact({ on, name }: { on: boolean; name: string }) {
  return (
    <span className="conn-fact">
      <span className={`dot ${on ? "running" : ""}`} />
      {name} {on ? "on" : "off"}
    </span>
  );
}

function autoText(a: NonNullable<ConnectivityState["auto"]>): string {
  switch (a.result) {
    case "activated":
      return `quick check: using ${a.name} (${a.method})`;
    case "none_work":
      return `quick check: ${a.message}`;
    case "skipped":
      return `quick check skipped: ${a.reason}`;
  }
}
