import { memo, useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

// src-tauri/src/features/contacts.rs (contacts_windows::api)
interface SyncState {
  phase: "offline" | "syncing" | "live" | "error";
  message: string | null;
  transport: string | null;
  photos_pending: boolean;
}

interface Summary {
  id: string;
  name: string;
  organization: string;
  phone: string | null;
  email: string | null;
  has_photo: boolean;
}

interface Page {
  total: number;
  offset: number;
  items: Summary[];
  count: number;
  state: SyncState;
}

interface LabeledValue {
  label: string;
  value: string;
}

interface Address {
  label: string;
  street: string;
  city: string;
  state: string;
  postal_code: string;
  country: string;
}

interface Contact {
  id: string;
  name: string;
  nickname: string;
  organization: string;
  department: string;
  job_title: string;
  phones: LabeledValue[];
  emails: LabeledValue[];
  addresses: Address[];
  birthday: string | null;
  note: string | null;
  has_photo: boolean;
}

interface Change {
  upserted: string[];
  deleted: string[];
  photos: string[];
  reset: boolean;
  total: number;
  state: SyncState;
}

const PAGE = 100;

function stateText(s: SyncState, count: number): string {
  const via = s.transport ? ` over ${s.transport}` : "";
  switch (s.phase) {
    case "live":
      return s.photos_pending ? `${count} contacts${via}, loading photos` : `${count} contacts${via}, up to date`;
    case "syncing":
      return `Syncing${via}, ${count} so far`;
    default:
      return s.message ? `${count} saved. ${s.message}` : `${count} saved. Start Contacts to sync.`;
  }
}

function initials(name: string): string {
  const parts = name.split(/\s+/).filter(Boolean);
  return ((parts[0]?.[0] ?? "") + (parts.length > 1 ? parts[parts.length - 1][0] : "")).toUpperCase() || "?";
}

function birthdayText(b: string): string {
  const [y, m, d] = b.startsWith("--") ? ["", ...b.slice(2).split("-")] : b.split("-");
  const date = new Date(2000, Number(m) - 1, Number(d));
  const md = date.toLocaleDateString(undefined, { month: "long", day: "numeric" });
  return y ? `${md}, ${y}` : md;
}

function addressText(a: Address): string {
  return [a.street, [a.postal_code, a.city].filter(Boolean).join(" "), a.state, a.country].filter(Boolean).join(", ");
}

// thumbnails are read once per id and version; a change bumps the version
const photoCache = new Map<string, string | null>();

const Avatar = memo(function Avatar({ id, name, hasPhoto, version, big }: { id: string; name: string; hasPhoto: boolean; version: number; big?: boolean }) {
  const key = `${id}#${version}`;
  const [url, setUrl] = useState<string | null>(hasPhoto ? (photoCache.get(key) ?? null) : null);
  useEffect(() => {
    if (!hasPhoto) {
      setUrl(null);
      return;
    }
    if (photoCache.has(key)) {
      setUrl(photoCache.get(key) ?? null);
      return;
    }
    let alive = true;
    invoke<string | null>("contacts_photo", { id })
      .then((u) => {
        photoCache.set(key, u);
        if (alive) setUrl(u);
      })
      .catch(() => {});
    return () => {
      alive = false;
    };
  }, [id, key, hasPhoto]);
  return (
    <span className={big ? "ct-avatar big" : "ct-avatar"}>
      {url ? <img src={url} alt="" /> : initials(name)}
    </span>
  );
});

function Detail({ c, version, onError }: { c: Contact; version: number; onError: (e: string) => void }) {
  const [calling, setCalling] = useState("");

  // the phone calls row dials through the iPhone over Hands-Free
  async function call(number: string) {
    onError("");
    setCalling(number);
    try {
      await invoke("run_action", { id: "phone", action: "dial", input: number });
    } catch (e) {
      onError(`Could not call: ${String(e)}. Start Phone call control first.`);
    } finally {
      setCalling("");
    }
  }

  const sub = [c.job_title, c.department, c.name === c.organization ? "" : c.organization].filter(Boolean).join(", ");
  return (
    <div className="ct-detail">
      <div className="ct-detail-head">
        <Avatar id={c.id} name={c.name} hasPhoto={c.has_photo} version={version} big />
        <div>
          <div className="ct-detail-name">{c.name || "No name"}</div>
          {c.nickname && <div className="note">{c.nickname}</div>}
          {sub && <div className="note">{sub}</div>}
        </div>
      </div>
      <dl className="info-grid">
        {c.phones.map((p, i) => (
          <div className="ct-line" key={`t${i}`}>
            <dt>{p.label || "Phone"}</dt>
            <dd>{p.value}</dd>
            <button disabled={calling !== ""} onClick={() => void call(p.value)}>
              {calling === p.value ? "Calling" : "Call"}
            </button>
          </div>
        ))}
        {c.emails.map((e, i) => (
          <div className="ct-line" key={`e${i}`}>
            <dt>{e.label || "Email"}</dt>
            <dd>{e.value}</dd>
          </div>
        ))}
        {c.addresses.map((a, i) => (
          <div className="ct-line" key={`a${i}`}>
            <dt>{a.label || "Address"}</dt>
            <dd>{addressText(a)}</dd>
          </div>
        ))}
        {c.birthday && (
          <div className="ct-line">
            <dt>Birthday</dt>
            <dd>{birthdayText(c.birthday)}</dd>
          </div>
        )}
        {c.note && (
          <div className="ct-line">
            <dt>Notes</dt>
            <dd className="ct-note">{c.note}</dd>
          </div>
        )}
      </dl>
    </div>
  );
}

export default function ContactsPanel() {
  const [query, setQuery] = useState("");
  const [items, setItems] = useState<Summary[]>([]);
  const [total, setTotal] = useState(0);
  const [count, setCount] = useState(0);
  const [state, setState] = useState<SyncState | null>(null);
  const [selected, setSelected] = useState<Contact | null>(null);
  const [versions, setVersions] = useState<Record<string, number>>({});
  const [err, setErr] = useState("");
  // what is loaded, for reloads after a change
  const shown = useRef({ query: "", limit: PAGE });
  const selectedId = useRef<string | null>(null);
  const seq = useRef(0);

  const load = useCallback(async (q: string, limit: number) => {
    const n = ++seq.current;
    try {
      const p = await invoke<Page>("contacts_list", { query: q, offset: 0, limit });
      if (n !== seq.current) return;
      shown.current = { query: q, limit };
      setItems(p.items);
      setTotal(p.total);
      setCount(p.count);
      setState(p.state);
    } catch (e) {
      setErr(String(e));
    }
  }, []);

  const open = useCallback(async (id: string | null) => {
    selectedId.current = id;
    if (!id) {
      setSelected(null);
      return;
    }
    try {
      const c = await invoke<Contact | null>("contacts_get", { id });
      if (selectedId.current === id) setSelected(c);
    } catch (e) {
      setErr(String(e));
    }
  }, []);

  // search as you type, a beat after the last key; the first page and a cleared box at once
  const typed = useRef(false);
  useEffect(() => {
    const q = query.trim();
    if (!typed.current || !q) {
      typed.current = true;
      void load(q, PAGE);
      return;
    }
    const t = setTimeout(() => void load(q, PAGE), 120);
    return () => clearTimeout(t);
  }, [query, load]);

  useEffect(() => {
    let timer: ReturnType<typeof setTimeout> | undefined;
    let pendingReset = false;
    let pendingIds: string[] = [];
    const off = listen<Change>("contacts://changed", (ev) => {
      const c = ev.payload;
      if (c.reset) photoCache.clear();
      const touched = [...c.photos, ...c.upserted, ...c.deleted];
      if (c.reset || touched.length) {
        setVersions((v) => {
          const next = { ...v };
          for (const id of touched) next[id] = (next[id] ?? 0) + 1;
          return next;
        });
      }
      if (c.state) setState(c.state);
      // batches arrive in bursts while syncing: the first change reloads at once, the rest of
      // the burst once it is 150 ms quiet
      const reload = (reset: boolean, ids: string[]) => {
        void load(shown.current.query, shown.current.limit);
        const id = selectedId.current;
        if (id && (reset || ids.includes(id))) void open(id);
      };
      if (timer === undefined) {
        reload(c.reset, touched);
        timer = setTimeout(() => (timer = undefined), 150);
        return;
      }
      pendingReset = pendingReset || c.reset;
      pendingIds.push(...touched);
      clearTimeout(timer);
      timer = setTimeout(() => {
        timer = undefined;
        const [r, ids] = [pendingReset, pendingIds];
        pendingReset = false;
        pendingIds = [];
        reload(r, ids);
      }, 150);
    });
    return () => {
      clearTimeout(timer);
      void off.then((f) => f());
    };
  }, [load, open]);

  return (
    <div className="contacts">
      <div className="ph-bar">
        <input
          className="ct-search"
          placeholder="Search names, numbers, email"
          value={query}
          onChange={(e) => setQuery(e.target.value)}
        />
        {state && <span className="note">{stateText(state, count)}</span>}
      </div>
      <div className="ct-body">
        <div className="ct-list">
          {items.map((s) => (
            <button
              key={s.id}
              className={selected?.id === s.id ? "ct-item selected" : "ct-item"}
              onClick={() => void open(selected?.id === s.id ? null : s.id)}
            >
              <Avatar id={s.id} name={s.name} hasPhoto={s.has_photo} version={versions[s.id] ?? 0} />
              <span className="ct-text">
                <span className="ct-name">{s.name || "No name"}</span>
                <span className="note">{[s.phone, s.email, s.name === s.organization ? "" : s.organization].filter(Boolean).join("  ")}</span>
              </span>
            </button>
          ))}
          {items.length === 0 && (
            <div className="note ct-empty">{query.trim() ? "No matches." : "No contacts yet."}</div>
          )}
          {items.length < total && (
            <button className="ct-more" onClick={() => void load(shown.current.query, shown.current.limit + PAGE)}>
              Show more ({total - items.length})
            </button>
          )}
        </div>
        {selected && <Detail c={selected} version={versions[selected.id] ?? 0} onError={setErr} />}
      </div>
      {err && <div className="err">{err}</div>}
    </div>
  );
}
