import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { AlbumData, altText, fmt, Info, Item, refKey, thumbs } from "./data";
import { useAlbum, useThumbs } from "./Grid";
import { ChevronLeft, ChevronRight, Download, Heart, InfoCircle, Live, Pause, Play, Ring, Spinner } from "./icons";
import Tooltip from "../../ui/Tooltip";
import { t } from "../../i18n/index.ts";
import Strip from "./Strip";
import { dropOriginal, hevcFailed, Original, peekOriginal, subscribeOriginals, wantOriginal } from "./originals";
import Player, { applyPrefs, seekBy, toggleMute } from "./Player";

interface Props {
  data: AlbumData;
  index: number;
  onIndex(i: number): void;
  onClose(): void;
  onDownload(ids: string[]): void;
  onFavorite(it: Item): void;
}

/** Pause on a photo before its original is fetched: flicking through stays on thumbnails. */
const DWELL = 350;
const SLIDE_MS = 240;
const GAP = 24;
/** Controls leave a playing video after this long without the pointer or a key. */
const HIDE_MS = 3000;
const SEEK_S = 5;

const infos = new Map<string, Info | string>();

function useOriginals() {
  const [, set] = useState(0);
  useEffect(() => subscribeOriginals(() => set((n) => n + 1)), []);
}

/** The sharpest picture there is for `it` right now. */
function best(it: Item | undefined, o: Original | undefined): string | undefined {
  if (!it) return undefined;
  return o?.image ?? thumbs.peek(it)?.url;
}

function lensName(info: Info): string | null {
  const l = (info.lens ?? "").toLowerCase();
  const mm = info.focal35 ? t("photos.info.mm", { n: Math.round(info.focal35) }) : info.focal ? t("photos.info.mm", { n: info.focal.toFixed(1) }) : "";
  const f = info.aperture ? t("photos.info.aperture", { n: info.aperture.toFixed(info.aperture < 10 ? 1 : 0) }) : "";
  let name = "";
  if (l.includes("front")) name = t("photos.info.frontCamera");
  else if (l.includes("ultra wide")) name = t("photos.info.ultraWideCamera");
  else if (l.includes("telephoto")) name = t("photos.info.telephotoCamera");
  else if (l.includes("back") || l.includes("wide")) name = t("photos.info.mainCamera");
  else if (info.lens) name = info.lens;
  const rest = [mm, f].filter(Boolean).join(" ");
  if (!name && !rest) return null;
  return name && rest ? t("photos.info.lensWithSpecs", { name, rest }) : name || rest;
}

function format(info: Info): string | null {
  const u = (info.uti ?? info.name ?? "").toLowerCase();
  if (u.includes("heic") || u.includes("heif")) return "HEIF";
  if (u.includes("jpeg") || u.includes("jpg")) return "JPEG";
  if (u.includes("png")) return "PNG";
  if (u.includes("dng") || u.includes("raw")) return "RAW";
  if (u.includes("quicktime") || u.includes("mov")) return "MOV";
  if (u.includes("mpeg-4") || u.includes("mp4")) return "MP4";
  return null;
}

function exposure(s: number): string {
  return s >= 1 ? t("photos.info.seconds", { n: s.toFixed(s < 10 ? 1 : 0) }) : t("photos.info.fraction", { n: Math.round(1 / s) });
}

