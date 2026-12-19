import { useId, useMemo, useState } from "react";

import Tooltip from "../../ui/Tooltip";
import { t } from "../../i18n";
import { SearchField } from "../../ui/controls/TextField";
import { Field, Group, Row, Select, Slider, Switch, WarnIcon } from "./controls";
import type { AvFeature, PhoneRow, PhoneSetting, usePhoneSettings } from "./state";

type Phone = ReturnType<typeof usePhoneSettings>;

const trim = (v: number) => String(Math.round(v * 100) / 100);

const torchText = (v: number) => (v < 0.01 ? t("settings.torch.off") : t("settings.torch.percent", { percent: Math.round(v * 100) }));
const torchLevel = (v: number) => (v < 0.01 ? 0 : Math.round(v * 100) / 100);

/** The phone's Flashlight row as a slider, off to full, on the lens in use. Lit only while the camera streams. */
function FlashlightRow({ row, phone }: { row: PhoneRow; phone: Phone }) {
  const torch = row.torch!;
  const why = !torch.chosen
    ? t("settings.torch.chooseCamera")
    : !torch.has
      ? t("settings.torch.noFlashlight")
      : !torch.available
        ? t("settings.torch.unavailable")
        : "";
  // iOS can switch it off when hot while the setting stays on
  const dark = !!phone.data?.running && torch.level > 0 && torch.available && !torch.active && !torch.error;
  const detail = torch.error ? (
    <span className="av-bad">{torch.error}</span>
  ) : dark ? (
    <span className="av-bad">{t("settings.torch.dark")}</span>
  ) : undefined;
  return (
    <Row label={row.title} detail={detail} stacked>
      <Tooltip text={why} className="av-torch-tip">
        <Slider
          min={0}
          max={1}
          step={0.01}
          value={torch.has ? (phone.torchWant ?? torch.level) : 0}
          format={torchText}
          disabled={phone.busy || !!why}
          label={row.title}
          onInput={(v) => phone.torch(torchLevel(v), true)}
          onCommit={(v) => phone.torch(torchLevel(v))}
        />
      </Tooltip>
    </Row>
  );
}

/** Sliders the phone follows while they are dragged, as the flashlight does. */
const LIVE = new Set(["dev.zoom", "dev.exposureBias"]);

export function RowControl({ row, phone }: { row: PhoneRow; phone: Phone }) {
  // an older phone app sends no torch state: its Off, On and Auto choice below
  if (row.torch) return <FlashlightRow row={row} phone={phone} />;
  const disabled = phone.busy;
  const warnAny = row.options.some((o) => o.risk);
  if (row.slider) {
    const s = row.slider;
    const value = phone.wants[s.id] ?? s.value ?? s.neutral;
    const send = (v: number) => {
      const r = Math.round(v * 100) / 100;
      return { r, value: Math.abs(r - s.neutral) < 0.001 ? null : r };
    };
    const fmt =
      s.id === "sess.inputGain"
        ? (v: number) => (s.value === null ? t("settings.slider.auto") : t("settings.slider.percent", { percent: Math.round(v * 100) }))
        : s.id === "dev.zoom"
          ? (v: number) => t("settings.slider.zoom", { value: v.toFixed(1) })
          : (v: number) => (Math.abs(v) < 0.05 ? "0" : `${v > 0 ? "+" : ""}${v.toFixed(1)}`);
    return (
      <Row label={row.title} warn={warnAny} stacked>
        <Slider
          min={s.min}
          max={s.max}
          step={s.step}
          value={value}
          format={fmt}
          disabled={disabled}
          label={row.title}
          onInput={
            LIVE.has(s.id)
              ? (v) => {
                  const o = send(v);
                  phone.slide(s.id, o.r, o.value, true);
                }
              : undefined
          }
          onCommit={(v) => {
            const o = send(v);
            if (LIVE.has(s.id)) phone.slide(s.id, o.r, o.value);
            else void phone.setValue(s.id, o.value);
          }}
        />
      </Row>
    );
  }
  if (row.toggle) {
    const on = row.options.findIndex((o) => o.title === "On");
    const off = row.options.findIndex((o) => o.title === "Off");
    return (
      <Row label={row.title} warn={warnAny}>
        <Switch
          on={row.current === on}
          disabled={disabled}
          label={row.title}
          onChange={(v) => phone.chooseRow(row.key, v ? on : off)}
        />
      </Row>
    );
  }
  return (
    <Row label={row.title} warn={warnAny}>
      <Select
        value={String(row.current)}
        disabled={disabled}
        label={row.title}
        choices={row.options.map((o, i) => ({ value: String(i), label: o.title, warn: !!o.risk }))}
        onChange={(v) => phone.chooseRow(row.key, Number(v))}
      />
    </Row>
  );
}

// keyed by the phone's section names
const SECTION_FOOTERS: Record<string, string> = {
  Video: t("settings.sectionFooter.video"),
  Audio: t("settings.sectionFooter.audio"),
};

/** Never offered from the PC: low-latency rate control made the phone restart. */
const NEVER = new Set(["lowLatencyRC"]);

