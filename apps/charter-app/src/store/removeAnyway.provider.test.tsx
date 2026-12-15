// "Remove anyway": only for a device whose release did not go, only when
// asked for, and it says what that leaves behind.
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { createRoot, type Root } from "react-dom/client";
import { act } from "react";
import { CharterProvider, STORAGE_KEY, useCharter, type CharterState } from "./store";
import type { Device } from "../domain/types";

let api: ReturnType<typeof useCharter>;
function Probe() {
  api = useCharter();
  return null;
}

const dev = (id: string, label: string, pending?: Device["releasePending"]): Device => ({
  id,
  label,
  platform: "android",
  pairing: "paired",
  devicePubkey: id.repeat(64).slice(0, 64),
  ...(pending ? { releasePending: pending } : {}),
});

function seed(devices: Device[]) {
  const state: CharterState = {
    children: [{ id: "c1", name: "Sam", color: "#3B6FB2", dependantPubkey: null, policies: [], devices }],
    requests: [],
    activity: [],
    signer: { connected: false, kind: "none", autoSign: true },
  };
  localStorage.setItem(STORAGE_KEY, JSON.stringify(state));
}

describe("removeAnyway", () => {
  let container: HTMLDivElement;
  let root: Root;
  const mount = () => {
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
  };
  beforeEach(() => localStorage.clear());
  afterEach(() => {
    act(() => root.unmount());
    container.remove();
    localStorage.clear();
  });

  it("refuses a device whose release has not failed", () => {
    seed([dev("a", "Phone")]);
    mount();
    expect(() => api.removeAnyway("c1", "a")).toThrow();
    expect(api.state.children[0].devices).toHaveLength(1);
  });

  it("forgets a device whose removal could not be sent, and logs what that leaves", () => {
    seed([dev("a", "Phone", { action: "remove", error: "No signer.", at: 1 }), dev("b", "Tablet")]);
    mount();
    act(() => api.removeAnyway("c1", "a"));
    expect(api.state.children[0].devices.map((d) => d.id)).toEqual(["b"]);
    expect(api.state.activity[0].summary).toBe(
      "You removed Phone without releasing it. It stays locked to the last rules you sent and can no longer be changed from this app.",
    );
  });

  it("disconnects, keeping the device row, when the pending release was a disconnect", () => {
    seed([dev("a", "Phone", { action: "unpair", error: "No signer.", at: 1 })]);
    mount();
    act(() => api.removeAnyway("c1", "a"));
    const d = api.state.children[0].devices[0];
    expect(d.pairing).toBe("unpaired");
    expect(d.devicePubkey).toBeNull();
    expect(d.releasePending).toBeUndefined();
  });

  it("removes the child once the last device its removal waited on is forgotten", () => {
    seed([
      dev("a", "Phone", { action: "remove-child", error: "x", at: 1 }),
      dev("b", "Tablet", { action: "remove-child", error: "x", at: 1 }),
    ]);
    mount();
    act(() => api.removeAnyway("c1", "a"));
    expect(api.state.children).toHaveLength(1);
    act(() => api.removeAnyway("c1", "b"));
    expect(api.state.children).toHaveLength(0);
  });

  it("keeps the child while another device with a key was never released, and says why", () => {
    seed([dev("a", "Phone", { action: "remove-child", error: "x", at: 1 }), dev("b", "Tablet")]);
    mount();
    act(() => api.removeAnyway("c1", "a"));
    expect(api.state.children).toHaveLength(1);
    expect(api.state.children[0].devices.map((d) => d.id)).toEqual(["b"]);
    expect(api.state.activity[0].summary).toBe("Sam stays, because Tablet is still connected and was never released.");
  });

  it("keeps the child while another device has a different release waiting", () => {
    seed([
      dev("a", "Phone", { action: "remove-child", error: "x", at: 1 }),
      dev("b", "Tablet", { action: "unpair", error: "x", at: 1 }),
    ]);
    mount();
    act(() => api.removeAnyway("c1", "a"));
    expect(api.state.children).toHaveLength(1);
    expect(api.state.activity[0].summary).toBe("Sam stays, because Tablet has its own release waiting.");
  });

  it("removes the child and every unreleased device at once, only if none could still be released", () => {
    seed([dev("a", "Phone", { action: "remove-child", error: "x", at: 1 }), dev("b", "Tablet")]);
    mount();
    expect(() => api.removeAnyway("c1")).toThrow();
    expect(api.state.children).toHaveLength(1);
  });
});
