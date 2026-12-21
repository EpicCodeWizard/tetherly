import { useEffect, useLayoutEffect, useRef, useState, type ReactNode, type Ref } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import Tooltip from "../../ui/Tooltip";
import { t } from "../../i18n";
import Avatar from "./Avatar";
import { PLACEHOLDER_AFTER_MS, callTitle, elapsedSecs } from "./callTitle";
import { DialGrid } from "./Keypad";
import { ONLY_ON_PHONE, command, formatNumber, labelText, mmss, type CallEvent, type Line, type Who } from "./api";
import {
  AlarmFill,
  Ellipsis,
  KeypadFill,
  Merge,
  MessageFill,
  MicSlash,
  PauseFill,
  PersonAddFill,
  PersonFill,
  PhoneDown,
  PhoneFill,
  ScreenShareFill,
  Speaker,
  Swap,
  Translate,
  VideoFill,
} from "./icons";

/** The calls the phone reports, or one made up from the phase when it sent no list. */
export function linesOf(c: CallEvent): Line[] {
  if (c.calls?.length) return c.calls;
  if (c.phase === "ringing") return [{ idx: 1, dir: "in", state: "incoming", mpty: false, number: c.number ?? "", name: c.name }];
  if (c.phase === "in-call") {
    const state = c.setup === 2 ? "dialing" : c.setup === 3 ? "alerting" : "active";
    return [{ idx: 1, dir: state === "active" ? "in" : "out", state, mpty: false, number: c.number ?? "", name: c.name, since: c.since }];
  }
  return [];
}

export function callUp(c: CallEvent | null): boolean {
  return !!c && (c.phase === "ringing" || c.phase === "in-call");
}

// lookups are cached per number until the contacts change: a name that syncs in mid-call
// replaces the number in place
const lookups = new Map<string, Promise<Who | null>>();
const contactsSeen = new Set<() => void>();
let contactsListen: Promise<unknown> | null = null;
let contactsTimer = 0;
let contactsDirty = false;
const relook = () => {
  contactsTimer = 0;
  if (document.hidden) {
    contactsDirty = true;
    return;
  }
  contactsDirty = false;
  contactsSeen.forEach((g) => g());
};
function onContactsChanged(f: () => void) {
  // a sync sends changes in bursts: look up again once it settles, and not while hidden
  if (!contactsListen) {
    contactsListen = listen("contacts://changed", () => {
      lookups.clear();
      window.clearTimeout(contactsTimer);
      contactsTimer = window.setTimeout(relook, 150);
    });
    document.addEventListener("visibilitychange", () => contactsDirty && relook());
  }
  contactsSeen.add(f);
  return () => void contactsSeen.delete(f);
}

function useWho(number: string): Who | null {
  const [who, setWho] = useState<Who | null>(null);
  const [gen, setGen] = useState(0);
  const lastNumber = useRef("");
  useEffect(() => onContactsChanged(() => setGen((g) => g + 1)), []);
  useEffect(() => {
    const same = lastNumber.current === number;
    lastNumber.current = number;
    if (!number) {
      setWho(null);
      return;
    }
    let p = lookups.get(number);
    if (!p) {
      p = invoke<Who | null>("phone_lookup", { number }).catch(() => null);
      lookups.set(number, p);
    }
    let live = true;
    // a contacts change that finds no one keeps the name shown for the same number
    void p.then((w) => live && setWho((was) => w ?? (same ? was : null)));
    return () => {
      live = false;
    };
  }, [number, gen]);
  return who;
}

/**
 * When each line went active, keyed by the phone's call index only: a number or name arriving
 * later is the same call. The backend's start wins; one seen here is the fallback.
 */
function useTimers(lines: Line[]) {
  const seen = useRef(new Map<number, number>());
  // the running clock ticks on its own (`Clock`): the screen renders again only when a line's
  // start is first seen here
  const [, saw] = useState(0);
  useEffect(() => {
    const live = new Set<number>();
    let added = false;
    for (const l of lines) {
      live.add(l.idx);
      if ((l.state === "active" || l.state === "held") && !seen.current.has(l.idx)) {
        seen.current.set(l.idx, l.since ?? Date.now());
        added = true;
      }
    }
    for (const k of [...seen.current.keys()]) if (!live.has(k)) seen.current.delete(k);
    if (added) saw((n) => n + 1);
  }, [lines]);
  /** ms since the line went active, or null when it has not */
  const since = (l: Line): number | null => {
    if (l.state !== "active" && l.state !== "held") return null;
    return l.since ?? seen.current.get(l.idx) ?? null;
  };
  return {
    since,
    activeMs: (l: Line) => {
      const s = since(l);
      return s === null ? null : Math.max(0, Date.now() - s);
    },
  };
}

