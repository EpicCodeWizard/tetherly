import type { SVGProps } from "react";
import devicePhonePortrait from "framework7-icons/svg/device_phone_portrait.svg?raw";
import bell from "framework7-icons/svg/bell.svg?raw";
import musicNote from "framework7-icons/svg/music_note.svg?raw";
import docOnClipboard from "framework7-icons/svg/doc_on_clipboard.svg?raw";
import folder from "framework7-icons/svg/folder.svg?raw";
import photo from "framework7-icons/svg/photo.svg?raw";
import mic from "framework7-icons/svg/mic.svg?raw";
import phone from "framework7-icons/svg/phone.svg?raw";
import videocam from "framework7-icons/svg/videocam.svg?raw";
import infoCircle from "framework7-icons/svg/info_circle.svg?raw";
import gearAlt from "framework7-icons/svg/gear_alt.svg?raw";
import macwindow from "framework7-icons/svg/macwindow.svg?raw";
import { f7 } from "./f7.ts";

type P = SVGProps<SVGSVGElement>;

// Card and control glyphs: Framework7 Icons (MIT, the framework7-icons package), drawn to match
// Apple's iconography.
function icon(svg: string) {
  const { d, transform, fillRule } = f7(svg);
  return (props: P) => (
    <svg width="28" height="28" viewBox="0 0 56 56" fill="currentColor" aria-hidden {...props}>
      <path d={d} transform={transform} fillRule={fillRule} />
    </svg>
  );
}

export const IconScreen = icon(devicePhonePortrait);
export const IconBell = icon(bell);
export const IconMusic = icon(musicNote);
export const IconClipboard = icon(docOnClipboard);
export const IconFolder = icon(folder);
export const IconPhotos = icon(photo);
export const IconMic = icon(mic);
export const IconPhone = icon(phone);
export const IconCamera = icon(videocam);
export const IconInfo = icon(infoCircle);
export const IconGear = icon(gearAlt);
export const IconWindow = icon(macwindow);

// the three links: line glyphs on a 24 px grid (Framework7 has no cable or Bluetooth mark)
function Svg(props: P) {
  return (
    <svg
      width="28"
      height="28"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.6"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden
      {...props}
    />
  );
}

// the three links, drawn on the same 24 px grid
export const IconCable = (p: P) => (
  <Svg {...p}>
    <path d="M9 3.5v4M15 3.5v4" />
    <path d="M6.5 7.5h11v3.5a5.5 5.5 0 0 1-11 0z" />
    <path d="M12 16.5v4" />
  </Svg>
);

export const IconBluetooth = (p: P) => (
  <Svg {...p}>
    <path d="M7 7.5l10 9-5 4.5v-18l5 4.5-10 9" />
  </Svg>
);

export const IconWifi = (p: P) => (
  <Svg {...p}>
    <path d="M3 9.2a13 13 0 0 1 18 0M6 12.6a8.6 8.6 0 0 1 12 0M9 16a4.2 4.2 0 0 1 6 0" />
    <circle cx="12" cy="19.2" r="0.9" fill="currentColor" />
  </Svg>
);
