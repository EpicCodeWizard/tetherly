// General info's panel: the merged snapshot from device-status, one line per field with the
// source it came from (lockdown on the cable, the phone's own Bluetooth services, or the app on Wi-Fi).

type Snap = Record<string, unknown>;

const VIA: Record<string, string> = {
  usb: "Cable",
  bluetooth: "Bluetooth",
  wifi: "Wi-Fi",
};

const SOURCE: Record<string, string> = {
  lockdown: "cable (lockdown)",
  bluetooth: "Bluetooth (phone services)",
  app: "Tetherly app",
};

const str = (v: unknown) => (typeof v === "string" && v ? v : null);
const num = (v: unknown) => (typeof v === "number" ? v : null);
const yesNo = (v: unknown) => (typeof v === "boolean" ? (v ? "Yes" : "No") : null);

function gb(bytes: number): string {
  return `${(bytes / 1e9).toFixed(bytes >= 1e11 ? 0 : 1)} GB`;
}

interface Line {
  label: string;
  value: string | null;
  /** Fields of the snapshot this line shows; the first one with a source names it. */
  fields: string[];
}

function lines(s: Snap): Line[] {
  const pct = num(s.percent);
  const total = num(s.storageTotal);
  const free = num(s.storageFree);
  const model = [str(s.model), str(s.modelNumber)].filter(Boolean).join(", ");
  const ios = [str(s.iosVersion), str(s.build) && `(${str(s.build)})`].filter(Boolean).join(" ");
  const clock = [str(s.clock), str(s.timeZone)].filter(Boolean).join(", ");
  return [
    { label: "Name", value: str(s.name), fields: ["name"] },
    // blank, never "0", when the source gives no percent (Wi-Fi: the app's value is not used)
    { label: "Battery", value: pct == null || pct < 0 ? "" : `${pct}%`, fields: ["percent"] },
    { label: "Charging", value: yesNo(s.charging), fields: ["charging"] },
    { label: "Plugged in", value: yesNo(s.pluggedIn), fields: ["pluggedIn"] },
    { label: "Fully charged", value: yesNo(s.full), fields: ["full"] },
    { label: "Low power mode", value: yesNo(s.lowPower), fields: ["lowPower"] },
    { label: "Thermal state", value: str(s.thermal), fields: ["thermal"] },
    { label: "Clock", value: clock || null, fields: ["clock", "timeZone"] },
    { label: "Model", value: model || null, fields: ["model", "modelNumber"] },
    { label: "Manufacturer", value: str(s.manufacturer), fields: ["manufacturer"] },
    { label: "iOS version", value: ios || null, fields: ["iosVersion", "build"] },
    {
      label: "Storage",
      value: total == null ? null : free == null ? gb(total) : `${gb(free)} free of ${gb(total)}`,
      fields: ["storageTotal", "storageFree"],
    },
  ];
}

export default function GeneralInfo({ status }: { status: Snap }) {
  const sources = (status.sources ?? {}) as Record<string, string>;
  const via = str(status.via);
  const shown = lines(status).filter((l) => l.value != null);
  const head = !status.connected
    ? via
      ? `${VIA[via] ?? via}: no data from the phone yet`
      : "No data from the phone yet"
    : `From ${VIA[via ?? ""] ?? "the phone"}`;

  return (
    <div className="info">
      <div className="note">{head}</div>
      {shown.length > 0 && (
        <dl className="info-grid">
          {shown.map((l) => {
            const src = l.fields.map((f) => sources[f]).find(Boolean);
            return (
              <div key={l.label} className="info-line">
                <dt>{l.label}</dt>
                <dd>{l.value}</dd>
                <dd className="info-src">{src ? (SOURCE[src] ?? src) : ""}</dd>
              </div>
            );
          })}
        </dl>
      )}
    </div>
  );
}
