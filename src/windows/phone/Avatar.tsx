import { memo, useEffect, useState } from "react";
import { initials, photo, photoNow } from "./api";
import { PersonFill } from "./icons";

interface Props {
  name: string;
  contactId?: string | null;
  hasPhoto?: boolean;
  size: number;
  className?: string;
}

/** Contact photo, else initials on the iOS gray gradient, else the person glyph. */
function Avatar({ name, contactId, hasPhoto, size, className }: Props) {
  const want = contactId && hasPhoto ? contactId : null;
  const [loaded, setLoaded] = useState<{ id: string; src: string | null } | null>(null);
  useEffect(() => {
    if (!want || photoNow(want) !== undefined) return;
    let live = true;
    void photo(want).then((src) => live && setLoaded({ id: want, src }));
    return () => {
      live = false;
    };
  }, [want]);
  const src = !want ? null : (photoNow(want) ?? (loaded?.id === want ? loaded.src : null));
  const ini = initials(name);
  return (
    <span className={`ph-avatar ${className ?? ""}`} style={{ width: size, height: size, fontSize: size * 0.42 }}>
      {src ? (
        <img src={src} alt="" width={size} height={size} decoding="async" loading="lazy" draggable={false} />
      ) : ini ? (
        ini
      ) : (
        <PersonFill size={size * 0.62} style={{ marginTop: size * 0.12 }} />
      )}
    </span>
  );
}

export default memo(Avatar);
