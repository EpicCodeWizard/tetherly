import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { fmt } from "./data";
import { Check, Download, Ellipsis, Pause, Play, Ring, Speaker, SpeakerSlash } from "./icons";
import Tooltip from "../../ui/Tooltip";
import { t } from "../../i18n/index.ts";

// The video controls of the viewer, after the Photos app on iOS 26: a glass capsule in place of
// the thumbnail strip with play and pause, elapsed time, a filmstrip scrubber, the time left,
// mute and a more menu. Keys (handled by the viewer): Space plays and pauses, Left and Right
// seek 5 s once the video is open, M mutes, Page Up and Page Down go to the previous and next item.

/** Kept for the session (mute for good); applied to every video the viewer opens. */
const prefs = { muted: localStorage.getItem("photos.video.muted") === "1", rate: 1, loop: false };
const subs = new Set<() => void>();

export function applyPrefs(el: HTMLVideoElement) {
  el.muted = prefs.muted;
  el.loop = prefs.loop;
  el.defaultPlaybackRate = prefs.rate;
  el.playbackRate = prefs.rate;
}

export function setPrefs(p: Partial<typeof prefs>, el?: HTMLVideoElement | null) {
  Object.assign(prefs, p);
  if (p.muted !== undefined) localStorage.setItem("photos.video.muted", p.muted ? "1" : "0");
  if (el) applyPrefs(el);
  for (const f of subs) f();
}

export const toggleMute = (el?: HTMLVideoElement | null) => setPrefs({ muted: !prefs.muted }, el);

export function seekBy(el: HTMLVideoElement, s: number) {
  const d = Number.isFinite(el.duration) ? el.duration : 0;
  el.currentTime = Math.max(0, Math.min(d, el.currentTime + s));
}

function usePrefs() {
  const [, set] = useState(0);
  useEffect(() => {
    const f = () => set((n) => n + 1);
    subs.add(f);
    return () => void subs.delete(f);
  }, []);
  return prefs;
}

const SPEEDS = [0.5, 1, 1.5, 2];
const FRAMES = 12;

/** Frames along the video for the scrubber, drawn from a second muted element. */
function useFilmstrip(src: string | undefined, decodes: boolean) {
  const [frames, setFrames] = useState<string[]>([]);
  useEffect(() => {
    setFrames([]);
    if (!src || !decodes) return;
    let dead = false;
    const v = document.createElement("video");
    v.muted = true;
    v.preload = "auto";
    v.src = src;
    const seek = (t: number) =>
      new Promise<void>((done) => {
        v.addEventListener("seeked", () => done(), { once: true });
        v.currentTime = t;
      });
    (async () => {
      await new Promise((ok, fail) => {
        v.addEventListener("loadeddata", ok, { once: true });
        v.addEventListener("error", fail, { once: true });
      });
      if (!v.videoWidth || !Number.isFinite(v.duration)) return;
      const c = document.createElement("canvas");
      c.height = 72;
      c.width = Math.max(1, Math.round((72 * v.videoWidth) / v.videoHeight));
      const g = c.getContext("2d");
      if (!g) return;
      const out: string[] = [];
      for (let i = 0; i < FRAMES && !dead; i++) {
        await seek((v.duration * (i + 0.5)) / FRAMES);
        if (dead) break;
        g.drawImage(v, 0, 0, c.width, c.height);
        out.push(c.toDataURL("image/jpeg", 0.72));
        setFrames([...out]);
      }
    })()
      .catch(() => {})
      .finally(() => {
        v.removeAttribute("src");
        v.load();
      });
    return () => {
      dead = true;
    };
  }, [src, decodes]);
  return frames;
}

interface Props {
  /** the playing element, once the original is in */
  el: HTMLVideoElement | null;
  /** its source, for the filmstrip */
  src?: string;
  /** the picture decodes (no filmstrip from a black video) */
  decodes: boolean;
  /** the item's length, until the file says */
  dur: number;
  /** how far the original is while it loads */
  loading: number | null;
  onToggle(): void;
  onDownload(): void;
  onMenu(open: boolean): void;
}

