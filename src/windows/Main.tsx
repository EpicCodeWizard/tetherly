import { memo, useCallback, useEffect, useMemo, useRef, useState, type ComponentType, type SVGProps } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import * as autostart from "@tauri-apps/plugin-autostart";

import TitleBar from "../ui/TitleBar";
import Tooltip from "../ui/Tooltip";
import Switch from "../ui/controls/Switch";
import {
  IconBell,
  IconCamera,
  IconClipboard,
  IconFolder,
  IconBluetooth,
  IconCable,
  IconGear,
  IconWifi,
  IconWindow,
  IconMic,
  IconMusic,
  IconPhone,
  IconPhotos,
  IconScreen,
} from "../ui/icons";
import { useDataLinkSelect } from "../lib/datalink";
import type { DataLinkStatus, Feature, Gate, LinkKind, StateChange, StateName } from "../lib/types";
import PairingScreen, { StepRow, liveText, type PairProgress } from "./Pairing";
import ProbePanel from "./ProbePanel";
import AdminModal, { useAdmin } from "./AdminModal";
import { ADMIN_TEXT, adminHeld, adminItems, needsAdmin } from "./adminsetup";
import { t, type Key } from "../i18n";
import logo from "../assets/logo.svg";
import "./main.css";

const Pairing = memo(PairingScreen);

type CardKey = "notifications" | "media" | "clipboard" | "files" | "camera" | "microphone";
type Cards = Record<CardKey, boolean>;

interface CardDef {
  id: string;
  title: string;
  icon: ComponentType<SVGProps<SVGSVGElement>>;
  /** Feature ids (registry) whose gates and availability decide the card. Any one usable is enough. */
  features: string[];
  /** Rows that run for the card; running any of them is "on". */
  rows: string[];
  /** Opens a window (always a gray tile) or toggles a background card. */
  window?: string;
  card?: CardKey;
  settings?: string;
  /** Why the card is held, in place of the first gate's link text (not setup's). */
  needs?: string;
  /** The state line while every usable gate is limited (`Gate.limited`). */
  limitedState?: string;
}

const CARDS: CardDef[] = [
  // mirrors over the cable or Wi-Fi; remote control only with Bluetooth; Bluetooth alone is audio only
  { id: "screen", title: t("main.cards.screen"), icon: IconScreen, features: ["screen-mirror", "airplay", "remote-control", "bluetooth-speaker"], rows: [], window: "mirror", needs: t("main.cards.screenNeeds"), limitedState: t("main.cards.screenLimited") },
  { id: "notifications", title: t("main.cards.notifications"), icon: IconBell, features: ["notifications"], rows: ["notifications-media", "notifications"], card: "notifications" },
  { id: "media", title: t("main.cards.media"), icon: IconMusic, features: ["notifications"], rows: ["notifications-media", "media-controls"], card: "media" },
  // without Bluetooth (cable or Wi-Fi only) the window is contacts only
  { id: "phone", title: t("main.cards.phone"), icon: IconPhone, features: ["phone-calls"], rows: [], window: "phone", limitedState: t("main.cards.phoneLimited") },
  { id: "clipboard", title: t("main.cards.clipboard"), icon: IconClipboard, features: ["clipboard"], rows: ["clipboard"], card: "clipboard" },
  { id: "files", title: t("main.cards.files"), icon: IconFolder, features: ["files-windows"], rows: ["files"], card: "files" },
  { id: "photos", title: t("main.cards.photos"), icon: IconPhotos, features: ["photos"], rows: [], window: "photos" },
  { id: "camera", title: t("main.cards.camera"), icon: IconCamera, features: ["camera"], rows: ["camera"], card: "camera", settings: "camera-settings" },
  { id: "microphone", title: t("main.cards.microphone"), icon: IconMic, features: ["microphone"], rows: ["microphone"], card: "microphone", settings: "mic-settings" },
];

const LIVE: StateName[] = ["starting", "running", "stopping", "not_stopped"];

function heldText(g: Gate | undefined, unavailable: string | null, needs?: string): string {
  if (unavailable) return unavailable;
  if (!g || g.ready) return "";
  if (needs && g.link !== "native" && g.link !== "ready") return needs;
  switch (g.link) {
    case "needs_cable":
      return t("main.held.needsCable");
    case "needs_bluetooth":
      return t("main.held.needsBluetooth");
    case "needs_wifi":
      return t("main.held.needsWifi");
    case "bandwidth":
      return t("main.held.bandwidth");
    case "no_transport":
      return t("main.held.noTransport");
    default:
      return g.held ?? t("main.held.notNow");
  }
}

