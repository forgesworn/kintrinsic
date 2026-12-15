// A restore stages the household, then switches the key. If either does not
// land, the old key and household stay and persistence is unfrozen.
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createRoot, type Root } from "react-dom/client";
import { act } from "react";
import { generateSecretKey, getPublicKey, nip19 } from "nostr-tools";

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

import { CharterProvider, STORAGE_KEY, useCharter, type CharterState } from "./store";
import { guardianPubkeyHex, resetGuardianKeyCacheForTests } from "../signer/guardianKey";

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

describe("restoring a backup", () => {
  let container: HTMLDivElement;
  let root: Root;
  const stored = () => JSON.parse(localStorage.getItem(STORAGE_KEY)!) as CharterState;
  const restored = JSON.stringify(household("Restored"));

  beforeEach(async () => {
    localStorage.clear();
    resetGuardianKeyCacheForTests();
    localStorage.setItem(KEY_V1, nip19.nsecEncode(oldSk));
    localStorage.setItem(STORAGE_KEY, JSON.stringify(household("Current")));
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
      await new Promise((r) => setTimeout(r, 20));
    });
  });

  afterEach(() => {
    vi.restoreAllMocks();
    act(() => root.unmount());
    container.remove();
    localStorage.clear();
    resetGuardianKeyCacheForTests();
  });

  /** Make one storage key refuse writes, as a full quota would. */
  function failWrites(key: string) {
    const real = Storage.prototype.setItem;
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (this: Storage, k: string, v: string) {
      if (k === key) throw new DOMException("quota", "QuotaExceededError");
      return real.call(this, k, v);
    });
  }

  async function expectUnchangedAndUnfrozen() {
    expect(guardianPubkeyHex()).toBe(getPublicKey(oldSk));
    expect(localStorage.getItem(KEY_V1)).toBe(nip19.nsecEncode(oldSk));
    expect(stored().children[0].name).toBe("Current");
    vi.restoreAllMocks();
    // Persistence is not left frozen: the next change is written.
    await act(async () => api.editChild("c1", "Renamed", "#3B6FB2"));
    expect(stored().children[0].name).toBe("Renamed");
  }

  it("keeps the old key and household when the household cannot be written", async () => {
    failWrites(STORAGE_KEY);
    await expect(act(() => api.restoreGuardianKey(newSk, restored))).rejects.toThrow(/Nothing was changed/);
    await expectUnchangedAndUnfrozen();
  });

  it("keeps the old key and household when the key cannot be written", async () => {
    failWrites(KEY_V1);
    await expect(act(() => api.restoreGuardianKey(newSk, restored))).rejects.toThrow(/Nothing was changed/);
    await expectUnchangedAndUnfrozen();
  });

  it("refuses an unusable household before touching anything", async () => {
    await expect(act(() => api.restoreGuardianKey(newSk, "{}"))).rejects.toThrow(/not usable/);
    await expectUnchangedAndUnfrozen();
  });

  // Last: a restore that lands freezes persistence until the reload, which a
  // test never does.
  it("switches both when both land, and keeps the live state from writing over the restore", async () => {
    let pk = "";
    await act(async () => {
      pk = await api.restoreGuardianKey(newSk, restored);
    });
    expect(pk).toBe(getPublicKey(newSk));
    expect(stored().children[0].name).toBe("Restored");
    await act(async () => api.editChild("c1", "Renamed", "#3B6FB2"));
    expect(stored().children[0].name).toBe("Restored");
  });
});
