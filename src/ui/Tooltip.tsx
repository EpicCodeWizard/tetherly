import { useEffect, useLayoutEffect, useRef, useState, type ReactNode } from "react";
import { createPortal } from "react-dom";

import "./tooltip.css";

interface Props {
  text: ReactNode;
  children: ReactNode;
  /** Preferred side; flips when there is no room. */
  side?: "top" | "bottom";
  /** Show at once (an explicit info icon) instead of after the hover delay. */
  instant?: boolean;
  className?: string;
}

const DELAY_MS = 350;
const GAP = 8;
const EDGE = 8;

/** A styled tooltip in place of the system one: shows on hover or keyboard focus. */
export default function Tooltip({ text, children, side = "top", instant, className }: Props) {
  const anchor = useRef<HTMLSpanElement>(null);
  const bubble = useRef<HTMLDivElement>(null);
  const timer = useRef<number | undefined>(undefined);
  const [open, setOpen] = useState(false);
  const [pos, setPos] = useState<{ x: number; y: number; below: boolean } | null>(null);

  const show = () => {
    window.clearTimeout(timer.current);
    timer.current = window.setTimeout(() => setOpen(true), instant ? 0 : DELAY_MS);
  };
  const hide = () => {
    window.clearTimeout(timer.current);
    setOpen(false);
    setPos(null);
  };

  useEffect(() => () => window.clearTimeout(timer.current), []);

  // placed after it renders, so its own size is known
  useLayoutEffect(() => {
    if (!open || !anchor.current || !bubble.current) return;
    const a = anchor.current.getBoundingClientRect();
    const b = bubble.current.getBoundingClientRect();
    let below = side === "bottom";
    if (!below && a.top - b.height - GAP < EDGE) below = true;
    if (below && a.bottom + b.height + GAP > window.innerHeight - EDGE && a.top - b.height - GAP >= EDGE) below = false;
    const x = Math.min(Math.max(a.left + a.width / 2 - b.width / 2, EDGE), window.innerWidth - b.width - EDGE);
    const y = below ? a.bottom + GAP : a.top - b.height - GAP;
    setPos({ x, y, below });
  }, [open, side, text]);

  if (!text) return <>{children}</>;

  return (
    <span
      ref={anchor}
      className={`tip-anchor ${className ?? ""}`}
      onMouseEnter={show}
      onMouseLeave={hide}
      onFocus={show}
      onBlur={hide}
      onMouseDown={hide}
    >
      {children}
      {open &&
        createPortal(
          <div
            ref={bubble}
            role="tooltip"
            className={`tip ${pos ? "tip-shown" : ""} ${pos?.below ? "tip-below" : "tip-above"}`}
            style={pos ? { left: pos.x, top: pos.y } : { left: -9999, top: -9999 }}
          >
            {text}
          </div>,
          document.body,
        )}
    </span>
  );
}
