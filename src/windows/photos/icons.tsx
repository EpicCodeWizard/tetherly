// Icons from Framework7 Icons (MIT, the framework7-icons package), drawn after SF Symbols, 56 unit
// viewBox. Live is our own: Framework7 has no live photo glyph.
import type { ReactNode } from "react";
import { useSpin } from "../../lib/spin";
import chevronLeft from "framework7-icons/svg/chevron_left.svg?raw";
import chevronRight from "framework7-icons/svg/chevron_right.svg?raw";
import chevronDown from "framework7-icons/svg/chevron_down.svg?raw";
import plus from "framework7-icons/svg/plus.svg?raw";
import minus from "framework7-icons/svg/minus.svg?raw";
import ellipsis from "framework7-icons/svg/ellipsis.svg?raw";
import heart from "framework7-icons/svg/heart.svg?raw";
import heartFill from "framework7-icons/svg/heart_fill.svg?raw";
import infoCircle from "framework7-icons/svg/info_circle.svg?raw";
import infoCircleFill from "framework7-icons/svg/info_circle_fill.svg?raw";
import squareArrowDown from "framework7-icons/svg/square_arrow_down.svg?raw";
import squareArrowUp from "framework7-icons/svg/square_arrow_up.svg?raw";
import playFill from "framework7-icons/svg/play_fill.svg?raw";
import pauseFill from "framework7-icons/svg/pause_fill.svg?raw";
import checkmark from "framework7-icons/svg/checkmark.svg?raw";
import xmark from "framework7-icons/svg/xmark.svg?raw";
import photoFillOnRectangleFill from "framework7-icons/svg/photo_fill_on_rectangle_fill.svg?raw";
import rectangleStackFill from "framework7-icons/svg/rectangle_stack_fill.svg?raw";
import videocam from "framework7-icons/svg/videocam.svg?raw";
import personCropSquare from "framework7-icons/svg/person_crop_square.svg?raw";
import cameraViewfinder from "framework7-icons/svg/camera_viewfinder.svg?raw";
import pano from "framework7-icons/svg/pano.svg?raw";
import star from "framework7-icons/svg/star.svg?raw";
import folder from "framework7-icons/svg/folder.svg?raw";
import squareGrid2x2 from "framework7-icons/svg/square_grid_2x2.svg?raw";
import speaker2Fill from "framework7-icons/svg/speaker_2_fill.svg?raw";
import speakerSlashFill from "framework7-icons/svg/speaker_slash_fill.svg?raw";
import { t } from "../../i18n/index.ts";
import { f7 } from "../../ui/f7.ts";

const F7 = {
  chevron_left: f7(chevronLeft),
  chevron_right: f7(chevronRight),
  chevron_down: f7(chevronDown),
  plus: f7(plus),
  minus: f7(minus),
  ellipsis: f7(ellipsis),
  heart: f7(heart),
  heart_fill: f7(heartFill),
  info_circle: f7(infoCircle),
  info_circle_fill: f7(infoCircleFill),
  square_arrow_down: f7(squareArrowDown),
  square_arrow_up: f7(squareArrowUp),
  play_fill: f7(playFill),
  pause_fill: f7(pauseFill),
  checkmark: f7(checkmark),
  xmark: f7(xmark),
  photo_fill_on_rectangle_fill: f7(photoFillOnRectangleFill),
  rectangle_stack_fill: f7(rectangleStackFill),
  videocam: f7(videocam),
  person_crop_square: f7(personCropSquare),
  camera_viewfinder: f7(cameraViewfinder),
  pano: f7(pano),
  star: f7(star),
  folder: f7(folder),
  square_grid_2x2: f7(squareGrid2x2),
  speaker_2_fill: f7(speaker2Fill),
  speaker_slash_fill: f7(speakerSlashFill),
};

type P = { size?: number };

function Glyph({ name, size = 20 }: P & { name: keyof typeof F7 }) {
  const s = F7[name];
  return (
    <svg width={size} height={size} viewBox="0 0 56 56" fill="currentColor" aria-hidden="true" focusable="false">
      <path d={s.d} transform={s.transform} fillRule={s.fillRule} />
    </svg>
  );
}

