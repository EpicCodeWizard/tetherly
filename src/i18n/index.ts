// Every user-facing string lives in en.json, grouped by page. The Rust side reads the same file
// (crates/i18n). A key that isn't in en.json fails tsc.
import en from "./en.json" with { type: "json" };

type Leaves<T, P extends string = ""> = {
  [K in keyof T & string]: T[K] extends string ? `${P}${K}` : Leaves<T[K], `${P}${K}.`>;
}[keyof T & string];

export type Key = Leaves<typeof en>;
export type Params = Record<string, string | number>;

const flat = new Map<string, string>();
(function walk(node: object, prefix: string) {
  for (const [k, v] of Object.entries(node)) {
    if (typeof v === "string") flat.set(prefix + k, v);
    else walk(v as object, `${prefix}${k}.`);
  }
})(en, "");

/** The text for `key`, with each `{name}` replaced by `params.name`. */
export function t(key: Key, params?: Params): string {
  const text = flat.get(key) ?? key;
  if (!params) return text;
  return text.replace(/\{(\w+)\}/g, (m, name: string) => (name in params ? String(params[name]) : m));
}
