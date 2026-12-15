// The real (Signet-backed) Signer — orchestrates the parent's rule change into
// signed, gift-wrapped CLAUSEs published to the child's device(s). It implements
// the same `Signer` seam the screens already use, so no UI changes are needed.
//
// Transport is INJECTED (connectGuardian / publish): in production those are the
// NIP-46 bunker + a relay pool (see ./signetSigner.ts); in tests they're local
// keys + a capture. So this orchestration — the load-bearing part — is fully
// unit-tested without a live bunker or relay.

import { shortNpub } from "../domain/npub";
import type { NostrEvent } from "nostr-tools";
import type { Policy, SignerKind, SignerState } from "../domain/types";
import { appRulesToGrant, debUpdateToGrant, debuggingToGrant, giftToGrant, policyToClauses, updateToGrant } from "../wire/clause";
import { effectivePolicyForDevice } from "../domain/effectivePolicy";
import type { ClausePayload, GrantStandDown, UpdateManifest } from "../wire/types";
import {
  giftWrapClause,
  giftWrapGrant,
  giftWrapPairOffer,
  giftWrapRelease,
  giftWrapScreenLockReset,
  giftWrapUsageSync,
  sealScreenLockPin,
  type ScreenLockResetPayload,
  type GuardianOps,
} from "../wire/giftwrap";
import type { UsageSyncPayload } from "../wire/usageSync";
import {
  buildAppOpenGrant,
  buildInstallApkGrant,
  buildTimeExtendGrant,
  clampGrantMinutes,
  endOfDayUnix,
  DEFAULT_STANDDOWN_GRACE_SECS,
} from "../wire/grant";
import type {
  DecisionContext,
  GiftOptions,
  ReleaseResult,
  ReleaseTarget,
  ScreenLockResetOutcome,
  ScreenLockResetTarget,
  SignOutcome,
  SignOutcomeAt,
  Signer,
} from "./Signer";
import { FREE_TIME_ID, isValidTimeId } from "../wire/times";
import { SignerCancelled, type ConfirmGate } from "./mockSigner";
import { relayConfigTemplate } from "../wire/relayConfig";
import { SignTimeoutError } from "./signTimeout";
import { localRouteAvailable } from "../carrier/localLink";
import {
  QueuedForHomeNetworkError,
  failedDeviceText,
  isProblemAck,
  singleRecipient,
  type FailedDevice,
  type PublishMeta,
  type ProblemAck,
  type PublishOutcome,
} from "./routePublish";

/** One deliverable device: its domain id, and the key its wraps are sealed to. */
export interface TargetDevice {
  /** `Device.id` — what per-device rule overrides are keyed by. */
  id: string;
  /** The device's own pubkey hex (the gift-wrap recipient). */
  pubkey: string;
  /** Which warden it runs. Decides where a platform's own clause goes: the
   *  `update` slot is one per ward on each device, so an Android update must
   *  never land in a laptop's slot, nor a Linux one in a phone's. */
  platform?: "linux" | "android";
  /** Whether this device has REPORTED a Kintrinsic that can run named times
   *  (`canUseTimes`). Absent = not worked out by the caller (demo and tests);
   *  `false` makes the signer refuse a typed gift or answer to it, because an
   *  older ward would land the minutes as Free time. */
  timesCapable?: boolean;
}

/** Where one child's clauses must be delivered. */
export interface ChildTarget {
  /** The child's dependant pubkey hex (== contract `subject`); null = single-child default. */
  subject: string | null;
  /** The child's display name. Errors and confirm sheets render it — a
   *  guardian reads "pair Sam's phone first", never `pair child_lx3k9_4's`. */
  name?: string;
  /**
   * Every paired, deliverable device. Carries the id as well as the key because
   * a child's charter can be split per device (Half A) — resolving an override
   * needs to know WHICH device a wrap is being sealed for, not just its key.
   */
  devices: TargetDevice[];
  /** Relays to publish the gift-wraps to. */
  relays: string[];
}

export interface RealSignerDeps {
  /** Establish a guardian session (prod: NIP-46 bunker connect). */
  connectGuardian: (kind: SignerKind) => Promise<GuardianOps>;
  /** Publish a finalized event to the given relays. Resolves with what the
   *  home network saw (`withLocalRoute`); a plain relay publisher resolves
   *  with nothing, which counts as the relays having taken it. */
  publish: (relays: string[], event: NostrEvent, meta?: PublishMeta) => Promise<PublishOutcome | void>;
  /** A guardian-facing name for a ward device, from its machine key — so an
   *  error can say which device a send did not get to. */
  deviceName?: (machine: string) => string | undefined;
  /** Resolve a child id to its subject + device pubkeys + relays. */
  resolveChild: (childId: string) => ChildTarget | undefined;
  /**
   * The child's current policy list. App-scope policies aggregate into ONE
   * `appRules` clause (replace-the-set, like `learning`), so signing one app
   * rule needs the child's WHOLE app-scope set — not just the policy being
   * saved. The just-saved policy is merged over its stale copy here. Absent =
   * only the saved policy is carried (device-scope saves never consult this).
   */
  childPolicies?: (childId: string) => Policy[];
  /** Current unix seconds — the clause `issuedAt`. */
  now: () => number;
  initial?: SignerState;
  /**
   * When set, an in-app confirm step gates each authorization while auto-sign is
   * off — the local "this phone" signer. Absent = no in-app gate (e.g. Signet,
   * whose bunker approves out-of-band).
   */
  confirmGate?: ConfirmGate;
}

const CLAUSE_META: PublishMeta = { kind: "clause" };

/**
 * What happened to each wrap of a multi-device send: which recipients took it,
 * which the carrier is holding for the home network, and which it never got
 * to. Lets `settle` tell the guardian the real split instead of one
 * all-or-nothing sentence (docs/local-network-design.md, "Routing and
 * fallback" step 5).
 */
class SendBatch {
  readonly held: QueuedForHomeNetworkError[] = [];
  readonly reached = new Set<string>();
  readonly waiting = new Set<string>();
  readonly failed: (FailedDevice & { cause?: unknown })[] = [];
  /** Wrap ids the carrier took, so their delivery records can be shown. */
  readonly wraps: string[] = [];
}

function labelFor(kind: SignerKind): string | undefined {
  if (kind === "signet") return "Signet";
  if (kind === "heartwood") return "Heartwood";
  if (kind === "local") return "This phone";
  return undefined;
}

/**
 * The named-time id a gift/answer should carry: absent for Free time (the
 * untyped, byte-identical default — `"free"` is how a caller may spell it), the
 * id itself for a named one. Anything else is refused here: a malformed or
 * reserved id on the wire would be an unknown id to the ward, which enacts NO
 * extra time, so the guardian would be told minutes were sent that do nothing.
 */
function giftTime(time: string | undefined): string | undefined {
  if (time === undefined || time === FREE_TIME_ID) return undefined;
  if (!isValidTimeId(time)) throw new Error(`"${time}" isn't a kind of time this child has.`);
  return time;
}

