import { invoke } from "@tauri-apps/api/core";
import { t } from "../../i18n/index.ts";

export interface Ref {
  id: string;
  modified: number | null;
}

export interface Album {
  id: string;
  title: string;
  kind: "library" | "smart" | "user" | "shared";
  count: number;
  /** the newest item; phones before wire version 2 leave it out */
  cover?: Ref;
}

export interface Item {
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

export interface Progress {
  job: number;
  kind: "download" | "upload" | "view";
  state: string;
  count: number;
  done: number;
  failed: number;
  index?: number;
  id?: string;
  file?: string;
  files?: string[];
  bytes?: number;
  total?: number | null;
  fraction?: number;
  error?: string;
  folder?: string;
}

export interface Info {
  id: string;
  name?: string;
  size?: number;
  uti?: string;
  w: number;
  h: number;
  kind: Item["kind"];
  created: number | null;
  dur?: number;
  lat?: number;
  lon?: number;
  place?: string;
  make?: string;
  model?: string;
  lens?: string;
  focal?: number;
  focal35?: number;
  aperture?: number;
  exposure?: number;
  iso?: number;
  ev?: number;
  edited?: boolean;
}

export const ended = (p: Progress) => p.state === "finished" || p.state === "failed" || p.state === "cancelled";

/** Listing blocks: small enough to come back fast, big enough that a long scroll is few calls. */
const BLOCK = 500;

/**
 * One album's listing, newest first as the phone sends it, loaded block by block as the view needs
 * it. A change notice bumps `gen`: blocks reload on their next use and the old ones show until then.
 */
export class AlbumData {
  readonly album: string;
  total: number | null = null;
  error = "";
  private blocks = new Map<number, { gen: number; items: Item[] }>();
  private loading = new Set<number>();
  private gen = 0;
  private subs = new Set<() => void>();
  private allPromise: Promise<void> | null = null;
  version = 0;

  constructor(album: string) {
    this.album = album;
  }

  subscribe(f: () => void) {
    this.subs.add(f);
    return () => void this.subs.delete(f);
  }

  private notify() {
    this.version++;
    for (const f of this.subs) f();
  }

  /** The item at list index `i` (0 is the newest). */
  item(i: number): Item | undefined {
    return this.blocks.get(Math.floor(i / BLOCK))?.items[i % BLOCK];
  }

  /** Loads the blocks covering list indices [lo, hi). */
  ensure(lo: number, hi: number) {
    if (this.total == null) {
      this.load(0);
      return;
    }
    const a = Math.max(0, Math.floor(lo / BLOCK));
    const b = Math.min(Math.ceil(this.total / BLOCK), Math.ceil(hi / BLOCK));
    for (let k = a; k < b; k++) {
      const have = this.blocks.get(k);
      if (!have || have.gen < this.gen) this.load(k);
    }
  }

  private load(k: number): Promise<void> {
    if (this.loading.has(k)) return Promise.resolve();
    this.loading.add(k);
    const gen = this.gen;
    return invoke<Page>("photos_list", { album: this.album || null, offset: k * BLOCK, limit: BLOCK })
      .then((p) => {
        this.blocks.set(k, { gen, items: p.items });
        // the total moved: blocks past the end are stale
        if (this.total !== p.total) {
          for (const key of this.blocks.keys()) if (key * BLOCK >= p.total) this.blocks.delete(key);
          this.total = p.total;
        }
        this.error = "";
      })
      .catch((e) => {
        this.error = String(e);
      })
      .finally(() => {
        this.loading.delete(k);
        this.notify();
      });
  }

  /** Every block, two at a time (Years and Months need every date). */
  loadAll(): Promise<void> {
    if (this.allPromise) return this.allPromise;
    const run = async () => {
      if (this.total == null) await this.load(0);
      if (this.total == null) throw new Error(this.error || "No listing");
      const n = Math.ceil(this.total / BLOCK);
      let next = 0;
      const worker = async () => {
        while (next < n) {
          const k = next++;
          const have = this.blocks.get(k);
          if (!have || have.gen < this.gen) await this.load(k);
        }
      };
      await Promise.all([worker(), worker()]);
      if (this.error) throw new Error(this.error);
    };
    this.allPromise = run().finally(() => {
      this.allPromise = null;
    });
    return this.allPromise;
  }

  loaded(): number {
    let n = 0;
    for (const b of this.blocks.values()) n += b.items.length;
    return n;
  }

  complete(): boolean {
    return this.total != null && this.loaded() >= this.total;
  }

