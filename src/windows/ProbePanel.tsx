import { memo, useCallback, useState } from "react";

import { t, type Key } from "../i18n";
import Tooltip from "../ui/Tooltip";
import { linkKey, linkName, mbpsShort, useDataLinkSelect, useDataLinkStatus, useLiveProbe, useLiveProbeSelect, wifiMethodName, type MethodSeen } from "../lib/datalink";
import type { DataLinkStatus, ProbeOutcome, TransportId } from "../lib/types";
import "./probe-panel.css";


const PHASES: Record<string, Key> = {
  preparing: "probe.phase.preparing",
  connecting: "probe.phase.connecting",
  exchanging: "probe.phase.exchanging",
  probing: "probe.phase.probing",
  measuring: "probe.phase.measuring",
  choosing: "probe.phase.choosing",
};

const VIA: Record<string, Key> = {
  wired: "probe.via.cable",
  cable: "probe.via.cable",
  bluetooth: "probe.via.bluetooth",
  wifi: "probe.via.wifi",
  data_link: "probe.via.dataLink",
};
const via = (v: string) => (VIA[v] ? t(VIA[v]) : v);

const OUTCOME: Record<ProbeOutcome, Key> = {
  link_chosen: "probe.outcome.linkChosen",
  network_unavailable: "probe.outcome.networkUnavailable",
  methods_listed: "probe.outcome.methodsListed",
  failed: "probe.outcome.failed",
  cancelled: "probe.outcome.cancelled",
};

function wifiSpeed(status: DataLinkStatus | null, link: TransportId): { mbps: number | null; testing: boolean } {
  const info = status?.transports.find((x) => x.transport && linkKey(x.transport) === linkKey(link));
  return { mbps: info?.mbps ?? null, testing: !!info?.testing };
}

// each method's stage in the pipeline: the testing queue (five at a time), then the speed
// queue (one at a time), then the list of links
type Stage = "queued" | "testing" | "works" | "speed" | "measured" | "failed" | "off";

const STAGE_TEXT: Record<Stage, Key | null> = {
  queued: "probe.stage.queued",
  testing: "probe.stage.testing",
  works: "probe.stage.works",
  speed: "probe.stage.speed",
  measured: null,
  failed: "probe.stage.failed",
  off: "probe.stage.off",
};
const stageText = (st: Stage) => {
  const key = STAGE_TEXT[st];
  return key ? t(key) : "";
};

const STAGE_TIP = {
  queued: "probe.stageTip.queued",
  testing: "probe.stageTip.testing",
  works: "probe.stageTip.works",
  speed: "probe.stageTip.speed",
  measured: "probe.stageTip.measured",
  failed: "probe.stageTip.failed",
  off: "probe.stageTip.off",
} as const satisfies Record<Stage, Key>;

const STAGE_DOT: Record<Stage, string> = {
  queued: "probe-dot-up",
  testing: "probe-dot-run",
  works: "probe-dot-ok",
  speed: "probe-dot-run",
  measured: "probe-dot-ok",
  failed: "probe-dot-bad",
  off: "probe-dot-off",
};

const COUNT_TEXT = {
  queued: "probe.count.queued",
  testing: "probe.count.testing",
  works: "probe.count.works",
  speed: "probe.count.speed",
  measured: "probe.count.measured",
  failed: "probe.count.failed",
  off: "probe.count.off",
} as const satisfies Record<Stage, Key>;

const STAGE_ORDER: Stage[] = ["measured", "speed", "works", "testing", "queued", "failed", "off"];

type Info = DataLinkStatus["transports"][number];

function stageOf(m: MethodSeen, info: Info | undefined): { stage: Stage; mbps: number | null } {
  if (m.ok) {
    if (info?.testing) return { stage: "speed", mbps: null };
    if (info && info.listed === false) return { stage: "failed", mbps: null };
    const mbps = info?.mbps ?? m.mbps;
    if (mbps != null && (info?.measured || info?.cached || m.mbps != null)) return { stage: "measured", mbps };
    return { stage: "works", mbps: null };
  }
  if (m.attempt === "testing") return { stage: "testing", mbps: null };
  if (m.attempt === "queued") return { stage: "queued", mbps: null };
  // every answer said it has nothing to try here (no IPv6 address, an iOS entitlement)
  if (m.tried > 0 && m.na >= m.tried) return { stage: "off", mbps: null };
  return { stage: "failed", mbps: null };
}

function methodTip(stage: Stage, m: MethodSeen, info: Info | undefined): string {
  if (stage === "failed" && m.ok) return t("probe.stageTip.speedFailed");
  if (stage === "measured" && info?.cached && !info.measured) return t("probe.stageTip.cached");
  return t(STAGE_TIP[stage]);
}

/** The data link's background Wi-Fi link probe, live, as a collapsible side strip. Reads the link's
 * store itself, so a probe step renders this strip only, not the main window. */
function ProbePanel() {
  // collapsed at every launch; opening it lasts until the window closes
  const [collapsed, setCollapsed] = useState(true);
  const toggle = useCallback(() => setCollapsed((c) => !c), []);
  return collapsed ? <ProbeRail onOpen={toggle} /> : <ProbeDetails onHide={toggle} />;
}

