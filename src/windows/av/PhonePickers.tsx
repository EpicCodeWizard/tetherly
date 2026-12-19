import { t } from "../../i18n";
import { Group, Row, Select, type Choice } from "./controls";
import { RowControl } from "./PhoneSettings";
import type { CaptureDevice, CaptureFormat, CaptureRate, MicPort, usePhoneSettings } from "./state";

type Phone = ReturnType<typeof usePhoneSettings>;

// FrameRateLimits.safeFPS on the phone: 120 fps made it restart
const SAFE_FPS = 60;
const UPDATE = t("settings.updateApp");

// keyed by AVCaptureDevice type
const TYPES: Record<string, string> = {
  WideAngleCamera: t("settings.lens.types.WideAngleCamera"),
  UltraWideCamera: t("settings.lens.types.UltraWideCamera"),
  TelephotoCamera: t("settings.lens.types.TelephotoCamera"),
  TrueDepthCamera: t("settings.lens.types.TrueDepthCamera"),
  DualWideCamera: t("settings.lens.types.DualWideCamera"),
  DualCamera: t("settings.lens.types.DualCamera"),
  TripleCamera: t("settings.lens.types.TripleCamera"),
  LiDARDepthCamera: t("settings.lens.types.LiDARDepthCamera"),
};

function cameraLabel(d: CaptureDevice): string {
  const type = TYPES[d.type] ?? d.name;
  return d.position === "front"
    ? t("settings.lens.front", { type })
    : d.position === "back"
      ? t("settings.lens.back", { type })
      : t("settings.lens.other", { type });
}

const pixels = (f: CaptureFormat) => f.width * f.height;
const sameSize = (f: CaptureFormat, w: number, h: number) => f.width === w && f.height === h;
const risky = (r: CaptureRate) => !!r.risk || r.fps > SAFE_FPS + 0.01;
const near = (a: number, b: number) => Math.abs(a - b) < 0.01;

/** The rate to keep when the format changes: the same one if offered and safe, else the fastest safe one. */
function keepRate(f: CaptureFormat, fps: number): number {
  const ok = f.rates.filter((r) => !r.failed);
  const same = ok.find((r) => near(r.fps, fps) && !risky(r));
  if (same) return same.fps;
  const safe = ok.filter((r) => !risky(r)).sort((a, b) => b.fps - a.fps);
  return (safe[0] ?? ok[0] ?? f.rates[0]).fps;
}

/** The phone's Mirror row (its Video section), drawn with the lens and format. */
export const MIRROR_KEY = "mirror";

