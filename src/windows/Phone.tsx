import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import TitleBar from "../ui/TitleBar";
import CallScreen, { callUp } from "./phone/CallScreen";
import ContactCard, { type CardTarget } from "./phone/ContactCard";
import Keypad from "./phone/Keypad";
import { Contacts, Favorites, Recents, type ContactRow } from "./phone/Lists";
import { passWheel } from "./phone/virtual";
import { CALLS_NEED_BT, ROW, command, forgetPhotos, formatNumber, type CallEvent, type Favorite, type Page, type Recent } from "./phone/api";
import type { Feature, Gate } from "../lib/types";
import { ClockFill, KeypadFill, PersonCircleFill, StarFill } from "./phone/icons";
import { t } from "../i18n";
import "./phone/phone.css";

type Tab = "favorites" | "recents" | "contacts" | "keypad";
const TABS: { id: Tab; label: string; icon: typeof StarFill }[] = [
  { id: "favorites", label: t("phone.tabs.favorites"), icon: StarFill },
  { id: "recents", label: t("phone.tabs.recents"), icon: ClockFill },
  { id: "contacts", label: t("phone.tabs.contacts"), icon: PersonCircleFill },
  { id: "keypad", label: t("phone.tabs.keypad"), icon: KeypadFill },
];

interface BatchItem {
  id: string;
  kind: string;
  json: string;
}

const TAB_KEY = "phone.tab";
const NOTICE_MS = 4000;
/** The Phone card's feature (featuregate.rs). */
const PHONE_FEATURE = "phone-calls";
/** The contact card's back label when it opens over a call; also marks that card. */
const CALL_BACK = t("phone.call.backLabel");

/**
 * Calls (keypad, recents, favorites, dialing) need the phone on Bluetooth; over the cable or
 * Wi-Fi alone the window is contacts only. False until the gate is known, so nothing dials early.
 */
function useCalls(): boolean {
  const [calls, setCalls] = useState(false);
  useEffect(() => {
    let alive = true;
    const take = (g: Gate | undefined) => g && alive && setCalls(g.phone_bt);
    const off = listen<Gate[]>("features://gate", (ev) => take(ev.payload.find((g) => g.feature === PHONE_FEATURE)));
    void off
      .then(() => invoke<Feature[]>("list_features"))
      .then((list) => take(list.find((f) => f.feature === PHONE_FEATURE)?.link))
      .catch(() => {});
    return () => {
      alive = false;
      void off.then((f) => f());
    };
  }, []);
  return calls;
}

async function allContacts(query: string): Promise<{ rows: ContactRow[]; state: string | null }> {
  const rows: ContactRow[] = [];
  let state: string | null = null;
  for (let offset = 0; offset < 20000; ) {
    const p = await invoke<Page>("contacts_list", { query, offset, limit: 500 });
    rows.push(...(p.items as ContactRow[]));
    if (p.count === 0)
      state = p.state.message ?? (p.state.phase === "syncing" ? t("phone.notice.syncingContacts") : t("phone.notice.syncContacts"));
    offset += p.items.length;
    if (!p.items.length || offset >= p.total) break;
  }
  return { rows, state };
}