function useMainState() {
  const [features, setFeatures] = useState<Feature[]>([]);
  const [states, setStates] = useState<Record<string, StateName>>({});
  const [cards, setCards] = useState<Cards | null>(null);
  const [open, setOpen] = useState<string[]>([]);
  const [name, setName] = useState<string | null>(null);
  const [phoneLink, setPhoneLink] = useState(false);
  const [loaded, setLoaded] = useState(false);

  useEffect(() => {
    let alive = true;
    const offs = [
      listen<StateChange>("feature-state", (ev) =>
        setStates((s) => (s[ev.payload.id] === ev.payload.state ? s : { ...s, [ev.payload.id]: ev.payload.state })),
      ),
      listen<Gate[]>("features://gate", (ev) => {
        const by = new Map(ev.payload.map((g) => [g.feature, g]));
        setFeatures((list) => list.map((f) => ({ ...f, link: by.get(f.feature) ?? f.link })));
      }),
      listen<Cards>("ui://cards", (ev) => setCards(ev.payload)),
      listen<{ on: boolean }>("phonelink://status", (ev) => setPhoneLink(ev.payload.on)),
      listen<string[]>("ui://windows", (ev) => setOpen(ev.payload)),
      // display: the phone's own name, else its model (uiwin.rs keeps generic names out)
      listen<{ display?: string | null }>("ui://identity", (ev) => setName(ev.payload.display || null)),
    ];
    Promise.all(offs)
      .then(
        () =>
          Promise.all([
            invoke<Feature[]>("list_features"),
            invoke<Cards>("cards_get"),
            invoke<string[]>("windows_open"),
            invoke<{ display?: string | null }>("phone_identity").catch(() => null),
          ]) as Promise<[Feature[], Cards, string[], { display?: string | null } | null]>,
      )
      .then(([list, c, w, id]) => {
        if (!alive) return;
        setFeatures(list);
        setStates(Object.fromEntries(list.map((f) => [f.id, f.status.state])));
        setCards(c);
        setOpen(w);
        if (id?.display) setName(id.display);
        void invoke<{ on: boolean }>("phonelink_status").then((p) => alive && setPhoneLink(p.on));
      })
      .catch((e) => console.error(e))
      .finally(() => alive && setLoaded(true));
    return () => {
      alive = false;
      for (const o of offs) void o.then((off) => off());
    };
  }, []);

  useEffect(() => {
    if (loaded) void invoke("ui_ready");
  }, [loaded]);

  return { features, states, cards, setCards, open, name, phoneLink };
}

const LINKS: { kind: LinkKind; label: string; icon: ComponentType<SVGProps<SVGSVGElement>> }[] = [
  { kind: "wired", label: t("statusbar.links.wired"), icon: IconCable },
  { kind: "bluetooth", label: t("statusbar.links.bluetooth"), icon: IconBluetooth },
  { kind: "wifi", label: t("statusbar.links.wifi"), icon: IconWifi },
];

type ChipState = "active" | "up" | "connecting" | "app" | "off";

// "Connected" only while the data link is up over that transport; the cable or Bluetooth there
// with the iPhone app not answering on it is "App not open", one being brought up "Connecting"
function linkState(status: DataLinkStatus | null, kind: LinkKind, phoneBt: boolean, phoneWired: boolean): ChipState {
  if (status?.active?.kind === kind) return "active";
  if (status?.transports.some((t) => t.transport?.kind === kind)) return "up";
  if (status?.connecting.some((t) => t.kind === kind)) return "connecting";
  if ((kind === "bluetooth" && phoneBt) || (kind === "wired" && phoneWired)) return "app";
  return "off";
}

const CHIP_TEXT: Record<ChipState, Key> = {
  active: "statusbar.links.inUse",
  up: "statusbar.links.connected",
  connecting: "statusbar.links.connecting",
  app: "statusbar.links.appNotOpen",
  off: "statusbar.links.notConnected",
};

/** The data link is up: something carries the cards. */
const linkUpOf = (s: DataLinkStatus | null) => s?.active != null || (s?.transports.some((t) => !!t.transport) ?? false);

// the autostart entry runs tetherly.exe --background: tray only, no window
const StartAtSignIn = memo(function StartAtSignIn() {
  const [on, setOn] = useState<boolean | null>(null);
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState("");
  useEffect(() => {
    let alive = true;
    autostart
      .isEnabled()
      .then((v) => alive && setOn(v))
      .catch((e) => console.error("autostart", e));
    return () => {
      alive = false;
    };
  }, []);
  const change = (v: boolean) => {
    setBusy(true);
    setErr("");
    (v ? autostart.enable() : autostart.disable())
      .then(() => autostart.isEnabled())
      .then(setOn)
      .catch((e) => setErr(t("statusbar.startAtSignInFailed", { error: String(e) })))
      .finally(() => setBusy(false));
  };
  return (
    <Tooltip text={err || t("statusbar.startAtSignInTip")} side="top" className="signin-tip">
      <label className={`signin${err ? " signin-err" : ""}`}>
        <span className="signin-label">{t("statusbar.startAtSignIn")}</span>
        <Switch on={on ?? false} disabled={on === null || busy} onChange={change} label={t("statusbar.startAtSignIn")} />
      </label>
    </Tooltip>
  );
});

