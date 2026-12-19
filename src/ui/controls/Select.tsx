import { useCallback, useEffect, useId, useLayoutEffect, useRef, useState, type KeyboardEvent } from "react";
import { createPortal } from "react-dom";

import { Glyph } from "./glyphs";
import "./controls.css";
import { t } from "../../i18n";

export interface Choice {
  value: string;
  label: string;
  /** Picking it asks first; drawn with a warning sign. */
  warn?: boolean;
}

interface Props {
  value: string;
  choices: Choice[];
  onChange: (v: string) => void;
  disabled?: boolean;
  /** Accessible name of the setting, read before the current value. */
  label?: string;
  /** Shown when the value matches no choice. */
  customLabel?: string;
}

const EDGE = 8;
const GAP = 6;
const TYPE_RESET_MS = 600;

/**
 * iOS pop-up button: the value with an up-down chevron, opening a menu with a checkmark on the
 * current item. Keyboard: Enter, Space or the arrows open it; in the menu the arrows, Home and End
 * move, letters jump, Enter or Space pick, Escape and Tab close.
 */
export default function Select({ value, choices, onChange, disabled, label, customLabel = t("common.custom") }: Props) {
  const id = useId();
  const listId = `${id}-list`;
  const button = useRef<HTMLButtonElement>(null);
  const menu = useRef<HTMLDivElement>(null);
  const typed = useRef({ text: "", at: 0 });
  const [open, setOpen] = useState(false);
  const [active, setActive] = useState(0);
  const [place, setPlace] = useState<{ x: number; y: number; w: number; maxH: number; above: boolean } | null>(null);

  const selected = choices.findIndex((c) => c.value === value);
  const current = selected >= 0 ? choices[selected] : null;
  const shown = current ? current.label : customLabel;

  const close = useCallback((refocus: boolean) => {
    setOpen(false);
    setPlace(null);
    if (refocus) button.current?.focus();
  }, []);

  const show = (at?: number) => {
    if (disabled || !choices.length) return;
    setActive(at ?? Math.max(0, selected));
    setOpen(true);
  };

  const pick = (i: number) => {
    const c = choices[i];
    close(true);
    if (c && c.value !== value) onChange(c.value);
  };

  // placed after it renders so its own size is known; flips above when there is no room below
  useLayoutEffect(() => {
    if (!open || !button.current || !menu.current) return;
    const b = button.current.getBoundingClientRect();
    const m = menu.current;
    const w = Math.min(Math.max(m.offsetWidth + 1, 220), window.innerWidth - EDGE * 2);
    const natural = m.scrollHeight;
    const below = window.innerHeight - b.bottom - GAP - EDGE;
    const aboveRoom = b.top - GAP - EDGE;
    const above = natural > below && aboveRoom > below;
    const maxH = Math.min(natural, above ? aboveRoom : below);
    const x = Math.min(Math.max(b.right - w, EDGE), window.innerWidth - w - EDGE);
    const y = above ? b.top - GAP - maxH : b.bottom + GAP;
    setPlace({ x, y, w, maxH, above });
    m.focus({ preventScroll: true });
  }, [open]);

  useEffect(() => {
    if (!open) return;
    const down = (e: PointerEvent) => {
      const t = e.target as Node;
      if (menu.current?.contains(t)) return;
      // a press on the button itself toggles through its own click
      if (button.current?.contains(t)) return;
      close(false);
    };
    const away = (e: Event) => {
      if (e.target instanceof Node && menu.current?.contains(e.target)) return;
      close(false);
    };
    const blur = () => close(false);
    document.addEventListener("pointerdown", down, true);
    window.addEventListener("scroll", away, true);
    window.addEventListener("resize", blur);
    window.addEventListener("blur", blur);
    return () => {
      document.removeEventListener("pointerdown", down, true);
      window.removeEventListener("scroll", away, true);
      window.removeEventListener("resize", blur);
      window.removeEventListener("blur", blur);
    };
  }, [open, close]);

  // keep the active item in view while moving with the keyboard
  useEffect(() => {
    if (!open) return;
    document.getElementById(`${id}-${active}`)?.scrollIntoView({ block: "nearest" });
  }, [open, active, id]);

  const onButtonKey = (e: KeyboardEvent) => {
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      show();
    }
  };

  const onMenuKey = (e: KeyboardEvent) => {
    const last = choices.length - 1;
    switch (e.key) {
      case "ArrowDown":
        setActive((a) => Math.min(last, a + 1));
        break;
      case "ArrowUp":
        setActive((a) => Math.max(0, a - 1));
        break;
      case "Home":
      case "PageUp":
        setActive(0);
        break;
      case "End":
      case "PageDown":
        setActive(last);
        break;
      case "Enter":
      case " ":
        pick(active);
        break;
      case "Escape":
        close(true);
        break;
      case "Tab":
        close(true);
        break;
      default: {
        if (e.key.length !== 1 || e.ctrlKey || e.metaKey || e.altKey) return;
        const now = Date.now();
        const t = typed.current;
        t.text = now - t.at > TYPE_RESET_MS ? e.key.toLowerCase() : t.text + e.key.toLowerCase();
        t.at = now;
        // a repeated single letter cycles through the items that start with it
        const repeat = t.text.length > 1 && [...t.text].every((ch) => ch === t.text[0]);
        const needle = repeat ? t.text[0] : t.text;
        const order = choices.map((_, i) => (active + (repeat || t.text.length === 1 ? 1 : 0) + i) % choices.length);
        const hit = order.find((i) => choices[i].label.toLowerCase().startsWith(needle));
        if (hit !== undefined) setActive(hit);
      }
    }
    e.preventDefault();
  };

  return (
    <>
      <button
        ref={button}
        type="button"
        className={`ui-popup${open ? " open" : ""}`}
        disabled={disabled}
        aria-haspopup="listbox"
        aria-expanded={open}
        aria-controls={open ? listId : undefined}
        aria-label={label ? `${label}, ${shown}` : undefined}
        onClick={() => (open ? close(true) : show())}
        onKeyDown={onButtonKey}
      >
        {current?.warn && <Glyph name="warning" size={13} className="ui-popup-warn" />}
        <span className="ui-popup-value">{shown}</span>
        <Glyph name="updown" size={12} className="ui-popup-chevron" />
      </button>
      {open &&
        createPortal(
          <div
            ref={menu}
            id={listId}
            role="listbox"
            tabIndex={-1}
            aria-label={label}
            aria-activedescendant={`${id}-${active}`}
            className={`ui-menu${place ? " shown" : ""}${place?.above ? " above" : ""}`}
            style={place ? { left: place.x, top: place.y, width: place.w, maxHeight: place.maxH } : { left: -9999, top: 0 }}
            onKeyDown={onMenuKey}
          >
            {choices.map((c, i) => (
              <div
                key={c.value}
                id={`${id}-${i}`}
                role="option"
                aria-selected={i === selected}
                className={`ui-menu-item${i === active ? " active" : ""}`}
                onPointerMove={() => i !== active && setActive(i)}
                onClick={() => pick(i)}
              >
                <span className="ui-menu-check">{i === selected && <Glyph name="checkmark" size={15} />}</span>
                <span className="ui-menu-label">{c.label}</span>
                {c.warn && (
                  <>
                    <Glyph name="warning" size={15} className="ui-menu-warn" />
                    <span className="sr-only">{t("common.asksFirst")}</span>
                  </>
                )}
              </div>
            ))}
          </div>,
          document.body,
        )}
    </>
  );
}