/** `exclude`: rows a window draws elsewhere, by key. */
export function PhoneRows({ phone, sections, exclude = [] }: { phone: Phone; sections: string[]; exclude?: string[] }) {
  const rows = (phone.data?.rows ?? []).filter((r) => !NEVER.has(r.key) && !exclude.includes(r.key));
  const failed = rows.flatMap((r) => r.failed.map((f) => ({ row: r.title, text: f })));
  return (
    <>
      {sections.map((sec) => {
        const list = rows.filter((r) => r.section === sec);
        if (!list.length) return null;
        return (
          <Group key={sec} title={sec} footer={SECTION_FOOTERS[sec]}>
            {list.map((r) => (
              <RowControl key={r.key} row={r} phone={phone} />
            ))}
          </Group>
        );
      })}
      {failed.length > 0 && (
        <Group title={t("settings.turnedOffAfterFailure")}>
          {failed.map((f) => {
            const id = f.text.split(":")[0];
            return (
              <Row key={f.text} label={f.row} detail={f.text}>
                <button type="button" className="av-btn" onClick={() => phone.clearFailure(id)}>
                  {t("settings.clear")}
                </button>
              </Row>
            );
          })}
        </Group>
      )}
    </>
  );
}

function show(v: unknown): string {
  if (v === null || v === undefined) return "";
  return typeof v === "string" ? v : JSON.stringify(v);
}

function SettingControl({ s, phone }: { s: PhoneSetting; phone: Phone }) {
  const disabled = phone.busy || s.readOnly;
  const set = (v: unknown) => void phone.setValue(s.id, v);
  switch (s.kind) {
    case "bool": {
      const v = s.value === null ? (s.shipped as boolean | null) : (s.value as boolean);
      return (
        <Select
          value={s.value === null ? "" : v ? "1" : "0"}
          disabled={disabled}
          label={s.title}
          choices={[
            { value: "", label: s.shipped === null ? t("settings.notSet") : s.shipped ? t("settings.defaultOn") : t("settings.defaultOff") },
            { value: "1", label: t("settings.on") },
            { value: "0", label: t("settings.off") },
          ]}
          onChange={(x) => set(x === "" ? null : x === "1")}
        />
      );
    }
    case "choice":
      return (
        <Select
          value={s.value === null ? "" : String(s.value)}
          disabled={disabled}
          label={s.title}
          choices={[{ value: "", label: t("settings.notSet") }, ...(s.choices ?? []).map((c, i) => ({ value: String(i), label: c }))]}
          onChange={(x) => set(x === "" ? null : Number(x))}
        />
      );
    case "int":
    case "double":
      return (
        <Field
          numeric
          value={show(s.value)}
          min={s.min}
          max={s.max}
          step={s.kind === "int" ? 1 : undefined}
          unit={s.unit}
          disabled={disabled}
          label={s.title}
          onCommit={(x) => set(x.trim() === "" ? null : Number(x))}
        />
      );
    default:
      return (
        <Field
          wide
          value={show(s.value)}
          disabled={disabled}
          label={s.title}
          onCommit={(x) => set(x.trim() === "" ? null : x)}
        />
      );
  }
}

export function PhoneAllSettings({ phone, feature }: { phone: Phone; feature: AvFeature }) {
  const [q, setQ] = useState("");
  const [onlyChanged, setOnlyChanged] = useState(false);
  const changedId = useId();
  const all = phone.data?.settings;
  const groups = useMemo(() => {
    const needle = q.trim().toLowerCase();
    const m = new Map<string, PhoneSetting[]>();
    for (const s of all ?? []) {
      if (onlyChanged && !s.explicit) continue;
      if (needle && !`${s.id} ${s.group} ${s.title} ${s.info}`.toLowerCase().includes(needle)) continue;
      const list = m.get(s.group) ?? [];
      list.push(s);
      m.set(s.group, list);
    }
    return [...m.entries()];
  }, [all, q, onlyChanged]);

  if (!all) return null;
  return (
    <>
      <div className="av-search">
        <SearchField
          label={feature === "camera" ? t("settings.searchCamera") : t("settings.searchMicrophone")}
          placeholder={t(feature === "camera" ? "settings.searchCameraCount" : "settings.searchMicrophoneCount", { count: all.length })}
          value={q}
          onChange={setQ}
        />
        <span className="av-check">
          <label htmlFor={changedId}>{t("settings.changedOnly")}</label>
          <Switch id={changedId} on={onlyChanged} onChange={setOnlyChanged} />
        </span>
      </div>
      {groups.map(([g, list]) => (
        <Group key={g} title={g}>
          {list.map((s) => (
            <Row
              key={s.id}
              label={
                <>
                  {s.title}
                  {s.risky && <WarnIcon />}
                  {s.explicit && (
                    <Tooltip text={t("settings.changedFromDefault")} className="av-dot-tip">
                      <span className="av-dot" role="img" aria-label={t("settings.changedFromDefault")} tabIndex={0} />
                    </Tooltip>
                  )}
                </>
              }
              detail={
                <>
                  <code>{s.id}</code>, {s.scope}
                  {s.info && <>. {s.info}</>}
                  {s.status && <span className="av-bad">. {s.status}</span>}
                </>
              }
            >
              <SettingControl s={s} phone={phone} />
            </Row>
          ))}
        </Group>
      ))}
      {groups.length === 0 && <p className="av-empty">{t("settings.noMatch")}</p>}
    </>
  );
}

export { trim };