function InfoPanel({ it }: { it: Item }) {
  const [info, setInfo] = useState<Info | string | undefined>(infos.get(it.id));
  useEffect(() => {
    let live = true;
    const have = infos.get(it.id);
    setInfo(have);
    if (have && typeof have !== "string") return;
    invoke<Info>("photos_info", { id: it.id })
      .then((i) => {
        infos.set(it.id, i);
        if (live) setInfo(i);
      })
      .catch((e) => {
        infos.set(it.id, String(e));
        if (live) setInfo(String(e));
      });
    return () => {
      live = false;
    };
  }, [it.id]);
  const i: Info | null = info && typeof info !== "string" ? info : null;
  const d = it.created ? new Date(it.created) : null;
  const mp = it.w && it.h ? Math.round((it.w * it.h) / 1e6) : 0;
  const cam = i?.make || i?.model ? [i.make && !(i.model ?? "").startsWith(i.make) ? i.make : "", i.model].filter(Boolean).join(" ") : null;
  const lens = i ? lensName(i) : null;
  const fmtName = i ? format(i) : null;
  const specs = [
    i?.iso != null ? t("photos.info.iso", { n: i.iso }) : "",
    i?.focal35 ? t("photos.info.mm", { n: Math.round(i.focal35) }) : i?.focal ? t("photos.info.mm", { n: i.focal.toFixed(1) }) : "",
    i?.ev != null ? t("photos.info.ev", { n: i.ev === 0 ? "0" : i.ev.toFixed(1) }) : "",
    i?.aperture ? t("photos.info.aperture", { n: i.aperture.toFixed(1) }) : "",
    i?.exposure ? exposure(i.exposure) : "",
  ];
  return (
    <div className="ph-info" onPointerDown={(e) => e.stopPropagation()}>
      <div className="ph-info-inner">
        {d && (
          <p className="ph-info-date">
            {fmt.weekday(d)} {"\u2022"} {fmt.shortDayYear(d)} {"\u2022"} {fmt.time(d)}
          </p>
        )}
        {i?.name && <p className="ph-info-name">{i.name.replace(/\.[^.]+$/, "")}</p>}
        <div className="ph-info-card">
          <div className="ph-info-head">
            <span>{cam ?? (it.kind === "video" ? t("photos.info.video") : t("photos.alt.photo"))}</span>
            {fmtName && <span className="ph-badge-fmt">{fmtName}</span>}
          </div>
          <div className="ph-info-body">
            {lens && <p>{lens}</p>}
            <p className="ph-muted">
              {[
                it.kind === "video" ? fmt.dur(it.dur ?? 0) : mp ? t("photos.info.megapixels", { n: mp }) : "",
                it.w && it.h ? t("photos.info.dimensions", { w: it.w, h: it.h }) : "",
                i?.size ? fmt.bytes(i.size) : "",
              ]
                .filter(Boolean)
                .join("  \u2022  ")}
            </p>
          </div>
          {specs.some(Boolean) && (
            <div className="ph-info-specs">
              {specs.map((s, k) => (
                <span key={k}>{s || "-"}</span>
              ))}
            </div>
          )}
        </div>
        {i && (i.place || i.lat != null) && (
          <div className="ph-info-card ph-info-place">
            <p>{i.place ?? t("photos.info.location")}</p>
            {i.lat != null && i.lon != null && (
              <p className="ph-muted">
                {t("photos.info.coordinates", {
                  lat: Math.abs(i.lat).toFixed(4),
                  ns: i.lat >= 0 ? t("photos.info.north") : t("photos.info.south"),
                  lon: Math.abs(i.lon).toFixed(4),
                  ew: i.lon >= 0 ? t("photos.info.east") : t("photos.info.west"),
                })}
              </p>
            )}
          </div>
        )}
        {i?.edited && <p className="ph-muted ph-info-note">{t("photos.info.edited")}</p>}
        {!info && (
          <p className="ph-muted ph-info-note">
            <Spinner size={14} /> {t("photos.info.loadingDetails")}
          </p>
        )}
        {typeof info === "string" && <p className="ph-muted ph-info-note">{info}</p>}
      </div>
    </div>
  );
}

