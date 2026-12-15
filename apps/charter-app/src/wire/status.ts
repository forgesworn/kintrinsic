// Consuming the device STATUS feed (kind 31114) — the reverse of what
// `charterd` emits (`spec/contract.md` "Device STATUS feed"). Like REQUEST, the
// STATUS rumor is UNSIGNED on the wire, but the machine's schnorr signature
// lives on the SEAL (kind 13): the device seals STATUS with its own machine key
// (`build_status_wrap` → `nip59::wrap(rumor, machine_sk, ...)`), so authenticity
// = a valid machine-signed seal PLUS the author binding
// rumor.pubkey == seal.pubkey == payload.machine — the same binding charterd's
// `nip59::unwrap` enforces in the other direction. nip44 sealing ALONE is not
// authentication (the conversation key is symmetric ECDH, so anyone can encrypt
// a payload to the guardian's public key and self-declare any author), which is
// why the seal signature must be verified. The payload is numbers + enums
// only — never any child PII.

import { cleanWardText } from "../domain/wardText";
import { nip44, verifyEvent, type NostrEvent } from "nostr-tools";
import { decodeMinutes } from "../insights/minuteSet";
import { MAX_WRAP_JITTER_SECS } from "./request";
import { isValidTimeId } from "./times";
import type { ClauseKind } from "./types";

export const CHARTER_DEVICE_STATUS = 31114;
const SEAL = 13;

export type StatusSource = "guardian" | "device-only" | "unconstrained";
export type StatusLockReason = "schedule" | "budget" | "malformed" | "standdown";