/** Which camera, resolution and frame rate the iPhone streams, and Mirror. */
export function CameraPicker({ phone }: { phone: Phone }) {
  const data = phone.data;
  if (!data) return null;
  // "Camera" is the phone's own section (focus, exposure)
  const title = t("settings.lens.title");
  const mirrorRow = data.rows.find((r) => r.key === MIRROR_KEY);
  const mirror = mirrorRow && <RowControl row={mirrorRow} phone={phone} />;
  const cat = data.capture;
  if (!cat) {
    return (
      <Group title={title}>
        <Row label={t("settings.lens.cameraResolutionRate")} detail={UPDATE} />
        {mirror}
      </Group>
    );
  }
  if (!cat.devices.length) {
    return (
      <Group title={title}>
        <Row label={t("settings.lens.noCameras")} detail={t("settings.lens.noCamerasDetail")} />
        {mirror}
      </Group>
    );
  }

  const cur = cat.current;
  const device = cat.devices.find((d) => d.id === cur?.device) ?? cat.devices[0];
  const formats = [...device.formats].sort((a, b) => pixels(b) - pixels(a));
  const format = (cur && formats.find((f) => sameSize(f, cur.width, cur.height))) ?? formats[0];
  const rates = format ? [...format.rates].sort((a, b) => a.fps - b.fps) : [];
  const rate = cur && device.id === cur.device ? rates.find((r) => near(r.fps, cur.fps)) : undefined;
  const busy = phone.busy;

  const go = (d: CaptureDevice, f: CaptureFormat | undefined, fps: number) => {
    if (f) phone.capture(d.id, f.width, f.height, fps);
  };

  const pickCamera = (id: string) => {
    const d = cat.devices.find((x) => x.id === id);
    if (!d) return;
    const list = [...d.formats].sort((a, b) => pixels(b) - pixels(a));
    const f =
      (format && list.find((x) => sameSize(x, format.width, format.height))) ??
      list.find((x) => sameSize(x, 1920, 1080)) ??
      list[0];
    if (f) go(d, f, keepRate(f, rate?.fps ?? SAFE_FPS));
  };

  const pickSize = (v: string) => {
    const f = formats.find((x) => `${x.width}x${x.height}` === v);
    if (f) go(device, f, keepRate(f, rate?.fps ?? SAFE_FPS));
  };

  // labels repeat when a phone has two cameras of one kind on one side
  const labels = cat.devices.map(cameraLabel);
  const cameras: Choice[] = cat.devices.map((d, i) => ({
    value: d.id,
    label: labels.indexOf(labels[i]) === labels.lastIndexOf(labels[i]) ? labels[i] : t("settings.lens.duplicate", { label: labels[i], name: d.name }),
  }));
  const sizes: Choice[] = formats.map((f) => ({ value: `${f.width}x${f.height}`, label: t("settings.lens.size", { width: f.width, height: f.height }) }));
  const fpsChoices: Choice[] = rates.map((r) => ({
    value: String(r.fps),
    label: r.failed ? t("settings.lens.fpsFailed", { rate: r.label }) : t("settings.lens.fps", { rate: r.label }),
    warn: risky(r) || !!r.failed,
  }));
  const failed = rate?.failed;

  return (
    <Group
      title={title}
      footer={
        <>
          {t("settings.lens.footer")}
          {!data.running && t("settings.lens.footerNotRunning")}
          {failed && t("settings.lens.footerFailed", { reason: failed })}
        </>
      }
    >
      <Row label={t("settings.lens.camera")} detail={t("settings.lens.cameraDetail")}>
        <Select label={t("settings.lens.camera")} value={cur ? device.id : ""} customLabel={t("settings.notChosen")} choices={cameras} disabled={busy} onChange={pickCamera} />
      </Row>
      <Row label={t("settings.lens.resolution")}>
        <Select
          label={t("settings.lens.resolution")}
          value={cur && format && sameSize(format, cur.width, cur.height) ? `${format.width}x${format.height}` : ""}
          customLabel={t("settings.notChosen")}
          choices={sizes}
          disabled={busy || !formats.length}
          onChange={pickSize}
        />
      </Row>
      <Row label={t("settings.lens.frameRate")} warn={!!rate && risky(rate)}>
        <Select
          label={t("settings.lens.frameRate")}
          value={rate ? String(rate.fps) : ""}
          customLabel={cur ? t("settings.lens.fps", { rate: Math.round(cur.fps * 100) / 100 }) : t("settings.notChosen")}
          choices={fpsChoices}
          disabled={busy || !rates.length}
          onChange={(v) => go(device, format, Number(v))}
        />
      </Row>
      {mirror}
    </Group>
  );
}

// StaticCatalogue.polarChoices and formatChoices on the phone; choices travel as their index
const POLAR = ["omnidirectional", "cardioid", "subcardioid", "stereo"];
const POLAR_LABELS = [
  t("settings.micPicker.patterns.omnidirectional"),
  t("settings.micPicker.patterns.cardioid"),
  t("settings.micPicker.patterns.subcardioid"),
  t("settings.micPicker.patterns.stereo"),
];
const SAMPLE_FORMATS = [
  t("settings.micPicker.sampleFormats.float32"),
  t("settings.micPicker.sampleFormats.int16"),
  t("settings.micPicker.sampleFormats.int24"),
  t("settings.micPicker.sampleFormats.int32"),
];

function channelsLabel(n: number): string {
  return n === 1 ? t("settings.micPicker.mono") : n === 2 ? t("settings.micPicker.stereo") : t("settings.micPicker.nChannels", { count: n });
}

function sourceLabel(name: string, location: string): string {
  const where = location && location !== "unknown" ? location.toLowerCase() : "";
  return where && !name.toLowerCase().includes(where) ? t("settings.micPicker.sourceWhere", { name, where }) : name;
}

