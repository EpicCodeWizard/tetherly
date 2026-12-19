import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { Album } from "./data";
import { Check, Close, Plus, Spinner, Upload as UploadIcon } from "./icons";
import Tooltip from "../../ui/Tooltip";
import { t } from "../../i18n/index.ts";

const NEW = "\u0000new";

interface Props {
  albums: Album[];
  /** the album open behind the sheet, when it is one of the user's */
  target: string;
  paths: string[];
  onPaths(p: string[]): void;
  onClose(): void;
  onStarted(job: number): void;
  onAlbumCreated(): void;
}

const name = (p: string) => p.split(/[\\/]/).pop() ?? p;

/** Focus goes into the dialog when it opens and back where it was when it closes. */
function useDialogFocus(ref: React.RefObject<HTMLElement | null>, first?: React.RefObject<HTMLElement | null>) {
  // read during the first render, before the window behind turns inert and drops focus
  const [from] = useState(() => document.activeElement as HTMLElement | null);
  useEffect(() => {
    (first?.current ?? ref.current)?.focus({ preventScroll: true });
    return () => {
      if (from?.isConnected) from.focus({ preventScroll: true });
    };
  }, [ref, first, from]);
}

/** "Add to Photos": files from the picker or a drop, into the library or an album. */
export default function UploadSheet({ albums, target, paths, onPaths, onClose, onStarted, onAlbumCreated }: Props) {
  const [album, setAlbum] = useState(target);
  const [title, setTitle] = useState("");
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState("");
  const titleRef = useRef<HTMLInputElement>(null);
  const dialogRef = useRef<HTMLDivElement>(null);
  useDialogFocus(dialogRef);
  const user = albums.filter((a) => a.kind === "user");
  const options = [
    { id: "", name: t("photos.library"), note: t("photos.recents") },
    ...user.map((a) => ({ id: a.id, name: a.title || t("photos.untitled"), note: a.count.toLocaleString() })),
    { id: NEW, name: t("photos.newAlbum"), note: "" },
  ];
  // arrows move the choice, as in a radio group
  const radioKey = (e: React.KeyboardEvent<HTMLElement>) => {
    if ((e.target as HTMLElement).tagName === "INPUT") return;
    const step = e.key === "ArrowDown" || e.key === "ArrowRight" ? 1 : e.key === "ArrowUp" || e.key === "ArrowLeft" ? -1 : 0;
    if (!step) return;
    e.preventDefault();
    const at = options.findIndex((o) => o.id === album);
    const o = options[(at + step + options.length) % options.length];
    setAlbum(o.id);
    const group = e.currentTarget;
    requestAnimationFrame(() => group.querySelector<HTMLButtonElement>('[aria-checked="true"]')?.focus());
  };

  useEffect(() => {
    if (album === NEW) titleRef.current?.focus();
  }, [album]);

  useEffect(() => {
    const key = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.stopPropagation();
        onClose();
      }
    };
    window.addEventListener("keydown", key, true);
    return () => window.removeEventListener("keydown", key, true);
  }, [onClose]);

  async function pick() {
    setErr("");
    try {
      const got = await invoke<string[]>("photos_pick");
      if (got.length) onPaths([...new Set([...paths, ...got])]);
    } catch (e) {
      setErr(String(e));
    }
  }

  async function start() {
    setErr("");
    setBusy(true);
    try {
      let id = album;
      if (album === NEW) {
        const made = await invoke<{ id: string }>("photos_create_album", { title });
        id = made.id;
        onAlbumCreated();
      }
      const job = await invoke<number>("photos_upload", { paths, album: id || null });
      onStarted(job);
    } catch (e) {
      setErr(String(e));
      setBusy(false);
    }
  }

  const ready = paths.length > 0 && !busy && (album !== NEW || title.trim().length > 0);

  return (
    <div className="ph-scrim" onPointerDown={(e) => e.target === e.currentTarget && onClose()}>
      <div className="ph-sheet" role="dialog" aria-modal="true" aria-label={t("photos.upload.title")} ref={dialogRef} tabIndex={-1}>
        <header className="ph-sheet-head">
          <Tooltip text={t("photos.upload.cancelTip")} side="bottom">
            <button className="ph-glass ph-circle ph-small" onClick={onClose} aria-label={t("common.cancel")}>
              <Close size={14} />
            </button>
          </Tooltip>
          <h2>{t("photos.upload.title")}</h2>
          <button className="ph-btn-primary" disabled={!ready} onClick={() => void start()} aria-label={busy ? t("photos.job.adding") : undefined} aria-busy={busy || undefined}>
            {busy ? <Spinner size={14} /> : t("photos.upload.add")}
          </button>
        </header>

        <button className="ph-drop" onClick={() => void pick()}>
          <UploadIcon size={26} />
          {paths.length ? (
            <>
              <strong>
                {t(paths.length === 1 ? "photos.upload.fileOne" : "photos.upload.fileMany", { count: paths.length })}
              </strong>
              <span className="ph-muted">{t("photos.upload.chooseMore")}</span>
            </>
          ) : (
            <>
              <strong>{t("photos.upload.choose")}</strong>
              <span className="ph-muted">{t("photos.upload.orDrop")}</span>
            </>
          )}
        </button>

        {paths.length > 0 && (
          <ul className="ph-files">
            {paths.slice(0, 200).map((p) => (
              <li key={p}>
                <Tooltip text={p} className="ph-file-name">
                  <span tabIndex={-1}>{name(p)}</span>
                </Tooltip>
                <button aria-label={t("photos.upload.remove", { name: name(p) })} onClick={() => onPaths(paths.filter((x) => x !== p))}>
                  <Close size={11} />
                </button>
              </li>
            ))}
            {paths.length > 200 && <li className="ph-muted">{t("photos.upload.andMore", { n: paths.length - 200 })}</li>}
          </ul>
        )}

        <div className="ph-group">
          <p className="ph-group-title">{t("photos.upload.addTo")}</p>
          <div className="ph-list" role="radiogroup" aria-label={t("photos.upload.addTo")} onKeyDown={radioKey}>
            {options.map((o) => (
              <button
                key={o.id}
                type="button"
                className="ph-row ph-choice"
                role="radio"
                aria-checked={album === o.id}
                tabIndex={album === o.id ? 0 : -1}
                onClick={() => setAlbum(o.id)}
              >
                {o.id === NEW && <Plus size={15} />}
                <span>{o.name}</span>
                {o.note && <span className="ph-muted">{o.note}</span>}
                <span className="ph-choice-mark">{album === o.id && <Check size={16} />}</span>
              </button>
            ))}
            {album === NEW && (
              <div className="ph-row ph-field-row">
                <input
                  ref={titleRef}
                  className="ph-input"
                  placeholder={t("photos.upload.albumName")}
                  aria-label={t("photos.upload.newAlbumName")}
                  value={title}
                  maxLength={120}
                  onChange={(e) => setTitle(e.target.value)}
                  onKeyDown={(e) => e.key === "Enter" && ready && void start()}
                />
                {title && (
                  <button type="button" className="ph-input-clear" aria-label={t("photos.upload.clearName")} onClick={() => setTitle("")}>
                    <Close size={9} />
                  </button>
                )}
              </div>
            )}
          </div>
          <p className="ph-muted ph-hint">{t("photos.upload.liveHint")}</p>
        </div>
        {err && (
          <p className="ph-err" role="alert">
            {err}
          </p>
        )}
      </div>
    </div>
  );
}