  /** The phone changed something (or the link came back): reload what is in use. */
  invalidate() {
    this.gen++;
    this.notify();
  }

  /** Optimistic favorite change, until the next listing says otherwise. */
  patch(id: string, f: (it: Item) => void) {
    for (const b of this.blocks.values()) {
      const it = b.items.find((x) => x.id === id);
      if (it) f(it);
    }
    this.notify();
  }

  /** The list index of `id` among the loaded items, or -1. */
  indexOf(id: string): number {
    for (const [k, b] of this.blocks) {
      const i = b.items.findIndex((x) => x.id === id);
      if (i >= 0) return k * BLOCK + i;
    }
    return -1;
  }
}

// MARK: thumbnails

// Grows with every visible range across reloads so the backend can tell a newer one and drop
// the older one's thumbnails (photos_page_thumb).
let epochSeq = Date.now();
export const nextEpoch = () => ++epochSeq;

export const refKey = (r: Ref) => `${r.id}|${r.modified ?? ""}`;

/** Blob URLs kept; the oldest used go first. A screenful at the smallest zoom is under 1000. */
const KEEP = 1800;

interface Entry {
  url: string;
  px: number;
}

/** Thumbnail blob URLs by asset and modification time, the biggest size fetched so far. */
class Thumbs {
  private map = new Map<string, Entry>();
  private inflight = new Map<string, { px: number; epoch: number }>();
  /** failures by key: asked again after a while or a reconnect, not on every repaint */
  private failed = new Map<string, number>();
  private subs = new Set<() => void>();
  private queued = false;
  /** pinned keys are never evicted (the viewer's current item) */
  pinned = new Set<string>();

  subscribe(f: () => void) {
    this.subs.add(f);
    return () => void this.subs.delete(f);
  }

  private changed() {
    if (this.queued) return;
    this.queued = true;
    requestAnimationFrame(() => {
      this.queued = false;
      for (const f of this.subs) f();
    });
  }

  get(r: Ref): Entry | undefined {
    const k = refKey(r);
    const e = this.map.get(k);
    if (e) {
      // most recently used last
      this.map.delete(k);
      this.map.set(k, e);
    }
    return e;
  }

  peek(r: Ref): Entry | undefined {
    return this.map.get(refKey(r));
  }

  private put(k: string, url: string, px: number) {
    const old = this.map.get(k);
    if (old && old.px >= px) {
      URL.revokeObjectURL(url);
      return;
    }
    if (old) URL.revokeObjectURL(old.url);
    this.map.delete(k);
    this.map.set(k, { url, px });
    if (this.map.size > KEEP) {
      for (const [key, e] of this.map) {
        if (this.map.size <= KEEP) break;
        if (this.pinned.has(key)) continue;
        URL.revokeObjectURL(e.url);
        this.map.delete(key);
      }
    }
    this.changed();
  }

  /** The visible range's thumbnails under page `epoch`; a newer epoch cancels what is left. */
  request(refs: Ref[], px: number, epoch: number) {
    for (const r of refs) {
      const k = refKey(r);
      const have = this.map.get(k);
      if (have && have.px >= px) continue;
      const fl = this.inflight.get(k);
      if (fl && fl.px >= px && fl.epoch === epoch) continue;
      const f = this.failed.get(k);
      if (f && Date.now() - f < 5000) continue;
      this.inflight.set(k, { px, epoch });
      invoke<ArrayBuffer>("photos_page_thumb", { page: epoch, id: r.id, modified: r.modified, px })
        .then((buf) => this.put(k, URL.createObjectURL(new Blob([buf], { type: "image/jpeg" })), px))
        .catch((e) => {
          if (String(e) !== "cancelled") this.failed.set(k, Date.now());
        })
        .finally(() => {
          const now = this.inflight.get(k);
          if (now && now.epoch === epoch && now.px === px) this.inflight.delete(k);
        });
    }
  }

  /** One thumbnail outside the page scheme (album covers, the viewer): never cancelled. */
  one(r: Ref, px: number): Promise<string | null> {
    const k = refKey(r);
    const have = this.map.get(k);
    if (have && have.px >= px) return Promise.resolve(have.url);
    return invoke<ArrayBuffer>("photos_thumb", { id: r.id, modified: r.modified, px })
      .then((buf) => {
        this.put(k, URL.createObjectURL(new Blob([buf], { type: "image/jpeg" })), px);
        return this.map.get(k)?.url ?? null;
      })
      .catch(() => null);
  }