/** The plain words for a ward's immediate refusal of a screen-lock reset over
 *  the home network (the ACK table in spec/contract.md, "Screen-lock reset"). */
export function screenLockAckText(device: string, ack: ProblemAck): string {
  switch (ack) {
    case "refused":
      return `${device} refused the reset.`;
    case "failed":
      return `${device} couldn't carry out the reset. Try again.`;
    case "expired":
      return `${device} turned it down: its clock and yours disagree.`;
    case "superseded":
      return `${device} already had a newer reset, so it didn't use this one.`;
  }
}

export class RealSigner implements Signer {
  async signRelayConfig(machine: string, relays: string[], label: string, battery?: import("../domain/battery").BatterySettings): Promise<string> {
    const guardian = this.guardian;
    if (!guardian) throw new Error("signer not connected");
    const template = relayConfigTemplate(machine, relays, this.deps.now(), battery);
    await this.authorize("clause", `${battery ? "Change battery behaviour and confirm relays" : "Change relays"} for ${label}`);
    template.created_at = this.deps.now();
    return JSON.stringify(await guardian.signEvent(template));
  }
  private state: SignerState;
  private guardian: GuardianOps | null = null;
  /** The last clause `issuedAt` this signer handed out — see `nextIssuedAt`. */
  private lastIssuedAt = RealSigner.loadLastIssuedAt();

  private static readonly ISSUED_AT_KEY = "charter.signer.lastIssuedAt";

  private static loadLastIssuedAt(): number {
    try {
      const n = Number(localStorage.getItem(RealSigner.ISSUED_AT_KEY));
      return Number.isFinite(n) && n > 0 ? n : 0;
    } catch {
      return 0;
    }
  }

  /**
   * The `issuedAt` for the next clause: now, but STRICTLY above every one
   * signed before. The device's per-(subject, kind) rollback floor DROPS a
   * clause whose `issuedAt` does not exceed the standing one's, and `now()` is
   * whole seconds — so two clauses of a kind inside one second silently lost
   * the second: a lift that left the ward locked till midnight, a second
   * "give 5 minutes" the log said had landed, the `apps` clause that actually
   * opens an approved app. Stand-down used to carry its own per-session bump;
   * one clock for every clause covers them all, and it is persisted so a
   * reload inside the same second can't step back under it. It only ever runs
   * ahead by as many seconds as clauses were signed in a burst; the device has
   * no future-skew gate (its own clock may be dead), so that costs nothing.
   */
  private nextIssuedAt(): number {
    const issuedAt = Math.max(this.deps.now(), this.lastIssuedAt + 1);
    this.lastIssuedAt = issuedAt;
    try {
      localStorage.setItem(RealSigner.ISSUED_AT_KEY, String(issuedAt));
    } catch {
      // Private mode / quota — the in-memory floor still holds this session.
    }
    return issuedAt;
  }

  constructor(private deps: RealSignerDeps) {
    this.state = deps.initial ?? { connected: false, kind: "none", autoSign: false };
  }

  status(): SignerState {
    return this.state;
  }

  guardianPubkey(): string | null {
    return this.guardian?.pubkey ?? null;
  }

  async connect(kind: SignerKind): Promise<SignerState> {
    this.guardian = await this.deps.connectGuardian(kind);
    this.state = { ...this.state, connected: true, kind, label: labelFor(kind) };
    return this.state;
  }

  async disconnect(): Promise<void> {
    this.guardian = null;
    this.state = { connected: false, kind: "none", autoSign: this.state.autoSign };
  }

  async setAutoSign(on: boolean): Promise<void> {
    this.state = { ...this.state, autoSign: on };
  }

  /**
   * In-app confirm step while auto-sign is off. No-op when no gate is wired.
   *
   * A `"decision"` on the LOCAL signer (`this.state.kind === "local"`) skips
   * the gate too — the Approve/Not now press on the request list already IS
   * the confirmation, so a second sheet adds nothing. `"clause"` (a rule
   * edit) always still goes through the gate: a bulk change is a different
   * act from a one-tap answer, and "nothing changes until you confirm" is
   * genuinely worth saying for it, local signer included.
   */
  private async authorize(
    action: "clause" | "decision",
    detail: string,
    decision?: "approved" | "denied",
  ): Promise<void> {
    const skipGate = action === "decision" && this.state.kind === "local";
    if (this.state.autoSign || !this.deps.confirmGate || skipGate) return;
    const ok = await this.deps.confirmGate({
      action,
      decision,
      signerLabel: this.state.label ?? "your approval app",
      signerKind: this.state.kind,
      detail,
    });
    if (!ok) throw new SignerCancelled();
  }

  /**
   * Refuse to report success when a clause has nowhere to go.
   *
   * Every guardian-initiated publish below is `for (const device of
   * target.devices) { … }` followed by an unconditional `return { ok: true }`.
   * With an empty device list — or no relay to reach one — the loop body simply
   * never runs, nothing is signed, nothing travels, and the caller is told it
   * worked. `GiveTime` then prints "15 minutes sent to <ward>" over a wire that
   * carried nothing, which is precisely what its own comment forbids ("Never
   * claim minutes travelled when nothing was signed"). A guardian who is told
   * the minutes landed has no reason to look again, so the failure is invisible
   * on both ends at once — the ward stays locked and the parent is certain they
   * unlocked them.
   *
   * Throwing is deliberate: these paths already surface `err.message` to the
   * guardian, so a refusal reaches a human instead of a console. Automated
   * feeds (`publishUsageSyncs`) are left alone — they are reflection, not a
   * promise to anybody, and an empty list there is normal.
   *
   * Guards the ONE-OFF, delivery-only acts — a gift, a maintenance window, an
   * update push — whose whole value is arriving now. Deliberately NOT
   * `signClause`: a charter is durable state that legitimately exists before
   * any phone is paired (set the rules, then pair), and `signClauseIfConnected`
   * only applies the change locally once signing resolves, so refusing there
   * would stop a guardian saving rules at all for a not-yet-paired ward. Two
   * tests pin that down; they were right and a blanket guard was wrong.
   */
  private requireDeliverable(target: ChildTarget, childId: string): void {
    const who = target.name ?? childId;
    if (target.devices.length === 0) {
      throw new Error(
        `No paired device to send this to yet — pair ${who}'s phone first, then try again.`,
      );
    }
    // A ward reachable over the home network needs no relay to receive this.
    if (target.relays.length === 0 && !localRouteAvailable()) {
      throw new Error(
        `No relay is set up to reach ${who}'s device, so this couldn't be sent.`,
      );
    }
  }