export const ChevronLeft = (p: P) => <Glyph name="chevron_left" {...p} />;
export const ChevronRight = (p: P) => <Glyph name="chevron_right" {...p} />;
export const ChevronDown = (p: P) => <Glyph name="chevron_down" {...p} />;
export const Plus = (p: P) => <Glyph name="plus" {...p} />;
export const Minus = (p: P) => <Glyph name="minus" {...p} />;
export const Ellipsis = (p: P) => <Glyph name="ellipsis" {...p} />;
export const Heart = ({ filled, ...p }: P & { filled?: boolean }) => <Glyph name={filled ? "heart_fill" : "heart"} {...p} />;
export const InfoCircle = ({ active, ...p }: P & { active?: boolean }) => <Glyph name={active ? "info_circle_fill" : "info_circle"} {...p} />;
export const Download = (p: P) => <Glyph name="square_arrow_down" {...p} />;
export const Upload = (p: P) => <Glyph name="square_arrow_up" {...p} />;
export const Play = (p: P) => <Glyph name="play_fill" {...p} />;
export const Pause = (p: P) => <Glyph name="pause_fill" {...p} />;
export const Speaker = (p: P) => <Glyph name="speaker_2_fill" {...p} />;
export const SpeakerSlash = (p: P) => <Glyph name="speaker_slash_fill" {...p} />;
export const Check = (p: P) => <Glyph name="checkmark" {...p} />;
export const Close = (p: P) => <Glyph name="xmark" {...p} />;
export const LibraryIcon = (p: P) => <Glyph name="photo_fill_on_rectangle_fill" {...p} />;
export const CollectionsIcon = (p: P) => <Glyph name="rectangle_stack_fill" {...p} />;
export const VideoIcon = (p: P) => <Glyph name="videocam" {...p} />;
export const SelfieIcon = (p: P) => <Glyph name="person_crop_square" {...p} />;
export const ScreenshotIcon = (p: P) => <Glyph name="camera_viewfinder" {...p} />;
export const PanoramaIcon = (p: P) => <Glyph name="pano" {...p} />;
export const StarIcon = (p: P) => <Glyph name="star" {...p} />;
export const FolderIcon = (p: P) => <Glyph name="folder" {...p} />;
export const AspectIcon = (p: P) => <Glyph name="square_grid_2x2" {...p} />;

function Line({ children, size = 20 }: { children: ReactNode; size?: number }) {
  return (
    <svg width={size} height={size} viewBox="0 0 20 20" fill="none" stroke="currentColor" strokeWidth="1.5" aria-hidden="true" focusable="false">
      {children}
    </svg>
  );
}

// livephoto: a dot, a ring and a dotted outer ring
export const Live = (p: P) => (
  <Line {...p}>
    <circle cx="10" cy="10" r="2" fill="currentColor" stroke="none" />
    <circle cx="10" cy="10" r="4.6" strokeWidth="1.3" />
    <circle cx="10" cy="10" r="7.4" strokeWidth="1.3" strokeDasharray="1.1 1.7" strokeLinecap="round" />
  </Line>
);

// RAW: no Framework7 glyph either; a rounded tag with the letters
export const RawIcon = (p: P) => (
  <Line {...p}>
    <rect x="2.5" y="5" width="15" height="10" rx="2.5" />
    <text x="10" y="12.4" textAnchor="middle" fontSize="6.4" fontWeight="700" fill="currentColor" stroke="none" fontFamily="inherit">
      {t("photos.rawBadge")}
    </text>
  </Line>
);

export const Spinner = ({ size = 18 }: P) => (
  <svg ref={useSpin<SVGSVGElement>()} width={size} height={size} viewBox="0 0 20 20" aria-hidden="true">
    <circle cx="10" cy="10" r="7.5" fill="none" stroke="currentColor" strokeOpacity=".22" strokeWidth="2.2" />
    <path d="M10 2.5a7.5 7.5 0 0 1 7.5 7.5" fill="none" stroke="currentColor" strokeWidth="2.2" strokeLinecap="round" />
  </svg>
);

export const Ring = ({ value, size = 18 }: P & { value: number }) => {
  const c = 2 * Math.PI * 7.5;
  return (
    <svg width={size} height={size} viewBox="0 0 20 20" aria-hidden="true" style={{ transform: "rotate(-90deg)" }}>
      <circle cx="10" cy="10" r="7.5" fill="none" stroke="currentColor" strokeOpacity=".22" strokeWidth="2.2" />
      <circle
        cx="10"
        cy="10"
        r="7.5"
        fill="none"
        stroke="currentColor"
        strokeWidth="2.2"
        strokeLinecap="round"
        strokeDasharray={`${c * Math.max(0, Math.min(1, value))} ${c}`}
      />
    </svg>
  );
};
