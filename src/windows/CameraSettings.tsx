import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";

import TitleBar from "../ui/TitleBar";
import { t } from "../i18n";
import { ActionRow, Confirm, Field, Group, Row, Select, Switch, type Ask } from "./av/controls";
import { findCamera, stopStream } from "./av/media";
import { PhoneAllSettings, PhoneRows } from "./av/PhoneSettings";
import { CameraPicker, MIRROR_KEY } from "./av/PhonePickers";
import { heldText, useDevMode, usePcSettings, usePhoneSettings, useRow } from "./av/state";
import logo from "../assets/logo.svg";
import "./av/av.css";

// avsettings.rs CameraSettings
interface PcCamera {
  profile: string;
  cams: string;
  on_demand: boolean;
  linger_s: number;
  mf_gpu: boolean;
  catch_up: boolean;
  reader_spin_us: number;
  keepalive: string;
  gpu_wait: string;
  h264_parser: string;
  boundary: string;
  copy: string;
  ds_buffers: number;
  shared_slot: boolean;
  latency_events: boolean;
  verbose: boolean;
}

type Phase = "off" | "looking" | "missing" | "waiting" | "live" | "error";

function useVisible() {
  const [v, setV] = useState(!document.hidden);
  useEffect(() => {
    const f = () => setV(!document.hidden);
    document.addEventListener("visibilitychange", f);
    return () => document.removeEventListener("visibilitychange", f);
  }, []);
  return v;
}

/** Opens the virtual camera while `want`; reopens on `nudge` (a restart, a new device). */
function usePreview(want: boolean, nudge: number) {
  const video = useRef<HTMLVideoElement>(null);
  const [phase, setPhase] = useState<Phase>("off");
  const [detail, setDetail] = useState("");

  useEffect(() => {
    if (!want) {
      setPhase("off");
      return;
    }
    let stream: MediaStream | null = null;
    let gone = false;
    (async () => {
      setPhase("looking");
      const cam = await findCamera();
      if (gone) return;
      if (!cam) {
        setPhase("missing");
        return;
      }
      stream = await navigator.mediaDevices.getUserMedia({ video: { deviceId: { exact: cam.deviceId } }, audio: false });
      if (gone) {
        stopStream(stream);
        return;
      }
      const v = video.current;
      if (!v) return;
      const track = stream.getVideoTracks()[0];
      track.onended = () => !gone && setPhase("missing");
      v.srcObject = stream;
      setPhase("waiting");
      setDetail(cam.label);
      v.requestVideoFrameCallback(() => {
        if (gone) return;
        const s = track.getSettings();
        setDetail(
          s.frameRate
            ? t("camera.previewSizeFps", { width: v.videoWidth, height: v.videoHeight, fps: Math.round(s.frameRate) })
            : t("camera.previewSize", { width: v.videoWidth, height: v.videoHeight }),
        );
        setPhase("live");
      });
      void v.play().catch(() => {});
    })().catch((e) => {
      if (gone) return;
      setPhase("error");
      setDetail(e instanceof Error ? e.message : String(e));
    });
    return () => {
      gone = true;
      // the phone may stop once nothing reads the camera
      stopStream(stream);
      if (video.current) video.current.srcObject = null;
    };
  }, [want, nudge]);

  return { video, phase, detail };
}

const CAMS = [
  { value: "both", label: t("camera.cams.both") },
  { value: "hw", label: t("camera.cams.hw") },
  { value: "sw", label: t("camera.cams.sw") },
];

const PROFILES = [
  { value: "phone", label: t("camera.profiles.phone") },
  { value: "standard", label: t("camera.profiles.standard") },
  { value: "low-latency", label: t("camera.profiles.lowLatency") },
  { value: "low-latency-hevc", label: t("camera.profiles.lowLatencyHevc") },
];