/** Contract `StatusPayload` — one child's live state on one device. */
export interface DeviceStatus {
  v: 1;
  /** The child (== Signet dependantId / subject pubkey hex). */
  subject: string;
  /** The device this came from (== Pairing.machine pubkey hex). */
  machine: string;
  /** Unix SECONDS (device clock). */
  ts: number;
  dayKey: string;
  weekKey?: string;
  usedTodaySecs: number;
  /** Learning-bucket seconds today (present when a learning clause is in force). */
  learningTodaySecs?: number;
  /** True when the child has educational site apps in force but the device has
   *  no Chromium-family runtime to host them, so none of their windows can
   *  open. Reported because the alternative is silence: the device retries
   *  forever, so a guardian ticked a site and simply nothing happened. */
  siteRuntimeMissing?: boolean;
  /** This device's active-minutes journal today — MinuteSet base64url (240
   *  chars), the union-rule input (contract §USAGE_SYNC extension). Only ever
   *  set when it strictly decodes; malformed bitmaps are dropped at parse. */
  activeMinutesToday?: string;
  /** The minutes that drained this device's own budget today (learning
   *  excluded), same encoding: the pooled budget's union input (contract
   *  §USAGE_SYNC, chargeable minutes). Absent on an older device. */
  chargeableMinutesToday?: string;
  usedWeekSecs?: number;
  /** The limits actually in force on that device, so we can SHOW them rather
   *  than a blank. Limits set on the machine itself were invisible here, which
   *  read as "not selected" while the device enforced two hours. Read together
   *  with `source` to say both the rule and who set it. */
  dailyMinutes?: number;
  weeklyMinutes?: number;
  /**
   * Per-bucket spent seconds, day- and week-keyed (named times). Absent until
   * a `buckets` clause is in force; capped at 12 entries (mirrors
   * `MAX_BUCKETS`) — a payload claiming more is TRUNCATED on parse, not
   * rejected, since losing an otherwise-trustworthy STATUS over a malformed
   * tail would hide real numbers the guardian is owed. Never per-app detail —
   * that is where reflection tips into monitoring.
   */
  groups?: StatusGroup[];
  /** The id of the named time in force right now (contract §Times). Absent
   *  when the device is in Free time or locked, and on every pre-times payload
   *  — which is why absent must never be read as anything but "not a named
   *  time". */
  activeTime?: string;
  windowLeftSecs: number;
  quotaLeftSecs: number;
  effectiveSecs: number;
  locked: boolean;
  lockReason?: StatusLockReason;
  source: StatusSource;
  /** The device's Kintrinsic app versionCode — update state (#44). */
  appVersionCode?: number;
  /** The device's version as humans write it ("0.3.6"). Shown to the guardian;
   *  `appVersionCode` is what comparisons use. */
  appVersionName?: string;
  /** Set when a Kintrinsic update keeps failing — the guardian's only signal that
   *  the phone is stuck rather than merely slow. */
  updateHealth?: {
    packageName: string;
    versionCode?: number;
    attempts: number;
    sinceUnix: number;
    lastError?: string;
    /** The phone refused this update for good (Android): it is not retried
     *  before `retryAtUnix`. */
    terminal?: boolean;
    /** Unix seconds: the earliest the phone tries a terminal update again. */
    retryAtUnix?: number;
  };
  /**
   * An account of the last install window the guardian opened: when the phone
   * saw it open, when it shut, and what came through it. Scoped to the window
   * and nothing else — Kintrinsic reports what a loosening let through, never a
   * running feed of what a child installs.
   */
  installWindow?: {
    startedAt: number;
    endedAt?: number;
    changes: {
      pkg: string;
      label: string;
      kind: "installed" | "updated";
      at: number;
    }[];
  };
  /**
   * One-time QR-onboarding echo: the token from the pairing QR this device
   * scanned, present only for a short window after a fresh pairing. Matching
   * it against the outstanding QR is how the device gets bound without the
   * parent typing its code.
   */
  pairToken?: string;
  /** The device's installed launchable apps (package + label) — the guardian's
   *  app-picker source for per-app control (D3). Absent until reported. */
  apps?: AppRef[];
  /**
   * Foreground-screen seconds today that are not vouched for (a known,
   * non-root exe owner) AND not matched by any identity any of the child's
   * clauses currently name (charterd >= 0.7.5, honest attribution). Absent
   * when zero or unknown — a device that has never seen anything
   * unrecognised stays byte-identical to a pre-0.7.5 payload, and "absent"
   * must never be coerced to 0: that would claim a clean bill of health from
   * a device that simply hasn't reported.
   *
   * SCOPE — this is a FLOOR, not a total (contract's binding rule): a
   * ward-authored payload run by a root-owned interpreter (`java -jar
   * ~/x.jar`) is deliberately never counted, because that shape is
   * indistinguishable from a system app opening the child's own document.
   * No surface may present this number as a complete account of unvouched
   * software.
   */
  unrecognisedTodaySecs?: number;
  /**
   * Seconds spent, TODAY, in an `alwaysavailable` app while the device was
   * LOCKED (charterd/ward >= 2026-08-03). Absent when zero or unknown, never
   * coerced to 0. Android-only: the always-available clause that produces it
   * doesn't exist on Linux — the mirror image of `unrecognisedTodaySecs`,
   * which is Linux-only.
   *
   * CARRIED, NOT YET DISPLAYED (M1, review 2026-08-04): credited, parsed and
   * tested, but no surface reads it — the week-keyed pair below is what the
   * guardian's and ward's weekly lines actually render. Kept for a future
   * PER-DAY out-of-hours account ("just tonight") that will want this
   * already flowing over the wire.
   */
  outOfHoursTodaySecs?: number;
  /** Week-keyed twin of `outOfHoursTodaySecs`, for the weekly line ("3
   *  nights so far this week · 2h 15m") — see `outOfHoursLine` in
   *  `insights/usageHistory.ts`. Rolls with `usedWeekSecs`, not the day. */
  outOfHoursWeekSecs?: number;
  /** Count of distinct days this week that saw any out-of-hours use — the
   *  "3 nights" half of `outOfHoursLine`. */
  outOfHoursNightsWeek?: number;
  /**
   * Boots the device went through with NO warden running (ward >= 2026-08-07).
   * Absent when there have been none, which is the ordinary state.
   *
   * Android safe mode disables every third-party package, a Device Owner
   * included, so a safe-mode session leaves no tick, no lock and no report —
   * the phone comes back enforcing as though it never happened. The device
   * cannot witness its own absence, but it can count boots, and this is the
   * count of the ones it missed.
   *
   * A FLOOR and a fact, not an accusation: a flash, a restore or a
   * platform-level force-stop shows up here too. The honest reading is "the
   * warden was not running for N boots".
   */
  enforcementGap?: { unexplainedBoots: number; lastNoticedAt: number };
  /** An administrator PAUSED enforcement on the device (the Recovery tool) —
   *  nothing is being enforced right now, ON PURPOSE. Mirrors charterd's
   *  world-readable state file onto this wire, so a quiet feed during a
   *  pause is not mistaken for a dead device. `parseStatus` always fills
   *  this in (default `false`), even though the type leaves it optional for
   *  a `DeviceStatus` built some other way (e.g. test fixtures). */
  pausedByAdmin?: boolean;
  /** Seconds this LINUX device went WITHOUT a running warden before the
   *  daemon most recently came back. Deliberately a DIFFERENT field from
   *  `enforcementGap` above, which is Android's boot-count-shaped account of
   *  the same idea — the two platforms measure the gap differently.
   *  `parseStatus` always fills this in (default `0`, meaning "no such gap
   *  reported", not "reported as zero"). */
  enforcementGapSecs?: number;
  /** Consecutive relay polls, most recent run, where every relay in the
   *  device's set was unreachable. `0` is the ordinary state; a climbing
   *  count says the device's relay set itself has gone bad. `parseStatus`
   *  always fills this in (default `0`). */
  relayUnreachablePolls?: number;
  /** The device could not construct its own relay transport this run (an
   *  unusable machine secret) — cached clauses are still enforced, but
   *  nothing is being polled or published on the failed transport.
   *  `parseStatus` always fills this in (default `false`). */
  transportUnavailable?: boolean;
  /** Present and `true` only when the ward's usage record has failed to save
   *  continuously for five minutes or more — while it is `true` the ward
   *  holds the child's screen time PAUSED as a fail-safe, rather than risk
   *  enforcing against a count it can no longer trust. `parseStatus` always
   *  fills this in (default `false`), same posture as `pausedByAdmin` and
   *  `transportUnavailable` above. */
  usageUnsaved?: boolean;
  /** Android: true while the platform denies the app usage access, so it
   *  cannot count screen time. Absent on an older ward: no problem reported. */
  usageAccessOff?: boolean;
  /** Android: stored clause kinds the phone could not read. Only kinds this
   *  app knows are kept by name; anything else is "other", so a ward-sent
   *  string is never shown. */
  unreadableClauses?: (ClauseKind | "other")[];
  /** Android: the phone cannot read its record of screen time and is
   *  metering into a fresh one. */
  ledgerUnreadable?: boolean;
  /** Distinct clauses the device has refused since its warden started as
   *  signed more than two days before it was paired (at most 256). Absent
   *  when none, or on a ward that predates the count. */
  pairingFloorRefusals?: number;
  /** Android: packages a guardian rule names that the phone cannot block,
   *  because each is its home screen with no other to stand in. Only
   *  well-formed package names are kept. Absent when none. */
  unenforceableApps?: string[];
  /**
   * Present ONLY on the first STATUS a ward emits after its own wall clock
   * went below its previous emitted status's `ts` — and equal to that
   * previous `ts` (`status_emit.rs`'s forced backward-clock emit). This is
   * the ward's own signed marker that a lower `ts` is a genuine clock step,
   * not a relay replaying an old wrap out of order — see
   * `store/deviceStatusAdmit.ts`, which is the only reader. Absent on every
   * other STATUS, including an older ward's (pre-marker) and the ward's own
   * next ordinary heartbeat once its clock has moved on again.
   *
   * Superseded as the ORDERING signal by `seq` below (review round 3,
   * R2-2/R2-3) whenever both the incoming and the stored reading carry one:
   * `clockSteppedBackFrom` still decides whether the guardian shows the
   * "clock went backwards" note, but no longer decides which reading is
   * current once `seq` can.
   */
  clockSteppedBackFrom?: number;
  /**
   * A per-device sequence number (review round 3, R2-2/R2-3): a ward that
   * sends it guarantees it strictly increases across restarts, including a
   * wipe (seeded from wall-clock ms when its own state is fresh, so a wiped
   * ward still sorts after whatever it last sent). Closes the replay hole a
   * bare `ts` comparison left open — a genuine, ward-signed, but OLD status
   * (a clock step-back, or anything else) can be re-published by anyone (the
   * gift wrap is public on the relays) and, on `ts` alone, would out-rank a
   * newer reading forever. Ordering by `seq` instead makes that impossible,
   * because a replay's `seq` cannot be newer than what it already lost to.
   *
   * Optional and parsed tolerantly: an older ward (pre-`seq`, e.g. Android
   * until it adopts this) never sends it, and the guardian falls back to the
   * pre-existing `ts` + `clockSteppedBackFrom` rule for that device. See
   * `store/deviceStatusAdmit.ts` for the full admission rule.
   */
  seq?: number;
  /**
   * True only when fapolicyd is enforcing the app-lock rules for every ward
   * account on this LINUX machine; `false` when charterd is up but the lock
   * is not armed. Absent means either an Android ward (no such concept) or
   * an older Linux ward that predates the field — the guardian must show
   * nothing about it in that case, never read absence as "off". A new
   * charterd always sends one or the other, true or false.
   */
  appLockArmed?: boolean;
  /**
   * Android: adb is allowed right now (`DISALLOW_DEBUGGING_FEATURES` is not
   * set), read back from the platform. A ward that implements the `debugging`
   * clause always sends true or false; absent means an older ward, a Linux
   * ward, or junk, and must never read as either state. The guardian shows this
   * as the truth and the clause it sent only as an intention (see
   * `domain/debugging.ts`).
   */
  debuggingOpen?: boolean;
  /**
   * Android: the phone has a screen lock (PIN, pattern or password) right now.
   * `false` is a real, supported state (a ward with no lock). Absent means an
   * older ward or junk, and must never read as `false`: the screen-lock card is
   * hidden without it.
   */
  screenLockSecure?: boolean;
  /**
   * Android: the ward can reset the screen lock now. `false` while it waits for
   * the phone's next unlock (a PIN'd phone that has restarted). Absent = unknown,
   * never `false`.
   */
  screenLockResetReady?: boolean;
  /**
   * Android: whether the phone will take a reset at all. `false` means Android
   * refuses one on this device for good (it had a screen lock and was unlocked
   * before Kintrinsic became its Device Owner); only setting it up again from
   * a factory reset changes that, so no unlock will make it ready. Absent =
   * unknown, never `false`.
   */
  screenLockResetSupported?: boolean;
  /**
   * Android: the outcome the ward recorded for each of the last 16 screen-lock
   * resets, newest first, one entry per reset `id`. The guardian looks up the
   * `id` it sent. Absent when the ward has recorded none (or on junk); a
   * malformed entry is dropped on its own, never the whole list.
   */
  screenLockResets?: ScreenLockResetOutcome[];
}

