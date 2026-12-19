import checkmark from "framework7-icons/svg/checkmark.svg?raw";
import chevronUpChevronDown from "framework7-icons/svg/chevron_up_chevron_down.svg?raw";
import exclamationmarkTriangleFill from "framework7-icons/svg/exclamationmark_triangle_fill.svg?raw";
import search from "framework7-icons/svg/search.svg?raw";
import xmarkCircleFill from "framework7-icons/svg/xmark_circle_fill.svg?raw";
import { f7 } from "../f7.ts";

// Framework7 Icons (MIT, the framework7-icons package)
const PATHS = {
  checkmark: f7(checkmark).d,
  updown: f7(chevronUpChevronDown).d,
  warning: f7(exclamationmarkTriangleFill).d,
  search: f7(search).d,
  clear: f7(xmarkCircleFill).d,
};

export type GlyphName = keyof typeof PATHS;

export function Glyph({ name, size = 16, className }: { name: GlyphName; size?: number; className?: string }) {
  return (
    <svg className={className} width={size} height={size} viewBox="0 0 56 56" aria-hidden="true" focusable="false">
      <path d={PATHS[name]} fill="currentColor" />
    </svg>
  );
}
