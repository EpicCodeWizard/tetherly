import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { Item, Progress, refKey } from "./data";
import { t } from "../../i18n/index.ts";

/** The full-size file behind the viewer: fetched once into the PC's viewer cache by the backend. */
export interface Original {
  state: "loading" | "ready" | "failed";
  fraction: number;
  /** "icloud" while the phone downloads it from iCloud first */
  phase?: string;
  image?: string;
  video?: string;
  error?: string;
  /** asked the phone for H.264 video (this webview can't decode HEVC) */
  h264?: boolean;
}

const IMAGE = /\.(jpe?g|png|gif|webp|avif|bmp)$/i;
const VIDEO = /\.(mov|mp4|m4v)$/i;
/** originals kept as blob URLs; a video can be big, so few */
const KEEP = 6;

interface Slot extends Original {
  job?: number;
  key: string;
  /** callers that still want it; nobody left cancels the transfer */
  wanted: number;
}

// iPhones record HEVC Main 10 (often Dolby Vision HDR). WebView2 decodes it only with the HEVC
// Video Extensions and a GPU that has the profile; without them the audio plays over a black
// picture. Then the viewer asks the phone for an H.264 copy instead.
let hevc: boolean | null = null;

export function hevcPlays(): boolean {
  if (hevc === null) {
    const v = document.createElement("video");
    hevc = v.canPlayType('video/mp4; codecs="hvc1.2.4.L153.B0"') !== "";
  }
  return hevc;
}

/** A video loaded but its picture never decoded: ask for H.264 from now on. */
export function hevcFailed() {
  hevc = false;
}

const slots = new Map<string, Slot>();
const byJob = new Map<number, Slot>();
const subs = new Set<() => void>();
let listening = false;

function changed() {
  for (const f of subs) f();
}

export function subscribeOriginals(f: () => void) {
  subs.add(f);
  return () => void subs.delete(f);
}

function release(s: Slot) {
  if (s.image) URL.revokeObjectURL(s.image);
  if (s.video) URL.revokeObjectURL(s.video);
}

function evict() {
  if (slots.size <= KEEP) return;
  for (const [k, s] of slots) {
    if (slots.size <= KEEP) break;
    if (s.wanted > 0) continue;
    release(s);
    slots.delete(k);
  }
}

async function blob(path: string, type: string): Promise<string> {
  const buf = await invoke<ArrayBuffer>("photos_file", { path });
  return URL.createObjectURL(new Blob([buf], { type }));
}

async function finish(s: Slot, files: string[]) {
  try {
    const img = files.find((f) => IMAGE.test(f));
    const vid = files.find((f) => VIDEO.test(f));
    if (img) s.image = await blob(img, "image/jpeg");
    // quicktime is mp4 for the browser's demuxer
    if (vid) s.video = await blob(vid, "video/mp4");
    s.state = s.image || s.video ? "ready" : "failed";
    if (s.state === "failed") s.error = t("photos.original.unsupported");
  } catch (e) {
    s.state = "failed";
    s.error = String(e);
  }
  s.fraction = 1;
  changed();
}

function onProgress(p: Progress) {
  if (p.kind !== "view") return;
  const s = byJob.get(p.job);
  if (!s) return;
  switch (p.state) {
    case "running":
      s.phase = undefined;
      if (p.total) s.fraction = Math.min(1, (p.bytes ?? 0) / p.total);
      break;
    case "icloud":
      s.phase = "icloud";
      s.fraction = p.fraction ?? 0;
      break;
    case "item_done":
      byJob.delete(p.job);
      void finish(s, p.files ?? []);
      return;
    case "item_error":
    case "failed":
      byJob.delete(p.job);
      s.state = "failed";
      s.error = p.error ?? t("photos.original.loadFailed");
      break;
    case "cancelled":
      byJob.delete(p.job);
      if (s.state === "loading") slots.delete(s.key);
      break;
    default:
      return;
  }
  changed();
}

function ensureListening() {
  if (listening) return;
  listening = true;
  void listen<Progress>("photos://progress", (e) => onProgress(e.payload));
}

/** Forgets a loaded original so the next `wantOriginal` fetches it again (now as H.264). */
export function dropOriginal(it: Item) {
  const key = refKey(it);
  const s = slots.get(key);
  if (!s || s.state === "loading") return;
  release(s);
  slots.delete(key);
  changed();
}

export function peekOriginal(it: Item): Original | undefined {
  return slots.get(refKey(it));
}

/** Starts fetching the original (once) and holds it until the returned release runs. */
export function wantOriginal(it: Item): () => void {
  ensureListening();
  const key = refKey(it);
  let s = slots.get(key);
  if (!s || (s.state === "failed" && !s.job)) {
    if (s) release(s);
    const h264 = it.kind !== "photo" && !hevcPlays();
    s = { key, state: "loading", fraction: 0, wanted: 0, h264 };
    slots.set(key, s);
    const slot = s;
    invoke<number>("photos_open", { id: it.id, modified: it.modified, h264 })
      .then((job) => {
        slot.job = job;
        byJob.set(job, slot);
      })
      .catch((e) => {
        slot.state = "failed";
        slot.error = String(e);
        changed();
      });
    changed();
  }
  // most recently used last
  slots.delete(key);
  slots.set(key, s);
  s.wanted++;
  evict();
  const held = s;
  return () => {
    held.wanted--;
    if (held.wanted > 0) return;
    if (held.state === "loading" && held.job != null) {
      void invoke("photos_cancel", { job: held.job }).catch(() => {});
      byJob.delete(held.job);
      slots.delete(key);
      changed();
    }
    evict();
  };
}