/** One recorded outcome of a screen-lock reset — see `DeviceStatus.screenLockResets`. */
export interface ScreenLockResetOutcome {
  /** The reset `id` the guardian sent (32 lowercase hex). */
  id: string;
  /**
   * `accepted` | `applied` | `failed` | `not_ready` | `notice_failed` |
   * `rejected_time` | `superseded`. Kept as sent so a result a newer ward adds
   * is still shown (as unrecognised) rather than read as "waiting".
   */
  result: string;
  /** Unix seconds the ward recorded it. */
  at: number;
}

/** One installed launchable app on a device. */
export interface AppRef {
  pkg: string;
  label: string;
  /**
   * true only for an entry from a ward-writable scan dir (the managed
   * user's own `~/.local/share/applications` or `--user` flatpak exports,
   * charterd >= 0.7.5); absent (root-owned) otherwise. Flagging is what
   * makes SHOWING a ward-writable entry safe: the guardian is told plainly
   * it came from the ward's own writable area, never presented as if it
   * were an inventory the ward has no way to have altered.
   */
  userInstalled?: boolean;
  /**
   * true when the device is currently HIDING this app on the guardian's
   * orders (the `apps` clause's `hidden` list) — absent otherwise, never
   * coerced to `false`, matching `userInstalled` directly above.
   *
   * The device keeps REPORTING a hidden app rather than dropping it from the
   * inventory, and that is the whole point: an app that vanished from both
   * the tablet and the guardian's list would be unrecoverable — nothing left
   * anywhere to press "Put back" on.
   */
  hidden?: boolean;
}

