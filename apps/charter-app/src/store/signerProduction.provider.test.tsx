// A production build has no mock signer. With no usable signer, nothing may be
// recorded as sent, a saved Signet or Heartwood choice never boots as
// connected, and the Signet link survives an auto-sign change.
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createRoot, type Root } from "react-dom/client";
import { act } from "react";

vi.mock("nostr-tools", async (importOriginal) => {
  const real = await importOriginal<typeof import("nostr-tools")>();
  class FakePool {
    async querySync(): Promise<never[]> {
      return [];
    }
    publish(): Promise<string>[] {
      return [];
    }
    subscribeMany() {
      return { close() {} };
    }
    close(): void {}
  }
  return { ...real, SimplePool: FakePool };
});

import { CharterProvider, STORAGE_KEY, useCharter, type CharterState } from "./store";
import type { SignerState } from "../domain/types";

const MACHINE = "ab".repeat(32);
const BUNKER = "bunker://" + "cd".repeat(32) + "?relay=wss://r.example";
let api: ReturnType<typeof useCharter>;

function seeded(signer: SignerState): CharterState {
  return {
    children: [
      {
        id: "c1",
        name: "Robin",
        color: "#3B6FB2",
        dependantPubkey: null,
        policies: [{ id: "p1", scope: { kind: "device" } }],
        devices: [
          { id: "d1", label: "Phone", platform: "android", pairing: "paired", devicePubkey: MACHINE, relays: ["wss://r.example"] },
        ],
      },
    ],
    requests: [],
    activity: [],
    signer,
  };
}

function Probe() {
  api = useCharter();
  return null;
}

describe("signer in a production build", () => {
  let container: HTMLDivElement;
  let root: Root;

  beforeEach(() => {
    vi.stubEnv("PROD", true);
    vi.stubEnv("DEV", false);
    vi.stubEnv("MODE", "production");
    localStorage.clear();
  });

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
    localStorage.clear();
    vi.unstubAllEnvs();
  });

  function mount(signer: SignerState) {
    localStorage.setItem(STORAGE_KEY, JSON.stringify(seeded(signer)));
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

  const stored = () => JSON.parse(localStorage.getItem(STORAGE_KEY)!) as CharterState;

  it("boots a saved Heartwood choice as disconnected, with a prompt to connect again", () => {
    mount({ connected: true, kind: "heartwood", autoSign: true, label: "Heartwood" });
    expect(api.state.signer).toMatchObject({ connected: false, kind: "none", reconnect: "heartwood" });
  });

  it("boots a saved Signet choice without its link as disconnected", () => {
    mount({ connected: true, kind: "signet", autoSign: false });
    expect(api.state.signer).toMatchObject({ connected: false, kind: "none", reconnect: "signet" });
  });

  it("never records a rule as sent with no usable signer", async () => {
    mount({ connected: true, kind: "heartwood", autoSign: true });
    await act(async () => {
      await api.setBudget("c1", "p1", { tz: "UTC", dailyMinutes: 30 });
    });
    const line = api.state.activity[0];
    expect(line.summary).toMatch(/not sent yet/);
  });

  it("refuses to connect Heartwood after approval is turned off", async () => {
    mount({ connected: false, kind: "none", autoSign: true });
    let failure: unknown = null;
    await act(async () => {
      await api.connectSigner("heartwood").catch((e: unknown) => {
        failure = e;
      });
    });
    expect(failure).toBeInstanceOf(Error);
    expect(api.state.signer.connected).toBe(false);
    await act(async () => {
      await api.setBudget("c1", "p1", { tz: "UTC", dailyMinutes: 30 });
    });
    expect(api.state.activity[0].summary).toMatch(/not sent yet/);
  });

  it("keeps the Signet link through an auto-sign change and a reload", async () => {
    mount({ connected: true, kind: "signet", autoSign: false, bunkerUri: BUNKER });
    expect(api.state.signer).toMatchObject({ connected: false, bunkerUri: BUNKER, reconnect: "signet" });
    await act(async () => {
      await api.setAutoSign(true);
    });
    expect(stored().signer).toMatchObject({ autoSign: true, bunkerUri: BUNKER });
  });
});
