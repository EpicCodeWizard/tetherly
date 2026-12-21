import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

import { t } from "../../i18n";
import type { Feature, Gate, StateChange, StateName } from "../../lib/types";

export type AvFeature = "camera" | "microphone";

const LIVE: StateName[] = ["starting", "running", "stopping", "not_stopped"];

const sameGate = (a: Gate, b: Gate) => JSON.stringify(a) === JSON.stringify(b);

/** The feature row's state, its link gate and the main window's card for it. */
export function useRow(feature: AvFeature) {
  const [state, setState] = useState<StateName | null>(null);
  const [gate, setGate] = useState<Gate | null>(null);
  const [card, setCard] = useState<boolean | null>(null);

  useEffect(() => {
    let alive = true;
    const offs = [
      listen<StateChange>("feature-state", (e) => e.payload.id === feature && setState(e.payload.state)),
      // every feature's gates come together: this window renders again only when its own changed
      listen<Gate[]>("features://gate", (e) => {
        const g = e.payload.find((x) => x.feature === feature);
        if (g) setGate((cur) => (cur && sameGate(cur, g) ? cur : g));
      }),
      listen<Record<string, boolean>>("ui://cards", (e) => setCard(!!e.payload[feature])),
    ];
    Promise.all(offs)
      .then(
        () =>
          Promise.all([invoke<Feature[]>("list_features"), invoke<Record<string, boolean>>("cards_get")]) as Promise<
            [Feature[], Record<string, boolean>]
          >,
      )
      .then(([list, cards]) => {
        if (!alive) return;
        const f = list.find((x) => x.id === feature);
        if (f) {
          setState(f.status.state);
          setGate(f.link);
        }
        setCard(!!cards[feature]);
      })
      .catch((e) => console.error(e));
    return () => {
      alive = false;
      offs.forEach((p) => void p.then((off) => off()));
    };
  }, [feature]);

  const turnOn = useCallback(() => {
    void invoke("cards_set", { card: feature, on: true }).catch((e) => console.error(e));
  }, [feature]);

  return { state, live: state !== null && LIVE.includes(state), running: state === "running", gate, card, turnOn };
}

/** Why the feature cannot run now, or null. */
export function heldText(g: Gate | null): string | null {
  if (!g || g.allowed) return null;
  switch (g.link) {
    case "needs_cable":
      return t("settings.held.needsCable");
    case "bandwidth":
      return t("settings.held.bandwidth");
    case "no_transport":
      return t("settings.held.noTransport");
    default:
      return g.reason ?? t("settings.held.other");
  }
}

/** avsettings.rs HwDevice: whether the hardware camera or microphone is set up on this PC. */
export interface HwDevice {
  installed: boolean;
  unsupported: boolean;
  detail: string;
  /** Microphone only, from the running receiver. */
  state: "off" | "attaching" | "attached" | "failed";
  /** With "failed": why. */
  error: string;
  /** Seconds in `state`. */
  since_s: number;
}

/** This PC's side: `av_settings_get` / `av_settings_set`. */
export function usePcSettings<T extends object>(feature: AvFeature) {
  const [settings, setSettings] = useState<T | null>(null);
  const [hw, setHw] = useState<HwDevice | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [restarting, setRestarting] = useState(false);

  const load = useCallback(() => {
    invoke<{ settings: T; live: boolean; hw?: HwDevice }>("av_settings_get", { feature })
      .then((r) => {
        setSettings(r.settings);
        setHw(r.hw ?? null);
      })
      .catch((e) => setError(String(e)));
  }, [feature]);
  useEffect(load, [load]);

  const set = useCallback(
    (key: keyof T & string, value: unknown) => {
      setError(null);
      invoke<{ settings: T; live: boolean }>("av_settings_set", { feature, key, value })
        .then((r) => {
          setSettings(r.settings);
          if (r.live) setRestarting(true);
        })
        .catch((e) => setError(String(e)));
    },
    [feature],
  );

  return { settings, hw, reload: load, set, error, restarting, doneRestarting: () => setRestarting(false) };
}

// the phone's side, through the data link (avsettings.rs, SettingsLink.swift)

export interface PhoneOption {
  title: string;
  risk?: { title: string; message: string };
}

export interface PhoneRow {
  key: string;
  section: string;
  title: string;
  toggle: boolean;
  current: number;
  options: PhoneOption[];
  failed: string[];
  slider?: { id: string; min: number; max: number; step: number; neutral: number; value: number | null };
  /** Camera "torch" row only; absent when the phone's app predates the flashlight slider. */
  torch?: PhoneTorch;
}

