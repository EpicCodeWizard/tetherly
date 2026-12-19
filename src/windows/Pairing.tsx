import { lazy, Suspense, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { onDataLinkEvent } from "../lib/datalink";

import { t } from "../i18n";
import "./pairing.css";

// src-tauri/src/pairflow.rs
export type StepState = "waiting" | "running" | "done" | "needs" | "skipped";
export interface PairStep {
  id: string;
  title: string;
  /** a silent step (no prompt of its own), shown small */
  sub: boolean;
  /** a button the row shows: "grant_off" when a grant was refused */
  action: string | null;
  state: StepState;
  detail: string | null;
}
export interface PairProgress {
  running: boolean;
  finished: boolean;
  ok: boolean;
  steps: PairStep[];
  /** the iPhone must forget this PC's old Bluetooth pairing first */
  notice?: string | null;
  /** wired mode: setup over the cable, no Bluetooth pairing */
  wired?: boolean;
  /** the cable to the iPhone is up */
  cable?: boolean;
  /** "Repair Bluetooth": only the Bluetooth steps */
  upgrade?: boolean;
  /** this PC can't do the Bluetooth setup: wired mode, no other way offered */
  wired_only?: boolean;
  /** the iPhone forgot this PC in its Bluetooth settings: Pair Bluetooth again */
  bt_forgot?: boolean;
  /** Repair Bluetooth waits for the user to forget this PC on the iPhone */
  repair_wait?: boolean;
  /** Repair Bluetooth's pairing has not started about 20 s after the code went out */
  repair_hint?: string | null;
  /** Repair Bluetooth skipped the forget step: the iPhone holds no pairing */
  repair_note?: string | null;
}

const STATE_TEXT = {
  waiting: "setup.stepState.waiting",
  running: "setup.stepState.running",
  done: "setup.stepState.done",
  needs: "setup.stepState.needs",
  skipped: "setup.stepState.skipped",
} as const satisfies Record<StepState, string>;

// a step that waits on this PC (the UAC prompt, Bluetooth off) says so instead
function stateText(s: PairStep): string {
  if (s.state === "needs" && s.detail?.includes("this PC")) return t("setup.stepState.needsYou");
  return t(STATE_TEXT[s.state]);
}

// the iPhone app comes from TestFlight; the screen that installs it from this PC is only in
// builds with VITE_SIDELOAD=1 (and the sideload Cargo feature), so release bundles leave it out
const INSTALL_STEP = import.meta.env.VITE_SIDELOAD === "1";
const InstallApp = INSTALL_STEP ? lazy(() => import("./InstallApp")) : null;

/** Setup: the iPhone app first (installed over the cable, or "Already installed"), then the
 * QR code. The install step shows until setup.json says the app is there. */
export default function Pairing({ onDone, onClose }: { onDone: () => void; onClose?: () => void }) {
  if (!INSTALL_STEP) return <PairingRun onDone={onDone} onClose={onClose} />;
  return <PairingWithInstall onDone={onDone} onClose={onClose} />;
}

function PairingWithInstall({ onDone, onClose }: { onDone: () => void; onClose?: () => void }) {
  const [appStep, setAppStep] = useState<boolean | null>(null);
  useEffect(() => {
    let alive = true;
    void invoke<{ needed: boolean }>("pair_app_status")
      .then((st) => alive && setAppStep(st.needed))
      .catch(() => alive && setAppStep(false));
    return () => {
      alive = false;
    };
  }, []);
  if (appStep === null) return null;
  if (appStep && InstallApp)
    return (
      <Suspense fallback={null}>
        <InstallApp onContinue={() => setAppStep(false)} onClose={onClose} />
      </Suspense>
    );
  return <PairingRun onDone={onDone} onClose={onClose} />;
}

/** The setup screen: the QR code, then one automatic run with a live checklist. */
function PairingRun({ onDone, onClose }: { onDone: () => void; onClose?: () => void }) {
  const [qr, setQr] = useState<{ svg: string; url: string } | null>(null);
  const [progress, setProgress] = useState<PairProgress | null>(null);
  const [err, setErr] = useState("");
  const endedShort = useRef(false);
  endedShort.current = !!progress?.finished && !progress.running && !progress.ok;

  useEffect(() => {
    let alive = true;
    // only the latest fetch of the code shows (a new code may land while the first is in flight)
    let qrSeq = 0;
    const fetchQr = async () => {
      const n = ++qrSeq;
      const q = await invoke<{ svg: string; url: string }>("pair_qr");
      if (alive && n === qrSeq) setQr(q);
    };
    const offs = [
      listen<PairProgress>("pair://progress", (ev) => setProgress(ev.payload)),
      // a new setup code ("Pair new iPhone"): the code shown is always the one the PC checks
      listen("pair://qr", () => void fetchQr().catch((e) => alive && setErr(String(e)))),
    ];
    // a run that ended short starts again when the cable or Bluetooth comes up
    const offLink = onDataLinkEvent((e) => {
      if (e.kind === "up" && endedShort.current) void invoke<PairProgress>("pair_start").then((p) => alive && setProgress(p));
    });
    Promise.all(offs)
      .then(() => Promise.all([fetchQr(), invoke<PairProgress>("pair_start")] as const))
      .then(([, p]) => {
        if (alive) setProgress(p);
      })
      .catch((e) => alive && setErr(String(e)));
    return () => {
      alive = false;
      offLink();
      for (const o of offs) void o.then((off) => off());
    };
  }, []);

  useEffect(() => {
    if (!progress?.finished || !progress.ok) return;
    const timer = setTimeout(onDone, 900);
    return () => clearTimeout(timer);
  }, [progress, onDone]);

  const steps = progress?.steps ?? [];
  const wired = !!progress?.wired;
  const wiredOnly = !!progress?.wired_only;
  const setWired = (on: boolean) => {
    setErr("");
    void invoke<PairProgress>("pair_wired", { on })
      .then((p) => setProgress(p))
      .catch((e) => setErr(String(e)));
  };
  const ended = !!progress?.finished && !progress.running && !progress.ok;

  return (
    <div className="pair">
      <header className="pair-head">
        <h1 className="display">{t("setup.title")}</h1>
        <p>
          {wired
            ? t("setup.introWired")
            : t("setup.introQr")}
        </p>
        <p className="pair-getapp">
          {t("setup.getApp.text")}{" "}
          <button className="pair-link" type="button" onClick={() => void invoke("open_testflight_page").catch((e) => setErr(String(e)))}>
            {t("setup.getApp.link")}
          </button>
        </p>
        {progress?.notice && (
          <p className="pair-notice" role="alert">
            {progress.notice}
          </p>
        )}
      </header>

      <div className="pair-body">
      <div className="pair-ways">
        {wired ? (
          <section className="pair-way">
            <h2>{t("setup.wired.title")}</h2>
            <p>
              {progress?.cable ? t("setup.wired.overCable") : t("setup.wired.plugIn")}
              {wiredOnly && t("setup.wired.noBluetooth")}
            </p>
            {!wiredOnly && (
              <button className="pair-btn pair-way-btn" onClick={() => setWired(false)}>
                {t("setup.wired.useBluetooth")}
              </button>
            )}
          </section>
        ) : !progress ? null : (
        <section className="pair-way">
          <div
            className="pair-qr"
            role="img"
            aria-label={t("setup.qr.label")}
            // generated in Rust from our own URL; no user content
            dangerouslySetInnerHTML={qr ? { __html: tightQuietZone(qr.svg) } : undefined}
          />
          <div>
            <h2>{t("setup.qr.title")}</h2>
            <p>{t("setup.qr.hint")}</p>
          </div>
          <button className="pair-btn pair-way-btn" onClick={() => setWired(true)}>
            {t("setup.qr.useWired")}
          </button>
        </section>
        )}
      </div>

      <p className="sr-only" aria-live="polite">
        {liveText(steps)}
      </p>
      <ol className="pair-steps" aria-label={t("setup.stepsLabel")}>
        {steps.map((s) => (
          <StepRow key={s.id} step={s} onError={setErr} />
        ))}
      </ol>
      </div>

      <footer className="pair-foot">
        {err && <span className="pair-err" role="alert">{err}</span>}
        {ended && (
          <button className="pair-btn pair-btn-primary" onClick={() => void invoke<PairProgress>("pair_start").then(setProgress)}>
            {t("common.tryAgain")}
          </button>
        )}
        {onClose && (
          <button
            className="pair-btn"
            onClick={() => {
              void invoke("pair_cancel");
              onClose();
            }}
          >
            {progress?.running ? t("common.cancel") : t("common.close")}
          </button>
        )}
      </footer>
    </div>
  );
}

/** One checklist row: its mark, title, detail and state, or "Continue without it" for a grant
 * the iPhone keeps off (the detail says where to turn it on). Setup and the Pair Bluetooth
 * dialog both use it. */
export function StepRow({ step: s, onError }: { step: PairStep; onError: (e: string) => void }) {
  return (
    <li className={`pair-step pair-${s.state}${s.sub ? " pair-sub" : ""}`}>
      <StepMark state={s.state} />
      <div className="pair-step-text">
        <span className="pair-step-title">{s.title}</span>
        {s.detail && <span className="pair-step-detail">{s.detail}</span>}
      </div>
      {s.action === "grant_off" && s.state !== "done" ? (
        // the positive action (Settings) is on the iPhone: the detail says where
        <button className="pair-btn" onClick={() => void invoke("pair_skip", { step: s.id }).catch((e) => onError(String(e)))}>
          {t("setup.continueWithout")}
        </button>
      ) : (
        <span className="pair-step-state">{stateText(s)}</span>
      )}
    </li>
  );
}

/** What the screen reader hears: the step that waits on the user, else the one running. */
export function liveText(steps: PairStep[]): string {
  const now = steps.find((s) => s.state === "needs") ?? steps.find((s) => s.state === "running");
  return now ? t("setup.liveText", { title: now.title, state: stateText(now) }) : "";
}

// pairflow::qr_svg draws a 4-module quiet zone; 2 modules on a white card still scans
function tightQuietZone(svg: string): string {
  return svg.replace(/viewBox="0 0 (\d+) (\d+)"/, (m, w: string, h: string) =>
    +w > 8 && +h > 8 ? `viewBox="2 2 ${+w - 4} ${+h - 4}"` : m,
  );
}

export function StepMark({ state }: { state: StepState }) {
  if (state === "done")
    return (
      <svg className="pair-mark" viewBox="0 0 20 20" aria-hidden>
        <circle cx="10" cy="10" r="9" />
        <path d="M6 10.4l2.6 2.6L14 7.6" fill="none" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" />
      </svg>
    );
  if (state === "running") return <span className="pair-mark pair-spin" aria-hidden />;
  if (state === "needs")
    return (
      <svg className="pair-mark" viewBox="0 0 20 20" aria-hidden>
        <circle cx="10" cy="10" r="9" />
        <path d="M10 5.5v5.5M10 14v.5" fill="none" strokeWidth="2" strokeLinecap="round" />
      </svg>
    );
  return <span className="pair-mark pair-dot" aria-hidden />;
}
