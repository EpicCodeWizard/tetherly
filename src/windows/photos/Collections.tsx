import { useEffect, useState, type ReactNode } from "react";
import { invoke } from "@tauri-apps/api/core";
import { Album, fmt, Ref, thumbs } from "./data";
import { useThumbs } from "./Grid";
import Tooltip from "../../ui/Tooltip";
import {
  ChevronDown,
  ChevronRight,
  Heart,
  Live,
  PanoramaIcon,
  Plus,
  RawIcon,
  ScreenshotIcon,
  SelfieIcon,
  StarIcon,
  VideoIcon,
} from "./icons";
import { t } from "../../i18n/index.ts";

const OPEN_KEY = "photos.collapsed";

// covers for albums from phones that do not send one (wire version 1)
const covers = new Map<string, Ref | null>();

function useCover(a: Album): Ref | null {
  const [, set] = useState(0);
  const known = a.cover ?? covers.get(a.id);
  useEffect(() => {
    if (a.cover || covers.has(a.id) || a.count === 0) return;
    covers.set(a.id, null);
    invoke<{ items: Ref[] }>("photos_list", { album: a.id || null, offset: 0, limit: 1 })
      .then((p) => {
        covers.set(a.id, p.items[0] ?? null);
        set((n) => n + 1);
      })
      .catch(() => covers.delete(a.id));
  }, [a]);
  return known ?? null;
}

function Cover({ a, px }: { a: Album; px: number }) {
  const r = useCover(a);
  const [url, setUrl] = useState<string | null>(r ? (thumbs.peek(r)?.url ?? null) : null);
  useEffect(() => {
    if (!r) return;
    let live = true;
    void thumbs.one(r, px).then((u) => live && u && setUrl(u));
    return () => {
      live = false;
    };
  }, [r?.id, r?.modified, px]); // eslint-disable-line react-hooks/exhaustive-deps
  return <span className="ph-cover">{url ? <img src={url} alt="" draggable={false} decoding="async" loading="lazy" /> : <span className="ph-cover-empty" />}</span>;
}

function smartIcon(title: string): ReactNode {
  const low = title.toLowerCase();
  if (low.includes("favorite")) return <Heart size={18} />;
  if (low.includes("video")) return <VideoIcon size={18} />;
  if (low.includes("live")) return <Live size={18} />;
  if (low.includes("selfie")) return <SelfieIcon size={18} />;
  if (low.includes("screenshot")) return <ScreenshotIcon size={18} />;
  if (low.includes("panorama")) return <PanoramaIcon size={18} />;
  if (low.includes("raw")) return <RawIcon size={18} />;
  return <StarIcon size={18} />;
}

function Section({ id, title, children, extra }: { id: string; title: string; children: ReactNode; extra?: ReactNode }) {
  const [closed, setClosed] = useState(() => (localStorage.getItem(OPEN_KEY) ?? "").split(",").includes(id));
  const toggle = () => {
    const now = !closed;
    setClosed(now);
    const set = new Set((localStorage.getItem(OPEN_KEY) ?? "").split(",").filter(Boolean));
    if (now) set.add(id);
    else set.delete(id);
    localStorage.setItem(OPEN_KEY, [...set].join(","));
  };
  return (
    <section className={`ph-section${closed ? " closed" : ""}`}>
      <header>
        <h2 className="ph-section-title" id={`ph-sec-${id}`}>{title}</h2>
        {extra}
        <Tooltip text={closed ? t("photos.expand") : t("photos.collapse")}>
          <button className="ph-section-toggle" onClick={toggle} aria-expanded={!closed} aria-labelledby={`ph-sec-${id}`}>
            {closed ? <ChevronRight size={13} /> : <ChevronDown size={13} />}
          </button>
        </Tooltip>
      </header>
      {!closed && children}
    </section>
  );
}

interface Props {
  albums: Album[];
  error: string;
  onOpen(a: Album): void;
  onNewAlbum(): void;
}

export default function Collections({ albums, error, onOpen, onNewAlbum }: Props) {
  useThumbs();
  const smart = albums.filter((a) => a.kind === "smart");
  const pinned = smart.filter((a) => /favorite/i.test(a.title));
  const library = albums.find((a) => a.kind === "library");
  const user = albums.filter((a) => a.kind === "user");
  const shared = albums.filter((a) => a.kind === "shared");
  const media = smart.filter((a) => !pinned.includes(a));

  return (
    <div className="ph-collections">
      {error && !albums.length && <p className="ph-note">{error}</p>}
      {(library || pinned.length > 0) && (
        <Section id="pinned" title={t("photos.pinned")}>
          <div className="ph-pinned">
            {library && (
              <button className="ph-pin" onClick={() => onOpen(library)} aria-label={t("photos.recentsLabel", { count: fmt.count(library.count) })}>
                <Cover a={library} px={512} />
                <span className="ph-pin-name">{t("photos.recents")}</span>
              </button>
            )}
            {pinned.map((a) => (
              <button key={a.id} className="ph-pin" onClick={() => onOpen(a)} aria-label={t("photos.albumLabel", { title: a.title, count: fmt.count(a.count) })}>
                <Cover a={a} px={512} />
                <span className="ph-pin-name">{a.title}</span>
              </button>
            ))}
          </div>
        </Section>
      )}

      <Section
        id="albums"
        title={t("photos.albums")}
        extra={
          <button className="ph-link" onClick={onNewAlbum}>
            <Plus size={13} /> {t("photos.newAlbum")}
          </button>
        }
      >
        {user.length ? (
          <div className="ph-albums">
            {user.map((a) => (
              <button key={a.id} className="ph-album" onClick={() => onOpen(a)}>
                <Cover a={a} px={512} />
                <span className="ph-album-name">{a.title || t("photos.untitled")}</span>
                <span className="ph-album-count">{a.count.toLocaleString()}</span>
              </button>
            ))}
          </div>
        ) : (
          <p className="ph-note">{t("photos.noAlbums")}</p>
        )}
      </Section>

      {shared.length > 0 && (
        <Section id="shared" title={t("photos.sharedAlbums")}>
          <div className="ph-albums">
            {shared.map((a) => (
              <button key={a.id} className="ph-album" onClick={() => onOpen(a)}>
                <Cover a={a} px={512} />
                <span className="ph-album-name">{a.title || t("photos.untitled")}</span>
                <span className="ph-album-count">{a.count.toLocaleString()}</span>
              </button>
            ))}
          </div>
        </Section>
      )}

      {media.length > 0 && (
        <Section id="media" title={t("photos.mediaTypes")}>
          <div className="ph-media">
            {media.map((a) => (
              <button key={a.id} className="ph-media-row" onClick={() => onOpen(a)}>
                <span className="ph-media-icon">{smartIcon(a.title)}</span>
                <span className="ph-media-name">{a.title}</span>
                <span className="ph-media-count">{a.count.toLocaleString()}</span>
                <ChevronRight size={14} />
              </button>
            ))}
          </div>
        </Section>
      )}
      {library && <p className="ph-foot">{fmt.count(library.count)}</p>}
    </div>
  );
}