/** The collapsed strip: it reads only whether there is a probe to show and whether it runs, so
 * the per-method build below runs only while the panel is open. */
function ProbeRail({ onOpen }: { onOpen(): void }) {
  const started = useLiveProbeSelect((l) => !!l.started);
  const ended = useLiveProbeSelect((l) => !!l.result);
  const liveWaiting = useLiveProbeSelect((l) => !!l.waiting);
  const running = useDataLinkSelect((s) => !!s?.probe_running) && !ended;
  const waiting = useDataLinkSelect((s) => !!s?.probe_waiting) && liveWaiting;
  const earlier = useDataLinkSelect((s) => {
    const last = s?.last_probe;
    return !!last && (last.step === "finished" || (last.step === "skipped" && !!s?.probe_done));
  });
  if (!started && !earlier && !waiting) return null;
  const title = running ? t("probe.titleRunning") : t("probe.title");
  return (
    <aside className="probe-side probe-collapsed" aria-label={title}>
      <Tooltip text={t("probe.showDetails", { title })} side="bottom">
        <button className="probe-rail" onClick={onOpen} aria-expanded={false}>
          <span className={`probe-pulse ${running ? "probe-pulse-on" : ""}`} />
          <span className="probe-rail-label">{t("probe.rail")}</span>
        </button>
      </Tooltip>
    </aside>
  );
}