/** One named-times bucket's spent seconds, day- and week-keyed. */
export interface StatusGroup {
  id: string;
  daySecs: number;
  weekSecs: number;
}

/** Cap mirrors `charter-schedule::MAX_BUCKETS`. */
const MAX_GROUPS = 12;

/** Validate the STATUS `groups` progress list. TRUNCATES to the cap rather
 *  than rejecting the whole payload on an over-long or partly-malformed tail. */
function parseGroups(v: unknown): StatusGroup[] | undefined {
  if (!Array.isArray(v)) return undefined;
  const out: StatusGroup[] = [];
  for (const e of v.slice(0, MAX_GROUPS)) {
    if (e && typeof e === "object") {
      const m = e as Record<string, unknown>;
      if (typeof m.id === "string" && m.id.length > 0 && isNonNegInt(m.daySecs) && isNonNegInt(m.weekSecs)) {
        out.push({ id: m.id, daySecs: m.daySecs, weekSecs: m.weekSecs });
      }
    }
  }
  return out.length ? out : undefined;
}

/** Validate the STATUS `apps` inventory (drop malformed entries; cap length). */
function parseApps(v: unknown): AppRef[] | undefined {
  if (!Array.isArray(v)) return undefined;
  const out: AppRef[] = [];
  for (const e of v.slice(0, 500)) {
    if (e && typeof e === "object") {
      const pkg = (e as Record<string, unknown>).pkg;
      const label = (e as Record<string, unknown>).label;
      if (typeof pkg === "string" && pkg && typeof label === "string") {
        const userInstalled = (e as Record<string, unknown>).userInstalled;
        const hidden = (e as Record<string, unknown>).hidden;
        out.push({
          pkg,
          label: cleanWardText(label) || pkg,
          ...(userInstalled === true ? { userInstalled: true as const } : {}),
          ...(hidden === true ? { hidden: true as const } : {}),
        });
      }
    }
  }
  return out.length ? out : undefined;
}

