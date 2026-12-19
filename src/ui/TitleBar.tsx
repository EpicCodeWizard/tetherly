import { memo, useEffect, useState, type MouseEvent, type ReactNode } from "react";
import { invoke } from "@tauri-apps/api/core";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { t } from "../i18n";

interface Props {
  /** Left side: the window's title or custom content. */
  children?: ReactNode;
  /** Hide the maximize button (fixed-size windows). */
  noMaximize?: boolean;
  className?: string;
}

/** Windows' own window menu at a screen point (physical pixels). */
function systemMenu(x: number, y: number) {
  void invoke("window_system_menu", { x: Math.round(x), y: Math.round(y) });
}

// one handle per page: a new one each render made the effect below drop and re-add its listener
const win = getCurrentWindow();

/**
 * A title bar for frameless windows that behaves like a native one: drag to move (and snap),
 * double-click to maximize or restore, right-click or Alt+Space for the window menu, plus
 * minimize, maximize/restore and close.
 */
function TitleBar({ children, noMaximize, className }: Props) {
  const w = win;
  const [maximized, setMaximized] = useState(false);

  useEffect(() => {
    let off: (() => void) | undefined;
    let alive = true;
    // a drag-resize sends a resize per step: one isMaximized in flight at a time, and one more
    // after it when steps came in meanwhile
    let inFlight = false;
    let again = false;
    const sync = () => {
      if (inFlight) {
        again = true;
        return;
      }
      inFlight = true;
      void w
        .isMaximized()
        .then((m) => alive && setMaximized(m))
        .catch(() => {})
        .finally(() => {
          inFlight = false;
          if (again && alive) {
            again = false;
            sync();
          }
        });
    };
    sync();
    void w.onResized(sync).then((u) => (alive ? (off = u) : u()));
    // Alt+Space opens the window menu below the title bar's left edge, as on a native window
    const onKey = (e: KeyboardEvent) => {
      if (e.altKey && e.code === "Space") {
        e.preventDefault();
        const r = window.devicePixelRatio || 1;
        systemMenu(window.screenX * r + 8 * r, window.screenY * r + 32 * r);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => {
      alive = false;
      off?.();
      window.removeEventListener("keydown", onKey);
    };
  }, [w]);

  const onContextMenu = (e: MouseEvent) => {
    // the buttons keep the normal behaviour; the drag area gets the window menu
    if ((e.target as HTMLElement).closest("button")) return;
    e.preventDefault();
    const r = window.devicePixelRatio || 1;
    systemMenu(e.screenX * r, e.screenY * r);
  };

  return (
    <header className={`titlebar ${className ?? ""}`} data-tauri-drag-region onContextMenu={onContextMenu}>
      <div className="titlebar-content" data-tauri-drag-region>
        {children}
      </div>
      <div className="titlebar-buttons">
        <button className="tb-btn" aria-label={t("common.minimize")} onClick={() => void w.minimize()}>
          <svg width="14" height="14" viewBox="0 0 10 10"><path d="M1 5h8" stroke="currentColor" strokeWidth="1" /></svg>
        </button>
        {!noMaximize && (
          <button className="tb-btn" aria-label={maximized ? t("common.restore") : t("common.maximize")} onClick={() => void w.toggleMaximize()}>
            {maximized ? (
              <svg width="14" height="14" viewBox="0 0 10 10">
                <rect x="1.5" y="3" width="5.5" height="5.5" rx="1.2" fill="none" stroke="currentColor" strokeWidth="1" />
                <path d="M3.5 3V2.2c0-.4.3-.7.7-.7h3.6c.4 0 .7.3.7.7v3.6c0 .4-.3.7-.7.7H7" fill="none" stroke="currentColor" strokeWidth="1" />
              </svg>
            ) : (
              <svg width="14" height="14" viewBox="0 0 10 10"><rect x="1.5" y="1.5" width="7" height="7" rx="1.5" fill="none" stroke="currentColor" strokeWidth="1" /></svg>
            )}
          </button>
        )}
        <button className="tb-btn tb-close" aria-label={t("common.close")} onClick={() => void w.close()}>
          <svg width="14" height="14" viewBox="0 0 10 10"><path d="M1.5 1.5l7 7M8.5 1.5l-7 7" stroke="currentColor" strokeWidth="1" /></svg>
        </button>
      </div>
    </header>
  );
}

export default memo(TitleBar);