  /**
   * Publish one wrap and record what became of it. Nothing here aborts the
   * batch: a ward that is not on the home network yet (the carrier is holding
   * the wrap), a ward that refused it, or a relay failure for one device must
   * never stop the REST of the batch going out (step 5 of "Routing and
   * fallback"). `settle` turns the record into the outcome once every device
   * has been tried.
   */
  private async send(
    relays: string[],
    wrap: NostrEvent,
    meta: PublishMeta,
    batch: SendBatch,
  ): Promise<void> {
    const recipient = singleRecipient(wrap) ?? wrap.tags.find((t) => t[0] === "p")?.[1] ?? "";
    try {
      const outcome = await this.deps.publish(relays, wrap, meta);
      if (outcome?.routed) batch.wraps.push(wrap.id);
      // A ward's problem ACK ends the wait, but it means the ward did NOT take
      // the change: never "reached".
      if (isProblemAck(outcome?.local)) {
        batch.failed.push({ machine: recipient, ack: outcome.local });
      } else {
        batch.reached.add(recipient);
      }
    } catch (err) {
      if (err instanceof QueuedForHomeNetworkError) {
        batch.held.push(err);
        batch.waiting.add(recipient);
        return;
      }
      batch.failed.push({
        machine: recipient,
        error: err instanceof Error ? err.message : String(err),
        cause: err,
      });
    }
  }

  /**
   * Sign and send for each device in turn. A signer that stops answering
   * fails that device and every one after it (each would only wait out the
   * same timeout), so the batch says which devices were not sent rather than
   * hanging or claiming the rest.
   */
  private async eachDevice<D extends { pubkey: string }>(
    held: SendBatch,
    devices: D[],
    fn: (device: D) => Promise<void>,
  ): Promise<void> {
    let timedOut: SignTimeoutError | undefined;
    for (const device of devices) {
      if (!timedOut) {
        try {
          await fn(device);
          continue;
        } catch (e) {
          if (!(e instanceof SignTimeoutError)) throw e;
          timedOut = e;
        }
      }
      held.failed.push({ machine: device.pubkey, error: timedOut.message, cause: timedOut });
    }
  }

  private nameOf(machine: string): string {
    return this.deps.deviceName?.(machine) ?? "their device";
  }

  /**
   * Turn a batch into its outcome, once every device was tried:
   *   - every device reached → success, with the wraps the carrier took;
   *   - nothing reached and nothing held → throw, naming each device's state
   *     (a lone relay failure keeps its own error, word for word);
   *   - otherwise a partial `QueuedForHomeNetworkError`: who got it, who it
   *     is held for, and who it did not get to.
   */
  private settle(batch: SendBatch): SignOutcome {
    // One state per device. A device with several wraps (one per clause) is
    // reached only if every one of them was; held wins over failed, because
    // the carrier will still deliver what it holds.
    const failed = batch.failed.filter(
      (f, i) => !batch.waiting.has(f.machine) && batch.failed.findIndex((g) => g.machine === f.machine) === i,
    );
    const reached = [...batch.reached].filter(
      (m) => !batch.waiting.has(m) && !failed.some((f) => f.machine === m),
    );
    if (batch.held.length === 0 && failed.length === 0) {
      return batch.wraps.length > 0 ? { ok: true, wraps: [...batch.wraps] } : { ok: true };
    }
    if (batch.held.length === 0 && reached.length === 0) {
      // A lone device's error is thrown as it was: same words, same type.
      if (failed.length === 1 && failed[0].cause !== undefined) throw failed[0].cause;
      const first = failed[0];
      const sameError = failed.every((f) => !f.ack && f.error === first.error);
      throw new Error(
        sameError
          ? failedDeviceText(this.joinNames(failed.map((f) => f.machine)), first)
          : failed.map((f) => failedDeviceText(this.nameOf(f.machine), f)).join(" "),
      );
    }
    throw QueuedForHomeNetworkError.merge(
      batch.held,
      reached,
      failed.map(({ machine, ack, error }) => (ack ? { machine, ack } : { machine, error })),
      batch.wraps,
    );
  }

  private joinNames(machines: string[]): string {
    const n = [...new Set(machines.map((m) => this.nameOf(m)))];
    if (n.length <= 1) return n[0] ?? "their device";
    return `${n.slice(0, -1).join(", ")} and ${n[n.length - 1]}`;
  }

  async signClause(childId: string, policy: Policy): Promise<SignOutcome> {
    if (!this.guardian) throw new Error("signer not connected");
    const target = this.deps.resolveChild(childId);
    if (!target) throw new Error(`unknown child: ${childId}`);
    await this.authorize("clause", `Rule change for ${target.name ?? childId} (${policy.id})`);
    return this.sendClause(childId, policy);
  }

  /**
   * Send several of a child's policies under ONE confirmation (a resend of
   * the standing rules), to the one device `machine` only: a resend must
   * never lay this phone's copy over newer rules on the child's other
   * devices. Each is sent on its own and reported on its own: one that fails
   * never hides or stops the others. App rules go as one `apprules` clause,
   * the whole set, empty when there are none, so a removal that never
   * reached the device is undone by the resend too.
   */
  async signClauses(
    childId: string,
    policies: Policy[],
    detail: string,
    machine: string,
  ): Promise<Array<SignOutcome | { error: unknown }>> {
    if (!this.guardian) throw new Error("signer not connected");
    const target = this.deps.resolveChild(childId);
    if (!target) throw new Error(`unknown child: ${childId}`);
    if (!target.devices.some((d) => d.pubkey === machine)) {
      throw new Error("That device is no longer paired, so nothing was sent.");
    }
    await this.authorize("clause", detail);
    const out: Array<SignOutcome | { error: unknown }> = [];
    for (const policy of policies.filter((p) => p.scope.kind !== "app")) {
      try {
        out.push(await this.sendClause(childId, policy, machine));
      } catch (error) {
        out.push({ error });
      }
    }
    try {
      out.push(await this.sendAppRules(childId, this.liveAppRules(childId), machine));
    } catch (error) {
      out.push({ error });
    }
    return out;
  }

  /** The child's app rules that stand: a rule whose removal is still
   *  waiting to be sent is already gone from every set this phone signs. */
  private liveAppRules(childId: string, except?: string): Policy[] {
    return (this.deps.childPolicies?.(childId) ?? []).filter(
      (p) => p.scope.kind === "app" && !p.removalPending && p.id !== except,
    );
  }

  /** Sign and send one `apprules` clause with exactly `rules`. */
  private async sendAppRules(childId: string, rules: Policy[], machine?: string): Promise<SignOutcome> {
    const guardian = this.guardian;
    if (!guardian) throw new Error("signer not connected");
    const target = this.deps.resolveChild(childId);
    if (!target) throw new Error(`unknown child: ${childId}`);
    const held = new SendBatch();
    const issuedAt = this.nextIssuedAt();
    const clause: ClausePayload = { v: 1, kind: "apprules", issuedAt, body: appRulesToGrant(rules, issuedAt) };
    if (target.subject) clause.subject = target.subject;
    await this.eachDevice(held, target.devices.filter((d) => !machine || d.pubkey === machine), async (device) => {
      const wrap = await giftWrapClause(clause, device.pubkey, guardian, issuedAt);
      await this.send(target.relays, wrap, CLAUSE_META, held);
    });
    return this.settle(held);
  }