type UpdateStep = { kind: "ready" } | { kind: "downloading"; pct: number | null } | { kind: "installing" } | { kind: "failed"; error: string };

// checked once per window load; a failed check only logs (the backend logs it too)
const UpdateButton = memo(function UpdateButton() {
  const [version, setVersion] = useState<string | null>(null);
  const [step, setStep] = useState<UpdateStep>({ kind: "ready" });
  useEffect(() => {
    let alive = true;
    invoke<{ current: string; available: string | null }>("update_check")
      .then((u) => alive && setVersion(u.available))
      .catch((e) => console.warn("update check", e));
    const off = listen<number | null>("update://progress", (ev) => {
      if (alive) setStep(ev.payload === 100 ? { kind: "installing" } : { kind: "downloading", pct: ev.payload });
    });
    return () => {
      alive = false;
      void off.then((f) => f());
    };
  }, []);
  if (!version) return null;
  const install = () => {
    setStep({ kind: "downloading", pct: null });
    // on success this process exits into the installer; resolving means nothing newer after all
    invoke<string>("update_install")
      .then(() => setVersion(null))
      .catch((e) => setStep({ kind: "failed", error: String(e) }));
  };
  const label =
    step.kind === "downloading"
      ? step.pct === null ? t("statusbar.updateDownloadingNoPct") : t("statusbar.updateDownloading", { pct: step.pct })
      : step.kind === "installing" ? t("statusbar.updateInstalling")
      : t("statusbar.update", { version: `v${version}` });
  const busy = step.kind === "downloading" || step.kind === "installing";
  const tip = step.kind === "failed" ? t("statusbar.updateFailed", { error: step.error }) : t("statusbar.updateTip", { version: `v${version}` });
  return (
    <Tooltip text={tip} side="top">
      <button className={`pair-new update-btn${step.kind === "failed" ? " update-failed" : ""}`} disabled={busy} onClick={install}>
        {label}
      </button>
    </Tooltip>
  );
});

// reads only the three chip states from the link's status, so its other changes render nothing here
const LinkStatus = memo(function LinkStatus({ phoneBt, phoneWired }: { phoneBt: boolean; phoneWired: boolean }) {
  const states = useDataLinkSelect((status) => LINKS.map((l) => linkState(status, l.kind, phoneBt, phoneWired)).join(" "));
  const each = states.split(" ") as ChipState[];
  return (
    <div className="links" role="list" aria-label={t("statusbar.links.label")}>
      {LINKS.map((l, i) => {
        const s = each[i];
        const tip = t(CHIP_TEXT[s]);
        const Icon = l.icon;
        return (
          <Tooltip key={l.kind} text={t("statusbar.links.tip", { link: l.label, state: tip })} side="top">
            <span className={`link link-${s === "active" || s === "up" ? s : "off"}`} role="listitem" aria-label={t("statusbar.links.tip", { link: l.label, state: tip })} tabIndex={0}>
              <Icon className="link-icon" width={18} height={18} strokeWidth={1.8} />
              <span className="link-text" aria-hidden>
                <span className="link-label">{l.label}</span>
                <span className="link-state">{tip}</span>
              </span>
            </span>
          </Tooltip>
        );
      })}
    </div>
  );
});

/** Pairing a different iPhone removes this one from the PC first, so it asks. */
function RepairDialog({ phone, pcName, onCancel, onConfirm }: { phone: string; pcName: string; onCancel: () => void; onConfirm: () => Promise<void> }) {
  const cancel = useRef<HTMLButtonElement>(null);
  const box = useRef<HTMLDivElement>(null);
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState("");
  // pair://remove-progress: which step the backend is on while it clears
  const [prog, setProg] = useState<{ step: number; of: number; key: string } | null>(null);
  useEffect(() => {
    const un = listen<{ step: number; of: number; key: string }>("pair://remove-progress", (e) => setProg(e.payload));
    return () => { un.then((f) => f()); };
  }, []);

  useEffect(() => {
    const before = document.activeElement as HTMLElement | null;
    cancel.current?.focus();
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") onCancel();
      // keep Tab inside the dialog
      if (e.key === "Tab" && box.current) {
        const f = [...box.current.querySelectorAll<HTMLElement>("button:not(:disabled)")];
        if (!f.length) return;
        const i = f.indexOf(document.activeElement as HTMLElement);
        if (e.shiftKey && i <= 0) { e.preventDefault(); f[f.length - 1].focus(); }
        else if (!e.shiftKey && i === f.length - 1) { e.preventDefault(); f[0].focus(); }
      }
    };
    window.addEventListener("keydown", onKey);
    return () => {
      window.removeEventListener("keydown", onKey);
      before?.focus?.();
    };
  }, [onCancel]);

  return (
    <div className="modal-scrim" onMouseDown={(e) => e.target === e.currentTarget && !busy && onCancel()}>
      <div className="modal" role="dialog" aria-modal="true" aria-labelledby="repair-title" aria-describedby="repair-body" ref={box}>
        <h2 id="repair-title" className="modal-title display">{t("main.repairDialog.title")}</h2>
        <p id="repair-body" className="modal-body">
          {t("main.repairDialog.body", { phone, pc: pcName })}
        </p>
        {busy && (
          <div className="modal-progress">
            <div
              className="modal-bar"
              role="progressbar"
              aria-valuemin={0}
              aria-valuemax={prog?.of ?? 1}
              aria-valuenow={prog ? prog.step - 1 : 0}
              aria-labelledby="repair-step"
            >
              <span style={{ transform: `scaleX(${prog ? (prog.step - 1) / prog.of : 0})` }} />
            </div>
            <p id="repair-step" className="modal-step" aria-live="polite">
              {t(`main.repairDialog.steps.${prog?.key ?? "stopping"}` as Key)}
            </p>
          </div>
        )}
        {err && <p className="modal-err" role="alert">{err}</p>}
        <div className="modal-actions">
          <button ref={cancel} className="modal-btn" onClick={onCancel} disabled={busy}>
            {t("common.cancel")}
          </button>
          <button
            className="modal-btn modal-btn-danger"
            disabled={busy}
            onClick={() => {
              setBusy(true);
              setErr("");
              setProg(null);
              onConfirm().catch((e) => {
                setErr(String(e));
                setBusy(false);
              });
            }}
          >
            {busy ? t("main.repairDialog.clearing") : t("main.repairDialog.confirm")}
          </button>
        </div>
      </div>
    </div>
  );
}