export default function Player({ el, src, decodes, dur, loading, onToggle, onDownload, onMenu }: Props) {
  const p = usePrefs();
  const [paused, setPaused] = useState(true);
  const [time, setTime] = useState(0);
  const [length, setLength] = useState(dur);
  const [menu, setMenu] = useState(false);
  const frames = useFilmstrip(src, decodes);
  const track = useRef<HTMLDivElement>(null);
  const wrap = useRef<HTMLDivElement>(null);
  const scrub = useRef<{ wasPlaying: boolean } | null>(null);
  const fill = useRef<HTMLDivElement>(null);
  const head = useRef<HTMLDivElement>(null);

  useEffect(() => {
    setLength(dur);
    setTime(0);
    setPaused(true);
    if (!el) return;
    const sync = () => {
      setPaused(el.paused);
      setTime(el.currentTime);
      if (Number.isFinite(el.duration) && el.duration > 0) setLength(el.duration);
    };
    const evs = ["play", "pause", "timeupdate", "durationchange", "loadedmetadata", "seeked", "ended"];
    for (const e of evs) el.addEventListener(e, sync);
    sync();
    return () => {
      for (const e of evs) el.removeEventListener(e, sync);
    };
  }, [el, dur]);

  // playhead and fill go through refs (60 Hz max); React state only follows timeupdate
  const paint = (at: number) => {
    const f = length > 0 ? Math.min(1, Math.max(0, at / length)) : 0;
    if (fill.current) fill.current.style.transform = `scaleX(${f})`;
    if (head.current) head.current.style.transform = `translateX(${f * 100}%)`;
  };
  const paintRef = useRef(paint);
  paintRef.current = paint;
  // while playing, the element is ahead of the last timeupdate
  useLayoutEffect(() => paint(el && !el.paused && !scrub.current ? el.currentTime : time));
  useEffect(() => {
    if (!el || paused) return;
    let last = -Infinity;
    let r = requestAnimationFrame(function tick(now) {
      r = requestAnimationFrame(tick);
      if (now - last < 16) return;
      last = now;
      paintRef.current(el.currentTime);
    });
    return () => cancelAnimationFrame(r);
  }, [el, paused]);

  useEffect(() => onMenu(menu), [menu, onMenu]);
  useEffect(() => {
    if (!menu) return;
    wrap.current?.querySelector<HTMLButtonElement>("[role^=menuitem]")?.focus({ preventScroll: true });
    const outside = (e: PointerEvent) => {
      if (!wrap.current?.contains(e.target as Node)) setMenu(false);
    };
    document.addEventListener("pointerdown", outside);
    return () => document.removeEventListener("pointerdown", outside);
  }, [menu]);

  const at = (clientX: number) => {
    const r = track.current?.getBoundingClientRect();
    if (!r || !r.width) return 0;
    return Math.max(0, Math.min(1, (clientX - r.left) / r.width)) * length;
  };
  const seekTo = (t: number) => {
    if (!el) return;
    el.currentTime = t;
    setTime(t);
  };
  const down = (e: React.PointerEvent) => {
    if (!el || e.button !== 0) return;
    e.currentTarget.setPointerCapture(e.pointerId);
    scrub.current = { wasPlaying: !el.paused };
    el.pause();
    seekTo(at(e.clientX));
  };
  const move = (e: React.PointerEvent) => {
    if (scrub.current) seekTo(at(e.clientX));
  };
  const up = () => {
    const s = scrub.current;
    scrub.current = null;
    if (s?.wasPlaying && el) void el.play().catch(() => {});
  };
  // Left and Right reach the viewer first (5 s); Home and End jump to the ends here
  const trackKey = (e: React.KeyboardEvent) => {
    if (!el) return;
    if (e.key === "Home") seekTo(0);
    else if (e.key === "End") seekTo(length);
    else return;
    e.preventDefault();
  };

  const menuKey = (e: React.KeyboardEvent<HTMLElement>) => {
    const items = [...e.currentTarget.querySelectorAll<HTMLButtonElement>("button:not(:disabled)")];
    const i = items.indexOf(document.activeElement as HTMLButtonElement);
    const step = e.key === "ArrowDown" ? 1 : e.key === "ArrowUp" ? -1 : 0;
    if (step) {
      e.preventDefault();
      e.stopPropagation();
      items[(i + step + items.length) % items.length]?.focus();
    } else if (e.key === "Escape" || e.key === "Tab") {
      if (e.key === "Escape") {
        e.preventDefault();
        e.stopPropagation();
        wrap.current?.querySelector<HTMLButtonElement>("[aria-haspopup]")?.focus();
      }
      setMenu(false);
    }
  };

  const shown = Math.min(time, length);
  const left = Math.max(0, length - shown);
  const playing = !!el && !paused;

  return (
    <div className="ph-vbar ph-vplayer-at">
      <div className="ph-glass ph-vplayer" role="group" aria-label={t("photos.player.controls")}>
        <Tooltip text={playing ? t("photos.player.pauseTip") : t("photos.player.playTip")}>
          <button className="ph-vp-btn ph-vp-play" onClick={onToggle} aria-label={playing ? t("photos.player.pause") : t("photos.player.play")}>
            {loading != null ? <Ring value={loading} size={20} /> : playing ? <Pause size={22} /> : <Play size={22} />}
          </button>
        </Tooltip>
        <span className="ph-vp-time" aria-hidden="true">
          {fmt.dur(Math.floor(shown))}
        </span>
        <div
          ref={track}
          className={`ph-vp-track${frames.length ? " film" : ""}${el ? "" : " off"}`}
          role="slider"
          tabIndex={el ? 0 : -1}
          aria-label={t("photos.player.position")}
          aria-valuemin={0}
          aria-valuemax={Math.round(length)}
          aria-valuenow={Math.round(shown)}
          aria-valuetext={t("photos.player.positionValue", { at: fmt.dur(Math.floor(shown)), length: fmt.dur(length) })}
          aria-disabled={!el}
          onPointerDown={down}
          onPointerMove={move}
          onPointerUp={up}
          onPointerCancel={up}
          onKeyDown={trackKey}
        >
          {frames.length > 0 ? (
            <div className="ph-vp-film" aria-hidden="true">
              {Array.from({ length: FRAMES }, (_, i) => (
                <span key={i}>{frames[i] && <img src={frames[i]} alt="" draggable={false} decoding="async" />}</span>
              ))}
            </div>
          ) : (
            <div className="ph-vp-line" aria-hidden="true">
              <div className="ph-vp-fill" ref={fill} />
            </div>
          )}
          <div className="ph-vp-rail" ref={head} aria-hidden="true">
            <div className="ph-vp-head" />
          </div>
        </div>
        <span className="ph-vp-time" aria-hidden="true">
          {t("photos.player.remaining", { time: fmt.dur(Math.ceil(left)) })}
        </span>
        <Tooltip text={p.muted ? t("photos.player.unmuteTip") : t("photos.player.muteTip")}>
          <button className="ph-vp-btn" onClick={() => toggleMute(el)} aria-label={t("photos.player.mute")} aria-pressed={p.muted}>
            {p.muted ? <SpeakerSlash size={20} /> : <Speaker size={20} />}
          </button>
        </Tooltip>
        <div className="ph-menu-wrap" ref={wrap}>
          <Tooltip text={menu ? "" : t("photos.player.more")}>
            <button
              className={`ph-vp-btn${menu ? " is-open" : ""}`}
              onClick={() => setMenu((m) => !m)}
              aria-label={t("photos.player.more")}
              aria-haspopup="menu"
              aria-expanded={menu}
            >
              <Ellipsis size={20} />
            </button>
          </Tooltip>
          {menu && (
            <div className="ph-menu ph-glass" role="menu" aria-label={t("photos.player.options")} onKeyDown={menuKey}>
              <button role="menuitemcheckbox" aria-checked={p.loop} onClick={() => setPrefs({ loop: !p.loop }, el)}>
                <span className="ph-menu-check">{p.loop && <Check size={15} />}</span>
                <span>{t("photos.player.loop")}</span>
              </button>
              <hr />
              <p className="ph-menu-label" id="ph-vp-speed">
                {t("photos.player.speed")}
              </p>
              <div role="group" aria-labelledby="ph-vp-speed">
                {SPEEDS.map((s) => (
                  <button key={s} role="menuitemradio" aria-checked={p.rate === s} onClick={() => setPrefs({ rate: s }, el)}>
                    <span className="ph-menu-check">{p.rate === s && <Check size={15} />}</span>
                    <span>{s === 1 ? t("photos.player.normalSpeed") : t("photos.player.speedValue", { rate: s })}</span>
                  </button>
                ))}
              </div>
              <hr />
              <button
                role="menuitem"
                onClick={() => {
                  setMenu(false);
                  onDownload();
                }}
              >
                <span>{t("photos.downloadToPc")}</span>
                <Download size={17} />
              </button>
            </div>
          )}
        </div>
      </div>
    </div>
  );
}
