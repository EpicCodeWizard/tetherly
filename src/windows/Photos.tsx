import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import TitleBar from "../ui/TitleBar";
import Tooltip from "../ui/Tooltip";
import { Album, AlbumData, ended, fmt, Item, Progress, thumbs } from "./photos/data";
import Grid, { DEFAULT_LEVEL, LEVELS, useAlbum } from "./photos/Grid";
import Groups, { Group } from "./photos/Groups";
import Collections from "./photos/Collections";
import Viewer from "./photos/Viewer";
import UploadSheet, { NewAlbumSheet } from "./photos/Upload";
import {
  AspectIcon,
  ChevronLeft,
  Close,
  CollectionsIcon,
  Download,
  FolderIcon,
  LibraryIcon,
  Minus,
  Plus,
  Ring,
  Spinner,
  Check,
} from "./photos/icons";
import "./photos/photos.css";
import { t } from "../i18n/index.ts";
import type { Gate } from "../lib/types";

type Tab = "library" | "collections";
type LibView = "years" | "months" | "all";

const store = {
  get: (k: string, d: string) => localStorage.getItem(`photos.${k}`) ?? d,
  set: (k: string, v: string) => localStorage.setItem(`photos.${k}`, v),
};

/** Change notices, reconnects and failures all retry through whatever link is up now. */
// the gate listener already reloads on a reconnect; this only catches what it misses
const RETRY_MS = 15000;

function rangeText(first: number | null, last: number | null): string {
  if (first == null || last == null) return "";
  const a = new Date(Math.min(first, last));
  const b = new Date(Math.max(first, last));
  const sameYear = a.getFullYear() === b.getFullYear();
  const day = new Intl.DateTimeFormat(undefined, { month: "short", day: "numeric" });
  if (a.toDateString() === b.toDateString()) return fmt.shortDayYear(a);
  if (sameYear) return t("photos.range.sameYear", { from: day.format(a), to: day.format(b), year: b.getFullYear() });
  return t("photos.range.span", { from: fmt.monthShortYear(a), to: fmt.monthShortYear(b) });
}

function jobText(p: Progress): string {
  const verb = p.kind === "upload" ? t("photos.job.adding") : t("photos.job.downloading");
  const pos = t("photos.job.position", { n: Math.min(p.done + p.failed + 1, p.count), count: p.count });
  switch (p.state) {
    case "started":
      return p.kind === "upload" ? t("photos.job.preparing") : t("photos.job.starting");
    case "icloud":
      return t("photos.job.fromICloud", { verb, pos });
    case "moved":
      return t("photos.job.reconnecting");
    case "saving":
      return t("photos.job.savingOnIPhone", { pos });
    case "finished":
      if (p.failed) return t("photos.job.doneFailed", { done: p.done, failed: p.failed });
      return p.kind === "upload"
        ? t(p.count === 1 ? "photos.job.addedOne" : "photos.job.addedMany", { count: p.count })
        : t(p.done === 1 ? "photos.job.savedOne" : "photos.job.savedMany", { count: p.done });
    case "failed":
      return p.error ?? t("photos.job.stopped");
    case "cancelled":
      return t("photos.job.cancelled");
    default:
      return p.count > 1 ? t("photos.job.verbPosition", { verb, pos }) : verb;
  }
}

function jobFraction(p: Progress): number {
  if (ended(p)) return 1;
  const part = p.total ? Math.min(1, (p.bytes ?? 0) / p.total) : 0;
  return Math.min(1, (p.done + p.failed + (p.kind === "upload" ? part : part)) / Math.max(1, p.count));
}

