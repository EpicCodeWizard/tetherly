import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWebview } from "@tauri-apps/api/webview";

interface Album {
  id: string;
  title: string;
  kind: string;
  count: number;
}

interface Item {
  id: string;
  kind: "photo" | "video" | "live";
  created: number | null;
  modified: number | null;
  w: number;
  h: number;
  dur?: number;
  fav: boolean;
}

interface Page {
  total: number;
  offset: number;
  items: Item[];
}

interface Progress {
  job: number;
  kind: "download" | "upload";
  state: string;
  count: number;
  done: number;
  failed: number;
  index?: number;
  file?: string;
  bytes?: number;
  total?: number | null;
  fraction?: number;
  error?: string;
  folder?: string;
}

const CELL = 96;
const GAP = 4;
const PAGE = 200;
const OVERSCAN_ROWS = 2;
/** screens of rows prefetched on each side of the visible range */
const PREFETCH_SCREENS = 2;
/** blob URLs kept; older ones are revoked */
const URL_CAP = 800;

function mb(n: number): string {
  return n >= 1 << 20 ? `${(n / (1 << 20)).toFixed(1)} MB` : `${Math.max(1, Math.round(n / 1024))} KB`;
}

function progressText(p: Progress): string {
  const pos = `${Math.min(p.done + p.failed + 1, p.count)} of ${p.count}`;
  switch (p.state) {
    case "started":
      return p.kind === "download" ? "Starting download" : "Starting upload";
    case "icloud":
      return `${pos}: downloading from iCloud on the phone${p.fraction != null ? ` ${Math.round(p.fraction * 100)}%` : ""}`;
    case "running":
      if (p.bytes == null) return pos;
      return `${pos}: ${p.file ?? ""} ${mb(p.bytes)}${p.total ? ` of ${mb(p.total)}` : ""}`;
    case "saving":
      return `${pos}: saving on the phone`;
    case "moved":
      return `${pos}: connection changed, resuming`;
    case "item_done":
    case "item_error":
      return `${p.done} done${p.failed ? `, ${p.failed} failed` : ""} of ${p.count}`;
    case "finished":
      return `Finished: ${p.done} done${p.failed ? `, ${p.failed} failed` : ""}`;
    case "failed":
      return `Stopped: ${p.error ?? "failed"}`;
    case "cancelled":
      return "Cancelled";
    default:
      return p.state;
  }
}

const ended = (p: Progress) => p.state === "finished" || p.state === "failed" || p.state === "cancelled";