export default function Phone() {
  const calls = useCalls();
  const callsRef = useRef(calls);
  callsRef.current = calls;
  const [tab, setTab] = useState<Tab>(() => (localStorage.getItem(TAB_KEY) as Tab) || "recents");
  const [favorites, setFavorites] = useState<Favorite[]>([]);
  const [recents, setRecents] = useState<Recent[]>([]);
  const [pbapError, setPbapError] = useState<string | null>(null);
  const [contacts, setContacts] = useState<ContactRow[]>([]);
  const [contactsNote, setContactsNote] = useState<string | null>(null);
  const [query, setQuery] = useState("");
  const [call, setCall] = useState<CallEvent | null>(null);
  const [card, setCard] = useState<{ target: CardTarget; back: string } | null>(null);
  const [addCall, setAddCall] = useState(false);
  const [notice, setNotice] = useState<string | null>(null);
  // why the calls row did not start; shown only while calls are on
  const [startErr, setStartErr] = useState<string | null>(null);
  const [prefill, setPrefill] = useState<string | null>(null);
  const [typed, setTyped] = useState("");
  const [addTyped, setAddTyped] = useState("");
  // Add Call picks from the keypad or the contacts
  const [addFrom, setAddFrom] = useState<"keypad" | "contacts">("keypad");
  const queryRef = useRef(query);
  queryRef.current = query;
  const scroller = useRef<HTMLDivElement>(null);
  // the keypad page holds still
  const wheelList = useCallback((e: React.WheelEvent) => {
    if (!scroller.current?.classList.contains("fixed")) passWheel(e, scroller.current);
  }, []);

  useEffect(() => void invoke("ui_ready"), []);
  useEffect(() => localStorage.setItem(TAB_KEY, tab), [tab]);

  // contacts stream in batches: each batch reloads the list, and only the newest load shows
  const loadSeq = useRef(0);
  const loadContacts = useCallback(async () => {
    const seq = ++loadSeq.current;
    try {
      const { rows, state } = await allContacts(queryRef.current.trim());
      if (seq !== loadSeq.current) return;
      setContacts(rows);
      setContactsNote(state);
    } catch {
      // the contacts store is unavailable; keep what is shown
    }
  }, []);

  // contacts://changed while the window is hidden only marks the store dirty
  const winHidden = useRef(false);
  const contactsDirty = useRef(false);
  const contactsTimer = useRef(0);
  const reloadStore = useCallback(() => {
    contactsDirty.current = false;
    void loadContacts();
    void invoke<Favorite[]>("phone_favorites").then(setFavorites).catch(() => {});
    void invoke<Recent[]>("phone_recents").then(setRecents).catch(() => {});
  }, [loadContacts]);

  // cache first, then the phone
  useEffect(() => {
    void invoke<Favorite[]>("phone_favorites").then(setFavorites).catch(() => {});
    void invoke<Recent[]>("phone_recents").then(setRecents).catch(() => {});
    void invoke<CallEvent | null>("phone_call_state").then((c) => c && setCall(c)).catch(() => {});
    void invoke<{ phone: string | null; contacts: string | null }>("phone_start")
      .then((r) => setStartErr(r.phone ? t("phone.notice.startError", { error: r.phone }) : null))
      .catch(() => {});
    // the window opening pulls from the phone itself (uiwin.rs); phone://changed brings it
  }, []);

  // tel: and callto: links (src-tauri/src/telurl.rs): fill the keypad, never dial; without
  // Bluetooth there is no keypad, so it shows contacts with a note
  useEffect(() => {
    const take = (n: string | null | undefined) => {
      const v = (n ?? "").replace(/[^\d+*#]/g, "");
      if (v) setPrefill(v);
    };
    void invoke<string | null>("phone_take_prefill").then(take).catch(() => {});
    const un = listen<{ number: string }>("phone://prefill", (ev) => take(ev.payload.number));
    return () => void un.then((f) => f());
  }, []);
  useEffect(() => {
    if (!prefill) return;
    setPrefill(null);
    setCard(null);
    if (calls) {
      setTyped(() => prefill);
      setTab("keypad");
    } else {
      setNotice(t("phone.notice.notDialed", { reason: CALLS_NEED_BT, number: formatNumber(prefill) }));
    }
  }, [prefill, calls]);

  useEffect(() => {
    const timer = window.setTimeout(loadContacts, query ? 90 : 0);
    return () => window.clearTimeout(timer);
  }, [query, loadContacts]);

  useEffect(() => {
    const un = [
      listen<BatchItem[]>("feature-batch", (ev) => {
        for (const it of ev.payload) {
          if (it.id !== ROW || it.kind !== "call") continue;
          try {
            setCall(JSON.parse(it.json) as CallEvent);
          } catch {
            // not a call event
          }
        }
      }),
      listen<{ favorites?: Favorite[]; recents?: Recent[]; error?: string }>("phone://changed", (ev) => {
        if (ev.payload.favorites) setFavorites(ev.payload.favorites);
        if (ev.payload.recents) setRecents(ev.payload.recents);
        setPbapError(ev.payload.error ?? null);
      }),
      listen<{ upserted?: string[]; photos?: string[]; reset?: boolean }>("contacts://changed", (ev) => {
        if (ev.payload.reset) forgetPhotos();
        else forgetPhotos([...(ev.payload.upserted ?? []), ...(ev.payload.photos ?? [])]);
        // hidden: reload when shown; visible: once a burst of changes settles
        window.clearTimeout(contactsTimer.current);
        if (document.hidden || winHidden.current) contactsDirty.current = true;
        else contactsTimer.current = window.setTimeout(reloadStore, 150);
      }),
    ];
    const vis = () => {
      if (!document.hidden && !winHidden.current && contactsDirty.current) reloadStore();
    };
    document.addEventListener("visibilitychange", vis);
    return () => {
      un.forEach((p) => void p.then((f) => f()));
      document.removeEventListener("visibilitychange", vis);
      window.clearTimeout(contactsTimer.current);
    };
  }, [reloadStore]);

  // a call event means the Hands-Free link carries it: the call screen does not wait for the
  // Bluetooth gate, which can lag or blink while the link reconnects
  const live = callUp(call);
  useEffect(() => {
    if (!live) setAddCall(false);
  }, [live]);

  const place = useCallback(async (action: "dial" | "redial", n?: string) => {
    if (!callsRef.current) {
      setNotice(CALLS_NEED_BT);
      return;
    }
    try {
      await command(action, n);
      setNotice(null);
      setAddCall(false);
      setAddTyped("");
      // a contact card opened over the call has done its job
      setCard((c) => (c?.back === CALL_BACK ? null : c));
    } catch (e) {
      setNotice(String(e));
    }
  }, []);
  // the window is only hidden on close (uiwin.rs): the next opening starts clean
  useEffect(() => {
    const off = listen("ui://hidden", () => {
      winHidden.current = true;
      setCard(null);
      setAddCall(false);
      setAddTyped("");
      setNotice(null);
    });
    // shown again: the backend restarted the rows (uiwin.rs); show their state and the store
    const shown = listen("ui://shown", () => {
      winHidden.current = false;
      void invoke<{ phone: string | null; contacts: string | null }>("phone_start")
        .then((r) => setStartErr(r.phone ? t("phone.notice.startError", { error: r.phone }) : null))
        .catch(() => {});
      if (contactsDirty.current) reloadStore();
      else void loadContacts();
    });
    return () => {
      void off.then((f) => f());
      void shown.then((f) => f());
    };
  }, [loadContacts, reloadStore]);

  const dial = useCallback(
    (number: string) => {
      const n = number.replace(/[^\d+*#,;]/g, "");
      if (n) void place("dial", n);
    },
    [place],
  );
  // the newest Recents row, when it is an outgoing call, redials with AT+BLDN
  const redial = useCallback(() => void place("redial"), [place]);

  const lastDialed = recents.find((r) => r.kind === "dialed" && r.number)?.number ?? null;
  // contacts only without Bluetooth; the chosen tab comes back with it
  const shown: Tab = calls ? tab : "contacts";
  const tabLabel = TABS.find((x) => x.id === shown)?.label ?? "";
  const shownNotice = notice ?? (calls ? startErr : null);

  // the contacts page opening or closing is a pull trigger (phonewin.rs), in the background
  // the tab the user picked: a Bluetooth gate change alone is no page opening
  const onContacts = tab === "contacts";
  const contactsSeen = useRef<boolean | null>(null);
  useEffect(() => {
    if (contactsSeen.current !== null && contactsSeen.current !== onContacts) {
      void invoke("phone_refresh", { which: "all" }).catch(() => {});
    }
    contactsSeen.current = onContacts;
  }, [onContacts]);

  // the notice clears itself; a click or Enter clears it sooner
  useEffect(() => {
    if (!shownNotice) return;
    const timer = window.setTimeout(() => {
      setNotice(null);
      setStartErr(null);
    }, NOTICE_MS);
    return () => window.clearTimeout(timer);
  }, [shownNotice]);

  const open = useCallback((target: CardTarget) => setCard({ target, back: tabLabel }), [tabLabel]);
  const openContact = useCallback(
    (c: ContactRow) => open({ contactId: c.id, hasPhoto: c.has_photo, name: c.name, number: c.phone ?? "", label: "" }),
    [open],
  );

  // arrow keys move between tabs, as in any tab list
  const tabKeys = (e: React.KeyboardEvent<HTMLElement>) => {
    const at = TABS.findIndex((x) => x.id === tab);
    const to =
      e.key === "ArrowRight" ? (at + 1) % TABS.length
      : e.key === "ArrowLeft" ? (at - 1 + TABS.length) % TABS.length
      : e.key === "Home" ? 0
      : e.key === "End" ? TABS.length - 1
      : -1;
    if (to < 0) return;
    e.preventDefault();
    setTab(TABS[to].id);
    e.currentTarget.querySelectorAll<HTMLButtonElement>("[role=tab]")[to]?.focus();
  };

  // each page keeps its own scroll position: scrolling Recents leaves Contacts where it was
  const page = card ? "card" : shown;
  const scrollAt = useRef<Record<string, number>>({});
  useLayoutEffect(() => {
    const el = scroller.current;
    if (!el) return;
    el.scrollTop = scrollAt.current[page] ?? 0;
    const keep = () => {
      scrollAt.current[page] = el.scrollTop;
    };
    el.addEventListener("scroll", keep, { passive: true });
    return () => el.removeEventListener("scroll", keep);
  }, [page]);

  let body;
  if (card) {
    body = <ContactCard target={card.target} back={card.back} onBack={() => setCard(null)} onCall={calls ? dial : undefined} />;
  } else if (shown === "favorites") {
    body = <Favorites items={favorites} error={pbapError} onCall={dial} onInfo={open} />;
  } else if (shown === "recents") {
    body = <Recents items={recents} error={pbapError} onCall={dial} onRedial={redial} onInfo={open} />;
  } else if (shown === "contacts") {
    body = (
      <Contacts
        items={contacts}
        query={query}
        onQuery={setQuery}
        state={contactsNote}
        onOpen={openContact}
        note={calls ? null : CALLS_NEED_BT}
      />
    );
  } else {
    body = (
      <Keypad
        lastDialed={lastDialed}
        onCall={dial}
        active={!live && !card}
        typed={typed}
        setTyped={setTyped}
        onOpenContact={(m) => {
          // the contact's card, in Contacts: Back returns to the contact list
          setTab("contacts");
          setCard({ target: { contactId: m.id, hasPhoto: m.hasPhoto, name: m.name, number: m.number, label: m.label }, back: t("phone.tabs.contacts") });
        }}
      />
    );
  }

  return (
    <div className={`ph-app ${live ? "in-call" : ""} ${card ? "on-card" : ""}`}>
      <TitleBar className="ph-titlebar" noMaximize>
        <span className="ph-titlebar-text">{t("phone.title")}</span>
      </TitleBar>
      <main className="ph-main">
        <div ref={scroller} className={`ph-scroll ${shown === "keypad" && !card ? "fixed" : ""}`} inert={live}>
          {body}
        </div>
        {shownNotice && !live && (
          <div
            className="ph-notice"
            role="status"
            tabIndex={0}
            aria-description={t("phone.notice.dismiss")}
            onWheel={wheelList}
            onClick={() => {
              setNotice(null);
              setStartErr(null);
            }}
            onKeyDown={(e) => {
              if (e.key === "Enter" || e.key === " " || e.key === "Escape") {
                e.preventDefault();
                e.stopPropagation();
                setNotice(null);
                setStartErr(null);
              }
            }}
          >
            {shownNotice}
          </div>
        )}
        {!card && calls && (
          <nav className="ph-tabbar" role="tablist" aria-label={t("phone.title")} onKeyDown={tabKeys} onWheel={wheelList} inert={live}>
            {TABS.map(({ id, label, icon: Icon }) => (
              <button
                key={id}
                role="tab"
                aria-selected={tab === id}
                tabIndex={tab === id ? 0 : -1}
                className={tab === id ? "sel" : ""}
                onClick={() => setTab(id)}
              >
                <Icon size={28} />
                <span>{label}</span>
              </button>
            ))}
          </nav>
        )}
        {live && call && (
          <CallScreen call={call} covered={addCall || card?.back === CALL_BACK} onAddCall={() => setAddCall(true)} onInfo={(number, who) => setCard({ target: { contactId: who?.contactId ?? null, hasPhoto: who?.hasPhoto ?? false, name: who?.name ?? "", number, label: who?.label ?? "" }, back: CALL_BACK })} />
        )}
        {live && addCall && (
          <div className="ph-overlay">
            <div className="ph-nav">
              <div className="ph-nav-side" />
              <div className="ph-nav-center">
                <div className="ph-segmented" role="tablist" aria-label={t("phone.call.addPeople")}>
                  {(["keypad", "contacts"] as const).map((k) => (
                    <button key={k} className={addFrom === k ? "sel" : ""} role="tab" aria-selected={addFrom === k} tabIndex={addFrom === k ? 0 : -1} onClick={() => setAddFrom(k)}>
                      {t(k === "keypad" ? "phone.tabs.keypad" : "phone.tabs.contacts")}
                    </button>
                  ))}
                </div>
              </div>
              <div className="ph-nav-side right">
                <button className="ph-glass-pill" onClick={() => setAddCall(false)}>
                  {t("common.cancel")}
                </button>
              </div>
            </div>
            {addFrom === "keypad" ? (
              <Keypad lastDialed={null} onCall={dial} active typed={addTyped} setTyped={setAddTyped} />
            ) : (
              <div className="ph-scroll">
                <Contacts
                  items={contacts}
                  query={query}
                  onQuery={setQuery}
                  state={contactsNote}
                  onOpen={(c) => setCard({ target: { contactId: c.id, hasPhoto: c.has_photo, name: c.name, number: c.phone ?? "", label: "" }, back: CALL_BACK })}
                  note={null}
                />
              </div>
            )}
          </div>
        )}
        {live && card && card.back === CALL_BACK && (
          <div className="ph-overlay">
            <ContactCard target={card.target} back={CALL_BACK} onBack={() => setCard(null)} onCall={dial} />
          </div>
        )}
      </main>
    </div>
  );
}