/** The call's running time, mm:ss: its text is set straight on the node each second, so the
 * call screen does not render again for it. */
function Clock({ since }: { since: number | null }) {
  const node = useRef<HTMLSpanElement>(null);
  useLayoutEffect(() => {
    const el = node.current;
    if (!el) return;
    const show = () => {
      el.textContent = mmss(since === null ? 0 : elapsedSecs(since, Date.now()));
    };
    show();
    if (since === null) return;
    let timer = 0;
    // on each whole second of the call, as counted from its start
    const next = () => {
      timer = window.setTimeout(() => {
        show();
        next();
      }, 1000 - ((Date.now() - since) % 1000) + 5);
    };
    next();
    return () => window.clearTimeout(timer);
  }, [since]);
  return <span ref={node} />;
}

function RoundButton({
  label,
  name,
  icon,
  onClick,
  disabled,
  tone,
  on,
  title,
  expanded,
  buttonRef,
}: {
  label: string;
  /** spoken name when it differs from the label under the button */
  name?: string;
  icon: ReactNode;
  onClick?: () => void;
  disabled?: boolean;
  tone?: "red" | "green";
  on?: boolean;
  title?: string;
  /** set for a button that opens a menu */
  expanded?: boolean;
  buttonRef?: Ref<HTMLButtonElement>;
}) {
  const tip = title ?? (disabled ? ONLY_ON_PHONE : undefined);
  // a label already under the button needs no tooltip saying the same
  const shown = tip && tip !== label && !expanded ? tip : undefined;
  return (
    <div className={`ph-cbtn ${tone ?? ""} ${on ? "on" : ""} ${disabled ? "off" : ""}`}>
      <Tooltip text={shown}>
      <button
        ref={buttonRef}
        onClick={onClick}
        disabled={disabled}
        aria-label={name ?? label}
        aria-description={tip && tip !== (name ?? label) ? tip : undefined}
        aria-haspopup={expanded === undefined ? undefined : "menu"}
        aria-expanded={expanded}
      >
        {icon}
      </button>
      </Tooltip>
      <span>{label}</span>
    </div>
  );
}

interface Props {
  call: CallEvent;
  onInfo: (number: string, who: Who | null) => void;
  onAddCall: () => void;
  /** another screen is open over the call */
  covered?: boolean;
}

