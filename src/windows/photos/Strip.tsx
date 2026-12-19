import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { AlbumData, altText, refKey, thumbPx, thumbs } from "./data";
import { useAlbum, useThumbs } from "./Grid";
import { t } from "../../i18n/index.ts";

// the scrubber under the viewer's photo, as on the phone: narrow crops, the current one at its
// own aspect with room on both sides, newest on the right
const H = 44;
const W = 30;
const GAP = 2;
const SIDE = 8;
const OVERSCAN = 8;

interface Props {
  data: AlbumData;
  index: number;
  onPick(i: number): void;
}

export default function Strip({ data, index, onPick }: Props) {
  useAlbum(data);
  useThumbs();
  const ref = useRef<HTMLDivElement>(null);
  const [view, setView] = useState({ left: 0, w: 0 });
  const total = data.total ?? 0;
  const dc = total - 1 - index;
  const cur = data.item(index);
  const curW = cur?.w && cur.h ? Math.round(Math.max(W, Math.min(H * 1.8, (H * cur.w) / cur.h))) : W;
  const pad = view.w / 2;
  const pitch = W + GAP;
  const x = (d: number) => pad + d * pitch + (d > dc ? curW - W + 2 * SIDE : d === dc ? SIDE : 0);
  const width = 2 * pad + total * pitch - GAP + curW - W + 2 * SIDE;

  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    const ro = new ResizeObserver(() => setView({ left: el.scrollLeft, w: el.clientWidth }));
    ro.observe(el);
    return () => ro.disconnect();
  }, []);

  // the current photo stays centred; the first placement jumps, later ones glide
  const placed = useRef(false);
  useLayoutEffect(() => {
    const el = ref.current;
    if (!el || !view.w) return;
    const left = x(dc) + curW / 2 - view.w / 2;
    const still = !placed.current || matchMedia("(prefers-reduced-motion: reduce)").matches;
    el.scrollTo({ left, behavior: still ? "instant" : "smooth" });
    placed.current = true;
  }, [dc, view.w, curW, total]); // eslint-disable-line react-hooks/exhaustive-deps

  // the slice on screen, read once a frame and snapped to a few cells (well inside OVERSCAN)
  useEffect(() => {
    const el = ref.current;
    if (!el) return;
    let frame = 0;
    const snap = 4 * (W + GAP);
    const read = () => {
      frame = 0;
      const left = Math.floor(el.scrollLeft / snap) * snap;
      setView((v) => (v.left === left ? v : { ...v, left }));
    };
    const onScroll = () => {
      if (!frame) frame = requestAnimationFrame(read);
    };
    el.addEventListener("scroll", onScroll, { passive: true });
    return () => {
      el.removeEventListener("scroll", onScroll);
      cancelAnimationFrame(frame);
    };
  }, []);

  // a mouse wheel scrolls it sideways
  useEffect(() => {
    const el = ref.current;
    if (!el) return;
    const wheel = (e: WheelEvent) => {
      if (Math.abs(e.deltaY) <= Math.abs(e.deltaX)) return;
      e.preventDefault();
      el.scrollLeft += e.deltaMode === 1 ? e.deltaY * 16 : e.deltaY;
    };
    el.addEventListener("wheel", wheel, { passive: false });
    return () => el.removeEventListener("wheel", wheel);
  }, []);

  const d0 = Math.max(0, Math.floor((view.left - pad - curW - 2 * SIDE) / pitch) - OVERSCAN);
  const d1 = Math.min(total, Math.ceil((view.left + 4 * pitch + view.w - pad) / pitch) + OVERSCAN);

  useEffect(() => {
    if (d1 > d0) data.ensure(total - d1, total - d0);
  }, [data, d0, d1, total, data.version]);

  const asked = useRef(new Set<string>());
  useEffect(() => {
    const px = thumbPx(H * 1.8);
    for (let d = d0; d < d1; d++) {
      const it = data.item(total - 1 - d);
      if (!it || thumbs.peek(it)) continue;
      const k = refKey(it);
      if (asked.current.has(k)) continue;
      asked.current.add(k);
      void thumbs.one(it, px).finally(() => asked.current.delete(k));
    }
  }, [data, d0, d1, total, data.version]);

  const cells = [];
  for (let d = d0; d < d1; d++) {
    const li = total - 1 - d;
    const it = data.item(li);
    const on = d === dc;
    const style = { transform: `translateX(${x(d)}px)`, width: on ? curW : W, height: H };
    if (!it) {
      cells.push(<span key={`p${d}`} className="ph-strip-cell" style={style} />);
      continue;
    }
    const t = thumbs.peek(it);
    cells.push(
      <button
        key={it.id}
        className={`ph-strip-cell${on ? " is-on" : ""}`}
        style={style}
        tabIndex={on ? 0 : -1}
        aria-current={on || undefined}
        aria-label={altText(it)}
        onClick={() => !on && onPick(li)}
      >
        {t && <img src={t.url} alt="" width={on ? curW : W} height={H} draggable={false} decoding="async" />}
      </button>,
    );
  }

  return (
    <div className="ph-strip" ref={ref} role="group" aria-label={t("photos.allPhotos")}>
      <div className="ph-strip-inner" style={{ width }}>
        {cells}
      </div>
    </div>
  );
}
