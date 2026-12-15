// Approving an app ask: once the hold that opens the app has landed, a failed
// answer is retried on its own, never with a second hold, and never a no.
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { MockSigner } from "../signer/mockSigner";
import { createRoot, type Root } from "react-dom/client";
import { act } from "react";
import { CharterProvider, STORAGE_KEY, useCharter, type CharterState } from "./store";
import type { Child, ChildRequest } from "../domain/types";

const MACHINE = "e".repeat(64);

const CHILD: Child = {
  id: "c1",
  name: "Robin",
  color: "#3B6FB2",
  dependantPubkey: null,
  devices: [{ id: "d1", label: "Laptop", platform: "linux", pairing: "paired", devicePubkey: MACHINE }],
  policies: [
    {
      id: "p1",
      scope: { kind: "device" },
      apps: { enabled: true, posture: "blocklist", blocked: ["com.roblox.client"], allowed: [] },
    } as Child["policies"][number],
  ],
};

const ASK: ChildRequest = {
  id: "r1",
  childId: "c1",
  requester: "device",
  deviceId: "d1",
  kind: "app.open",
  appId: "com.roblox.client",
  appLabel: "BBC Bitesize",
  createdAt: Date.now() - 60_000,
  title: "Laptop asks to open com.roblox.client",
  status: "pending",
  reqId: "a".repeat(64),
  nonce: "b".repeat(64),
  machine: MACHINE,
  subject: "c".repeat(64),
};

let api: ReturnType<typeof useCharter>;
function Probe() {
  api = useCharter();
  return null;
}

describe("an app approval whose answer fails after the hold landed", () => {
  let container: HTMLDivElement;
  let root: Root;

  beforeEach(() => {
    localStorage.clear();
    const state: CharterState = {
      children: [CHILD],
      requests: [ASK],
      activity: [],
      signer: { connected: true, kind: "none", autoSign: true },
    };
    localStorage.setItem(STORAGE_KEY, JSON.stringify(state));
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
  });

  afterEach(() => {
    vi.restoreAllMocks();
    act(() => root.unmount());
    container.remove();
    localStorage.clear();
  });

  const req = () => api.state.requests.find((r) => r.id === "r1")!;

  it("records the permission, keeps the ask pending, and retries only the answer", async () => {
    const clause = vi.spyOn(MockSigner.prototype, "signClause");
    const decision = vi
      .spyOn(MockSigner.prototype, "signDecision")
      .mockRejectedValueOnce(new Error("relays unreachable"));
    const until = Math.floor(Date.now() / 1000) + 1800;

    let err: unknown;
    await act(async () => {
      await api.approveAppOpen("r1", until, "30m").catch((e) => (err = e));
    });
    expect(String(err)).toContain("They can open it now");
    expect(clause).toHaveBeenCalledTimes(1);
    expect(req().status).toBe("pending");
    expect(req().appOpenGranted).toMatchObject({ untilUnix: until, window: "30m" });
    expect(api.state.activity.map((a) => a.summary).join("\n")).not.toContain("You let them open");

    // A no now would be untrue: the app is already open.
    let denyErr: unknown;
    await act(async () => {
      await api.denyRequest("r1").catch((e) => (denyErr = e));
    });
    expect(denyErr).toBeInstanceOf(Error);
    expect(req().status).toBe("pending");

    // The retry sends the answer for the landed window, and no second hold,
    // whatever window the caller passes.
    await act(async () => {
      await api.approveAppOpen("r1", until + 7200, "1h");
    });
    expect(clause).toHaveBeenCalledTimes(1);
    expect(decision).toHaveBeenCalledTimes(2);
    expect(req().status).toBe("approved");
    expect(api.state.activity[0].summary).toMatch(/^You let them open com\.roblox\.client for 30 minutes/);
  });

  it("the landed permission survives a reload", async () => {
    vi.spyOn(MockSigner.prototype, "signDecision").mockRejectedValueOnce(new Error("down"));
    await act(async () => {
      await api.approveAppOpen("r1", Math.floor(Date.now() / 1000) + 1800, "30m").catch(() => {});
    });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 0));
    });
    const saved = JSON.parse(localStorage.getItem(STORAGE_KEY)!) as CharterState;
    expect(saved.requests.find((r) => r.id === "r1")?.appOpenGranted?.window).toBe("30m");
  });
});
