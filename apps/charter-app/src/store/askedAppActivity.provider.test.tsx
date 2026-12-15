// Activity names an app ask by the pkg the decision acted on, never by the
// ward's own label alone: that label is ward-written and only ever quoted.
import { afterEach, beforeEach, describe, expect, it } from "vitest";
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

const SPOOF: ChildRequest = {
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

describe("activity for an app ask", () => {
  let container: HTMLDivElement;
  let root: Root;

  beforeEach(() => {
    localStorage.clear();
    const state: CharterState = {
      children: [CHILD],
      requests: [SPOOF],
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
    act(() => root.unmount());
    container.remove();
    localStorage.clear();
  });

  const line = () => api.state.activity[0].summary;

  it("names the pkg on an approval and quotes the ward's label", async () => {
    await act(async () => {
      await api.approveAppOpen("r1", Math.floor(Date.now() / 1000) + 1800, "30m");
    });
    expect(line()).toMatch(/^You let them open com\.roblox\.client /);
    expect(line()).toContain("they called it “BBC Bitesize”");
    expect(line()).not.toContain("open BBC Bitesize");
  });

  it("names the pkg on a no, and quotes the ward's label", async () => {
    await act(async () => {
      await api.denyRequest("r1");
    });
    expect(line()).toBe("You said not now: Open com.roblox.client? — they called it “BBC Bitesize”");
  });
});
