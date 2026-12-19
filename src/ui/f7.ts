// Framework7 Icons (MIT): each glyph is one <path> in a 56 unit viewBox. Callers import the
// package's svg/<name>.svg with ?raw and read the path here.
export interface F7Shape {
  d: string;
  transform?: string;
  fillRule?: "evenodd" | "nonzero";
}

function attr(tag: string, name: string): string | undefined {
  return tag.match(new RegExp(`\\s${name}="([^"]*)"`))?.[1];
}

export function f7(svg: string): F7Shape {
  const tag = svg.match(/<path\b[^>]*>/)?.[0];
  const d = tag && attr(tag, "d");
  if (!tag || !d) throw new Error("framework7-icons: no path in svg");
  return { d, transform: attr(tag, "transform"), fillRule: attr(tag, "fill-rule") as F7Shape["fillRule"] };
}
