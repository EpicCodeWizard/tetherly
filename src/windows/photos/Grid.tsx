import { memo, useCallback, useEffect, useLayoutEffect, useRef, useState, useSyncExternalStore } from "react";
import { AlbumData, altText, fmt, Item, nextEpoch, thumbPx, thumbs } from "./data";
import { Check, Heart } from "./icons";

/** Target cell sizes, smallest first; the column count follows the window width. */
export const LEVELS = [52, 84, 124, 190, 300];
export const DEFAULT_LEVEL = 3;
const GAP = 1;
/** room for the large title above the first row and the floating bar below the last */
export const HEAD = 104;
const FOOT = 96;
const OVERSCAN = 4;
/** the shortest time between two thumbnail asks while the grid scrolls */
const ASK_MS = 50;
/** how long after the last scrolled frame the grid counts as still */
const STILL_MS = 150;

export function columns(width: number, level: number) {
  return Math.max(1, Math.round((width + GAP) / (LEVELS[level] + GAP)));
}

interface Props {
  data: AlbumData;
  level: number;
  aspect: boolean;
  selecting: boolean;
  selected: Set<string>;
  onSelected(next: Set<string>): void;
  onOpen(listIndex: number): void;
  onLevel(level: number): void;
  /** the dates the visible rows span, newest last */
  onRange(first: number | null, last: number | null): void;
  /** scroll so this list index is in view (bumped `n` repeats it) */
  jump?: { index: number; n: number } | null;
  /** an item the viewer showed last: kept in view when the viewer closes */
  follow?: number | null;
  onScrolled?(top: boolean): void;
}

export function useAlbum(data: AlbumData) {
  return useSyncExternalStore(
    useCallback((f) => data.subscribe(f), [data]),
    () => data.version,
  );
}

export function useThumbs() {
  const [, set] = useState(0);
  useEffect(() => thumbs.subscribe(() => set((n) => n + 1)), []);
}