export default function Viewer({ data, index, onIndex, onClose, onDownload, onFavorite }: Props) {
  useAlbum(data);
  useThumbs();
  useOriginals();
  const total = data.total ?? 0;
  const it = data.item(index);
  // right is the next newer item, as a swipe left on the phone
  const prev = index + 1 < total ? data.item(index + 1) : undefined;
  const next = index > 0 ? data.item(index - 1) : undefined;

  const [chrome, setChrome] = useState(true);
  const [showInfo, setShowInfo] = useState(false);
  const [stage, setStage] = useState({ w: 0, h: 0 });
  const [view, setView] = useState({ z: 1, x: 0, y: 0 });
  const [slide, setSlide] = useState({ dx: 0, dy: 0, anim: false });
  const [playing, setPlaying] = useState(false);
  const [livePlay, setLivePlay] = useState(false);
  const [videoErr, setVideoErr] = useState<string | null>(null);
  const [decodes, setDecodes] = useState(true);
  const [liveBroken, setLiveBroken] = useState(false);
  const [retry, setRetry] = useState(0);
  const [mainVideo, setMainVideo] = useState<HTMLVideoElement | null>(null);
  const [vidPlaying, setVidPlaying] = useState(false);
  const [vmenu, setVmenu] = useState(false);
  const stageRef = useRef<HTMLDivElement>(null);
  const videoRef = useRef<HTMLVideoElement>(null);
  const rootRef = useRef<HTMLDivElement>(null);
  const bottomRef = useRef<HTMLDivElement>(null);
  const prevBtn = useRef<HTMLButtonElement>(null);
  const nextBtn = useRef<HTMLButtonElement>(null);

  // focus comes into the viewer and goes back to the photo it was opened from;
  // read during the first render, before the grid behind turns inert and drops it
  const [from] = useState(() => document.activeElement as HTMLElement | null);
  useEffect(() => {
    rootRef.current?.focus({ preventScroll: true });
    return () => {
      if (from?.isConnected) from.focus({ preventScroll: true });
    };
  }, [from]);

  // the arrow at an end goes away; focus that was on it moves to the other one
  const atStart = !prev, atEnd = !next;
  useEffect(() => {
    const a = document.activeElement;
    if (a && a !== document.body && rootRef.current?.contains(a)) return;
    (nextBtn.current ?? prevBtn.current ?? rootRef.current)?.focus({ preventScroll: true });
  }, [atStart, atEnd]);

  useEffect(() => {
    data.ensure(index - 60, index + 60);
  }, [data, index, data.version]);

  // thumbnails: what the grid had, then 1024 px for the current one and its neighbours
  useEffect(() => {
    for (const x of [it, next, prev]) if (x) void thumbs.one(x, 1024);
  }, [it?.id, next?.id, prev?.id]); // eslint-disable-line react-hooks/exhaustive-deps

  useEffect(() => {
    if (!it) return;
    const k = refKey(it);
    thumbs.pinned.add(k);
    return () => void thumbs.pinned.delete(k);
  }, [it]);

  // the original after a short pause; videos when they play
  const [wantVideo, setWantVideo] = useState(false);
  useEffect(() => {
    setPlaying(false);
    setLivePlay(false);
    setVideoErr(null);
    setDecodes(true);
    setLiveBroken(false);
    setWantVideo(false);
    setView({ z: 1, x: 0, y: 0 });
  }, [it?.id]);
  useEffect(() => {
    if (!it) return;
    if (it.kind === "video" && !wantVideo) return;
    let release: (() => void) | null = null;
    const t = setTimeout(() => (release = wantOriginal(it)), it.kind === "video" ? 0 : DWELL);
    return () => {
      clearTimeout(t);
      release?.();
    };
  }, [it, wantVideo, retry]);
  const orig = it ? peekOriginal(it) : undefined;
  const playerOn = it?.kind === "video" && playing && orig?.state === "ready" && !!orig.video && !videoErr;

  // the main video element: prefs on, and back to its own state when it goes
  const videoEl = useCallback((el: HTMLVideoElement | null) => {
    videoRef.current = el;
    if (el) applyPrefs(el);
    setMainVideo(el);
    if (!el) setVidPlaying(false);
  }, []);

  // a picture that never decodes (HEVC without the extension): fetch it again as H.264, once
  const failedEl = useRef<HTMLVideoElement | null>(null);
  const undecodable = useCallback((v: HTMLVideoElement) => {
    // metadata, the frame check and an error can all report the same element
    if (failedEl.current === v) return;
    failedEl.current = v;
    hevcFailed();
    if (it && orig && !orig.h264) {
      dropOriginal(it);
      setRetry((n) => n + 1);
    } else {
      setDecodes(false);
      setVideoErr(t("photos.viewer.hevcMissing"));
    }
  }, [it, orig]);
  const checkPicture = (v: HTMLVideoElement) => {
    if (v.videoWidth === 0) undecodable(v);
  };
  // audio running with no frame decoded is the same black picture
  const checkFrames = (v: HTMLVideoElement) => {
    if (v.currentTime > 0.8 && v.getVideoPlaybackQuality?.().totalVideoFrames === 0) undecodable(v);
  };

  useLayoutEffect(() => {
    const el = stageRef.current;
    if (!el) return;
    const ro = new ResizeObserver(() => setStage({ w: el.clientWidth, h: el.clientHeight }));
    ro.observe(el);
    return () => ro.disconnect();
  }, []);

  // the picture's box at fit size; zoom and pan transform it
  const fit = useCallback(
    (x: Item | undefined) => {
      if (!x || !stage.w) return { w: 0, h: 0 };
      const w = x.w || 4, h = x.h || 3;
      const s = Math.min(stage.w / w, stage.h / h);
      return { w: w * s, h: h * s };
    },
    [stage],
  );
  const box = fit(it);
  const maxZ = it && box.w ? Math.max(3, (it.w / box.w) * 2) : 3;

  const clamp = useCallback(
    (z: number, x: number, y: number) => {
      const mx = Math.max(0, (box.w * z - stage.w) / 2);
      const my = Math.max(0, (box.h * z - stage.h) / 2);
      return { z, x: Math.max(-mx, Math.min(mx, x)), y: Math.max(-my, Math.min(my, y)) };
    },
    [box.w, box.h, stage.w, stage.h],
  );

  const zoomAt = useCallback(
    (z: number, cx: number, cy: number) => {
      setView((v) => {
        const nz = Math.max(1, Math.min(maxZ, z));
        if (nz === 1) return { z: 1, x: 0, y: 0 };
        // the point under the pointer stays put
        const px = cx - stage.w / 2;
        const py = cy - stage.h / 2;
        const k = nz / v.z;
        return clamp(nz, px - (px - v.x) * k, py - (py - v.y) * k);
      });
    },
    [maxZ, stage.w, stage.h, clamp],
  );

  const go = useCallback(
    (dir: 1 | -1) => {
      const target = dir > 0 ? next : prev;
      if (!target || slide.anim) return;
      setSlide({ dx: -dir * (stage.w + GAP), dy: 0, anim: true });
      setTimeout(() => {
        onIndex(index - dir);
        setSlide({ dx: 0, dy: 0, anim: false });
      }, SLIDE_MS);
    },
    [next, prev, slide.anim, stage.w, onIndex, index],
  );

  const playVideo = useCallback(() => {
    if (!it) return;
    if (it.kind === "video") {
      setWantVideo(true);
      const v = videoRef.current;
      if (v) {
        if (v.paused) void v.play();
        else v.pause();
      } else setPlaying(true);
    } else if (it.kind === "live") {
      setLivePlay(true);
    }
  }, [it]);

  // keyboard: arrows, Esc, space, i, period for favorite, +/- and 0 for zoom
  useEffect(() => {
    const key = (e: KeyboardEvent) => {
      const target = e.target as HTMLElement;
      if (target?.closest?.("input, textarea, [role=menu]")) return;
      // a control reached by Tab takes its own Space and Enter; after a mouse click Space still plays
      const own = target?.closest?.("button, a, video");
      if ((e.key === " " || e.key === "Enter") && own?.matches(":focus-visible")) return;
      if (playerOn) setPoke((n) => n + 1);
      const v = playerOn ? videoRef.current : null;
      let used = true;
      // on an open video Left and Right seek; Page Up and Page Down always turn the page
      switch (e.key) {
        case "ArrowRight":
          if (v) seekBy(v, SEEK_S);
          else go(1);
          break;
        case "ArrowLeft":
          if (v) seekBy(v, -SEEK_S);
          else go(-1);
          break;
        case "PageDown":
          go(1);
          break;
        case "PageUp":
          go(-1);
          break;
        case "m":
        case "M":
          if (it?.kind === "video") toggleMute(v);
          else used = false;
          break;
        case "Escape":
          if (view.z > 1) setView({ z: 1, x: 0, y: 0 });
          else if (showInfo) setShowInfo(false);
          else onClose();
          break;
        case " ":
          if (it?.kind === "video" || it?.kind === "live") playVideo();
          else setChrome((c) => !c);
          break;
        case "i":
          setShowInfo((s) => !s);
          break;
        case ".":
          if (it) onFavorite(it);
          break;
        case "+":
        case "=":
          zoomAt(view.z * 1.5, stage.w / 2, stage.h / 2);
          break;
        case "-":
          zoomAt(view.z / 1.5, stage.w / 2, stage.h / 2);
          break;
        case "0":
          setView({ z: 1, x: 0, y: 0 });
          break;
        default:
          used = false;
      }
      if (used) {
        e.preventDefault();
        e.stopPropagation();
      }
    };
    window.addEventListener("keydown", key, true);
    return () => window.removeEventListener("keydown", key, true);
  }, [go, view.z, showInfo, onClose, it, playVideo, onFavorite, zoomAt, stage.w, stage.h, playerOn]);

  // while a video plays the controls go after a while, and come back when the pointer moves;
  // bars hidden by a tap stay hidden until the next tap
  const [poke, setPoke] = useState(0);
  const autoHidden = useRef(false);
  const pokedAt = useRef(0);
  useEffect(() => {
    if (!vidPlaying || !chrome || vmenu || showInfo) return;
    const t = setTimeout(function hide() {
      if (bottomRef.current?.matches(":hover") || bottomRef.current?.querySelector(":focus-visible")) return;
      autoHidden.current = true;
      setChrome(false);
    }, HIDE_MS);
    return () => clearTimeout(t);
  }, [vidPlaying, chrome, vmenu, showInfo, poke]);
  useEffect(() => {
    if (!vidPlaying && autoHidden.current) {
      autoHidden.current = false;
      setChrome(true);
    }
  }, [vidPlaying]);
  const pointerMoved = () => {
    if (!vidPlaying) return;
    if (autoHidden.current) {
      autoHidden.current = false;
      setChrome(true);
    }
    const now = performance.now();
    if (now - pokedAt.current > 400) {
      pokedAt.current = now;
      setPoke((n) => n + 1);
    }
  };

  // wheel zooms at the pointer; a sideways swipe on a trackpad turns the page
  const swipeAcc = useRef(0);
  const swipeAt = useRef(0);
  useEffect(() => {
    const el = stageRef.current;
    if (!el) return;
    const wheel = (e: WheelEvent) => {
      e.preventDefault();
      const r = el.getBoundingClientRect();
      if (!e.ctrlKey && Math.abs(e.deltaX) > Math.abs(e.deltaY)) {
        if (view.z > 1) {
          setView((v) => clamp(v.z, v.x - e.deltaX, v.y));
          return;
        }
        if (Date.now() - swipeAt.current < 450) return;
        swipeAcc.current += e.deltaX;
        if (Math.abs(swipeAcc.current) > 70) {
          go(swipeAcc.current > 0 ? 1 : -1);
          swipeAcc.current = 0;
          swipeAt.current = Date.now();
        }
        return;
      }
      const dy = e.deltaMode === 1 ? e.deltaY * 16 : e.deltaY;
      zoomAt(view.z * Math.exp(-dy * (e.ctrlKey ? 0.01 : 0.0022)), e.clientX - r.left, e.clientY - r.top);
    };
    el.addEventListener("wheel", wheel, { passive: false });
    return () => el.removeEventListener("wheel", wheel);
  }, [view.z, clamp, go, zoomAt]);

  // pointer: pan when zoomed, otherwise swipe sideways to turn, down to close, up for info
  const drag = useRef<{ x: number; y: number; vx: number; vy: number; t: number; moved: boolean; axis: "x" | "y" | null; hold?: number } | null>(null);
  const clickTimer = useRef(0);
  const down = (e: React.PointerEvent) => {
    if (e.button !== 0) return;
    (e.target as HTMLElement).setPointerCapture?.(e.pointerId);
    drag.current = { x: e.clientX, y: e.clientY, vx: view.x, vy: view.y, t: performance.now(), moved: false, axis: null };
    // press and hold plays a Live Photo, as on the phone
    if (it?.kind === "live") {
      drag.current.hold = window.setTimeout(() => setLivePlay(true), 300);
    }
  };
  const move = (e: React.PointerEvent) => {
    const g = drag.current;
    if (!g) return;
    const dx = e.clientX - g.x;
    const dy = e.clientY - g.y;
    if (!g.moved && Math.hypot(dx, dy) > 5) {
      g.moved = true;
      clearTimeout(g.hold);
      g.axis = Math.abs(dx) > Math.abs(dy) ? "x" : "y";
    }
    if (!g.moved) return;
    if (view.z > 1) {
      setView((v) => clamp(v.z, g.vx + dx, g.vy + dy));
      return;
    }
    if (g.axis === "x") {
      // resistance past the ends
      const end = (dx > 0 && !prev) || (dx < 0 && !next);
      setSlide({ dx: end ? dx / 3 : dx, dy: 0, anim: false });
    } else {
      setSlide({ dx: 0, dy, anim: false });
    }
  };
  const up = (e: React.PointerEvent) => {
    const g = drag.current;
    drag.current = null;
    if (!g) return;
    clearTimeout(g.hold);
    if (livePlay && it?.kind === "live" && !g.moved) {
      setLivePlay(false);
      return;
    }
    if (!g.moved) {
      // with the details up, a click on the photo puts them away
      if (showInfo) {
        setShowInfo(false);
        return;
      }
      // single click toggles the bars; a double click zooms (handled below)
      const cx = e.clientX, cy = e.clientY;
      if (clickTimer.current) {
        clearTimeout(clickTimer.current);
        clickTimer.current = 0;
        const r = stageRef.current?.getBoundingClientRect();
        if (view.z > 1) setView({ z: 1, x: 0, y: 0 });
        else if (r) zoomAt(Math.min(maxZ, 2.5), cx - r.left, cy - r.top);
        return;
      }
      clickTimer.current = window.setTimeout(() => {
        clickTimer.current = 0;
        autoHidden.current = false;
        setChrome((c) => !c);
      }, 230);
      return;
    }
    if (view.z > 1) return;
    const dx = e.clientX - g.x;
    const dy = e.clientY - g.y;
    const fast = performance.now() - g.t < 250;
    if (g.axis === "x") {
      const dir = dx < 0 ? 1 : -1;
      const target = dir > 0 ? next : prev;
      if (target && (Math.abs(dx) > stage.w * 0.18 || (fast && Math.abs(dx) > 40))) {
        setSlide({ dx: -dir * (stage.w + GAP), dy: 0, anim: true });
        setTimeout(() => {
          onIndex(index - dir);
          setSlide({ dx: 0, dy: 0, anim: false });
        }, SLIDE_MS);
        return;
      }
    } else if (dy > 120 || (fast && dy > 60)) {
      onClose();
      return;
    } else if (dy < -60) {
      setShowInfo(true);
    }
    setSlide({ dx: 0, dy: 0, anim: true });
    setTimeout(() => setSlide((s) => ({ ...s, anim: false })), SLIDE_MS);
  };

  useEffect(() => {
    if (!livePlay) return;
    const v = videoRef.current;
    if (v) {
      v.currentTime = 0;
      void v.play().catch(() => setLivePlay(false));
    }
  }, [livePlay, orig?.video]);

  if (!it) {
    return (
      <div className="ph-viewer" ref={rootRef} tabIndex={-1} role="dialog" aria-modal="true" aria-label={t("photos.alt.photo")}>
        <div className="ph-empty">
          <Spinner size={22} />
        </div>
      </div>
    );
  }

  const d = it.created ? new Date(it.created) : null;
  const pull = Math.max(0, slide.dy);
  const fade = 1 - Math.min(0.6, pull / 500);
  const isVideo = it.kind === "video";
  const videoReady = playerOn;

  const pane = (x: Item | undefined, offset: number, current: boolean) => {
    if (!x) return null;
    const b = current ? box : fit(x);
    const src = current ? best(x, orig) : best(x, peekOriginal(x));
    const transform = current
      ? `translate(${slide.dx + view.x}px, ${slide.dy + view.y}px) scale(${view.z * (1 - pull / 2000)})`
      : `translate(${slide.dx + offset}px, 0)`;
    return (
      <div
        key={x.id}
        className={`ph-pane${slide.anim ? " anim" : ""}`}
        style={{ width: b.w, height: b.h, left: (stage.w - b.w) / 2, top: (stage.h - b.h) / 2, transform }}
      >
        {src && <img src={src} alt={current ? altText(x) : ""} draggable={false} />}
        {current && x.kind === "live" && orig?.video && !liveBroken && (
          <video
            ref={videoRef}
            className={`ph-live${livePlay ? " on" : ""}`}
            src={orig.video}
            muted={false}
            playsInline
            onLoadedMetadata={(e) => {
              // a black Live Photo is worse than the still: ask for H.264 next time
              if (e.currentTarget.videoWidth === 0) {
                hevcFailed();
                setLiveBroken(true);
                setLivePlay(false);
              }
            }}
            onEnded={() => setLivePlay(false)}
          />
        )}
        {current && videoReady && (
          <video
            ref={videoEl}
            className="ph-video"
            src={orig!.video}
            autoPlay
            playsInline
            aria-label={altText(x)}
            onLoadedMetadata={(e) => {
              applyPrefs(e.currentTarget);
              checkPicture(e.currentTarget);
            }}
            onTimeUpdate={(e) => checkFrames(e.currentTarget)}
            onPlay={() => setVidPlaying(true)}
            onPause={() => setVidPlaying(false)}
            onError={(e) => {
              const code = e.currentTarget.error?.code;
              // no decoder for the stream: the same as a black picture
              if (code === MediaError.MEDIA_ERR_SRC_NOT_SUPPORTED || code === MediaError.MEDIA_ERR_DECODE) undecodable(e.currentTarget);
              else setVideoErr(t("photos.viewer.cantPlay"));
            }}
          />
        )}
      </div>
    );
  };

  return (
    <div
      className={`ph-viewer${chrome ? "" : " dark"}${showInfo ? " with-info" : ""}`}
      style={{ ["--fade" as string]: fade }}
      ref={rootRef}
      tabIndex={-1}
      role="dialog"
      aria-modal="true"
      aria-label={altText(it)}
      onPointerMove={pointerMoved}
    >
      <div className="ph-stage" ref={stageRef} onPointerDown={down} onPointerMove={move} onPointerUp={up} onPointerCancel={up}>
        {stage.w > 0 && (
          <>
            {pane(prev, -(stage.w + GAP), false)}
            {pane(it, 0, true)}
            {pane(next, stage.w + GAP, false)}
          </>
        )}
        {isVideo && !videoReady && (
          <button
            className="ph-play"
            onPointerDown={(e) => e.stopPropagation()}
            onClick={() => playVideo()}
            aria-label={t("photos.player.play")}
          >
            {wantVideo && orig?.state === "loading" ? <Ring value={orig.fraction} size={30} /> : <Play size={28} />}
          </button>
        )}
        {(videoErr || (wantVideo && orig?.state === "failed")) && (
          <div className="ph-toast-center" role="alert">
            {videoErr ?? orig?.error}
          </div>
        )}
        {prev && (
          <Tooltip text={playerOn ? t("photos.viewer.previousPageTip") : t("photos.viewer.previousArrowTip")} className="ph-nav-at prev">
            <button
              ref={prevBtn}
              className="ph-glass ph-circle ph-nav"
              onPointerDown={(e) => e.stopPropagation()}
              onPointerUp={(e) => e.stopPropagation()}
              onClick={() => go(-1)}
              aria-label={t("photos.viewer.previous")}
            >
              <ChevronLeft size={19} />
            </button>
          </Tooltip>
        )}
        {next && (
          <Tooltip text={playerOn ? t("photos.viewer.nextPageTip") : t("photos.viewer.nextArrowTip")} className="ph-nav-at next">
            <button
              ref={nextBtn}
              className="ph-glass ph-circle ph-nav"
              onPointerDown={(e) => e.stopPropagation()}
              onPointerUp={(e) => e.stopPropagation()}
              onClick={() => go(1)}
              aria-label={t("common.next")}
            >
              <ChevronRight size={19} />
            </button>
          </Tooltip>
        )}
      </div>

      <div className="ph-vbar ph-vtop">
        <Tooltip text={t("photos.viewer.backTip")} side="bottom">
          <button className="ph-glass ph-circle" onClick={onClose} aria-label={t("common.back")}>
            <ChevronLeft size={20} />
          </button>
        </Tooltip>
        <div className="ph-glass ph-vtitle">
          {d ? (
            <>
              <strong>{fmt.day(d)}</strong>
              <span>{fmt.time(d)}</span>
            </>
          ) : (
            <strong>{t("photos.undated")}</strong>
          )}
        </div>
        <span className="ph-vstatus">
          {orig?.state === "loading" && !isVideo && (
            <Tooltip text={orig.phase === "icloud" ? t("photos.viewer.icloudTip") : t("photos.viewer.originalTip")} side="bottom">
              <span className="ph-glass ph-chip" tabIndex={0}>
                {orig.fraction > 0 ? <Ring value={orig.fraction} size={14} /> : <Spinner size={14} />}
                {orig.phase === "icloud" ? t("photos.viewer.icloud") : t("photos.viewer.hd")}
              </span>
            </Tooltip>
          )}
        </span>
      </div>

      {it.kind === "live" && (
        <Tooltip text={t("photos.viewer.playLiveTip")} side="bottom" className="ph-livebadge-at">
          <button
            className={`ph-glass ph-livebadge${livePlay ? " on" : ""}`}
            onPointerEnter={() => orig?.video && setLivePlay(true)}
            onPointerLeave={() => setLivePlay(false)}
            onClick={() => setLivePlay((p) => !p)}
            aria-pressed={livePlay}
          >
            <Live size={15} /> {t("photos.viewer.liveBadge")}
            {livePlay && <Pause size={10} />}
          </button>
        </Tooltip>
      )}

      <div className="ph-vbottom" ref={bottomRef}>
        {!showInfo &&
          (isVideo ? (
            <Player
              el={videoReady ? mainVideo : null}
              src={videoReady ? orig?.video : undefined}
              decodes={decodes}
              dur={it.dur ?? 0}
              loading={wantVideo && orig?.state === "loading" ? orig.fraction : null}
              onToggle={playVideo}
              onDownload={() => onDownload([it.id])}
              onMenu={setVmenu}
            />
          ) : (
            <Strip data={data} index={index} onPick={onIndex} />
          ))}
        <div className="ph-vbar ph-vtools">
          <Tooltip text={t("photos.downloadToPc")}>
            <button className="ph-glass ph-circle ph-tool" onClick={() => onDownload([it.id])} aria-label={t("photos.download")}>
              <Download size={21} />
            </button>
          </Tooltip>
          <div className="ph-glass ph-pill ph-tool-pill">
            <Tooltip text={it.fav ? t("photos.viewer.unfavoriteTip") : t("photos.viewer.favoriteTip")}>
              <button onClick={() => onFavorite(it)} aria-label={t("photos.viewer.favorite")} aria-pressed={!!it.fav}>
                <Heart filled={it.fav} size={21} />
              </button>
            </Tooltip>
            <Tooltip text={showInfo ? t("photos.viewer.hideInfoTip") : t("photos.viewer.infoTip")}>
              <button onClick={() => setShowInfo((s) => !s)} aria-label={t("photos.viewer.info")} aria-pressed={showInfo} className={showInfo ? "is-on" : ""}>
                <InfoCircle active={showInfo} size={21} />
              </button>
            </Tooltip>
          </div>
          <span className="ph-tool-spacer" aria-hidden="true" />
        </div>
      </div>

      {showInfo && <InfoPanel it={it} />}
    </div>
  );
}
