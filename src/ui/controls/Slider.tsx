import { useRef, useState, type CSSProperties, type KeyboardEvent, type PointerEvent } from "react";

import "./controls.css";

interface Props {
  min: number;
  max: number;
  step: number;
  value: number;
  format: (v: number) => string;
  /** Called once per gesture: when the thumb is let go or the key comes up. */
  onCommit: (v: number) => void;
  /** Called on every new value while dragging or stepping with keys, before onCommit. */
  onInput?: (v: number) => void;
  disabled?: boolean;
  label?: string;
}

const decimals = (n: number) => (String(n).split(".")[1] ?? "").length;

/**
 * iOS slider. Arrows step, Page Up and Page Down move a tenth of the range, Home and End go to the
 * ends; a drag anywhere on the track captures the pointer.
 */
export default function Slider({ min, max, step, value, format, onCommit, onInput, disabled, label }: Props) {
  const track = useRef<HTMLDivElement>(null);
  const thumb = useRef<HTMLDivElement>(null);
  const [draft, setDraftState] = useState<number | null>(null);
  const draftRef = useRef<number | null>(null);
  // a live slider's value follows the draft, so the release can equal it and still need sending
  const sent = useRef(false);
  const [dragging, setDragging] = useState(false);

  const clamp = (v: number) => Math.min(max, Math.max(min, v));
  const snap = (v: number) => {
    const n = Math.round((clamp(v) - min) / step) * step + min;
    return Number(clamp(n).toFixed(Math.max(decimals(step), decimals(min))));
  };
  const setDraft = (v: number | null) => {
    if (v !== null && onInput && v !== (draftRef.current ?? clamp(value))) {
      sent.current = true;
      onInput(v);
    }
    draftRef.current = v;
    setDraftState(v);
  };
  const shown = draft ?? clamp(value);
  const frac = max > min ? (shown - min) / (max - min) : 0;

  const commit = () => {
    const d = draftRef.current;
    if (d !== null && (d !== value || sent.current)) onCommit(d);
    sent.current = false;
    setDraft(null);
  };

  const fromPointer = (e: PointerEvent) => {
    const r = track.current!.getBoundingClientRect();
    // the thumb's centre travels between the ends of the track, inset by half its width
    const half = (thumb.current?.offsetWidth ?? 0) / 2;
    const f = (e.clientX - r.left - half) / Math.max(1, r.width - half * 2);
    setDraft(snap(min + Math.min(1, Math.max(0, f)) * (max - min)));
  };

  const onDown = (e: PointerEvent<HTMLDivElement>) => {
    if (disabled || e.button !== 0) return;
    e.preventDefault();
    e.currentTarget.setPointerCapture(e.pointerId);
    thumb.current?.focus({ preventScroll: true });
    setDragging(true);
    fromPointer(e);
  };
  const onMove = (e: PointerEvent<HTMLDivElement>) => {
    if (dragging) fromPointer(e);
  };
  const onUp = () => {
    if (!dragging) return;
    setDragging(false);
    commit();
  };

  const onKey = (e: KeyboardEvent) => {
    const base = draftRef.current ?? clamp(value);
    const big = Math.max(step, (max - min) / 10);
    let next: number;
    switch (e.key) {
      case "ArrowRight":
      case "ArrowUp":
        next = base + step;
        break;
      case "ArrowLeft":
      case "ArrowDown":
        next = base - step;
        break;
      case "PageUp":
        next = base + big;
        break;
      case "PageDown":
        next = base - big;
        break;
      case "Home":
        next = min;
        break;
      case "End":
        next = max;
        break;
      default:
        return;
    }
    e.preventDefault();
    setDraft(snap(next));
  };

  return (
    <div className={`ui-slider${disabled ? " disabled" : ""}${dragging ? " dragging" : ""}`}>
      <div
        ref={track}
        className="ui-slider-hit"
        style={{ "--f": frac } as CSSProperties}
        onPointerDown={onDown}
        onPointerMove={onMove}
        onPointerUp={onUp}
        onPointerCancel={onUp}
      >
        <div className="ui-slider-track">
          <div className="ui-slider-fill" />
        </div>
        <div
          ref={thumb}
          className="ui-slider-thumb"
          role="slider"
          tabIndex={disabled ? -1 : 0}
          aria-label={label}
          aria-valuemin={min}
          aria-valuemax={max}
          aria-valuenow={shown}
          aria-valuetext={format(shown)}
          aria-disabled={disabled || undefined}
          aria-orientation="horizontal"
          onKeyDown={onKey}
          onKeyUp={commit}
          onBlur={commit}
        />
      </div>
      <span className="ui-slider-value" aria-hidden="true">
        {format(shown)}
      </span>
    </div>
  );
}
