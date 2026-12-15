import { describe, expect, it } from "vitest";
import { askedApp, askedAppText, wardLabelNote } from "./askedApp";
import type { Child } from "./types";

const MACHINE = "a".repeat(64);
const CHILD: Child = {
  id: "c1",
  name: "Sam",
  color: "#3B6FB2",
  dependantPubkey: null,
  devices: [{ id: "d1", label: "Laptop", platform: "linux", pairing: "paired", devicePubkey: MACHINE }],
  policies: [{ id: "p1", scope: { kind: "device" } }],
};

describe("askedApp", () => {
  it("strips invisible format characters from the ward's label", () => {
    const a = askedApp({ appId: "com.roblox.client", appLabel: "\u202EBBC\u200B Bitesize\u202C" }, CHILD, {})!;
    expect(a.wardLabel).toBe("BBC Bitesize");
  });

  it("names a pkg nothing here knows by the pkg, and quotes the ward's label", () => {
    const a = askedApp({ appId: "com.roblox.client", appLabel: "BBC Bitesize", deviceId: "d1" }, CHILD, {})!;
    expect(a).toEqual({ name: "com.roblox.client", pkg: "com.roblox.client", showPkg: false, wardLabel: "BBC Bitesize" });
    expect(askedAppText(a) + wardLabelNote(a)).toBe("com.roblox.client — they called it “BBC Bitesize”");
  });

  it("names it from the device's own inventory, showing the pkg too", () => {
    const status = { [MACHINE]: { apps: [{ pkg: "com.roblox.client", label: "Roblox" }] } } as never;
    const a = askedApp({ appId: "com.roblox.client", appLabel: "BBC Bitesize", deviceId: "d1" }, CHILD, status)!;
    expect(askedAppText(a)).toBe("Roblox (com.roblox.client)");
    expect(a.wardLabel).toBe("BBC Bitesize");
  });

  it("skips a ward-writable inventory entry", () => {
    const status = { [MACHINE]: { apps: [{ pkg: "/opt/games/x", label: "Homework", userInstalled: true }] } } as never;
    expect(askedApp({ appId: "/opt/games/x", deviceId: "d1" }, CHILD, status)!.name).toBe("/opt/games/x");
  });

  it("has no ward label to quote when it matches the name", () => {
    const a = askedApp({ appId: "com.roblox.client", appLabel: "com.roblox.client" }, CHILD, {})!;
    expect(a.wardLabel).toBeUndefined();
    expect(wardLabelNote(a)).toBe("");
  });

  it("never shows a raw cmdline: needle as the pkg", () => {
    const a = askedApp({ appId: "cmdline:net.minecraft.client.main.Main" }, CHILD, {})!;
    expect(a.name).toBe("Minecraft");
    expect(a.showPkg).toBe(false);
  });
});
