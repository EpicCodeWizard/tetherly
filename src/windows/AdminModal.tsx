import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

import { ADMIN_TEXT, adminItems, adminNote, type AdminState } from "./adminsetup";
import { t } from "../i18n";

/** setup_batch.rs's admin state: `admin_status`, then `admin://status`. */
export function useAdmin() {
  const [state, setState] = useState<AdminState | null>(null);
  useEffect(() => {
    let alive = true;
    const off = listen<AdminState>("admin://status", (ev) => setState(ev.payload));
    void off
      .then(() => invoke<AdminState>("admin_status"))
      .then((s) => alive && setState(s))
      .catch(() => {});
    return () => {
      alive = false;
      void off.then((f) => f());
    };
  }, []);
  // the backend emits the new state as well; the reply covers a missed event
  const retry = useCallback(() => {
    void invoke<AdminState>("admin_retry")
      .then(setState)
      .catch(() => {});
  }, []);
  const dismiss = useCallback(() => {
    void invoke<AdminState>("admin_dismiss")
      .then(setState)
      .catch(() => {});
  }, []);
  return { admin: state, retry, dismiss };
}

/** The admin step was declined, failed or is not available: what won't work, Retry and
 * Continue anyway. Closes by itself once Retry sets everything up. */
export default function AdminModal({ state, onRetry, onDismiss }: { state: AdminState; onRetry: () => void; onDismiss: () => void }) {
  const primary = useRef<HTMLButtonElement>(null);
  const box = useRef<HTMLDivElement>(null);
  const items = adminItems(state.missing);

  useEffect(() => {
    const before = document.activeElement as HTMLElement | null;
    primary.current?.focus();
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") onDismiss();
      // keep Tab inside the dialog
      if (e.key === "Tab" && box.current) {
        const f = [...box.current.querySelectorAll<HTMLElement>("button:not(:disabled)")];
        if (!f.length) return;
        const i = f.indexOf(document.activeElement as HTMLElement);
        if (e.shiftKey && i <= 0) { e.preventDefault(); f[f.length - 1].focus(); }
        else if (!e.shiftKey && i === f.length - 1) { e.preventDefault(); f[0].focus(); }
      }
    };
    window.addEventListener("keydown", onKey);
    return () => {
      window.removeEventListener("keydown", onKey);
      before?.focus?.();
    };
  }, [onDismiss]);

  return (
    <div className="modal-scrim">
      <div className="modal" role="dialog" aria-modal="true" aria-labelledby="admin-title" aria-describedby="admin-body" ref={box}>
        <h2 id="admin-title" className="modal-title display">{ADMIN_TEXT.title}</h2>
        <p id="admin-body" className="modal-body">{ADMIN_TEXT.intro}</p>
        <ul className="modal-list">
          {items.map((i) => (
            <li key={i.id}>
              <span className="modal-list-label">{i.label}</span>
              {i.needs && <span className="modal-list-needs">{t("admin.needs", { needs: i.needs })}</span>}
            </li>
          ))}
        </ul>
        {!state.busy && <p className="modal-note" role="status">{adminNote(state)}</p>}
        <div className="modal-actions">
          <button className="modal-btn" onClick={onDismiss}>
            {ADMIN_TEXT.continueAnyway}
          </button>
          <button ref={primary} className="modal-btn modal-btn-primary" onClick={onRetry} disabled={state.busy}>
            {state.busy ? ADMIN_TEXT.retrying : ADMIN_TEXT.retry}
          </button>
        </div>
      </div>
    </div>
  );
}