/** wired.rs: Apple's usbmux service and this PC's driver choice. */
interface DriverView {
  ask: boolean;
  store_app: boolean;
  own_driver: boolean;
  apple_usbmux: boolean;
  busy: boolean;
  note: string;
}

function useDriverView() {
  const [view, setView] = useState<DriverView | null>(null);
  useEffect(() => {
    let alive = true;
    void invoke<DriverView>("usb_driver_status")
      .then((v) => alive && setView(v))
      .catch(() => {});
    const off = listen<DriverView>("usb-driver://status", (ev) => setView(ev.payload));
    return () => {
      alive = false;
      void off.then((f) => f());
    };
  }, []);
  return [view, setView] as const;
}

// Apple's usbmux service is down and Tetherly could not start it in the background: open or
// install the Apple Devices app, or use Tetherly's own driver on this PC. Stays until one works.
function AppleServiceModal({ view, onView }: { view: DriverView; onView: (v: DriverView) => void }) {
  const primary = useRef<HTMLButtonElement>(null);
  const box = useRef<HTMLDivElement>(null);
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState("");

  useEffect(() => {
    const before = document.activeElement as HTMLElement | null;
    primary.current?.focus();
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Tab" && box.current) {
        const f = [...box.current.querySelectorAll<HTMLElement>("button:not(:disabled)")];
        if (!f.length) return;
        const i = f.indexOf(document.activeElement as HTMLElement);
        if (e.shiftKey && i <= 0) { e.preventDefault(); f[f.length - 1].focus(); }
        else if (!e.shiftKey && i === f.length - 1) { e.preventDefault(); f[0].focus(); }
      }
    };
    window.addEventListener("keydown", onKey);
    return () => {
      window.removeEventListener("keydown", onKey);
      before?.focus?.();
    };
  }, []);

  function run(cmd: string) {
    setBusy(true);
    setErr("");
    invoke<DriverView>(cmd)
      .then(onView)
      .catch((e) => setErr(String(e)))
      .finally(() => setBusy(false));
  }

  const waiting = busy || view.busy;
  return (
    <div className="modal-scrim">
      <div className="modal" role="dialog" aria-modal="true" aria-labelledby="apple-title" aria-describedby="apple-body" ref={box}>
        <h2 id="apple-title" className="modal-title display">{t("main.appleService.title")}</h2>
        <p id="apple-body" className="modal-body">
          {view.store_app
            ? t("main.appleService.bodyStoreApp")
            : t("main.appleService.bodyNoApp")}{" "}
          {t("main.appleService.bodyOr")}
        </p>
        {view.note && <p className="modal-note" role="status">{view.note}</p>}
        {err && <p className="modal-err" role="alert">{err}</p>}
        <div className="modal-actions">
          <Tooltip text={t("main.appleService.continueTip")} side="top">
            <button className="modal-btn" onClick={() => run("usb_driver_continue")} disabled={waiting}>
              {t("main.appleService.continue")}
            </button>
          </Tooltip>
          {view.store_app ? (
            <button ref={primary} className="modal-btn modal-btn-primary" onClick={() => run("usb_driver_launch_app")} disabled={waiting}>
              {waiting ? t("main.appleService.opening") : t("main.appleService.launch")}
            </button>
          ) : (
            <button ref={primary} className="modal-btn modal-btn-primary" onClick={() => run("usb_driver_install_app")} disabled={busy}>
              {t("main.appleService.install")}
            </button>
          )}
        </div>
      </div>
    </div>
  );
}