export default function Grid(p: Props) {
  const { data, level } = p;
  useAlbum(data);
  useThumbs();
  const ref = useRef<HTMLDivElement>(null);
  const [size, setSize] = useState({ w: 0, h: 0 });
  const [top, setTop] = useState(0);
  const total = data.total ?? 0;
  const cols = columns(size.w || 800, level);
  const cell = size.w ? (size.w - GAP * (cols - 1)) / cols : LEVELS[level];
  const rowH = cell + GAP;
  const rows = Math.ceil(total / cols);
  const height = HEAD + rows * rowH + FOOT;
  const px = thumbPx(cell * (p.aspect ? 1 : 1.35));

  // display index d is list index total-1-d: oldest at the top, like the phone
  const r0 = Math.max(0, Math.floor((top - HEAD) / rowH));
  const r1 = Math.min(rows, Math.ceil((top + size.h - HEAD) / rowH));
  const d0 = r0 * cols;
  const d1 = Math.min(total, r1 * cols);
  // what the scroll handler needs to tell whether the rows on screen changed
  const geo = useRef({ rowH, rows, h: size.h, r0, r1 });
  geo.current = { rowH, rows, h: size.h, r0, r1 };

  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    const ro = new ResizeObserver(() => setSize({ w: el.clientWidth, h: el.clientHeight }));
    ro.observe(el);
    setSize({ w: el.clientWidth, h: el.clientHeight });
    return () => ro.disconnect();
  }, []);

  // first listing: start at the newest, at the bottom
  const placed = useRef(false);
  const atBottom = useRef(true);
  useLayoutEffect(() => {
    const el = ref.current;
    if (!el || !size.h || data.total == null) return;
    if (!placed.current || atBottom.current) {
      placed.current = true;
      el.scrollTop = el.scrollHeight;
      setTop(el.scrollTop);
    }
  }, [data.total, size.h, height]);

  // zoom keeps the row in the middle of the window where it was
  const anchor = useRef<{ d: number; frac: number } | null>(null);
  const lastCols = useRef(cols);
  useLayoutEffect(() => {
    const el = ref.current;
    if (!el || lastCols.current === cols) return;
    const a = anchor.current;
    lastCols.current = cols;
    if (!a || atBottom.current) {
      el.scrollTop = el.scrollHeight;
    } else {
      el.scrollTop = HEAD + Math.floor(a.d / cols) * rowH - size.h * a.frac;
    }
    setTop(el.scrollTop);
  }, [cols, rowH, size.h]);
  useEffect(() => {
    const mid = top + size.h / 2;
    const d = Math.max(0, Math.min(total - 1, Math.floor((mid - HEAD) / rowH) * cols));
    anchor.current = { d, frac: 0.5 };
  }, [top, size.h, total, rowH, cols]);

  useEffect(() => {
    const el = ref.current;
    if (!el || !p.jump) return;
    const d = total - 1 - p.jump.index;
    el.scrollTop = Math.max(0, HEAD + Math.floor(d / cols) * rowH - 12);
    setTop(el.scrollTop);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [p.jump]);

  useEffect(() => {
    const el = ref.current;
    if (!el || p.follow == null) return;
    const d = total - 1 - p.follow;
    const y = HEAD + Math.floor(d / cols) * rowH;
    if (y < el.scrollTop + HEAD || y + rowH > el.scrollTop + size.h - FOOT) {
      el.scrollTop = y - size.h / 2 + rowH / 2;
      setTop(el.scrollTop);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [p.follow]);

  // one read per frame; a render only when a row enters or leaves the screen
  const frame = useRef(0);
  const onScrolled = useRef(p.onScrolled);
  onScrolled.current = p.onScrolled;
  useEffect(() => {
    const el = ref.current;
    if (!el) return;
    const read = () => {
      frame.current = 0;
      const y = el.scrollTop;
      const g = geo.current;
      atBottom.current = y + g.h >= el.scrollHeight - 4;
      onScrolled.current?.(y < 8);
      const a = Math.max(0, Math.floor((y - HEAD) / g.rowH));
      const b = Math.min(g.rows, Math.ceil((y + g.h - HEAD) / g.rowH));
      if (a !== g.r0 || b !== g.r1) setTop(y);
    };
    // thumbnails that land mid-scroll show at once: a fade on each put every new one on its own
    // compositor layer, and re-layering hundreds of them per second dropped frames
    let still = 0;
    const settle = () => {
      still = 0;
      scrolling = false;
      el.classList.remove("is-scrolling");
    };
    const onScroll = () => {
      if (!frame.current) frame.current = requestAnimationFrame(read);
      scrolling = true;
      if (still) clearTimeout(still);
      else el.classList.add("is-scrolling");
      still = window.setTimeout(settle, STILL_MS);
    };
    el.addEventListener("scroll", onScroll, { passive: true });
    return () => {
      el.removeEventListener("scroll", onScroll);
      cancelAnimationFrame(frame.current);
      frame.current = 0;
      clearTimeout(still);
    };
  }, []);

  // listing for what is on screen and around it
  const lo = Math.max(0, total - Math.min(total, (r1 + OVERSCAN * 3) * cols));
  const hi = total - Math.max(0, (r0 - OVERSCAN * 3) * cols);
  useEffect(() => {
    data.ensure(lo, hi);
  }, [data, lo, hi, data.version]);

  // thumbnails: a new page epoch once the range settles cancels what scrolled away
  const dir = useRef(1);
  const lastTop = useRef(0);
  const epoch = useRef(0);
  useEffect(() => {
    dir.current = top >= lastTop.current ? 1 : -1;
    lastTop.current = top;
  }, [top]);
  // At most one ask per ASK_MS, for the latest range. Not a debounce: a debounce reset on every row
  // change asked nothing until the scroll stopped, so a long scroll showed only empty cells.
  const range = useRef({ data, total, d0, d1, cols, px });
  range.current = { data, total, d0, d1, cols, px };
  const asked = useRef(0);
  const askTimer = useRef(0);
  // the cells the current epoch asked for: a new epoch (which cancels everything still in flight)
  // only once the view has left them all. A new epoch on every ask cancelled each thumbnail before
  // it landed, so a scroll showed empty cells and the phone kept starting and dropping work.
  const epochSpan = useRef({ from: 0, to: -1 });
  useEffect(() => {
    if (askTimer.current) return;
    const ask = () => {
      askTimer.current = 0;
      asked.current = performance.now();
      const { data, total, d0, d1, cols, px } = range.current;
      const from = Math.max(0, d0 - cols);
      const to = Math.min(total, d1 + cols);
      const span = epochSpan.current;
      // a long steady scroll overlaps every ask: past three screens of asks, what scrolled away
      // is cancelled too, so the visible cells never wait behind them
      const wide = Math.max(span.to, to) - Math.min(span.from, from) > 3 * (to - from);
      if (!epoch.current || to < span.from || from > span.to || wide) {
        epoch.current = nextEpoch();
        epochSpan.current = { from, to };
      } else {
        epochSpan.current = { from: Math.min(span.from, from), to: Math.max(span.to, to) };
      }
      const vis = refs(data, total, from, to);
      thumbs.request(vis, px, epoch.current);
      const screen = d1 - d0;
      const ahead = dir.current > 0 ? refs(data, total, d1 + cols, d1 + cols + screen * 2) : refs(data, total, Math.max(0, d0 - cols - screen * 2), Math.max(0, d0 - cols));
      thumbs.prefetch(ahead, px, epoch.current);
    };
    askTimer.current = window.setTimeout(ask, Math.max(0, ASK_MS - (performance.now() - asked.current)));
  }, [data, data.version, total, d0, d1, cols, px]);
  useEffect(
    () => () => {
      clearTimeout(askTimer.current);
      askTimer.current = 0;
    },
    [],
  );

  // a reconnect (thumbs.retry) asks again under the same epoch
  useEffect(
    () =>
      thumbs.subscribe(() => {
        if (!epoch.current) return;
        thumbs.request(refs(data, total, d0, d1), px, epoch.current);
      }),
    [data, total, d0, d1, px],
  );

  const { onRange } = p;
  useEffect(() => {
    const first = data.item(total - 1 - d0)?.created ?? null;
    const last = data.item(total - 1 - Math.max(d0, d1 - 1))?.created ?? null;
    onRange(first, last);
  }, [data, data.version, total, d0, d1, onRange]);

  // ctrl+wheel and trackpad pinch step the zoom. Passive: a blocking wheel listener made every
  // scroll of the grid wait for the main thread. Nothing to prevent anyway: WebView2's own zoom and
  // pinch zoom are off (uiwin.rs), and a ctrl+wheel never scrolls.
  const pinch = useRef(0);
  useEffect(() => {
    const el = ref.current;
    if (!el) return;
    const wheel = (e: WheelEvent) => {
      if (!e.ctrlKey) return;
      pinch.current += e.deltaY;
      if (Math.abs(pinch.current) < 40) return;
      const step = pinch.current > 0 ? -1 : 1;
      pinch.current = 0;
      const next = Math.max(0, Math.min(LEVELS.length - 1, level + step));
      if (next !== level) p.onLevel(next);
    };
    el.addEventListener("wheel", wheel, { passive: true });
    return () => el.removeEventListener("wheel", wheel);
  }, [level, p]);

  // drag across cells to select, like a swipe on the phone
  const drag = useRef<{ from: number; base: Set<string>; add: boolean } | null>(null);
  useEffect(() => {
    const up = () => (drag.current = null);
    window.addEventListener("pointerup", up);
    return () => window.removeEventListener("pointerup", up);
  }, []);
  const anchorSel = useRef<number | null>(null);

  function rangeIds(a: number, b: number): string[] {
    const out: string[] = [];
    for (let d = Math.min(a, b); d <= Math.max(a, b); d++) {
      const it = data.item(total - 1 - d);
      if (it) out.push(it.id);
    }
    return out;
  }

  function down(e: React.PointerEvent, d: number, it: Item) {
    if (!p.selecting || e.button !== 0) return;
    if (e.shiftKey && anchorSel.current != null) {
      const n = new Set(p.selected);
      for (const id of rangeIds(anchorSel.current, d)) n.add(id);
      p.onSelected(n);
      return;
    }
    const add = !p.selected.has(it.id);
    drag.current = { from: d, base: new Set(p.selected), add };
    anchorSel.current = d;
    const n = new Set(p.selected);
    if (add) n.add(it.id);
    else n.delete(it.id);
    p.onSelected(n);
  }

  // Enter and Space open, as a click does; in Select mode they tick the cell
  function cellKey(e: React.KeyboardEvent, it: Item, li: number) {
    if (e.key !== "Enter" && e.key !== " ") return;
    e.preventDefault();
    if (!p.selecting) {
      p.onOpen(li);
      return;
    }
    const n = new Set(p.selected);
    if (n.has(it.id)) n.delete(it.id);
    else n.add(it.id);
    p.onSelected(n);
  }

  function enter(d: number) {
    const g = drag.current;
    if (!g || d === g.from) return;
    const n = new Set(g.base);
    for (const id of rangeIds(g.from, d)) {
      if (g.add) n.add(id);
      else n.delete(id);
    }
    p.onSelected(n);
  }

  const cellAt = (e: React.SyntheticEvent) => {
    const c = (e.target as HTMLElement).closest?.<HTMLElement>("[data-d]");
    if (!c) return null;
    const d = Number(c.dataset.d);
    const li = total - 1 - d;
    const it = data.item(li);
    return it ? { d, li, it } : null;
  };

  const cells = [];
  const ra = Math.max(0, r0 - OVERSCAN);
  const rb = Math.min(rows, r1 + OVERSCAN);
  for (let d = ra * cols; d < Math.min(total, rb * cols); d++) {
    const it = data.item(total - 1 - d);
    const x = (d % cols) * (cell + GAP);
    const y = HEAD + Math.floor(d / cols) * rowH;
    if (!it) {
      cells.push(<div key={`p${d}`} className="ph-cell ph-cell-empty" style={{ transform: `translate(${x}px, ${y}px)`, width: cell, height: cell }} />);
      continue;
    }
    cells.push(
      <Cell
        key={it.id}
        it={it}
        d={d}
        x={x}
        y={y}
        cell={cell}
        url={thumbs.peek(it)?.url}
        fav={!!it.fav}
        sel={p.selected.has(it.id)}
        selecting={p.selecting}
        aspect={p.aspect}
      />,
    );
  }

  return (
    <div
      className={`ph-grid${p.selecting ? " selecting" : ""}`}
      ref={ref}
      tabIndex={-1}
      onPointerDown={(e) => {
        const c = cellAt(e);
        if (c) down(e, c.d, c.it);
      }}
      onKeyDown={(e) => {
        const c = cellAt(e);
        if (c && e.target === (e.target as HTMLElement).closest("[data-d]")) cellKey(e, c.it, c.li);
      }}
      onClick={(e) => {
        const c = cellAt(e);
        if (c && !p.selecting) p.onOpen(c.li);
      }}
      onPointerMove={(e) => {
        if (!drag.current) return;
        const c = (e.target as HTMLElement).closest?.("[data-d]");
        if (c) enter(Number(c.getAttribute("data-d")));
      }}
    >
      <div className="ph-grid-inner" style={{ height }}>
        {cells}
      </div>
    </div>
  );
}

function refs(data: AlbumData, total: number, d0: number, d1: number) {
  const out = [];
  for (let d = Math.max(0, d0); d < Math.min(total, d1); d++) {
    const it = data.item(total - 1 - d);
    if (it) out.push({ id: it.id, modified: it.modified });
  }
  return out;
}

interface CellProps {
  it: Item;
  d: number;
  x: number;
  y: number;
  cell: number;
  url: string | undefined;
  /** passed apart from `it`: a favorite toggle patches the item in place */
  fav: boolean;
  sel: boolean;
  selecting: boolean;
  aspect: boolean;
}

/** True while the grid scrolls (set by the grid's scroll listener). */
let scrolling = false;

/** One cell; its events are handled on the grid, so it re-renders only when what it shows changes. */
const Cell = memo(function Cell({ it, d, x, y, cell, url, fav, sel, selecting, aspect }: CellProps) {
  const alt = altText(it);
  // a thumbnail fades in only when it lands in a cell already showing, with the grid still. Decided
  // once, at render: a cell that mounts with its thumbnail cached, or a scroll ending, never
  // replays the fade (that flashed every thumbnail on screen black)
  const emptyAtMount = useRef(!url);
  const fade = useRef(false);
  const lastUrl = useRef(url);
  if (url !== lastUrl.current) {
    fade.current = !!url && !lastUrl.current && emptyAtMount.current && !scrolling;
    lastUrl.current = url;
  }
  return (
    <div
      className={`ph-cell${sel ? " is-selected" : ""}`}
      style={{ transform: `translate(${x}px, ${y}px)`, width: cell, height: cell }}
      tabIndex={0}
      role={selecting ? "checkbox" : "button"}
      aria-checked={selecting ? sel : undefined}
      aria-label={alt}
      data-d={d}
    >
      {url && <img src={url} alt="" width={Math.round(cell)} height={Math.round(cell)} draggable={false} decoding="async" className={`${aspect ? "fit" : ""}${fade.current ? " in" : ""}`} />}
      {it.kind === "video" && cell > 60 && <span className="ph-dur">{fmt.dur(it.dur ?? 0)}</span>}
      {fav && cell > 60 && (
        <span className="ph-fav">
          <Heart filled size={12} />
        </span>
      )}
      {selecting && <span className={`ph-check${sel ? " on" : ""}`}>{sel && <Check size={14} />}</span>}
    </div>
  );
});