const SOURCES: StatusSource[] = ["guardian", "device-only", "unconstrained"];
const REASONS: StatusLockReason[] = ["schedule", "budget", "malformed", "standdown"];

function isHex(s: unknown): s is string {
  return typeof s === "string" && /^[0-9a-f]{64}$/.test(s);
}
function isNonNegInt(n: unknown): n is number {
  return typeof n === "number" && Number.isFinite(n) && n >= 0;
}

/** The ward keeps 16; a longer list is junk, so only the first 16 are read. */
const MAX_SCREEN_LOCK_RESETS = 16;

/**
 * Tolerant read of `screenLockResets`: anything but an array is absent; an
 * entry without a 32-hex `id`, a string `result` and a whole-number `at` is
 * dropped by itself. Never throws.
 */
function parseScreenLockResets(v: unknown): ScreenLockResetOutcome[] | undefined {
  if (!Array.isArray(v)) return undefined;
  const out: ScreenLockResetOutcome[] = [];
  for (const e of v.slice(0, MAX_SCREEN_LOCK_RESETS)) {
    if (typeof e !== "object" || e === null) continue;
    const r = e as Record<string, unknown>;
    if (typeof r.id !== "string" || !/^[0-9a-f]{32}$/.test(r.id)) continue;
    if (typeof r.result !== "string" || r.result === "") continue;
    if (!isNonNegInt(r.at) || !Number.isInteger(r.at)) continue;
    out.push({ id: r.id, result: r.result, at: r.at });
  }
  return out;
}

/**
 * Parse + validate a STATUS payload from a rumor's `content` JSON. Returns
 * `null` on any malformed field — a bad feed is dropped, never trusted.
 */
