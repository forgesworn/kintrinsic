// A bunker that never answers must not hold a send (and so its child's rule
// queue) for ever, and a signature it sends after the guardian was told the
// send failed must never be published.
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { finalizeEvent, generateSecretKey, getPublicKey, nip44, type EventTemplate, type NostrEvent } from "nostr-tools";
import type { GuardianOps } from "../wire/giftwrap";
import type { Policy } from "../domain/types";
import { RealSigner } from "./realSigner";
import { REMOTE_SIGN_TIMEOUT_MS, SignTimeoutError, timeBoundGuardian, withSignTimeout } from "./signTimeout";

const GSK = generateSecretKey();
const DPK1 = getPublicKey(generateSecretKey());
const DPK2 = getPublicKey(generateSecretKey());
const POLICY: Policy = { id: "p1", scope: { kind: "device" }, budget: { tz: "UTC", dailyMinutes: 60 } };

/** A guardian whose signer holds every sign until `release()` is called. */
function stalledGuardian() {
  const waiting: Array<() => void> = [];
  const ops: GuardianOps = {
    pubkey: getPublicKey(GSK),
    signEvent: (t: EventTemplate) =>
      new Promise<NostrEvent>((resolve) => waiting.push(() => resolve(finalizeEvent(t, GSK)))),
    nip44Encrypt: (recipient: string, plaintext: string) =>
      new Promise<string>((resolve) =>
        waiting.push(() => resolve(nip44.encrypt(plaintext, nip44.getConversationKey(GSK, recipient)))),
      ),
  };
  return { ops, release: () => waiting.splice(0).forEach((f) => f()) };
}

beforeEach(() => vi.useFakeTimers());
afterEach(() => vi.useRealTimers());

describe("withSignTimeout", () => {
  it("gives up after two minutes and drops a late answer", async () => {
    let answer!: (v: string) => void;
    const out = withSignTimeout(new Promise<string>((r) => (answer = r)));
    const settled = out.then(
      (v) => ({ v }),
      (e: unknown) => ({ e }),
    );
    await vi.advanceTimersByTimeAsync(REMOTE_SIGN_TIMEOUT_MS);
    answer("late");
    const r = await settled;
    expect("e" in r && r.e).toBeInstanceOf(SignTimeoutError);
  });

  it("passes a prompt answer through", async () => {
    await expect(withSignTimeout(Promise.resolve(7))).resolves.toBe(7);
  });
});

describe("a rule save over a bunker that never answers", () => {
  it("fails every device after two minutes, says so, and never publishes the late signature", async () => {
    const published: NostrEvent[] = [];
    const stalled = stalledGuardian();
    const signer = new RealSigner({
      connectGuardian: async () => timeBoundGuardian(stalled.ops),
      publish: async (_relays, event) => {
        published.push(event);
      },
      resolveChild: () => ({
        subject: null,
        devices: [
          { id: "d1", pubkey: DPK1 },
          { id: "d2", pubkey: DPK2 },
        ],
        relays: ["wss://r.example"],
      }),
      now: () => 1_700_000_000,
    });
    await signer.connect("signet");
    const result = signer.signClause("c1", POLICY).then(
      () => null,
      (e: unknown) => e,
    );
    await vi.advanceTimersByTimeAsync(REMOTE_SIGN_TIMEOUT_MS + 1000);
    const err = await result;
    expect(err).toBeInstanceOf(Error);
    expect(String((err as Error).message)).toContain("didn't answer within 2 minutes");

    // The guardian approves on the bunker long after: nothing goes out.
    stalled.release();
    await vi.advanceTimersByTimeAsync(1000);
    expect(published).toEqual([]);
  });

  it("a stall on the second device leaves the first one sent and names the one that was not", async () => {
    const published: NostrEvent[] = [];
    const ops: GuardianOps = {
      pubkey: getPublicKey(GSK),
      signEvent: async (t: EventTemplate) => finalizeEvent(t, GSK),
      nip44Encrypt: (recipient: string, plaintext: string) =>
        recipient === DPK2
          ? new Promise<string>(() => {})
          : Promise.resolve(nip44.encrypt(plaintext, nip44.getConversationKey(GSK, recipient))),
    };
    const signer = new RealSigner({
      connectGuardian: async () => timeBoundGuardian(ops),
      publish: async (_relays, event) => {
        published.push(event);
      },
      deviceName: (m) => (m === DPK1 ? "Phone" : "Tablet"),
      resolveChild: () => ({
        subject: null,
        devices: [
          { id: "d1", pubkey: DPK1 },
          { id: "d2", pubkey: DPK2 },
        ],
        relays: ["wss://r.example"],
      }),
      now: () => 1_700_000_000,
    });
    await signer.connect("signet");
    const result = signer.signClause("c1", POLICY).then(
      () => null,
      (e: unknown) => e,
    );
    await vi.advanceTimersByTimeAsync(REMOTE_SIGN_TIMEOUT_MS + 1000);
    const err = (await result) as { reached?: string[]; failed?: { machine: string }[] };
    expect(published.length).toBeGreaterThan(0);
    expect(err.reached).toEqual([DPK1]);
    expect(err.failed?.map((f) => f.machine)).toEqual([DPK2]);
  });
});
