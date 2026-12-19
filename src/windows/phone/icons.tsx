// Framework7 Icons (MIT, by Vladimir Kharlampidi, the framework7-icons package), bundled by Vite so
// nothing is fetched at runtime. All draw in currentColor.
import type { SVGProps } from "react";
import phoneFill from "framework7-icons/svg/phone_fill.svg?raw";
import phoneDownFill from "framework7-icons/svg/phone_down_fill.svg?raw";
import phoneFillArrowUpRight from "framework7-icons/svg/phone_fill_arrow_up_right.svg?raw";
import starFill from "framework7-icons/svg/star_fill.svg?raw";
import clockFill from "framework7-icons/svg/clock_fill.svg?raw";
import personCropCircleFill from "framework7-icons/svg/person_crop_circle_fill.svg?raw";
import circleGrid3x3Fill from "framework7-icons/svg/circle_grid_3x3_fill.svg?raw";
import infoCircle from "framework7-icons/svg/info_circle.svg?raw";
import speaker2Fill from "framework7-icons/svg/speaker_2_fill.svg?raw";
import videocamFill from "framework7-icons/svg/videocam_fill.svg?raw";
import micSlashFill from "framework7-icons/svg/mic_slash_fill.svg?raw";
import ellipsis from "framework7-icons/svg/ellipsis.svg?raw";
import deleteLeftFill from "framework7-icons/svg/delete_left_fill.svg?raw";
import waveform from "framework7-icons/svg/waveform.svg?raw";
import search from "framework7-icons/svg/search.svg?raw";
import plus from "framework7-icons/svg/plus.svg?raw";
import chevronLeft from "framework7-icons/svg/chevron_left.svg?raw";
import bubbleLeftFill from "framework7-icons/svg/bubble_left_fill.svg?raw";
import envelopeFill from "framework7-icons/svg/envelope_fill.svg?raw";
import alarmFill from "framework7-icons/svg/alarm_fill.svg?raw";
import pause from "framework7-icons/svg/pause.svg?raw";
import pauseFill from "framework7-icons/svg/pause_fill.svg?raw";
import personBadgePlus from "framework7-icons/svg/person_badge_plus.svg?raw";
import arrowMerge from "framework7-icons/svg/arrow_merge.svg?raw";
import arrowRightArrowLeft from "framework7-icons/svg/arrow_right_arrow_left.svg?raw";
import rectangleOnRectangle from "framework7-icons/svg/rectangle_on_rectangle.svg?raw";
import globe from "framework7-icons/svg/globe.svg?raw";
import personFill from "framework7-icons/svg/person_fill.svg?raw";
import xmarkCircleFill from "framework7-icons/svg/xmark_circle_fill.svg?raw";
import arrowDownLeft from "framework7-icons/svg/arrow_down_left.svg?raw";
import arrowUpRight from "framework7-icons/svg/arrow_up_right.svg?raw";
import personCropCircleBadgePlus from "framework7-icons/svg/person_crop_circle_badge_plus.svg?raw";
import personCropCircle from "framework7-icons/svg/person_crop_circle.svg?raw";
import rectangleFillOnRectangleFill from "framework7-icons/svg/rectangle_fill_on_rectangle_fill.svg?raw";
import personBadgePlusFill from "framework7-icons/svg/person_badge_plus_fill.svg?raw";
import { f7 } from "../../ui/f7.ts";

type P = SVGProps<SVGSVGElement> & { size?: number };

function icon(svg: string) {
  const s = f7(svg);
  return function Icon({ size = 24, ...rest }: P) {
    return (
      <svg width={size} height={size} viewBox="0 0 56 56" fill="currentColor" aria-hidden="true" {...rest}>
        <path d={s.d} transform={s.transform} fillRule={s.fillRule} />
      </svg>
    );
  };
}

export const PhoneFill = icon(phoneFill);
export const PhoneDown = icon(phoneDownFill);
export const PhoneOutgoing = icon(phoneFillArrowUpRight);
export const StarFill = icon(starFill);
export const ClockFill = icon(clockFill);
export const PersonCircleFill = icon(personCropCircleFill);
export const KeypadFill = icon(circleGrid3x3Fill);
export const Info = icon(infoCircle);
export const Speaker = icon(speaker2Fill);
export const VideoFill = icon(videocamFill);
export const MicSlash = icon(micSlashFill);
export const Ellipsis = icon(ellipsis);
export const DeleteLeft = icon(deleteLeftFill);
export const Waveform = icon(waveform);
export const Magnifier = icon(search);
export const Plus = icon(plus);
export const ChevronLeft = icon(chevronLeft);
export const MessageFill = icon(bubbleLeftFill);
export const EnvelopeFill = icon(envelopeFill);
export const AlarmFill = icon(alarmFill);
export const Pause = icon(pause);
export const PauseFill = icon(pauseFill);
export const PersonAdd = icon(personBadgePlus);
export const Merge = icon(arrowMerge);
export const Swap = icon(arrowRightArrowLeft);
export const ScreenShare = icon(rectangleOnRectangle);
export const Translate = icon(globe);
export const PersonFill = icon(personFill);
export const XmarkCircleFill = icon(xmarkCircleFill);
export const ArrowDownLeft = icon(arrowDownLeft);
export const ArrowUpRight = icon(arrowUpRight);
export const PersonCircleBadgePlus = icon(personCropCircleBadgePlus);
export const PersonCircle = icon(personCropCircle);
export const ScreenShareFill = icon(rectangleFillOnRectangleFill);
export const PersonAddFill = icon(personBadgePlusFill);