interface Grants {
  notifications: boolean | null;
  contacts: boolean | null;
  pc_name: string;
}

// grants iOS never answers (pairflow.rs): an off one gets a dismissible note
const GRANT_NOTES: { key: "notifications" | "contacts"; text: string; toggle: string }[] = [
  { key: "notifications", text: t("main.grants.notifications"), toggle: t("main.grants.notificationsToggle") },
  { key: "contacts", text: t("main.grants.contacts"), toggle: t("main.grants.contactsToggle") },
];

interface CardView {
  def: CardDef;
  available: boolean;
  held: string;
  /** Available but cut down, and why ("" for the whole card). */
  limited: string;
  on: boolean;
  busy: boolean;
}

/** The three rows of setup that need Bluetooth (pairflow's `bluetooth_step`s the checklist shows). */
const BT_ROWS = ["pair", "notifications", "contacts"];

/** After a wired setup, or once the iPhone forgot this PC: whether "Repair Bluetooth" shows, from
 * setup's progress. The button goes once Bluetooth is paired. */
function useWiredMode() {
  const [progress, setProgress] = useState<PairProgress | null>(null);
  useEffect(() => {
    let alive = true;
    void invoke<{ progress: PairProgress }>("pair_status")
      .then((s) => alive && setProgress(s.progress))
      .catch(() => {});
    const off = listen<PairProgress>("pair://progress", (ev) => setProgress(ev.payload));
    return () => {
      alive = false;
      void off.then((f) => f());
    };
  }, []);
  return { wired: !!progress?.wired, forgot: !!progress?.bt_forgot, running: !!progress?.upgrade && !!progress.running };
}

/** "Repair Bluetooth": a small setup screen as a dialog. Nothing runs until Repair: then the
 * iPhone shows how to forget this PC (its Done, or Continue here, goes on), this PC removes its
 * half of the old pairing, and only the Bluetooth steps run, the code sent over the link that is
 * up. Closes on success (after the three checks show) or on Cancel, which stops the run. */
function BluetoothPairDialog({ onClose, pcName }: { onClose: () => void; pcName: string }) {
  const [progress, setProgress] = useState<PairProgress | null>(null);
  const [err, setErr] = useState("");
  const [started, setStarted] = useState(false);
  const box = useRef<HTMLDivElement>(null);

  const start = () => {
    setErr("");
    setStarted(false);
    invoke<PairProgress>("pair_bluetooth_now")
      .then((p) => {
        setProgress(p);
        setStarted(true);
      })
      .catch((e) => setErr(String(e)));
  };

  useEffect(() => {
    const off = listen<PairProgress>("pair://progress", (ev) => setProgress(ev.payload));
    return () => void off.then((f) => f());
  }, []);

  const running = started && !!progress?.running;
  const waiting = running && !!progress?.repair_wait;
  const ok = started && !!progress?.finished && !running && !!progress.ok;
  const failed = started && !!progress?.finished && !running && !progress.ok;

  useEffect(() => {
    if (!ok) return;
    const timer = setTimeout(onClose, 900);
    return () => clearTimeout(timer);
  }, [ok, onClose]);

  const cancel = () => {
    if (running) void invoke("pair_cancel");
    onClose();
  };

  useEffect(() => {
    const before = document.activeElement as HTMLElement | null;
    box.current?.querySelector<HTMLElement>("button")?.focus();
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") cancel();
      // keep Tab inside the dialog
      if (e.key === "Tab" && box.current) {
        const f = [...box.current.querySelectorAll<HTMLElement>("button:not(:disabled)")];
        if (!f.length) return;
        const i = f.indexOf(document.activeElement as HTMLElement);
        if (e.shiftKey && i <= 0) { e.preventDefault(); f[f.length - 1].focus(); }
        else if (!e.shiftKey && i === f.length - 1) { e.preventDefault(); f[0].focus(); }
      }
    };
    window.addEventListener("keydown", onKey);
    return () => {
      window.removeEventListener("keydown", onKey);
      before?.focus?.();
    };
    // the run's state decides what Escape does
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [running]);

  const rows = started ? (progress?.steps ?? []).filter((s) => BT_ROWS.includes(s.id)) : [];
  return (
    <div className="modal-scrim">
      <div className="modal modal-bt" role="dialog" aria-modal="true" aria-labelledby="bt-title" aria-describedby="bt-body" ref={box}>
        <h2 id="bt-title" className="modal-title display">{t("main.btDialog.title")}</h2>
        {!started ? (
          <p id="bt-body" className="modal-body">
            {t("main.btDialog.intro")}
          </p>
        ) : waiting ? (
          <p id="bt-body" className="modal-body">
            {t("main.btDialog.forget", { pc: pcName })}
          </p>
        ) : (
          <p id="bt-body" className="modal-body">
            {t("main.btDialog.keepOpen")}
          </p>
        )}
        {running && !waiting && progress?.repair_note && (
          <p className="modal-body" role="status">
            {progress.repair_note}
          </p>
        )}
        <p className="sr-only" aria-live="polite">
          {liveText(rows)}
        </p>
        {rows.length > 0 && !waiting && (
          <ol className="pair-steps" aria-label={t("main.btDialog.stepsLabel")}>
            {rows.map((s) => (
              <StepRow key={s.id} step={s} onError={setErr} />
            ))}
          </ol>
        )}
        {running && !waiting && progress?.repair_hint && (
          <p className="modal-body" role="status">
            {progress.repair_hint}
          </p>
        )}
        {(err || failed) && (
          <p className="modal-err" role="alert">
            {err || t("main.btDialog.failed")}
          </p>
        )}
        <div className="modal-actions">
          <button className="modal-btn" onClick={cancel}>
            {running ? t("common.cancel") : t("common.close")}
          </button>
          {!started && !err && (
            <button className="modal-btn modal-btn-primary" onClick={start}>
              {t("main.btDialog.repair")}
            </button>
          )}
          {waiting && (
            <button className="modal-btn modal-btn-primary" onClick={() => void invoke("pair_repair_go")}>
              {t("common.continue")}
            </button>
          )}
          {(failed || (err && !running)) && (
            <button className="modal-btn modal-btn-primary" onClick={start}>
              {t("common.tryAgain")}
            </button>
          )}
        </div>
      </div>
    </div>
  );
}