/** Which microphone on the iPhone, its pickup pattern, and the stream's format (the sample format in developer mode only). */
export function MicPicker({ phone, dev }: { phone: Phone; dev: boolean }) {
  const data = phone.data;
  if (!data) return null;
  const inputs = data.inputs;
  const values = data.values;
  const busy = phone.busy;
  const rate = data.rows.find((r) => r.key === "sampleRate");
  const gain = data.rows.find((r) => r.key === "gain");

  const portId = (values?.["in.port"] as string | null | undefined) ?? null;
  const sourceId = (values?.["in.dataSource"] as number | null | undefined) ?? null;
  const pattern = (values?.["in.polarPattern"] as number | null | undefined) ?? null;
  const channels = (values?.["fmt.channels"] as number | null | undefined) ?? 1;
  const sampleFormat = (values?.["fmt.sampleFormat"] as number | null | undefined) ?? 0;

  const ports = inputs?.ports ?? [];
  const port: MicPort | undefined =
    ports.find((p) => p.id === portId) ?? ports.find((p) => p.current) ?? ports.find((p) => p.type === "Built-in microphone");
  const sources = port?.dataSources ?? [];
  const source = sources.find((d) => d.id === sourceId) ?? sources.find((d) => d.selected);
  const patterns = (source?.patterns ?? []).filter((p) => POLAR.includes(p));

  // a data source and pattern belong to one port: clear them before switching ports
  const pickPort = async (v: string) => {
    if (sourceId !== null) await phone.setValue("in.dataSource", null);
    if (pattern !== null) await phone.setValue("in.polarPattern", null);
    await phone.setValue("in.port", v === "" ? null : v);
  };
  const pickSource = async (v: string) => {
    const next = sources.find((d) => String(d.id) === v);
    if (pattern !== null && !(next?.patterns ?? []).includes(POLAR[pattern])) await phone.setValue("in.polarPattern", null);
    await phone.setValue("in.dataSource", v === "" ? null : Number(v));
  };

  const maxChannels = Math.min(8, Math.max(2, port?.channels ?? 2, channels));
  const granted = inputs?.granted;

  return (
    <Group
      title={t("settings.micPicker.title")}
      footer={
        <>
          {t("settings.micPicker.footer")}
          {granted &&
            t("settings.micPicker.footerGranted", { rate: granted.sampleRate / 1000, channels: channelsLabel(granted.channels).toLowerCase() })}
        </>
      }
    >
      {inputs ? (
        <>
          <Row label={t("settings.micPicker.microphone")} detail={t("settings.micPicker.microphoneDetail")}>
            <Select
              label={t("settings.micPicker.microphone")}
              value={portId ?? ""}
              choices={[{ value: "", label: t("settings.automatic") }, ...ports.map((p) => ({ value: p.id, label: p.name }))]}
              disabled={busy}
              onChange={(v) => void pickPort(v)}
            />
          </Row>
          {sources.length > 0 && (
            <Row label={t("settings.micPicker.position")} detail={t("settings.micPicker.positionDetail")}>
              <Select
                label={t("settings.micPicker.position")}
                value={sourceId === null ? "" : String(sourceId)}
                choices={[{ value: "", label: t("settings.automatic") }, ...sources.map((d) => ({ value: String(d.id), label: sourceLabel(d.name, d.location) }))]}
                disabled={busy}
                onChange={(v) => void pickSource(v)}
              />
            </Row>
          )}
          {patterns.length > 0 && (
            <Row label={t("settings.micPicker.pattern")} detail={t("settings.micPicker.patternDetail")}>
              <Select
                label={t("settings.micPicker.pattern")}
                value={pattern === null ? "" : String(pattern)}
                choices={[
                  { value: "", label: t("settings.automatic") },
                  ...patterns.map((p) => ({ value: String(POLAR.indexOf(p)), label: POLAR_LABELS[POLAR.indexOf(p)] })),
                ]}
                disabled={busy}
                onChange={(v) => void phone.setValue("in.polarPattern", v === "" ? null : Number(v))}
              />
            </Row>
          )}
        </>
      ) : (
        <Row label={t("settings.micPicker.micPositionPattern")} detail={UPDATE} />
      )}
      {gain && <RowControl row={gain} phone={phone} />}
      {rate && <RowControl row={rate} phone={phone} />}
      {values ? (
        <>
          <Row label={t("settings.micPicker.channels")}>
            <Select
              label={t("settings.micPicker.channels")}
              value={String(channels)}
              choices={Array.from({ length: maxChannels }, (_, i) => ({ value: String(i + 1), label: channelsLabel(i + 1) }))}
              disabled={busy}
              onChange={(v) => void phone.setValue("fmt.channels", v === "1" ? null : Number(v))}
            />
          </Row>
          {dev && (
            <Row label={t("settings.micPicker.sampleFormat")}>
              <Select
                label={t("settings.micPicker.sampleFormat")}
                value={String(sampleFormat)}
                choices={SAMPLE_FORMATS.map((f, i) => ({ value: String(i), label: f }))}
                disabled={busy}
                onChange={(v) => void phone.setValue("fmt.sampleFormat", v === "0" ? null : Number(v))}
              />
            </Row>
          )}
        </>
      ) : (
        <Row label={dev ? t("settings.micPicker.channelsAndFormat") : t("settings.micPicker.channels")} detail={UPDATE} />
      )}
    </Group>
  );
}