export default function Photos() {
  useEffect(() => void invoke("ui_ready"), []);

  const [tab, setTab] = useState<Tab>(() => (store.get("tab", "library") as Tab));
  const [libView, setLibView] = useState<LibView>(() => store.get("view", "all") as LibView);
  const [level, setLevel] = useState(() => {
    const n = Number(store.get("zoomLevel", String(DEFAULT_LEVEL)));
    return n >= 0 && n < LEVELS.length ? n : DEFAULT_LEVEL;
  });
  const [aspect, setAspect] = useState(() => store.get("aspect", "0") === "1");
  const [albums, setAlbums] = useState<Album[]>([]);
  const [albumsErr, setAlbumsErr] = useState("");
  const [album, setAlbum] = useState<Album | null>(null);
  const [viewer, setViewer] = useState<{ data: AlbumData; index: number } | null>(null);
  const [selecting, setSelecting] = useState(false);
  const [selected, setSelected] = useState<Set<string>>(new Set());
  const [jobs, setJobs] = useState<Map<number, Progress>>(new Map());
  const [sheet, setSheet] = useState<string[] | null>(null);
  const [newAlbum, setNewAlbum] = useState(false);
  const [dragging, setDragging] = useState(false);
  const [range, setRange] = useState("");
  const [jump, setJump] = useState<{ index: number; n: number } | null>(null);
  const [monthFocus, setMonthFocus] = useState<string | null>(null);
  const [menu, setMenu] = useState(false);
  const [follow, setFollow] = useState<number | null>(null);
  const [selectingAll, setSelectingAll] = useState(false);

  const library = useMemo(() => new AlbumData(""), []);
  const albumId = album?.id ?? null;
  const albumData = useMemo(() => (albumId != null ? new AlbumData(albumId) : null), [albumId]);
  const active: AlbumData = tab === "collections" && albumData ? albumData : library;
  useAlbum(library);
  const [, bump] = useState(0);
  useEffect(() => {
    if (!albumData) return;
    albumData.ensure(0, 1);
    return albumData.subscribe(() => bump((n) => n + 1));
  }, [albumData]);

  useEffect(() => store.set("tab", tab), [tab]);
  useEffect(() => store.set("view", libView), [libView]);
  useEffect(() => store.set("zoomLevel", String(level)), [level]);
  useEffect(() => store.set("aspect", aspect ? "1" : "0"), [aspect]);

  const loadAlbums = useCallback(() => {
    invoke<Album[]>("photos_albums")
      .then((a) => {
        setAlbums(a);
        setAlbumsErr("");
        // keep the open album's title and count fresh
        setAlbum((cur) => (cur ? (a.find((x) => x.id === cur.id) ?? cur) : cur));
      })
      .catch((e) => setAlbumsErr(String(e)));
  }, []);

  const refresh = useCallback(() => {
    loadAlbums();
    library.invalidate();
    albumData?.invalidate();
    // nothing listed yet: no view is mounted to ask, so ask here
    if (library.total == null) library.ensure(0, 1);
    if (albumData && albumData.total == null) albumData.ensure(0, 1);
    thumbs.retry();
  }, [loadAlbums, library, albumData]);

  useEffect(() => {
    loadAlbums();
    library.ensure(0, 1);
  }, [loadAlbums, library]);

  // the phone's change notices, job progress, link changes, file drops
  const refreshRef = useRef(refresh);
  refreshRef.current = refresh;
  useEffect(() => {
    let gateKey: string | null = null;
    const offs = [
      listen<{ album_list?: boolean; reset?: boolean; albums?: string[] }>("photos://changed", () => refreshRef.current()),
      listen<Progress>("photos://progress", (ev) => {
        if (ev.payload.kind === "view") return;
        setJobs((m) => {
          const n = new Map(m);
          const old = n.get(ev.payload.job);
          n.set(ev.payload.job, { ...ev.payload, folder: ev.payload.folder ?? old?.folder });
          return n;
        });
        if (ev.payload.kind === "upload" && ev.payload.state === "finished") refreshRef.current();
      }),
      // a transport came or went: requests that failed get another try through the new one. Only
      // Photos' own gate counts; another feature's gate changing is no news here
      listen<Gate[]>("features://gate", (ev) => {
        const g = ev.payload.find((x) => x.feature === "photos");
        const key = g ? JSON.stringify([g.ready, g.allowed, g.link, g.transport]) : "";
        if (key === gateKey) return;
        gateKey = key;
        refreshRef.current();
      }),
      getCurrentWebview().onDragDropEvent((ev) => {
        const t = ev.payload.type;
        if (t === "enter" || t === "over") setDragging(true);
        else if (t === "leave") setDragging(false);
        else if (ev.payload.type === "drop") {
          const paths = ev.payload.paths;
          setDragging(false);
          if (paths.length) setSheet((s) => [...new Set([...(s ?? []), ...paths])]);
        }
      }),
    ];
    return () => {
      for (const o of offs) void o.then((f) => f());
    };
  }, []);

  // background retry while something could not reach the phone
  const failing = !!albumsErr || !!library.error || !!albumData?.error;
  useEffect(() => {
    if (!failing) return;
    const t = setInterval(() => refreshRef.current(), RETRY_MS);
    return () => clearInterval(t);
  }, [failing]);

  // finished jobs fade after a while
  useEffect(() => {
    const done = [...jobs.values()].filter(ended);
    if (!done.length) return;
    const t = setTimeout(() => {
      setJobs((m) => {
        const n = new Map(m);
        for (const p of done) n.delete(p.job);
        return n;
      });
    }, 8000);
    return () => clearTimeout(t);
  }, [jobs]);

  // the view options menu closes on a click anywhere else; it opens with focus on its first item
  const menuWrap = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (!menu) return;
    menuWrap.current?.querySelector<HTMLButtonElement>("[role^=menuitem]:not(:disabled)")?.focus({ preventScroll: true });
    const outside = (e: PointerEvent) => {
      if (!menuWrap.current?.contains(e.target as Node)) setMenu(false);
    };
    document.addEventListener("pointerdown", outside);
    return () => document.removeEventListener("pointerdown", outside);
  }, [menu]);

  // arrow keys inside the view options menu and the Years, Months, All control
  const menuKey = (e: React.KeyboardEvent<HTMLElement>) => {
    const items = [...e.currentTarget.querySelectorAll<HTMLButtonElement>("button:not(:disabled)")];
    const at = items.indexOf(document.activeElement as HTMLButtonElement);
    const step = e.key === "ArrowDown" ? 1 : e.key === "ArrowUp" ? -1 : 0;
    if (step) {
      e.preventDefault();
      items[(at + step + items.length) % items.length]?.focus();
    } else if (e.key === "Escape" || e.key === "Tab") {
      setMenu(false);
      if (e.key === "Escape") menuWrap.current?.querySelector<HTMLButtonElement>("[aria-haspopup]")?.focus();
    }
  };
  const segmentKey = (e: React.KeyboardEvent) => {
    const order: LibView[] = ["years", "months", "all"];
    const step = e.key === "ArrowRight" ? 1 : e.key === "ArrowLeft" ? -1 : 0;
    if (!step) return;
    e.preventDefault();
    const group = e.currentTarget as HTMLElement;
    setLibView(order[(order.indexOf(libView) + step + 3) % 3]);
    requestAnimationFrame(() => group.querySelector<HTMLButtonElement>('[aria-checked="true"]')?.focus());
  };

  const onRange = useCallback((a: number | null, b: number | null) => setRange(rangeText(a, b)), []);

  const openAlbum = (a: Album) => {
    setSelecting(false);
    setSelected(new Set());
    setRange("");
    if (a.kind === "library") {
      setTab("library");
      setLibView("all");
      setAlbum(null);
      return;
    }
    setAlbum(a);
  };

  const download = useCallback(async (ids: string[]) => {
    if (!ids.length) return;
    try {
      await invoke<number>("photos_download", { ids });
    } catch (e) {
      setAlbumsErr(String(e));
    }
  }, []);

  const favorite = useCallback(
    (it: Item) => {
      const on = !it.fav;
      const flip = (v: boolean) => {
        library.patch(it.id, (x) => (x.fav = v));
        albumData?.patch(it.id, (x) => (x.fav = v));
      };
      flip(on);
      invoke<boolean>("photos_favorite", { id: it.id, on })
        .then((v) => v !== on && flip(v))
        .catch((e) => {
          flip(!on);
          setAlbumsErr(String(e));
          setTimeout(() => setAlbumsErr(""), 4000);
        });
    },
    [library, albumData],
  );

  async function selectAll() {
    setSelectingAll(true);
    try {
      await active.loadAll();
      const ids = new Set<string>();
      for (let i = 0; i < (active.total ?? 0); i++) {
        const it = active.item(i);
        if (it) ids.add(it.id);
      }
      setSelected(ids);
    } catch {
      // the retry loop picks it up
    }
    setSelectingAll(false);
  }

  // window keys outside the viewer and sheets
  useEffect(() => {
    if (viewer || sheet || newAlbum) return;
    const key = (e: KeyboardEvent) => {
      if ((e.target as HTMLElement)?.closest?.("input, textarea")) return;
      const ctrl = e.ctrlKey || e.metaKey;
      if (e.key === "Escape") {
        if (menu) setMenu(false);
        else if (selecting) {
          setSelecting(false);
          setSelected(new Set());
        } else if (album && tab === "collections") setAlbum(null);
      } else if (ctrl && e.key.toLowerCase() === "a" && gridShown) {
        e.preventDefault();
        setSelecting(true);
        void selectAll();
      } else if (ctrl && (e.key === "=" || e.key === "+")) {
        setLevel((l) => Math.min(LEVELS.length - 1, l + 1));
      } else if (ctrl && e.key === "-") {
        setLevel((l) => Math.max(0, l - 1));
      }
    };
    window.addEventListener("keydown", key);
    return () => window.removeEventListener("keydown", key);
  });

  const inAlbum = tab === "collections" && album != null;
  const gridShown = (tab === "library" && libView === "all") || inAlbum;
  const title = inAlbum ? album!.title || t("photos.untitled") : tab === "collections" ? t("photos.collections") : t("photos.library");
  const count = active.total;
  const userAlbum = inAlbum && album!.kind === "user" ? album!.id : "";

  const pickGroup = (g: Group) => {
    if (libView === "years") {
      // the year's first month with photos
      const first = library.item(g.first)?.created;
      setMonthFocus(`${g.year}-${first ? new Date(first).getMonth() : 0}`);
      setLibView("months");
    } else {
      setLibView("all");
      setJump({ index: g.first, n: Date.now() });
    }
  };

  let body: React.ReactNode;
  const libErr = active.error && active.total == null;
  if (tab === "collections" && !album) {
    body = <Collections albums={albums} error={albumsErr} onOpen={openAlbum} onNewAlbum={() => setNewAlbum(true)} />;
  } else if (libErr) {
    body = (
      <div className="ph-empty">
        <p className="ph-empty-title">{t("photos.cantReach")}</p>
        <p className="ph-muted">{active.error}</p>
        <p className="ph-muted ph-retry">
          <Spinner size={13} /> {t("photos.tryingAgain")}
        </p>
      </div>
    );
  } else if (active.total === 0) {
    body = (
      <div className="ph-empty">
        <p className="ph-empty-title">{t("photos.empty")}</p>
        <button className="ph-btn-primary" onClick={() => setSheet([])}>
          {t("photos.addPhotos")}
        </button>
      </div>
    );
  } else if (active.total == null) {
    body = (
      <div className="ph-empty">
        <Spinner size={22} />
      </div>
    );
  } else if (gridShown) {
    body = (
      <Grid
        key={active.album}
        data={active}
        level={level}
        aspect={aspect}
        selecting={selecting}
        selected={selected}
        onSelected={setSelected}
        onOpen={(i) => setViewer({ data: active, index: i })}
        onLevel={setLevel}
        onRange={onRange}
        jump={jump}
        follow={follow}
      />
    );
  } else {
    body = <Groups key={libView} data={library} by={libView === "years" ? "year" : "month"} onPick={pickGroup} focus={libView === "months" ? monthFocus : null} onRange={onRange} />;
  }

  const live = [...jobs.values()].sort((a, b) => b.job - a.job).slice(0, 3);
  const subtitle =
    tab === "collections" && !album
      ? ""
      : selecting
        ? selected.size
          ? t("photos.selectedCount", { count: selected.size.toLocaleString() })
          : t("photos.selectItems")
        : [range, count != null && gridShown ? fmt.count(count) : ""].filter(Boolean).join(" · ");

  return (
    <div className={`photos-app${viewer ? " has-viewer" : ""}`}>
      <TitleBar className="ph-titlebar">
        <span className="ph-app-name">{t("photos.appName")}</span>
      </TitleBar>

      <main className={`ph-main${gridShown && (active.total ?? 0) > 0 ? " over-photos" : ""}`} inert={!!(viewer || sheet || newAlbum)}>
        <div className="ph-head">
          <div className="ph-head-left">
            {inAlbum && (
              <Tooltip text={t("photos.collections")} side="bottom">
                <button className="ph-glass ph-circle" onClick={() => setAlbum(null)} aria-label={t("common.back")}>
                  <ChevronLeft size={20} />
                </button>
              </Tooltip>
            )}
            <div className="ph-head-titles">
              <h1>{title}</h1>
              {subtitle && <p>{subtitle}</p>}
            </div>
          </div>
          <div className="ph-head-right">
            {!selecting && (
              <Tooltip text={t("photos.addPhotosAndVideos")} side="bottom">
                <button className="ph-glass ph-circle" onClick={() => setSheet([])} aria-label={t("photos.addPhotos")}>
                  <Plus size={18} />
                </button>
              </Tooltip>
            )}
            {gridShown && !selecting && (
              <div className="ph-menu-wrap" ref={menuWrap}>
                <Tooltip text={menu ? "" : t("photos.viewOptions")} side="bottom">
                  <button
                    className={`ph-glass ph-circle${menu ? " is-open" : ""}`}
                    onClick={() => setMenu((m) => !m)}
                    aria-label={t("photos.viewOptions")}
                    aria-haspopup="menu"
                    aria-expanded={menu}
                  >
                    <AspectIcon size={18} />
                  </button>
                </Tooltip>
                {menu && (
                  <div className="ph-menu ph-glass" role="menu" aria-label={t("photos.viewOptions")} onKeyDown={menuKey}>
                    <button role="menuitem" onClick={() => setLevel((l) => Math.min(LEVELS.length - 1, l + 1))} disabled={level >= LEVELS.length - 1}>
                      <span>{t("photos.zoomIn")}</span>
                      <Plus size={17} />
                    </button>
                    <button role="menuitem" onClick={() => setLevel((l) => Math.max(0, l - 1))} disabled={level <= 0}>
                      <span>{t("photos.zoomOut")}</span>
                      <Minus size={17} />
                    </button>
                    <hr />
                    <button role="menuitemcheckbox" aria-checked={aspect} onClick={() => setAspect((a) => !a)}>
                      <span className="ph-menu-check">{aspect && <Check size={15} />}</span>
                      <span>{t("photos.aspectGrid")}</span>
                      <AspectIcon size={17} />
                    </button>
                  </div>
                )}
              </div>
            )}
            {gridShown && (
              <button
                className={`ph-glass ph-capsule${selecting ? " is-on" : ""}`}
                onClick={() => {
                  setSelecting((s) => !s);
                  setSelected(new Set());
                }}
              >
                {selecting ? t("common.cancel") : t("photos.select")}
              </button>
            )}
          </div>
        </div>

        {/* after the header in tab order, as on screen; the header still paints on top (z-index) */}
        {body}

        <div className="ph-bottom">
          {/* always mounted, so screen readers hear jobs as they come and go */}
          <div className="ph-jobs" role="status" aria-live="polite">
            {live.map((p) => (
              <div key={p.job} className="ph-glass ph-job">
                <Ring value={jobFraction(p)} size={16} />
                <span>{jobText(p)}</span>
                {!ended(p) && (
                  <button aria-label={t("common.cancel")} onClick={() => void invoke("photos_cancel", { job: p.job })}>
                    <Close size={11} />
                  </button>
                )}
                {ended(p) && p.kind === "download" && p.folder && p.done > 0 && (
                  <button className="ph-job-link" onClick={() => void invoke("photos_reveal", { path: p.folder })}>
                    <FolderIcon size={15} /> {t("photos.show")}
                  </button>
                )}
              </div>
            ))}
          </div>

          {selecting ? (
            <div className="ph-bar-row">
              <div className="ph-glass ph-pill ph-select-bar">
                <Tooltip text={selected.size ? t("photos.downloadToPc") : ""}>
                  <button disabled={!selected.size} onClick={() => void download([...selected])} aria-label={t("photos.download")}>
                    <Download size={21} />
                  </button>
                </Tooltip>
                <span>{selected.size
                    ? t(selected.size === 1 ? "photos.itemSelectedOne" : "photos.itemSelectedMany", { count: selected.size.toLocaleString() })
                    : t("photos.selectItems")}</span>
                <button
                  className="ph-text-btn"
                  onClick={() => (selected.size ? setSelected(new Set()) : void selectAll())}
                  aria-label={selectingAll ? t("photos.selectingAll") : undefined}
                  aria-busy={selectingAll || undefined}
                >
                  {selectingAll ? <Spinner size={14} /> : selected.size ? t("photos.deselectAll") : t("photos.selectAll")}
                </button>
              </div>
            </div>
          ) : (
            <div className="ph-bar-row">
              <nav className="ph-glass ph-tabs" aria-label={t("photos.appName")}>
                <button
                  className={tab === "library" ? "is-on" : ""}
                  aria-current={tab === "library" ? "page" : undefined}
                  onClick={() => {
                    if (tab === "library" && libView !== "all") setLibView("all");
                    setTab("library");
                  }}
                >
                  <LibraryIcon size={24} />
                  <span>{t("photos.library")}</span>
                </button>
                <button className={tab === "collections" ? "is-on" : ""} aria-current={tab === "collections" ? "page" : undefined} onClick={() => setTab("collections")}>
                  <CollectionsIcon size={24} />
                  <span>{t("photos.collections")}</span>
                </button>
              </nav>
              {tab === "library" && (
                <div className="ph-glass ph-segment" role="radiogroup" aria-label={t("photos.libraryView")} onKeyDown={segmentKey}>
                  {(["years", "months", "all"] as LibView[]).map((v) => (
                    <button
                      key={v}
                      role="radio"
                      aria-checked={libView === v}
                      tabIndex={libView === v ? 0 : -1}
                      className={libView === v ? "is-on" : ""}
                      onClick={() => setLibView(v)}
                    >
                      {v === "years" ? t("photos.years") : v === "months" ? t("photos.months") : t("photos.all")}
                    </button>
                  ))}
                </div>
              )}
              <span className="ph-bar-spacer" />
              {gridShown && (
                <div className="ph-glass ph-pill ph-zoom">
                  <Tooltip text={t("photos.zoomOutTip")}>
                    <button onClick={() => setLevel((l) => Math.max(0, l - 1))} disabled={level <= 0} aria-label={t("photos.zoomOut")}>
                      <Minus size={17} />
                    </button>
                  </Tooltip>
                  <Tooltip text={t("photos.zoomInTip")}>
                    <button onClick={() => setLevel((l) => Math.min(LEVELS.length - 1, l + 1))} disabled={level >= LEVELS.length - 1} aria-label={t("photos.zoomIn")}>
                      <Plus size={17} />
                    </button>
                  </Tooltip>
                </div>
              )}
            </div>
          )}
        </div>

        {albumsErr && library.total != null && (
          <div className="ph-glass ph-toast" role="alert">
            {albumsErr}
          </div>
        )}
      </main>

      {viewer && (
        <Viewer
          data={viewer.data}
          index={viewer.index}
          onIndex={(i) => setViewer((v) => (v ? { ...v, index: i } : v))}
          onClose={() => {
            setFollow(viewer.index);
            setViewer(null);
          }}
          onDownload={(ids) => void download(ids)}
          onFavorite={favorite}
        />
      )}

      {sheet && (
        <UploadSheet
          albums={albums}
          target={userAlbum}
          paths={sheet}
          onPaths={setSheet}
          onClose={() => setSheet(null)}
          onStarted={() => setSheet(null)}
          onAlbumCreated={loadAlbums}
        />
      )}
      {newAlbum && <NewAlbumSheet onClose={() => setNewAlbum(false)} onCreated={loadAlbums} />}

      {dragging && !sheet && (
        <div className="ph-dropzone">
          <div className="ph-glass">{t("photos.dropToAdd", { target: userAlbum ? album!.title : t("photos.dropLibrary") })}</div>
        </div>
      )}
    </div>
  );
}