export default function CameraSettings() {
  useEffect(() => void invoke("ui_ready"), []);
  const row = useRow("camera");
  const pc = usePcSettings<PcCamera>("camera");
  const [dev, setDev] = useDevMode("camera");
  const [ask, setAsk] = useState<Ask | null>(null);
  const askFn = useCallback((title: string, message: string, go: () => void) => setAsk({ title, message, go }), []);
  const phone = usePhoneSettings("camera", dev, askFn);
  const visible = useVisible();
  const [nudge, setNudge] = useState(0);

  // reopen when the camera (re)starts or a device appears
  useEffect(() => {
    if (row.running) {
      setNudge((n) => n + 1);
      pc.doneRestarting();
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [row.running]);
  useEffect(() => {
    const f = () => setNudge((n) => n + 1);
    navigator.mediaDevices.addEventListener("devicechange", f);
    return () => navigator.mediaDevices.removeEventListener("devicechange", f);
  }, []);

  const preview = usePreview(row.running && visible, nudge);

  // a hint only after a while: the phone usually answers in well under a second
  const [slow, setSlow] = useState(false);
  useEffect(() => {
    setSlow(false);
    if (preview.phase !== "waiting") return;
    const timer = setTimeout(() => setSlow(true), 6000);
    return () => clearTimeout(timer);
  }, [preview.phase, nudge]);

  // what the hardware camera's setup looks like when the preview finds no camera
  const reloadPc = pc.reload;
  useEffect(() => {
    if (preview.phase === "missing") reloadPc();
  }, [preview.phase, reloadPc]);

  const held = heldText(row.gate);
  let status: { tone: "ok" | "wait" | "off" | "bad"; text: string; detail?: string };
  if (row.card === false && !row.live) status = { tone: "off", text: t("camera.status.off") };
  else if (pc.restarting && !row.running) status = { tone: "wait", text: t("camera.status.restarting") };
  else if (!row.running) status = held ? { tone: "wait", text: held } : { tone: "wait", text: t("camera.status.starting") };
  else if (preview.phase === "live") status = { tone: "ok", text: t("settings.liveFromIphone"), detail: preview.detail };
  else if (preview.phase === "waiting")
    status = {
      tone: "wait",
      text: t("settings.waitingForIphone"),
      detail: slow ? t("camera.status.waitingSlow") : undefined,
    };
  else if (preview.phase === "missing") {
    const hw = pc.hw;
    status = {
      tone: "wait",
      text: t("camera.status.missing"),
      detail:
        pc.settings?.cams === "sw"
          ? t("camera.status.missingSw")
          : hw?.unsupported
            ? t("camera.status.missingUnsupported")
            : hw && !hw.installed
              ? t("camera.status.missingNotInstalled")
              : t("camera.status.missingListing"),
    };
  }
  else if (preview.phase === "error") status = { tone: "bad", text: t("camera.status.error"), detail: preview.detail };
  else if (!visible) status = { tone: "off", text: t("settings.previewPaused") };
  else status = { tone: "wait", text: t("camera.status.opening") };

  const s = pc.settings;
  const set = pc.set;

  return (
    <div className="av-window">
      <TitleBar className="av-titlebar">
        <img className="av-mark" src={logo} alt="" width={18} height={18} data-tauri-drag-region />
        <span className="av-title" data-tauri-drag-region>{t("camera.title")}</span>
      </TitleBar>
      <div className="av-body av-split">
        <div className="av-preview-pane">
          <div className={`av-stage${preview.phase === "live" ? " live" : ""}`}>
            <video ref={preview.video} muted playsInline autoPlay />
            {preview.phase !== "live" && <div className="av-stage-msg">{status.text}</div>}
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
            {(preview.phase === "missing" || preview.phase === "error") && (
              <button type="button" className="av-btn" onClick={() => setNudge((n) => n + 1)}>
                {t("common.tryAgain")}
              </button>
            )}
          </div>
          <p className="av-note">
            {t("camera.note")}
          </p>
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
          {!phone.data && !phone.error && <p className="av-empty">{t("camera.reading")}</p>}
          <CameraPicker phone={phone} />
          {/* Mirror sits with the lens and format; the rest of Video, and App, are developer settings */}
          <PhoneRows phone={phone} sections={dev ? ["Video", "Camera", "App"] : ["Camera"]} exclude={[MIRROR_KEY]} />

          <Group footer={t("camera.devFooter")}>
            <Row label={t("settings.developerMode")}>
              <Switch on={dev} onChange={setDev} label={t("settings.developerMode")} />
            </Row>
          </Group>

          {dev && s && (
            <Group title={t("settings.onThisPc")} footer={t("camera.pcFooter")}>
              <Row label={t("camera.cameras")} detail={t("camera.camerasDetail")}>
                <Select value={s.cams} choices={CAMS} onChange={(v) => set("cams", v)} label={t("camera.cameras")} />
              </Row>
              <Row label={t("camera.streamProfile")} detail={t("camera.streamProfileDetail")}>
                <Select value={s.profile} choices={PROFILES} onChange={(v) => set("profile", v)} label={t("camera.streamProfile")} />
              </Row>
              <Row label={t("settings.onlyWhileInUse")} detail={t("camera.onDemandDetail")}>
                <Switch on={s.on_demand} onChange={(v) => set("on_demand", v)} label={t("settings.onlyWhileInUse")} />
              </Row>
            </Group>
          )}

          {dev && s && (
            <Group title={t("settings.onThisPcDeveloper")} footer={t("camera.devPcFooter")}>
              <Row label={t("settings.keepStreaming")} detail={t("settings.keepStreamingDetail")}>
                <Field label={t("settings.keepStreaming")} numeric value={String(s.linger_s)} min={0} max={600} unit={t("settings.unit.seconds")} onCommit={(v) => set("linger_s", Number(v))} />
              </Row>
              <Row label={t("camera.mfGpu")}>
                <Switch label={t("camera.mfGpu")} on={s.mf_gpu} onChange={(v) => set("mf_gpu", v)} />
              </Row>
              <Row label={t("camera.catchUp")}>
                <Switch label={t("camera.catchUp")} on={s.catch_up} onChange={(v) => set("catch_up", v)} />
              </Row>
              <Row label={t("camera.readerSpin")}>
                <Field label={t("camera.readerSpin")} numeric value={String(s.reader_spin_us)} min={0} max={20000} step={100} unit={t("settings.unit.microseconds")} onCommit={(v) => set("reader_spin_us", Number(v))} />
              </Row>
              <Row label={t("camera.keepalive")}>
                <Select label={t("camera.keepalive")} value={s.keepalive} choices={["kernel", "memset", "off"].map((v) => ({ value: v, label: v }))} onChange={(v) => set("keepalive", v)} />
              </Row>
              <Row label={t("camera.gpuWait")}>
                <Select label={t("camera.gpuWait")} value={s.gpu_wait} choices={["hybrid", "spin", "block"].map((v) => ({ value: v, label: v }))} onChange={(v) => set("gpu_wait", v)} />
              </Row>
              <Row label={t("camera.h264Parser")}>
                <Select label={t("camera.h264Parser")} value={s.h264_parser} choices={[{ value: "own", label: "own" }, { value: "cuvid", label: "cuvid" }]} onChange={(v) => set("h264_parser", v)} />
              </Row>
              <Row label={t("camera.boundary")}>
                <Select label={t("camera.boundary")} value={s.boundary} choices={["auto", "aud", "length", "next-frame"].map((v) => ({ value: v, label: v }))} onChange={(v) => set("boundary", v)} />
              </Row>
              <Row label={t("camera.readback")}>
                <Select label={t("camera.readback")} value={s.copy} choices={[{ value: "linear", label: "linear" }, { value: "2d", label: "2d" }]} onChange={(v) => set("copy", v)} />
              </Row>
              <Row label={t("camera.dsBuffers")}>
                <Field label={t("camera.dsBuffers")} numeric value={String(s.ds_buffers)} min={1} max={4} step={1} onCommit={(v) => set("ds_buffers", Number(v))} />
              </Row>
              <Row label={t("camera.sharedSlot")} detail={t("camera.sharedSlotDetail")}>
                <Switch label={t("camera.sharedSlot")} on={s.shared_slot} onChange={(v) => set("shared_slot", v)} />
              </Row>
              <Row label={t("camera.latencyEvents")}>
                <Switch label={t("camera.latencyEvents")} on={s.latency_events} onChange={(v) => set("latency_events", v)} />
              </Row>
              <Row label={t("settings.verboseLog")}>
                <Switch label={t("settings.verboseLog")} on={s.verbose} onChange={(v) => set("verbose", v)} />
              </Row>
            </Group>
          )}

          {dev && phone.data?.settings && (
            <>
              <h2 className="av-heading">{t("camera.allSettings")}</h2>
              <PhoneAllSettings phone={phone} feature="camera" />
            </>
          )}

          {phone.data && (
            <Group>
              <ActionRow
                label={t("camera.reset.label")}
                destructive
                disabled={phone.busy}
                onClick={() =>
                  setAsk({
                    title: t("camera.reset.title"),
                    message: t("camera.reset.message"),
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
