import { useCallback, useRef } from "react";

// A CSS `animation: infinite` makes Chromium draw a frame on every display refresh (360 a second
// on a 360 Hz screen) for as long as it runs, steps() included. Loaders instead turn in 30 degree
// steps on one shared ~12 Hz timer, so the page only draws when a loader actually moves.
const STEP_DEG = 30;
const TICK_MS = 75;
// a quick job never shows a moving loader: it starts turning after this long on screen
const DELAY_MS = 300;

const els = new Map<HTMLElement | SVGElement, number>();
let timer = 0;
let angle = 0;

function tick() {
  angle = (angle + STEP_DEG) % 360;
  const now = performance.now();
  for (const [el, since] of els) {
    if (now - since >= DELAY_MS) el.style.transform = `rotate(${angle}deg)`;
  }
}

function sync() {
  const run = els.size > 0 && document.visibilityState === "visible";
  if (run && !timer) timer = window.setInterval(tick, TICK_MS);
  else if (!run && timer) {
    window.clearInterval(timer);
    timer = 0;
  }
}

document.addEventListener("visibilitychange", sync);

// reduced motion: the loader shows but stays still
const still = window.matchMedia("(prefers-reduced-motion: reduce)");

function add(el: HTMLElement | SVGElement) {
  if (still.matches) return;
  els.set(el, performance.now());
  sync();
}

function remove(el: HTMLElement | SVGElement) {
  els.delete(el);
  sync();
}

/** Ref for a loader element: it turns while mounted and visible. */
export function useSpin<T extends HTMLElement | SVGElement>() {
  const current = useRef<T | null>(null);
  return useCallback((el: T | null) => {
    if (current.current) remove(current.current);
    current.current = el;
    if (el) add(el);
  }, []);
}
