import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";

import type { SettingField } from "../lib/types";

interface FieldProps {
  field: SettingField;
  listId: string;
  onCommit: (value: string) => void;
}

// text and number fields save on Enter or when focus leaves; the rest at once
function Field({ field: f, listId, onCommit }: FieldProps) {
  const [draft, setDraft] = useState(f.value);
  useEffect(() => setDraft(f.value), [f.value]);
  const commit = () => {
    if (draft !== f.value) onCommit(draft);
  };

  if (f.kind === "bool") {
    return <input type="checkbox" checked={f.value === "true"} onChange={(e) => onCommit(String(e.target.checked))} />;
  }
  if (f.kind === "select") {
    return (
      <select value={f.value} onChange={(e) => onCommit(e.target.value)}>
        {f.options.map(([v, label]) => (
          <option key={v} value={v}>
            {label}
          </option>
        ))}
      </select>
    );
  }
  return (
    <>
      <input
        type={f.kind === "number" ? "number" : "text"}
        size={f.kind === "number" ? 6 : 24}
        value={draft}
        list={f.options.length ? listId : undefined}
        onChange={(e) => setDraft(e.target.value)}
        onBlur={commit}
        onKeyDown={(e) => {
          if (e.key === "Enter") commit();
        }}
      />
      {f.options.length > 0 && (
        <datalist id={listId}>
          {f.options.map(([v, label]) => (
            <option key={v} value={v}>
              {label}
            </option>
          ))}
        </datalist>
      )}
    </>
  );
}

export default function SettingsForm({ feature }: { feature: string }) {
  const [fields, setFields] = useState<SettingField[]>([]);
  const [err, setErr] = useState("");

  useEffect(() => {
    invoke<SettingField[]>("feature_settings", { id: feature })
      .then(setFields)
      .catch((e) => setErr(String(e)));
  }, [feature]);

  async function save(key: string, value: string) {
    setErr("");
    try {
      setFields(await invoke<SettingField[]>("set_feature_setting", { id: feature, key, value }));
    } catch (e) {
      setErr(String(e));
    }
  }

  return (
    <div className="settings">
      {fields.map((f) => (
        <div className="setting" key={f.id}>
          <span className="setting-label">{f.label}</span>
          <Field field={f} listId={`${feature}-${f.id}-options`} onCommit={(v) => void save(f.id, v)} />
          {f.note && <span className="note">{f.note}</span>}
        </div>
      ))}
      {err && <div className="err">{err}</div>}
    </div>
  );
}
