import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useReducer,
  useRef,
  useState,
  type ReactNode,
} from "react";
import type {
  ActivityEvent,
  ActivityOutcome,
  Budget,
  Child,
  ChildRequest,
  AppOpenGranted,
  Device,
  DeviceDebugging,
  DeviceScreenLockReset,
  PairingState,
  Policy,
  RequestKind,
  Schedule,
  SignerKind,
  SignerState,
  WebPolicy,
  AppsPolicy,
  BucketsPolicy,
  LearningPolicy,
  ListeningPolicy,
  Lifeline,
  NamedTime,
  Tethering,
  Connections,
  AlwaysAvailablePolicy,
} from "../domain/types";
import {
  SPLITTABLE_CONTROLS,
  pickOverrides,
  mergeOverrides,
  type PolicyOverride,
} from "../domain/effectivePolicy";
import type { FreeGroupRecord } from "../domain/namedTimes";
import { timeLabelFor } from "../domain/times";
import { resolveChildTz } from "../domain/childTz";
import { composeDeviceHold } from "../domain/appHolds";
import { removeAnywayPlan } from "../domain/removeAnyway";
import { lifelineSendable } from "../domain/emergencyCall";
import { raceRefresh, REFRESH_OFFLINE_NOTICE } from "../domain/refreshDeadline";
import { appOpenRequestToCard, timeExtendRequestToCard } from "../domain/requestCards";
import { askedApp, askedAppText, wardLabelNote } from "../domain/askedApp";
import { decisionTiming } from "./decisionTiming";
import { devicesToRelease } from "./releaseOnRemove";
import { runApproveAppOpenFlow } from "./approveAppOpenFlow";
import { getPublicKey, SimplePool } from "nostr-tools";
import { localRelayAuth } from "../signer/relayAuth";
import { fetchAllReleaseManifests } from "../release/fetchReleases";
import {
  allFollowRedirects,
  pickInstallUrl,
  WARD_FOLLOWS_REDIRECTS_FROM,
  type ReleaseManifest,
} from "../release/releaseEvent";
import { SignerCancelled, type ConfirmGate } from "../signer/mockSigner";
import { NOT_CONNECTED_MESSAGE } from "../signer/disconnectedSigner";
import type { DecisionContext, GiftOptions, InstallDecision, SignOutcome, Signer } from "../signer/Signer";
import { catalogLookup } from "../data/appCatalog";
import {
  guardianPubkeyHex,
  loadOrCreateGuardianKey,
  stageGuardianKey,
} from "../signer/guardianKey";
import { resolveChildTarget } from "../signer/resolveChild";
import {
  clauseDeliveryPrecheck,
  queuedSendLine,
  undeliveredNote,
  waitingAnswerNote,
  type ClauseDelivery,
  type SendResult,
} from "./clauseDelivery";
import { admitStatus } from "./statusAdmission";
import { reviveState } from "./reviveState";
import { unclaimedDevices, type UnclaimedDevice } from "./unclaimedDevices";
import { forgetPairToken, livePairTokens, rememberPairToken } from "./pairTokens";
import { readyResends, type PendingResend } from "./resendOnClaim";
import { DEFAULT_RELAYS } from "../signer/config";
import { allPairingRelays, deviceRelays } from "../signer/pairingRelays";
import { backfillLegacyRelays } from "./pairingMigration";
import { standingFor, standingNote } from "../domain/standing";
import { selectSigner } from "../signer/selectSigner";
import { bootSignerState } from "../signer/signerMode";
import { mintPairToken } from "../signer/guardianPairing";
import { parseDevicePairingCode } from "../wire/deviceCode";
import type { AppOpenWindow } from "../wire/grant";
import type { DeviceRequest } from "../wire/request";
import type { DeviceAudit, DeviceEmergencyCall, DeviceEmergencyControl, DeviceOverride } from "../wire/audit";
import {
  emergencyCallSummary,
  emergencyControlSummary,
  overrideSummary,
  type ReleasedNote,
} from "../domain/overrideSummary";
import type { DeviceStatus } from "../wire/status";
import { ingestWrap } from "./ingestWrap";
import { ConsumeQueue, drainLocalInbox } from "./localDrain";
import {
  addRecord,
  applyStates,
  idsToPoll,
  linkRecords,
  recordsOf,
  type LocalWrapRecord,
} from "./localDelivery";
import { localConsume, localDelivery, localInbox } from "../carrier/localLink";
import { readLocalRoute, sameLocalRoute, type LocalRouteView } from "../carrier/localRoute";
import {
  QueuedForHomeNetworkError,
  failedDeviceText,
  type LocalRouteHooks,
  type RoutedWrap,
} from "../signer/routePublish";
import type { UpdateManifest } from "../wire/types";
import {
  fetchManifest,
  fetchDebManifest,
  linuxUpdateOffer,
  APK_PATH,
  type DebManifest,
} from "./updateCheck";
import { makeEmpty, makeSeed } from "../data/seed";
import { decisionPath } from "./decisionGate";
import { nextCursor, readWindow } from "./relayWindow";
import { statusFor, type StatusForResult } from "./statusFor";
import {
  emptyUsageHistory,
  pruneHistory,
  recordUsage,
  type UsageHistory,
} from "../insights/usageHistory";
import { buildUsageSyncForDevice } from "../wire/usageSync";
import { mergeDeviceStatus, type LiveDeviceStatus } from "./deviceStatusAdmit";
import { isAskExpired } from "../domain/askExpiry";
import {
  findReleased,
  liveReleased,
  pressOrder,
  pruneReleased,
  withoutExpiredReleased,
  releasedRelays,
  withReleased,
  withoutReleased,
  type ReleasedDevice,
} from "./releasedDevices";
import { onReleaseGraceEnd, settleReleaseGrace, startReleaseGrace } from "./releaseGrace";
import { pushCarrierRoster } from "../carrier/bridge";

export { isSetUp, statusFor } from "./statusFor";
export type { StatusForResult } from "./statusFor";
export { liveStatusFor, freshestStatusFor } from "./liveStatus";
export type { DeviceStatus } from "../wire/status";
export type { LiveDeviceStatus } from "./deviceStatusAdmit";

// ---------------------------------------------------------------------------
// State + persistence
// ---------------------------------------------------------------------------

export interface CharterState {
  children: Child[];
  requests: ChildRequest[];
  activity: ActivityEvent[];
  signer: SignerState;
  /** Wraps handed to the carrier for home-network delivery, with what the
   *  ward's ACK said (see ./localDelivery). Bounded; absent in older saves. */
  localDeliveries?: LocalWrapRecord[];
  /** Devices the guardian disconnected in the last 14 days (see
   *  ./releasedDevices). Lets a press the ward made before the disconnect
   *  still reach Activity. Absent in older saves, which means none. */
  releasedDevices?: ReleasedDevice[];
}

// v2: the production default is now an empty (clean) state, so bump the key —
// every prior visitor was seeded with the demo family under v1; reading a fresh
// key gives them the real onboarding on next load instead of stale sample data.
// Exported so tests can seed/read the exact key `persist`/`loadState` use,
// rather than duplicating the literal string.
export const STORAGE_KEY = "charter.state.v2";
const USAGE_KEY = "charter.usage.v1";

/** The activity-log phrase for the one-tap app.open window a guardian just
 *  picked (`approveAppOpen`). */
const APP_OPEN_WINDOW_PHRASE: Record<AppOpenWindow, string> = {
  "30m": "for 30 minutes",
  "1h": "for 1 hour",
  restOfDay: "until tonight",
};

/** Ceiling on the remembered-wrap set. One device heartbeats about 1440 times a
 *  day and each sweep re-reads the whole day, so this has to cover a family's
 *  day or every sweep decrypts the excess again. Bounded so a session left open
 *  for a week cannot grow it without limit. */
const HANDLED_WRAPS_MAX = 10_000;

/** Drop the oldest ids once the set is over its ceiling. Sets iterate in
 *  insertion order, so the front of it is the oldest thing we know about — and
 *  anything dropped is at worst decrypted once more, never lost. */
function trimHandled(handled: Map<string, unknown>): void {
  if (handled.size <= HANDLED_WRAPS_MAX) return;
  const excess = handled.size - HANDLED_WRAPS_MAX;
  let dropped = 0;
  for (const id of handled.keys()) {
    if (dropped >= excess) break;
    handled.delete(id);
    dropped += 1;
  }
}

/** Where an unusable persisted household is kept. Written once and never
 *  overwritten, so the FIRST damaged blob — the one closest to the family's
 *  real data — is the one that survives for recovery. */
export const BROKEN_STATE_KEY = `${STORAGE_KEY}.broken`;

function loadState(): CharterState {
  try {
    const revived = reviveState(localStorage.getItem(STORAGE_KEY), makeEmpty() as CharterState);
    if (revived.kind === "ok") {
      // Recover legacy Trotters pairings once, matching the wardens' upgrade
      // migration. Persist immediately so a later manual relay choice survives
      // reloads even if nothing else in the household changes.
      const { children, changed } = backfillLegacyRelays(revived.state.children);
      // A disconnected device's record (and the child's name in it) is dropped
      // once its 14 days are up, so it does not linger in storage or backups.
      const pruned = pruneReleased(revived.state, Date.now());
      if (!changed && pruned === revived.state) return revived.state;
      const migrated = { ...pruned, children };
      persist(migrated);
      return migrated;
    }
    if (revived.kind === "broken") {
      // Set it aside BEFORE the persist-on-change effect writes an empty
      // household over it (see ./reviveState).
      try {
        if (localStorage.getItem(BROKEN_STATE_KEY) === null) {
          localStorage.setItem(BROKEN_STATE_KEY, revived.raw);
        }
      } catch {
        // Quota — the likeliest cause of the damage in the first place. If it
        // can't be copied aside, the original must not be written over either.
        persistenceFrozen = true;
      }
      console.warn(
        `Kintrinsic: the saved family data could not be read; it is kept under "${BROKEN_STATE_KEY}". Restore your backup from Family.`,
      );
    }
  } catch {
    // Unavailable storage — fall through to the default below.
  }
  // Production starts CLEAN (straight into "Add your first child"); the sample
  // family is a dev-only convenience so the UI is explorable while building.
  return import.meta.env.PROD ? makeEmpty() : makeSeed();
}

/** Raw persisted-state passthrough for the FULL backup (key + household). */
export function exportPersistedState(): string | null {
  try {
    const raw = localStorage.getItem(STORAGE_KEY);
    return raw === null ? null : withoutExpiredReleased(raw, Date.now());
  } catch {
    return null;
  }
}

/** Once a restored household is written, the live (pre-restore) in-memory
 *  state must NEVER persist over it — the persist-on-change effect fires on
 *  the signer update from restoreGuardianKey and would clobber the restore
 *  (found on-metal 2026-07-23: "still prompting for my first child's name").
 *  Frozen until the reload that follows every restore. */
let persistenceFrozen = false;

/** Install a restored household state. Throws on garbage BEFORE clobbering;
 *  freezes further persistence — the caller reloads the app so the store
 *  boots from the restored state. */
export function importPersistedState(json: string): void {
  stageRestoredHousehold(json);
}

/**
 * Write a restored household and read it back, with persistence frozen so the
 * live state cannot write over it. Returns the undo, which puts the previous
 * household back and the freeze as it was: one set on purpose while loading,
 * or by an earlier restore still waiting for its reload, stays set. Throws,
 * having undone everything,
 * when the backup's household is unusable or did not land.
 */
function stageRestoredHousehold(json: string): () => void {
  if (reviveState(json, makeEmpty() as CharterState).kind !== "ok") {
    throw new Error("that backup's family data is not usable");
  }
  let previous: string | null = null;
  try {
    previous = localStorage.getItem(STORAGE_KEY);
  } catch {
    // Unreadable storage: the write below will fail too and be reported.
  }
  const wasFrozen = persistenceFrozen;
  const undo = () => {
    try {
      if (previous === null) localStorage.removeItem(STORAGE_KEY);
      else localStorage.setItem(STORAGE_KEY, previous);
    } catch {
      // Nothing more to do: the old household is still in memory, and
      // persistence, unless it was frozen before, writes it at the next change.
    }
    persistenceFrozen = wasFrozen;
  };
  persistenceFrozen = true;
  try {
    localStorage.setItem(STORAGE_KEY, json);
    if (localStorage.getItem(STORAGE_KEY) !== json) throw new Error("read back differs");
  } catch {
    undo();
    throw new Error("Couldn't save the restored family on this device (storage may be full). Nothing was changed.");
  }
  return undo;
}

/** True when the state really reached storage. The home-network inbox is only
 *  told it may forget a wrap once the state that holds its result is written. */
function persist(state: CharterState): boolean {
  if (persistenceFrozen) return false; // a restored household is on disk — reload owns the truth
  try {
    localStorage.setItem(STORAGE_KEY, JSON.stringify(pruneReleased(state, Date.now())));
    return true;
  } catch {
    // Storage full / private mode — non-fatal for the demo.
    return false;
  }
}

// ---------------------------------------------------------------------------
// Reducer
// ---------------------------------------------------------------------------

type Action =
  | { type: "ADD_CHILD"; child: Child }
  | { type: "EDIT_CHILD"; childId: string; name: string; color?: string }
  | { type: "MOVE_CHILD"; childId: string; direction: -1 | 1 }
  | { type: "REMOVE_CHILD"; childId: string }
  | { type: "ADD_DEVICE"; childId: string; device: Device }
  | {
      type: "SET_DEVICE_PAIRING";
      childId: string;
      deviceId: string;
      pairing: PairingState;
      pairedAt?: number;
      devicePubkey?: string | null;
      /** Set on a NEW pairing (the relays that pairing actually used).
       *  Omitted preserves whatever the device already had — never reset to
       *  the current defaults just because the pairing state changed. */
      relays?: string[];
      relaysUpdatedAt?: number;
    }
  | { type: "REMOVE_DEVICE"; childId: string; deviceId: string }
  | { type: "SET_DEVICE_LAST_SEEN"; machine: string; lastSeenAt: number }
  | { type: "SET_DEVICE_RELEASE_PENDING"; childId: string; deviceId: string; pending: Device["releasePending"] }
  | { type: "MARK_LIFELINE_STATED"; childId: string; devicePubkeys: string[] }
  | { type: "SET_DEVICE_DEBUGGING"; childId: string; deviceId: string; debugging: DeviceDebugging }
  | { type: "SET_DEVICE_SCREEN_LOCK_RESET"; childId: string; deviceId: string; reset: DeviceScreenLockReset }
  | { type: "SET_POLICY"; childId: string; policy: Policy }
  /** Lay `patch` over the policy as it is NOW (created with `scope` if it is
   *  gone), so a save never writes back a stale copy of what it didn't touch. */
  | { type: "PATCH_POLICY"; childId: string; policyId: string; scope: Policy["scope"]; patch: Partial<Policy> }
  | { type: "ADD_POLICY"; childId: string; policy: Policy }
  | { type: "REMOVE_POLICY"; childId: string; policyId: string }
  | { type: "SET_POLICY_REMOVAL_PENDING"; childId: string; policyId: string; pending: Policy["removalPending"] }
  | { type: "ADD_REQUEST"; request: ChildRequest }
  | { type: "SET_REQUEST_STATUS"; id: string; status: ChildRequest["status"] }
  | { type: "SET_REQUEST_CHOSEN_MINUTES"; id: string; minutes: number }
  | { type: "SET_REQUEST_APP_OPEN_GRANTED"; id: string; granted: AppOpenGranted }
  | { type: "ADD_ACTIVITY"; event: ActivityEvent }
  | { type: "RECORD_LOCAL_WRAP"; record: LocalWrapRecord }
  | { type: "APPLY_LOCAL_DELIVERY"; states: Parameters<typeof applyStates>[1] }
  | { type: "LINK_LOCAL_WRAPS"; wraps: string[]; reqId: string }
  | { type: "SET_SIGNER"; signer: SignerState };

function mapDevice(
  child: Child,
  deviceId: string,
  fn: (d: Device) => Device,
): Child {
  return {
    ...child,
    devices: child.devices.map((d) => (d.id === deviceId ? fn(d) : d)),
  };
}

function upsertPolicy(child: Child, policy: Policy): Child {
  const exists = child.policies.some((p) => p.id === policy.id);
  const policies = exists
    ? child.policies.map((p) => (p.id === policy.id ? policy : p))
    : [...child.policies, policy];
  return { ...child, policies };
}