export default function Main() {
  const { features, states, cards, setCards, open, name, phoneLink } = useMainState();
  const linkUp = useDataLinkSelect(linkUpOf);
  // the cable is there and its data link is being brought up (else the iPhone app does not answer)
  const wiredConnecting = useDataLinkSelect((s) => s?.connecting.some((x) => x.kind === "wired") ?? false);
  const [err, setErr] = useState("");
  // setup shows when Windows lacks the iPhone's pairings, and from "Pair a New iPhone"
  const [pairing, setPairing] = useState<{ open: boolean; asked: boolean }>({ open: false, asked: false });
  const [repair, setRepair] = useState(false);
  const [grants, setGrants] = useState<Grants | null>(null);
  const [dismissed, setDismissed] = useState<string[]>([]);
  const [driver, setDriver] = useDriverView();
  const [driverErr, setDriverErr] = useState("");
  const btPair = useWiredMode();
  const { admin, retry: retryAdmin, dismiss: dismissAdmin } = useAdmin();
  const [btDialog, setBtDialog] = useState(false);

  useEffect(() => {
    let alive = true;
    void invoke<Grants>("pair_grants")
      .then((g) => alive && setGrants(g))
      .catch(() => {});
    const off = listen<Grants>("pair://grants", (ev) => setGrants(ev.payload));
    return () => {
      alive = false;
      void off.then((f) => f());
    };
  }, []);

  useEffect(() => {
    let alive = true;
    invoke<{ needed: boolean }>("pair_status")
      .then((s) => alive && setPairing({ open: s.needed, asked: !s.needed }))
      .catch(() => alive && setPairing({ open: false, asked: true }));
    // a bond that went missing makes setup incomplete again: show setup instead of features
    // pairing on their own
    const off = listen<{ needed: boolean }>("pair://needed", (ev) => {
      if (alive && ev.payload.needed) setPairing({ open: true, asked: false });
    });
    return () => {
      alive = false;
      void off.then((f) => f());
    };
  }, []);

  const views = useMemo<CardView[]>(() => {
    if (!features.length) return [];
    const byFeature = new Map(features.map((f) => [f.feature, f]));
    // every card always shows, available or not. The Phone card is unavailable while contacts
    // sync is known to be off on the iPhone
    return CARDS.map((def) => {
      const fs = def.features.map((id) => byFeature.get(id)).filter((f): f is Feature => !!f);
      const contactsOff = def.id === "phone" && grants?.contacts === false;
      // a feature whose setup still needs admin is unavailable until Retry admin sets it up
      const usable = contactsOff ? [] : fs.filter((f) => f.available && !f.unavailable && (f.link?.ready ?? false) && !admin?.blocked.includes(f.feature));
      const first = fs[0];
      const held = usable.length ? "" : contactsOff ? t("main.grants.contacts") : first ? adminHeld(admin?.blocked, first.feature) || heldText(first.link, first.unavailable, def.needs) || t("main.held.notInBuild") : t("common.loading");
      // cut down only when no usable gate gives the whole card
      const limited = usable.length && usable.every((f) => f.link?.limited) ? (usable[0].link?.limited ?? "") : "";
      const running = def.rows.some((r) => LIVE.includes(states[r]));
      const on = def.window ? open.includes(def.window) : !!(def.card && cards?.[def.card]);
      return { def, available: usable.length > 0, held, limited, on, busy: !!def.card && on && !running };
    });
  }, [features, states, cards, open, admin, grants]);

  const activate = useCallback(async (v: CardView) => {
    setErr("");
    try {
      // opens it, or brings the open one to the front
      if (v.def.window) await invoke("window_open", { label: v.def.window });
      else if (v.def.card) {
        const next = await invoke<Cards>("cards_set", { card: v.def.card, on: !v.on });
        setCards(next);
      }
    } catch (e) {
      setErr(String(e));
    }
  }, [setCards]);

  const available = views.filter((v) => v.available);
  const unavailable = views.filter((v) => !v.available);
  const phoneBt = features.some((f) => f.link?.phone_bt);
  const phoneWired = features.some((f) => f.link?.phone_wired);
  const btRadio = features.some((f) => f.link?.bt_radio);
  // setup complete (asked and not showing), the radio on, and no Bluetooth session works: shown at once
  const btDown = features.length > 0 && pairing.asked && !pairing.open && btRadio && !phoneBt;
  // the data link is what the cards run on: only it is "Connected"
  const connected = linkUp || phoneBt || phoneWired;

  // setup ignores the main window's own updates: its props only change with `asked`
  const closePairing = useCallback(() => setPairing({ open: false, asked: true }), []);

  const phone = name ?? t("main.phoneFallback");
  // with no phone known, setup opens directly; otherwise it asks before removing the current one
  const pairNew = () => (name ? setRepair(true) : setPairing({ open: true, asked: true }));

  return (
    <div className="main-window">
      <TitleBar className="main-titlebar">
        <span className="brand" data-tauri-drag-region>
          <img className="brand-mark" src={logo} alt="" width={20} height={20} data-tauri-drag-region />
          <span className="brand-name display" data-tauri-drag-region>{t("main.brand")}</span>
        </span>
      </TitleBar>
      <div className="main-row">
      <main className={`main-body${pairing.open ? " main-body-setup" : ""}`}>
        {pairing.open ? (
          <Pairing onDone={closePairing} onClose={pairing.asked ? closePairing : undefined} />
        ) : (
        <>
        {phoneLink && (
          <div className="warn" role="alert">
            <span>{t("main.phoneLink.text")}</span>
            <button className="warn-btn" onClick={() => void invoke("phonelink_open_settings")}>
              {t("main.phoneLink.turnOff")}
            </button>
          </div>
        )}
        {btPair.forgot && !btPair.running && (
          <div className="warn" role="alert">
            <span>{t("main.btForgot")}</span>
            <button className="warn-btn" disabled={btDialog} onClick={() => setBtDialog(true)}>
              {t("statusbar.repairBluetooth")}
            </button>
          </div>
        )}
        {grants &&
          GRANT_NOTES.filter((n) => grants[n.key] === false && !dismissed.includes(n.key)).map((n) => (
            <div className="warn" role="status" key={n.key}>
              <span>
                {t("main.grants.where", { text: n.text, pc: grants.pc_name, toggle: n.toggle })}
              </span>
              <button className="warn-btn warn-btn-quiet" onClick={() => setDismissed((d) => [...d, n.key])}>
                {t("common.dismiss")}
              </button>
            </div>
          ))}
        {views.length > 0 && !connected && available.length === 0 && (
          <p className="main-hint">{t("main.notReachable")}</p>
        )}
        {available.length > 0 && (
          <section className="section">
            <h2 className="section-title">{t("main.sections.available")}</h2>
            <div className="grid">
              {available.map((v) => (
                <Card key={v.def.id} view={v} onActivate={activate} />
              ))}
            </div>
          </section>
        )}
        {unavailable.length > 0 && (
          <section className="section">
            <h2 className="section-title">{t("main.sections.unavailable")}</h2>
            <div className="grid grid-held">
              {unavailable.map((v) => (
                <Card key={v.def.id} view={v} />
              ))}
            </div>
          </section>
        )}
        {err && <p className="main-err" role="alert">{err}</p>}
        </>
        )}
      </main>
      {/* never during setup: setup only pairs and gathers permissions */}
      {!pairing.open && <ProbePanel />}
      </div>
      <footer className="statusbar">
        <div className="who">
          {linkUp ? (
            <>
              <span className="who-label">{t("statusbar.connectedTo")}</span>
              <span className="who-name">{phone}</span>
            </>
          ) : phoneWired ? (
            <Tooltip text={t("statusbar.wiredTip")} side="top" className="who-tip">
              {wiredConnecting ? (
                <span className="who-state" tabIndex={0}>
                  <span className="who-label">{t("statusbar.connectingTo")}</span>
                  <span className="who-name">{phone}</span>
                </span>
              ) : (
                <span className="who-state" tabIndex={0}>
                  <span className="who-name">{phone}</span>
                  <span className="who-label">{t("statusbar.appNotOpen")}</span>
                </span>
              )}
            </Tooltip>
          ) : phoneBt ? (
            <Tooltip text={t("statusbar.btOnlyTip")} side="top" className="who-tip">
              <span className="who-state" tabIndex={0}>
                <span className="who-name">{phone}</span>
                <span className="who-label">{t("statusbar.btOnly")}</span>
              </span>
            </Tooltip>
          ) : (
            <span className="who-name who-none">{t("statusbar.notConnected")}</span>
          )}
          {!pairing.open && (
            <button className="pair-new" onClick={pairNew}>
              {t("statusbar.pairNew")}
            </button>
          )}
          {!pairing.open && (btPair.wired || btPair.forgot || btDown || btPair.running) && (
            <button className="pair-new" disabled={btPair.running || btDialog} onClick={() => setBtDialog(true)}>
              {t("statusbar.repairBluetooth")}
            </button>
          )}
          {needsAdmin(admin) && (
            <Tooltip text={t("statusbar.retryAdminTip", { tip: ADMIN_TEXT.retryAdminTip, items: adminItems(admin!.missing).map((i) => i.label).join(", ") })} side="top">
              <button className="pair-new" disabled={admin!.busy} onClick={retryAdmin}>
                {admin!.busy ? ADMIN_TEXT.retrying : ADMIN_TEXT.retryAdmin}
              </button>
            </Tooltip>
          )}
          {driver?.own_driver && (
            <Tooltip text={driverErr || t("statusbar.ownDriverTip")} side="top">
              <button
                className="driver-link"
                onClick={() => {
                  setDriverErr("");
                  invoke<DriverView>("usb_driver_use_apple")
                    .then(setDriver)
                    .catch((e) => setDriverErr(String(e)));
                }}
              >
                {t("statusbar.useAppleDriver")}
              </button>
            </Tooltip>
          )}
          <StartAtSignIn />
          <UpdateButton />
        </div>
        <LinkStatus phoneBt={phoneBt} phoneWired={phoneWired} />
      </footer>
      {driver?.ask && !driver.own_driver && <AppleServiceModal view={driver} onView={setDriver} />}
      {admin?.ask && needsAdmin(admin) && <AdminModal state={admin} onRetry={retryAdmin} onDismiss={dismissAdmin} />}
      {btDialog && (
        <BluetoothPairDialog pcName={grants?.pc_name || t("main.pcFallback")} onClose={() => setBtDialog(false)} />
      )}
      {repair && (
        <RepairDialog
          phone={phone}
          pcName={grants?.pc_name || t("main.pcFallback")}
          onCancel={() => setRepair(false)}
          onConfirm={async () => {
            // on success the backend emits pair://needed, which opens setup
            await invoke<null>("pair_remove_iphone");
            setRepair(false);
          }}
        />
      )}
    </div>
  );
}

