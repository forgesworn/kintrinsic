// A device paired after its ward's rules were saved is sent those rules by
// itself, under one confirmation for the batch; "Send rules again" does the
// same on demand.
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createRoot, type Root } from "react-dom/client";
import { act } from "react";
import { generateSecretKey, getPublicKey, nip19, type NostrEvent } from "nostr-tools";

const relay = vi.hoisted(() => ({ sent: [] as string[] }));
vi.mock("nostr-tools", async (importOriginal) => {
  const real = await importOriginal<typeof import("nostr-tools")>();
  class FakePool {
    async querySync(): Promise<NostrEvent[]> {
      return [];
    }
    publish(_relays: string[], event: NostrEvent): Promise<string>[] {
      relay.sent.push(event.tags.find((t) => t[0] === "p")?.[1] ?? "");
      return [Promise.resolve("ok")];
    }
    close(): void {}
  }
  return { ...real, SimplePool: FakePool };
});

import { CharterProvider, STORAGE_KEY, useCharter, type CharterState } from "./store";
import { resetGuardianKeyCacheForTests } from "../signer/guardianKey";

const guardianSk = generateSecretKey();
const PHONE = getPublicKey(generateSecretKey());
const TABLET = getPublicKey(generateSecretKey());
let api: ReturnType<typeof useCharter>;

function seeded(): CharterState {
  return {
    children: [
      {
        id: "c1",
        name: "Sam",
        color: "#3B6FB2",
        dependantPubkey: null,
        policies: [
          { id: "p1", scope: { kind: "device" }, budget: { tz: "UTC", dailyMinutes: 60 } },
          { id: "p2", scope: { kind: "app", appId: "app_roblox", label: "Roblox" }, blocked: true },
        ],
        devices: [],
      },
    ],
    requests: [],
    activity: [],
    signer: { connected: false, kind: "local", autoSign: false },
  };
}

function Probe() {
  api = useCharter();
  return null;
}

describe("rules for a newly paired device", () => {
  let container: HTMLDivElement;
  let root: Root;

  beforeEach(async () => {
    vi.useFakeTimers();
    localStorage.clear();
    resetGuardianKeyCacheForTests();
    localStorage.setItem("charter.guardian.key.v1", nip19.nsecEncode(guardianSk));
    localStorage.setItem(STORAGE_KEY, JSON.stringify(seeded()));
    relay.sent = [];
    container = document.createElement("div");
    document.body.appendChild(container);
    act(() => {
      root = createRoot(container);
      root.render(
        <CharterProvider>
          <Probe />
        </CharterProvider>,
      );
    });
    await flush(50); // the local key reconnects
  });

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
    localStorage.clear();
    resetGuardianKeyCacheForTests();
    vi.useRealTimers();
  });

  async function flush(ms = 10) {
    await act(async () => {
      await vi.advanceTimersByTimeAsync(ms);
    });
  }

  it("sends every standing rule to a device paired by code, asking once", async () => {
    act(() => {
      const d = api.addDevice("c1", "Phone", "android");
      api.confirmPairing("c1", d, PHONE);
    });
    await flush();
    expect(api.pendingSignature?.detail).toBe("Send Sam's rules to Phone only");
    await act(async () => api.resolveSignature(api.pendingSignature!.id, true));
    await flush();
    expect(api.pendingSignature).toBeNull();
    expect(relay.sent.length).toBeGreaterThanOrEqual(2);
    expect(relay.sent.every((p) => p === PHONE)).toBe(true);
    expect(api.state.activity.map((a) => a.summary)).toContain("Their rules went to Phone");
  });

  it("ignores an answer meant for another prompt", async () => {
    act(() => {
      const d = api.addDevice("c1", "Phone", "android");
      api.confirmPairing("c1", d, PHONE);
    });
    await flush();
    const shown = api.pendingSignature!.id;
    await act(async () => api.resolveSignature("sig_stale", true));
    await flush();
    expect(api.pendingSignature?.id).toBe(shown);
    expect(relay.sent).toEqual([]);
    await act(async () => api.resolveSignature(shown, false));
    await flush();
    // A repeat of an answered prompt's id answers nothing either.
    await act(async () => api.resolveSignature(shown, true));
    expect(relay.sent).toEqual([]);
  });

  it("logs that the rules were not sent when the guardian cancels", async () => {
    act(() => {
      const d = api.addDevice("c1", "Phone", "android");
      api.confirmPairing("c1", d, PHONE);
    });
    await flush();
    await act(async () => api.resolveSignature(api.pendingSignature!.id, false));
    await flush();
    expect(relay.sent).toEqual([]);
    expect(api.state.activity[0].summary).toMatch(/not sent to Phone/);
  });

  it("'Send rules again' resends them on demand", async () => {
    act(() => {
      const d = api.addDevice("c1", "Phone", "android");
      api.confirmPairing("c1", d, PHONE);
    });
    await flush();
    await act(async () => api.resolveSignature(api.pendingSignature!.id, true));
    await flush();
    relay.sent = [];
    let done!: Promise<unknown>;
    act(() => {
      done = api.resendRules("c1", PHONE, "Phone");
    });
    await flush();
    await act(async () => {
      api.resolveSignature(api.pendingSignature!.id, true);
      await done;
    });
    expect(await done).toEqual({ outcome: "sent", message: "Their rules went to Phone" });
    expect(relay.sent.length).toBeGreaterThanOrEqual(2);
  });

  // A resend lays this phone's copy of the rules over what a device holds, so
  // it must go only to the device being paired or chosen: the child's other
  // devices may already hold newer rules.
  it("pairing a second device, and 'Send rules again', send to that one device only", async () => {
    act(() => {
      const d = api.addDevice("c1", "Phone", "android");
      api.confirmPairing("c1", d, PHONE);
    });
    await flush();
    await act(async () => api.resolveSignature(api.pendingSignature!.id, true));
    await flush();
    relay.sent = [];
    act(() => {
      const d = api.addDevice("c1", "Tablet", "android");
      api.confirmPairing("c1", d, TABLET);
    });
    await flush();
    await act(async () => api.resolveSignature(api.pendingSignature!.id, true));
    await flush();
    expect(relay.sent.length).toBeGreaterThanOrEqual(2);
    expect(relay.sent.every((p) => p === TABLET)).toBe(true);

    relay.sent = [];
    let done!: Promise<unknown>;
    act(() => {
      done = api.resendRules("c1", PHONE, "Phone");
    });
    await flush();
    await act(async () => {
      api.resolveSignature(api.pendingSignature!.id, true);
      await done;
    });
    expect(relay.sent.length).toBeGreaterThanOrEqual(2);
    expect(relay.sent.every((p) => p === PHONE)).toBe(true);
  });
});
