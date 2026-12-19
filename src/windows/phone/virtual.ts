import { useLayoutEffect, useState, type RefObject, type WheelEvent } from "react";

/**
 * A wheel over something that floats above the list (the tab bar, the notice, the letter index)
 * scrolls the list, as on the phone. The browser hands such a wheel to the floater's own
 * ancestors, never to the list under it. React's wheel listener is passive, so this never holds
 * up a scroll.
 */
export function passWheel(e: WheelEvent, box: HTMLElement | null | undefined) {
  if (!box || e.ctrlKey || !e.deltaY) return;
  const px = e.deltaMode === 1 ? 40 : e.deltaMode === 2 ? box.clientHeight : 1;
  const top = e.deltaY * px;
  // a mouse notch glides like a wheel over the list; a touchpad's small steps follow the fingers
  box.scrollBy({ top, behavior: Math.abs(top) >= 50 ? "smooth" : "instant" });
}

/** The part of a list on screen, in px from the list's top, widened by OVER and snapped to STEP. */
export interface Span {
  from: number;
  to: number;
}

const STEP = 240;
const OVER = 480;

/**
 * Tracks which slice of `list` is visible inside its `.ph-scroll` scroller. One passive scroll
 * listener, read once per frame; the state only changes when the slice crosses a STEP, so a
 * scroll re-renders the list a few times per screen, not on every frame.
 */
export function useSpan(list: RefObject<HTMLElement | null>, remeasure: unknown): Span {
  const [span, setSpan] = useState<Span>({ from: 0, to: 2 * STEP + 2 * OVER });
  useLayoutEffect(() => {
    const el = list.current;
    const box = el?.closest<HTMLElement>(".ph-scroll");
    if (!el || !box) return;
    let offset = 0;
    let height = 0;
    let frame = 0;
    const measure = () => {
      offset = el.getBoundingClientRect().top - box.getBoundingClientRect().top + box.scrollTop;
      height = box.clientHeight;
    };
    const update = () => {
      frame = 0;
      const top = box.scrollTop - offset;
      const from = Math.max(0, Math.floor((top - OVER) / STEP) * STEP);
      const to = Math.ceil((top + height + OVER) / STEP) * STEP;
      setSpan((s) => (s.from === from && s.to === to ? s : { from, to }));
    };
    const onScroll = () => {
      if (!frame) frame = requestAnimationFrame(update);
    };
    const ro = new ResizeObserver(() => {
      measure();
      update();
    });
    ro.observe(box);
    measure();
    update();
    box.addEventListener("scroll", onScroll, { passive: true });
    return () => {
      ro.disconnect();
      box.removeEventListener("scroll", onScroll);
      cancelAnimationFrame(frame);
    };
  }, [list, remeasure]);
  return span;
}
