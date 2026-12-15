// Removing a child asks once for the whole batch and releases every device;
// a device whose release does not go is kept, with its key, until a retry
// gets through. Overlapping confirm requests each keep their own answer.
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createRoot, type Root } from "react-dom/client";
import { act } from "react";
import { generateSecretKey, getPublicKey, nip19, type NostrEvent } from "nostr-tools";

const relay = vi.hoisted(() => ({ sent: [] as string[], failFor: new Set<string>() }));
vi.mock("nostr-tools", async (importOriginal) => {
  const real = await importOriginal<typeof import("nostr-tools")>();
  class FakePool {
    async querySync(): Promise<NostrEvent[]> {
      return [];
    }
    publish(_relays: string[], event: NostrEvent): Promise<string>[] {
      const to = event.tags.find((t) => t[0] === "p")?.[1] ?? "";
      if (relay.failFor.has(to)) return [Promise.reject(new Error("relay refused"))];
      relay.sent.push(to);
      return [Promise.resolve("ok")];
    }
    close(): void {}
  }
  return { ...real, SimplePool: FakePool };
});

import { CharterProvider, STORAGE_KEY, useCharter, type CharterState } from "./store";
import { resetGuardianKeyCacheForTests } from "../signer/guardianKey";
import { resetReleaseGraceForTests } from "./releaseGrace";

const guardianSk = generateSecretKey();
const PHONE = getPublicKey(generateSecretKey());
const LAPTOP = getPublicKey(generateSecretKey());
let api: ReturnType<typeof useCharter>;

function seeded(): CharterState {
  return {
    children: [
      {
        id: "c1",
        name: "Sam",
        color: "#3B6FB2",
        dependantPubkey: null,
        policies: [{ id: "p1", scope: { kind: "device" } }],
        devices: [
          { id: "d1", label: "Phone", platform: "android", pairing: "paired", devicePubkey: PHONE, relays: ["wss://r.example"] },
          { id: "d2", label: "Laptop", platform: "linux", pairing: "paired", devicePubkey: LAPTOP, relays: ["wss://r.example"] },
        ],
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

describe("releasing devices", () => {
  let container: HTMLDivElement;
  let root: Root;

  beforeEach(async () => {
    vi.useFakeTimers();
    localStorage.clear();
    resetGuardianKeyCacheForTests();
    localStorage.setItem("charter.guardian.key.v1", nip19.nsecEncode(guardianSk));
    localStorage.setItem(STORAGE_KEY, JSON.stringify(seeded()));
    relay.sent = [];
    relay.failFor.clear();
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
    await act(async () => {
      await vi.advanceTimersByTimeAsync(50); // the local key reconnects
    });
  });

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
    resetReleaseGraceForTests();
    localStorage.clear();
    resetGuardianKeyCacheForTests();
    vi.useRealTimers();
  });

  const flush = () =>
    act(async () => {
      await vi.advanceTimersByTimeAsync(10);
    });

  /** Start an act without awaiting it, so its confirm sheet can be answered. */
  // Wrapped, or the async function would adopt the promise and wait on it.
  async function start<T>(fn: () => Promise<T>): Promise<{ p: Promise<T> }> {
    let p!: Promise<T>;
    act(() => {
      p = fn();
    });
    await flush();
    return { p };
  }

  async function answer<T>(ok: boolean, p?: Promise<T>): Promise<T | undefined> {
    let out: T | undefined;
    await act(async () => {
      api.resolveSignature(api.pendingSignature!.id, ok);
      if (p) out = await p;
    });
    await flush();
    return out;
  }

  it("asks once for a child with two devices, and releases both", async () => {
    const { p } = await start(() => api.removeChild("c1"));
    expect(api.pendingSignature?.detail).toContain("Remove Sam");
    const out = await answer(true, p);
    expect(api.pendingSignature).toBeNull();
    expect(out).toEqual({ outcome: "released" });
    expect(new Set(relay.sent)).toEqual(new Set([PHONE, LAPTOP]));
    expect(api.state.children).toEqual([]);
  });

  it("cancelling the removal changes nothing", async () => {
    const { p } = await start(() => api.removeChild("c1"));
    expect(await answer(false, p)).toEqual({ outcome: "cancelled" });
    expect(relay.sent).toEqual([]);
    expect(api.state.children[0].devices.map((d) => d.devicePubkey)).toEqual([PHONE, LAPTOP]);
  });

  it("keeps a device whose release failed, and the child, until a retry gets through", async () => {
    relay.failFor.add(PHONE);
    const { p } = await start(() => api.removeChild("c1"));
    const out = await answer(true, p);
    expect(out).toMatchObject({ outcome: "failed" });
    const child = api.state.children[0];
    expect(child.devices.map((d) => d.id)).toEqual(["d1"]);
    expect(child.devices[0]).toMatchObject({ devicePubkey: PHONE, pairing: "paired" });
    expect(child.devices[0].releasePending).toMatchObject({ action: "remove-child" });

    relay.failFor.clear();
    const { p: retry } = await start(() => api.retryRelease("c1", "d1"));
    expect(await answer(true, retry)).toEqual({ outcome: "released" });
    expect(api.state.children).toEqual([]);
  });

  it("a failed disconnect keeps the device paired with its key, marked release pending", async () => {
    relay.failFor.add(LAPTOP);
    const { p } = await start(() => api.unpairDevice("c1", "d2"));
    expect(await answer(true, p)).toMatchObject({ outcome: "failed" });
    const d = api.state.children[0].devices[1];
    expect(d).toMatchObject({ pairing: "paired", devicePubkey: LAPTOP });
    expect(d.releasePending).toMatchObject({ action: "unpair" });
    expect(api.state.activity[0].summary).not.toMatch(/You disconnected/);
  });

  it("overlapping confirm requests each keep their own answer", async () => {
    const { p: first } = await start(() => api.unpairDevice("c1", "d1"));
    const { p: second } = await start(() => api.unpairDevice("c1", "d2"));
    expect(api.pendingSignature?.detail).toContain("Phone");
    await answer(true);
    expect(api.pendingSignature?.detail).toContain("Laptop");
    await answer(false);
    expect(await first).toEqual({ outcome: "released" });
    expect(await second).toEqual({ outcome: "cancelled" });
    expect(relay.sent).toEqual([PHONE]);
    expect(api.state.children[0].devices.map((d) => d.pairing)).toEqual(["unpaired", "paired"]);
  });
});