export function parseStatus(json: string): DeviceStatus | null {
  let o: Record<string, unknown>;
  try {
    o = JSON.parse(json) as Record<string, unknown>;
  } catch {
    return null;
  }
  if (o.v !== 1) return null;
  if (!isHex(o.subject) || !isHex(o.machine)) return null;
  if (!isNonNegInt(o.ts)) return null;
  if (typeof o.dayKey !== "string") return null;
  if (
    !isNonNegInt(o.usedTodaySecs) ||
    !isNonNegInt(o.windowLeftSecs) ||
    !isNonNegInt(o.quotaLeftSecs) ||
    !isNonNegInt(o.effectiveSecs)
  ) {
    return null;
  }
  if (typeof o.locked !== "boolean") return null;
  if (!SOURCES.includes(o.source as StatusSource)) return null;
  // An unrecognised lock reason DEGRADES; it does not invalidate the heartbeat.
  // Rejecting the whole payload made every future clause kind a trap: a phone on
  // newer firmware reporting a reason this build has never heard of would vanish
  // from the guardian's view entirely — no last-seen, no time-left — and read as
  // a dead phone rather than a new word. The field is display-only, and the rest
  // of the report is still perfectly good.
  const pairToken =
    typeof o.pairToken === "string" && /^[0-9a-zA-Z_-]{8,128}$/.test(o.pairToken)
      ? o.pairToken
      : undefined;
  return {
    v: 1,
    subject: o.subject,
    machine: o.machine,
    ts: o.ts,
    dayKey: o.dayKey,
    weekKey: typeof o.weekKey === "string" ? o.weekKey : undefined,
    usedTodaySecs: o.usedTodaySecs,
    learningTodaySecs: isNonNegInt(o.learningTodaySecs) ? o.learningTodaySecs : undefined,
    siteRuntimeMissing: o.siteRuntimeMissing === true ? true : undefined,
    activeMinutesToday:
      typeof o.activeMinutesToday === "string" && decodeMinutes(o.activeMinutesToday)
        ? o.activeMinutesToday
        : undefined,
    chargeableMinutesToday:
      typeof o.chargeableMinutesToday === "string" && decodeMinutes(o.chargeableMinutesToday)
        ? o.chargeableMinutesToday
        : undefined,
    usedWeekSecs: isNonNegInt(o.usedWeekSecs) ? o.usedWeekSecs : undefined,
    dailyMinutes: isNonNegInt(o.dailyMinutes) ? o.dailyMinutes : undefined,
    weeklyMinutes: isNonNegInt(o.weeklyMinutes) ? o.weeklyMinutes : undefined,
    groups: parseGroups(o.groups),
    appVersionCode: isNonNegInt(o.appVersionCode) ? o.appVersionCode : undefined,
    appVersionName:
      typeof o.appVersionName === "string" && o.appVersionName.length > 0 && o.appVersionName.length <= 32
        ? o.appVersionName
        : undefined,
    updateHealth: parseUpdateHealth(o.updateHealth),
    installWindow: parseInstallWindow(o.installWindow),
    // Tolerant: an id that isn't a well-formed named-time id is absent, not a
    // reason to drop the whole STATUS.
    activeTime: isValidTimeId(o.activeTime) ? o.activeTime : undefined,
    windowLeftSecs: o.windowLeftSecs,
    quotaLeftSecs: o.quotaLeftSecs,
    effectiveSecs: o.effectiveSecs,
    unrecognisedTodaySecs: isNonNegInt(o.unrecognisedTodaySecs) ? o.unrecognisedTodaySecs : undefined,
    outOfHoursTodaySecs: isNonNegInt(o.outOfHoursTodaySecs) ? o.outOfHoursTodaySecs : undefined,
    outOfHoursWeekSecs: isNonNegInt(o.outOfHoursWeekSecs) ? o.outOfHoursWeekSecs : undefined,
    outOfHoursNightsWeek: isNonNegInt(o.outOfHoursNightsWeek) ? o.outOfHoursNightsWeek : undefined,
    enforcementGap: parseEnforcementGap(o.enforcementGap),
    pausedByAdmin: o.pausedByAdmin === true,
    enforcementGapSecs: isNonNegInt(o.enforcementGapSecs) ? o.enforcementGapSecs : 0,
    relayUnreachablePolls: isNonNegInt(o.relayUnreachablePolls) ? o.relayUnreachablePolls : 0,
    transportUnavailable: o.transportUnavailable === true,
    usageUnsaved: o.usageUnsaved === true,
    usageAccessOff: o.usageAccessOff === true ? true : undefined,
    unreadableClauses: parseUnreadableClauses(o.unreadableClauses),
    ledgerUnreadable: o.ledgerUnreadable === true ? true : undefined,
    // Zero is the ordinary state, dropped like the other absent-not-zero counts.
    pairingFloorRefusals:
      isNonNegInt(o.pairingFloorRefusals) && Number.isInteger(o.pairingFloorRefusals) && o.pairingFloorRefusals > 0
        ? Math.min(o.pairingFloorRefusals, 256)
        : undefined,
    unenforceableApps: parsePackageList(o.unenforceableApps),
    // Tolerant: absent (an older ward, or any ordinary heartbeat) parses as
    // undefined, never coerced to 0 — 0 would itself be a valid `ts` to have
    // stepped back from and must not be confused with "not reported".
    clockSteppedBackFrom: isNonNegInt(o.clockSteppedBackFrom) ? o.clockSteppedBackFrom : undefined,
    // Tolerant, same reasoning as clockSteppedBackFrom above: absent (an
    // older ward, or any ordinary heartbeat that predates this field) parses
    // as undefined, never coerced to 0 — 0 is a valid sequence value.
    seq: isNonNegInt(o.seq) ? o.seq : undefined,
    // Strictly typed: a non-boolean (a stray string, a number, anything else
    // a malformed or future payload might send) is treated as absent, same
    // posture as every other tolerant field here — never coerced to `false`,
    // which would read as "unarmed" for a ward that simply sent junk.
    appLockArmed: typeof o.appLockArmed === "boolean" ? o.appLockArmed : undefined,
    // Same posture as appLockArmed: a non-boolean is absent, never `false`.
    debuggingOpen: typeof o.debuggingOpen === "boolean" ? o.debuggingOpen : undefined,
    // Same posture again: a wrong type is absent, never `false`.
    screenLockSecure: typeof o.screenLockSecure === "boolean" ? o.screenLockSecure : undefined,
    screenLockResetReady:
      typeof o.screenLockResetReady === "boolean" ? o.screenLockResetReady : undefined,
    screenLockResetSupported:
      typeof o.screenLockResetSupported === "boolean" ? o.screenLockResetSupported : undefined,
    screenLockResets: parseScreenLockResets(o.screenLockResets),
    locked: o.locked,
    lockReason: REASONS.includes(o.lockReason as StatusLockReason)
      ? (o.lockReason as StatusLockReason)
      : undefined,
    source: o.source as StatusSource,
    pairToken,
    apps: parseApps(o.apps),
  };
}

