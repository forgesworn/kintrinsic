// A failed restore puts persistence back as it was: frozen stays frozen, so
// the live state can never write an empty household over the only copy.
// The tests run in order and share the module's freeze.
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createRoot, type Root } from "react-dom/client";
import { act } from "react";
import { generateSecretKey, nip19 } from "nostr-tools";

vi.mock("nostr-tools", async (importOriginal) => {
  const real = await importOriginal<typeof import("nostr-tools")>();
  class FakePool {
    async querySync(): Promise<never[]> {
      return [];
    }
    publish(): Promise<string>[] {
      return [];
    }
    close(): void {}
  }
  return { ...real, SimplePool: FakePool };
});

import { BROKEN_STATE_KEY, CharterProvider, STORAGE_KEY, useCharter, type CharterState } from "./store";
import { resetGuardianKeyCacheForTests } from "../signer/guardianKey";

const KEY_V1 = "charter.guardian.key.v1";
const oldSk = generateSecretKey();
const newSk = generateSecretKey();
let api: ReturnType<typeof useCharter>;

function household(name: string): CharterState {
  return {
    children: [{ id: "c1", name, color: "#3B6FB2", dependantPubkey: null, policies: [], devices: [] }],
    requests: [],
    activity: [],
    signer: { connected: false, kind: "local", autoSign: true },
  };
}

function Probe() {
  api = useCharter();
  return null;
}

describe("a failed restore and the persistence freeze", () => {
  let container: HTMLDivElement;
  let root: Root;
  const restored = JSON.stringify(household("Restored"));

  function mount() {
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
  }
  async function settle() {
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20));
    });
  }

  beforeEach(() => {
    localStorage.clear();
    resetGuardianKeyCacheForTests();
    localStorage.setItem(KEY_V1, nip19.nsecEncode(oldSk));
  });

  afterEach(() => {
    vi.restoreAllMocks();
    act(() => root.unmount());
    container.remove();
    localStorage.clear();
    resetGuardianKeyCacheForTests();
  });

  /** Make some storage keys refuse writes, as a full quota would. */
  function failWrites(...keys: string[]) {
    const real = Storage.prototype.setItem;
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (this: Storage, k: string, v: string) {
      if (keys.includes(k)) throw new DOMException("quota", "QuotaExceededError");
      return real.call(this, k, v);
    });
  }

  it("keeps the freeze loading set when unreadable data could not be put aside", async () => {
    const damaged = "{not json";
    localStorage.setItem(STORAGE_KEY, damaged);
    failWrites(BROKEN_STATE_KEY, STORAGE_KEY);
    mount();
    await settle();
    await expect(act(() => api.restoreGuardianKey(newSk, restored))).rejects.toThrow(/Nothing was changed/);
    vi.restoreAllMocks();
    await act(async () => {
      api.addChild("Someone");
    });
    await settle();
    expect(localStorage.getItem(STORAGE_KEY)).toBe(damaged);
  });

  it("keeps the first restore frozen when a second one fails before the reload", async () => {
    localStorage.setItem(STORAGE_KEY, JSON.stringify(household("Current")));
    mount();
    await settle();
    await act(async () => {
      await api.restoreGuardianKey(newSk, restored);
    });
    failWrites(STORAGE_KEY);
    await expect(
      act(() => api.restoreGuardianKey(generateSecretKey(), JSON.stringify(household("Second")))),
    ).rejects.toThrow(/Nothing was changed/);
    vi.restoreAllMocks();
    await act(async () => api.editChild("c1", "Renamed", "#3B6FB2"));
    await settle();
    expect((JSON.parse(localStorage.getItem(STORAGE_KEY)!) as CharterState).children[0].name).toBe("Restored");
  });
});
