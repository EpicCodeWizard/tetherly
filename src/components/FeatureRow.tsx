import { memo, useState, type Dispatch } from "react";
import { invoke } from "@tauri-apps/api/core";

import AudioOutputPanel from "./AudioOutputPanel";
import ContactsPanel from "./ContactsPanel";
import GeneralInfo from "./GeneralInfo";
import PhotosPanel from "./PhotosPanel";
import SettingsForm from "./SettingsForm";
import SpeakerStatus from "./SpeakerStatus";
import { isLive, statusText, type RowMsg, type RowState } from "../lib/rows";
import type { ActionResult, Feature, Status } from "../lib/types";

interface Action {
  id: string;
  label: string;
  kind: "call" | "command";
  input: string | null;
}

function actionsOf(f: Feature): Action[] {
  return [
    ...f.commands.map((c): Action => ({ id: c.id, label: c.label, kind: "command", input: c.input })),
    ...f.actions.map((a): Action => ({ id: a.id, label: a.label, input: a.input, kind: "call" })),
  ];
}

interface ActionButtonProps {
  feature: Feature;
  action: Action;
  row: RowState;
  onResult: (text: string) => void;
  onError: (text: string) => void;
}

function ActionButton({ feature, action, row, onResult, onError }: ActionButtonProps) {
  const [busy, setBusy] = useState(false);
  const [value, setValue] = useState("");

  // commands go to the running feature; actions need the feature built in
  const usable = action.kind === "command" ? row.state === "starting" || row.state === "running" : feature.available;

  async function run() {
    onError("");
    setBusy(true);
    try {
      const res = await invoke<ActionResult>("run_action", {
        id: feature.id,
        action: action.id,
        input: action.input ? value : null,
      });
      if (res.sent != null) return;
      const out = res.stdout.trim() || res.stderr.trim();
      const tail = res.timed_out ? " (timed out)" : res.code ? ` (code ${res.code})` : "";
      onResult(`${action.label}${tail}:\n${out}`);
    } catch (e) {
      onError(String(e));
    } finally {
      setBusy(false);
    }
  }

  return (
    <>
      {action.input && (
        <input placeholder={action.input} size={14} value={value} onChange={(e) => setValue(e.target.value)} />
      )}
      <button disabled={busy || !usable} onClick={run}>
        {action.label}
      </button>
    </>
  );
}

interface Props {
  feature: Feature;
  row: RowState;
  dispatch: Dispatch<RowMsg>;
}

function FeatureRow({ feature: f, row, dispatch }: Props) {
  const [err, setErr] = useState("");
  const [showSettings, setShowSettings] = useState(false);
  const [showPhotos, setShowPhotos] = useState(false);
  const [showContacts, setShowContacts] = useState(false);
  const [showOutput, setShowOutput] = useState(false);
  const playsAudio = f.id === "screen-audio" || f.id === "airplay-audio";
  const live = isLive(row.state);

  async function toggle() {
    setErr("");
    try {
      const status = await invoke<Status>(live ? "stop_feature" : "start_feature", { id: f.id });
      dispatch({ type: "status", id: f.id, status });
    } catch (e) {
      setErr(String(e));
    }
  }

  const note = f.unavailable
    ? `${f.unavailable} ${f.note}`.trim()
    : !f.available
      ? `Not available in this build yet. ${f.note}`.trim()
      : f.note;

  return (
    <div className="row">
      <div className="head">
        <span className="label">{f.label}</span>
        <span className="status">
          <span className={`dot ${row.state}`} />
          <span>{statusText(row)}</span>
        </span>
        <button
          disabled={row.state === "stopping" || row.state === "not_stopped" || (!live && !f.available)}
          onClick={toggle}
        >
          {live ? "Stop" : "Start"}
        </button>
        {actionsOf(f).map((a) => (
          <ActionButton
            key={`${a.kind}:${a.id}`}
            feature={f}
            action={a}
            row={row}
            onResult={(text) => dispatch({ type: "notice", id: f.id, text })}
            onError={setErr}
          />
        ))}
        {f.feature === "photos" && (
          <button onClick={() => setShowPhotos(!showPhotos)}>{showPhotos ? "Hide photos" : "Browse"}</button>
        )}
        {f.feature === "contacts" && (
          <button onClick={() => setShowContacts(!showContacts)}>{showContacts ? "Hide contacts" : "Show contacts"}</button>
        )}
        {playsAudio && <button onClick={() => setShowOutput(!showOutput)}>{showOutput ? "Hide output" : "Output"}</button>}
        {f.settings && <button onClick={() => setShowSettings(!showSettings)}>Settings</button>}
      </div>
      {note && <div className="note">{note}</div>}
      {showSettings && <SettingsForm feature={f.feature} />}
      {showPhotos && <PhotosPanel />}
      {showContacts && <ContactsPanel />}
      {showOutput && <AudioOutputPanel />}
      {row.status && f.id === "device-status" && <GeneralInfo status={row.status} />}
      {row.status && f.id === "bluetooth-speaker" && live && <SpeakerStatus status={row.status} />}
      {row.status && f.id !== "device-status" && f.id !== "bluetooth-speaker" && (
        <div className="latest">{JSON.stringify(row.status)}</div>
      )}
      {row.notice && <div className="latest">{row.notice}</div>}
      <div className="err">{err}</div>
    </div>
  );
}

export default memo(FeatureRow);
