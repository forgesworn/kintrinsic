// Rule saves for one child run one at a time, each composed from the state the
// one before it left, and each lands as a patch: two overlapping saves never
// undo each other, on the device or in this app.
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createRoot, type Root } from "react-dom/client";
import { act } from "react";
import type { Policy } from "../domain/types";

type Pending = { childId: string; policy: Policy; resolve: () => void };
const fake = vi.hoisted(() => ({
  calls: [] as Pending[],
  childPolicies: undefined as undefined | ((childId: string) => Policy[]),
  seenApps: [] as string[][],
}));

vi.mock("../signer/selectSigner", () => ({
  selectSigner: (_state: unknown, deps: { childPolicies: (id: string) => Policy[] }) => {
    fake.childPolicies = deps.childPolicies;
    return {
      status: () => ({ connected: true, kind: "local", autoSign: true }),
      connect: async () => {},
      disconnect: async () => {},
      setAutoSign: async () => {},
      signClause: (childId: string, policy: Policy) =>
        new Promise((resolve) => {
          // What the aggregate app-rules clause would be built from right now.
          fake.seenApps.push(
            fake.childPolicies!(childId)
              .filter((p) => p.scope.kind === "app" && p.blocked)
              .map((p) => p.id),
          );
          fake.calls.push({ childId, policy, resolve: () => resolve({ ok: true }) });
        }),
    };
  },
}));

import { CharterProvider, STORAGE_KEY, useCharter, type CharterState } from "./store";

let api: ReturnType<typeof useCharter>;
function Probe() {
  api = useCharter();
  return null;
}

const OLD_SCHEDULE = { tz: "UTC", weekly: { mon: [{ start: "16:00", end: "18:00" }] } };
const NEW_SCHEDULE = { tz: "UTC", weekly: { tue: [{ start: "09:00", end: "10:00" }] } };
const NEW_BUDGET = { tz: "UTC", dailyMinutes: 45 };

function seeded(): CharterState {
  return {
    children: [
      {
        id: "c1",
        name: "Sam",
        color: "#3B6FB2",
        dependantPubkey: null,
        devices: [{ id: "d1", label: "Laptop", platform: "linux", pairing: "paired", devicePubkey: "a".repeat(64) }],
        policies: [
          { id: "p1", scope: { kind: "device" }, schedule: OLD_SCHEDULE, budget: { tz: "UTC", dailyMinutes: 90 } },
          { id: "a1", scope: { kind: "app", appId: "com.example.one", label: "One" } },
          { id: "a2", scope: { kind: "app", appId: "com.example.two", label: "Two" } },
        ],
      },
    ],
    requests: [],
    activity: [],
    signer: { connected: true, kind: "local", autoSign: true },
  };
}

describe("overlapping rule saves for one child", () => {
  let container: HTMLDivElement;
  let root: Root;

  beforeEach(() => {
    fake.calls = [];
    fake.seenApps = [];
    localStorage.clear();
    localStorage.setItem(STORAGE_KEY, JSON.stringify(seeded()));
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

  const flush = () => act(async () => {});
  const policy = (id: string) => api.state.children[0].policies.find((p) => p.id === id)!;

  it("a second save waits for the first, and neither undoes the other", async () => {
    let first!: Promise<unknown>;
    let second!: Promise<unknown>;
    act(() => {
      first = api.savePolicy("c1", "p1", { schedule: NEW_SCHEDULE });
      second = api.savePolicy("c1", "p1", { budget: NEW_BUDGET });
    });
    await flush();
    expect(fake.calls).toHaveLength(1); // the second has not started
    await act(async () => {
      fake.calls[0].resolve();
      await first;
    });
    await flush();
    expect(fake.calls).toHaveLength(2);
    await act(async () => {
      fake.calls[1].resolve();
      await second;
    });
    expect(policy("p1").schedule).toEqual(NEW_SCHEDULE);
    expect(policy("p1").budget).toEqual(NEW_BUDGET);
  });

  // A save composed from an older copy of the per-device overrides changes
  // only the controls it signs: an override landed meanwhile stays.
  it("a save's per-device overrides are laid over the latest, control by control", async () => {
    const appsOverride = { enabled: true, posture: "blocklist" as const, blocked: ["com.example.game"], allowed: [] };
    let first!: Promise<unknown>;
    let second!: Promise<unknown>;
    act(() => {
      first = api.savePolicy("c1", "p1", { apps: appsOverride, deviceOverrides: { d1: { apps: appsOverride } } });
      // Composed before the first landed: its copy has no overrides at all.
      second = api.savePolicy("c1", "p1", { budget: NEW_BUDGET, deviceOverrides: {} });
    });
    await flush();
    await act(async () => {
      fake.calls[0].resolve();
      await first;
    });
    await flush();
    await act(async () => {
      fake.calls[1].resolve();
      await second;
    });
    expect(policy("p1").budget).toEqual(NEW_BUDGET);
    expect(policy("p1").deviceOverrides).toEqual({ d1: { apps: appsOverride } });
  });

  // A phone on an older Kintrinsic shows the emergency call button only once
  // it has a lifeline that states it: a sent lifeline is recorded per device.
  it("records a sent lifeline on each device it went to, and nothing for other saves", async () => {
    let p!: Promise<unknown>;
    act(() => {
      p = api.savePolicy("c1", "p1", { budget: NEW_BUDGET });
    });
    await flush();
    await act(async () => {
      fake.calls[0].resolve();
      await p;
    });
    expect(api.state.children[0].devices[0].lifelineStated).toBeUndefined();
    act(() => {
      p = api.savePolicy("c1", "p1", { lifeline: { numbers: [{ label: "Mum", number: "07700900000" }] } });
    });
    await flush();
    await act(async () => {
      fake.calls[1].resolve();
      await p;
    });
    expect(api.state.children[0].devices[0].lifelineStated).toBe(true);
  });

  it("schedule and budget saves sign the other dimension as the earlier save left it", async () => {
    act(() => {
      void api.setSchedule("c1", "p1", NEW_SCHEDULE);
      void api.setBudget("c1", "p1", NEW_BUDGET);
    });
    await flush();
    await act(async () => fake.calls[0].resolve());
    await flush();
    expect(fake.calls[1].policy.schedule).toEqual(NEW_SCHEDULE);
    await act(async () => fake.calls[1].resolve());
    await flush();
    expect(policy("p1").schedule).toEqual(NEW_SCHEDULE);
    expect(policy("p1").budget).toEqual(NEW_BUDGET);
  });

  it("an app rule saved while another is in flight is built with it", async () => {
    act(() => {
      void api.saveAppRule("c1", "a1", { blocked: true });
      void api.saveAppRule("c1", "a2", { blocked: true });
    });
    await flush();
    await act(async () => fake.calls[0].resolve());
    await flush();
    // The second save's aggregate set already holds the first block.
    expect(fake.seenApps[1]).toContain("a1");
    await act(async () => fake.calls[1].resolve());
    await flush();
    expect(policy("a1").blocked).toBe(true);
    expect(policy("a2").blocked).toBe(true);
  });
});