  private async sendClause(childId: string, policy: Policy, machine?: string): Promise<SignOutcome> {
    const guardian = this.guardian;
    if (!guardian) throw new Error("signer not connected");
    const target = this.deps.resolveChild(childId);
    if (!target) throw new Error(`unknown child: ${childId}`);
    const devices = target.devices.filter((d) => !machine || d.pubkey === machine);
    const held = new SendBatch();

    const issuedAt = this.nextIssuedAt();
    if (policy.scope.kind === "app") {
      // App-scope rebuilds the child's ONE aggregate `appRules` clause, which
      // is the same set for every device — per-app rules are not splittable.
      const clauses = this.appRulesClauses(childId, policy, target.subject, issuedAt);
      for (const clause of clauses) {
        await this.eachDevice(held, devices, async (device) => {
          const wrap = await giftWrapClause(clause, device.pubkey, guardian, issuedAt);
          await this.send(target.relays, wrap, CLAUSE_META, held);
        });
      }
      return this.settle(held);
    }

    // Device scope: each device gets the charter as it applies to IT — the base
    // with that device's own overrides laid over the top. With nothing split
    // this is the identical clause for everyone, byte for byte, exactly as
    // before per-device rules existed. `effectivePolicyForDevice` also strips
    // the override map, so no device ever learns its siblings' rules.
    await this.eachDevice(held, devices, async (device) => {
      const effective = effectivePolicyForDevice(policy, device.id);
      const clauses = policyToClauses(target.subject, effective, issuedAt);
      for (const clause of clauses) {
        const wrap = await giftWrapClause(clause, device.pubkey, guardian, issuedAt);
        await this.send(target.relays, wrap, CLAUSE_META, held);
      }
    });
    return this.settle(held);
  }

  /**
   * Publish each device its consolidated cross-device usage view (USAGE_SYNC,
   * 31115 — B3). Each device gets a DISTINCT payload (its own usage excluded).
   * Deliberately NOT confirm-gated: this is the automated reflection feed the
   * store re-publishes as usage flows in, not a policy change — prompting for
   * it would train everyone to click through the gate that matters.
   */
  async publishUsageSyncs(
    childId: string,
    payloadsByDevice: Record<string, UsageSyncPayload>,
  ): Promise<{ ok: true }> {
    const guardian = this.guardian;
    if (!guardian) throw new Error("signer not connected");
    const target = this.deps.resolveChild(childId);
    if (!target) throw new Error(`unknown child: ${childId}`);
    const createdAt = this.deps.now();
    for (const [devicePubkey, payload] of Object.entries(payloadsByDevice)) {
      if (!target.devices.some((d) => d.pubkey === devicePubkey)) continue;
      const wrap = await giftWrapUsageSync(payload, devicePubkey, guardian, createdAt);
      await this.deps.publish(target.relays, wrap);
    }
    return { ok: true };
  }

  /**
   * Open a maintenance window: for a short, signed, EXPIRING span the ward
   * stands down its install lock so a cabled phone can be repaired. Exists
   * because our own install lock plus a broken self-updater once left a phone
   * with no remote recovery at all — the rescue must not depend on the thing
   * that broke.
   */
  async signMaintenanceClause(childId: string, minutes: number): Promise<SignOutcome> {
    const guardian = this.guardian;
    if (!guardian) throw new Error("signer not connected");
    const target = this.deps.resolveChild(childId);
    if (!target) throw new Error(`unknown child: ${childId}`);
    const held = new SendBatch();
    this.requireDeliverable(target, childId);
    await this.authorize(
      "clause",
      minutes <= 0
        ? `Close the install window on ${target.name ?? childId}'s phone now`
        : `Allow installs on ${target.name ?? childId}'s phone for ${minutes} minutes`,
    );
    const issuedAt = this.nextIssuedAt();
    // Absolute expiry, computed once: a duration would restart on every
    // re-read of the stored clause and the window would never shut.
    //
    // `minutes <= 0` is how a guardian CLOSES a window early: the expiry lands
    // at (or before) issue, so the ward's `is_open` — which shuts on
    // `untilUnix <= now` — reads it closed on the very next tick, and the
    // store's monotonic `issuedAt` floor makes this newer clause supersede the
    // open one. The same shape lifting a stand-down uses. Nothing special is
    // needed on the phone, which is exactly why it is safe: a guardian ending
    // a loosening early must never depend on new ward code.
    const body = { v: 1 as const, untilUnix: issuedAt + minutes * 60, issuedAt };
    const clause: ClausePayload = { v: 1, kind: "maintenance", issuedAt, body };
    if (target.subject) clause.subject = target.subject;
    for (const device of target.devices) {
      const wrap = await giftWrapClause(clause, device.pubkey, guardian, issuedAt);
      await this.send(target.relays, wrap, CLAUSE_META, held);
    }
    return this.settle(held);
  }

  /**
   * Give time nobody asked for. Answering an ask was the only way to add
   * minutes — a GRANT must echo a pending request — so with nothing
   * outstanding, or after a "no" you've thought better of, the only lever was
   * rewriting the schedule (decented, 2026-07-26). This is a plain signed clause
   * instead, additive and dead at end of day.
   */
  async signGiftClause(
    childId: string,
    minutes: number,
    tz?: string,
    groupId?: string,
    opts?: GiftOptions,
  ): Promise<SignOutcome> {
    const guardian = this.guardian;
    if (!guardian) throw new Error("signer not connected");
    const target = this.deps.resolveChild(childId);
    if (!target) throw new Error(`unknown child: ${childId}`);
    const held = new SendBatch();
    const time = giftTime(opts?.time);
    // A gift tops up ONE pool: a named-times bucket's, or a time's. Both on one
    // body has no defined meaning on the ward, so it is refused here rather
    // than left to land somewhere the guardian did not choose.
    if (time && groupId) {
      throw new Error("A gift can top up a group or a kind of time, not both.");
    }
    // Default = every paired device, exactly as before. A subset narrows the
    // recipients (and so what must be reachable); an empty one is refused.
    const recipients = this.giftRecipients(target, childId, opts?.deviceIds);
    if (time) this.requireTimesCapable(recipients);
    this.requireDeliverable({ ...target, devices: recipients }, childId);
    const what = time ? ` of ${opts?.timeLabel ?? "another kind of time"}` : "";
    const where = opts?.deviceIds ? ` on ${this.joinNames(recipients.map((d) => d.pubkey))}` : "";
    await this.authorize(
      "clause",
      `Give ${minutes} more minutes${what} to ${target.name ?? childId}${where}`,
    );
    await this.sendGift(target, guardian, recipients, { minutes, tz, groupId, time }, held);
    return this.settle(held);
  }

  /** A typed gift (or an answer that buys another kind of time) must not go to a
   *  device that cannot run times: it would land the minutes as Free time, the
   *  opposite of what the guardian chose. */
  private requireTimesCapable(devices: TargetDevice[]): void {
    const no = devices.filter((d) => d.timesCapable === false);
    if (no.length > 0) {
      throw new Error(
        `${this.joinNames(no.map((d) => d.pubkey))} can't run this kind of time yet — it needs to check in once, or update, first.`,
      );
    }
  }