/**
 * Unwrap a gift-wrapped (1059) STATUS the device sealed to the guardian:
 * decrypt wrap → seal → rumor with the guardian secret key, AUTHENTICATE the
 * machine (the seal's schnorr sig — the only device signature on this wire —
 * plus rumor.pubkey == seal.pubkey == payload.machine, so nobody can attribute
 * a forged status to a device whose key they don't hold), confirm the rumor is
 * a kind-31114 charter STATUS, and parse it. The rumor's author (== the seal
 * author) is the emitting DEVICE — returned so the PWA can attribute per device.
 * Returns `null` on any decrypt / verify / kind / freshness / parse failure
 * (never throws).
 */
export function unwrapStatus(
  wrap: NostrEvent,
  recipientSk: Uint8Array,
  nowSecs: number = Math.floor(Date.now() / 1000),
): DeviceStatus | null {
  try {
    // Jitter: wraps are backdated; drop one too far from now in either direction
    // (the same window charterd's nip59::unwrap enforces on its side).
    if (Math.abs(nowSecs - wrap.created_at) > MAX_WRAP_JITTER_SECS) return null;
    const seal: NostrEvent = JSON.parse(
      nip44.decrypt(wrap.content, nip44.getConversationKey(recipientSk, wrap.pubkey)),
    );
    if (seal.kind !== SEAL) return null;
    // The seal is the machine's SIGNED event — verify it (id + schnorr sig).
    // Without this, nip44 decryption alone would accept a payload sealed by ANY
    // keypair the attacker controls, self-declaring an arbitrary author.
    if (!verifyEvent(seal)) return null;
    const rumor: NostrEvent = JSON.parse(
      nip44.decrypt(seal.content, nip44.getConversationKey(recipientSk, seal.pubkey)),
    );
    if (rumor.kind !== CHARTER_DEVICE_STATUS) return null;
    // The sealed (signed) author must equal the rumor author — no forged sender.
    if (rumor.pubkey !== seal.pubkey) return null;
    const status = parseStatus(rumor.content);
    // The rumor author is the device; the payload's `machine` must match it, so a
    // relay can't attribute one device's status to another.
    if (status && status.machine !== rumor.pubkey) return null;
    return status;
  } catch {
    return null;
  }
}

/**
 * Fail-quiet like the rest: an unparseable account is "no signal". Deliberately
 * NOT "no changes" — showing a confident "nothing was installed" off a block we
 * failed to read would be the one wrong answer here, because it is the answer a
 * guardian would act on.
 *
 * Capped at 200 entries. A window is at most an hour, so a longer list is a
 * malformed or hostile payload rather than a real account.
 */
