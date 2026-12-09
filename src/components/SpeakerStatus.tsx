// Bluetooth speaker's panel: the phone it streams from and the connection state, from the
// feature's {"device", "state", "detail"} status events.

type Snap = Record<string, unknown>;

const STATE: Record<string, string> = {
  no_phone: "No paired phone",
  waiting: "Waiting for the phone",
  connecting: "Connecting",
  connected: "Connected",
  off: "Bluetooth is off",
  error: "Error",
};

const str = (v: unknown) => (typeof v === "string" && v ? v : null);

export default function SpeakerStatus({ status }: { status: Snap }) {
  const state = str(status.state) ?? "";
  const detail = str(status.detail);
  return (
    <div className="info">
      <dl className="info-grid">
        <div className="info-line">
          <dt>Phone</dt>
          <dd>{str(status.device) ?? "None yet"}</dd>
        </div>
        <div className="info-line">
          <dt>Connection</dt>
          <dd>{STATE[state] ?? state}</dd>
        </div>
      </dl>
      {detail && <div className="note">{detail}</div>}
    </div>
  );
}
