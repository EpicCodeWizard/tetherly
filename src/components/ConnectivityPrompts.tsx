import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

import type { ConnectivityState, ModalEvent, SoftKind } from "../lib/types";

// The hard prompt shows while nothing reaches the phone and cannot be dismissed. Soft prompts
// come from the backend only when their condition first appears; a skip lasts until it clears.
export default function ConnectivityPrompts() {
  const [hard, setHard] = useState(false);
  const [open, setOpen] = useState<SoftKind[]>([]);
  const [label, setLabel] = useState("");
  const [name, setName] = useState("");
  const [busy, setBusy] = useState(false);
  const [note, setNote] = useState("");

  useEffect(() => {
    let alive = true;
    const apply = (s: ConnectivityState) => {
      setHard(s.decision.hard);
      setOpen(s.open);
      setLabel(s.network_label);
    };
    const listeners = [
      listen<ConnectivityState>("connectivity://state", (ev) => apply(ev.payload)),
      listen<ModalEvent>("connectivity://modal", (ev) => {
        const m = ev.payload;
        setLabel(m.network_label);
        setOpen((cur) => (m.show ? (cur.includes(m.kind) ? cur : [...cur, m.kind]) : cur.filter((k) => k !== m.kind)));
      }),
    ];
    Promise.all(listeners)
      .then(() => invoke<ConnectivityState>("connectivity_state"))
      .then((s) => alive && apply(s))
      .catch(() => {});
    return () => {
      alive = false;
      for (const l of listeners) void l.then((off) => off());
    };
  }, []);

  useEffect(() => {
    if (open.includes("run_standard")) setName(label);
  }, [open, label]);

  function skip(kind: SoftKind) {
    setOpen((cur) => cur.filter((k) => k !== kind));
    void invoke("connectivity_dismiss", { kind });
  }

  async function runStandard() {
    setBusy(true);
    setNote("Testing every way to reach the phone. This takes about 2 minutes.");
    try {
      const r = await invoke<{ message: string }>("connectivity_run_standard", { name });
      setNote(r.message);
    } catch (e) {
      setNote(String(e));
    } finally {
      setBusy(false);
      setOpen((cur) => cur.filter((k) => k !== "run_standard"));
    }
  }

  if (hard) {
    return (
      <div className="modal-backdrop" role="alertdialog" aria-modal="true" aria-labelledby="conn-hard">
        <div className="modal">
          <h3 id="conn-hard">Connect your iPhone</h3>
          <p>Pair over Bluetooth or plug in the cable, and open Tetherly on the phone.</p>
          <p className="note">This closes by itself once the phone is reachable.</p>
        </div>
      </div>
    );
  }

  const kind = open[0];
  if (!kind && !busy && !note) return null;
  if (!kind) {
    return note ? (
      <div className="modal-backdrop" role="dialog" aria-modal="true">
        <div className="modal">
          <p>{note}</p>
          <div className="modal-actions">
            <button disabled={busy} onClick={() => setNote("")}>
              Close
            </button>
          </div>
        </div>
      </div>
    ) : null;
  }

  return (
    <div className="modal-backdrop" role="dialog" aria-modal="true" aria-labelledby="conn-soft">
      <div className="modal">
        {kind === "connect_bluetooth" ? (
          <>
            <h3 id="conn-soft">Connect Bluetooth</h3>
            <p>Turn on Bluetooth on both devices and pair your iPhone with this PC. Tetherly then reaches the phone without the cable.</p>
            <div className="modal-actions">
              <button onClick={() => skip("connect_bluetooth")}>Skip</button>
            </div>
          </>
        ) : (
          <>
            <h3 id="conn-soft">No saved connection works here</h3>
            <p>Run a standard test to find the best way to reach your phone on this network and save it.</p>
            <label>
              Name <input value={name} onChange={(e) => setName(e.target.value)} disabled={busy} />
            </label>
            {note && <p className="note">{note}</p>}
            <div className="modal-actions">
              <button disabled={busy} onClick={() => skip("run_standard")}>
                Skip
              </button>
              <button disabled={busy} onClick={() => void runStandard()}>
                Run test
              </button>
            </div>
          </>
        )}
      </div>
    </div>
  );
}
