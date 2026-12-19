// What the startup admin step (setup_batch.rs, `admin://status`) left undone, as the window shows
// it: the modal, Retry admin and the cards. Kept pure so tests can drive it
// (app/tests/adminsetup.test.ts). The modal is AdminModal.tsx.

import { t } from "../i18n/index.ts";

// setup_batch::AdminOutcome
export type AdminOutcome = "ran" | "declined" | "unavailable" | "failed";

// setup_batch::AdminState
export interface AdminState {
  /** setup ids still missing, in the batch's order */
  missing: string[];
  /** the missing ids that are features: their cards show unavailable */
  blocked: string[];
  outcome: AdminOutcome;
  detail: string;
  /** the modal shows */
  ask: boolean;
  busy: boolean;
}

export const ADMIN_TEXT = {
  title: t("admin.title"),
  intro: t("admin.intro"),
  retry: t("admin.retry"),
  retrying: t("admin.retrying"),
  continueAnyway: t("admin.continueAnyway"),
  retryAdmin: t("admin.retryAdmin"),
  retryAdminTip: t("admin.retryAdminTip"),
  cardHeld: t("admin.cardHeld"),
  outcome: {
    ran: t("admin.outcome.ran"),
    declined: t("admin.outcome.declined"),
    unavailable: t("admin.outcome.unavailable"),
    failed: t("admin.outcome.failed"),
  } satisfies Record<AdminOutcome, string>,
  // per setup id (setup_batch::ORDER): the feature, and what it needs admin for
  items: {
    microphone: { label: t("admin.items.microphone.label"), needs: t("admin.items.microphone.needs") },
    airplay: { label: t("admin.items.airplay.label"), needs: t("admin.items.airplay.needs") },
    "linkprobe-firewall": { label: t("admin.items.linkprobeFirewall.label"), needs: t("admin.items.linkprobeFirewall.needs") },
    "screen-mirror": { label: t("admin.items.screenMirror.label"), needs: t("admin.items.screenMirror.needs") },
    "apple-driver": { label: t("admin.items.appleDriver.label"), needs: t("admin.items.appleDriver.needs") },
    "device-status": { label: t("admin.items.deviceStatus.label"), needs: t("admin.items.deviceStatus.needs") },
    "files-windows": { label: t("admin.items.filesWindows.label"), needs: t("admin.items.filesWindows.needs") },
    clipboard: { label: t("admin.items.clipboard.label"), needs: t("admin.items.clipboard.needs") },
    camera: { label: t("admin.items.camera.label"), needs: t("admin.items.camera.needs") },
    "phone-calls": { label: t("admin.items.phoneCalls.label"), needs: t("admin.items.phoneCalls.needs") },
  } as Record<string, { label: string; needs: string }>,
};

export interface AdminItem {
  id: string;
  label: string;
  needs: string;
}

/** The modal's list: one line per missing step, an unknown id under its own name. */
export function adminItems(missing: string[]): AdminItem[] {
  return [...new Set(missing)].map((id) => {
    const item = ADMIN_TEXT.items[id];
    return { id, label: item?.label ?? id, needs: item?.needs ?? "" };
  });
}

/** The note under the list: why it did not run, with the failed steps' messages. */
export function adminNote(s: Pick<AdminState, "outcome" | "detail">): string {
  const why = ADMIN_TEXT.outcome[s.outcome];
  return s.detail ? t("admin.note", { why, detail: s.detail }) : why;
}

/** A card's held reason when its main feature waits for admin; null otherwise. */
export function adminHeld(blocked: string[] | undefined, feature: string | undefined): string | null {
  return feature && blocked?.includes(feature) ? ADMIN_TEXT.cardHeld : null;
}

export function needsAdmin(s: AdminState | null): boolean {
  return !!s && s.missing.length > 0;
}
