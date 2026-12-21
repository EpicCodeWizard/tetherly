import { useCallback, useEffect, useRef, useState, type RefObject } from "react";
import { invoke } from "@tauri-apps/api/core";

import TitleBar from "../ui/TitleBar";
import { t } from "../i18n";
import { ActionRow, Confirm, Field, Group, Row, Select, Switch, type Ask } from "./av/controls";
import { findMicrophone, stopStream } from "./av/media";
import { PhoneAllSettings, PhoneRows } from "./av/PhoneSettings";
import { MicPicker } from "./av/PhonePickers";
import { heldText, useDevMode, usePcSettings, usePhoneSettings, useRow } from "./av/state";
import logo from "../assets/logo.svg";
import "./av/av.css";

// avsettings.rs MicSettings
interface PcMic {
  mics: string;
  on_demand: boolean;
  linger_s: number;
  hw_backend: string;
  jitter_ms: number;
  jitter_fixed: boolean;
  hw_catchup_ms: number;
  ds_catchup_ms: number;
  ds_min_ms: number;
  opus_bitrate: number;
  opus_frame_ms: number;
  hw_exclusive: boolean;
  verbose: boolean;
}

type Phase = "off" | "looking" | "missing" | "waiting" | "live" | "error";

function cssColor(name: string, fallback: string) {
  return getComputedStyle(document.documentElement).getPropertyValue(name).trim() || fallback;
}

