import { memo, useEffect, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from "react";
import Tooltip from "../../ui/Tooltip";
import { t } from "../../i18n";
import Avatar from "./Avatar";
import type { CardTarget } from "./ContactCard";
import { ONLY_ON_PHONE, formatNumber, labelText, whenText, type Favorite, type Recent } from "./api";
import { passWheel, useSpan } from "./virtual";
import { ArrowDownLeft, ArrowUpRight, Info, Magnifier, PhoneFill, Plus, XmarkCircleFill } from "./icons";

/** height of the sticky .ph-nav bar */
const NAV_H = 54;
const CONTACT_H = 60;
const RECENT_H = 74;
const HEAD_H = 36;
const INDEX = [..."ABCDEFGHIJKLMNOPQRSTUVWXYZ", "#"];

export interface ContactRow {
  id: string;
  name: string;
  family_name?: string;
  section?: string;
  organization: string;
  phone: string | null;
  has_photo: boolean;
}

/**
 * iOS 26 navigation: a bar with the glass controls, then the large title. Once the page scrolls
 * the bar takes a blurred material; once the large title has gone under it, the title shows
 * small and centred in the bar. Observers, not scroll handlers, flip both.
 */
function Header({ title, left, center, right, children }: { title: string; left?: ReactNode; center?: ReactNode; right?: ReactNode; children?: ReactNode }) {
  const edge = useRef<HTMLDivElement>(null);
  const big = useRef<HTMLHeadingElement>(null);
  const [scrolled, setScrolled] = useState(false);
  const [collapsed, setCollapsed] = useState(false);
  useLayoutEffect(() => {
    const box = edge.current?.closest<HTMLElement>(".ph-scroll");
    if (!box || !edge.current || !big.current) return;
    const a = new IntersectionObserver(([e]) => setScrolled(!e.isIntersecting), { root: box });
    const b = new IntersectionObserver(([e]) => setCollapsed(!e.isIntersecting), { root: box, rootMargin: `-${NAV_H}px 0px 0px 0px` });
    a.observe(edge.current);
    b.observe(big.current);
    return () => {
      a.disconnect();
      b.disconnect();
    };
  }, []);
  return (
    <>
      <div className="ph-edge" ref={edge} aria-hidden="true" />
      <div className={`ph-nav${scrolled ? " scrolled" : ""}${collapsed ? " collapsed" : ""}`}>
        <div className="ph-nav-side">{left}</div>
        <div className="ph-nav-center">
          {center ?? (
            <span className="ph-nav-title" aria-hidden="true">
              {title}
            </span>
          )}
        </div>
        <div className="ph-nav-side right">{right}</div>
      </div>
      <h1 className="ph-large-title" ref={big}>
        {title}
      </h1>
      {children}
    </>
  );
}

const EditPill = () => (
  <Tooltip text={ONLY_ON_PHONE} side="bottom">
    <button className="ph-glass-pill" disabled aria-description={ONLY_ON_PHONE}>
      {t("phone.edit")}
    </button>
  </Tooltip>
);

/** A glass circle that only works on the iPhone. */
const PhoneOnlyCircle = ({ label, children }: { label: string; children: ReactNode }) => (
  <Tooltip text={ONLY_ON_PHONE} side="bottom">
    <button className="ph-glass-circle" disabled aria-label={label} aria-description={ONLY_ON_PHONE}>
      {children}
    </button>
  </Tooltip>
);

/** Rows are divs (they hold an info button), so Enter and Space press them by hand. */
function press(run: () => void) {
  return {
    role: "button",
    tabIndex: 0,
    onClick: run,
    onKeyDown: (e: React.KeyboardEvent) => {
      if (e.target !== e.currentTarget || (e.key !== "Enter" && e.key !== " ")) return;
      e.preventDefault();
      run();
    },
  } as const;
}

function Empty({ title, note }: { title: string; note?: string | null }) {
  return (
    <div className="ph-empty">
      <div className="t">{title}</div>
      {note && <div className="n">{note}</div>}
    </div>
  );
}

const FavRow = memo(function FavRow({ f, onCall, onInfo }: { f: Favorite; onCall: (n: string) => void; onInfo: (target: CardTarget) => void }) {
  return (
    <div className="ph-row fav" {...press(() => onCall(f.number))} aria-description={t("phone.callNumber", { number: formatNumber(f.number) })}>
      <Avatar name={f.name} contactId={f.contactId} hasPhoto={f.hasPhoto} size={44} />
      <div className="ph-row-main">
        <div className="ph-row-title">{f.name}</div>
        <div className="ph-row-sub">
          <PhoneFill size={13} /> {labelText(f.label) || t("phone.labels.phone")}
        </div>
      </div>
      <InfoButton onClick={() => onInfo({ contactId: f.contactId, hasPhoto: f.hasPhoto, name: f.name, number: f.number, label: f.label })} />
    </div>
  );
});

export function Favorites({ items, error, onCall, onInfo }: { items: Favorite[]; error: string | null; onCall: (n: string) => void; onInfo: (target: CardTarget) => void }) {
  return (
    <div className="ph-page">
      <Header
        title={t("phone.favorites.title")}
        left={<EditPill />}
        right={
          <PhoneOnlyCircle label={t("phone.favorites.add")}>
            <Plus size={22} />
          </PhoneOnlyCircle>
        }
      />
      {items.length === 0 ? (
        <Empty title={t("phone.favorites.empty")} note={error} />
      ) : (
        <div className="ph-list">
          {items.map((f, i) => (
            <FavRow key={i} f={f} onCall={onCall} onInfo={onInfo} />
          ))}
        </div>
      )}
    </div>
  );
}

function InfoButton({ onClick, glass }: { onClick: () => void; glass?: boolean }) {
  return (
    <Tooltip text={t("phone.details")}>
      <button
        className={`ph-info ${glass ? "glass" : ""}`}
        aria-label={t("phone.details")}
        onClick={(e) => {
          e.stopPropagation();
          onClick();
        }}
      >
        <Info size={24} />
      </button>
    </Tooltip>
  );
}

const RecentRow = memo(function RecentRow({ r, y, last, onCall, onInfo }: { r: Recent; y: number; last: boolean; onCall: (n: string) => void; onInfo: (target: CardTarget) => void }) {
  const title = r.name || (r.number ? formatNumber(r.number) : t("phone.unknown"));
  return (
    <div
      className={`ph-row recent ph-vrow${last ? " last" : ""}`}
      style={{ top: y }}
      {...press(() => r.number && onCall(r.number))}
      aria-disabled={!r.number || undefined}
      aria-description={r.number ? t("phone.callNumber", { number: formatNumber(r.number) }) : undefined}
    >
      <Avatar name={r.name} contactId={r.contactId} hasPhoto={r.hasPhoto} size={50} />
      <div className="ph-row-main">
        <div className={`ph-row-title ${r.kind === "missed" ? "missed" : ""}`}>
          {title}
          {r.count > 1 && <span className="count"> ({r.count})</span>}
        </div>
        <div className="ph-row-sub">
          {r.kind === "dialed" ? <ArrowUpRight size={14} /> : <ArrowDownLeft size={14} />}
          <span className="sr-only">{r.kind === "dialed" ? t("phone.recents.outgoing") : t("phone.recents.incoming")}</span>
          {labelText(r.label) || (r.name ? t("phone.labels.phone") : t("phone.labels.unknown"))}
        </div>
      </div>
      <span className="ph-row-when">{whenText(r.at)}</span>
      <InfoButton
        glass
        onClick={() =>
          onInfo({
            contactId: r.contactId,
            hasPhoto: r.hasPhoto,
            name: r.name,
            number: r.number,
            label: r.label,
            calls: { kind: r.kind, times: r.times },
          })
        }
      />
    </div>
  );
});

export function Recents({ items, error, onCall, onRedial, onInfo }: { items: Recent[]; error: string | null; onCall: (n: string) => void; onRedial: () => void; onInfo: (target: CardTarget) => void }) {
  const [missed, setMissed] = useState(false);
  const shown = useMemo(() => (missed ? items.filter((r) => r.kind === "missed") : items), [items, missed]);
  const list = useRef<HTMLDivElement>(null);
  const span = useSpan(list, shown.length === 0);
  const i0 = Math.max(0, Math.floor(span.from / RECENT_H));
  const i1 = Math.min(shown.length, Math.ceil(span.to / RECENT_H));
  const rows = [];
  for (let i = i0; i < i1; i++) {
    // the topmost entry, if it is the last outgoing call, is what AT+BLDN redials
    const r = shown[i];
    const viaRedial = r === items[0] && r.kind === "dialed";
    rows.push(<RecentRow key={i} r={r} y={i * RECENT_H} last={i === shown.length - 1} onCall={viaRedial ? onRedial : onCall} onInfo={onInfo} />);
  }
  return (
    <div className="ph-page">
      <Header
        title={t("phone.recents.title")}
        center={
          <div
            className="ph-segmented"
            role="tablist"
            aria-label={t("phone.recents.filterAria")}
            onKeyDown={(e) => {
              if (e.key !== "ArrowLeft" && e.key !== "ArrowRight") return;
              e.preventDefault();
              setMissed(!missed);
              e.currentTarget.querySelectorAll<HTMLButtonElement>("[role=tab]")[missed ? 0 : 1]?.focus();
            }}
          >
            <button className={!missed ? "sel" : ""} onClick={() => setMissed(false)} role="tab" aria-selected={!missed} tabIndex={missed ? -1 : 0}>
              {t("phone.recents.all")}
            </button>
            <button className={missed ? "sel" : ""} onClick={() => setMissed(true)} role="tab" aria-selected={missed} tabIndex={missed ? 0 : -1}>
              {t("phone.recents.missed")}
            </button>
          </div>
        }
        left={<EditPill />}
      />
      {shown.length === 0 ? (
        <Empty title={missed ? t("phone.recents.emptyMissed") : t("phone.recents.empty")} note={error} />
      ) : (
        <div className="ph-list recents ph-vlist" ref={list} style={{ height: shown.length * RECENT_H }}>
          {rows}
        </div>
      )}
    </div>
  );
}

export function SearchField({ value, onChange }: { value: string; onChange: (v: string) => void }) {
  return (
    <label className="ph-search">
      <Magnifier size={17} />
      <input
        type="search"
        value={value}
        onChange={(e) => onChange(e.target.value)}
        placeholder={t("phone.contacts.search")}
        aria-label={t("phone.contacts.searchAria")}
        autoComplete="off"
        spellCheck={false}
      />
      {value && (
        <button className="clear" onClick={() => onChange("")} aria-label={t("phone.contacts.clear")}>
          <XmarkCircleFill size={18} />
        </button>
      )}
    </label>
  );
}

function boldFamily(c: ContactRow): ReactNode {
  const f = c.family_name;
  if (!f) return <b>{c.name}</b>;
  const i = c.name.lastIndexOf(f);
  if (i < 0) return c.name;
  return (
    <>
      {c.name.slice(0, i)}
      <b>{f}</b>
      {c.name.slice(i + f.length)}
    </>
  );
}

const collator = new Intl.Collator(undefined, { sensitivity: "base", numeric: true });

/** What a contact sorts by, as on iOS: family name then given name, else the whole name (companies, single names). */
function sortName(c: ContactRow): string {
  const f = c.family_name?.trim();
  if (!f) return c.name.trim();
  const i = c.name.lastIndexOf(f);
  const given = i < 0 ? "" : (c.name.slice(0, i) + c.name.slice(i + f.length)).replace(/\s+/g, " ").trim();
  return given ? `${f} ${given}` : f;
}

/** A to Z by the sort name's first letter, accents folded (Å under A); anything else under #. */
function letterOf(key: string): string {
  const ch = key.normalize("NFD").replace(/\p{M}/gu, "").charAt(0).toUpperCase();
  return ch >= "A" && ch <= "Z" ? ch : "#";
}

interface Section {
  key: string;
  rows: ContactRow[];
  top: number;
  height: number;
}

const ContactItem = memo(function ContactItem({ c, y, last, onOpen }: { c: ContactRow; y: number; last: boolean; onOpen: (c: ContactRow) => void }) {
  return (
    <div className={`ph-row contact ph-vrow${last ? " last" : ""}`} style={{ top: y }} {...press(() => onOpen(c))}>
      <Avatar name={c.name} contactId={c.id} hasPhoto={c.has_photo} size={40} />
      <div className="ph-row-main">
        <div className="ph-row-title plain">{boldFamily(c)}</div>
      </div>
    </div>
  );
});

export function Contacts({
  items,
  query,
  onQuery,
  state,
  onOpen,
  note,
}: {
  items: ContactRow[];
  query: string;
  onQuery: (q: string) => void;
  state: string | null;
  onOpen: (c: ContactRow) => void;
  /** A small line under the search field (contacts only: calls and sync need Bluetooth). */
  note?: string | null;
}) {
  const list = useRef<HTMLDivElement>(null);
  const heads = !query;
  const { sections, height } = useMemo(() => {
    const keyed = items.map((c) => {
      const name = sortName(c);
      return { c, name, letter: letterOf(name) };
    });
    // A to Z, then #; inside a letter by family name, then given name
    keyed.sort((a, b) => (a.letter === "#") !== (b.letter === "#") ? (a.letter === "#" ? 1 : -1) : collator.compare(a.name, b.name) || collator.compare(a.c.name, b.c.name) || (a.c.id < b.c.id ? -1 : 1));
    const out: Section[] = [];
    let top = 0;
    const head = heads ? HEAD_H : 0;
    for (const k of keyed) {
      const key = heads ? k.letter : "";
      let s = out[out.length - 1];
      if (!s || s.key !== key) {
        if (s) top += s.height;
        s = { key, rows: [], top, height: head };
        out.push(s);
      }
      s.rows.push(k.c);
      s.height += CONTACT_H;
    }
    const last = out[out.length - 1];
    return { sections: out, height: last ? last.top + last.height : 0 };
  }, [items, heads]);
  const span = useSpan(list, `${items.length === 0}|${state}`);

  const scroller = () => list.current?.closest<HTMLElement>(".ph-scroll") ?? null;
  const jump = (letter: string) => {
    const box = scroller();
    const el = list.current;
    if (!box || !el) return;
    // the letter's section, else the next one after it, else the end
    const at = INDEX.indexOf(letter);
    const s = sections.find((x) => INDEX.indexOf(x.key) >= at) ?? sections[sections.length - 1];
    if (!s) return;
    const listTop = el.getBoundingClientRect().top - box.getBoundingClientRect().top + box.scrollTop;
    // the section's header lands right under the sticky bar
    box.scrollTo({ top: listTop + s.top - NAV_H });
  };
  // dragging along the index scrubs through the letters, as on the phone
  const scrub = useRef<string | null>(null);
  const scrubAt = (e: React.PointerEvent<HTMLElement>) => {
    const r = e.currentTarget.getBoundingClientRect();
    const i = Math.max(0, Math.min(INDEX.length - 1, Math.floor(((e.clientY - r.top) / r.height) * INDEX.length)));
    if (scrub.current === INDEX[i]) return;
    scrub.current = INDEX[i];
    jump(INDEX[i]);
  };

  // a new search starts at the top; coming back to the tab keeps its place (Phone.tsx)
  const lastQuery = useRef(query);
  useEffect(() => {
    if (lastQuery.current === query) return;
    lastQuery.current = query;
    list.current?.closest(".ph-scroll")?.scrollTo({ top: 0 });
  }, [query]);

  const body = [];
  for (const s of sections) {
    const visible = s.top < span.to && s.top + s.height > span.from;
    const head = heads ? HEAD_H : 0;
    const rows = [];
    if (visible) {
      const r0 = Math.max(0, Math.floor((span.from - s.top - head) / CONTACT_H));
      const r1 = Math.min(s.rows.length, Math.ceil((span.to - s.top - head) / CONTACT_H));
      for (let i = r0; i < r1; i++) {
        const c = s.rows[i];
        rows.push(<ContactItem key={c.id} c={c} y={head + i * CONTACT_H} last={i === s.rows.length - 1} onOpen={onOpen} />);
      }
    }
    body.push(
      <section key={s.key} className="ph-sec" style={{ height: s.height }} aria-label={heads ? s.key : undefined}>
        {visible && heads && (
          <div className="ph-section-head" aria-hidden="true">
            {s.key}
          </div>
        )}
        {rows}
      </section>,
    );
  }

  return (
    <div className="ph-page">
      <Header
        title={t("phone.contacts.title")}
        right={
          <PhoneOnlyCircle label={t("phone.contacts.add")}>
            <Plus size={22} />
          </PhoneOnlyCircle>
        }
      >
        <SearchField value={query} onChange={onQuery} />
      </Header>
      {note && (
        <p className="ph-limit" role="note">
          {note}
        </p>
      )}
      {items.length === 0 ? (
        <Empty title={query ? t("phone.contacts.noResults") : t("phone.contacts.noContacts")} note={query ? t("phone.contacts.noResultsFor", { query }) : state} />
      ) : (
        <>
          <div className="ph-list contacts ph-vlist" ref={list} style={{ height }}>
            {body}
          </div>
          <div className="ph-count">
            {items.length === 1 ? t("phone.contacts.countOne", { count: items.length }) : t("phone.contacts.countMany", { count: items.length })}
          </div>
        </>
      )}
      {heads && sections.length > 1 && (
        <nav
          className="ph-index"
          aria-label={t("phone.contacts.sectionIndex")}
          onWheel={(e) => passWheel(e, scroller())}
          onPointerDown={(e) => {
            if (e.button !== 0) return;
            e.currentTarget.setPointerCapture(e.pointerId);
            scrub.current = null;
            scrubAt(e);
          }}
          onPointerMove={(e) => {
            if (e.currentTarget.hasPointerCapture(e.pointerId)) scrubAt(e);
          }}
        >
          {INDEX.map((k) => (
            <button key={k} aria-label={t("phone.contacts.jumpTo", { letter: k })} onClick={(e) => e.detail === 0 && jump(k)}>
              {k}
            </button>
          ))}
        </nav>
      )}
    </div>
  );
}