/**
 * A zero count is NOT a gap — it is the ordinary state, and the sheet must not
 * grow a "0 unwarded boots" line the moment a device reports the field at all.
 * Dropped rather than coerced, exactly like the other absent-not-zero meters.
 */
function parseEnforcementGap(o: unknown): DeviceStatus["enforcementGap"] {
  if (typeof o !== "object" || o === null) return undefined;
  const m = o as Record<string, unknown>;
  if (!isNonNegInt(m.unexplainedBoots) || m.unexplainedBoots === 0) return undefined;
  if (!isNonNegInt(m.lastNoticedAt)) return undefined;
  return { unexplainedBoots: m.unexplainedBoots, lastNoticedAt: m.lastNoticedAt };
}

function parseInstallWindow(o: unknown): DeviceStatus["installWindow"] {
  if (typeof o !== "object" || o === null) return undefined;
  const m = o as Record<string, unknown>;
  if (!isNonNegInt(m.startedAt)) return undefined;
  if (!Array.isArray(m.changes)) return undefined;
  const changes = m.changes
    .slice(0, 200)
    .map((c) => {
      if (typeof c !== "object" || c === null) return null;
      const e = c as Record<string, unknown>;
      if (typeof e.pkg !== "string" || e.pkg.length === 0 || e.pkg.length > 255) return null;
      if (e.kind !== "installed" && e.kind !== "updated") return null;
      if (!isNonNegInt(e.at)) return null;
      const label =
        typeof e.label === "string" && e.label.length > 0 && e.label.length <= 100
          ? cleanWardText(e.label) || e.pkg
          : e.pkg;
      const kind: "installed" | "updated" = e.kind;
      return { pkg: e.pkg, label, kind, at: e.at };
    })
    .filter((c): c is NonNullable<typeof c> => c !== null);
  return {
    startedAt: m.startedAt,
    endedAt: isNonNegInt(m.endedAt) ? m.endedAt : undefined,
    changes,
  };
}

/** Fail-quiet: an unparseable health block means "no signal", never an error. */
function parseUpdateHealth(o: unknown): DeviceStatus["updateHealth"] {
  if (typeof o !== "object" || o === null) return undefined;
  const m = o as Record<string, unknown>;
  if (typeof m.packageName !== "string" || m.packageName.length === 0) return undefined;
  if (!isNonNegInt(m.attempts) || !isNonNegInt(m.sinceUnix)) return undefined;
  return {
    packageName: m.packageName,
    versionCode: isNonNegInt(m.versionCode) ? m.versionCode : undefined,
    attempts: m.attempts,
    sinceUnix: m.sinceUnix,
    lastError:
      typeof m.lastError === "string" && m.lastError.length > 0 && m.lastError.length <= 200
        ? cleanWardText(m.lastError)
        : undefined,
    ...(m.terminal === true
      ? { terminal: true, ...(isNonNegInt(m.retryAtUnix) ? { retryAtUnix: m.retryAtUnix } : {}) }
      : {}),
  };
}

const CLAUSE_KINDS: readonly ClauseKind[] = [
  "schedule", "budget", "content", "apps", "learning", "apprules", "tethering", "debugging", "update",
  "lifeline", "buckets", "maintenance", "gift", "standdown", "listening", "alwaysavailable", "times",
  "connections",
];

const PACKAGE_NAME = /^[A-Za-z][A-Za-z0-9_]*(\.[A-Za-z][A-Za-z0-9_]*)+$/;

/** Well-formed Android package names only, deduplicated; undefined when none. */
function parsePackageList(v: unknown): string[] | undefined {
  if (!Array.isArray(v)) return undefined;
  const out = v
    .slice(0, 64)
    .filter((p): p is string => typeof p === "string" && p.length <= 255 && PACKAGE_NAME.test(p));
  return out.length ? [...new Set(out)] : undefined;
}

/** Known kinds by name, anything else (a newer kind, a number, junk) as "other". */
function parseUnreadableClauses(v: unknown): (ClauseKind | "other")[] | undefined {
  if (!Array.isArray(v) || v.length === 0) return undefined;
  const out = v
    .slice(0, 64)
    .map((k) => (CLAUSE_KINDS.includes(k as ClauseKind) ? (k as ClauseKind) : ("other" as const)));
  return [...new Set(out)];
}