/** The flashlight on the lens in use (or the one the next start uses). */
export interface PhoneTorch {
  has: boolean;
  /** False while iOS holds the torch back, usually because the phone is hot. */
  available: boolean;
  /** Lit now. */
  active: boolean;
  /** False until a camera has been chosen or has streamed. */
  chosen: boolean;
  /** 0 is off, up to 1. */
  level: number;
  /** Why iOS refused the last attempt. */
  error?: string;
}

export interface PhoneSetting {
  id: string;
  group: string;
  title: string;
  info: string;
  scope: string;
  readOnly: boolean;
  explicit: boolean;
  risky: boolean;
  private: boolean;
  kind: "bool" | "int" | "double" | "choice" | "string" | "json";
  min?: number;
  max?: number;
  unit?: string;
  choices?: string[];
  value: unknown;
  shipped: unknown;
  status?: string;
}

// what the phone captures with; sent when a request carries `catalog: true`

export interface CaptureRate {
  fps: number;
  label: string;
  /** Picking it asks first. */
  risk?: { title: string; message: string };
  /** Marked failed on the phone; the phone refuses it until the mark is cleared there. */
  failed?: string;
}

export interface CaptureFormat {
  width: number;
  height: number;
  rates: CaptureRate[];
}

export interface CaptureDevice {
  id: string;
  name: string;
  /** AVCaptureDevice type without its prefix: "WideAngleCamera", "UltraWideCamera", "TelephotoCamera", ... */
  type: string;
  position: "front" | "back" | "unspecified";
  formats: CaptureFormat[];
}

export interface CaptureCatalog {
  current: { device: string; width: number; height: number; fps: number } | null;
  devices: CaptureDevice[];
}

export interface MicDataSource {
  id: number;
  name: string;
  location: string;
  orientation: string;
  /** "omnidirectional", "cardioid", "subcardioid", "stereo". */
  patterns: string[];
  selected?: boolean;
}

export interface MicPort {
  id: string;
  name: string;
  type: string;
  channels: number;
  current: boolean;
  dataSources: MicDataSource[];
}

export interface MicInputs {
  ports: MicPort[];
  /** What the hardware granted, which can differ from the preferred values. */
  granted?: { sampleRate: number; channels: number };
}

interface Answer {
  ok: boolean;
  error?: string;
  confirm?: { title: string; message: string };
  running?: boolean;
  rows?: PhoneRow[];
  settings?: PhoneSetting[];
  capture?: CaptureCatalog;
  inputs?: MicInputs;
  values?: Record<string, unknown>;
}

export interface PhoneState {
  rows: PhoneRow[];
  settings: PhoneSetting[] | null;
  running: boolean;
  /** Camera only; null when the phone's app predates it. */
  capture: CaptureCatalog | null;
  /** Microphone only; null when the phone's app predates it. */
  inputs: MicInputs | null;
  /** Current values of the settings the windows show outside the rows; null means the default. */
  values: Record<string, unknown> | null;
}

/**
 * Reads on open, when developer mode changes, when the window gets focus and when a link comes
 * back; event-driven, no polling. `send` asks first when the phone says a choice is risky.
 */
