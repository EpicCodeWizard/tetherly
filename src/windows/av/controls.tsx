import { useEffect, useRef, type ReactNode } from "react";

import Tooltip from "../../ui/Tooltip";
import { t } from "../../i18n";
import { Glyph } from "../../ui/controls/glyphs";
import UiSelect, { type Choice } from "../../ui/controls/Select";
import UiSlider from "../../ui/controls/Slider";
import UiSwitch from "../../ui/controls/Switch";
import { TextField } from "../../ui/controls/TextField";

// iOS Settings grouped list, shared by the camera and microphone windows

export type { Choice };
export const Select = UiSelect;
export const Slider = UiSlider;
export const Switch = UiSwitch;
export const Field = TextField;

export function Group({ title, footer, children }: { title?: string; footer?: ReactNode; children: ReactNode }) {
  return (
    <section className="av-group">
      {title && <h3 className="av-group-title">{title}</h3>}
      <div className="av-list">{children}</div>
      {footer && <p className="av-foot">{footer}</p>}
    </section>
  );
}

export function WarnIcon({ text = t("settings.asksFirst") }: { text?: string }) {
  return (
    <Tooltip text={text} className="av-warn-tip">
      <span className="av-warn" role="img" aria-label={text} tabIndex={0}>
        <Glyph name="warning" size={15} />
      </span>
    </Tooltip>
  );
}

export function Row({
  label,
  detail,
  warn,
  children,
  stacked,
}: {
  label: ReactNode;
  detail?: ReactNode;
  warn?: boolean;
  children?: ReactNode;
  stacked?: boolean;
}) {
  return (
    <div className={`av-row${stacked ? " av-row-stacked" : ""}`}>
      <div className="av-label">
        <span className="av-label-text">
          {label}
          {warn && <WarnIcon />}
        </span>
        {detail && <span className="av-detail">{detail}</span>}
      </div>
      {children !== undefined && <div className="av-control">{children}</div>}
    </div>
  );
}

/** A whole row that is a button, as iOS Settings draws Reset and similar actions. */
export function ActionRow({ label, onClick, disabled, destructive }: { label: string; onClick: () => void; disabled?: boolean; destructive?: boolean }) {
  return (
    <button type="button" className={`av-row av-action${destructive ? " destructive" : ""}`} disabled={disabled} onClick={onClick}>
      {label}
    </button>
  );
}

export interface Ask {
  title: string;
  message: string;
  go: () => void;
  /** The confirming button; "Use anyway" by default. */
  action?: string;
}

export function Confirm({ ask, onClose }: { ask: Ask | null; onClose: () => void }) {
  // callers pass a new onClose each render; the effect must run once per dialog, not per render
  const close = useRef(onClose);
  close.current = onClose;
  useEffect(() => {
    if (!ask) return;
    const back = document.activeElement as HTMLElement | null;
    const k = (e: KeyboardEvent) => {
      if (e.key === "Escape") close.current();
      // two buttons: keep Tab between them
      if (e.key === "Tab") {
        const b = [...document.querySelectorAll<HTMLButtonElement>(".av-dialog button")];
        const i = b.indexOf(document.activeElement as HTMLButtonElement);
        e.preventDefault();
        b[(i + (e.shiftKey ? b.length - 1 : 1)) % b.length]?.focus();
      }
    };
    window.addEventListener("keydown", k);
    return () => {
      window.removeEventListener("keydown", k);
      back?.focus();
    };
  }, [ask]);
  if (!ask) return null;
  return (
    <div className="av-scrim" onClick={onClose}>
      <div className="av-dialog" role="alertdialog" aria-modal="true" aria-labelledby="av-dialog-title" aria-describedby="av-dialog-text" onClick={(e) => e.stopPropagation()}>
        <h4 id="av-dialog-title">{ask.title}</h4>
        <p id="av-dialog-text">{ask.message}</p>
        <div className="av-dialog-buttons">
          <button type="button" className="av-alert-btn" autoFocus onClick={onClose}>
            {t("common.cancel")}
          </button>
          <button
            type="button"
            className="av-alert-btn destructive"
            onClick={() => {
              onClose();
              ask.go();
            }}
          >
            {ask.action ?? t("settings.useAnyway")}
          </button>
        </div>
      </div>
    </div>
  );
}