// Exported for `store.test.ts` — a plain, side-effect-free state transition
// function, so the M-1 "chosen amount survives a failed send + remount"
// regression can be exercised at the data layer without rendering React.
export function reducer(state: CharterState, action: Action): CharterState {
  switch (action.type) {
    case "ADD_CHILD":
      return { ...state, children: [...state.children, action.child] };
    case "EDIT_CHILD":
      return {
        ...state,
        children: state.children.map((c) =>
          c.id === action.childId
            ? { ...c, name: action.name, color: action.color ?? c.color }
            : c,
        ),
      };
    case "MOVE_CHILD": {
      const from = state.children.findIndex((c) => c.id === action.childId);
      const to = from + action.direction;
      if (from < 0 || to < 0 || to >= state.children.length) return state;
      const children = [...state.children];
      [children[from], children[to]] = [children[to], children[from]];
      return { ...state, children };
    }
    case "REMOVE_CHILD": {
      const gone = state.children.find((c) => c.id === action.childId);
      return {
        ...state,
        children: state.children.filter((c) => c.id !== action.childId),
        requests: state.requests.filter((r) => r.childId !== action.childId),
        // The child's record goes, but a press its phone made just before the
        // disconnect must still be attributable (see ./releasedDevices).
        ...(gone ? { releasedDevices: withReleased(state.releasedDevices, gone, gone.devices, Date.now()) } : {}),
      };
    }
    case "ADD_DEVICE":
      return {
        ...state,
        children: state.children.map((c) =>
          c.id === action.childId
            ? { ...c, devices: [...c.devices, action.device] }
            : c,
        ),
      };
    case "SET_DEVICE_PAIRING": {
      const owner = state.children.find((c) => c.id === action.childId);
      const before = owner?.devices.find((d) => d.id === action.deviceId);
      // Disconnecting a device that had a key: remember it for the grace
      // period. Pairing a key again (this device or another) forgets it.
      let releasedDevices = state.releasedDevices;
      if (action.devicePubkey === null && owner && before?.devicePubkey) {
        releasedDevices = withReleased(releasedDevices, owner, [before], Date.now());
      } else if (typeof action.devicePubkey === "string") {
        releasedDevices = withoutReleased(releasedDevices, action.devicePubkey) ?? releasedDevices;
      }
      return {
        ...state,
        ...(releasedDevices !== state.releasedDevices ? { releasedDevices } : {}),
        children: state.children.map((c) =>
          c.id === action.childId
            ? mapDevice(c, action.deviceId, (d) => {
              const devicePubkey =
                action.devicePubkey !== undefined ? action.devicePubkey : d.devicePubkey;
              return {
                ...d,
                pairing: action.pairing,
                pairedAt: action.pairedAt ?? d.pairedAt,
                devicePubkey,
                relays: action.relays !== undefined ? action.relays : d.relays,
                relaysUpdatedAt: action.relaysUpdatedAt ?? (action.relays ? 0 : d.relaysUpdatedAt),
                // A disconnected or re-pairing device is no longer the one we
                // opened debugging on; never carry that record across. Nor
                // across a new key: a clause sent to the old key can never
                // reach the new one, so the record would wait for ever.
                debugging:
                  action.pairing === "paired" && devicePubkey === d.devicePubkey
                    ? d.debugging
                    : undefined,
                // Likewise: a reset sent to the old key can never be answered
                // by the new one.
                screenLockReset:
                  action.pairing === "paired" && devicePubkey === d.devicePubkey
                    ? d.screenLockReset
                    : undefined,
                // A lifeline sent to the old key says nothing of the new one.
                lifelineStated:
                  action.pairing === "paired" && devicePubkey === d.devicePubkey
                    ? d.lifelineStated
                    : undefined,
              };
            })
            : c,
        ),
      };
    }
    case "SET_DEVICE_DEBUGGING":
      // Monotonic like the ward's own rule: an older send never replaces a newer record.
      return {
        ...state,
        children: state.children.map((c) =>
          c.id === action.childId
            ? mapDevice(c, action.deviceId, (d) =>
                action.debugging.issuedAt >= (d.debugging?.issuedAt ?? 0)
                  ? { ...d, debugging: action.debugging }
                  : d,
              )
            : c,
        ),
      };
    case "SET_DEVICE_SCREEN_LOCK_RESET":
      // Newest send wins; an older one never replaces a newer record.
      return {
        ...state,
        children: state.children.map((c) =>
          c.id === action.childId
            ? mapDevice(c, action.deviceId, (d) =>
                action.reset.issuedAt >= (d.screenLockReset?.issuedAt ?? 0)
                  ? { ...d, screenLockReset: action.reset }
                  : d,
              )
            : c,
        ),
      };
    case "REMOVE_DEVICE": {
      const owner = state.children.find((c) => c.id === action.childId);
      const gone = owner?.devices.find((d) => d.id === action.deviceId);
      return {
        ...state,
        ...(owner && gone?.devicePubkey
          ? { releasedDevices: withReleased(state.releasedDevices, owner, [gone], Date.now()) }
          : {}),
        children: state.children.map((c) =>
          c.id === action.childId
            ? { ...c, devices: c.devices.filter((d) => d.id !== action.deviceId) }
            : c,
        ),
      };
    }
    // Keyed by machine pubkey (the STATUS feed's identity), not deviceId — a
    // heartbeat arrives attributed only to the emitting device's key.
    case "MARK_LIFELINE_STATED":
      return {
        ...state,
        children: state.children.map((c) =>
          c.id === action.childId
            ? {
                ...c,
                devices: c.devices.map((d) =>
                  d.devicePubkey && action.devicePubkeys.includes(d.devicePubkey) ? { ...d, lifelineStated: true } : d,
                ),
              }
            : c,
        ),
      };
    case "SET_DEVICE_RELEASE_PENDING":
      return {
        ...state,
        children: state.children.map((c) =>
          c.id === action.childId
            ? mapDevice(c, action.deviceId, (d) => {
                const { releasePending: _old, ...rest } = d;
                void _old;
                return action.pending ? { ...rest, releasePending: action.pending } : rest;
              })
            : c,
        ),
      };
    case "SET_DEVICE_LAST_SEEN":
      // Monotonic: "last seen" only ever moves forward. Relay/poll delivery is
      // not guaranteed chronological (the loop re-queries a rolling window every
      // tick), so an older STATUS arriving after a newer one must not drag the
      // timestamp backwards — that would flicker a live device as "gone dark",
      // the exact audit-gap signal this field exists to provide.
      return {
        ...state,
        children: state.children.map((c) =>
          c.devices.some(
            (d) =>
              d.devicePubkey === action.machine &&
              action.lastSeenAt > (d.lastSeenAt ?? 0),
          )
            ? {
                ...c,
                devices: c.devices.map((d) =>
                  d.devicePubkey === action.machine &&
                  action.lastSeenAt > (d.lastSeenAt ?? 0)
                    ? { ...d, lastSeenAt: action.lastSeenAt }
                    : d,
                ),
              }
            : c,
        ),
      };
    case "SET_POLICY":
    case "ADD_POLICY":
      return {
        ...state,
        children: state.children.map((c) =>
          c.id === action.childId ? upsertPolicy(c, action.policy) : c,
        ),
      };
    case "PATCH_POLICY":
      return {
        ...state,
        children: state.children.map((c) => {
          if (c.id !== action.childId) return c;
          const cur = c.policies.find((p) => p.id === action.policyId);
          return upsertPolicy(c, { ...(cur ?? { id: action.policyId, scope: action.scope }), ...action.patch });
        }),
      };
    case "SET_POLICY_REMOVAL_PENDING":
      return {
        ...state,
        children: state.children.map((c) =>
          c.id === action.childId
            ? {
                ...c,
                policies: c.policies.map((p) => {
                  if (p.id !== action.policyId) return p;
                  const { removalPending: _old, ...rest } = p;
                  void _old;
                  return action.pending ? { ...rest, removalPending: action.pending } : rest;
                }),
              }
            : c,
        ),
      };
    case "REMOVE_POLICY":
      return {
        ...state,
        children: state.children.map((c) =>
          c.id === action.childId
            ? {
                ...c,
                policies: c.policies.filter((p) => p.id !== action.policyId),
              }
            : c,
        ),
      };
    case "ADD_REQUEST":
      return { ...state, requests: [action.request, ...state.requests] };
    case "SET_REQUEST_STATUS":
      return {
        ...state,
        requests: state.requests.map((r) =>
          r.id === action.id ? { ...r, status: action.status } : r,
        ),
      };
    case "SET_REQUEST_CHOSEN_MINUTES":
      return {
        ...state,
        requests: state.requests.map((r) =>
          r.id === action.id ? { ...r, chosenMinutes: action.minutes } : r,
        ),
      };
    case "SET_REQUEST_APP_OPEN_GRANTED":
      return {
        ...state,
        requests: state.requests.map((r) =>
          r.id === action.id ? { ...r, appOpenGranted: action.granted } : r,
        ),
      };
    case "ADD_ACTIVITY":
      return { ...state, activity: [action.event, ...state.activity] };
    case "RECORD_LOCAL_WRAP":
      return {
        ...state,
        localDeliveries: addRecord(recordsOf(state.localDeliveries), action.record, Date.now()),
      };
    case "APPLY_LOCAL_DELIVERY": {
      const cur = recordsOf(state.localDeliveries);
      const next = applyStates(cur, action.states);
      return next === cur ? state : { ...state, localDeliveries: next };
    }
    case "LINK_LOCAL_WRAPS": {
      const cur = recordsOf(state.localDeliveries);
      const next = linkRecords(cur, action.wraps, action.reqId);
      return next === cur ? state : { ...state, localDeliveries: next };
    }
    case "SET_SIGNER":
      return { ...state, signer: action.signer };
    default:
      return state;
  }
}

// ---------------------------------------------------------------------------
// Context surface
// ---------------------------------------------------------------------------

/** What became of a disconnect or removal. `failed` keeps every device
 *  whose RELEASE did not go, marked release pending. */
export type ReleaseOutcome =
  | { outcome: "released" }
  | { outcome: "cancelled" }
  | { outcome: "failed"; message: string };

function failedOutcome(failed: Map<string, string>): ReleaseOutcome {
  return { outcome: "failed", message: [...new Set(failed.values())].join(" ") };
}

/** The dimensions one `savePolicy` call sets; undefined = not touched. */
export type PolicyDims = {
  schedule?: Schedule;
  budget?: Budget;
  web?: WebPolicy;
  apps?: AppsPolicy;
  learning?: LearningPolicy;
  tethering?: Tethering;
  connections?: Connections;
  lifeline?: Lifeline;
  buckets?: BucketsPolicy;
  listening?: ListeningPolicy;
  /** Apps open at any hour, standing or expiring (2026-08-03). */
  alwaysAvailable?: AlwaysAvailablePolicy;
  /** Per-device divergence (Half A). Absent = one charter for every device. */
  deviceOverrides?: Record<string, PolicyOverride>;
  /** Named-times Free-group membership — guardian-side only, never wire
   *  (see `domain/namedTimes.ts` and `Policy.freeGroups`). */
  freeGroups?: FreeGroupRecord[];
  /** The child's times (Learning time and friends): the REPLACE-THE-SET
   *  `times` clause. Undefined = leave the clause alone (nothing signed);
   *  `[]` signs a real empty clause. Whenever tagged windows change, the
   *  schedule (and any per-device schedules) must be passed in the same
   *  call so the definition and its windows land together. */
  times?: NamedTime[];
};

/** What became of "send their rules again". */
export type ResendOutcome =
  | { outcome: "nothing" }
  | { outcome: "sent" | "queued" | "not-sent" | "cancelled"; message: string };

export interface PendingSignature {
  /** This prompt's own id: an answer is only ever for the prompt it names. */
  id: string;
  action: "clause" | "decision";
  /** Present iff `action === "decision"` — which way the guardian's request
   *  decision went, so the sheet's CTA never says "Approve" for a no. */
  decision?: "approved" | "denied";
  signerLabel: string;
  /** The signer's identity signal (`"local"` etc.) — see signPrompt.ts's
   *  `isLocal`; prefer this over pattern-matching `signerLabel`. */
  signerKind: SignerKind;
  detail: string;
}

/** What became of a signed decision: sent, cancelled at the confirm, or held
 *  by the carrier for devices that aren't on the home network yet. */
type DecisionSent =
  | { status: "sent" }
  | { status: "cancelled" }
  | { status: "queued"; devices: string[] };

export interface CharterContextValue {
  state: CharterState;
  /** The connected guardian signer's pubkey (hex), or null with none connected
   *  (or the demo mock signer, which has no real key). */
  guardianPubkey: string | null;
  /** The carrier's home-network route, read ONCE per poll here and shared by
   *  every screen (see `useLocalRoute`) — rows never poll the bridge. */
  localRoute: LocalRouteView;

  // Family
  addChild: (name: string, color?: string) => Child;
  editChild: (childId: string, name: string, color?: string) => void;
  /** Move a child one place earlier (-1) or later (1) in the family's order,
   *  which is the order of the bottom bar's buttons. A no-op at either end. */
  moveChild: (childId: string, direction: -1 | 1) => void;
  /** Releases every device under one confirmation, then removes the child.
   *  A device whose release did not go is kept (release pending), and so is
   *  the child, until a retry gets through. */
  removeChild: (childId: string) => Promise<ReleaseOutcome>;

  // Devices (parent-governed pairing)
  addDevice: (
    childId: string,
    label: string,
    platform?: Device["platform"],
  ) => Device;
  beginPairing: (childId: string, deviceId: string) => void;
  /** Binds a REAL device code (hex/npub/nprofile) to a just-added device;
   *  undefined = code refused. Pass the `Device` returned by `addDevice` (not
   *  just its id) — it was created in the same tick and is not yet visible in
   *  committed state. */
  confirmPairing: (
    childId: string,
    device: Device,
    scannedCode: string,
  ) => Device | undefined;
  /** Re-pair using the stored real key; undefined = no real key to reuse. */
  reconnectDevice: (childId: string, deviceId: string) => Device | undefined;
  /** Send every standing rule of the child again, under one confirmation,
   *  to the one device `machine` only; `to` names it for the sheet and the
   *  log. */
  resendRules: (childId: string, machine: string, to: string) => Promise<ResendOutcome>;
  /**
   * Adopt a phone we have heard from but never recorded — the far side of a
   * split-brain pairing. Undefined if the key is malformed or already claimed.
   */
  claimDevice: (childId: string, machine: string, label: string) => Device | undefined;
  /** Phones heartbeating at this guardian that no child claims (see ./unclaimedDevices). */
  unclaimed: UnclaimedDevice[];
  /** Freshest live STATUS per machine pubkey (the devices' real reports). */
  deviceStatus: Record<string, LiveDeviceStatus>;
  /** Per-device, per-day screen-time history (design memo B1 — the weekly picture). */
  usageHistory: UsageHistory;
  /** The site's published Kintrinsic artifact manifest; null until fetched (#44). */
  updateManifest: UpdateManifest | null;
  /** The published Kintrinsic-for-Linux artifact, for paired laptops. */
  debManifest: DebManifest | null;
  /** Re-read device reports AND the published manifests. Bound to focus and to
   *  pull-to-refresh; safe to call as often as you like (every intake is
   *  idempotent). */
  refreshNow: () => Promise<void>;
  /** A refresh is in flight — for the pull-to-refresh spinner. */
  refreshing: boolean;
  /** Set when the last refresh could not reach the relays (offline, or they're
   *  down — indistinguishable, so one honest line). Clears itself. */
  refreshNotice: string | null;
  /** Give a child minutes with no ask outstanding (and after a deny). Today
   *  only. `groupId` tops up that named-times group's own pool instead of
   *  the whole-device one. */
  giveTime: (
    childId: string,
    minutes: number,
    groupId?: string,
    /** Times: which KIND of time the minutes buy (`time` = a named-time id,
     *  absent = Free) and which devices get them (`deviceIds` = `Device.id`s,
     *  absent = every paired device, exactly as before). */
    opts?: GiftOptions,
  ) => Promise<SendResult>;
  /**
   * Answer a `time.extend` ask with a DIFFERENT kind of time than it asked for:
   * a 0-minute grant closes the ask and a typed gift buys the minutes, both to
   * the asking device only. Throws when the signer cannot (no connection, a
   * simulated ask with nothing on the wire to answer, an expired ask).
   */
  answerRequestWithOtherTime: (
    id: string,
    minutes: number,
    timeId: string | undefined,
    /** Ignored: the store names the kind from the child's own times. */
    timeLabel?: string,
  ) => Promise<void>;
  /** Ask a ward to finish up now (or, with `lift`, allow them back on). */
  standDown: (childId: string, lift?: boolean) => Promise<SendResult>;
  /** Open a short, signed window during which the ward drops its install lock. */
  openMaintenanceWindow: (childId: string, minutes: number) => Promise<SendResult>;
  /** Publish the `update` clause to every governed device the child uses. */
  sendCharterUpdate: (childId: string) => Promise<SendResult>;
  /** "Install update" on ONE laptop (charterd ≥ 0.7.12): signs the Linux
   *  `update` clause from the `charter-deb` feed to that device alone.
   *  Resolves `false` when nothing was sent (cancelled, no signer, no offer). */
  sendLinuxUpdate: (childId: string, deviceId: string) => Promise<SendResult>;
  /**
   * Turn USB / wireless debugging on (optionally until `until`, unix seconds) or
   * off for ONE ward device: signs the `debugging` clause to that device's key
   * alone and records what was sent on the device (`Device.debugging`). Resolves
   * `false` when nothing was sent (cancelled, no signer, not a paired device) and
   * `{ outcome: "queued" }` when the carrier is only holding it for the home network.
   */
  setDeviceDebugging: (
    childId: string,
    deviceId: string,
    grant: { allow: boolean; until?: number },
  ) => Promise<SendResult>;
  /**
   * Reset ONE ward device's screen lock to `newPin` (4 to 16 digits), or remove
   * it (`newPin === ""`). Signs and publishes it like a RELEASE, then records
   * only the reset's `id` and time on the device so the card can look up the
   * ward's outcome. The PIN lives only in this call. Resolves `false` when
   * nothing was sent (cancelled, no signer, not a paired device).
   */
  resetDeviceScreenLock: (childId: string, deviceId: string, newPin: string) => Promise<boolean>;
  /** QR onboarding: the outstanding pairing wait, if a QR is on screen. */
  phonePairing: { childId: string; token: string; foundMachine: string | null } | null;
  /** Mint a one-time token and start watching for its STATUS echo. */
  beginPhonePairing: (childId: string) => string;
  cancelPhonePairing: () => void;
  /** Demo/seed only: add a device and mock-pair it (non-deliverable target). */
  enrollDevice: (childId: string, label: string) => Device;
  /** Disconnect: changes nothing until the RELEASE is signed and sent. */
  unpairDevice: (childId: string, deviceId: string) => Promise<ReleaseOutcome>;
  /** Scan-to-pair: offer to be pinned by a freshly-scanned ward. */
  sendPairOffer: (machine: string, token: string) => Promise<void>;
  createRelayCode: (childId: string, deviceId: string, relays: string[], battery?: import("../domain/battery").BatterySettings) => Promise<string>;
  recordDeviceRelays: (childId: string, deviceId: string, relays: string[], issuedAt: number) => void;
  removeDevice: (childId: string, deviceId: string) => Promise<ReleaseOutcome>;
  /** Try a device's pending release again, finishing what it was for. */
  retryRelease: (childId: string, deviceId: string) => Promise<ReleaseOutcome>;
  /**
   * The guardian's explicit "Remove anyway", after its own confirmation, for
   * a device whose release can never go (lost, wiped, no signer, held for a
   * home network that will not come back): finish what the release was for
   * without it. With no `deviceId`, the child whose removal is waiting on
   * unreleased devices goes, with them. Refuses unless every device it
   * forgets has a release pending: never a way round a release that could go.
   */
  removeAnyway: (childId: string, deviceId?: string) => void;

  // Stage 1 intake — mock a device-originated ask (demo + seed parity)
  simulateDeviceRequest: (
    childId: string,
    deviceId: string,
    kind: RequestKind,
    opts?: {
      appLabel?: string;
      appId?: string;
      minutesRequested?: number;
      reason?: string;
      title?: string;
      limitHit?: "schedule" | "budget";
    },
  ) => ChildRequest;

  // Limits (rule changes — signed when a signer is connected)
  setSchedule: (childId: string, scopeId: string, schedule: Schedule) => Promise<void>;
  setBudget: (childId: string, scopeId: string, budget: Budget) => Promise<void>;
  /** Save schedule and/or budget and/or web policy for one scope in a SINGLE
   *  signed change (shared issuedAt), so saving several never reverts one. */
  savePolicy: (
    childId: string,
    scopeId: string,
    /** The dimensions to save, or a function composing them from the policy
     *  as it is when this save's turn comes (saves for a child queue). */
    next: PolicyDims | ((existing: Policy | undefined) => PolicyDims),
  ) => Promise<ClauseDelivery>;
  setBlocked: (childId: string, policyId: string, blocked: boolean) => Promise<ClauseDelivery | void>;
  /** App-scope: save an app's block + allowed-hours as ONE signed change. The
   *  whole per-app rule is replace-the-set (aggregated into the child's single
   *  `appRules` clause), so both dimensions travel together. `schedule`
   *  undefined = no per-app time limit. */
  saveAppRule: (
    childId: string,
    policyId: string,
    next: { blocked: boolean; schedule?: Schedule },
  ) => Promise<ClauseDelivery | void>;
  addAppLimit: (childId: string, app: { appId: string; label: string }) => Policy;
  /** Removing an app rule signs and sends the remaining set first; resolves
   *  with what became of it (`cancelled`: nothing changed). */
  removePolicy: (childId: string, policyId: string) => Promise<ClauseDelivery | void>;

  // Approvals (parent decisions — signed when a signer is connected)
  approveRequest: (id: string, minutesGranted?: number) => Promise<void>;
  denyRequest: (id: string) => Promise<void>;
  /** Answer an `app.open` ask with one of its one-tap windows (an absolute
   *  unix-seconds instant, already resolved by the caller — see
   *  `wire/grant.ts`'s `appOpenWindowUnix` — plus which window it was, for
   *  the activity-log phrasing). Deny goes through `denyRequest` unchanged —
   *  no clause is signed for it. */
  approveAppOpen: (id: string, untilUnix: number, window: AppOpenWindow) => Promise<void>;
  /**
   * Let a repeat ask go without answering it (approvals-clarity, 2026-08-04).
   * Local-only: no clause, no signer call, no relay traffic, no change to any
   * ward state — works offline and with no signer connected. The ward is NOT
   * told: this leaves the request exactly as unanswered as it already was,
   * which is what a guardian simply not acting already looks like from her
   * side (her device still shows "asked" and lets her ask again once it goes
   * stale). Idempotent, and available on every request — not gated to "this
   * looks like a duplicate", so there is no rule to learn to use it.
   */
  dismissRequest: (id: string) => void;
  /** Persist the guardian's stepped-down grant amount on the request record
   *  itself (M-1) — so a failed send followed by a remount still shows what
   *  they chose, not the full amount back again. Local-only bookkeeping,
   *  nothing signed or published. */
  setRequestChosenMinutes: (id: string, minutes: number) => void;