/** A name for a new album on its own (Collections, "New Album"). */
export function NewAlbumSheet({ onClose, onCreated }: { onClose(): void; onCreated(): void }) {
  const [title, setTitle] = useState("");
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState("");
  const dialogRef = useRef<HTMLDivElement>(null);
  const inputRef = useRef<HTMLInputElement>(null);
  useDialogFocus(dialogRef, inputRef);
  async function make() {
    setBusy(true);
    setErr("");
    try {
      await invoke("photos_create_album", { title });
      onCreated();
      onClose();
    } catch (e) {
      setErr(String(e));
      setBusy(false);
    }
  }
  return (
    <div className="ph-scrim" onPointerDown={(e) => e.target === e.currentTarget && onClose()}>
      <div
        className="ph-alert"
        role="dialog"
        aria-modal="true"
        aria-label={t("photos.newAlbum")}
        ref={dialogRef}
        tabIndex={-1}
        onKeyDown={(e) => {
          if (e.key === "Escape") onClose();
        }}
      >
        <h3>{t("photos.newAlbum")}</h3>
        <p className="ph-muted">{t("photos.upload.enterName")}</p>
        <input
          ref={inputRef}
          className="ph-input"
          placeholder={t("photos.upload.titlePlaceholder")}
          aria-label={t("photos.upload.albumTitle")}
          value={title}
          maxLength={120}
          onChange={(e) => setTitle(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter" && title.trim() && !busy) void make();
          }}
        />
        {err && (
          <p className="ph-err" role="alert">
            {err}
          </p>
        )}
        <div className="ph-alert-buttons">
          <button onClick={onClose}>{t("common.cancel")}</button>
          <button className="strong" disabled={!title.trim() || busy} onClick={() => void make()}>
            {t("photos.upload.save")}
          </button>
        </div>
      </div>
    </div>
  );
}
