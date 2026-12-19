import { useEffect, useState } from "react";

import { Glyph } from "./glyphs";
import "./controls.css";
import { t } from "../../i18n";

interface FieldProps {
  value: string;
  /** Called on Enter or when focus leaves, only if the text changed. */
  onCommit: (v: string) => void;
  numeric?: boolean;
  min?: number;
  max?: number;
  step?: number;
  unit?: string;
  disabled?: boolean;
  wide?: boolean;
  label?: string;
}

const NUMBER = /^-?(\d+\.?\d*|\.\d+)$/;

/**
 * Right-aligned iOS text field. Numeric fields take digits only, step with the up and down arrows
 * and fall back to the last value when the text is not a number. Escape undoes the edit.
 */
export function TextField({ value, onCommit, numeric, min, max, step, unit, disabled, wide, label }: FieldProps) {
  const [draft, setDraft] = useState(value);
  useEffect(() => setDraft(value), [value]);

  const commit = () => {
    const t = draft.trim();
    if (numeric && t !== "" && !NUMBER.test(t)) {
      setDraft(value);
      return;
    }
    if (draft !== value) onCommit(draft);
  };

  const nudge = (dir: 1 | -1) => {
    const n = Number(draft);
    if (!Number.isFinite(n)) return;
    let v = n + dir * (step ?? 1);
    if (min !== undefined) v = Math.max(min, v);
    if (max !== undefined) v = Math.min(max, v);
    setDraft(String(Math.round(v * 1e6) / 1e6));
  };

  return (
    <span className={`ui-field${wide ? " wide" : ""}${disabled ? " disabled" : ""}`}>
      <input
        type="text"
        inputMode={numeric ? "decimal" : undefined}
        value={draft}
        disabled={disabled}
        aria-label={label}
        spellCheck={false}
        autoComplete="off"
        onChange={(e) => setDraft(numeric ? e.target.value.replace(/[^\d.-]/g, "") : e.target.value)}
        onBlur={commit}
        onKeyDown={(e) => {
          if (e.key === "Enter") (e.target as HTMLInputElement).blur();
          if (e.key === "Escape") setDraft(value);
          if (numeric && (e.key === "ArrowUp" || e.key === "ArrowDown")) {
            e.preventDefault();
            nudge(e.key === "ArrowUp" ? 1 : -1);
          }
        }}
      />
      {unit && <span className="ui-field-unit">{unit}</span>}
    </span>
  );
}

/** iOS search field: magnifier, placeholder, and a clear button once there is text. */
export function SearchField({ value, onChange, placeholder, label }: { value: string; onChange: (v: string) => void; placeholder: string; label: string }) {
  return (
    <span className="ui-search">
      <Glyph name="search" size={16} className="ui-search-glass" />
      <input
        type="text"
        role="searchbox"
        aria-label={label}
        autoComplete="off"
        spellCheck={false}
        placeholder={placeholder}
        value={value}
        onChange={(e) => onChange(e.target.value)}
        onKeyDown={(e) => {
          if (e.key === "Escape" && value) {
            e.preventDefault();
            onChange("");
          }
        }}
      />
      {value && (
        <button type="button" className="ui-search-clear" aria-label={t("common.clearSearch")} onClick={() => onChange("")}>
          <Glyph name="clear" size={16} />
        </button>
      )}
    </span>
  );
}