  /** The devices a gift is sealed to: all of them, or exactly the ones named. */
  private giftRecipients(target: ChildTarget, childId: string, deviceIds?: string[]): TargetDevice[] {
    if (deviceIds === undefined) return target.devices;
    if (deviceIds.length === 0) {
      throw new Error("Choose which device to give the time to.");
    }
    return deviceIds.map((id) => {
      const device = target.devices.find((d) => d.id === id);
      if (!device) {
        throw new Error(
          `That device isn't paired to ${target.name ?? childId}, so the time couldn't be sent to it.`,
        );
      }
      return device;
    });
  }

  /** Build, wrap and send one gift to `devices`. No authorization — callers
   *  own the confirm step (a single one may cover a grant AND a gift). */
  private async sendGift(
    target: ChildTarget,
    guardian: GuardianOps,
    devices: TargetDevice[],
    g: { minutes: number; tz?: string; groupId?: string; time?: string },
    held: SendBatch,
  ): Promise<void> {
    const issuedAt = this.nextIssuedAt();
    // Each gift needs its own identity: the device's extension ledger applies
    // an id exactly once, which is what stops a clause it re-reads every tick
    // from topping the ward up forever — and what lets a SECOND gift add again.
    const bytes = new Uint8Array(8);
    crypto.getRandomValues(bytes);
    const id = `${issuedAt}-${Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("")}`;
    // `groupId` (named-times bucket pool; an old ward ignores it and lands the
    // gift as device time, errs generous) and `time` (the TYPE of time; absent
    // = Free, a pre-times ward lands Free minutes, a times-aware one with an id
    // it does not know enacts nothing — so `time` is only ever an id the child's
    // `times` clause defines) ride only when set.
    const body = giftToGrant({
      id,
      issuedAt,
      minutes: clampGrantMinutes(g.minutes),
      // End of day in the CHILD's tz, exactly like a granted ask's exp — never
      // the guardian phone's midnight, which can land on the wrong side of the
      // device's own day roll.
      expiresAt: endOfDayUnix(issuedAt, g.tz),
      groupId: g.groupId,
      time: g.time,
    });
    const clause: ClausePayload = { v: 1, kind: "gift", issuedAt, body };
    if (target.subject) clause.subject = target.subject;
    for (const device of devices) {
      const wrap = await giftWrapClause(clause, device.pubkey, guardian, issuedAt);
      await this.send(target.relays, wrap, CLAUSE_META, held);
    }
  }

  /**
   * Answer a `time.extend` ask with a different type of time than it asked for.
   *
   * Two wraps, both to the ASKING device only (a sibling must not receive time
   * it never asked for): a `minutesGranted: 0` grant that closes the ask, then
   * a gift carrying the wanted `time`. One confirm covers both.
   *
   * The closing grant is `allow`, not `deny`, on purpose. A 0-minute allow
   * verifies, is enacted as a documented no-op ("no effect (0 minutes)") and
   * moves the ask to `enacted`, which the ward reads as a yes ("More time —
   * yes! The extra time is on its way", Android's granted line). A `deny`
   * would tell the child "not right now" and then minutes would arrive.
   *
   * The grant goes first: if the gift then fails the guardian sees the error
   * with the ask closed and nothing given (retry-safe — they can use Give time),
   * rather than minutes given while the ask sits open to be answered again and
   * double-grant.
   */
  async answerAskWithOtherTime(
    requestId: string,
    ctx: DecisionContext,
    minutes: number,
    timeId?: string,
    timeLabel?: string,
  ): Promise<SignOutcome> {
    if (!this.deps.confirmGate) {
      throw new Error("remote GRANT signing is not implemented yet");
    }
    const wire = ctx.wire;
    if (!wire) throw new Error("Only an ask that came from a device can be answered with another kind of time.");
    const guardian = this.guardian;
    if (!guardian) throw new Error("signer not connected");
    const target = this.deps.resolveChild(ctx.childId);
    if (!target) throw new Error(`unknown child: ${ctx.childId}`);
    const device = target.devices.find((d) => d.pubkey === wire.machine);
    if (!device) {
      throw new Error(
        `The device that asked isn't paired to ${target.name ?? ctx.childId}, so the time couldn't be sent to it.`,
      );
    }
    const time = giftTime(timeId);
    // Re-typing an ask is only meaningful on a ward that understands types: an
    // older one would land the gift as Free time whatever was chosen.
    this.requireTimesCapable([device]);
    const held = new SendBatch();
    this.requireDeliverable({ ...target, devices: [device] }, ctx.childId);
    await this.authorize(
      "decision",
      `Answer request ${requestId}: give ${minutes} minutes${time ? ` of ${timeLabel ?? "another kind of time"}` : ""} on ${this.nameOf(device.pubkey)} instead of what was asked`,
      "approved",
    );
    // The echo of the REQUEST's own `time` (wire.time) stays in the grant even
    // though the gift buys a different one: the params-echo check is exact.
    //
    // The grant goes through the same routed send as every other wrap. A ward
    // away from the home network makes the publish throw
    // `QueuedForHomeNetworkError` (the carrier is holding the wrap), and that
    // must NOT stop the gift going out behind it — it is recorded in `held`
    // and `settle` reports it. A genuine failure still stops here, before any
    // minutes are given (the ask stays open to be answered again).
    await this.sendTimeExtendGrant("approved", { ...ctx, minutesGranted: 0 }, wire, held);
    await this.sendGift(target, guardian, [device], { minutes, tz: ctx.tz, time }, held);
    return this.settle(held);
  }

