import { useSyncExternalStore } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

import { t } from "../i18n";
import type { DataLinkEvent, DataLinkStatus, LinkprobeProgress, ProbeOutcome, ProbeProgress, TransportId } from "./types";

/** One method as the running probe has reported it so far. */
export interface MethodSeen {
  id: string;
  set: string;
  method: string;
  ok: boolean;
  tried: number;
  /** Results that say the method cannot run here (no address of its kind, an iOS entitlement). */
  na: number;
  mbps: number | null;
  /** Its place in the PC's testing queue; null for a method only the phone tests. */
  attempt: "queued" | "testing" | "done" | null;
}

/** What the last probe of this session reported (reset when a probe starts). */
export interface LiveProbe {
  via: string | null;
  phase: string | null;
  message: string;
  methods: Map<string, MethodSeen>;
  /** The probe's start: what it runs over and how many methods it tries. */
  started: { via: string; total: number | null; at: number } | null;
  /** Its end: the outcome, or why it did not run. */
  result: { outcome: ProbeOutcome; message: string; wifi: TransportId[]; at: number } | null;
  skipped: string | null;
  /** Times the run went on over another carrier after its own dropped. */
  resumed: number;
  /** Saved methods ranked by their earlier speeds after this run (it did not finish, or no run). */
  cached: { methods: number; worked: number } | null;
  /** The probe waits for the iPhone to answer over this link; it runs when it does. */
  waiting: { via: string; reason: string } | null;
  /** The run's session with the iPhone ended (its last phase is stale) and it waits for a
   * carrier to go on over, or for the iPhone app. */
  idle: boolean;
}

const EMPTY: LiveProbe = {
  via: null,
  phase: null,
  message: "",
  methods: new Map(),
  started: null,
  result: null,
  skipped: null,
  resumed: 0,
  cached: null,
  waiting: null,
  idle: false,
};

// the slower direction's goodput, else the legacy figure (datalink::probe::goodput)
function speedOf(m: Extract<LinkprobeProgress, { kind: "metrics" }>["metrics"]): number | null {
  const g = [m.ext?.goodput_mbps, m.ext_rev?.goodput_mbps].filter((v): v is number => typeof v === "number");
  return g.length ? Math.min(...g) : (m.mbps ?? null);
}

function onLinkprobe(cur: LiveProbe, p: LinkprobeProgress): LiveProbe {
  switch (p.kind) {
    case "transport":
      // "data_link" is a channel on the link in use: the run's own via already names that link
      return p.via === "data_link" ? cur : { ...cur, via: p.via };
    case "phase":
      return { ...cur, phase: p.phase, message: p.message, idle: false };
    case "finished":
      // the session with the iPhone ended: its last phase no longer says what the run does
      return { ...cur, phase: null, message: p.message, idle: true };
    case "attempt": {
      const id = `${p.set}:${p.method}`;
      const methods = new Map(cur.methods);
      const m = methods.get(id) ?? { id, set: p.set, method: p.method, ok: false, tried: 0, na: 0, mbps: null, attempt: null };
      methods.set(id, { ...m, attempt: p.state });
      return { ...cur, methods };
    }
    case "works": {
      const id = `${p.set}:${p.method}`;
      const methods = new Map(cur.methods);
      const m = methods.get(id) ?? { id, set: p.set, method: p.method, ok: true, tried: 1, na: 0, mbps: null, attempt: null };
      methods.set(id, { ...m, ok: true });
      return { ...cur, methods };
    }
    case "method": {
      const id = `${p.set}:${p.method}`;
      const methods = new Map(cur.methods);
      const m = methods.get(id) ?? { id, set: p.set, method: p.method, ok: false, tried: 0, na: 0, mbps: null, attempt: null };
      const na = p.status === "na" || (p.status !== "ok" && cannotRun(p.detail));
      methods.set(id, { ...m, ok: m.ok || p.status === "ok", tried: m.tried + 1, na: m.na + (na ? 1 : 0) });
      return { ...cur, methods };
    }
    case "metrics": {
      const id = `${p.set}:${p.method}`;
      const methods = new Map(cur.methods);
      const m = methods.get(id) ?? { id, set: p.set, method: p.method, ok: true, tried: 0, na: 0, mbps: null, attempt: null };
      methods.set(id, { ...m, mbps: speedOf(p.metrics) ?? m.mbps });
      return { ...cur, methods };
    }
    default:
      return cur;
  }
}

/** A result that says the method has nothing to try on this network or device, not that it failed. */
const cannotRun = (detail: unknown) =>
  typeof detail === "string" && /not available|no candidate|offered no candidate|has no public|needs entitlement|not port-sequential|neither NAT is symmetric/i.test(detail);

