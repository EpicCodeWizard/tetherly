import { t } from "../../i18n/index.ts";

/** A call with no name or number shows "Call" only once it has been active this long. */
export const PLACEHOLDER_AFTER_MS = 2000;

export interface TitleInput {
  conference: boolean;
  /** the contact's name, if known */
  name: string;
  /** the number as shown, if known */
  number: string;
  ringing: boolean;
  /** how long the call has been active, or null when it is not active */
  activeMs: number | null;
}

/**
 * The call screen's title. Empty means nothing to show yet: the screen keeps what it showed
 * before, or nothing. "Call" is only for a call active 2 s or more with no name or number.
 */
export function callTitle(input: TitleInput): string {
  if (input.conference) return t("phone.call.conference");
  if (input.name) return input.name;
  if (input.number) return input.number;
  if (input.ringing) return t("phone.unknown");
  if (input.activeMs !== null && input.activeMs >= PLACEHOLDER_AFTER_MS) return t("phone.call.placeholder");
  return "";
}

/** Whole seconds since `since` (ms), never negative. */
export function elapsedSecs(since: number, now: number): number {
  return Math.max(0, Math.floor((now - since) / 1000));
}