  /**
   * Call — or lift — a stand-down: "finish up now", then done for today.
   *
   * The mirror of `signGiftClause`, and deliberately built the same way: a fresh
   * `id` per stand-down, and `expiresAt` at end of the WARD's day so a
   * stand-down the guardian forgets about lapses instead of quietly becoming
   * permanent. Never the guardian phone's midnight — that can fall the wrong
   * side of the device's own day roll.
   *
   * Lifting publishes a stand-down that has ALREADY expired. That is not a
   * trick: the device's rule is "the standing clause with the highest issuedAt
   * wins, and an expired one does not stand", so one code path both calls and
   * clears, and a lift can never be reordered behind the call it lifts.
   */
  async signStandDownClause(
    childId: string,
    opts?: { lift?: boolean; graceSecs?: number; tz?: string },
  ): Promise<SignOutcome> {
    const guardian = this.guardian;
    if (!guardian) throw new Error("signer not connected");
    const target = this.deps.resolveChild(childId);
    if (!target) throw new Error(`unknown child: ${childId}`);
    const held = new SendBatch();
    this.requireDeliverable(target, childId);
    const lift = opts?.lift === true;
    const who = target.name ?? childId;
    await this.authorize(
      "clause",
      lift ? `Allow ${who} back on` : `Ask ${who} to finish up now`,
    );
    // Strictly above the last stand-down — a lift signed in the same second
    // as the call must supersede it (see `nextIssuedAt`).
    const issuedAt = this.nextIssuedAt();
    const bytes = new Uint8Array(8);
    crypto.getRandomValues(bytes);
    const id = `${issuedAt}-${Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("")}`;
    const body: GrantStandDown = {
      v: 1,
      issuedAt,
      id,
      // A lift is an already-dead stand-down; `issuedAt` still climbs, so it
      // supersedes whatever stands. Stamped a full DAY into the past, not
      // "now": a warden comparing the expiry only against its own slower
      // clock must still read it as expired — `expiresAt: issuedAt` re-locked
      // a ward whose device ran behind the guardian's. (Wardens with the
      // clock-independent `expiresAt <= issuedAt` rule don't need this; the
      // ones already shipped do.)
      expiresAt: lift ? issuedAt - 86_400 : endOfDayUnix(issuedAt, opts?.tz),
      graceSecs: opts?.graceSecs ?? DEFAULT_STANDDOWN_GRACE_SECS,
    };
    const clause: ClausePayload = { v: 1, kind: "standdown", issuedAt, body };
    if (target.subject) clause.subject = target.subject;
    for (const device of target.devices) {
      const wrap = await giftWrapClause(clause, device.pubkey, guardian, issuedAt);
      await this.send(target.relays, wrap, CLAUSE_META, held);
    }
    return this.settle(held);
  }

  async signUpdateClause(
    childId: string,
    manifest: UpdateManifest,
    url: string,
  ): Promise<SignOutcome> {
    const guardian = this.guardian;
    if (!guardian) throw new Error("signer not connected");
    const target = this.deps.resolveChild(childId);
    if (!target) throw new Error(`unknown child: ${childId}`);
    const held = new SendBatch();
    // The APK clause is for phones only: in a laptop's `update` slot it would
    // replace a pending Linux update, which charterd then refuses as the
    // wrong package — and the laptop's update stalls in silence.
    const phones = target.devices.filter((d) => d.platform !== "linux");
    this.requireDeliverable({ ...target, devices: phones }, childId);

    await this.authorize(
      "clause",
      `Update Kintrinsic to ${manifest.versionName} on ${target.name ?? childId}'s devices`,
    );

    const issuedAt = this.nextIssuedAt();
    const body = updateToGrant(manifest, url);
    const clause: ClausePayload = { v: 1, kind: "update", issuedAt, body };
    if (target.subject) clause.subject = target.subject;
    for (const device of phones) {
      const wrap = await giftWrapClause(clause, device.pubkey, guardian, issuedAt);
      await this.send(target.relays, wrap, CLAUSE_META, held);
    }
    return this.settle(held);
  }

  async signDebUpdateClause(
    childId: string,
    devicePubkey: string,
    deb: { versionCode: number; versionName: string; sha256: string },
    url: string,
  ): Promise<SignOutcome> {
    const guardian = this.guardian;
    if (!guardian) throw new Error("signer not connected");
    const target = this.deps.resolveChild(childId);
    if (!target) throw new Error(`unknown child: ${childId}`);
    const device = target.devices.find((d) => d.pubkey === devicePubkey);
    if (!device) {
      throw new Error(
        `That device isn't paired to ${target.name ?? childId}, so the update couldn't be sent to it.`,
      );
    }
    if (device.platform === "android") {
      throw new Error("That device is a phone: it takes the phone update, not the computer one.");
    }
    const held = new SendBatch();
    // Only THIS laptop is a recipient: the `update` slot is one per ward, and
    // a phone handed this clause would drop its own pending update for it.
    this.requireDeliverable({ ...target, devices: [device] }, childId);
    await this.authorize(
      "clause",
      `Install Kintrinsic ${deb.versionName} on ${this.nameOf(devicePubkey)}`,
    );
    const issuedAt = this.nextIssuedAt();
    const body = debUpdateToGrant(deb, url);
    const clause: ClausePayload = { v: 1, kind: "update", issuedAt, body };
    if (target.subject) clause.subject = target.subject;
    const wrap = await giftWrapClause(clause, device.pubkey, guardian, issuedAt);
    await this.send(target.relays, wrap, CLAUSE_META, held);
    return this.settle(held);
  }

  /**
   * USB / wireless debugging for ONE device. Unlike every other clause this is
   * not sent to all of the child's devices: it is wrapped to the one device
   * whose key is `devicePubkey` (the ward's other devices keep their own,
   * blocked, state), while the clause still carries the child `subject`.
   */
  async signDebuggingClause(
    childId: string,
    devicePubkey: string,
    grant: { allow: boolean; until?: number },
  ): Promise<SignOutcomeAt> {
    const guardian = this.guardian;
    if (!guardian) throw new Error("signer not connected");
    const target = this.deps.resolveChild(childId);
    if (!target) throw new Error(`unknown child: ${childId}`);
    const device = target.devices.find((d) => d.pubkey === devicePubkey);
    if (!device) {
      throw new Error(
        `That device isn't paired to ${target.name ?? childId}, so USB debugging couldn't be changed on it.`,
      );
    }
    const held = new SendBatch();
    // Only THIS device is a recipient, so only it needs to be reachable.
    this.requireDeliverable({ ...target, devices: [device] }, childId);
    const label = this.nameOf(devicePubkey);
    await this.authorize(
      "clause",
      !grant.allow
        ? `Turn off USB debugging on ${label}`
        : grant.until != null
          ? `Turn on USB debugging on ${label} until ${new Date(grant.until * 1000).toLocaleString()}`
          : `Turn on USB debugging on ${label} until you turn it off`,
    );
    const issuedAt = this.nextIssuedAt();
    const body = debuggingToGrant(grant, issuedAt);
    const clause: ClausePayload = { v: 1, kind: "debugging", issuedAt, body };
    if (target.subject) clause.subject = target.subject;
    const wrap = await giftWrapClause(clause, device.pubkey, guardian, issuedAt);
    await this.send(target.relays, wrap, CLAUSE_META, held);
    try {
      return { ...this.settle(held), issuedAt };
    } catch (err) {
      // A held send throws; hand the caller the value that was really signed.
      if (err instanceof QueuedForHomeNetworkError) err.issuedAt = issuedAt;
      throw err;
    }
  }

  /**
   * App-scope: aggregate ALL of the child's app-scope policies into ONE
   * `appRules` clause (replace-the-set). The just-saved `saved` policy is
   * authoritative for its own id — it's merged over the (still stale, pre-
   * commit) copy in the child's policy list — so the device receives the
   * parent's true current per-app intent for every app at once.
   */
  /**
   * Removing an app rule: the `apprules` clause replaces the whole set, so the
   * device only stops enforcing a rule once it is sent the set WITHOUT it —
   * an empty one when it was the last.
   */
  async signAppRulesWithout(childId: string, policyId: string, label: string): Promise<SignOutcome> {
    const guardian = this.guardian;
    if (!guardian) throw new Error("signer not connected");
    const target = this.deps.resolveChild(childId);
    if (!target) throw new Error(`unknown child: ${childId}`);
    await this.authorize("clause", `Remove the rules for ${label} for ${target.name ?? childId}`);
    return this.sendAppRules(childId, this.liveAppRules(childId, policyId));
  }