/** Reads the microphone while `want` and draws it; nothing is played back. */
function useWaveform(want: boolean, nudge: number, canvas: RefObject<HTMLCanvasElement | null>, meter: RefObject<HTMLDivElement | null>) {
  const [phase, setPhase] = useState<Phase>("off");
  const [detail, setDetail] = useState("");
  // WebView2 may hold an audio context until the page is clicked
  const [needClick, setNeedClick] = useState(false);

  useEffect(() => {
    if (!want) {
      setPhase("off");
      return;
    }
    let stream: MediaStream | null = null;
    let ctx: AudioContext | null = null;
    let raf = 0;
    let gone = false;
    let onVis: (() => void) | null = null;
    const wake = () => void ctx?.resume().then(() => !gone && setNeedClick(false));
    (async () => {
      setPhase("looking");
      const mic = await findMicrophone();
      if (gone) return;
      if (!mic) {
        setPhase("missing");
        return;
      }
      stream = await navigator.mediaDevices.getUserMedia({
        audio: { deviceId: { exact: mic.deviceId }, echoCancellation: false, noiseSuppression: false, autoGainControl: false },
        video: false,
      });
      if (gone) {
        stopStream(stream);
        return;
      }
      stream.getAudioTracks()[0].onended = () => !gone && setPhase("missing");
      ctx = new AudioContext();
      await ctx.resume().catch(() => {});
      if (ctx.state !== "running") {
        setNeedClick(true);
        window.addEventListener("pointerdown", wake, { once: true });
      }
      const an = ctx.createAnalyser();
      an.fftSize = 2048;
      ctx.createMediaStreamSource(stream).connect(an);
      setPhase("waiting");
      setDetail(t("mic.previewDetail", { label: mic.label, rate: Math.round(ctx.sampleRate / 100) / 10 }));
      const buf = new Float32Array(an.fftSize);
      const wave = cssColor("--green", "#34c759");
      const mid = cssColor("--line", "rgba(0,0,0,0.08)");
      let heard = false;
      let last = -Infinity;
      let lastSilent = false;
      let lastW = 0;
      let lastH = 0;
      const draw = (now: number) => {
        raf = requestAnimationFrame(draw);
        // cap at ~60 fps on high refresh displays
        if (now - last < 16) return;
        last = now;
        an.getFloatTimeDomainData(buf);
        let peak = 0;
        let sum = 0;
        for (const v of buf) {
          const a = Math.abs(v);
          if (a > peak) peak = a;
          sum += v * v;
        }
        // an idle stream is exact zeros; any sample means the phone is sending
        if (!heard && peak > 0) {
          heard = true;
          setPhase("live");
        }
        const c = canvas.current;
        const g = c?.getContext("2d");
        const silent = peak === 0;
        if (c && g) {
          const dpr = window.devicePixelRatio || 1;
          const w = Math.round(c.clientWidth * dpr);
          const h = Math.round(c.clientHeight * dpr);
          if (c.width !== w || c.height !== h) {
            c.width = w;
            c.height = h;
          }
          // two silent buffers in a row draw the same flat line
          if (!(silent && lastSilent && w === lastW && h === lastH)) {
            lastW = w;
            lastH = h;
            g.clearRect(0, 0, w, h);
            g.strokeStyle = mid;
            g.lineWidth = dpr;
            g.beginPath();
            g.moveTo(0, h / 2);
            g.lineTo(w, h / 2);
            g.stroke();
            g.strokeStyle = wave;
            g.lineWidth = 1.6 * dpr;
            g.lineJoin = "round";
            g.beginPath();
            // one min/max pair per device pixel column instead of every sample
            const n = buf.length;
            const cols = Math.max(1, Math.min(w, n));
            const scale = (h / 2) * 0.92;
            for (let x = 0; x < cols; x++) {
              const lo = Math.floor((x * n) / cols);
              const hi = Math.max(lo + 1, Math.floor(((x + 1) * n) / cols));
              let min = buf[lo];
              let max = buf[lo];
              for (let i = lo + 1; i < hi; i++) {
                const v = buf[i];
                if (v < min) min = v;
                else if (v > max) max = v;
              }
              const px = cols > 1 ? (x / (cols - 1)) * w : 0;
              if (x === 0) g.moveTo(px, h / 2 - max * scale);
              else g.lineTo(px, h / 2 - max * scale);
              if (min !== max) g.lineTo(px, h / 2 - min * scale);
            }
            g.stroke();
          }
        }
        const m = meter.current;
        if (m && !(silent && lastSilent)) {
          const rms = Math.sqrt(sum / buf.length);
          // -60 dBFS to 0 across the bar
          const db = rms > 0 ? 20 * Math.log10(rms) : -100;
          m.style.transform = `scaleX(${Math.max(0, Math.min(1, (db + 60) / 60))})`;
          m.dataset.clip = peak >= 0.99 ? "1" : "0";
        }
        lastSilent = silent;
      };
      if (gone) return;
      // nothing to draw while the window is hidden
      onVis = () => {
        cancelAnimationFrame(raf);
        raf = 0;
        if (!document.hidden) {
          lastSilent = false;
          raf = requestAnimationFrame(draw);
        }
      };
      document.addEventListener("visibilitychange", onVis);
      onVis();
    })().catch((e) => {
      if (gone) return;
      setPhase("error");
      setDetail(e instanceof Error ? e.message : String(e));
    });
    return () => {
      gone = true;
      window.removeEventListener("pointerdown", wake);
      setNeedClick(false);
      if (onVis) document.removeEventListener("visibilitychange", onVis);
      cancelAnimationFrame(raf);
      void ctx?.close().catch(() => {});
      // the phone may stop once nothing records
      stopStream(stream);
      if (meter.current) meter.current.style.transform = "scaleX(0)";
    };
  }, [want, nudge, canvas, meter]);

  return { phase, detail, needClick };
}

const MICS = [
  { value: "both", label: t("mic.mics.both") },
  { value: "hw", label: t("mic.mics.hw") },
  { value: "sw", label: t("mic.mics.sw") },
];