function ProbeDetails({ onHide }: { onHide(): void }) {
  const status = useDataLinkStatus();
  const live = useLiveProbe();

  const last = status?.last_probe ?? null;
  // a run's end from before this window opened still shows, a cut short one too
  const earlier =
    live.started || !last
      ? null
      : last.step === "finished"
        ? { outcome: last.outcome, message: last.message, wifi: last.wifi, at: 0 }
        : last.step === "skipped" && status?.probe_done
          ? { outcome: "failed" as ProbeOutcome, message: last.reason, wifi: [], at: 0 }
          : null;
  const waiting = status?.probe_waiting ? live.waiting : null;
  if (!live.started && !earlier && !waiting) return null;

  const running = !!status?.probe_running && !live.result;
  const wifiInfo = (m: MethodSeen) => status?.transports.find((x) => x.transport?.kind === "wifi" && x.transport.name === m.id);
  const methods = [...live.methods.values()]
    .map((m) => {
      const info = wifiInfo(m);
      return { m, info, ...stageOf(m, info) };
    })
    .sort((a, b) => STAGE_ORDER.indexOf(a.stage) - STAGE_ORDER.indexOf(b.stage) || (b.mbps ?? -1) - (a.mbps ?? -1));
  const counts = STAGE_ORDER.map((st) => [st, methods.filter((x) => x.stage === st).length] as const).filter(([, n]) => n > 0);
  const result = live.result ?? earlier;
  const over = live.via ?? live.started?.via ?? waiting?.via ?? null;
  const wifiLinks = (status?.links ?? []).filter((x) => x.kind === "wifi");
  const chosen = wifiLinks[0] ?? result?.wifi[0] ?? null;
  const chosenSpeed = chosen ? wifiSpeed(status, chosen) : null;
  // the list of links in order (the cable and Wi-Fi by speed, Bluetooth last), then Wi-Fi links out of it
  const infos = status?.transports ?? [];
  // the run did not finish and the links saved from an earlier test stand in: said plainly, not as a failure
  const savedInUse = live.cached != null || (!live.started && infos.some((x) => x.transport?.kind === "wifi" && x.cached));
  const saved = !!result && savedInUse && result.outcome !== "link_chosen" && result.outcome !== "network_unavailable";
  const infoOf = (link: TransportId) => infos.find((x) => x.transport && linkKey(x.transport) === linkKey(link));
  const order = status?.links ?? [];
  const ranked = order.map(infoOf).filter((x): x is NonNullable<typeof x> => !!x);
  const outside = infos.filter((x) => x.transport?.kind === "wifi" && !order.some((o) => linkKey(o) === linkKey(x.transport!)));
  const tested = [...ranked, ...outside];
  const title = running ? t("probe.titleRunning") : t("probe.title");

  return (
    <aside className="probe-side" aria-label={title}>
      <header className="probe-head">
        <span className={`probe-pulse ${running ? "probe-pulse-on" : ""}`} />
        {/* the title and the result are announced, not every method row as it changes */}
        <h2 className="probe-title" aria-live="polite">{title}</h2>
        <Tooltip text={t("probe.hide")} side="bottom">
          <button className="probe-hide" onClick={onHide} aria-expanded aria-label={t("probe.hideLabel")}>
            <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" aria-hidden>
              <path d="M9 6l6 6-6 6" />
            </svg>
          </button>
        </Tooltip>
      </header>

      {(live.started || waiting) && (
        <dl className="probe-facts">
          <dt>{t("probe.over")}</dt>
          <dd>
            {over ? via(over) : ""}
            {live.resumed > 0 && <span className="probe-counts">{t("probe.resumed")}</span>}
          </dd>
          {running && (
            <>
              <dt>{t("probe.phaseLabel")}</dt>
              <dd>
                <Tooltip text={live.message || t("probe.phase.starting")}>
                  {/* its session ended: it waits for a carrier or the iPhone app, not on its last phase */}
                  <span>{live.idle ? t("probe.waitingTitle") : live.phase ? (PHASES[live.phase] ? t(PHASES[live.phase]) : live.phase) : t("probe.phase.starting")}</span>
                </Tooltip>
              </dd>
            </>
          )}
          <dt>{t("probe.methods")}</dt>
          <dd>
            {methods.length === 0 && live.cached ? t("probe.methodsSaved", { n: live.cached.methods }) : t("probe.methodsAll", { n: methods.length })}
            {counts.length > 0 && (
              <span className="probe-counts">
                {" "}
                {counts.map(([st, n], i) => (
                  <span key={st} className={st === "failed" ? "probe-bad" : st === "measured" || st === "works" ? "probe-ok" : undefined}>
                    {i > 0 ? ", " : ""}
                    {t("probe.count.item", { n, stage: t(COUNT_TEXT[st]) })}
                  </span>
                ))}
              </span>
            )}
          </dd>
        </dl>
      )}

      {methods.length > 0 && (
        <ul className="probe-methods">
          {methods.map(({ m, info, stage, mbps }) => (
            <li key={m.id}>
              <Tooltip text={methodTip(stage, m, info)} className="probe-method">
                <span className={`probe-dot ${STAGE_DOT[stage]}`} />
                <span className="probe-name">{wifiMethodName(m.set, m.method)}</span>
                <span className="probe-speed">{stage === "measured" && mbps != null ? mbpsShort(mbps) : stageText(stage)}</span>
              </Tooltip>
            </li>
          ))}
        </ul>
      )}

      {tested.length > 0 && (
        <>
          <h3 className="probe-sub">{t("probe.linksTitle")}</h3>
          <ul className="probe-methods">
            {tested.map((x) => {
              const listed = x.listed !== false;
              // Bluetooth is never speed tested: always last, no figure
              const bt = x.transport?.kind === "bluetooth";
              const source = bt
                ? t("probe.source.bluetooth")
                : x.testing
                ? t("probe.source.testing")
                : x.speed_deferred
                  ? t("probe.source.deferred")
                  : x.measured
                    ? t("probe.source.measured")
                    : x.cached
                      ? t("probe.source.cached")
                      : x.mbps != null
                        ? t("probe.source.fromProbe")
                        : x.transport?.kind === "wired"
                            ? t("probe.source.wired")
                          : t("probe.source.waits");
              const tip = `${x.active ? t("probe.source.inUse") : ""}${listed ? source : t("probe.source.speedFailed")}`;
              const speed = bt ? "" : x.testing ? t("probe.speedTesting") : x.mbps != null ? mbpsShort(x.mbps) : listed ? "" : t("probe.speedFailed");
              return (
                <li key={linkKey(x.transport!)}>
                  <Tooltip text={tip} className={`probe-method ${x.active ? "probe-active" : ""}`}>
                    <span className={`probe-dot ${x.testing ? "probe-dot-run" : !listed ? "probe-dot-bad" : x.active ? "probe-dot-ok" : "probe-dot-up"}`} />
                    <span className="probe-name">{linkName(x.transport)}</span>
                    <span className="probe-speed">{speed}</span>
                  </Tooltip>
                </li>
              );
            })}
          </ul>
        </>
      )}

      <div className="probe-live" aria-live="polite">
        {waiting && !running && (
          <div className="probe-result probe-result-saved">
            <div className="probe-result-head">{t("probe.waitingTitle")}</div>
            <div className="probe-result-msg">{t("probe.waitingMsg", { via: via(waiting.via) })}</div>
          </div>
        )}

        {result && saved && (
          <div className="probe-result probe-result-saved">
            <div className="probe-result-head">{t("probe.savedTitle")}</div>
            <div className="probe-result-msg">
              {live.cached ? t("probe.savedCame", { worked: live.cached.worked, methods: live.cached.methods }) : t("probe.savedUnfinished")}
            </div>
          </div>
        )}

        {result && !saved && (
          <div className={`probe-result ${result.outcome === "link_chosen" ? "probe-result-ok" : "probe-result-bad"}`}>
            <div className="probe-result-head">{OUTCOME[result.outcome] ? t(OUTCOME[result.outcome]) : result.outcome}</div>
            {result.outcome === "link_chosen" && chosen ? (
              <div className="probe-result-link">
                {linkName(chosen)}
                {chosenSpeed?.mbps != null && <span className="probe-speed"> {mbpsShort(chosenSpeed.mbps)}</span>}
                {chosenSpeed?.testing && <span className="probe-speed">{t("probe.chosenTesting")}</span>}
              </div>
            ) : (
              result.message && <div className="probe-result-msg">{result.message}</div>
            )}
            {result.outcome === "network_unavailable" && <div className="probe-result-msg">{t("probe.stillWork")}</div>}
          </div>
        )}
      </div>
    </aside>
  );
}

export default memo(ProbePanel);
