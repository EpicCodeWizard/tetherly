import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { digitsOf, formatNumber, formatTyped, labelText, type Page } from "./api";
import { t } from "../../i18n";
import { DeleteLeft, PersonCircle, PhoneFill } from "./icons";

export const KEYS: [string, string][] = [
  ["1", ""],
  ["2", "ABC"],
  ["3", "DEF"],
  ["4", "GHI"],
  ["5", "JKL"],
  ["6", "MNO"],
  ["7", "PQRS"],
  ["8", "TUV"],
  ["9", "WXYZ"],
  ["*", ""],
  ["0", "+"],
  ["#", ""],
];

interface GridProps {
  onKey: (k: string) => void;
  /** In-call: dark glass keys. */
  dark?: boolean;
  /** In-call tones: a key fires as it goes down, as on the iPhone, and 0 never becomes +. */
  onPress?: boolean;
}

/** The 3 by 4 dial pad. Holding 0 types +. */
export function DialGrid({ onKey, dark, onPress }: GridProps) {
  const hold = useRef<number | null>(null);
  const held = useRef(false);
  const down = (k: string) => {
    held.current = false;
    if (onPress) {
      held.current = true;
      onKey(k);
      return;
    }
    if (k !== "0") return;
    hold.current = window.setTimeout(() => {
      held.current = true;
      onKey("+");
    }, 600);
  };
  const up = (k: string) => {
    if (hold.current) window.clearTimeout(hold.current);
    hold.current = null;
    if (!held.current) onKey(k);
  };
  return (
    <div className={`ph-dial ${dark ? "dark" : ""}`}>
      {KEYS.map(([k, letters]) => (
        <button
          key={k}
          className={`ph-key ${k === "*" ? "star" : k === "#" ? "hash" : ""}`}
          onPointerDown={() => down(k)}
          onPointerUp={() => up(k)}
          onPointerLeave={() => hold.current && window.clearTimeout(hold.current)}
          // Enter or Space on a focused key: a click with no pointer behind it
          onClick={(e) => e.detail === 0 && onKey(k)}
          aria-label={k}
        >
          <span className="ph-key-digit">{k === "*" ? "∗" : k}</span>
          {letters && <span className="ph-key-letters">{letters}</span>}
        </button>
      ))}
    </div>
  );
}

interface Props {
  lastDialed: string | null;
  onCall: (number: string) => void;
  active: boolean;
  /** Kept by the window so a tel: link can fill it and it survives tab switches. */
  typed: string;
  setTyped: (f: (t: string) => string) => void;
  /** The suggested contact, clicked: its card in Contacts. */
  onOpenContact?: (m: { id: string; hasPhoto: boolean; name: string; number: string; label: string }) => void;
}

interface Match {
  id: string;
  hasPhoto: boolean;
  name: string;
  number: string;
  label: string;
}

export default function Keypad({ lastDialed, onCall, active, typed, setTyped, onOpenContact }: Props) {
  const [match, setMatch] = useState<Match | null>(null);

  const add = (k: string) => setTyped((s) => (s.length < 32 ? s + k : s));
  const back = () => setTyped((s) => s.slice(0, -1));

  const call = () => {
    if (!typed) {
      // as on the iPhone: the first press brings back the last number dialed
      if (lastDialed) setTyped(() => lastDialed.replace(/[^\d+*#]/g, ""));
      return;
    }
    onCall(typed);
  };

  // the PC keyboard types too
  const keys = useRef({ add, back, call, setTyped });
  keys.current = { add, back, call, setTyped };
  useEffect(() => {
    if (!active) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.ctrlKey || e.metaKey || e.altKey) return;
      const el = e.target as HTMLElement | null;
      if (el?.closest?.("input, textarea, select, [contenteditable]")) return;
      // a button reached by Tab takes its own Enter; one just clicked with the mouse does not, so Enter still dials
      const b = el?.closest?.("button, [role=button], [role=tab]");
      if (e.key === "Enter" && b?.matches(":focus-visible")) return;
      const k = keys.current;
      if (/^[0-9*#+]$/.test(e.key)) k.add(e.key);
      else if (e.key === "Backspace") k.back();
      else if (e.key === "Enter") k.call();
      else if (e.key === "Escape") k.setTyped(() => "");
      else return;
      e.preventDefault();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [active]);

  // contact suggestion as you type
  useEffect(() => {
    const d = digitsOf(typed);
    if (d.length < 3) {
      setMatch(null);
      return;
    }
    let live = true;
    const timer = window.setTimeout(async () => {
      const p = await invoke<Page>("contacts_list", { query: d, offset: 0, limit: 1 }).catch(() => null);
      const s = p?.items[0];
      if (!live) return;
      if (s && s.phone) {
        const c = await invoke<{ phones: { label: string; value: string }[] } | null>("contacts_get", { id: s.id }).catch(() => null);
        const ph = c?.phones.find((x) => digitsOf(x.value).includes(d)) ?? { label: "", value: s.phone };
        if (live) setMatch({ id: s.id, hasPhoto: s.has_photo, name: s.name, number: ph.value, label: ph.label });
      } else setMatch(null);
    }, 120);
    return () => {
      live = false;
      window.clearTimeout(timer);
    };
  }, [typed]);

  return (
    <div className="ph-keypad">
      <div className="ph-kp-display">
        <div className={`ph-kp-number ${typed.length > 13 ? "small" : ""}`} role="status" aria-live="polite" aria-label={t("phone.keypad.number")}>
          {formatTyped(typed)}
        </div>
        {typed && match && (
          <button
            className="ph-kp-match"
            onClick={() => (onOpenContact ? onOpenContact(match) : setTyped(() => match.number.replace(/[^\d+*#]/g, "")))}
            aria-label={t("phone.keypad.match", { name: match.name, label: labelText(match.label) || t("phone.labels.phone"), number: formatNumber(match.number) })}
          >
            <PersonCircle size={22} />
            <span className="name">{match.name}</span>
            <span className="num">{formatNumber(match.number)}</span>
          </button>
        )}
      </div>
      <DialGrid onKey={add} />
      <div className="ph-kp-bottom">
        <span />
        <button className="ph-key ph-call-btn" onClick={call} aria-label={t("phone.keypad.call")}>
          <PhoneFill size={38} />
        </button>
        {typed ? (
          <button className="ph-kp-del" onClick={back} onDoubleClick={() => setTyped(() => "")} aria-label={t("common.delete")}>
            <DeleteLeft size={34} />
          </button>
        ) : (
          <span />
        )}
      </div>
    </div>
  );
}