export default function MicSettings() {
  useEffect(() => void invoke("ui_ready"), []);
  const row = useRow("microphone");
  const pc = usePcSettings<PcMic>("microphone");
  const [dev, setDev] = useDevMode("microphone");
  const [ask, setAsk] = useState<Ask | null>(null);
  const askFn = useCallback((title: string, message: string, go: () => void) => setAsk({ title, message, go }), []);
  const phone = usePhoneSettings("microphone", dev, askFn);
  const [visible, setVisible] = useState(!document.hidden);
  const [nudge, setNudge] = useState(0);
  const canvas = useRef<HTMLCanvasElement>(null);
  const meter = useRef<HTMLDivElement>(null);

  useEffect(() => {
    const f = () => setVisible(!document.hidden);
    document.addEventListener("visibilitychange", f);
    const d = () => setNudge((n) => n + 1);
    navigator.mediaDevices.addEventListener("devicechange", d);
    return () => {
      document.removeEventListener("visibilitychange", f);
      navigator.mediaDevices.removeEventListener("devicechange", d);
    };
  }, []);
  useEffect(() => {
    if (row.running) {
      setNudge((n) => n + 1);
      pc.doneRestarting();
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [row.running]);

  const wave = useWaveform(row.running && visible, nudge, canvas, meter);

  const [slow, setSlow] = useState(false);
  useEffect(() => {
    setSlow(false);
    if (wave.phase !== "waiting") return;
    const timer = setTimeout(() => setSlow(true), 6000);
    return () => clearTimeout(timer);
  }, [wave.phase, nudge]);

  // the hardware microphone's real state while the preview finds no microphone
  const reloadPc = pc.reload;
  useEffect(() => {
    if (wave.phase !== "missing") return;
    reloadPc();
    const timer = setInterval(reloadPc, 2000);
    return () => clearInterval(timer);
  }, [wave.phase, reloadPc]);

  const s = pc.settings;
  const set = pc.set;
  const hw = pc.hw;
  // attached for this long without Windows listing an endpoint: it is not coming
  const listStuck = hw?.state === "attached" && hw.since_s > 30;
  const hwFailed = wave.phase === "missing" && s?.mics !== "sw" && (hw?.state === "failed" || listStuck);
  const [retrying, setRetrying] = useState(false);
  const retryHw = () => {
    setRetrying(true);
    invoke("av_hw_retry", { feature: "microphone" })
      .catch((e) => console.error(e))
      .finally(() => {
        setRetrying(false);
        reloadPc();
        setNudge((n) => n + 1);
      });
  };
  const held = heldText(row.gate);
  let status: { tone: "ok" | "wait" | "off" | "bad"; text: string; detail?: string };
  if (row.card === false && !row.live) status = { tone: "off", text: t("mic.status.off") };
  else if (pc.restarting && !row.running) status = { tone: "wait", text: t("mic.status.restarting") };
  else if (!row.running) status = held ? { tone: "wait", text: held } : { tone: "wait", text: t("mic.status.starting") };
  else if (wave.phase === "live") status = { tone: "ok", text: t("settings.liveFromIphone"), detail: wave.detail };
  else if (wave.phase === "waiting")
    status = {
      tone: "wait",
      text: t("settings.waitingForIphone"),
      detail: slow ? t("mic.status.waitingSlow") : wave.detail,
    };
  else if (wave.phase === "missing")
    status =
      s?.mics === "sw"
        ? {
            tone: "wait",
            text: t("mic.status.noPreview"),
            detail: t("mic.status.noPreviewSw"),
          }
        : hw?.unsupported
          ? {
              tone: "off",
              text: t("mic.status.unsupported"),
              detail: t("mic.status.unsupportedDetail"),
            }
          : hw && !hw.installed
            ? {
                tone: "wait",
                text: t("mic.status.notInstalled"),
                detail:
                  t("mic.status.notInstalledDetail"),
              }
            : retrying
              ? { tone: "wait", text: t("mic.status.restarting") }
              : hw?.state === "failed"
                ? { tone: "bad", text: t("mic.status.failed"), detail: hw.error }
                : listStuck
                  ? {
                      tone: "bad",
                      text: t("mic.status.notListed"),
                      detail: t("mic.status.notListedDetail"),
                    }
                  : hw?.state === "attaching"
                    ? {
                        tone: "wait",
                        text: t("mic.status.adding"),
                        detail: t("mic.status.attachingDetail"),
                      }
                    : hw?.state === "attached"
                      ? {
                          tone: "wait",
                          text: t("mic.status.adding"),
                          detail: t("mic.status.attachedDetail"),
                        }
                      : {
                          tone: "wait",
                          text: t("settings.waitingForIphone"),
                          detail: t("mic.status.waitingDetail"),
                        };
  else if (wave.phase === "error") status = { tone: "bad", text: t("mic.status.error"), detail: wave.detail };
  else if (!visible) status = { tone: "off", text: t("settings.previewPaused") };
  else status = { tone: "wait", text: t("mic.status.opening") };

  return (
    <div className="av-window">
      <TitleBar className="av-titlebar">
        <img className="av-mark" src={logo} alt="" width={18} height={18} data-tauri-drag-region />
        <span className="av-title" data-tauri-drag-region>{t("mic.title")}</span>
      </TitleBar>
      <div className="av-body av-split">
        <div className="av-preview-pane">
          <div className={`av-wave${wave.phase === "live" ? " live" : ""}`}>
            <canvas ref={canvas} />
            {!wave.needClick && (wave.phase === "missing" || wave.phase === "error") && <div className="av-stage-msg">{status.text}</div>}
            {wave.needClick && (
              <button type="button" className="av-stage-msg av-stage-btn" onClick={() => window.dispatchEvent(new PointerEvent("pointerdown"))}>
                {t("mic.clickToStart")}
              </button>
            )}
          </div>
          <div className="av-meter" aria-hidden>
            <div ref={meter} className="av-meter-fill" />
          </div>
          <div className={`av-status tone-${status.tone}`} role="status">
            <span className="av-status-dot" />
            <div>
              <div>{status.text}</div>
              {status.detail && <div className="av-status-detail">{status.detail}</div>}
            </div>
            {row.card === false && !row.live && (
              <button type="button" className="av-btn av-btn-primary" onClick={row.turnOn}>
                {t("settings.turnOn")}
              </button>
            )}
            {(wave.phase === "missing" || wave.phase === "error") && (
              <button
                type="button"
                className="av-btn"
                disabled={retrying}
                onClick={hwFailed ? retryHw : () => setNudge((n) => n + 1)}
              >
                {t("common.tryAgain")}
              </button>
            )}
          </div>
        </div>

        <div className="av-settings">
          {pc.error && <p className="av-error">{pc.error}</p>}

          {phone.error && (
            <Group title={t("settings.iphone")}>
              <Row label={phone.error}>
                <button type="button" className="av-btn" onClick={phone.refresh} disabled={phone.busy}>
                  {t("common.tryAgain")}
                </button>
              </Row>
            </Group>
          )}
          {!phone.data && !phone.error && <p className="av-empty">{t("mic.reading")}</p>}
          <MicPicker phone={phone} dev={dev} />
          {/* Audio and App are developer settings */}
          <PhoneRows phone={phone} sections={dev ? ["Audio", "Microphone", "App"] : ["Microphone"]} exclude={["sampleRate", "gain"]} />

          <Group footer={t("mic.devFooter")}>
            <Row label={t("settings.developerMode")}>
              <Switch on={dev} onChange={setDev} label={t("settings.developerMode")} />
            </Row>
          </Group>

          {dev && s && (
            <Group title={t("settings.onThisPc")} footer={t("mic.pcFooter")}>
              <Row label={t("mic.microphones")} detail={t("mic.microphonesDetail")}>
                <Select value={s.mics} choices={MICS} onChange={(v) => set("mics", v)} label={t("mic.microphones")} />
              </Row>
              <Row label={t("settings.onlyWhileInUse")} detail={t("mic.onDemandDetail")}>
                <Switch on={s.on_demand} onChange={(v) => set("on_demand", v)} label={t("settings.onlyWhileInUse")} />
              </Row>
            </Group>
          )}

          {dev && s && (
            <Group title={t("settings.onThisPcDeveloper")} footer={t("mic.devPcFooter")}>
              <Row label={t("settings.keepStreaming")} detail={t("settings.keepStreamingDetail")}>
                <Field label={t("settings.keepStreaming")} numeric value={String(s.linger_s)} min={0} max={600} unit={t("settings.unit.seconds")} onCommit={(v) => set("linger_s", Number(v))} />
              </Row>
              <Row label={t("mic.hwBackend")} detail={t("mic.hwBackendDetail")}>
                <Select label={t("mic.hwBackend")}
                  value={s.hw_backend}
                  choices={[
                    { value: "auto", label: t("mic.backends.auto") },
                    { value: "usb", label: t("mic.backends.usb") },
                    { value: "cable", label: t("mic.backends.cable") },
                  ]}
                  onChange={(v) => set("hw_backend", v)}
                />
              </Row>
              <Row label={t("mic.exclusive")} detail={t("mic.exclusiveDetail")}>
                <Switch label={t("mic.exclusive")} on={s.hw_exclusive} onChange={(v) => set("hw_exclusive", v)} />
              </Row>
              <Row label={t("mic.jitter")}>
                <Field label={t("mic.jitter")} numeric value={String(s.jitter_ms)} min={0} max={200} unit={t("settings.unit.ms")} onCommit={(v) => set("jitter_ms", Number(v))} />
              </Row>
              <Row label={t("mic.jitterFixed")} detail={t("mic.jitterFixedDetail")}>
                <Switch label={t("mic.jitterFixed")} on={s.jitter_fixed} onChange={(v) => set("jitter_fixed", v)} />
              </Row>
              <Row label={t("mic.hwCatchup")}>
                <Field label={t("mic.hwCatchup")} numeric value={String(s.hw_catchup_ms)} min={5} max={1000} unit={t("settings.unit.ms")} onCommit={(v) => set("hw_catchup_ms", Number(v))} />
              </Row>
              <Row label={t("mic.swCatchup")}>
                <Field label={t("mic.swCatchup")} numeric value={String(s.ds_catchup_ms)} min={5} max={1000} unit={t("settings.unit.ms")} onCommit={(v) => set("ds_catchup_ms", Number(v))} />
              </Row>
              <Row label={t("mic.swMin")}>
                <Field label={t("mic.swMin")} numeric value={String(s.ds_min_ms)} min={0} max={100} unit={t("settings.unit.ms")} onCommit={(v) => set("ds_min_ms", Number(v))} />
              </Row>
              <Row label={t("mic.btBitrate")} detail={t("mic.btBitrateDetail")}>
                <Field label={t("mic.btBitrate")} numeric value={String(s.opus_bitrate / 1000)} min={6} max={128} unit={t("settings.unit.kbits")} onCommit={(v) => set("opus_bitrate", Math.round(Number(v) * 1000))} />
              </Row>
              <Row label={t("mic.btFrame")}>
                <Select label={t("mic.btFrame")}
                  value={String(s.opus_frame_ms)}
                  choices={[
                    { value: "2.5", label: t("mic.frame25") },
                    { value: "5", label: t("mic.frame5") },
                  ]}
                  onChange={(v) => set("opus_frame_ms", Number(v))}
                />
              </Row>
              <Row label={t("settings.verboseLog")}>
                <Switch label={t("settings.verboseLog")} on={s.verbose} onChange={(v) => set("verbose", v)} />
              </Row>
            </Group>
          )}

          {dev && phone.data?.settings && (
            <>
              <h2 className="av-heading">{t("mic.allSettings")}</h2>
              <PhoneAllSettings phone={phone} feature="microphone" />
            </>
          )}

          {phone.data && (
            <Group>
              <ActionRow
                label={t("mic.reset.label")}
                destructive
                disabled={phone.busy}
                onClick={() =>
                  setAsk({
                    title: t("mic.reset.title"),
                    message: t("mic.reset.message"),
                    go: phone.reset,
                    action: t("settings.reset"),
                  })
                }
              />
            </Group>
          )}
        </div>
      </div>
      <Confirm ask={ask} onClose={() => setAsk(null)} />
    </div>
  );
}