// The phone's library: album picker, a virtualized grid that loads pages and thumbnails for the
// rows on screen (prefetching around them), download of the selection and upload by drop.
export default function PhotosPanel() {
  const [albums, setAlbums] = useState<Album[]>([]);
  const [album, setAlbum] = useState("");
  const [total, setTotal] = useState(0);
  const [items, setItems] = useState<Map<number, Item>>(new Map());
  const [urls, setUrls] = useState<Map<string, string>>(new Map());
  const [selected, setSelected] = useState<Set<string>>(new Set());
  const [jobs, setJobs] = useState<Map<number, Progress>>(new Map());
  const [err, setErr] = useState("");
  const [uploadPaths, setUploadPaths] = useState("");
  const [gen, setGen] = useState(0);
  const [view, setView] = useState({ top: 0, height: 420, width: 600 });

  const gridRef = useRef<HTMLDivElement>(null);
  const pages = useRef<Set<number>>(new Set());
  const thumbs = useRef<Set<string>>(new Set());
  const urlOrder = useRef<string[]>([]);
  const anchor = useRef<number | null>(null);
  const genRef = useRef(0);
  genRef.current = gen;

  const cols = Math.max(1, Math.floor((view.width + GAP) / (CELL + GAP)));
  const rowH = CELL + GAP;
  const rows = Math.ceil(total / cols);
  const firstRow = Math.max(0, Math.floor(view.top / rowH) - OVERSCAN_ROWS);
  const lastRow = Math.min(rows, Math.ceil((view.top + view.height) / rowH) + OVERSCAN_ROWS);
  const px = Math.round(CELL * (window.devicePixelRatio || 1));

  // albums, and the change notices
  const loadAlbums = useCallback(() => {
    invoke<Album[]>("photos_albums")
      .then((a) => {
        setAlbums(a);
        setErr("");
      })
      .catch((e) => setErr(String(e)));
  }, []);

  useEffect(() => {
    loadAlbums();
    const offs = [
      listen<{ album_list?: boolean; reset?: boolean; albums?: string[] }>("photos://changed", (ev) => {
        if (ev.payload.album_list || ev.payload.reset) loadAlbums();
        // cached thumbnails stay valid: their key includes the modification time
        setGen((g) => g + 1);
      }),
      listen<Progress>("photos://progress", (ev) => {
        setJobs((m) => new Map(m).set(ev.payload.job, ev.payload));
      }),
      getCurrentWebview().onDragDropEvent((ev) => {
        if (ev.payload.type === "drop" && ev.payload.paths.length) setUploadPaths(ev.payload.paths.join("\n"));
      }),
    ];
    return () => {
      for (const o of offs) void o.then((f) => f());
    };
  }, [loadAlbums]);

  // a new album or a change notice: start over from the top of the list
  useEffect(() => {
    pages.current.clear();
    thumbs.current.clear();
    setItems(new Map());
    invoke<Page>("photos_list", { album: album || null, offset: 0, limit: PAGE })
      .then((p) => {
        pages.current.add(0);
        setTotal(p.total);
        setItems(new Map(p.items.map((it, i) => [p.offset + i, it])));
        setErr("");
      })
      .catch((e) => setErr(String(e)));
  }, [album, gen]);

  useEffect(() => {
    setSelected(new Set());
    gridRef.current?.scrollTo({ top: 0 });
  }, [album]);

  // grid size
  useEffect(() => {
    const el = gridRef.current;
    if (!el) return;
    const ro = new ResizeObserver(() => setView((v) => ({ ...v, width: el.clientWidth, height: el.clientHeight })));
    ro.observe(el);
    return () => ro.disconnect();
  }, []);

  // pages for the rows on screen
  useEffect(() => {
    const lo = Math.floor((firstRow * cols) / PAGE);
    const hi = Math.floor((Math.min(total, lastRow * cols) - 1) / PAGE);
    for (let p = lo; p <= hi; p++) {
      if (pages.current.has(p)) continue;
      pages.current.add(p);
      const g = gen;
      invoke<Page>("photos_list", { album: album || null, offset: p * PAGE, limit: PAGE })
        .then((pg) => {
          if (g !== genRef.current) return;
          setItems((m) => {
            const n = new Map(m);
            pg.items.forEach((it, i) => n.set(pg.offset + i, it));
            return n;
          });
        })
        .catch(() => pages.current.delete(p));
    }
  }, [firstRow, lastRow, cols, total, album, gen]);

  const keepUrl = useCallback((id: string, url: string) => {
    urlOrder.current.push(id);
    setUrls((m) => {
      const n = new Map(m).set(id, url);
      while (urlOrder.current.length > URL_CAP) {
        const old = urlOrder.current.shift()!;
        const u = n.get(old);
        if (u) URL.revokeObjectURL(u);
        n.delete(old);
        thumbs.current.delete(old);
      }
      return n;
    });
  }, []);

  // thumbnails for the visible cells, with the ones around them as prefetch
  useEffect(() => {
    const want: Item[] = [];
    for (let i = firstRow * cols; i < Math.min(total, lastRow * cols); i++) {
      const it = items.get(i);
      if (it && !thumbs.current.has(it.id)) want.push(it);
    }
    if (!want.length) return;
    const screen = Math.max(1, lastRow - firstRow) * cols;
    const around: { id: string; modified: number | null }[] = [];
    const lo = Math.max(0, firstRow * cols - screen * PREFETCH_SCREENS);
    const hi = Math.min(total, lastRow * cols + screen * PREFETCH_SCREENS);
    for (let i = lo; i < hi; i++) {
      const it = items.get(i);
      if (it && (i < firstRow * cols || i >= lastRow * cols) && !thumbs.current.has(it.id)) {
        around.push({ id: it.id, modified: it.modified });
      }
    }
    want.forEach((it, n) => {
      thumbs.current.add(it.id);
      invoke<ArrayBuffer>("photos_thumb", {
        id: it.id,
        modified: it.modified,
        px,
        prefetch: n === 0 ? around : null,
      })
        .then((buf) => keepUrl(it.id, URL.createObjectURL(new Blob([buf], { type: "image/jpeg" }))))
        .catch(() => thumbs.current.delete(it.id));
    });
  }, [firstRow, lastRow, cols, total, items, px, keepUrl]);

  useEffect(
    () => () => {
      for (const u of urls.values()) URL.revokeObjectURL(u);
    },
    // revoke on unmount only
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [],
  );

  function click(i: number, it: Item, shift: boolean) {
    setSelected((s) => {
      const n = new Set(s);
      if (shift && anchor.current != null) {
        const [a, b] = [Math.min(anchor.current, i), Math.max(anchor.current, i)];
        for (let k = a; k <= b; k++) {
          const x = items.get(k);
          if (x) n.add(x.id);
        }
      } else if (n.has(it.id)) n.delete(it.id);
      else n.add(it.id);
      return n;
    });
    anchor.current = i;
  }

  async function download() {
    setErr("");
    try {
      await invoke<number>("photos_download", { ids: [...selected] });
    } catch (e) {
      setErr(String(e));
    }
  }

  async function upload() {
    setErr("");
    const paths = uploadPaths
      .split(/\r?\n/)
      .map((p) => p.trim().replace(/^"|"$/g, ""))
      .filter(Boolean);
    if (!paths.length) return;
    try {
      // into the open album when it is one of the user's own
      const target = albums.find((a) => a.id === album && a.kind === "user");
      await invoke<number>("photos_upload", { paths, album: target ? target.id : null });
      setUploadPaths("");
    } catch (e) {
      setErr(String(e));
    }
  }

  const cells = useMemo(() => {
    const out = [];
    for (let i = firstRow * cols; i < Math.min(total, lastRow * cols); i++) {
      const it = items.get(i);
      const r = Math.floor(i / cols);
      const c = i % cols;
      const sel = it ? selected.has(it.id) : false;
      out.push(
        <button
          key={i}
          className={`ph-cell${sel ? " selected" : ""}`}
          style={{ top: r * rowH, left: c * (CELL + GAP), width: CELL, height: CELL }}
          disabled={!it}
          onClick={(e) => it && click(i, it, e.shiftKey)}
          title={it?.created ? new Date(it.created).toLocaleString() : undefined}
        >
          {it && urls.get(it.id) && <img src={urls.get(it.id)} alt="" draggable={false} />}
          {it && it.kind !== "photo" && (
            <span className="ph-badge">{it.kind === "live" ? "Live" : `${Math.round(it.dur ?? 0)}s`}</span>
          )}
        </button>,
      );
    }
    return out;
    // click reads items and anchor at call time
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [firstRow, lastRow, cols, total, items, urls, selected, rowH]);

  const live = [...jobs.values()].sort((a, b) => b.job - a.job).slice(0, 4);

  return (
    <div className="photos">
      <div className="ph-bar">
        <select value={album} onChange={(e) => setAlbum(e.target.value)}>
          {albums.length === 0 && <option value="">Library</option>}
          {albums.map((a) => (
            <option key={a.id} value={a.id}>
              {a.title || "Untitled"} ({a.count})
            </option>
          ))}
        </select>
        <span className="note">
          {total} items{selected.size ? `, ${selected.size} selected` : ""}
        </span>
        <button disabled={!selected.size} onClick={() => setSelected(new Set())}>
          Clear
        </button>
        <button disabled={!selected.size} onClick={() => void download()}>
          Download{selected.size ? ` ${selected.size}` : ""}
        </button>
      </div>
      <div className="ph-grid" ref={gridRef} onScroll={(e) => setView((v) => ({ ...v, top: e.currentTarget.scrollTop }))}>
        <div style={{ position: "relative", height: rows * rowH }}>{cells}</div>
      </div>
      <div className="ph-bar">
        <textarea
          className="ph-paths"
          rows={1}
          placeholder="Drop photos or videos here, or paste their paths"
          value={uploadPaths}
          onChange={(e) => setUploadPaths(e.target.value)}
        />
        <button disabled={!uploadPaths.trim()} onClick={() => void upload()}>
          Upload
        </button>
      </div>
      {live.map((p) => (
        <div className="ph-job" key={p.job}>
          <span>{p.kind === "download" ? "Download" : "Upload"}</span>
          <progress max={p.count} value={p.done + p.failed} />
          <span className="note">{progressText(p)}</span>
          {!ended(p) && <button onClick={() => void invoke("photos_cancel", { job: p.job })}>Cancel</button>}
        </div>
      ))}
      {err && <div className="err">{err}</div>}
    </div>
  );
}