  prefetch(refs: Ref[], px: number, epoch: number) {
    const want = refs.filter((r) => !this.map.has(refKey(r)));
    if (want.length) void invoke("photos_page_prefetch", { page: epoch, items: want.slice(0, 120), px }).catch(() => {});
  }

  /** Everything after a reconnect: requests that failed may succeed now. */
  retry() {
    this.inflight.clear();
    this.failed.clear();
    this.changed();
  }
}

export const thumbs = new Thumbs();

// MARK: formatting

const MONTH_LONG = new Intl.DateTimeFormat(undefined, { month: "long" });
const MONTH_YEAR = new Intl.DateTimeFormat(undefined, { month: "long", year: "numeric" });
const MONTH_SHORT_YEAR = new Intl.DateTimeFormat(undefined, { month: "short", year: "numeric" });
const DAY = new Intl.DateTimeFormat(undefined, { month: "long", day: "numeric" });
const DAY_YEAR = new Intl.DateTimeFormat(undefined, { month: "long", day: "numeric", year: "numeric" });
const SHORT_DAY_YEAR = new Intl.DateTimeFormat(undefined, { month: "short", day: "numeric", year: "numeric" });
const TIME = new Intl.DateTimeFormat(undefined, { hour: "numeric", minute: "2-digit" });
const WEEKDAY = new Intl.DateTimeFormat(undefined, { weekday: "long" });

export const fmt = {
  month: (d: Date) => MONTH_LONG.format(d),
  monthYear: (d: Date) => MONTH_YEAR.format(d),
  monthShortYear: (d: Date) => MONTH_SHORT_YEAR.format(d),
  time: (d: Date) => TIME.format(d),
  weekday: (d: Date) => WEEKDAY.format(d),
  shortDayYear: (d: Date) => SHORT_DAY_YEAR.format(d),
  /** "Today", "Yesterday", "December 13", or with the year when it is not this one */
  day(d: Date): string {
    const now = new Date();
    const start = (x: Date) => new Date(x.getFullYear(), x.getMonth(), x.getDate()).getTime();
    const days = Math.round((start(now) - start(d)) / 86_400_000);
    if (days === 0) return t("photos.today");
    if (days === 1) return t("photos.yesterday");
    if (days > 1 && days < 7) return WEEKDAY.format(d);
    return d.getFullYear() === now.getFullYear() ? DAY.format(d) : DAY_YEAR.format(d);
  },
  count(n: number, kinds?: { photos: number; videos: number }): string {
    const num = n.toLocaleString();
    if (kinds) {
      const photos = t(kinds.photos === 1 ? "photos.count.photoOne" : "photos.count.photoMany", { count: kinds.photos.toLocaleString() });
      const videos = t(kinds.videos === 1 ? "photos.count.videoOne" : "photos.count.videoMany", { count: kinds.videos.toLocaleString() });
      if (kinds.videos === 0) return photos;
      if (kinds.photos === 0) return videos;
      return t("photos.count.photosAndVideos", { photos, videos });
    }
    return t(n === 1 ? "photos.count.itemOne" : "photos.count.itemMany", { count: num });
  },
  dur(s: number): string {
    const secs = Math.round(s);
    const h = Math.floor(secs / 3600);
    const m = Math.floor((secs % 3600) / 60);
    const sec = String(secs % 60).padStart(2, "0");
    return h ? `${h}:${String(m).padStart(2, "0")}:${sec}` : `${m}:${sec}`;
  },
  bytes(n: number): string {
    if (n >= 1 << 30) return t("photos.bytes.gb", { n: (n / (1 << 30)).toFixed(1) });
    if (n >= 1 << 20) return t("photos.bytes.mb", { n: (n / (1 << 20)).toFixed(1) });
    return t("photos.bytes.kb", { n: Math.max(1, Math.round(n / 1024)) });
  },
};

/** What a picture is, for screen readers: "Video, 0:14, December 13, 2026 at 9:41 AM". */
export function altText(it: Item): string {
  const kind = it.kind === "video" ? t("photos.alt.video", { dur: fmt.dur(it.dur ?? 0) }) : it.kind === "live" ? t("photos.alt.live") : t("photos.alt.photo");
  if (!it.created) return kind;
  const d = new Date(it.created);
  return t("photos.alt.withDate", { kind, day: DAY_YEAR.format(d), time: TIME.format(d) });
}

/** Long-edge sizes the phone renders; the backend snaps the same way. */
export function thumbPx(css: number): number {
  const want = css * (window.devicePixelRatio || 1);
  return [128, 256, 512, 1024].find((s) => s >= want) ?? 1024;
}
