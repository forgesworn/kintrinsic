import { describe, expect, it } from "vitest";
import { emergencyButtonUnsure, lifelineSendable } from "./emergencyCall";
import type { DeviceStatus } from "../wire/status";
import type { Child, Device } from "./types";

const phone = (over: Partial<Device> = {}): Device => ({
  id: "p",
  label: "Sam's phone",
  platform: "android",
  pairing: "paired",
  devicePubkey: "b".repeat(64),
  ...over,
});
const child = (devices: Device[]): Child => ({
  id: "c1",
  name: "Sam",
  color: "#3B6FB2",
  dependantPubkey: null,
  devices,
  policies: [],
});
const MUM = { label: "Mum", number: "07700900000" };

describe("emergencyButtonUnsure", () => {
  it("names a paired phone not yet sent a lifeline that states the button", () => {
    expect(emergencyButtonUnsure(child([phone()]), undefined).map((d) => d.id)).toEqual(["p"]);
    expect(emergencyButtonUnsure(child([phone()]), { numbers: [MUM] }).map((d) => d.id)).toEqual(["p"]);
  });

  it("leaves out a phone that was sent one, a computer, an unpaired phone, and a button turned off", () => {
    expect(emergencyButtonUnsure(child([phone({ lifelineStated: true })]), { numbers: [MUM] })).toEqual([]);
    expect(
      emergencyButtonUnsure(child([phone({ platform: "linux" }), phone({ pairing: "unpaired" })]), undefined),
    ).toEqual([]);
    expect(
      emergencyButtonUnsure(child([phone()]), { numbers: [MUM], emergencyServices: false, emergencyServicesChosen: true }),
    ).toEqual([]);
  });

  it("leaves out a phone whose version has the button on by default", () => {
    const at = (appVersionCode?: number) => ({ ["b".repeat(64)]: { appVersionCode } as DeviceStatus });
    const unsure = (v?: number) => emergencyButtonUnsure(child([phone()]), undefined, at(v)).length;
    expect([unsure(undefined), unsure(57), unsure(58)]).toEqual([1, 1, 0]);
  });

  it("knows a lifeline is only sent with a number", () => {
    expect(lifelineSendable(undefined)).toBe(false);
    expect(lifelineSendable({ numbers: [{ label: " ", number: "" }] })).toBe(false);
    expect(lifelineSendable({ numbers: [MUM] })).toBe(true);
  });
});