  private appRulesClauses(
    childId: string,
    saved: Policy,
    subject: string | null,
    issuedAt: number,
  ): ClausePayload[] {
    const others = this.liveAppRules(childId, saved.id);
    const body = appRulesToGrant([...others, saved], issuedAt);
    const clause: ClausePayload = { v: 1, kind: "apprules", issuedAt, body };
    if (subject) clause.subject = subject;
    return [clause];
  }

  async releaseDevice(
    machinePubkey: string,
    relays: string[],
    label?: string,
  ): Promise<{ ok: true }> {
    const guardian = this.guardian;
    if (!guardian) throw new Error("signer not connected");
    // Only a real 64-hex machine key is a deliverable target.
    if (!/^[0-9a-f]{64}$/.test(machinePubkey)) return { ok: true };
    // Name the device when we know it (S9). "Release device ab12cd34…" tells
    // a parent nothing they could disagree with; "Disconnect Rook's phone —
    // it stops following your rules" tells them exactly what they are about
    // to undo.
    await this.authorize(
      "clause",
      label
        ? `Disconnect ${label} — it stops following your rules`
        : `Release device ${shortNpub(machinePubkey)}`,
    );
    const wrap = await giftWrapRelease(machinePubkey, guardian, this.deps.now());
    await this.deps.publish(relays, wrap);
    return { ok: true };
  }

  /**
   * RELEASE several devices under one confirmation, each sent on its own: a
   * device the relays would not take is reported, never hidden behind the
   * others, and never stops the rest.
   */
  async releaseDevices(targets: ReleaseTarget[], detail?: string): Promise<ReleaseResult[]> {
    const guardian = this.guardian;
    if (!guardian) throw new Error("Not sent: your signer isn't connected. Reconnect it and try again.");
    const real = targets.filter((t) => /^[0-9a-f]{64}$/.test(t.machine));
    if (real.length === 0) return targets.map((t) => ({ machine: t.machine }));
    await this.authorize(
      "clause",
      detail ??
        (real.length === 1
          ? real[0].label
            ? `Disconnect ${real[0].label} — it stops following your rules`
            : `Release device ${shortNpub(real[0].machine)}`
          : `Disconnect ${real.map((t) => t.label ?? shortNpub(t.machine)).join(", ")} — they stop following your rules`),
    );
    const out: ReleaseResult[] = [];
    for (const t of targets) {
      if (!real.includes(t)) {
        out.push({ machine: t.machine });
        continue;
      }
      try {
        const wrap = await giftWrapRelease(t.machine, guardian, this.deps.now());
        await this.deps.publish(t.relays, wrap);
        out.push({ machine: t.machine });
      } catch (err) {
        out.push({ machine: t.machine, error: err instanceof Error ? err.message : "Couldn't send it." });
      }
    }
    return out;
  }

  /**
   * Reset ONE device's screen lock to `newPin`, or remove it (`newPin === ""`).
   * Sent exactly like `releaseDevice`: one wrap to the device's machine key, one
   * publish, no batch and no retry queue of our own, and nothing of the wrap is
   * kept.
   *
   * `newPin` is a secret that lives only in this call. It is sealed to the
   * device with a one-use key BEFORE anything is signed, so the guardian's
   * signer (the Signet bunker, over NIP-46) signs and encrypts ciphertext only.
   * It is not put in the confirm sheet, in any error message, or in anything
   * returned.
   *
   * A ward on the home network that answers at once with a problem ACK throws
   * the plain reason. A send the relays could not take, but this phone's
   * carrier is holding for the home network, resolves with `held: true`.
   */
  async signScreenLockReset(
    device: ScreenLockResetTarget,
    newPin: string,
  ): Promise<ScreenLockResetOutcome> {
    const guardian = this.guardian;
    if (!guardian) throw new Error("signer not connected");
    if (!/^[0-9a-f]{64}$/.test(device.machine)) {
      throw new Error("This device can't be reached yet, so its screen lock couldn't be reset.");
    }
    if (newPin !== "" && !/^[0-9]{4,16}$/.test(newPin)) {
      throw new Error("A screen lock PIN is 4 to 16 digits, and nothing else.");
    }
    const name = device.label ?? `device ${shortNpub(device.machine)}`;
    await this.authorize(
      "clause",
      newPin === ""
        ? `Remove the screen lock on ${name}`
        : `Reset the screen lock on ${name} to a new PIN`,
    );
    const idBytes = new Uint8Array(16);
    crypto.getRandomValues(idBytes);
    const id = Array.from(idBytes, (b) => b.toString(16).padStart(2, "0")).join("");
    // The TRUE wall clock, never `nextIssuedAt()`: that can run ahead of the
    // clock, and the ward accepts this only within an hour back, five minutes
    // forward.
    const issuedAt = this.deps.now();
    const { epk, newPinSealed } = sealScreenLockPin(newPin, device.machine);
    const payload: ScreenLockResetPayload = {
      v: 1,
      id,
      machine: device.machine,
      issuedAt,
      epk,
      newPinSealed,
    };
    const wrap = await giftWrapScreenLockReset(payload, guardian);
    let out: PublishOutcome | void;
    try {
      out = await this.deps.publish(device.relays, wrap);
    } catch (err) {
      // The relays failed but the carrier is HOLDING the wrap for the home
      // network: it goes when the device is next there. That is not a failure
      // that invites a second reset, but the guardian is told it is held.
      // (Any other failure propagates, as it does for a release.)
      if (!(err instanceof QueuedForHomeNetworkError)) throw err;
      return { ok: true, id, issuedAt, held: true };
    }
    // The ward answered over the home network at once and did not take it:
    // say why now, rather than "Waiting…" for an hour. A `failed` ACK is not
    // final: the ward may have kept nothing (a stale link, an unreadable or
    // unwritable ledger) and the same wrap still reaches it over the relays, so
    // keep the id and let STATUS settle what really happened.
    if (out && isProblemAck(out.local) && out.local !== "failed") {
      throw new Error(screenLockAckText(name, out.local));
    }
    return { ok: true, id, issuedAt };
  }

  async sendPairOffer(
    machinePubkey: string,
    token: string,
    relays: string[],
  ): Promise<{ ok: true }> {
    const guardian = this.guardian;
    if (!guardian) throw new Error("signer not connected");
    // Only a real 64-hex machine key is a deliverable target.
    if (!/^[0-9a-f]{64}$/.test(machinePubkey)) return { ok: true };
    if (!/^[0-9a-f]{32}$/.test(token)) return { ok: true };
    await this.authorize("clause", `Connect to computer ${shortNpub(machinePubkey)}`);
    const wrap = await giftWrapPairOffer(
      machinePubkey,
      token,
      relays,
      guardian,
      this.deps.now(),
    );
    await this.deps.publish(relays, wrap);
    return { ok: true };
  }