function onProbe(cur: LiveProbe, p: ProbeProgress): LiveProbe {
  switch (p.step) {
    case "started":
      return { ...EMPTY, methods: new Map(), started: { via: p.via, total: p.methods ?? null, at: Date.now() } };
    case "linkprobe":
      return onLinkprobe(cur, p.progress);
    case "resumed":
      // the same run goes on over another carrier: what it saw stays on screen
      return { ...cur, via: p.via, phase: null, resumed: p.attempt, started: cur.started ?? { via: p.via, total: null, at: Date.now() } };
    case "cached":
      return { ...cur, cached: { methods: p.methods, worked: p.worked } };
    case "waiting":
      return { ...cur, waiting: { via: p.via, reason: p.reason }, phase: null, idle: true };
    case "finished":
      // a finish without its start (the window opened late) still shows
      return { ...cur, result: { outcome: p.outcome, message: p.message, wifi: p.wifi, at: Date.now() } };
    case "skipped":
      // a run's end that did not finish stays on screen as its result; a skip with no run going
      // (it waits for a stream, the setup hold) never replaces a shown result
      return cur.started && !cur.result ? { ...cur, skipped: p.reason, result: { outcome: "failed", message: p.reason, wifi: [], at: Date.now() } } : { ...cur, skipped: p.reason };
    default:
      return cur;
  }
}

/** `datalink://batch` (datalinkcmds.rs): the link's events since the last batch, in order, and the
 * status after them when any of them can change it. At most about 30 a second. */
interface Batch {
  events: DataLinkEvent[];
  status?: DataLinkStatus | null;
}

/**
 * One store per window for the data link: its status and the live probe. Batches are applied
 * once per animation frame, and only the components that read a changed value render again.
 */
const store = {
  status: null as DataLinkStatus | null,
  live: EMPTY,
  subs: new Set<() => void>(),
  eventSubs: new Set<(e: DataLinkEvent) => void>(),
  queue: [] as Batch[],
  frame: 0,
  timer: 0,
  started: false,
  /** Bumped by every status that arrives; an invoke answer older than one seen is dropped. */
  version: 0,
};

function apply() {
  cancelAnimationFrame(store.frame);
  clearTimeout(store.timer);
  store.frame = 0;
  store.timer = 0;
  const batches = store.queue;
  store.queue = [];
  let live = store.live;
  let status = store.status;
  for (const b of batches) {
    for (const e of b.events) {
      if (e.kind === "probe") live = onProbe(live, (e as { progress: ProbeProgress }).progress);
      for (const f of store.eventSubs) f(e);
    }
    if (b.status !== undefined) status = b.status;
  }
  if (live === store.live && status === store.status) return;
  store.live = live;
  store.status = status;
  for (const f of store.subs) f();
}

function schedule() {
  if (store.frame) return;
  store.frame = requestAnimationFrame(apply);
  // a hidden window gets no frames: its store still keeps up
  store.timer = window.setTimeout(apply, 250);
}

function start() {
  if (store.started) return;
  store.started = true;
  void listen<Batch>("datalink://batch", (ev) => {
    if (ev.payload.status !== undefined) store.version++;
    store.queue.push(ev.payload);
    schedule();
  })
    .then(() => {
      const v = store.version;
      return invoke<DataLinkStatus>("datalink_status").then((s) => {
        // a batch's status that came in meanwhile is newer
        if (store.version !== v) return;
        store.queue.push({ events: [], status: s });
        schedule();
      });
    })
    .catch(() => {});
}

function subscribe(f: () => void) {
  start();
  store.subs.add(f);
  return () => void store.subs.delete(f);
}

/** The data link's status (no polling: the backend sends it with its events). */
export function useDataLinkStatus(): DataLinkStatus | null {
  return useSyncExternalStore(subscribe, () => store.status);
}

/** A value read from the status; the caller renders only when it changes (`Object.is`). */
export function useDataLinkSelect<T>(pick: (s: DataLinkStatus | null) => T): T {
  return useSyncExternalStore(subscribe, () => pick(store.status));
}

/** The live progress of a running probe. */
export function useLiveProbe(): LiveProbe {
  return useSyncExternalStore(subscribe, () => store.live);
}

/** A value read from the live probe; the caller renders only when it changes (`Object.is`). */
export function useLiveProbeSelect<T>(pick: (l: LiveProbe) => T): T {
  return useSyncExternalStore(subscribe, () => pick(store.live));
}

