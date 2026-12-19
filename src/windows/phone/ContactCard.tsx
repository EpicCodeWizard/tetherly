import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import Tooltip from "../../ui/Tooltip";
import { t } from "../../i18n";
import Avatar from "./Avatar";
import { CALLS_NEED_BT, ONLY_ON_PHONE, dayHeading, formatNumber, labelText, parseAt, type CallKind, type Contact } from "./api";
import { ChevronLeft, EnvelopeFill, MessageFill, PhoneFill, VideoFill } from "./icons";

export interface CardTarget {
  contactId: string | null;
  hasPhoto: boolean;
  name: string;
  number: string;
  label: string;
  /** From Recents: the calls of the row. */
  calls?: { kind: CallKind; times: string[] };
}

interface Props {
  target: CardTarget;
  back: string;
  onBack: () => void;
  /** Absent when calls are off (no Bluetooth): nothing on the card dials. */
  onCall?: (number: string) => void;
}

const KIND_TEXT: Record<CallKind, string> = {
  missed: t("phone.card.kind.missed"),
  received: t("phone.card.kind.received"),
  dialed: t("phone.card.kind.dialed"),
};

export default function ContactCard({ target, back, onBack, onCall }: Props) {
  const [c, setC] = useState<Contact | null>(null);
  useEffect(() => {
    setC(null);
    if (!target.contactId) return;
    let live = true;
    void invoke<Contact | null>("contacts_get", { id: target.contactId })
      .then((x) => live && setC(x))
      .catch(() => {});
    return () => {
      live = false;
    };
  }, [target.contactId]);

  const name = c?.name || target.name || formatNumber(target.number);
  const phones = c?.phones.length ? c.phones : target.number ? [{ label: target.label, value: target.number }] : [];
  const first = phones[0]?.value;
  const times = (target.calls?.times ?? []).map(parseAt).filter((d): d is Date => !!d);

  return (
    <div className="ph-card">
      <div className="ph-card-nav">
        <Tooltip text={t("phone.card.backTo", { name: back })} side="bottom">
          <button className="ph-glass-circle back" onClick={onBack} aria-label={t("phone.card.backTo", { name: back })}>
            <ChevronLeft size={22} />
          </button>
        </Tooltip>
        <Tooltip text={ONLY_ON_PHONE} side="bottom">
          <button className="ph-glass-pill" disabled aria-description={ONLY_ON_PHONE}>
            {t("phone.edit")}
          </button>
        </Tooltip>
      </div>
      <div className="ph-card-scroll">
        <div className="ph-card-hero">
          <Avatar name={c?.name || target.name} contactId={target.contactId} hasPhoto={c?.has_photo ?? target.hasPhoto} size={112} />
          <div className="ph-card-name">{name}</div>
          {c?.organization && <div className="ph-card-org">{c.organization}</div>}
        </div>
        <div className="ph-card-actions">
          <Tooltip text={ONLY_ON_PHONE}>
            <button disabled aria-description={ONLY_ON_PHONE}>
              <MessageFill size={24} />
              <span>{t("phone.card.message")}</span>
            </button>
          </Tooltip>
          {onCall ? (
            <button disabled={!first} onClick={() => first && onCall(first)} aria-description={first ? t("phone.callNumber", { number: formatNumber(first) }) : undefined}>
              <PhoneFill size={24} />
              <span>{t("phone.card.call")}</span>
            </button>
          ) : (
            <Tooltip text={CALLS_NEED_BT}>
              <button disabled aria-description={CALLS_NEED_BT}>
                <PhoneFill size={24} />
                <span>{t("phone.card.call")}</span>
              </button>
            </Tooltip>
          )}
          <Tooltip text={ONLY_ON_PHONE}>
            <button disabled aria-description={ONLY_ON_PHONE}>
              <VideoFill size={24} />
              <span>{t("phone.card.video")}</span>
            </button>
          </Tooltip>
          <Tooltip text={ONLY_ON_PHONE}>
            <button disabled aria-description={ONLY_ON_PHONE}>
              <EnvelopeFill size={24} />
              <span>{t("phone.card.mail")}</span>
            </button>
          </Tooltip>
        </div>

        {target.calls && times.length > 0 && (
          <div className="ph-group ph-card-calls">
            <div className="ph-card-callday">{dayHeading(times[0])}</div>
            {times.map((time, i) => (
              <div className="ph-card-callrow" key={i}>
                <span className="t">{time.toLocaleTimeString([], { hour: "numeric", minute: "2-digit" })}</span>
                <span className={target.calls!.kind === "missed" ? "k missed" : "k"}>{KIND_TEXT[target.calls!.kind]}</span>
              </div>
            ))}
          </div>
        )}

        {phones.length > 0 && (
          <div className="ph-group">
            {phones.map((p, i) =>
              onCall ? (
                <button className="ph-field" key={i} onClick={() => onCall(p.value)} aria-description={t("phone.callNumber", { number: formatNumber(p.value) })}>
                  <span className="lbl">{labelText(p.label) || t("phone.labels.phone")}</span>
                  <span className="val link">{formatNumber(p.value)}</span>
                </button>
              ) : (
                <div className="ph-field" key={i}>
                  <span className="lbl">{labelText(p.label) || t("phone.labels.phone")}</span>
                  <span className="val">{formatNumber(p.value)}</span>
                </div>
              ),
            )}
          </div>
        )}
        {c?.emails.length ? (
          <div className="ph-group">
            {c.emails.map((e, i) => (
              <div className="ph-field" key={i}>
                <span className="lbl">{labelText(e.label) || t("phone.labels.email")}</span>
                <span className="val link">{e.value}</span>
              </div>
            ))}
          </div>
        ) : null}
        {c?.addresses.length ? (
          <div className="ph-group">
            {c.addresses.map((a, i) => (
              <div className="ph-field" key={i}>
                <span className="lbl">{labelText(a.label) || t("phone.labels.address")}</span>
                <span className="val">{[a.street, [a.city, a.state, a.postal_code].filter(Boolean).join(" "), a.country].filter(Boolean).join("\n")}</span>
              </div>
            ))}
          </div>
        ) : null}
        {c?.birthday && (
          <div className="ph-group">
            <div className="ph-field">
              <span className="lbl">{t("phone.labels.birthday")}</span>
              <span className="val">{c.birthday}</span>
            </div>
          </div>
        )}
        {c?.note && (
          <div className="ph-group">
            <div className="ph-field">
              <span className="lbl">{t("phone.labels.notes")}</span>
              <span className="val">{c.note}</span>
            </div>
          </div>
        )}
        <div className="ph-group">
          <Tooltip text={ONLY_ON_PHONE} className="ph-tip-block">
            <button className="ph-field plain" disabled aria-description={ONLY_ON_PHONE}>
              {t("phone.card.sendMessage")}
            </button>
          </Tooltip>
          <Tooltip text={ONLY_ON_PHONE} className="ph-tip-block">
            <button className="ph-field plain" disabled aria-description={ONLY_ON_PHONE}>
              {t("phone.card.shareContact")}
            </button>
          </Tooltip>
          <Tooltip text={ONLY_ON_PHONE} className="ph-tip-block">
            <button className="ph-field plain" disabled aria-description={ONLY_ON_PHONE}>
              {t("phone.card.addToFavorites")}
            </button>
          </Tooltip>
        </div>
      </div>
    </div>
  );
}