  async signDecision(
    requestId: string,
    decision: "approved" | "denied",
    ctx?: DecisionContext,
  ): Promise<{ ok: true }> {
    // The Signet bunker has no NIP-46 decision flow yet (its approvals happen
    // out-of-band, and GRANT signing over NIP-46 is a later seam) — explicit,
    // never a silent no-op. The confirm-gated signer (local) is the real path.
    if (!this.deps.confirmGate) {
      throw new Error("remote GRANT signing is not implemented yet");
    }
    await this.authorize("decision", `${decision} request ${requestId}`, decision);

    // install.apk: build + gift-wrap the InstallApk GRANT pinning the catalog's
    // signer digest (ctx.install carries it — never the phone's request). The
    // device re-checks signing continuity against the staged bytes before it
    // installs. Answered as its own path since it echoes no time/limit fields.
    const install = ctx?.install;
    if (install) {
      const guardian = this.guardian;
      if (!guardian) throw new Error("signer not connected");
      const target = this.deps.resolveChild(ctx!.childId);
      if (!target) throw new Error(`unknown child: ${ctx!.childId}`);
      const ts = this.deps.now();
      // Allow pins the catalog cert (buildInstallApkGrant throws if it's
      // missing — the security anchor); deny needs none and carries the sentinel.
      const payload = buildInstallApkGrant({
        reqId: install.reqId,
        nonce: install.nonce,
        decision: decision === "approved" ? "allow" : "deny",
        packageName: install.packageName,
        signerCertSha256: install.signerCertSha256,
        versionCode: install.versionCode,
        source: install.source,
        ts,
      });
      const wrap = await giftWrapGrant(payload, install.machine, guardian, ts);
      await this.deps.publish(target.relays, wrap, { kind: "grant", reqId: install.reqId });
      return { ok: true };
    }

    // app.open: the plain Decision echo (see `wire/grant.ts`'s
    // `buildAppOpenGrant`). The actual permission — the AppHold — travels as
    // a SEPARATE `apps`-clause save the caller (the store) makes alongside
    // this; there is nothing to enact from this GRANT's params.
    const appOpen = ctx?.appOpen;
    if (appOpen) {
      const guardian = this.guardian;
      if (!guardian) throw new Error("signer not connected");
      const target = this.deps.resolveChild(ctx!.childId);
      if (!target) throw new Error(`unknown child: ${ctx!.childId}`);
      const ts = this.deps.now();
      const payload = buildAppOpenGrant({
        reqId: appOpen.reqId,
        nonce: appOpen.nonce,
        decision: decision === "approved" ? "allow" : "deny",
        pkg: appOpen.pkg,
        minutesGranted: ctx?.minutesGranted ?? 0,
        ts,
      });
      const wrap = await giftWrapGrant(payload, appOpen.machine, guardian, ts);
      await this.deps.publish(target.relays, wrap, { kind: "grant", reqId: appOpen.reqId });
      return { ok: true };
    }

    // No wire correlation = a simulated/demo request: there is no reqId/nonce
    // to echo and no machine to deliver to, so the decision records locally
    // only — the demo path keeps working with zero relay traffic.
    const wire = ctx?.wire;
    if (!wire) return { ok: true };
    return this.sendTimeExtendGrant(decision, ctx, wire);
  }

  /**
   * Build, sign and send the `time.extend` GRANT for a real ask, to the ONE
   * device that brokered it. Shared by an ordinary approve/deny and by
   * `answerAskWithOtherTime` (whose closing grant is a 0-minute allow), so the
   * two can never echo the request differently.
   */
  private async sendTimeExtendGrant(
    decision: "approved" | "denied",
    ctx: DecisionContext,
    wire: NonNullable<DecisionContext["wire"]>,
    batch?: SendBatch,
  ): Promise<{ ok: true }> {
    const guardian = this.guardian;
    if (!guardian) throw new Error("signer not connected");
    const target = this.deps.resolveChild(ctx.childId);
    if (!target) throw new Error(`unknown child: ${ctx.childId}`);
    // Refuse rather than emit a phone-local `exp`: without ANY clause tz the
    // grant can overshoot the device's end-of-day cap and be silently
    // rejected (see pickExtendTz). This fires on real state divergence — a
    // normally-managed child carries a schedule or budget tz, and even a
    // named-times-only ward (neither of those) still has the buckets
    // clause's own tz as the last-resort fallback (C-1, hardware round
    // 2026-08-03) — so `undefined` here means truly nothing was ever saved.
    if (!ctx.tz) {
      throw new Error(
        "can't send this decision — this child's time zone is unknown. Re-open their limits to re-sync, then try again.",
      );
    }

    // Build the GRANT: reqId/nonce/limitHit echoed verbatim, minutes clamped
    // onto the wire, exp = end-of-day in `ctx.tz` clamped to the device's OWN
    // validity cap (`scheduleTz`/`budgetTz` — never buckets; see
    // `deviceExtendCapEod`) so a buckets-only ward's grant is never one the
    // device silently drops (review round 2, hardware round 2026-08-03).
    //
    // grantIsZeroNoop: a 0-minute grant is a deliberate, supported shape
    // (contract: "`0` is a no-op"): the device verifies it, enacts nothing ("no effect (0 minutes)")
    // and moves the ask to `enacted`. See `answerAskWithOtherTime`.
    const ts = this.deps.now();
    const payload = buildTimeExtendGrant({
      reqId: wire.reqId,
      nonce: wire.nonce,
      decision: decision === "approved" ? "allow" : "deny",
      minutesGranted: ctx.minutesGranted ?? 0,
      limitHit: wire.limitHit,
      // Named times: echoed verbatim, exactly like limitHit itself, on both
      // allow and deny — absent stays absent for the whole-device dimensions.
      bucketId: wire.bucketId,
      // Times: the request's own `time`, echoed the same way (absent = Free).
      time: wire.time,
      ts,
      tz: ctx.tz,
      scheduleTz: ctx.scheduleTz,
      budgetTz: ctx.budgetTz,
    });
    // The GRANT answers exactly ONE device — the machine that brokered the ask.
    const wrap = await giftWrapGrant(payload, wire.machine, guardian, ts);
    const meta: PublishMeta = { kind: "grant", reqId: wire.reqId };
    if (!batch) {
      await this.deps.publish(target.relays, wrap, meta);
      return { ok: true };
    }
    await this.send(target.relays, wrap, meta, batch);
    // `send` records a failure instead of throwing; here a failed grant must
    // stop the caller (see `answerAskWithOtherTime`).
    const failure = batch.failed[0];
    if (failure) {
      throw failure.cause instanceof Error
        ? failure.cause
        : new Error(failure.error ?? "The answer couldn't be sent.");
    }
    return { ok: true };
  }
}