/** Each of the link's events, in order, as its batch is applied. */
export function onDataLinkEvent(f: (e: DataLinkEvent) => void): () => void {
  start();
  store.eventSubs.add(f);
  return () => void store.eventSubs.delete(f);
}

// what each probe method is called on screen (linkprobe::methods::METHODS), short
const METHOD_LABELS: Record<string, string> = {
  tcp: t("probe.method.tcp"),
  tcp6ll: t("probe.method.tcp6ll"),
  tcp6: t("probe.method.tcp6"),
  tfo: t("probe.method.tfo"),
  udp: t("probe.method.udp"),
  udp6ll: t("probe.method.udp6ll"),
  udp6: t("probe.method.udp6"),
  bcast: t("probe.method.bcast"),
  dbcast: t("probe.method.dbcast"),
  mcast4: t("probe.method.mcast4"),
  mcast6: t("probe.method.mcast6"),
  bonjour: t("probe.method.bonjour"),
  mdnsname: t("probe.method.mdnsname"),
  llmnr: t("probe.method.llmnr"),
  netbios: t("probe.method.netbios"),
  ssdp: t("probe.method.ssdp"),
  wsd: t("probe.method.wsd"),
  tls: t("probe.method.tls"),
  http: t("probe.method.http"),
  https: t("probe.method.https"),
  ws: t("probe.method.ws"),
  wss: t("probe.method.wss"),
  quic: t("probe.method.quic"),
  quicdg: t("probe.method.quicdg"),
  webrtc: t("probe.method.webrtc"),
  webrtcu: t("probe.method.webrtcu"),
  icmp: t("probe.method.icmp"),
  "udp-host": t("probe.method.udpHost"),
  "udp-public": t("probe.method.udpPublic"),
  "udp-overlay": t("probe.method.udpOverlay"),
  "udp-ipv6": t("probe.method.udpIpv6"),
  "udp-teredo": t("probe.method.udpTeredo"),
  "udp-srflx": t("probe.method.udpSrflx"),
  "udp-upnp": t("probe.method.udpUpnp"),
  "udp-natpmp": t("probe.method.udpNatpmp"),
  "udp-pcp": t("probe.method.udpPcp"),
  "udp-predict": t("probe.method.udpPredict"),
  "udp-birthday": t("probe.method.udpBirthday"),
  "tcp-host": t("probe.method.tcpHost"),
  "tcp-public": t("probe.method.tcpPublic"),
  "tcp-overlay": t("probe.method.tcpOverlay"),
  "tcp-ipv6": t("probe.method.tcpIpv6"),
  "tcp-teredo": t("probe.method.tcpTeredo"),
  "tcp-pp": t("probe.method.tcpPp"),
  "tcp-upnp": t("probe.method.tcpUpnp"),
  "tcp-natpmp": t("probe.method.tcpNatpmp"),
  "tcp-pcp": t("probe.method.tcpPcp"),
  "tcp-simopen": t("probe.method.tcpSimopen"),
  "tcp-lowttl": t("probe.method.tcpLowttl"),
  "quic-punch": t("probe.method.quicPunch"),
};

/** A Wi-Fi probe method written out: "Wi-Fi (same network, Bonjour)". */
export function wifiMethodName(set: string, method: string): string {
  const where = set === "diff" ? t("probe.where.diff") : set === "same" ? t("probe.where.same") : set;
  const how = METHOD_LABELS[method] ?? method;
  return where ? t("probe.wifiMethod", { where, how }) : t("probe.wifiMethodBare", { how });
}

export function linkName(id: TransportId | null | undefined): string {
  if (!id) return t("probe.link.none");
  switch (id.kind) {
    case "wired":
      return t("probe.link.cable");
    case "bluetooth":
      return t("probe.link.bluetooth");
    case "wifi": {
      if (!id.name) return t("probe.link.wifi");
      // a Wi-Fi link is named by its probe method, "same:bonjour"
      const i = id.name.indexOf(":");
      return i > 0 ? wifiMethodName(id.name.slice(0, i), id.name.slice(i + 1)) : wifiMethodName("", id.name);
    }
  }
}

export function linkKey(id: TransportId): string {
  return id.name ? `${id.kind}:${id.name}` : id.kind;
}

export function mbps(v: number | null | undefined): string {
  if (v == null) return "";
  return t("common.mbitPerSec", { n: v >= 100 ? Math.round(v) : v.toFixed(1) });
}

/** Megabits per second, short: "312 Mbps", "8.4 Mbps". */
export function mbpsShort(v: number | null | undefined): string {
  if (v == null) return "";
  return t("common.mbps", { n: v >= 100 ? Math.round(v) : v.toFixed(1) });
}