// a card renders again only when what it shows changed, not on every change of the window's state
const sameView = (a: CardView, b: CardView) =>
  a.def === b.def && a.available === b.available && a.held === b.held && a.limited === b.limited && a.on === b.on && a.busy === b.busy;

const Card = memo(
  function Card({ view, onActivate }: { view: CardView; onActivate?: (v: CardView) => void }) {
  const { def, available, held, limited, on, busy } = view;
  const Icon = def.icon;
  // window cards stay gray whatever their state: the window is the state
  const lit = on && !def.window;
  const cls = ["card", available ? (lit ? "card-on" : "card-off") : "card-held", def.window ? "card-window" : "", busy ? "card-busy" : ""].join(" ");
  const action = !available ? held : def.window ? (on ? t("main.card.bringToFront", { name: def.title.toLowerCase() }) : t("main.card.open", { name: def.title.toLowerCase() })) : on ? t("common.on") : t("common.off");
  const tip = available && limited ? t("main.card.tipLimited", { action, limited }) : action;
  // the second line says the state, or why the card cannot run
  const state =
    !available ? held
    : busy ? t("main.card.starting")
    : def.window && on ? t("main.card.windowOpen")
    : limited && def.limitedState ? def.limitedState
    : def.window ? t("main.card.opensWindow")
    : on ? t("common.on") : t("common.off");
  return (
    <div className={cls}>
      <Tooltip text={tip} className="card-tip">
        <button
          className="card-main"
          // still focusable, so the printed reason is reachable from the keyboard
          aria-disabled={!available || undefined}
          onClick={available && onActivate ? () => void onActivate(view) : undefined}
          aria-pressed={available && !def.window ? on : undefined}
        >
          <Icon className="card-icon" />
          <span className="card-text">
            <span className="card-title">{def.title}</span>
            <span className="card-state">{state}</span>
          </span>
        </button>
      </Tooltip>
      {available && def.window && (
        <span className="card-badge" aria-hidden>
          <IconWindow width={18} height={18} />
        </span>
      )}
      {available && def.settings && (
        <Tooltip text={t("main.card.settings", { name: def.title })} className="card-gear-tip">
          <button
            className="card-gear"
            aria-label={t("main.card.settings", { name: def.title })}
            onClick={() => void invoke("window_open", { label: def.settings })}
          >
            <IconGear width={18} height={18} />
          </button>
        </Tooltip>
      )}
    </div>
  );
},
  (a, b) => a.onActivate === b.onActivate && sameView(a.view, b.view),
);