export default function CallScreen({ call, onInfo, onAddCall, covered }: Props) {
  const lines = linesOf(call);
  const { since, activeMs } = useTimers(lines);
  const [keypad, setKeypad] = useState(false);
  const [tones, setTones] = useState("");
  // a pause of over 10 s between tones shows as a space
  const lastTone = useRef(0);
  const [more, setMore] = useState(false);
  const [busy, setBusy] = useState<string | null>(null);

  const incoming = lines.find((l) => l.state === "incoming");
  const waiting = lines.find((l) => l.state === "waiting");
  const active = lines.filter((l) => l.state === "active");
  const held = lines.filter((l) => l.state === "held");
  const outgoing = lines.find((l) => l.state === "dialing" || l.state === "alerting");
  const conference = active.length > 1 || active.some((l) => l.mpty);
  const main = active[0] ?? outgoing ?? held[0] ?? incoming ?? waiting ?? lines[0];
  const ringing = !!incoming && !active.length && !held.length && !outgoing;

  const number = main?.number ?? "";
  const who = useWho(number);
  const waitWho = useWho(waiting?.number ?? "");
  // the backend never sends the phone's own number as the other party. With no name or number
  // the screen keeps what it showed for this line, and says "Call" only past 2 s active
  const known = conference ? t("phone.call.conference") : who?.name || main?.name || (number ? formatNumber(number) : "");
  const mainMs = main ? activeMs(main) : null;
  const title = callTitle({
    conference,
    name: who?.name || main?.name || "",
    number: number ? formatNumber(number) : "",
    ringing,
    activeMs: mainMs,
  });
  const shownTitle = useRef<{ idx: number; text: string } | null>(null);
  if (title && main) shownTitle.current = { idx: main.idx, text: title };
  const name = title || (main && shownTitle.current?.idx === main.idx ? shownTitle.current.text : "");
  // the placeholder shows at 2 s exactly, not at the next timer tick
  const [, wake] = useState(0);
  useEffect(() => {
    if (name || mainMs === null || mainMs >= PLACEHOLDER_AFTER_MS) return;
    const timer = window.setTimeout(() => wake((n) => n + 1), PLACEHOLDER_AFTER_MS - mainMs);
    return () => window.clearTimeout(timer);
  }, [name, mainMs === null, main?.idx]);

  useEffect(() => {
    if (!active.length) setKeypad(false);
  }, [active.length]);
  // hiding the keypad clears the tones: showing it again starts empty
  useEffect(() => {
    if (!keypad) {
      setTones("");
      lastTone.current = 0;
    }
  }, [keypad]);
  // centred until the tones reach the sides, then pinned right with the oldest fading out left
  const tonesBox = useRef<HTMLDivElement>(null);
  const tonesText = useRef<HTMLSpanElement>(null);
  const [tonesFull, setTonesFull] = useState(false);
  useLayoutEffect(() => {
    const box = tonesBox.current;
    const text = tonesText.current;
    setTonesFull(!!box && !!text && text.scrollWidth > box.clientWidth);
  }, [tones]);
  useEffect(() => setMore(false), [call]);

  // the call takes the screen: focus goes in, and comes back when an overlay on top closes
  const root = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (!covered && !root.current?.contains(document.activeElement)) root.current?.focus({ preventScroll: true });
  }, [covered]);

  // the More menu: focus goes in on open, Escape or a click outside closes it
  const moreWrap = useRef<HTMLDivElement>(null);
  const moreBtn = useRef<HTMLButtonElement>(null);
  useEffect(() => {
    if (!more) return;
    moreWrap.current?.querySelector<HTMLButtonElement>(".ph-more-item:not(:disabled)")?.focus();
    const outside = (e: PointerEvent) => {
      if (!moreWrap.current?.contains(e.target as Node)) setMore(false);
    };
    const key = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      e.preventDefault();
      setMore(false);
      moreBtn.current?.focus();
    };
    document.addEventListener("pointerdown", outside);
    window.addEventListener("keydown", key);
    return () => {
      document.removeEventListener("pointerdown", outside);
      window.removeEventListener("keydown", key);
    };
  }, [more]);
  const menuKeys = (e: React.KeyboardEvent<HTMLDivElement>) => {
    if (e.key !== "ArrowDown" && e.key !== "ArrowUp" && e.key !== "Home" && e.key !== "End") return;
    e.preventDefault();
    const items = [...e.currentTarget.querySelectorAll<HTMLButtonElement>(".ph-more-item:not(:disabled)")];
    if (!items.length) return;
    const at = items.indexOf(document.activeElement as HTMLButtonElement);
    const to =
      e.key === "Home" ? 0 : e.key === "End" ? items.length - 1 : (at + (e.key === "ArrowDown" ? 1 : -1) + items.length) % items.length;
    items[to].focus();
  };

  const run = async (action: string, input?: string) => {
    setBusy(action);
    try {
      await command(action, input);
    } catch (e) {
      console.warn(action, e);
    } finally {
      setBusy(null);
    }
  };

  const status = (() => {
    if (!main) return "";
    if (ringing) return who?.name ? labelText(who.label) || t("phone.labels.mobile") : "";
    if (main.state === "dialing" || main.state === "alerting") return t("phone.call.calling");
    if (main.state === "held") return t("phone.call.onHold");
    return <Clock since={since(main)} />;
  })();

  // each tone goes out as its key goes down; the chain keeps them in the order pressed (two
  // invokes in flight could otherwise reach the phone row swapped). No wait for the phone's OK:
  // the backend sends each AT+VTS at once.
  const toneChain = useRef<Promise<unknown>>(Promise.resolve());
  const dtmf = (k: string) => {
    if (!/^[0-9*#]$/.test(k)) return;
    const now = Date.now();
    const gap = lastTone.current > 0 && now - lastTone.current > 10_000;
    lastTone.current = now;
    setTones((s) => (s + (gap && s ? " " : "") + k).slice(-200));
    toneChain.current = toneChain.current.then(() => command("dtmf", k)).catch((e) => console.warn("dtmf", e));
  };
  const dtmfRef = useRef(dtmf);
  dtmfRef.current = dtmf;

  // the PC keyboard plays tones too while the keypad is open
  useEffect(() => {
    if (!keypad || covered) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.ctrlKey || e.metaKey || e.altKey || e.repeat) return;
      if (!/^[0-9*#]$/.test(e.key)) return;
      e.preventDefault();
      dtmfRef.current(e.key);
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [keypad, covered]);

  const canSwap = active.length > 0 && held.length > 0;
  const canMerge = canSwap && call.canMerge !== false;
  const onHold = !active.length && held.length > 0;

  return (
    <div
      className={`ph-call ${ringing ? "ringing" : ""}`}
      ref={root}
      tabIndex={-1}
      role="dialog"
      aria-modal="true"
      aria-label={ringing ? t("phone.call.ariaIncoming", { name }) : known ? t("phone.call.ariaCall", { name: known }) : t("phone.call.ariaPlain")}
      inert={covered}
    >
      <div className="ph-call-bg">
        {who?.contactId && who.hasPhoto && <Avatar name="" contactId={who.contactId} hasPhoto size={10} className="ph-call-bgphoto" />}
      </div>

      {/* the other line: held, or a second call waiting */}
      {!ringing && (held.length > 0 && active.length > 0 ? held : []).map((l) => (
        <div className="ph-call-other" key={l.idx}>
          <span>{l.name || formatNumber(l.number) || t("phone.unknown")}</span>
          <span className="tag">{t("phone.call.hold")}</span>
        </div>
      ))}

      <div className={`ph-call-head ${keypad ? "keypad" : ""}`}>
        {/* the keypad keeps the name until a tone is sent, then shows the tones in its place */}
        {keypad && tones ? (
          <>
            <div className="ph-call-status" aria-hidden="true">{status}</div>
            <div className={`ph-call-tones ${tonesFull ? "full" : ""}`} ref={tonesBox}>
              <span ref={tonesText}>{tones}</span>
            </div>
          </>
        ) : (
          <>
            {ringing && (
              <div className="ph-call-avatar">
                <Avatar name={who?.name || main?.name || ""} contactId={who?.contactId} hasPhoto={who?.hasPhoto} size={96} />
              </div>
            )}
            <div className="ph-call-status" role="status" aria-live="polite" aria-atomic="true">
              {/* the running timer is not read out every second */}
              {main?.state === "active" ? <span aria-hidden="true">{status}</span> : status}
            </div>
            <div className="ph-call-name">{name}</div>
          </>
        )}
      </div>

      {waiting && active.length > 0 && (
        <div className="ph-call-waiting">
          <div className="who">
            <div className="name">{waitWho?.name || waiting.name || formatNumber(waiting.number) || t("phone.unknown")}</div>
            <div className="sub">{labelText(waitWho?.label) || t("phone.call.incomingCall")}</div>
          </div>
          <div className="ph-call-waiting-btns">
            <RoundButton label={t("phone.call.endAccept")} tone="red" icon={<PhoneDown size={30} />} onClick={() => run("end-accept")} />
            <RoundButton label={t("phone.call.decline")} icon={<PhoneDown size={28} />} onClick={() => run("reject-waiting")} />
            <RoundButton label={t("phone.call.holdAccept")} tone="green" icon={<PhoneFill size={28} />} onClick={() => run("accept-waiting")} />
          </div>
        </div>
      )}

      <div className="ph-call-spacer" />
      <p className="ph-call-audio-note">{t("phone.call.audioNote")}</p>

      {ringing ? (
        <div className="ph-call-incoming">
          <div className="ph-call-row small">
            <RoundButton label={t("phone.call.remindMe")} icon={<AlarmFill size={22} />} disabled />
            <RoundButton label={t("phone.call.message")} icon={<MessageFill size={22} />} disabled />
          </div>
          <div className="ph-call-row">
            <RoundButton label={t("phone.call.decline")} tone="red" icon={<PhoneDown size={36} />} onClick={() => run("reject")} disabled={busy === "reject"} title={t("phone.call.decline")} />
            <RoundButton label={t("phone.call.accept")} tone="green" icon={<PhoneFill size={34} />} onClick={() => run("answer")} disabled={busy === "answer"} title={t("phone.call.accept")} />
          </div>
        </div>
      ) : keypad ? (
        <div className="ph-call-keypad">
          <DialGrid onKey={dtmf} dark onPress />
          <div className="ph-call-kpbottom">
            <span />
            <RoundButton label="" name={t("phone.call.end")} tone="red" icon={<PhoneDown size={36} />} onClick={() => run("hangup")} title={t("phone.call.end")} />
            <button className="ph-call-hide" onClick={() => setKeypad(false)}>
              {t("phone.call.hideKeypad")}
            </button>
          </div>
        </div>
      ) : (
        <div className="ph-call-grid">
          {/* shown only: call audio stays on the iPhone, and this PC is never a route */}
          <RoundButton label={t("phone.call.speaker")} icon={<Speaker size={28} />} disabled title={t("phone.call.speakerTip")} />
          <RoundButton label={t("phone.call.facetime")} icon={<VideoFill size={28} />} disabled />
          <RoundButton label={t("phone.call.mute")} icon={<MicSlash size={28} />} disabled />
          <div className="ph-more-wrap" ref={moreWrap}>
            <RoundButton
              label={t("phone.call.more")}
              icon={<Ellipsis size={28} />}
              onClick={() => setMore((m) => !m)}
              on={more}
              title={t("phone.call.more")}
              expanded={more}
              buttonRef={moreBtn}
            />
            {more && (
              <div className="ph-more-menu" role="menu" aria-label={t("phone.call.more")} onKeyDown={menuKeys}>
                <MenuItem
                  tint="#0a9ff5"
                  icon={<PersonAddFill size={22} />}
                  label={t("phone.call.addPeople")}
                  onClick={() => (setMore(false), onAddCall())}
                  disabled={!active.length || held.length > 0}
                />
                <MenuItem
                  tint="#8e8e93"
                  icon={<PersonFill size={22} />}
                  label={t("phone.call.contactCard")}
                  onClick={() => (setMore(false), onInfo(number, who))}
                  disabled={conference || !number}
                />
                <div className="ph-more-sep" role="separator" />
                {onHold ? (
                  <MenuItem tint="#ff9500" icon={<PauseFill size={20} />} label={t("phone.call.resumeCall")} onClick={() => run("resume")} />
                ) : (
                  <MenuItem tint="#ff9500" icon={<PauseFill size={20} />} label={t("phone.call.holdCall")} onClick={() => run("hold")} disabled={!active.length} />
                )}
                {canSwap && <MenuItem tint="#636366" icon={<Swap size={20} />} label={t("phone.call.swapCalls")} onClick={() => run("swap")} />}
                {canSwap && <MenuItem tint="#30d158" icon={<Merge size={20} />} label={t("phone.call.mergeCalls")} onClick={() => run("merge")} disabled={!canMerge} />}
                <MenuItem record icon={null} label={t("phone.call.recording")} sub={t("phone.call.recordingSub")} disabled title={ONLY_ON_PHONE} />
                <MenuItem tint="#32ade6" icon={<Translate size={22} />} label={t("phone.call.liveTranslation")} sub={t("phone.call.liveTranslationSub")} disabled title={ONLY_ON_PHONE} />
                <MenuItem tint="#5e5ce6" icon={<ScreenShareFill size={20} />} label={t("phone.call.screenSharing")} sub={t("phone.call.screenSharingSub")} disabled title={ONLY_ON_PHONE} />
              </div>
            )}
          </div>
          <RoundButton label={t("phone.call.end")} tone="red" icon={<PhoneDown size={36} />} onClick={() => run("hangup")} title={t("phone.call.end")} />
          <RoundButton label={t("phone.call.keypad")} icon={<KeypadFill size={26} />} onClick={() => setKeypad(true)} disabled={!active.length} title={t("phone.call.keypad")} />
        </div>
      )}
    </div>
  );
}

function MenuItem({
  icon,
  label,
  sub,
  tint,
  record,
  onClick,
  disabled,
  title,
}: {
  icon: ReactNode;
  label: string;
  sub?: string;
  tint?: string;
  /** the record glyph: a red dot in a white ring */
  record?: boolean;
  onClick?: () => void;
  disabled?: boolean;
  title?: string;
}) {
  const item = (
    <button className="ph-more-item" role="menuitem" onClick={onClick} disabled={disabled} aria-description={title}>
      <span className={`ph-more-icon ${record ? "record" : ""}`} style={tint ? { background: tint } : undefined}>
        {icon}
      </span>
      <span className="ph-more-text">
        <span className="t">{label}</span>
        {sub && <span className="s">{sub}</span>}
      </span>
    </button>
  );
  return title ? (
    <Tooltip text={title} side="top" className="ph-tip-block">
      {item}
    </Tooltip>
  ) : (
    item
  );
}