export function usePhoneSettings(feature: AvFeature, dev: boolean, ask: (title: string, message: string, go: () => void) => void) {
  const [data, setData] = useState<PhoneState | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const seq = useRef(0);

  const call = useCallback(
    async (req: Record<string, unknown>): Promise<void> => {
      const n = ++seq.current;
      setBusy(true);
      try {
        const a = await invoke<Answer>("av_phone_settings", { feature, request: { ...req, dev, catalog: true } });
        if (n !== seq.current) return;
        if (a.confirm) {
          const c = a.confirm;
          ask(c.title, c.message, () => void call({ ...req, confirmed: true }));
          return;
        }
        if (!a.ok) {
          setError(a.error ?? t("settings.phoneRefused"));
          return;
        }
        setError(null);
        // an older phone app sends no values, but in developer mode every setting carries its own
        const values = a.values ?? (a.settings ? Object.fromEntries(a.settings.map((s) => [s.id, s.value])) : null);
        setData({
          rows: a.rows ?? [],
          settings: a.settings ?? null,
          running: !!a.running,
          capture: a.capture ?? null,
          inputs: a.inputs ?? null,
          values,
        });
      } catch (e) {
        if (n === seq.current) setError(String(e));
      } finally {
        if (n === seq.current) setBusy(false);
      }
    },
    [feature, dev, ask],
  );

  // when the last full read finished, so focusing the window again right after skips one
  const refreshedAt = useRef(-Infinity);
  const refresh = useCallback(() => {
    const done = () => void (refreshedAt.current = performance.now());
    void call({ op: "get" }).then(done, done);
  }, [call]);

  // One step of a slider while dragging (flashlight, zoom): no busy state, and a light answer (rows
  // only) that keeps the rest of what the window shows
  const lightStep = useCallback(
    async (req: Record<string, unknown>): Promise<void> => {
      const n = ++seq.current;
      try {
        const a = await invoke<Answer>("av_phone_settings", {
          feature,
          request: { ...req, dev: false, catalog: false },
        });
        if (n !== seq.current) return;
        if (!a.ok) {
          setError(a.error ?? t("settings.phoneRefused"));
          return;
        }
        setError(null);
        const rows = a.rows;
        if (rows) setData((d) => (d ? { ...d, rows, running: !!a.running } : d));
      } catch (e) {
        if (n === seq.current) setError(String(e));
      } finally {
        if (n === seq.current) setBusy(false);
      }
    },
    [feature],
  );

  // a dragged slider follows the thumb at the phone's pace: one request in flight per slider, the
  // latest value waits, nothing queues behind it. The release sends a full request.
  type Pending = { req: Record<string, unknown>; live: boolean };
  const queues = useRef(new Map<string, { running: boolean; next: Pending | null }>());
  const [wants, setWants] = useState<Record<string, number>>({});
  const follow = useCallback(
    (key: string, value: number, req: Record<string, unknown>, live: boolean) => {
      let q = queues.current.get(key);
      if (!q) queues.current.set(key, (q = { running: false, next: null }));
      q.next = { req, live };
      setWants((w) => (w[key] === value ? w : { ...w, [key]: value }));
      if (q.running) return;
      q.running = true;
      const queue = q;
      void (async () => {
        try {
          while (queue.next) {
            const s = queue.next;
            queue.next = null;
            if (s.live) await lightStep(s.req);
            else await call(s.req);
          }
        } finally {
          queue.running = false;
          setWants((w) => {
            const { [key]: _, ...rest } = w;
            return rest;
          });
        }
      })();
    },
    [call, lightStep],
  );
  const torch = useCallback(
    (level: number, live = false) => follow("torch", level, { op: "torch", level }, live),
    [follow],
  );
  const slide = useCallback(
    (id: string, shown: number, value: number | null, live = false) => follow(id, shown, { op: "set", id, value }, live),
    [follow],
  );
  const torchWant = wants.torch ?? null;

  useEffect(() => {
    refresh();
    const onFocus = () => {
      if (performance.now() - refreshedAt.current >= 5000) refresh();
    };
    window.addEventListener("focus", onFocus);
    // the gates come on any feature's change: the phone is asked again only when this feature's
    // gate opened or moved to another transport
    let seen = "";
    const off = listen<Gate[]>("features://gate", (e) => {
      const g = e.payload.find((x) => x.feature === feature);
      const key = g?.allowed ? JSON.stringify(g.transport) : "";
      if (key && key !== seen) refresh();
      seen = key;
    });
    return () => {
      window.removeEventListener("focus", onFocus);
      void off.then((f) => f());
    };
  }, [refresh, feature]);

  return {
    data,
    error,
    busy,
    refresh,
    chooseRow: (key: string, option: number) => void call({ op: "row", key, option }),
    setValue: (id: string, value: unknown): Promise<void> => call({ op: "set", id, value }),
    /** Camera only: switches the camera and its format (the phone picks the pixel format). */
    capture: (device: string, width: number, height: number, fps: number) => void call({ op: "capture", device, width, height, fps }),
    /**
     * Camera only: the flashlight, 0 (off) to 1; lit only while the camera streams. `live` for
     * steps during a drag (a light answer); the level on release refreshes the whole window.
     */
    torch,
    /** The flashlight level on its way to the phone, shown until the phone has answered. */
    torchWant,
    /**
     * A slider setting (zoom, exposure) sent while it is dragged, like the flashlight: `shown` is the
     * thumb's value, `value` what the phone gets (null: the default); `live` for steps during a drag.
     */
    slide,
    /** Slider values on their way to the phone, by setting id, shown until the phone has answered. */
    wants,
    clearFailure: (id: string) => void call({ op: "clearFailure", id }),
    reset: () => void call({ op: "reset" }),
  };
}

/** Developer mode, remembered per window. */
export function useDevMode(feature: AvFeature): [boolean, (v: boolean) => void] {
  const key = `tetherly.${feature}.developer`;
  const [dev, setDev] = useState(() => localStorage.getItem(key) === "1");
  return [
    dev,
    (v: boolean) => {
      localStorage.setItem(key, v ? "1" : "0");
      setDev(v);
    },
  ];
}