  // Signer
  connectSigner: (kind: SignerKind) => Promise<void>;
  /** Turn on the local-key signer (this phone holds the guardian key). */
  enableLocalSigner: () => Promise<void>;
  /** Recovery: install a restored guardian secret, and the backup's household
   *  when given (the caller then reloads); returns the pubkey (hex). On any
   *  failure the previous key and household stay, and it throws. */
  restoreGuardianKey: (secret: Uint8Array, stateJson?: string) => Promise<string>;
  /** Pair the real Signet bunker from a `bunker://…` URI. */
  pairSignet: (bunkerUri: string) => Promise<void>;
  disconnectSigner: () => Promise<void>;
  setAutoSign: (on: boolean) => Promise<void>;

  // Manual-signing confirm flow (surfaced as an "Approve in Signet" sheet)
  pendingSignature: PendingSignature | null;
  /** Answer the prompt `id`; an answer for any other prompt is ignored. */
  resolveSignature: (id: string, ok: boolean) => void;
}

const CharterContext = createContext<CharterContextValue | null>(null);

let idCounter = 0;
function uid(prefix: string): string {
  idCounter += 1;
  return `${prefix}_${Date.now().toString(36)}_${idCounter}`;
}

/**
 * Whose device an audit came from. A PAIRED device always wins. Failing that,
 * and only when the caller allows it, a device the guardian disconnected in the
 * last 14 days: the audit is then marked `released` so its line says the press
 * says whether the press was made before or after the disconnect, or claims no
 * order when the press carries no usable time of its own. The line keeps the original child's id (the
 * child may be gone) and the name the child had.
 */
function attributeAudit(
  s: CharterState,
  machine: string,
  allowReleased: boolean,
  press: { at: number; atStamped?: boolean },
): { childId: string; deviceLabel: string; released?: ReleasedNote } | null {
  for (const c of s.children) {
    const d = c.devices.find((dev) => dev.pairing === "paired" && dev.devicePubkey === machine);
    if (d) return { childId: c.id, deviceLabel: d.label };
  }
  if (!allowReleased) return null;
  const r = findReleased(s.releasedDevices, machine, Date.now());
  if (!r) return null;
  return {
    childId: r.childId,
    deviceLabel: r.deviceLabel,
    released: { childName: r.childName, order: pressOrder(press, r.releasedAt) },
  };
}

const CHILD_COLORS = ["#3B6FB2", "#2E7D5B", "#C4860F", "#7A4FB5", "#B23B30"];

