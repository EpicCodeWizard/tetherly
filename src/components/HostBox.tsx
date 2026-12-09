import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { disable, enable, isEnabled } from "@tauri-apps/plugin-autostart";

import type { UpdateInfo } from "../lib/types";
import SettingsForm from "./SettingsForm";

export default function HostBox() {
  const [autostart, setAutostartState] = useState(false);
  const [out, setOut] = useState("");
  const [offered, setOffered] = useState<string | null>(null);
  const [updating, setUpdating] = useState(false);
  const [showSettings, setShowSettings] = useState(false);

  useEffect(() => {
    isEnabled()
      .then(setAutostartState)
      .catch(() => {});
  }, []);

  async function saveBackground() {
    try {
      setOut(await invoke<string>("save_background_list"));
    } catch (e) {
      setOut(String(e));
    }
  }

  async function setAutostart(on: boolean) {
    try {
      await (on ? enable() : disable());
      const now = await isEnabled();
      setAutostartState(now);
      setOut(now ? "Tetherly starts in the background when you sign in." : "Tetherly no longer starts at sign-in.");
    } catch (e) {
      setOut(String(e));
    }
  }

  // nothing is checked until asked; the second click installs what the first one found
  async function update() {
    setUpdating(true);
    try {
      if (offered) {
        setOut(`Downloading ${offered}. Features stop and the installer starts when it is ready.`);
        setOut(await invoke<string>("update_install"));
      } else {
        const u = await invoke<UpdateInfo>("update_check");
        setOffered(u.available);
        setOut(
          u.available
            ? `Version ${u.available} is available (this is ${u.current}).`
            : `Version ${u.current} is up to date.`,
        );
      }
    } catch (e) {
      setOut(`Update check failed: ${e}`);
    } finally {
      setUpdating(false);
    }
  }

  return (
    <div className="row">
      <div className="head">
        <span className="label">Tetherly</span>
        <label>
          <input type="checkbox" checked={autostart} onChange={(e) => void setAutostart(e.target.checked)} />{" "}
          Start at sign-in
        </label>
        <button onClick={saveBackground}>Start what's running now at sign-in</button>
        <button disabled={updating} onClick={update}>
          {offered ? `Install ${offered}` : "Check for updates"}
        </button>
        <button onClick={() => setShowSettings(!showSettings)}>Settings</button>
      </div>
      {out && <div className="note">{out}</div>}
      {showSettings && <SettingsForm feature="tetherly" />}
    </div>
  );
}
