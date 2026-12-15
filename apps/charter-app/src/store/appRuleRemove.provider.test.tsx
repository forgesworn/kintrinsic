// Removing an app rule tells the device: the remaining set (here empty) is
// signed and sent before the row goes, and a cancel changes nothing.
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createRoot, type Root } from "react-dom/client";
import { act } from "react";
import { generateSecretKey, getPublicKey, nip19, type NostrEvent } from "nostr-tools";

const relay = vi.hoisted(() => ({ sent: [] as NostrEvent[] }));
vi.mock("nostr-tools", async (importOriginal) => {
  const real = await importOriginal<typeof import("nostr-tools")>();
  class FakePool {
    async querySync(): Promise<NostrEvent[]> {
      return [];
    }
    publish(_relays: string[], event: NostrEvent): Promise<string>[] {
      relay.sent.push(event);
      return [Promise.resolve("ok")];
    }
    close(): void {}
  }
  return { ...real, SimplePool: FakePool };
});

import { CharterProvider, STORAGE_KEY, useCharter, type CharterState } from "./store";
import { resetGuardianKeyCacheForTests } from "../signer/guardianKey";
import { unwrapClause } from "../wire/giftwrap";
import type { GrantAppRules } from "../wire/types";

const guardianSk = generateSecretKey();
const phoneSk = generateSecretKey();
const PHONE = getPublicKey(phoneSk);
let api: ReturnType<typeof useCharter>;

function seeded(): CharterState {
  return {
    children: [
      {
        id: "c1",
        name: "Sam",
        color: "#3B6FB2",
        dependantPubkey: null,
        policies: [{ id: "pa1", scope: { kind: "app", appId: "com.example.game", label: "Game" }, blocked: true }],
        devices: [{ id: "d1", label: "Phone", platform: "android", pairing: "paired", devicePubkey: PHONE, relays: ["wss://r.example"] }],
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

describe("removing an app rule", () => {
  let container: HTMLDivElement;
  let root: Root;

  async function flush(ms = 10) {
    await act(async () => {
      await vi.advanceTimersByTimeAsync(ms);
    });
  }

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
    await flush(50);
  });

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
    localStorage.clear();
    resetGuardianKeyCacheForTests();
    vi.useRealTimers();
  });

  async function removeAnswering(ok: boolean) {
    let done!: Promise<unknown>;
    act(() => {
      done = api.removePolicy("c1", "pa1");
    });
    await flush();
    expect(api.state.children[0].policies).toHaveLength(1); // nothing changes before the answer
    let out: unknown;
    await act(async () => {
      api.resolveSignature(ok);
      out = await done;
    });
    return out;
  }

  it("sends the device an empty app-rule set, then drops the row", async () => {
    const out = await removeAnswering(true);
    expect(out).toMatchObject({ outcome: "sent" });
    expect(relay.sent).toHaveLength(1);
    const u = unwrapClause(relay.sent[0], phoneSk, getPublicKey(guardianSk));
    expect(u.valid).toBe(true);
    expect(u.payload.kind).toBe("apprules");
    expect((u.payload.body as GrantAppRules).rules).toEqual([]);
    expect(api.state.children[0].policies).toEqual([]);
    expect(api.state.activity[0].summary).toBe("You removed controls for Game");
  });

  it("a cancel sends nothing and keeps the rule", async () => {
    expect(await removeAnswering(false)).toEqual({ outcome: "cancelled" });
    expect(relay.sent).toEqual([]);
    expect(api.state.children[0].policies).toHaveLength(1);
    expect(api.state.activity).toEqual([]);
  });
});