export function CharterProvider({ children }: { children: ReactNode }) {
  const [state, dispatch] = useReducer(reducer, undefined, () => {
    const loaded = loadState();
    return { ...loaded, signer: bootSignerState(loaded.signer) };
  });
  const [pendingSignature, setPendingSignature] =
    useState<PendingSignature | null>(null);
  // Every confirm request waits its turn with its own resolver: one slot
  // let a second request (another device's release, a resend) replace the
  // first, whose caller then hung and whose sheet changed under the tap.
  const gateQueue = useRef<{ prompt: PendingSignature; resolve: (ok: boolean) => void }[]>([]);

  // Keep a ref to the latest state so async (post-await) actions read fresh data.
  const stateRef = useRef(state);
  useEffect(() => {
    stateRef.current = state;
  }, [state]);
  // A rule save's result is in the ref at once, not a render later, so the
  // next queued save for that child (below) composes from it.
  const dispatchNow = useCallback((action: Action) => {
    stateRef.current = reducer(stateRef.current, action);
    dispatch(action);
  }, []);

  // One clause queue per child: a save starts only once the one before it for
  // the same child has finished, so it composes from that save's result
  // rather than from a snapshot taken while it was still in flight.
  const clauseQueues = useRef(new Map<string, Promise<void>>());
  const inChildQueue = useCallback(<T,>(childId: string, task: () => Promise<T>): Promise<T> => {
    const prev = clauseQueues.current.get(childId) ?? Promise.resolve();
    const run = prev.then(task);
    const tail = run.then(
      () => undefined,
      () => undefined,
    );
    clauseQueues.current.set(childId, tail);
    void tail.then(() => {
      if (clauseQueues.current.get(childId) === tail) clauseQueues.current.delete(childId);
    });
    return run;
  }, []);

  // When a release's short link grace ends, push the roster again so the
  // carrier lets the machine go. Nothing else need re-render at that moment,
  // so this does not wait for the next render (see ./releaseGrace).
  useEffect(
    () =>
      onReleaseGraceEnd(() => {
        const s = stateRef.current;
        pushCarrierRoster(s.children, s.releasedDevices);
      }),
    [],
  );

  // Wrap ids the carrier's home-network inbox may forget — but only once the
  // state holding what they produced has reached storage (see ./localDrain).
  const consumeQueue = useRef(new ConsumeQueue()).current;
  const persistedOk = useRef(true);
  const flushLocalConsume = useCallback(
    (s: CharterState) => {
      consumeQueue.flush({
        persistedOk: persistedOk.current,
        hasRequest: (reqId) => s.requests.some((r) => r.reqId === reqId),
        hasAudit: (key) => s.activity.some((a) => a.auditKey === key),
        consume: (ids) => {
          localConsume(ids);
        },
      });
    },
    [consumeQueue],
  );

  // Persist on every change.
  useEffect(() => {
    persistedOk.current = persist(state);
    flushLocalConsume(state);
  }, [state, flushLocalConsume]);

  // The confirm gate drives the "Approve in Signet" sheet when auto-sign is off
  // (the mock signer). Stable so the signer can be rebuilt on (un)pair.
  const confirmGate = useRef<ConfirmGate>((ctx) =>
    new Promise<boolean>((resolve) => {
      const prompt: PendingSignature = {
        id: uid("sig"),
        action: ctx.action,
        decision: ctx.decision,
        signerLabel: ctx.signerLabel,
        signerKind: ctx.signerKind,
        detail: ctx.detail,
      };
      gateQueue.current.push({ prompt, resolve });
      if (gateQueue.current.length === 1) setPendingSignature(prompt);
    }),
  ).current;

  // Resolve a child id → the signer's delivery target, reading the LATEST
  // children (so a clause always targets the child's current devices).
  const resolveChild = useCallback(
    (childId: string) =>
      resolveChildTarget(stateRef.current.children, childId, DEFAULT_RELAYS, deviceStatusRef.current),
    [],
  );

  // The child's LATEST policy list — the signer aggregates every app-scope
  // policy into ONE `appRules` clause, so it needs the whole set (reading fresh
  // state, exactly like resolveChild).
  const childPolicies = useCallback(
    (childId: string): Policy[] =>
      stateRef.current.children.find((c) => c.id === childId)?.policies ?? [],
    [],
  );

  // Home-network delivery bookkeeping, handed to whichever real signer is
  // built. Each send reports the wraps the carrier took for IT (the signer's
  // own result), so its activity line (and an app-open approval) is tied to
  // exactly its own ACKs — never to a concurrent send to the same child.
  const localRoute = useRef<LocalRouteHooks>({
    deviceName: (machine) => {
      for (const c of stateRef.current.children) {
        const d = c.devices.find((dev) => dev.devicePubkey === machine);
        if (d) return d.label;
      }
      return undefined;
    },
    onRouted: (w: RoutedWrap) => {
      if (w.meta.kind === "other") return;
      let found: { childId: string; deviceId: string } | undefined;
      for (const c of stateRef.current.children) {
        const d = c.devices.find((dev) => dev.devicePubkey === w.machine);
        if (d) {
          found = { childId: c.id, deviceId: d.id };
          break;
        }
      }
      dispatch({
        type: "RECORD_LOCAL_WRAP",
        record: {
          wrap: w.wrapId,
          machine: w.machine,
          deviceId: found?.deviceId,
          childId: found?.childId,
          kind: w.meta.kind,
          reqId: w.meta.reqId,
          at: Date.now(),
          state: w.state,
        },
      });
    },
  }).current;

  /** A queued (or partial) send, with machine keys turned into the names the
   *  guardian knows. */
  const queuedDelivery = useCallback(
    (err: QueuedForHomeNetworkError): Extract<ClauseDelivery, { outcome: "queued" }> => {
      const name = (m: string) => localRoute.deviceName?.(m) ?? "their device";
      return {
        outcome: "queued",
        message: err.message,
        devices: err.devices,
        reached: err.reached.map(name),
        ...(err.failed.length > 0
          ? { failed: err.failed.map((f) => failedDeviceText(name(f.machine), f, { partial: true })) }
          : {}),
        ...(err.wraps.length > 0 ? { wraps: err.wraps } : {}),
      };
    },
    [localRoute],
  );

  // Pick the signer from persisted state: kind "local" → the local-key
  // self-signer; a paired `bunkerUri` → the REAL Signet signer; otherwise one
  // that refuses every send (see selectSigner). Rebuilt on (un)pair.
  const buildSigner = useCallback(
    (signerState: SignerState): Signer =>
      selectSigner(signerState, { resolveChild, childPolicies, confirmGate, localRoute }),
    [resolveChild, childPolicies, confirmGate, localRoute],
  );

  // Created once for the provider lifetime; reassigned by pair/disconnect.
  const signer = useRef<Signer | null>(null);
  if (signer.current === null) {
    signer.current = buildSigner(state.signer);
  }

  // On reload, a persisted local signer must re-open (loads the browser key — no
  // network). The Signet path reconnects on its own pairing action.
  useEffect(() => {
    if (state.signer.kind === "local" && !signer.current!.status().connected) {
      signer.current!
        .connect("local")
        .then(syncSigner)
        .catch(() => {
          dispatch({ type: "SET_SIGNER", signer: { connected: false, kind: "none", autoSign: stateRef.current.signer.autoSign } });
        });
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // Only the prompt on screen can be answered, and only by its own id: a
  // late or repeated tap meant for one prompt never answers the next.
  const resolveSignature = useCallback((id: string, ok: boolean) => {
    if (gateQueue.current[0]?.prompt.id !== id) return;
    const head = gateQueue.current.shift();
    setPendingSignature(gateQueue.current[0]?.prompt ?? null);
    head?.resolve(ok);
  }, []);

  // status() never carries the store-only bunkerUri or reconnect prompt; keep
  // them, or a reload after (say) an auto-sign change forgets the pairing.
  const syncSigner = useCallback(() => {
    const next = signer.current!.status();
    const cur = stateRef.current.signer;
    const bunkerUri = next.kind === "local" ? undefined : cur.bunkerUri;
    const reconnect = next.connected ? undefined : cur.reconnect;
    dispatch({
      type: "SET_SIGNER",
      signer: { ...next, ...(bunkerUri ? { bunkerUri } : {}), ...(reconnect ? { reconnect } : {}) },
    });
  }, []);

  const addActivity = useCallback(
    (
      childId: string,
      outcome: ActivityOutcome,
      summary: string,
      // Named times (M-2): when this event is an extend/gift that credited
      // ONE group, record it structurally — `groupExtrasToday` sums these to
      // keep the Today card's displayed cap honest about what the guardian
      // themself granted, rather than parsing it back out of `summary`.
      grant?: { bucketId?: string; minutesGranted?: number },
      // Clause wraps the carrier took for home-network delivery, so this line
      // can later say "applied on {device}" (see ./localDelivery).
      wraps?: string[],
    ) => {
      dispatch({
        type: "ADD_ACTIVITY",
        event: {
          id: uid("act"),
          childId,
          ts: Date.now(),
          outcome,
          summary,
          bucketId: grant?.bucketId,
          minutesGranted: grant?.minutesGranted,
          ...(wraps && wraps.length > 0 ? { wraps } : {}),
        },
      });
    },
    [],
  );

  // --- Family actions ---------------------------------------------------

  const addChild = useCallback((name: string, color?: string): Child => {
    const child: Child = {
      id: uid("child"),
      name: name.trim() || "New child",
      color: color ?? CHILD_COLORS[idCounter % CHILD_COLORS.length],
      // Stage 0: a child is a local label — no Signet account.
      dependantPubkey: null,
      // Devices are added later via the scan/pair flow.
      devices: [],
      policies: [
        { id: uid("pol"), scope: { kind: "device" } },
      ],
    };
    dispatch({ type: "ADD_CHILD", child });
    return child;
  }, []);

  /** Edit a ward's identity: their name and the colour spot that stands for
   *  them across every screen. Guardian-side display only — neither travels
   *  on the wire, so nothing here needs signing. */
  const editChild = useCallback(
    (childId: string, name: string, color?: string) => {
      dispatch({
        type: "EDIT_CHILD",
        childId,
        name: name.trim() || "Child",
        color,
      });
    },
    [],
  );


  /** Put a child one place earlier or later in the family's order. Guardian-side
   *  display only, like `editChild`: no clause, no wire, nothing sent to a
   *  device. The order persists with the rest of the household. */
  const moveChild = useCallback((childId: string, direction: -1 | 1) => {
    dispatch({ type: "MOVE_CHILD", childId, direction });
  }, []);

  // --- Devices (parent-governed pairing) -------------------------------

  const addDevice = useCallback(
    (childId: string, label: string, platform: Device["platform"] = "linux"): Device => {
      const device: Device = {
        id: uid("dev"),
        label: label.trim() || "New device",
        platform,
        pairing: "unpaired",
        devicePubkey: null,
      };
      dispatch({ type: "ADD_DEVICE", childId, device });
      return device;
    },
    [],
  );

  const beginPairing = useCallback((childId: string, deviceId: string) => {
    dispatch({ type: "SET_DEVICE_PAIRING", childId, deviceId, pairing: "pairing" });
  }, []);

  /**
   * Adopt a phone we have been hearing from but never recorded — the other half
   * of a split-brain pairing (see ./unclaimedDevices).
   *
   * Takes the key straight from the STATUS we opened with the guardian's own
   * secret, so there is no code to re-type and no chance of a typo minting a
   * non-deliverable target. Re-checks the hex anyway: a bad recipient throws
   * inside the gift-wrap and would abort the whole sign, starving the child's
   * working devices too.
   *
   * And re-checks the PAIRING (S2). The caller's list was filtered on the same
   * evidence, but this is the function that binds a stranger's machine as a
   * child's phone and pushes their whole charter to it, so it does not take
   * the list's word for it: the machine must still be echoing a token this
   * guardian minted, right now, on its freshest heartbeat. A stale render, a
   * replayed tap, or a future caller that forgets the filter all land here and
   * are refused rather than trusted.
   */
  const claimDevice = useCallback(
    (childId: string, machine: string, label: string): Device | undefined => {
      if (!/^[0-9a-f]{64}$/.test(machine)) return undefined;
      // Never let the same phone be adopted twice, under this child or a sibling.
      const taken = stateRef.current.children.some((c) =>
        c.devices.some((d) => d.devicePubkey === machine),
      );
      if (taken) return undefined;
      const echoed = deviceStatusRef.current[machine]?.pairToken;
      if (!echoed || !livePairTokens().has(echoed)) return undefined;
      const device = addDevice(childId, label, "android");
      const pairedAt = Date.now();
      dispatch({
        type: "SET_DEVICE_PAIRING",
        childId,
        deviceId: device.id,
        pairing: "paired",
        pairedAt,
        devicePubkey: machine,
        // A NEW pairing: record the relays it actually used — the current
        // defaults, since this handshake names none of its own.
        relays: DEFAULT_RELAYS,
      });
      addActivity(childId, "enacted", `You set up ${device.label}`);
      // Spend the token: it has done the one job it existed for, and a spent
      // token left in the ledger could vouch for a second machine.
      forgetPairToken(echoed);
      // The phone has received NOTHING yet — park a resend of the child's
      // standing charter, released once the claim is committed (the device
      // is not in state until the next render; see ./resendOnClaim).
      pendingResends.current.push({ childId, machine, label: device.label });
      return { ...device, pairing: "paired", pairedAt, devicePubkey: machine, relays: DEFAULT_RELAYS };
    },
    [addDevice, addActivity],
  );

  // "Govern this device": bind the code shown on the device as the gift-wrap
  // recipient. The code MUST parse to a real key (hex / npub / nprofile) —
  // anything else is refused loudly (returns undefined, nothing stored). The
  // old silent `mockpub_…` fallback made an unparseable code look paired while
  // being a non-deliverable target — a field-pairing trap, not a feature.
  const confirmPairing = useCallback(
    (childId: string, device: Device, scannedCode: string): Device | undefined => {
      const devicePubkey = parseDevicePairingCode(scannedCode);
      if (!devicePubkey) return undefined;
      const pairedAt = Date.now();
      dispatch({
        type: "SET_DEVICE_PAIRING",
        childId,
        deviceId: device.id,
        pairing: "paired",
        pairedAt,
        devicePubkey,
        // A NEW pairing: record the relays it actually used.
        relays: DEFAULT_RELAYS,
      });
      // Build the result from the device we were handed — it was created this
      // same tick by addDevice, so it is NOT yet in committed state (stateRef
      // only refreshes post-render). Reading stateRef here would always miss it
      // and make a real pairing look like a failure (and invite a duplicate on
      // retry). Success is determined solely by the code parsing above.
      addActivity(childId, "enacted", `You connected ${device.label}`);
      // It has received nothing yet: send the standing rules once it is in
      // state (see ./resendOnClaim).
      pendingResends.current.push({ childId, machine: devicePubkey, label: device.label });
      return { ...device, pairing: "paired", pairedAt, devicePubkey, relays: DEFAULT_RELAYS };
    },
    [addActivity],
  );

  // Re-connect a device that already handed us its real key — reuses the stored
  // devicePubkey, never mints a new one (the old "rescan" path clobbered a real
  // key with a mock). Returns undefined when there is no real key to reuse; the
  // UI then routes through the full set-up flow instead.
  const reconnectDevice = useCallback(
    (childId: string, deviceId: string): Device | undefined => {
      const child = stateRef.current.children.find((c) => c.id === childId);
      const device = child?.devices.find((d) => d.id === deviceId);
      const key = device?.devicePubkey;
      if (!device || !key || !/^[0-9a-f]{64}$/.test(key)) return undefined;
      const pairedAt = Date.now();
      dispatch({
        type: "SET_DEVICE_PAIRING",
        childId,
        deviceId,
        pairing: "paired",
        pairedAt,
        devicePubkey: key,
      });
      addActivity(childId, "enacted", `You reconnected ${device.label}`);
      // A released device dropped every clause: send them again.
      pendingResends.current.push({ childId, machine: key, label: device.label });
      return { ...device, pairing: "paired", pairedAt };
    },
    [addActivity],
  );

  // Demo/seed convenience only: mints an explicitly-mock, non-deliverable
  // pairing. Production pairing goes through confirmPairing with a real code.
  const enrollDevice = useCallback(
    (childId: string, label: string): Device => {
      const device = addDevice(childId, label);
      const pairedAt = Date.now();
      const devicePubkey = `mockpub_${Math.random().toString(36).slice(2, 10)}`;
      dispatch({
        type: "SET_DEVICE_PAIRING",
        childId,
        deviceId: device.id,
        pairing: "paired",
        pairedAt,
        devicePubkey,
        relays: DEFAULT_RELAYS,
      });
      return { ...device, pairing: "paired", pairedAt, devicePubkey, relays: DEFAULT_RELAYS };
    },
    [addDevice],
  );

  // Sign and publish a RELEASE to each device so the phone actually
  // un-governs itself — drops its pairing, forgets its clauses, lifts every
  // restriction. ONE confirmation covers the batch. Nothing is forgotten here:
  // the caller drops a device only once its release went.
  const releaseOverWire = useCallback(
    async (
      childId: string,
      deviceIds: string[],
      detail?: string,
    ): Promise<{ cancelled: true } | { cancelled?: false; failed: Map<string, string> }> => {
      const child = stateRef.current.children.find((c) => c.id === childId);
      const targets: { deviceId: string; machine: string; relays: string[]; label: string }[] = [];
      for (const id of deviceIds) {
        const device = child?.devices.find((d) => d.id === id);
        const pk = device?.devicePubkey;
        if (!device || !pk || !/^[0-9a-f]{64}$/.test(pk)) continue; // nothing to release
        // Target THIS device's own relays (plus the defaults), so a device
        // paired under an older default still hears it.
        const relays = [...new Set([...deviceRelays(device, DEFAULT_RELAYS), ...DEFAULT_RELAYS])];
        targets.push({ deviceId: id, machine: pk, relays, label: device.label });
      }
      const failed = new Map<string, string>();
      if (targets.length === 0) return { failed };
      const s = signer.current;
      if (!s || !s.status().connected) {
        for (const t of targets) failed.set(t.deviceId, NOT_CONNECTED_MESSAGE);
        return { failed };
      }
      // Keep each ward's home-network link while its release goes out and for
      // a few seconds after, so its acknowledgement and held audits can come
      // back (see ./releaseGrace).
      const tokens = targets.map((t) => startReleaseGrace(t.machine));
      try {
        const results = await s.releaseDevices(
          targets.map((t) => ({ machine: t.machine, relays: t.relays, label: t.label })),
          detail,
        );
        for (const t of targets) {
          const r = results.find((x) => x.machine === t.machine);
          if (!r) failed.set(t.deviceId, "Couldn't send it.");
          else if (r.error) failed.set(t.deviceId, r.error);
        }
        return { failed };
      } catch (err) {
        if (err instanceof SignerCancelled) return { cancelled: true };
        const message = err instanceof Error ? err.message : "Couldn't send it.";
        for (const t of targets) failed.set(t.deviceId, message);
        return { failed };
      } finally {
        targets.forEach((t, i) => settleReleaseGrace(t.machine, tokens[i]));
      }
    },
    [],
  );

  const markReleasePending = useCallback(
    (childId: string, failed: Map<string, string>, action: "unpair" | "remove" | "remove-child") => {
      const child = stateRef.current.children.find((c) => c.id === childId);
      for (const [deviceId, error] of failed) {
        dispatch({ type: "SET_DEVICE_RELEASE_PENDING", childId, deviceId, pending: { action, error, at: Date.now() } });
        const label = child?.devices.find((d) => d.id === deviceId)?.label ?? "the device";
        addActivity(childId, "rule-changed", `${label} was not released: ${error} It stays connected until you try again.`);
      }
    },
    [addActivity],
  );

  const removeChild = useCallback(
    async (childId: string): Promise<ReleaseOutcome> => {
      // RELEASE every device with a key FIRST. Removing the child deletes the
      // only record of each `devicePubkey` — and with it any ability to ever
      // sign a release, a grant or a new clause to that device. A Device-Owner
      // phone left behind keeps enforcing its last charter forever.
      const child = stateRef.current.children.find((c) => c.id === childId);
      if (!child) return { outcome: "released" };
      const ids = devicesToRelease(child);
      const r = await releaseOverWire(
        childId,
        ids,
        ids.length > 1 ? `Remove ${child.name} — ${ids.length} devices stop following your rules` : undefined,
      );
      if (r.cancelled) return { outcome: "cancelled" };
      if (r.failed.size === 0) {
        dispatch({ type: "REMOVE_CHILD", childId });
        return { outcome: "released" };
      }
      // Those that went are released and forgotten; the rest, and the child,
      // stay until a retry reaches them.
      for (const id of ids) if (!r.failed.has(id)) dispatch({ type: "REMOVE_DEVICE", childId, deviceId: id });
      markReleasePending(childId, r.failed, "remove-child");
      return failedOutcome(r.failed);
    },
    [releaseOverWire, markReleasePending],
  );

  // Scan-to-pair: after the camera reads a ward's QR, tell that ward who we
  // are. It has no other way to learn our key — scanning teaches this phone
  // the laptop's address, never the reverse.
  const sendPairOffer = useCallback(async (machine: string, token: string) => {
    await signer.current?.sendPairOffer(machine, token, DEFAULT_RELAYS);
  }, []);

  const createRelayCode = useCallback(async (childId: string, deviceId: string, relays: string[], battery?: import("../domain/battery").BatterySettings) => {
    const device = stateRef.current.children.find((c) => c.id === childId)?.devices.find((d) => d.id === deviceId);
    if (!device?.devicePubkey || device.pairing !== "paired") throw new Error("Pair this device first.");
    if (!signer.current?.signRelayConfig) throw new Error("Connect your guardian signer first.");
    return signer.current.signRelayConfig(device.devicePubkey, relays, device.label, battery);
  }, []);

  const recordDeviceRelays = useCallback((childId: string, deviceId: string, relays: string[], issuedAt: number) => {
    dispatch({ type: "SET_DEVICE_PAIRING", childId, deviceId, pairing: "paired", relays, relaysUpdatedAt: issuedAt });
  }, []);

  const unpairDevice = useCallback(
    async (childId: string, deviceId: string): Promise<ReleaseOutcome> => {
      const r = await releaseOverWire(childId, [deviceId]);
      if (r.cancelled) return { outcome: "cancelled" };
      if (r.failed.size > 0) {
        markReleasePending(childId, r.failed, "unpair");
        return failedOutcome(r.failed);
      }
      const child = stateRef.current.children.find((c) => c.id === childId);
      const label = child?.devices.find((d) => d.id === deviceId)?.label ?? "the device";
      dispatch({ type: "SET_DEVICE_RELEASE_PENDING", childId, deviceId, pending: undefined });
      dispatch({
        type: "SET_DEVICE_PAIRING",
        childId,
        deviceId,
        pairing: "unpaired",
        devicePubkey: null,
      });
      addActivity(childId, "rule-changed", `You disconnected ${label}`);
      return { outcome: "released" };
    },
    [addActivity, releaseOverWire, markReleasePending],
  );

  const removeDevice = useCallback(
    async (childId: string, deviceId: string): Promise<ReleaseOutcome> => {
      const r = await releaseOverWire(childId, [deviceId]);
      if (r.cancelled) return { outcome: "cancelled" };
      if (r.failed.size > 0) {
        markReleasePending(childId, r.failed, "remove");
        return failedOutcome(r.failed);
      }
      dispatch({ type: "REMOVE_DEVICE", childId, deviceId });
      return { outcome: "released" };
    },
    [releaseOverWire, markReleasePending],
  );

  const retryRelease = useCallback(
    (childId: string, deviceId: string): Promise<ReleaseOutcome> => {
      const device = stateRef.current.children.find((c) => c.id === childId)?.devices.find((d) => d.id === deviceId);
      switch (device?.releasePending?.action) {
        case "remove":
          return removeDevice(childId, deviceId);
        case "remove-child":
          return removeChild(childId);
        default:
          return unpairDevice(childId, deviceId);
      }
    },
    [removeDevice, removeChild, unpairDevice],
  );

  const removeAnyway = useCallback(
    (childId: string, deviceId?: string) => {
      const child = stateRef.current.children.find((c) => c.id === childId);
      if (!child) return;
      const keyed = child.devices.filter((d) => !!d.devicePubkey);
      const targets = deviceId ? keyed.filter((d) => d.id === deviceId) : keyed;
      if (targets.length === 0 || targets.some((d) => !d.releasePending)) {
        throw new Error("Only a device whose release did not go can be removed without it.");
      }
      const note = "It stays locked to the last rules you sent and can no longer be changed from this app.";
      if (!deviceId) {
        dispatchNow({ type: "REMOVE_CHILD", childId });
        return;
      }
      const device = targets[0];
      const pending = device.releasePending!;
      const plan = removeAnywayPlan(child, deviceId);
      if (pending.action === "unpair") {
        dispatchNow({ type: "SET_DEVICE_RELEASE_PENDING", childId, deviceId, pending: undefined });
        dispatchNow({ type: "SET_DEVICE_PAIRING", childId, deviceId, pairing: "unpaired", devicePubkey: null });
        addActivity(childId, "rule-changed", `You disconnected ${device.label} without releasing it. ${note}`);
        return;
      }
      dispatchNow({ type: "REMOVE_DEVICE", childId, deviceId });
      addActivity(childId, "rule-changed", `You removed ${device.label} without releasing it. ${note}`);
      // The child goes only when no other device with a key is left: one
      // paired since, or with a different release waiting, keeps them.
      if (plan.childGoes) dispatchNow({ type: "REMOVE_CHILD", childId });
      else if (plan.staysNote) addActivity(childId, "rule-changed", plan.staysNote);
    },
    [addActivity, dispatchNow],
  );

  // --- Stage 1 intake (mock a device-originated ask) -------------------

  const simulateDeviceRequest = useCallback(
    (
      childId: string,
      deviceId: string,
      kind: RequestKind,
      opts?: {
        appLabel?: string;
        appId?: string;
        minutesRequested?: number;
        reason?: string;
        title?: string;
        limitHit?: "schedule" | "budget";
      },
    ): ChildRequest => {
      const child = stateRef.current.children.find((c) => c.id === childId);
      const deviceLabel =
        child?.devices.find((d) => d.id === deviceId)?.label ?? "This device";
      const defaultTitle =
        kind === "time.extend"
          ? `${deviceLabel} asks for ${opts?.minutesRequested ?? 15} more minutes`
          : kind === "install.app"
            ? `${deviceLabel} asks to install ${opts?.appLabel ?? "an app"}`
            : `${deviceLabel} asks to run ${opts?.appLabel ?? "a program"}`;
      const request: ChildRequest = {
        id: uid("req"),
        childId,
        requester: "device",
        deviceId,
        kind,
        createdAt: Date.now(),
        title: opts?.title ?? defaultTitle,
        reason: opts?.reason,
        minutesRequested: opts?.minutesRequested,
        limitHit: opts?.limitHit,
        appLabel: opts?.appLabel,
        appId: opts?.appId,
        status: "pending",
      };
      dispatch({ type: "ADD_REQUEST", request });
      return request;
    },
    [],
  );

  // --- Live intake (real device-originated asks over the relay) --------

  // Fold one unwrapped REQUEST (kind 31111) into the queue — the real sibling
  // of simulateDeviceRequest. Dedupes by reqId against the persisted queue
  // (relays re-deliver across reloads; the subscription itself dedupes within
  // a session) and drops asks from machines no paired device claims — an
  // ungoverned device has no standing to ask.
  /**
   * Take in a ward's ask. Returns whether it was actually recorded — false when
   * there is nobody to attribute it to, so the caller does not mark it seen and
   * a later poll can pick it up again.
   */
  const ingestDeviceRequest = useCallback((r: DeviceRequest): boolean => {
    const s = stateRef.current;
    if (s.requests.some((q) => q.reqId === r.reqId)) return true;
    if (r.op === "install.apk") {
      return ingestInstallAsk(r);
    }
    let childId: string | undefined;
    let device: Device | undefined;
    for (const c of s.children) {
      const d = c.devices.find(
        (dev) => dev.pairing === "paired" && dev.devicePubkey === r.machine,
      );
      if (d) {
        childId = c.id;
        device = d;
        break;
      }
    }
    // Not attributable YET — the phone is paired on its own side but missing
    // from the guardian's records. Say so by returning false; do NOT consume it.
    if (!childId || !device) return false;
    // app.open (named times' "ask to open") answers via a plain Decision echo
    // + a re-signed `apps` clause carrying an AppHold — see `approveAppOpen`
    // and `wire/grant.ts`'s `buildAppOpenGrant`, a different shape than the
    // time.extend ask below.
    const card =
      r.op === "app.open"
        ? appOpenRequestToCard(r, device, childId, uid("req"), Date.now())
        : timeExtendRequestToCard(r, device, childId, uid("req"), Date.now());
    // Times: the kind of time the ward asked for more of. Carried onto the card
    // so it can say so, and echoed verbatim into the GRANT (see decisionTiming).
    // Absent = Free time, so a pre-times ask is untouched.
    const request: ChildRequest =
      r.op === "time.extend" && r.params.time !== undefined ? { ...card, time: r.params.time } : card;
    dispatch({ type: "ADD_REQUEST", request });
    return true;
  }, []);

  /**
   * Take in a ward's emergency unlock as an Activity line. Returns whether it
   * was recorded — false when no paired device claims the machine, so the caller
   * leaves it unhandled and a later pass can land it (the same contract as
   * `ingestDeviceRequest`). Dispatches ADD_ACTIVITY directly: `addActivity`
   * stamps the time the guardian saw it, and the point of this line is the
   * moment the ward pressed the button.
   */
  const ingestDeviceAudit = useCallback((a: DeviceOverride): boolean => {
    const s = stateRef.current;
    if (s.activity.some((e) => e.auditKey === a.key)) return true;
    const who = attributeAudit(s, a.machine, true, a);
    if (!who) return false;
    dispatch({
      type: "ADD_ACTIVITY",
      event: {
        id: uid("act"),
        childId: who.childId,
        // Never in the future: the ward's clock may run ahead of ours.
        ts: Math.min(a.at * 1000, Date.now()),
        outcome: "override",
        summary: overrideSummary(who.deviceLabel, a.scope, a.durationSecs, who.released),
        auditKey: a.key,
      },
    });
    return true;
  }, []);

  /**
   * Take in a use of one of the ward's emergency controls as an Activity line
   * (the emergency-call button, or a control this build does not know by name).
   * Same contract as `ingestDeviceAudit`: false when no paired device claims the
   * machine (left unhandled, retried later); dated by the press, never future.
   * `fromReleased`: whether a device the guardian recently disconnected may
   * still land this kind of audit (every emergency audit may: the emergency
   * unlock, the emergency-call button and an emergency control this build does
   * not know by name. Nothing else from a released machine is honoured).
   */
  const landEmergencyAudit = useCallback(
    (
      a: { machine: string; at: number; atStamped?: boolean; key: string },
      outcome: "emergency_call" | "emergency_control",
      summary: (deviceLabel: string, released?: ReleasedNote) => string,
      fromReleased: boolean,
    ): boolean => {
      const s = stateRef.current;
      if (s.activity.some((e) => e.auditKey === a.key)) return true;
      const who = attributeAudit(s, a.machine, fromReleased, a);
      if (!who) return false;
      dispatch({
        type: "ADD_ACTIVITY",
        event: {
          id: uid("act"),
          childId: who.childId,
          ts: Math.min(a.at * 1000, Date.now()),
          outcome,
          summary: summary(who.deviceLabel, who.released),
          auditKey: a.key,
        },
      });
      return true;
    },
    [],
  );
  const ingestDeviceEmergencyCall = useCallback(
    (a: DeviceEmergencyCall): boolean => landEmergencyAudit(a, "emergency_call", emergencyCallSummary, true),
    [landEmergencyAudit],
  );
  const ingestDeviceEmergencyControl = useCallback(
    (a: DeviceEmergencyControl): boolean =>
      landEmergencyAudit(a, "emergency_control", emergencyControlSummary, true),
    [landEmergencyAudit],
  );

  // A phone asking to install an app ("this app, this once" — the Approvals
  // card renders it with single-use semantics). Approving is LOCAL-ONLY until
  // the signer can pin the APK's cert digest (the grant REQUIRES
  // signerCertSha256; sourcing it is the install-enactment increment).
  const ingestInstallAsk = useCallback((r: DeviceRequest & { op: "install.apk" }): boolean => {
    const s = stateRef.current;
    let childId: string | undefined;
    let device: Device | undefined;
    for (const c of s.children) {
      const d = c.devices.find(
        (dev) => dev.pairing === "paired" && dev.devicePubkey === r.machine,
      );
      if (d) {
        childId = c.id;
        device = d;
        break;
      }
    }
    if (!childId || !device) return false; // no standing YET — retry, don't drop
    const label = r.params.label ?? r.params.packageName;
    dispatch({
      type: "ADD_REQUEST",
      request: {
        id: uid("req"),
        childId,
        requester: "device",
        deviceId: device.id,
        kind: "install.app",
        createdAt: Math.min(r.ts * 1000, Date.now()),
        title: `${device.label} asks to install ${catalogLookup(r.params.packageName)?.label ?? r.params.packageName}`,
        appLabel: label,
        appId: r.params.packageName,
        status: "pending",
        reqId: r.reqId,
        nonce: r.nonce,
        machine: r.machine,
        subject: r.subject,
      },
    });
    return true;
  }, []);

  // QR onboarding: while the parent is showing a pairing QR, this holds the
  // outstanding one-time token; the phone that scans it echoes the token on
  // its STATUS heartbeat, and `foundMachine` fills in with the device's real
  // pubkey — no one types a device code. Ephemeral by design (dies with the
  // session; the token also expires device-side).
  const [phonePairing, setPhonePairing] = useState<{
    childId: string;
    token: string;
    foundMachine: string | null;
  } | null>(null);
  const phonePairingRef = useRef(phonePairing);
  phonePairingRef.current = phonePairing;

  const beginPhonePairing = useCallback((childId: string): string => {
    const token = mintPairToken();
    // Durably, not just in this session's state (S2). The in-session copy
    // drives the live "waiting for the phone" match; the ledger is what lets
    // the split-brain recovery still recognise this phone after the app was
    // closed and reopened — which is the only situation that recovery is for.
    rememberPairToken(token, childId);
    setPhonePairing({ childId, token, foundMachine: null });
    return token;
  }, []);

  const cancelPhonePairing = useCallback(() => setPhonePairing(null), []);

  // The device STATUS heartbeat (kind 31114) — each valid feed stamps the
  // matching device's `lastSeenAt`. Its ABSENCE is the signal: a wiped or
  // escaped device simply goes dark, and "last seen" is how the guardian
  // notices (the audit-gap surface). Same local-key-only decrypt seam as the
  // REQUEST intake above. A heartbeat echoing the outstanding pairing token
  // resolves the QR-onboarding wait with the device's machine pubkey.
  const [deviceStatus, setDeviceStatus] = useState<Record<string, LiveDeviceStatus>>({});
  // Mirrors deviceStatus for the []-dep callbacks (same pattern as stateRef):
  // giveTime needs the freshest reading to record the ward's standing.
  const deviceStatusRef = useRef(deviceStatus);
  useEffect(() => {
    deviceStatusRef.current = deviceStatus;
  }, [deviceStatus]);

  // Phones we are hearing from that nobody's device list references. Derived,
  // not stored: the moment one is claimed it drops out of here by itself, and
  // one that stops beating (a RELEASED phone honoring its release) ages out on
  // the next recompute rather than being re-offered for adoption.
  const unclaimed = useMemo(
    () => unclaimedDevices(state.children, deviceStatus, livePairTokens(), Date.now()),
    [state.children, deviceStatus],
  );

  // Per-device, per-day usage history (design memo B1). Its OWN localStorage key
  // (not the state blob, not the household backup): it's observational, high-
  // churn, and regenerates. Pruned to ~60 days on load so it can't grow forever.
  const [usageHistory, setUsageHistory] = useState<UsageHistory>(() => {
    try {
      const raw = localStorage.getItem(USAGE_KEY);
      const parsed = raw ? (JSON.parse(raw) as UsageHistory) : emptyUsageHistory;
      return parsed && parsed.byMachine ? pruneHistory(parsed, Date.now()) : emptyUsageHistory;
    } catch {
      return emptyUsageHistory;
    }
  });
  useEffect(() => {
    try {
      localStorage.setItem(USAGE_KEY, JSON.stringify(usageHistory));
    } catch {
      /* storage full / blocked — the weekly picture just won't persist */
    }
  }, [usageHistory]);

  // B3 aggregator: whenever the usage history moves, send each device of a
  // multi-device child its "elsewhere" view (USAGE_SYNC 31115) so the wardens
  // can enforce the POOLED budget. Change-gated per device (identical view →
  // no publish) with a 60s floor; ts strictly monotonic per subject so a
  // warden's replay rule never rejects a legitimate consecutive sync. Local
  // signer only — the same guard as the STATUS intake poll below.
  const lastSyncSentRef = useRef<Record<string, { key: string; at: number }>>({});
  const lastSyncTsRef = useRef<Record<string, number>>({});
  useEffect(() => {
    const s = signer.current;
    if (!s?.publishUsageSyncs || stateRef.current.signer.kind !== "local") return;
    const nowMs = Date.now();
    for (const child of stateRef.current.children) {
      const devices = child.devices.filter(
        (d) => d.pairing === "paired" && /^[0-9a-f]{64}$/.test(d.devicePubkey ?? ""),
      );
      if (devices.length < 2) continue;
      const subject = child.dependantPubkey;
      if (!subject) continue;

      const payloads: Record<string, import("../wire/usageSync").UsageSyncPayload> = {};
      for (const receiver of devices) {
        const machine = receiver.devicePubkey as string;
        // The day the RECEIVER is currently in (its freshest STATUS); without
        // one we can't name the day honestly, so skip it this round.
        const dayKey = deviceStatus[machine]?.dayKey;
        if (!dayKey) continue;
        const view = buildUsageSyncForDevice({
          subject,
          receiverMachine: machine,
          dayKey,
          ts: 0, // stamped below, outside the change-key
          devices: devices.map((d) => {
            const m = d.devicePubkey as string;
            return {
              machine: m,
              secs: usageHistory.byMachine[m]?.[dayKey] ?? 0,
              minutesB64: usageHistory.minutesByMachine?.[m]?.[dayKey],
              chargeableB64: usageHistory.chargeableByMachine?.[m]?.[dayKey],
            };
          }),
        });
        if (view.spentElsewhereTodaySecs === 0 && !view.elsewhereMinutesToday) continue;
        const key = JSON.stringify({ ...view, ts: 0 });
        const last = lastSyncSentRef.current[machine];
        if (last && (last.key === key || nowMs - last.at < 60_000)) continue;
        const ts = Math.max(Math.floor(nowMs / 1000), (lastSyncTsRef.current[subject] ?? 0) + 1);
        lastSyncTsRef.current[subject] = ts;
        lastSyncSentRef.current[machine] = { key, at: nowMs };
        payloads[machine] = { ...view, ts };
      }
      if (Object.keys(payloads).length > 0) {
        // Fire-and-forget: a failed relay publish just retries on the next
        // history change (the change-gate key was recorded; the 60s floor
        // passes and an identical view won't resend — acceptable: the NEXT
        // real usage change re-triggers, and staleness only under-counts).
        void s.publishUsageSyncs(child.id, payloads).catch(() => {});
      }
    }
  }, [usageHistory, deviceStatus]);

  // The published Kintrinsic artifact manifest (#44) — one fetch per session,
  // fail-quiet: no manifest simply means no update to offer.
  const [updateManifest, setUpdateManifest] = useState<UpdateManifest | null>(null);
  const [debManifest, setDebManifest] = useState<DebManifest | null>(null);

  /** Re-read the published artifact manifests. Mounted-once was a trap: a
   *  release published while this app sat open was invisible until the guardian
   *  closed and reopened it, so the Update button kept offering the version
   *  from whenever the app happened to start (hit twice on 2026-07-26, two
   *  releases in one session). Now also re-read on focus + pull-to-refresh.
   *
   *  D2: the primary source is the signed relay announcement (verified against
   *  the pinned release key); the origin JSON feeds are the unsigned fallback
   *  until the fleet is proven on relays (then D3 removes them). */
  const refetchManifests = useCallback(async () => {
    const [relay, apk, deb] = await Promise.all([
      fetchAllReleaseManifests().catch(() => ({ ward: null, carrier: null, deb: null })),
      fetchManifest().catch(() => null),
      // The Linux artifact, so a paired laptop can be told it's behind too.
      fetchDebManifest().catch(() => null),
    ]);
    const ward = relay.ward ?? apk;
    // The relay announcement carries the .deb's sha256 as `apkSha256`.
    const linux = relay.deb ? { ...relay.deb, path: "", sha256: relay.deb.apkSha256 } : deb;
    if (ward) setUpdateManifest(ward);
    if (linux) setDebManifest(linux);
  }, []);

  useEffect(() => {
    void refetchManifests();
  }, [refetchManifests]);

  /**
   * Give a child minutes without them asking — and after a "no" you've thought
   * better of. Rides a signed `gift` clause rather than the grant path, since a
   * GRANT must echo a pending request; before this the only lever was editing
   * the schedule, which rewrites a standing rule to solve a one-off.
   */
  const giveTime = useCallback(
    async (
      childId: string,
      minutes: number,
      groupId?: string,
      opts?: GiftOptions,
    ): Promise<SendResult> => {
      const s = signer.current;
      if (!s?.signGiftClause || !s.status().connected) return false;
      const child = stateRef.current.children.find((c) => c.id === childId);
      const devicePolicy = child?.policies.find((p) => p.scope.kind === "device");
      // The child's own day boundary, never the guardian phone's — schedule,
      // then budget, then (a named-times-only ward's only tz) buckets (C-1).
      const tz = resolveChildTz(devicePolicy);
      // Some devices may be away from the home network: the carrier holds the
      // change for them. The gift IS signed either way, so it is logged — with
      // the real split of who got it and who is still waiting.
      let queued: Extract<ClauseDelivery, { outcome: "queued" }> | null = null;
      let wraps: string[] | undefined;
      try {
        try {
          wraps = (await s.signGiftClause(childId, minutes, tz, groupId, opts)).wraps;
        } catch (err) {
          if (!(err instanceof QueuedForHomeNetworkError)) throw err;
          queued = queuedDelivery(err);
          wraps = queued.wraps;
        }
        // Record the standing alongside the gift. "You gave 5 more minutes"
        // reads the same whether the ward was on target or two hours over;
        // saying which makes the pattern visible across a week instead of
        // only in the moment it was granted.
        const note = child
          ? standingNote(standingFor(child, deviceStatusRef.current))
          : null;
        const groupLabel = groupId
          ? devicePolicy?.buckets?.buckets.find((b) => b.id === groupId)?.label
          : undefined;
        // Times: name the kind and the devices when the gift was narrowed, so the
        // log says what actually went where ("30 more minutes of Learning time
        // on Sam's laptop"), not just that some minutes were given.
        const kind = opts?.time
          ? ` of ${timeLabelFor(devicePolicy?.times, opts.time) ?? "another kind of time"}`
          : "";
        const where =
          opts?.deviceIds && child
            ? ` on ${opts.deviceIds
                .map((id) => child.devices.find((d) => d.id === id)?.label)
                .filter(Boolean)
                .join(" and ")}`
            : "";
        const what = groupLabel
          ? `You gave ${minutes} more minutes to ${groupLabel}`
          : `You gave ${minutes} more minutes${kind}${where}`;
        // Named times (M-2): a gift straight to a group credits its cap the
        // same way an approved bucket extend does — record it structurally.
        addActivity(
          childId,
          "rule-changed",
          (note ? `${what} (${note})` : what) + (queued ? undeliveredNote(queued) : ""),
          groupId ? { bucketId: groupId, minutesGranted: minutes } : undefined,
          wraps,
        );
        return queued ? { outcome: "queued", message: queuedSendLine(queued) } : true;
      } catch (err) {
        if (err instanceof SignerCancelled) return false;
        throw err;
      }
    },
    [addActivity, queuedDelivery],
  );

  /**
   * Call a stand-down ("finish up now"), or lift one. The inverse of
   * [giveTime], and gated the same way: nothing is claimed unless something was
   * signed.
   */
  const standDown = useCallback(
    async (childId: string, lift = false): Promise<SendResult> => {
      const s = signer.current;
      if (!s?.signStandDownClause || !s.status().connected) return false;
      const child = stateRef.current.children.find((c) => c.id === childId);
      const devicePolicy = child?.policies.find((p) => p.scope.kind === "device");
      // The ward's own day boundary decides when it lapses, never the
      // guardian phone's — the same rule a gift's expiry follows (C-1).
      const tz = resolveChildTz(devicePolicy);
      let queued: Extract<ClauseDelivery, { outcome: "queued" }> | null = null;
      let wraps: string[] | undefined;
      try {
        try {
          wraps = (await s.signStandDownClause(childId, { lift, tz })).wraps;
        } catch (err) {
          if (!(err instanceof QueuedForHomeNetworkError)) throw err;
          queued = queuedDelivery(err);
          wraps = queued.wraps;
        }
        addActivity(
          childId,
          "rule-changed",
          (lift ? "You allowed them back on" : "You asked them to finish up now") +
            (queued ? undeliveredNote(queued) : ""),
          undefined,
          wraps,
        );
        return queued ? { outcome: "queued", message: queuedSendLine(queued) } : true;
      } catch (err) {
        if (err instanceof SignerCancelled) return false;
        throw err;
      }
    },
    [addActivity, queuedDelivery],
  );

  const openMaintenanceWindow = useCallback(
    async (childId: string, minutes: number): Promise<SendResult> => {
      const s = signer.current;
      if (!s?.signMaintenanceClause || !s.status().connected) return false;
      let queued: Extract<ClauseDelivery, { outcome: "queued" }> | null = null;
      let wraps: string[] | undefined;
      try {
        try {
          wraps = (await s.signMaintenanceClause(childId, minutes)).wraps;
        } catch (err) {
          if (!(err instanceof QueuedForHomeNetworkError)) throw err;
          queued = queuedDelivery(err);
          wraps = queued.wraps;
        }
        addActivity(
          childId,
          "rule-changed",
          (minutes <= 0
            ? "You closed the install window"
            : `You allowed installs for ${minutes} minutes`) + (queued ? undeliveredNote(queued) : ""),
          undefined,
          wraps,
        );
        // Held for the home network is NOT an open window: the screen must
        // say it is waiting, not count down one the phone never received.
        return queued ? { outcome: "queued", message: queuedSendLine(queued) } : true;
      } catch (err) {
        if (err instanceof SignerCancelled) return false;
        throw err;
      }
    },
    [addActivity, queuedDelivery],
  );

  const sendCharterUpdate = useCallback(
    async (childId: string): Promise<SendResult> => {
      const manifest = updateManifest;
      if (!manifest || !signer.current!.status().connected) return false;
      // A relay-announced release (and a current origin JSON) names every
      // source, GitHub Release first — the clause carries ONE. GitHub only
      // when every one of this ward's phones has reported a version that
      // follows its redirect (≥ 0.6.13); otherwise, or when any is silent,
      // the directly-servable canonical Blossom address, as before — wards
      // ≤ 0.6.9 have no fallback beyond the named url. Never a CDN redirect
      // target (2026-08-27). Older origin JSON names a single Blossom `url`;
      // only very old manifests fall back to a same-origin path. Either way
      // the ward re-verifies the bytes against the clause's sha256 + cert pins.
      const phones =
        stateRef.current.children
          .find((c) => c.id === childId)
          ?.devices.filter((d) => d.platform === "android") ?? [];
      const followsRedirects = allFollowRedirects(
        phones.map((d) => deviceStatusRef.current[d.devicePubkey as string]?.appVersionCode),
        WARD_FOLLOWS_REDIRECTS_FROM,
      );
      const mirrors = (manifest as Partial<ReleaseManifest>).urls;
      const url =
        (mirrors && pickInstallUrl(mirrors, manifest.apkSha256, followsRedirects)) ??
        (manifest.url
          ? manifest.url
          : new URL(manifest.path ?? APK_PATH, window.location.origin).toString());
      let queued: Extract<ClauseDelivery, { outcome: "queued" }> | null = null;
      let wraps: string[] | undefined;
      try {
        try {
          wraps = (await signer.current!.signUpdateClause(childId, manifest, url)).wraps;
        } catch (err) {
          if (!(err instanceof QueuedForHomeNetworkError)) throw err;
          queued = queuedDelivery(err);
          wraps = queued.wraps;
        }
        addActivity(
          childId,
          "rule-changed",
          `You sent a Kintrinsic update (${manifest.versionName}) to the devices` +
            (queued ? undeliveredNote(queued) : ""),
          undefined,
          wraps,
        );
        return queued ? { outcome: "queued", message: queuedSendLine(queued) } : true;
      } catch (err) {
        if (err instanceof SignerCancelled) return false;
        throw err;
      }
    },
    [updateManifest, addActivity, queuedDelivery],
  );

  const sendLinuxUpdate = useCallback(
    async (childId: string, deviceId: string): Promise<SendResult> => {
      const s = signer.current;
      if (!s?.signDebUpdateClause || !s.status().connected) return false;
      const device = stateRef.current.children
        .find((c) => c.id === childId)
        ?.devices.find((d) => d.id === deviceId);
      if (!device?.devicePubkey) return false;
      const offer = linuxUpdateOffer(device, deviceStatusRef.current, debManifest);
      if (offer?.kind !== "install") return false;
      let queued: Extract<ClauseDelivery, { outcome: "queued" }> | null = null;
      let wraps: string[] | undefined;
      try {
        try {
          wraps = (await s.signDebUpdateClause(childId, device.devicePubkey, offer.deb, offer.url))
            .wraps;
        } catch (err) {
          if (!(err instanceof QueuedForHomeNetworkError)) throw err;
          queued = queuedDelivery(err);
          wraps = queued.wraps;
        }
        addActivity(
          childId,
          "rule-changed",
          `You sent a Kintrinsic update (${offer.deb.versionName}) to ${device.label}` +
            (queued ? undeliveredNote(queued) : ""),
          undefined,
          wraps,
        );
        return queued ? { outcome: "queued", message: queuedSendLine(queued) } : true;
      } catch (err) {
        if (err instanceof SignerCancelled) return false;
        throw err;
      }
    },
    [debManifest, addActivity, queuedDelivery],
  );

  const resetDeviceScreenLock = useCallback(
    async (childId: string, deviceId: string, newPin: string): Promise<boolean> => {
      const s = signer.current;
      const device = stateRef.current.children
        .find((c) => c.id === childId)
        ?.devices.find((d) => d.id === deviceId);
      if (!device) return false;
      // Never a silent no-op: the guardian has just typed a PIN and tapped send.
      if (!s || !s.status().connected) {
        throw new Error("Not sent: your signer isn't connected. Reconnect it and try again.");
      }
      if (!device.devicePubkey || device.pairing !== "paired") {
        throw new Error(`Not sent: ${device.label} isn't paired with you.`);
      }
      try {
        // The relays THIS device uses, plus the defaults (as a release does).
        const relays = [...new Set([...deviceRelays(device, DEFAULT_RELAYS), ...DEFAULT_RELAYS])];
        const out = await s.signScreenLockReset(
          { machine: device.devicePubkey, relays, label: device.label },
          newPin,
        );
        dispatch({
          type: "SET_DEVICE_SCREEN_LOCK_RESET",
          childId,
          deviceId,
          reset: { id: out.id, issuedAt: out.issuedAt, ...(out.held ? { held: true } : {}) },
        });
        // No wraps are kept: the Activity line names the act, never the PIN.
        addActivity(
          childId,
          "rule-changed",
          (newPin === ""
            ? `You removed the screen lock on ${device.label}`
            : `You reset the screen lock on ${device.label}`) +
            (out.held ? waitingAnswerNote([device.label]) : ""),
        );
        return true;
      } catch (err) {
        if (err instanceof SignerCancelled) return false;
        throw err;
      }
    },
    [addActivity],
  );

  const setDeviceDebugging = useCallback(
    async (
      childId: string,
      deviceId: string,
      grant: { allow: boolean; until?: number },
    ): Promise<SendResult> => {
      const s = signer.current;
      const device = stateRef.current.children
        .find((c) => c.id === childId)
        ?.devices.find((d) => d.id === deviceId);
      if (!s || !s.status().connected || !device?.devicePubkey || device.pairing !== "paired") {
        return false;
      }
      let queued: Extract<ClauseDelivery, { outcome: "queued" }> | null = null;
      let wraps: string[] | undefined;
      // The value the signer put in the clause, so the record matches what the
      // device sees (the signer may bump it past the clock to stay monotonic).
      let issuedAt: number | undefined;
      try {
        try {
          const out = await s.signDebuggingClause(childId, device.devicePubkey, grant);
          wraps = out.wraps;
          issuedAt = out.issuedAt;
        } catch (err) {
          if (!(err instanceof QueuedForHomeNetworkError)) throw err;
          queued = queuedDelivery(err);
          wraps = queued.wraps;
          issuedAt = err.issuedAt;
        }
        // Recorded either way: it WAS signed, and a held wrap still goes out on
        // the home network. The screen words a held one as waiting, not as sent.
        dispatch({
          type: "SET_DEVICE_DEBUGGING",
          childId,
          deviceId,
          debugging: {
            allow: grant.allow,
            ...(grant.allow && grant.until != null ? { until: grant.until } : {}),
            issuedAt: issuedAt ?? Math.floor(Date.now() / 1000),
            // Replaces the whole record, so a later non-held send clears this.
            ...(queued ? { held: true } : {}),
          },
        });
        addActivity(
          childId,
          "rule-changed",
          (grant.allow
            ? `You turned on USB debugging on ${device.label}`
            : `You turned off USB debugging on ${device.label}`) +
            (queued ? undeliveredNote(queued) : ""),
          undefined,
          wraps,
        );
        return queued ? { outcome: "queued", message: queuedSendLine(queued) } : true;
      } catch (err) {
        if (err instanceof SignerCancelled) return false;
        throw err;
      }
    },
    [addActivity, queuedDelivery],
  );

  const ingestDeviceStatus = useCallback((status: DeviceStatus) => {
    // Gate BEFORE anything is recorded: an authentic wrap is not proof of
    // pairing (see ./statusAdmission), and everything below is persisted.
    const admission = admitStatus(status, stateRef.current.children, livePairTokens());
    if (admission === "stranger") return;
    if (admission === "pairing") {
      // Live status only — what the pairing flow and the unclaimed-device
      // recovery read. No usage history for a machine no child claims yet.
      setDeviceStatus((prev) => {
        const cur = prev[status.machine];
        const merged = mergeDeviceStatus(cur, status);
        return merged === cur ? prev : { ...prev, [status.machine]: merged };
      });
      const waiting = phonePairingRef.current;
      if (waiting && status.pairToken === waiting.token && !waiting.foundMachine) {
        setPhonePairing({ ...waiting, foundMachine: status.machine });
      }
      return;
    }
    dispatch({
      type: "SET_DEVICE_LAST_SEEN",
      machine: status.machine,
      lastSeenAt: status.ts * 1000,
    });
    // Record the day's usage for the weekly picture (B1) + the device's minute
    // journal (B3 union rule). recordUsage keeps the max seen / unions the
    // journal and returns the same ref on a no-op, so repeat polls don't churn.
    setUsageHistory((h) =>
      recordUsage(
        h,
        status.machine,
        status.dayKey,
        status.usedTodaySecs,
        status.activeMinutesToday,
        status.chargeableMinutesToday,
      ),
    );
    // Keep the freshest live report per machine — screens prefer the device's
    // REAL state over the local guess while it's fresh (liveStatusFor).
    setDeviceStatus((prev) => {
      const cur = prev[status.machine];
      const merged = mergeDeviceStatus(cur, status);
      return merged === cur ? prev : { ...prev, [status.machine]: merged };
    });
    const pending = phonePairingRef.current;
    if (pending && status.pairToken === pending.token && !pending.foundMachine) {
      setPhonePairing({ ...pending, foundMachine: status.machine });
    }
  }, []);

  // POLLED, not pushed: a long-lived relay subscription dies silently in a
  // browser (proxies idle-drop websockets after ~60s and nostr-tools does not
  // resubscribe on reconnect — caught live when a paired phone's heartbeats
  // stopped arriving mid-session). A short fresh query per tick is immune and
  // idempotent: lastSeenAt is monotonic, the token match fires once, and
  // REQUESTs dedupe by reqId (in-session set + the persisted queue). ONE
  // query feeds both intakes — STATUS heartbeats and the children's asks.
  // Fast cadence while a pairing QR is on screen — the parent is watching.
  const seenReqIds = useRef<Set<string>>(new Set());
  const seenAudits = useRef<Set<string>>(new Set());
  const phonePairingWaiting = !!(phonePairing && !phonePairing.foundMachine);

  /**
   * How far back the next read asks for, and which wraps it can skip.
   *
   * Re-reading the whole day every 30s was described here as free because the
   * ingests dedupe. The ingests do — the DECRYPTION does not. Every tick pulled
   * the full 24h of gift-wraps down again and ran a NIP-44 unwrap on each one
   * before anything could recognise it as old news, so a guardian with a busy
   * day paid hundreds of decryptions a minute, forever, to learn nothing. On a
   * phone that is the app's whole battery cost (decented, 2026-08-01).
   *
   * So: a cursor for the wire, and a handled-set for the CPU. The 24h floor
   * still applies, which keeps the property that made the wide window worth
   * having — a wrap that could not be ingested yet (an ask from a phone this
   * guardian hasn't added) is left unhandled, holds the cursor where it is, and
   * is retried every tick until it lands or ages out. The first read of a
   * session has no cursor and sweeps the full day, so a reload always heals.
   *
   * The cursor has one blind spot, so it is not the only thing deciding: a
   * wrap published LATE. A ward builds an emergency unlock's wrap at its first
   * poll after the press, even offline, so when the phone finally reaches a
   * relay the wrap's `created_at` is already behind the cursor and the narrow
   * window would never ask for it. So a read is also a sweep of the whole floor
   * window (cursor ignored) every SWEEP_INTERVAL_SECS, and whenever the app
   * comes to the foreground or is pulled to refresh. Handled wraps cost no
   * decryption, so a sweep costs the download only.
   */
  const pollCursor = useRef<number | null>(null);
  /** Start time of the last sweep that completed; null = none this session. */
  const lastSweepAt = useRef<number | null>(null);
  /** Wrap id to the audit key it produced, if any (see `WrapIngestContext`). */
  const handledWraps = useRef<Map<string, string | undefined>>(new Map());
  /** Audits read but not yet attributable, so they are not decrypted every tick. */
  const unlandedAudits = useRef<Map<string, { audit: DeviceAudit; sig: string }>>(new Map());
  /**
   * Who an audit can be attributed to depends only on which machines are paired
   * and which were recently disconnected, so that is what an unlanded audit
   * waits on. (Children and devices change often for other reasons: a heartbeat
   * moves `lastSeenAt`. None of that can attribute a press.)
   */
  const landingSig = useCallback((): string => {
    const s = stateRef.current;
    const paired = s.children.flatMap((c) =>
      c.devices.filter((d) => d.pairing === "paired" && d.devicePubkey).map((d) => d.devicePubkey as string),
    );
    const released = liveReleased(s.releasedDevices, Date.now()).map((r) => r.machine);
    return JSON.stringify([paired.sort(), released.sort()]);
  }, []);

  /** The intake's view of this provider — shared by the relay poll and the
   *  home-network drain, so a wrap arriving by both is handled once. */
  const wrapContext = useCallback(
    (guardianSk: Uint8Array) => ({
      guardianSk,
      handledWraps: handledWraps.current,
      unlandedAudits: unlandedAudits.current,
      landingSig,
      seenReqIds: seenReqIds.current,
      hasRequest: (reqId: string) => stateRef.current.requests.some((r) => r.reqId === reqId),
      ingestStatus: ingestDeviceStatus,
      ingestRequest: ingestDeviceRequest,
      seenAudits: seenAudits.current,
      hasAudit: (key: string) => stateRef.current.activity.some((a) => a.auditKey === key),
      ingestAudit: ingestDeviceAudit,
      ingestEmergencyCall: ingestDeviceEmergencyCall,
      ingestEmergencyControl: ingestDeviceEmergencyControl,
    }),
    [
      ingestDeviceStatus,
      ingestDeviceRequest,
      ingestDeviceAudit,
      ingestDeviceEmergencyCall,
      ingestDeviceEmergencyControl,
      landingSig,
    ],
  );

  /** One relay read: STATUS heartbeats + the children's asks. Hoisted out of
   *  the interval so a focus event and a pull-to-refresh can run exactly the
   *  same fetch the timer does. `sweep` forces a full-floor read (see above):
   *  the foreground and pull-to-refresh callers pass it. */
  const pollRelayOnce = useCallback(async (opts: { sweep?: boolean } = {}) => {
    if (stateRef.current.signer.kind !== "local") return;
    let guardianSk: Uint8Array;
    try {
      guardianSk = loadOrCreateGuardianKey();
    } catch {
      return;
    }
    const guardianPk = getPublicKey(guardianSk);
    const pool = new SimplePool();
    // Stamped BEFORE the read, so anything published while it is in flight is
    // still inside the next window rather than falling down the gap.
    const startedAt = Math.floor(Date.now() / 1000);
    // Asks stay approvable for hours (the child may be waiting at the lock
    // screen while the parent's phone was in a pocket), so the day-wide floor
    // stands — the cursor only ever narrows the window WITHIN it.
    const { since, sweep } = readWindow(
      pollCursor.current,
      lastSweepAt.current,
      startedAt,
      opts.sweep === true,
    );
    // Set by anything this round could not finish with. It pins the cursor, so
    // the wide window keeps coming back until the wrap lands or ages out.
    let unfinished = false;
    // The union of every PAIRED device's own relays, plus the current
    // defaults — read fresh each tick so a device paired a moment ago (or one
    // still on an older default) is never left off the poll. Read fresh each
    // tick rather than closed over, so a pairing made mid-session is covered
    // on its very next poll rather than needing a reload.
    // Plus the relays of a device disconnected in the last 14 days: it sends the
    // audits it was holding when it hears the release, and those must be heard.
    const relays = [
      ...new Set([
        ...allPairingRelays(stateRef.current.children, DEFAULT_RELAYS),
        ...releasedRelays(stateRef.current.releasedDevices, Date.now()),
      ]),
    ];
    try {
      // querySync forwards these options to subscribeEose; onauth permits
      // exactly one authenticated retry after a private relay's CLOSED.
      const queryOptions = { maxWait: 10_000, onauth: localRelayAuth(guardianSk) };
      const wraps = await pool.querySync(relays, {
        kinds: [1059],
        "#p": [guardianPk],
        since,
      }, queryOptions);
      const ctx = wrapContext(guardianSk);
      for (const w of wraps) {
        // The same intake the home-network drain uses (./ingestWrap).
        // An "unlanded" ask holds the cursor open so the wide window keeps
        // coming back until it lands or ages out.
        if (ingestWrap(w, ctx).kind === "unlanded") unfinished = true;
      }
      pollCursor.current = nextCursor(pollCursor.current, startedAt, unfinished);
      // Only a read that completed counts as a sweep: a failed one covered
      // nothing (it threw before here), so the next tick sweeps again.
      if (sweep) lastSweepAt.current = startedAt;
      trimHandled(handledWraps.current);
    } catch {
      // Offline / relay down — routine; the next tick retries. The cursor is
      // deliberately left where it was: a failed read has covered nothing.
    } finally {
      pool.close(relays);
    }
  }, [wrapContext]);

  useEffect(() => {
    if (state.signer.kind !== "local") return;
    let stopped = false;
    const tick = () => {
      if (stopped) return;
      // A hidden app has nobody reading the screen it would update, and the
      // notification that actually matters comes from the carrier's own socket
      // — not from here. Most platforms freeze a backgrounded timer for us, but
      // "most" is not all: a desktop tab behind another window, and an Android
      // WebView, both keep firing. Skipping is what makes that free.
      if (typeof document !== "undefined" && document.visibilityState === "hidden") return;
      void pollRelayOnce();
    };
    tick();
    const id = setInterval(tick, phonePairingWaiting ? 5_000 : 30_000);
    return () => {
      stopped = true;
      clearInterval(id);
    };
  }, [state.signer.kind, pollRelayOnce, phonePairingWaiting]);

  /**
   * One drain of the carrier's home-network inbox: wraps wards sent over their
   * direct link. They go through exactly the intake the relay poll uses, so a
   * wrap that also arrives by relay (same id) collapses to one entry. The
   * carrier is told it may forget a wrap only after the state that holds its
   * result has been persisted (the consume queue, flushed by the persist
   * effect) — rejected, unreadable and duplicate wraps are consumed too.
   */
  const drainLocalOnce = useCallback(() => {
    if (stateRef.current.signer.kind !== "local") return;
    // Feature-detect before doing any work: a browser or older shell has no inbox.
    if (typeof window.CharterCarrier?.localInbox !== "function") return;
    let guardianSk: Uint8Array;
    try {
      guardianSk = loadOrCreateGuardianKey();
    } catch {
      return;
    }
    drainLocalInbox({
      inbox: localInbox,
      ingest: (w, verifiedAt) => ingestWrap(w, wrapContext(guardianSk), verifiedAt),
      queue: consumeQueue,
    });
    trimHandled(handledWraps.current);
    // Anything that needs no new state (statuses, duplicates, rejects) can go
    // now; a new ask waits for the persist effect to see it written.
    flushLocalConsume(stateRef.current);
  }, [wrapContext, consumeQueue, flushLocalConsume]);

  useEffect(() => {
    if (state.signer.kind !== "local") return;
    const run = () => {
      if (typeof document !== "undefined" && document.visibilityState === "hidden") return;
      drainLocalOnce();
    };
    run(); // on startup
    const onVisible = () => {
      if (document.visibilityState === "visible") drainLocalOnce();
    };
    document.addEventListener("visibilitychange", onVisible);
    const id = setInterval(run, 2_000);
    return () => {
      document.removeEventListener("visibilitychange", onVisible);
      clearInterval(id);
    };
  }, [state.signer.kind, drainLocalOnce]);

  // The home-network route (live sessions, or why there is none), read ONCE
  // per poll below and shared with every screen through the context — device
  // rows used to poll the bridge themselves, a `localInfo()` call per row.
  const [localRouteView, setLocalRouteView] = useState<LocalRouteView>(() => readLocalRoute());

  // While the app is on screen, ask the carrier how each home-network wrap is
  // getting on (queued, sent, received, then the ward's ACK) until it is final,
  // and refresh the shared route view. This is the ONLY local poll the screens
  // depend on.
  useEffect(() => {
    const poll = () => {
      if (typeof document !== "undefined" && document.visibilityState === "hidden") return;
      const next = readLocalRoute();
      setLocalRouteView((cur) => (sameLocalRoute(cur, next) ? cur : next));
      if (typeof window.CharterCarrier?.localDelivery !== "function") return;
      const ids = idsToPoll(recordsOf(stateRef.current.localDeliveries), Date.now());
      if (ids.length === 0) return;
      const states = localDelivery(ids);
      if (states) dispatch({ type: "APPLY_LOCAL_DELIVERY", states });
    };
    poll();
    const onVisible = () => {
      if (document.visibilityState === "visible") poll();
    };
    document.addEventListener("visibilitychange", onVisible);
    const id = setInterval(poll, 3_000);
    return () => {
      document.removeEventListener("visibilitychange", onVisible);
      clearInterval(id);
    };
  }, []);

  /** Everything a guardian expects a "refresh" to cover: what the devices have
   *  reported, and what versions the site is publishing. */
  const [refreshing, setRefreshing] = useState(false);
  const [refreshNotice, setRefreshNotice] = useState<string | null>(null);
  // Which pull owns the header. A late timeout from an abandoned refresh must
  // not clobber the state of the one the guardian just started.
  const refreshSeq = useRef(0);
  const refreshNow = useCallback(async () => {
    const seq = ++refreshSeq.current;
    setRefreshing(true);
    setRefreshNotice(null);
    const outcome = await raceRefresh(
      Promise.all([pollRelayOnce({ sweep: true }), refetchManifests()]),
    );
    if (refreshSeq.current !== seq) return;
    setRefreshing(false);
    if (outcome !== "done") {
      // "Checking…" that never ends taught decented nothing in airplane mode
      // (2026-08-10): end it, and say so. One line for both causes — the app
      // cannot tell a downed relay from no connection, so it doesn't pretend.
      setRefreshNotice(REFRESH_OFFLINE_NOTICE);
      setTimeout(() => {
        if (refreshSeq.current === seq) setRefreshNotice(null);
      }, 6_000);
    }
  }, [pollRelayOnce, refetchManifests]);

  /**
   * Refresh when the app comes back to the foreground. A backgrounded PWA has
   * its timers frozen by the OS, so the 30s poll simply does not run while the
   * guardian is elsewhere — and on returning they were looking at whatever was
   * true when they left. This is what made "close and reopen it" the only way
   * to see a device's new version (decented, 2026-07-26); pull-to-refresh is the
   * manual version of the same fetch, not a substitute for it.
   */
  useEffect(() => {
    const onVisible = () => {
      if (document.visibilityState === "visible") void refreshNow();
    };
    document.addEventListener("visibilitychange", onVisible);
    return () => document.removeEventListener("visibilitychange", onVisible);
  }, [refreshNow]);

  // --- Signed rule changes ---------------------------------------------

  /**
   * Sign a policy change when it can actually be delivered, and say WHICH of
   * those happened.
   *
   * A draft is a real feature — rules legitimately predate the phone (write the
   * charter, then pair) — but this used to return a bare `true` for "signed and
   * sent" AND for "saved here, nothing left the building", so every caller
   * logged "You updated the daily time limit" either way. decented set
   * Mia's limit to 15 minutes on 2026-07-27 against a ward whose phone
   * Kintrinsic held no device record for: it saved, it read as done, and the
   * phone never heard a word (`clausesSeen=0`). A rule that never travelled
   * must not look identical to one that did — transparency is the invariant, so
   * the ward's phone and the guardian's screen have to agree.
   *
   * Undeliverable is decided BEFORE signing, so nobody is asked to approve a
   * clause that has nowhere to go.
   */
  const deliverIfConnected = useCallback(
    async (childId: string, send: (s: Signer) => Promise<SignOutcome>): Promise<ClauseDelivery> => {
      const blocked = clauseDeliveryPrecheck(
        signer.current!.status().connected,
        resolveChild(childId)?.devices.length ?? 0,
      );
      if (blocked) return blocked;
      try {
        const signed = await send(signer.current!);
        return signed.wraps && signed.wraps.length > 0 ? { outcome: "sent", wraps: signed.wraps } : { outcome: "sent" };
      } catch (err) {
        if (err instanceof SignerCancelled) return { outcome: "cancelled" };
        // The relays failed but the carrier is holding the change for a ward
        // that isn't home yet. The rule is saved here and on its way — but it
        // has NOT been sent, and must not read as if it had.
        if (err instanceof QueuedForHomeNetworkError) return queuedDelivery(err);
        throw err;
      }
    },
    [resolveChild, queuedDelivery],
  );
  const signClauseIfConnected = useCallback(
    (childId: string, policy: Policy) => deliverIfConnected(childId, (s) => s.signClause(childId, policy)),
    [deliverIfConnected],
  );

  // Send a child's standing rules again, every policy under ONE
  // confirmation, to the one device asked for. A newly paired device was
  // never a target of any earlier save, so it has no clause until this runs;
  // the child's other devices are left alone, since they may hold rules newer
  // than this phone's copy. Logged either way.
  const resendRules = useCallback(
    (childId: string, machine: string, to: string): Promise<ResendOutcome> =>
      inChildQueue(childId, async () => {
        const child = stateRef.current.children.find((c) => c.id === childId);
        const policies = child?.policies ?? [];
        if (!child || policies.length === 0) return { outcome: "nothing" };
        const blocked = clauseDeliveryPrecheck(
          signer.current!.status().connected,
          resolveChild(childId)?.devices.some((d) => d.pubkey === machine) ? 1 : 0,
        );
        const retry = `use “Send rules again” on ${to} to retry`;
        if (blocked) {
          const message = `Their rules have not reached ${to}${undeliveredNote(blocked)}`;
          addActivity(childId, "rule-changed", message);
          return { outcome: "not-sent", message };
        }
        let results: Array<{ ok: true; wraps?: string[] } | { error: unknown }>;
        try {
          results = await signer.current!.signClauses(
            childId,
            policies,
            `Send ${child.name}'s rules to ${to} only`,
            machine,
          );
        } catch (err) {
          if (err instanceof SignerCancelled) {
            const message = `Their rules were not sent to ${to} — ${retry}`;
            addActivity(childId, "rule-changed", message);
            return { outcome: "cancelled", message };
          }
          results = policies.map(() => ({ error: err }));
        }
        const failed = results.filter((r): r is { error: unknown } => "error" in r);
        if (failed.length === 0) {
          if (policies.some((p) => lifelineSendable(p.lifeline))) {
            dispatchNow({ type: "MARK_LIFELINE_STATED", childId, devicePubkeys: [machine] });
          }
          const message = `Their rules went to ${to}`;
          addActivity(childId, "rule-changed", message);
          return { outcome: "sent", message };
        }
        const queued = failed.every((f) => f.error instanceof QueuedForHomeNetworkError);
        const first = failed[0].error;
        const why = queued
          ? queuedDelivery(first as QueuedForHomeNetworkError).message
          : first instanceof Error
            ? first.message
            : "Couldn't send them.";
        const message = `Their rules have not all reached ${to}: ${why} If this lasts, ${retry}.`;
        addActivity(childId, "rule-changed", message);
        return { outcome: queued ? "queued" : "not-sent", message };
      }),
    [resolveChild, addActivity, queuedDelivery, inChildQueue, dispatchNow],
  );

  // Close the pairing loop: a just-paired device has never been a target of
  // any rule save, so the standing charter goes to it by itself the moment
  // the device is committed — instead of an instruction to re-save.
  const pendingResends = useRef<PendingResend[]>([]);
  useEffect(() => {
    const ready = readyResends(pendingResends.current, state.children);
    if (ready.length === 0) return;
    pendingResends.current = pendingResends.current.filter((p) => !ready.includes(p));
    for (const p of ready) void resendRules(p.childId, p.machine, p.label ?? "the new phone");
  }, [state.children, resendRules]);

  const setSchedule = useCallback(
    (childId: string, scopeId: string, schedule: Schedule) =>
      inChildQueue(childId, async () => {
        const child = stateRef.current.children.find((c) => c.id === childId);
        const existing = child?.policies.find((p) => p.id === scopeId);
        const policy: Policy = {
          id: scopeId,
          scope: existing?.scope ?? { kind: "device" },
          schedule,
          budget: existing?.budget,
        };
        const delivery = await signClauseIfConnected(childId, policy);
        if (delivery.outcome === "cancelled") return;
        dispatchNow({ type: "PATCH_POLICY", childId, policyId: scopeId, scope: policy.scope, patch: { schedule } });
        addActivity(
          childId,
          "rule-changed",
          "You updated the daily schedule" + undeliveredNote(delivery),
          undefined,
          delivery.outcome === "sent" || delivery.outcome === "queued" ? delivery.wraps : undefined,
        );
      }),
    [signClauseIfConnected, addActivity, inChildQueue, dispatchNow],
  );

  const setBudget = useCallback(
    (childId: string, scopeId: string, budget: Budget) =>
      inChildQueue(childId, async () => {
        const child = stateRef.current.children.find((c) => c.id === childId);
        const existing = child?.policies.find((p) => p.id === scopeId);
        const policy: Policy = {
          id: scopeId,
          scope: existing?.scope ?? { kind: "device" },
          schedule: existing?.schedule,
          budget,
        };
        const delivery = await signClauseIfConnected(childId, policy);
        if (delivery.outcome === "cancelled") return;
        dispatchNow({ type: "PATCH_POLICY", childId, policyId: scopeId, scope: policy.scope, patch: { budget } });
        addActivity(
          childId,
          "rule-changed",
          "You updated the daily time limit" + undeliveredNote(delivery),
          undefined,
          delivery.outcome === "sent" || delivery.outcome === "queued" ? delivery.wraps : undefined,
        );
      }),
    [signClauseIfConnected, addActivity, inChildQueue, dispatchNow],
  );

  // Save schedule and/or budget for one scope as a SINGLE signed change. Only the
  // dimensions actually passed are signed, and they share ONE issuedAt — so
  // saving both at once never re-signs a STALE copy of the other dimension (which
  // a fresh issuedAt would then make supersede the just-saved one on the device:
  // the dual-dimension save-revert bug). Local state keeps both dimensions.
  const savePolicy = useCallback(
    (
      childId: string,
      scopeId: string,
      nextOrCompose: PolicyDims | ((existing: Policy | undefined) => PolicyDims),
    ): Promise<ClauseDelivery> =>
      inChildQueue(childId, async () => {
        const child = stateRef.current.children.find((c) => c.id === childId);
        const existing = child?.policies.find((p) => p.id === scopeId);
        const next = typeof nextOrCompose === "function" ? nextOrCompose(existing) : nextOrCompose;
        const scope = existing?.scope ?? { kind: "device" as const };
        // Sign ONLY the changed dimension(s) — undefined ones emit no clause.
        const toSign: Policy = {
          id: scopeId,
          scope,
          schedule: next.schedule,
          budget: next.budget,
          web: next.web,
          apps: next.apps,
          learning: next.learning,
          tethering: next.tethering,
          connections: next.connections,
          lifeline: next.lifeline,
          buckets: next.buckets,
          listening: next.listening,
          alwaysAvailable: next.alwaysAvailable,
          // ONLY the overrides for dimensions actually being signed. The full map
          // would graft an unchanged control back on and emit a stale clause for
          // it (see pickOverrides). "learning" stays IN this list even though no
          // editor creates a new per-device learning split any more (named times
          // owns the whole dimension and is never split): a REVIEW ROUND ONE fix
          // tried excluding it to avoid a needless re-sign of a legacy override,
          // but `signClause` sends each device `effectivePolicyForDevice(toSign,
          // device.id)` — with "learning" missing from `toSign.deviceOverrides`,
          // a device that legitimately splits learning stopped receiving its OWN
          // rule and silently received the BASE clause instead (a real learning
          // rule replaced by whatever the shared value happened to be, the
          // moment `next.learning` was set — which is nearly every named-times
          // save). A cosmetic fresh-issuedAt re-sign of an untouched override is
          // an acceptable cost; silently overwriting a split device's actual
          // rule is not. See `effectivePolicy.test.ts` for the composition proof.
          deviceOverrides: pickOverrides(
            next.deviceOverrides,
            SPLITTABLE_CONTROLS.filter((c) => next[c] !== undefined),
          ),
          // Guardian-side only (see `Policy.freeGroups`) — carried along for
          // the same reason `deviceOverrides` is: `policyToClauses` never reads
          // it, so it rides the sign call inertly and never reaches the wire.
          freeGroups: next.freeGroups,
          // The `times` clause rides first on the wire (policyToClauses); left
          // undefined it signs nothing, so a save that never touched times
          // stays byte-identical to before.
          times: next.times,
        };
        const delivery = await signClauseIfConnected(childId, toSign);
        if (delivery.outcome === "cancelled") return delivery;
        // Local state gets ONLY what this save set, laid over the policy as it
        // is now, never over the snapshot taken before signing. `[]` is a real
        // value (every time deleted); only undefined means "not touched".
        const patch = Object.fromEntries(
          Object.entries(next).filter(([, v]) => v !== undefined),
        ) as Partial<Policy>;
        // Per-device overrides likewise: only the controls this save signed
        // change; the rest keep their latest value, so an override written
        // since the caller took its copy (an app-open hold) survives.
        if ("deviceOverrides" in patch) {
          const latest = stateRef.current.children
            .find((c) => c.id === childId)
            ?.policies.find((p) => p.id === scopeId)?.deviceOverrides;
          patch.deviceOverrides = mergeOverrides(
            latest,
            next.deviceOverrides,
            SPLITTABLE_CONTROLS.filter((c) => next[c] !== undefined),
          );
        }
        dispatchNow({ type: "PATCH_POLICY", childId, policyId: scopeId, scope, patch });
        // Every device it went to now holds a lifeline that states the
        // emergency call button. A partly sent save marks none.
        if (delivery.outcome === "sent" && lifelineSendable(next.lifeline)) {
          const keys = (resolveChild(childId)?.devices ?? []).map((d) => d.pubkey);
          dispatchNow({ type: "MARK_LIFELINE_STATED", childId, devicePubkeys: keys });
        }
        const onlyApps =
          next.apps && !next.schedule && !next.budget && !next.web && !next.learning;
        const onlyWeb =
          next.web && !next.schedule && !next.budget && !next.apps && !next.learning;
        const onlyLearning =
          next.learning && !next.schedule && !next.budget && !next.web && !next.apps;
        // A save of the times alone (a definition changed or renamed, hours
        // untouched) is about times, not "screen-time limits".
        const onlyTimes =
          next.times &&
          !next.schedule &&
          !next.budget &&
          !next.web &&
          !next.apps &&
          !next.learning &&
          !next.buckets &&
          !next.deviceOverrides;
        addActivity(
          childId,
          "rule-changed",
          (onlyApps
            ? "You updated the app rules"
            : onlyWeb
              ? "You updated the website rules"
              : onlyLearning
                ? "You updated the learning apps"
                : onlyTimes
                  ? "You updated their times"
                  : next.times && next.schedule
                    ? "You updated their times and hours"
                    : "You updated the screen-time limits") + undeliveredNote(delivery),
          undefined,
          delivery.outcome === "sent" || delivery.outcome === "queued" ? delivery.wraps : undefined,
        );
        return delivery;
      }),
    [signClauseIfConnected, addActivity, inChildQueue, dispatchNow, resolveChild],
  );

  // Block / un-block an app or game (revoke its launch on the device). A
  // parental rule change, so it is signed when a signer is connected.
  const setBlocked = useCallback(
    (childId: string, policyId: string, blocked: boolean) =>
      inChildQueue(childId, async () => {
        const child = stateRef.current.children.find((c) => c.id === childId);
        const existing = child?.policies.find((p) => p.id === policyId);
        if (!existing) return;
        const policy: Policy = { ...existing, blocked };
        const delivery = await signClauseIfConnected(childId, policy);
        if (delivery.outcome === "cancelled") return;
        dispatchNow({ type: "PATCH_POLICY", childId, policyId, scope: existing.scope, patch: { blocked } });
        const label =
          existing.scope.kind === "app" ? existing.scope.label : "the device";
        addActivity(
          childId,
          "rule-changed",
          (blocked ? `You blocked ${label}` : `You unblocked ${label}`) +
            undeliveredNote(delivery),
          undefined,
          delivery.outcome === "sent" || delivery.outcome === "queued" ? delivery.wraps : undefined,
        );
        return delivery;
      }),
    [signClauseIfConnected, addActivity, inChildQueue, dispatchNow],
  );

  // App-scope save: block + allowed-hours together. Unlike a device policy
  // (whose dimensions each carry their own clause), an app rule is one row in
  // the child's aggregate `appRules` clause — so we hand the signer the FULL
  // current app policy (spread over `existing`), and it rebuilds the whole set.
  // `schedule` undefined lifts any per-app time limit. Signed when connected;
  // otherwise an offline draft (no throw), mirroring the device path.
  const saveAppRule = useCallback(
    (
      childId: string,
      policyId: string,
      next: { blocked: boolean; schedule?: Schedule },
    ) =>
      inChildQueue(childId, async () => {
        const child = stateRef.current.children.find((c) => c.id === childId);
        const existing = child?.policies.find((p) => p.id === policyId);
        if (!existing || existing.scope.kind !== "app") return;
        const policy: Policy = {
          ...existing,
          blocked: next.blocked,
          schedule: next.schedule,
        };
        const delivery = await signClauseIfConnected(childId, policy);
        if (delivery.outcome === "cancelled") return;
        dispatchNow({
          type: "PATCH_POLICY",
          childId,
          policyId,
          scope: existing.scope,
          patch: { blocked: next.blocked, schedule: next.schedule },
        });
        addActivity(
          childId,
          "rule-changed",
          `You updated the rules for ${existing.scope.label}` + undeliveredNote(delivery),
          undefined,
          delivery.outcome === "sent" || delivery.outcome === "queued" ? delivery.wraps : undefined,
        );
        return delivery;
      }),
    [signClauseIfConnected, addActivity, inChildQueue, dispatchNow],
  );

  const addAppLimit = useCallback(
    (childId: string, app: { appId: string; label: string }): Policy => {
      const policy: Policy = {
        id: uid("pol"),
        scope: { kind: "app", appId: app.appId, label: app.label },
      };
      dispatch({ type: "ADD_POLICY", childId, policy });
      addActivity(childId, "rule-changed", `You added controls for ${app.label}`);
      return policy;
    },
    [addActivity],
  );

  // Removing an app rule tells the device: the remaining set (empty when
  // this was the last) is signed and sent first, and only then is the row
  // dropped. Cancelled changes nothing. Like a release, a removal that did
  // not reach every device keeps the row, marked removal pending with a
  // retry, and throws so the editor says why.
  const removePolicy = useCallback(
    (childId: string, policyId: string): Promise<ClauseDelivery | void> =>
      inChildQueue(childId, async () => {
        const child = stateRef.current.children.find((c) => c.id === childId);
        const policy = child?.policies.find((p) => p.id === policyId);
        if (!policy) return;
        // Only an app rule is a row of its own; a device's rules are changed
        // by saving them, which sends.
        if (policy.scope.kind !== "app") throw new Error("Only app rules can be removed here.");
        const label = policy.scope.label;
        const notSent = (error: string) => {
          dispatchNow({ type: "SET_POLICY_REMOVAL_PENDING", childId, policyId, pending: { error, at: Date.now() } });
          addActivity(childId, "rule-changed", `Removing controls for ${label} has not reached their device: ${error}`);
          return new Error(`Their device still has these rules. ${error}`);
        };
        let delivery: ClauseDelivery;
        try {
          delivery = await deliverIfConnected(childId, (s) => s.signAppRulesWithout(childId, policyId, label));
        } catch (e) {
          throw notSent(e instanceof Error && e.message ? e.message : "Couldn't send it.");
        }
        if (delivery.outcome === "cancelled") return delivery;
        // No signer while devices are paired: nothing told them.
        if (
          delivery.outcome === "undelivered" &&
          delivery.why === "no-signer" &&
          (resolveChild(childId)?.devices.length ?? 0) > 0
        ) {
          throw notSent("Turn on parent approval, then try again.");
        }
        // Held for the home network is on its way; a device it did not get
        // to keeps enforcing the rule.
        if (delivery.outcome === "queued" && (delivery.failed?.length ?? 0) > 0) {
          throw notSent(delivery.failed!.join(" "));
        }
        dispatchNow({ type: "REMOVE_POLICY", childId, policyId });
        addActivity(
          childId,
          "rule-changed",
          `You removed controls for ${label}` + undeliveredNote(delivery),
          undefined,
          delivery.outcome === "sent" || delivery.outcome === "queued" ? delivery.wraps : undefined,
        );
        return delivery;
      }),
    [addActivity, deliverIfConnected, inChildQueue, dispatchNow, resolveChild],
  );

  // --- Signed parent decisions -----------------------------------------

  // The app an ask is about, named from this app's own records (latest state).
  const askedAppFor = useCallback(
    (req: ChildRequest) =>
      askedApp(req, stateRef.current.children.find((c) => c.id === req.childId), deviceStatusRef.current),
    [],
  );

  // Assemble the signer's context for a decision on `req`: which child (for
  // the delivery relays), the granted minutes, the schedule tz the grant's
  // end-of-day expiry is computed in, and — for a REAL relay-ingested ask —
  // the wire correlation the GRANT must echo. A simulated request carries no
  // wire block, so its approval never publishes (the demo path stays local).
  const decisionContext = useCallback(
    (req: ChildRequest, minutesGranted?: number): DecisionContext => {
      const child = stateRef.current.children.find((c) => c.id === req.childId);
      const devicePolicy = child?.policies.find((p) => p.scope.kind === "device");
      // The minutes/tz/wire-correlation slice — a pure, separately-tested
      // function (N1 fix, review round 2, 2026-08-03; see its file doc for
      // why this HAD to be pulled out rather than left as an inline ternary).
      const timing = decisionTiming({
        req,
        minutesGranted,
        scheduleTz: devicePolicy?.schedule?.tz,
        budgetTz: devicePolicy?.budget?.tz,
        // Named times: a buckets-only ward carries neither of the above — its
        // buckets clause's own (required) tz is the only one it has (C-1).
        bucketsTz: devicePolicy?.buckets?.tz,
      });
      // install.apk: correlate every real device ask so BOTH answers can travel.
      // The cert is pinned from the CURATED catalog (never the phone's request);
      // an uncurated ask carries no cert, so only a DENY can be published for it
      // (an allow needs the pin, and approveRequest blocks uncurated approvals).
      let install: InstallDecision | undefined;
      if (req.kind === "install.app" && req.reqId && req.nonce && req.machine && req.appId) {
        const app = catalogLookup(req.appId);
        install = {
          reqId: req.reqId,
          nonce: req.nonce,
          machine: req.machine,
          packageName: app?.packageName ?? req.appId,
          signerCertSha256: app?.signerCertSha256,
          source: app?.source ?? "staged",
        };
        // Self-update bootstrap (#44): an ask to install Kintrinsic ITSELF is
        // an UPDATE — without a versionCode pin the device's idempotence
        // guard sees "already installed" and correctly no-ops. Pin the
        // published artifact's versionCode so the device actually commits;
        // with NO manifest loaded, strip the cert so the approval is blocked
        // (uncurated-style) instead of publishing a silently useless grant.
        if (install.packageName === "org.forgesworn.charter") {
          if (updateManifest) {
            install.versionCode = updateManifest.versionCode;
          } else {
            install.signerCertSha256 = undefined;
          }
        }
      }
      return {
        childId: req.childId,
        minutesGranted: timing.minutesGranted,
        tz: timing.tz,
        // The device's OWN exp validity cap consults ONLY these two (never
        // buckets) — passed through separately from `tz` so `realSigner.ts`
        // can clamp correctly even when `tz` resolved from the buckets
        // fallback (review round 2, hardware round 2026-08-03).
        scheduleTz: devicePolicy?.schedule?.tz,
        budgetTz: devicePolicy?.budget?.tz,
        wire: timing.wire,
        install,
        appOpen: timing.appOpen,
      };
    },
    [updateManifest],
  );

  /**
   * Sign and send a decision. "queued" is NOT a failure: the relays were out of
   * reach, but the carrier is holding the signed answer for the ward's device
   * and will deliver it when it joins the home network. The decision exists, so
   * the caller records the ask as answered — leaving it pending would invite a
   * second, conflicting signature.
   */
  const signDecisionIfConnected = useCallback(
    async (
      requestId: string,
      decision: "approved" | "denied",
      ctx: DecisionContext,
    ): Promise<DecisionSent> => {
      // Offline drafts are for local-only (simulated) asks; a wire-correlated
      // ask throws here instead of faking success with no GRANT published.
      if (
        decisionPath(signer.current!.status().connected, ctx.wire ?? ctx.install ?? ctx.appOpen) ===
        "record-locally"
      ) {
        return { status: "sent" };
      }
      try {
        await signer.current!.signDecision(requestId, decision, ctx);
        return { status: "sent" };
      } catch (err) {
        if (err instanceof SignerCancelled) return { status: "cancelled" };
        if (err instanceof QueuedForHomeNetworkError) return { status: "queued", devices: err.devices };
        throw err;
      }
    },
    [],
  );

  const approveRequest = useCallback(
    async (id: string, minutesGranted?: number) => {
      const req = stateRef.current.requests.find((r) => r.id === id);
      if (!req) return;
      // Already answered (including an answer the carrier is still holding for
      // the home network): never sign a second, possibly conflicting decision.
      if (req.status === "approved" || req.status === "denied") return;
      // G-3 (review 2026-09-27, F3): the buttons disable once an ask is past
      // the ward's own 24h TTL, but that was the ONLY guard — a caller that
      // reaches this function any other way (or a UI bug) could still sign
      // and send an approval the device has already stopped listening for.
      // Gated on `reqId` (a real, wire-correlated ask): a local/simulated ask
      // never sat in the ward's broker and has nothing to expire against.
      if (req.requester === "device" && req.reqId && isAskExpired(req.createdAt, Date.now())) {
        throw new Error(
          "This ask expired on the device — it's more than a day old and the device won't act on it now.",
        );
      }
      // A real install ask can only be approved for a CURATED app — that's the
      // only place a trusted signing-cert digest to pin comes from. Refuse
      // rather than fake success (the device would get no grant anyway).
      if (req.kind === "install.app" && req.reqId && req.appId && !catalogLookup(req.appId)) {
        throw new Error(
          `${req.appId} isn't in your trusted app list yet, so it can't be verified. Add it to the catalog first.`,
        );
      }
      const sent = await signDecisionIfConnected(
        id,
        "approved",
        decisionContext(req, minutesGranted),
      );
      if (sent.status === "cancelled") return;
      const waiting = sent.status === "queued" ? waitingAnswerNote(sent.devices) : "";
      dispatch({ type: "SET_REQUEST_STATUS", id, status: "approved" });
      // install.app / run.program are PER-ARTIFACT and SINGLE-USE: approving
      // grants this one app, just this once — it never creates or mutates a
      // Policy (no standing "can install anything").
      if (req.kind === "install.app" || req.kind === "run.program") {
        const app = askedAppFor(req);
        const verb = req.kind === "install.app" ? "install" : "run";
        addActivity(
          req.childId,
          "enacted",
          `You approved ${app ? askedAppText(app) : "that app"} to ${verb} — just this once${app ? wardLabelNote(app) : ""}${waiting}`,
        );
        return;
      }
      const mins = minutesGranted ?? req.minutesRequested;
      const detail = mins ? ` (+${mins} min)` : "";
      // Named times (M-2): a bucket-hit extend credits ONE group — record it
      // structurally so the Today card can add it back onto that group's cap
      // rather than reading the spend inside it as a breach.
      addActivity(
        req.childId,
        "enacted",
        `You approved: ${req.title}${detail}${waiting}`,
        req.limitHit === "bucket" && req.bucketId && mins
          ? { bucketId: req.bucketId, minutesGranted: mins }
          : undefined,
      );
    },
    [signDecisionIfConnected, decisionContext, addActivity, askedAppFor],
  );

  const answerRequestWithOtherTime = useCallback(
    async (id: string, minutes: number, timeId: string | undefined) => {
      const req = stateRef.current.requests.find((r) => r.id === id);
      if (!req) return;
      if (req.status === "approved" || req.status === "denied") return; // see approveRequest
      if (req.kind !== "time.extend") return;
      if (req.requester === "device" && req.reqId && isAskExpired(req.createdAt, Date.now())) {
        throw new Error(
          "This ask expired on the device — it's more than a day old and the device won't act on it now.",
        );
      }
      const s = signer.current;
      const ctx = decisionContext(req, 0);
      // Only a real, wire-correlated ask has anything to answer: a simulated
      // one never sat in a device's broker. Say so rather than record a
      // "yes" that sent nothing.
      if (!ctx.wire || !s?.answerAskWithOtherTime || !s.status().connected) {
        throw new Error("Turn on parent approval first, then try again.");
      }
      // The label is whatever the guardian's own times call the id; never the
      // caller's string, never the raw id.
      const answeredLabel = !timeId
        ? "Free time"
        : (timeLabelFor(
            stateRef.current.children
              .find((c) => c.id === req.childId)
              ?.policies.find((p) => p.scope.kind === "device")?.times,
            timeId,
          ) ?? "another kind of time");
      try {
        await s.answerAskWithOtherTime(id, ctx, minutes, timeId, answeredLabel);
      } catch (err) {
        if (err instanceof SignerCancelled) return;
        if (err instanceof QueuedForHomeNetworkError) {
          dispatch({ type: "SET_REQUEST_STATUS", id, status: "approved" });
          addActivity(
            req.childId,
            "enacted",
            `You answered with ${minutes} min of ${answeredLabel} instead${waitingAnswerNote(err.devices)}`,
          );
          return;
        }
        throw err;
      }
      dispatch({ type: "SET_REQUEST_STATUS", id, status: "approved" });
      addActivity(
        req.childId,
        "enacted",
        `You answered ${req.title} with ${minutes} min of ${answeredLabel} instead`,
      );
    },
    [decisionContext, addActivity],
  );

  const denyRequest = useCallback(
    async (id: string) => {
      const req = stateRef.current.requests.find((r) => r.id === id);
      if (!req) return;
      if (req.status === "approved" || req.status === "denied") return; // see approveRequest
      // The hold already opened the app: "not now" would be untrue, and would
      // not close it. Only the answer is left to send.
      if (req.appOpenGranted) {
        throw new Error("They can already open it, so this can't be a no now. Send your answer again instead.");
      }
      // A deny still travels as a signed GRANT (decision "deny", 0 minutes) —
      // the device tells the child "not now" instead of leaving them hanging.
      // For app.open this is the WHOLE answer (no clause change at all — the
      // app is already blocked, and stays that way).
      const sent = await signDecisionIfConnected(id, "denied", decisionContext(req, 0));
      if (sent.status === "cancelled") return;
      const waiting = sent.status === "queued" ? waitingAnswerNote(sent.devices) : "";
      dispatch({ type: "SET_REQUEST_STATUS", id, status: "denied" });
      // An app ask is named from the guardian's own records, never from the
      // stored title or the ward's label (see domain/askedApp).
      const app = req.kind === "time.extend" ? undefined : askedAppFor(req);
      const verb = req.kind === "install.app" ? "Install" : req.kind === "run.program" ? "Run" : "Open";
      addActivity(
        req.childId,
        "denied",
        app
          ? `You said not now: ${verb} ${askedAppText(app)}?${wardLabelNote(app)}${waiting}`
          : `You said not now: ${req.title}${waiting}`,
      );
    },
    [signDecisionIfConnected, decisionContext, addActivity, askedAppFor],
  );

  /**
   * Let a repeat ask go without answering it — see the context type's doc.
   * A plain, synchronous local dispatch: no `signDecisionIfConnected`, no
   * `decisionContext`, no `addActivity` — nothing here can reach the signer
   * or the wire, by construction, unlike `approveRequest`/`denyRequest`
   * above (both of which always go through the signer gate, even when it
   * turns out to resolve locally).
   *
   * Reuses `status` rather than removing the row from `requests`: the
   * request (and its `reqId`, for a real device-originated ask) stays put,
   * so it keeps blocking `ingestDeviceRequest`'s reqId dedupe the same way
   * an "approved"/"denied" request already does — the next relay poll
   * within the 24h window will NOT re-add it. Removing the array entry
   * instead would have un-dismissed it the moment the relay served the same
   * ask again.
   */
  const dismissRequest = useCallback((id: string) => {
    dispatch({ type: "SET_REQUEST_STATUS", id, status: "dismissed" });
  }, []);

  /**
   * Answer an `app.open` ask with one of the one-tap windows: overlay an
   * `AppHold { pkg, allowed, untilUnix }` via the EXISTING hold machinery
   * (`domain/appHolds.ts`) — the same shape a manual hold from Limits sends.
   * The hold OVERLAYS: the standing `blocked`/`askFirst` lists are untouched,
   * so the askFirst-⊆-blocked invariant holds trivially.
   *
   * Composed against the CORRECT baseline (C2, review round 1, 2026-08-03):
   * the asking device's own `apps` OVERRIDE when it splits that control (a
   * split device never reads base — the hold must land where it actually
   * looks), otherwise base. Either way `deviceOverrides` travels through in
   * FULL — omitting it entirely (the original bug) made `pickOverrides`
   * flatten every OTHER device's split the moment this signed `apps` at all
   * (see `savePolicy`'s own doc on this exact failure mode), silently
   * lifting e.g. a laptop's own Steam block.
   *
   * Refuses (never silently invents an empty blocklist — a review-round-1
   * fix) when this session never loaded the child's `apps` policy at all:
   * a fabricated empty blocklist would publish "nothing is blocked" over a
   * ward who may have real rules this guardian just hasn't seen yet.
   *
   * The CLAUSE — the AppHold, the thing that actually opens the app — is
   * signed FIRST, and the plain Decision echo (the courtesy "closes the
   * loop" signal) only AFTER it demonstrably reached the wire (N2, review
   * round 2, 2026-08-03). The reverse order — echo first, clause second —
   * let a declined clause-sign confirm (autoSign off is the DEFAULT; the
   * guardian taps "cancel" on the second of two prompts) slip through
   * `savePolicy`'s own silent `{outcome:"cancelled"}` return: the request
   * still got marked approved and the activity log still said "You let them
   * open Minecraft" while no hold ever landed and the app stayed blocked —
   * the ward's card would have read "You can open it!" over a lie. Nothing
   * is marked approved and no Decision travels unless the clause truly sent.
   */
  const approveAppOpen = useCallback(
    async (id: string, untilUnix: number, window: AppOpenWindow) => {
      const req = stateRef.current.requests.find((r) => r.id === id);
      if (!req || req.kind !== "app.open" || !req.appId) return;
      if (req.status === "approved" || req.status === "denied") return; // see approveRequest
      // G-3 (review 2026-09-27, F3) — see the matching guard in
      // `approveRequest` above; this is the second (and only other) path
      // that signs an approval for an ask.
      if (req.requester === "device" && req.reqId && isAskExpired(req.createdAt, Date.now())) {
        throw new Error(
          "This ask expired on the device — it's more than a day old and the device won't act on it now.",
        );
      }
      const child = stateRef.current.children.find((c) => c.id === req.childId);
      const devicePolicy = child?.policies.find((p) => p.scope.kind === "device");
      const currentApps = devicePolicy?.apps;
      if (!currentApps) {
        throw new Error(
          `Can't find ${child?.name ?? "their"} app rules yet — open their Limits once, then try again.`,
        );
      }
      // An earlier attempt already landed the hold: retry only the answer,
      // for the window that hold carries, never a second hold.
      const landed = req.appOpenGranted;
      const holdUntil = landed?.untilUnix ?? untilUnix;
      const holdWindow = landed?.window ?? window;
      const nowUnix = Math.floor(Date.now() / 1000);
      const minutesGranted = Math.max(0, Math.round((holdUntil - nowUnix) / 60));

      // Composed when the save's turn comes, from the policy as it is then,
      // so a rule save still in flight is not undone by this hold.
      const appId = req.appId;
      const compose = (latest: Policy | undefined) =>
        composeDeviceHold(
          { apps: latest?.apps ?? currentApps, deviceOverrides: latest ? latest.deviceOverrides : devicePolicy.deviceOverrides },
          req.deviceId,
          appId,
          "allowed",
          holdUntil,
          nowUnix,
        );
      // The ordering itself is the load-bearing part (N2) — run it through
      // the separately-tested orchestrator rather than reimplementing the
      // sequencing inline here.
      let hold: AppOpenGranted | undefined = landed;
      let decisionWaiting: string[] = [];
      const result = await runApproveAppOpenFlow({
        holdLanded: !!landed,
        saveHold: () => savePolicy(req.childId, devicePolicy.id, compose),
        recordHold: (delivery) => {
          hold = {
            untilUnix: holdUntil,
            window: holdWindow,
            wraps: delivery.wraps,
            waiting: delivery.outcome === "queued" ? delivery.devices : undefined,
            failed: delivery.outcome === "queued" ? delivery.failed : undefined,
          };
          dispatch({ type: "SET_REQUEST_APP_OPEN_GRANTED", id, granted: hold });
        },
        sendDecision: async () => {
          const sent = await signDecisionIfConnected(id, "approved", decisionContext(req, minutesGranted));
          if (sent.status === "queued") decisionWaiting = sent.devices;
          return sent.status !== "cancelled";
        },
      });
      if (result.outcome === "refused") throw new Error(result.message);
      // The hold landed (the app can open) and is recorded; only the answer
      // is outstanding. The card offers to send just that again.
      if (result.outcome === "answer-failed") {
        throw new Error(
          `They can open it now, but your answer to their ask didn't send (${result.message}). Send the answer again.`,
        );
      }
      if (result.outcome === "decision-cancelled") return;
      const landedHold: AppOpenGranted | undefined = hold;

      // Tie the apps clause to this ask: "applied" is only claimed once the
      // grant AND this device's clause both are (see ./localDelivery).
      const holdWraps = landedHold?.wraps ?? [];
      if (req.reqId && holdWraps.length > 0) {
        dispatch({ type: "LINK_LOCAL_WRAPS", wraps: holdWraps, reqId: req.reqId });
      }
      // Held clause and/or held grant: the approval stands, and the log says
      // who it is still waiting for.
      const waitingDevices = [...new Set([...(landedHold?.waiting ?? []), ...decisionWaiting])];
      // A hold that did not get to some device says so, as a plain warning.
      const holdFailed = landedHold?.failed ?? [];
      const waiting =
        (waitingDevices.length > 0 ? waitingAnswerNote(waitingDevices) : "") +
        (holdFailed.length > 0 ? ` — ${holdFailed.join(" ")}` : "");
      dispatch({ type: "SET_REQUEST_STATUS", id, status: "approved" });
      // Named from the guardian's own records, with the pkg the hold is for;
      // the ward's label only ever quoted (see domain/askedApp).
      const app = askedAppFor(req);
      addActivity(
        req.childId,
        "enacted",
        `You let them open ${app ? askedAppText(app) : "that app"} ${APP_OPEN_WINDOW_PHRASE[holdWindow]}${app ? wardLabelNote(app) : ""}${waiting}`,
      );
    },
    [savePolicy, signDecisionIfConnected, decisionContext, addActivity, askedAppFor],
  );

  // M-1 (hardware round, 2026-08-03): the guardian's stepped-down grant
  // amount used to live only in Approvals' own `useState`, which resets on
  // remount — exactly what happens when a send fails (C-1's error path:
  // fail → go fix something → come back). Persisting it on the request
  // record itself means the choice survives that round trip.
  const setRequestChosenMinutes = useCallback((id: string, minutes: number) => {
    dispatch({ type: "SET_REQUEST_CHOSEN_MINUTES", id, minutes });
  }, []);

  // --- Signer actions ---------------------------------------------------

  const connectSigner = useCallback(
    async (kind: SignerKind) => {
      await signer.current!.connect(kind);
      syncSigner();
    },
    [syncSigner],
  );

  // Turn on the local-key signer: this phone holds the guardian key and signs
  // clauses directly (no external bunker). Idempotent — safe to call again.
  const enableLocalSigner = useCallback(async () => {
    const next: SignerState = { ...stateRef.current.signer, kind: "local", bunkerUri: undefined };
    try {
      signer.current = buildSigner(next);
      await signer.current.connect("local");
    } catch (e) {
      signer.current = buildSigner({ ...stateRef.current.signer, kind: "none", bunkerUri: undefined });
      throw e;
    }
    dispatch({ type: "SET_SIGNER", signer: signer.current.status() });
  }, [buildSigner]);

  // Recovery: install a restored guardian key (from an encrypted backup) and
  // switch to the local signer over it. The restored pubkey matches every
  // device this guardian already paired, so those pairings revive untouched —
  // no re-pairing. Returns the restored guardian pubkey (hex).
  //
  // Order matters: the household is staged and read back first, then the key
  // is switched, then the signer opened over it. A failure at any step puts
  // back the old key and household and unfreezes persistence.
  const restoreGuardianKey = useCallback(
    async (secret: Uint8Array, stateJson?: string): Promise<string> => {
      const undoHousehold = stateJson !== undefined ? stageRestoredHousehold(stateJson) : () => {};
      let key: ReturnType<typeof stageGuardianKey>;
      try {
        key = stageGuardianKey(secret);
      } catch (e) {
        undoHousehold();
        throw e;
      }
      const previous = signer.current;
      try {
        const next: SignerState = {
          ...stateRef.current.signer,
          kind: "local",
          bunkerUri: undefined,
        };
        signer.current = buildSigner(next);
        await signer.current.connect("local");
      } catch (e) {
        signer.current = previous;
        key.rollback();
        undoHousehold();
        throw e;
      }
      key.commit();
      dispatch({ type: "SET_SIGNER", signer: signer.current.status() });
      return guardianPubkeyHex();
    },
    [buildSigner],
  );

  // Pair the REAL Signet bunker from a `bunker://…` URI: rebuild the signer as
  // the Signet-backed one, open the NIP-46 session, and persist the URI (so the
  // pairing survives reload). On failure the mock is restored and it rethrows.
  const pairSignet = useCallback(
    async (bunkerUri: string) => {
      const next: SignerState = { ...stateRef.current.signer, kind: "signet", bunkerUri };
      try {
        signer.current = buildSigner(next);
        await signer.current.connect("signet");
      } catch (e) {
        signer.current = buildSigner({ ...stateRef.current.signer, kind: "none", bunkerUri: undefined });
        throw e;
      }
      // status() doesn't carry the store-only bunkerUri — merge it back in.
      dispatch({ type: "SET_SIGNER", signer: { ...signer.current.status(), bunkerUri } });
    },
    [buildSigner],
  );

  const disconnectSigner = useCallback(async () => {
    await signer.current!.disconnect();
    // Drop the pairing (clears bunkerUri); nothing signs until set up again.
    const cleared: SignerState = { connected: false, kind: "none", autoSign: stateRef.current.signer.autoSign };
    signer.current = buildSigner(cleared);
    dispatch({ type: "SET_SIGNER", signer: cleared });
  }, [buildSigner]);

  const setAutoSign = useCallback(
    async (on: boolean) => {
      await signer.current!.setAutoSign(on);
      syncSigner();
    },
    [syncSigner],
  );

  // Re-read on every SET_SIGNER (connect, pair, disconnect all dispatch one),
  // so it follows the live signer held in the ref.
  const guardianPubkey = state.signer.connected ? (signer.current?.guardianPubkey?.() ?? null) : null;

  const value = useMemo<CharterContextValue>(
    () => ({
      state,
      guardianPubkey,
      localRoute: localRouteView,
      addChild,
      editChild,
      moveChild,
      removeChild,
      addDevice,
      beginPairing,
      confirmPairing,
      claimDevice,
      unclaimed,
      reconnectDevice,
      resendRules,
      deviceStatus,
      usageHistory,
      updateManifest,
      debManifest,
      refreshNow,
      refreshing,
      refreshNotice,
      giveTime,
      answerRequestWithOtherTime,
      standDown,
      openMaintenanceWindow,
      sendCharterUpdate,
      sendLinuxUpdate,
      setDeviceDebugging,
      resetDeviceScreenLock,
      phonePairing,
      beginPhonePairing,
      cancelPhonePairing,
      enrollDevice,
      unpairDevice,
      sendPairOffer,
      createRelayCode,
      recordDeviceRelays,
      removeDevice,
      retryRelease,
      removeAnyway,
      simulateDeviceRequest,
      setSchedule,
      setBudget,
      savePolicy,
      setBlocked,
      saveAppRule,
      addAppLimit,
      removePolicy,
      approveRequest,
      denyRequest,
      approveAppOpen,
      dismissRequest,
      setRequestChosenMinutes,
      connectSigner,
      enableLocalSigner,
      restoreGuardianKey,
      pairSignet,
      disconnectSigner,
      setAutoSign,
      pendingSignature,
      resolveSignature,
    }),
    [
      state,
      guardianPubkey,
      localRouteView,
      addChild,
      editChild,
      moveChild,
      removeChild,
      addDevice,
      beginPairing,
      confirmPairing,
      claimDevice,
      unclaimed,
      reconnectDevice,
      resendRules,
      deviceStatus,
      usageHistory,
      updateManifest,
      debManifest,
      refreshNow,
      refreshing,
      refreshNotice,
      giveTime,
      answerRequestWithOtherTime,
      standDown,
      openMaintenanceWindow,
      sendCharterUpdate,
      sendLinuxUpdate,
      setDeviceDebugging,
      resetDeviceScreenLock,
      phonePairing,
      beginPhonePairing,
      cancelPhonePairing,
      enrollDevice,
      unpairDevice,
      sendPairOffer,
      createRelayCode,
      recordDeviceRelays,
      removeDevice,
      retryRelease,
      removeAnyway,
      simulateDeviceRequest,
      setSchedule,
      setBudget,
      savePolicy,
      setBlocked,
      saveAppRule,
      addAppLimit,
      removePolicy,
      approveRequest,
      denyRequest,
      approveAppOpen,
      dismissRequest,
      setRequestChosenMinutes,
      connectSigner,
      enableLocalSigner,
      restoreGuardianKey,
      pairSignet,
      disconnectSigner,
      setAutoSign,
      pendingSignature,
      resolveSignature,
    ],
  );

  // DEV-ONLY test seam: there is no relay in a local dev/Playwright-smoke
  // session to actually deliver a STATUS heartbeat, so honest-attribution's
  // guardian-only fields (unrecognisedTodaySecs, AppRef.userInstalled) have
  // no other way to appear in the running app for a screenshot. Stripped
  // from a production build (`import.meta.env.DEV` is `false` there, and
  // dead-code-eliminated) — never reachable outside a local dev server.
  useEffect(() => {
    if (!import.meta.env.DEV) return;
    (window as unknown as { __charterDevStatus?: typeof ingestDeviceStatus }).__charterDevStatus =
      ingestDeviceStatus;
  }, [ingestDeviceStatus]);

  return (
    <CharterContext.Provider value={value}>{children}</CharterContext.Provider>
  );
}

export function useCharter(): CharterContextValue {
  const ctx = useContext(CharterContext);
  if (!ctx) {
    throw new Error("useCharter must be used within a CharterProvider");
  }
  return ctx;
}

/** Convenience: pending requests count for the tab badge. */
export function pendingCount(state: CharterState): number {
  return state.requests.filter((r) => r.status === "pending").length;
}

/** Convenience re-export so screens import the selector from one place. */
export function childStatus(child: Child, now = Date.now()): StatusForResult {
  return statusFor(child, now);
}
