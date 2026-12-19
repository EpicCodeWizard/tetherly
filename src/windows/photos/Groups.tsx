import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { AlbumData, fmt, nextEpoch, Ref, thumbPx, thumbs } from "./data";
import { useAlbum, useThumbs, HEAD } from "./Grid";
import { Spinner } from "./icons";
import { t } from "../../i18n/index.ts";

export interface Group {
  key: string;
  year: number;
  month: number;
  /** list index of the group's oldest item: the top of the group in the grid */
  first: number;
  photos: number;
  videos: number;
  cover: Ref;
}

/** Months (or years), oldest first, from a fully loaded listing. */
export function groups(data: AlbumData, by: "year" | "month"): Group[] {
  const total = data.total ?? 0;
  const out: Group[] = [];
  let cur: (Group & { favs: Ref[]; refs: Ref[] }) | null = null;
  const close = () => {
    if (!cur) return;
    // a favorite stands for the group when there is one, like the phone's key photo
    cur.cover = cur.favs[Math.floor(cur.favs.length / 2)] ?? cur.refs[Math.floor(cur.refs.length / 2)];
    out.push({ key: cur.key, year: cur.year, month: cur.month, first: cur.first, photos: cur.photos, videos: cur.videos, cover: cur.cover });
  };
  for (let li = total - 1; li >= 0; li--) {
    const it = data.item(li);
    if (!it) continue;
    const d = new Date(it.created ?? 0);
    const year = it.created ? d.getFullYear() : 0;
    const month = by === "month" && it.created ? d.getMonth() : 0;
    const key = `${year}-${month}`;
    if (!cur || cur.key !== key) {
      close();
      cur = { key, year, month, first: li, photos: 0, videos: 0, cover: it, favs: [], refs: [] };
    }
    if (it.kind === "video") cur.videos++;
    else cur.photos++;
    // a sample is enough to pick from
    if (cur.refs.length < 64) cur.refs.push(it);
    if (it.fav && cur.favs.length < 16) cur.favs.push(it);
  }
  close();
  return out;
}

interface Props {
  data: AlbumData;
  by: "year" | "month";
  onPick(g: Group): void;
  /** scroll to this group key when it is shown */
  focus?: string | null;
  onRange(first: number | null, last: number | null): void;
}

export default function Groups({ data, by, onPick, focus, onRange }: Props) {
  useAlbum(data);
  useThumbs();
  const [err, setErr] = useState("");
  const complete = data.complete();
  useEffect(() => {
    if (complete) return;
    setErr("");
    data.loadAll().catch((e) => setErr(String(e.message ?? e)));
  }, [data, complete]);

  const list = useMemo(() => (complete ? groups(data, by) : []), [data, by, complete, data.version]); // eslint-disable-line react-hooks/exhaustive-deps
  const px = thumbPx(by === "year" ? 700 : 420);

  useEffect(() => {
    if (!list.length) return;
    thumbs.request(
      list.map((g) => g.cover),
      px,
      nextEpoch(),
    );
  }, [list, px]);

  useEffect(() => {
    if (!list.length) return onRange(null, null);
    const first = list[0];
    const last = list[list.length - 1];
    onRange(new Date(first.year, first.month).getTime(), new Date(last.year, last.month).getTime());
  }, [list, onRange]);

  const ref = useRef<HTMLDivElement>(null);
  const placed = useRef(false);
  useLayoutEffect(() => {
    const el = ref.current;
    if (!el || !list.length) return;
    const target = focus ? el.querySelector<HTMLElement>(`[data-key="${focus}"]`) : null;
    if (target) {
      el.scrollTop = target.offsetTop - HEAD;
    } else if (!placed.current) {
      el.scrollTop = el.scrollHeight;
    }
    placed.current = true;
  }, [list, focus]);

  if (!complete) {
    const n = data.loaded();
    return (
      <div className="ph-empty">
        {err ? (
          <p>{err}</p>
        ) : (
          <>
            <Spinner size={22} />
            <p>{data.total ? t("photos.loadingCount", { n: n.toLocaleString(), total: data.total.toLocaleString() }) : t("photos.loading")}</p>
          </>
        )}
      </div>
    );
  }

  const thisYear = new Date().getFullYear();
  return (
    <div className="ph-groups" ref={ref}>
      <div className={`ph-cards ${by}`}>
        {list.map((g) => {
          const th = thumbs.peek(g.cover);
          const date = new Date(g.year, g.month);
          return (
            <button key={g.key} data-key={g.key} className="ph-card" onClick={() => onPick(g)}>
              {th && <img src={th.url} alt="" draggable={false} decoding="async" loading="lazy" />}
              <span className="ph-card-text">
                {by === "year" ? (
                  <strong>{g.year || t("photos.undated")}</strong>
                ) : (
                  <>
                    <strong>{g.year ? fmt.month(date) : t("photos.undated")}</strong>
                    {g.year !== 0 && g.year !== thisYear && <span className="ph-card-year">{g.year}</span>}
                  </>
                )}
                <small>{fmt.count(g.photos + g.videos, g)}</small>
              </span>
            </button>
          );
        })}
      </div>
    </div>
  );
}
