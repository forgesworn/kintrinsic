import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { getPublicKey, nip19 } from "nostr-tools";
import type { Child, Device } from "../domain/types";

const guardian = vi.hoisted(() => ({ load: { kind: "absent" } as { kind: string; key?: Uint8Array } }));
vi.mock("../signer/guardianKey", () => ({ readGuardianKey: () => guardian.load }));

import DeviceKey, { RelayAllowlistCopy } from "./DeviceKey";
import { allowlistNpubs, deviceNpub } from "./deviceKeys";

// A fixed secret, so the guardian's npub is known in advance.
const GUARDIAN_SK = new Uint8Array(32).fill(7);
const GUARDIAN_HEX = getPublicKey(GUARDIAN_SK);
// A known device key and its published NIP-19 form (the NIP-19 spec example).
const DEVICE_HEX = "3bf0c63fcb93463407af97a5e5ee64fa883d107ef9e558472c4eb9aaaefa459d";
const DEVICE_NPUB = "npub180cvv07tjdrrgpa0j7j7tmnyl2yr6yr7l8j4s3evf6u64th6gkwsyjh6w6";
const KEY2 = "b".repeat(64);

const device = (over: Partial<Device> = {}): Device => ({
  id: "d1",
  label: "Sam's phone",
  platform: "android",
  pairing: "paired",
  devicePubkey: DEVICE_HEX,
  pairedAt: Date.UTC(2026, 10, 3, 12),
  ...over,
});
const sam = (devices: Device[]): Child => ({
  id: "c1",
  name: "Sam",
  color: "#3B6FB2",
  dependantPubkey: null,
  devices,
  policies: [],
});

/** Every value must be an npub that decodes back to the given hex. */
function expectNpubOf(value: string, hex: string) {
  expect(value.startsWith("npub1")).toBe(true);
  const decoded = nip19.decode(value);
  expect(decoded.type).toBe("npub");
  expect(decoded.data).toBe(hex);
}

describe("deviceNpub / allowlistNpubs", () => {
  it("encodes a device key exactly as nip19.npubEncode does", () => {
    const npub = deviceNpub(device())!;
    expect(npub).toBe(DEVICE_NPUB);
    expect(npub).toBe(nip19.npubEncode(DEVICE_HEX));
    expectNpubOf(npub, DEVICE_HEX);
  });

  it("gives no key for a missing, mock or malformed devicePubkey", () => {
    for (const bad of [undefined, null, "", "mockpub_seed", "A".repeat(64), "a".repeat(63), `${"a".repeat(64)}0`]) {
      expect(deviceNpub(device({ devicePubkey: bad }))).toBeNull();
    }
  });

  it("puts the guardian first, skips devices without a real key or not paired, and drops duplicates", () => {
    const list = allowlistNpubs(GUARDIAN_HEX, [
      sam([
        device(),
        device({ id: "d2", devicePubkey: "mockpub_seed" }),
        device({ id: "d3", devicePubkey: null }),
        device({ id: "d4", devicePubkey: KEY2, pairing: "unpaired" }),
        device({ id: "d5", devicePubkey: DEVICE_HEX }),
        device({ id: "d6", devicePubkey: GUARDIAN_HEX }),
      ]),
    ]);
    expect(list).toHaveLength(2);
    expectNpubOf(list[0], GUARDIAN_HEX);
    expectNpubOf(list[1], DEVICE_HEX);
  });

  it("lists devices alone when the guardian key is not held here", () => {
    const list = allowlistNpubs(null, [sam([device(), device({ id: "d2", devicePubkey: KEY2 })])]);
    expect(list.map((n) => nip19.decode(n).data)).toEqual([DEVICE_HEX, KEY2]);
  });
});

describe("device key UI", () => {
  let container: HTMLDivElement;
  let root: Root;
  let writeText: ReturnType<typeof vi.fn>;

  beforeEach(() => {
    writeText = vi.fn(async () => undefined);
    Object.defineProperty(navigator, "clipboard", { value: { writeText }, configurable: true });
    guardian.load = { kind: "ok", key: GUARDIAN_SK };
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
  });
  afterEach(() => {
    act(() => root.unmount());
    container.remove();
  });

  const render = (el: React.ReactElement) => act(() => root.render(el));
  const button = (text: string) => [...container.querySelectorAll("button")].find((b) => b.textContent === text);

  it("shows the npub, never hex, and copies the same npub", async () => {
    render(<DeviceKey device={device()} />);
    const shown = container.querySelector("code")!.textContent!;
    expectNpubOf(shown, DEVICE_HEX);
    expect(container.textContent).not.toContain(DEVICE_HEX);
    expect(container.textContent).toContain("public key, safe to share");
    expect(container.textContent).toMatch(/Paired .*2026.*paired again/);
    await act(async () => button("Copy key")!.click());
    expect(writeText).toHaveBeenCalledWith(DEVICE_NPUB);
    expect(button("Copied")).toBeDefined();
  });

  it.each([undefined, null, "mockpub_seed", "xyz"])("shows the fallback and no Copy button for key %s", (bad) => {
    render(<DeviceKey device={device({ devicePubkey: bad })} />);
    expect(container.textContent).toContain(
      "Key not known yet: pair this device again or read it on the device (About screen)",
    );
    expect(container.querySelector("code")).toBeNull();
    expect(container.querySelectorAll("button")).toHaveLength(0);
    expect(container.textContent).not.toContain("npub1");
    if (bad) expect(container.textContent).not.toContain(bad);
  });

  it("copies the guardian then each keyed device, one npub per line, with a count", async () => {
    const child = sam([device(), device({ id: "d2", devicePubkey: "mockpub_x" }), device({ id: "d3", devicePubkey: KEY2 })]);
    render(<RelayAllowlistCopy child={child} signer={{ kind: "local" }} />);
    await act(async () => button("Copy keys for a relay allowlist")!.click());
    const lines = (writeText.mock.calls[0][0] as string).split("\n");
    expect(lines).toHaveLength(3);
    expectNpubOf(lines[0], GUARDIAN_HEX);
    expectNpubOf(lines[1], DEVICE_HEX);
    expectNpubOf(lines[2], KEY2);
    expect(container.textContent).toContain("3 keys copied");
  });

  it("leaves the guardian out when a remote signer holds the key, and says so", async () => {
    render(<RelayAllowlistCopy child={sam([device()])} signer={{ kind: "signet" }} />);
    expect(container.textContent).toContain("add it to the list yourself");
    await act(async () => button("Copy keys for a relay allowlist")!.click());
    expect(writeText).toHaveBeenCalledWith(DEVICE_NPUB);
    expect(container.textContent).toContain("1 key copied");
  });
});
