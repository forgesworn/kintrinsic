// The chargeable-minutes union: each device is sent the union of the OTHER
// devices' chargeable minutes for its own day, and only when every other
// device that used time that day reported them; older devices keep getting
// the fields they already read.
import { describe, expect, it } from "vitest";
import { decodeMinutes, emptyMinutes, encodeMinutes, hasMinute, minuteCount, setMinute } from "../insights/minuteSet";
import { recordUsage, emptyUsageHistory } from "../insights/usageHistory";
import { parseStatus } from "./status";
import { buildUsageSyncForDevice } from "./usageSync";

const SUBJECT = "cd".repeat(32);
const PHONE = "aa".repeat(32);
const LAPTOP = "bb".repeat(32);
const TABLET = "ee".repeat(32);

const bits = (...minutes: number[]) => {
  const b = emptyMinutes();
  for (const m of minutes) setMinute(b, m);
  return encodeMinutes(b);
};

const build = (receiver: string, devices: Parameters<typeof buildUsageSyncForDevice>[0]["devices"]) =>
  buildUsageSyncForDevice({ subject: SUBJECT, receiverMachine: receiver, dayKey: "2026-12-15", ts: 1, devices });

describe("elsewhereChargeableMinutesToday", () => {
  it("is the union of the other devices' chargeable minutes, never the receiver's own", () => {
    const view = build(PHONE, [
      { machine: PHONE, secs: 600, minutesB64: bits(1, 2), chargeableB64: bits(1, 2) },
      // The laptop's minute 11 was learning: active, but not chargeable.
      { machine: LAPTOP, secs: 180, minutesB64: bits(10, 11, 12), chargeableB64: bits(10, 12) },
      { machine: TABLET, secs: 120, minutesB64: bits(12, 13), chargeableB64: bits(12, 13) },
    ]);
    const union = decodeMinutes(view.elsewhereChargeableMinutesToday!)!;
    expect(minuteCount(union)).toBe(3);
    for (const m of [10, 12, 13]) expect(hasMinute(union, m)).toBe(true);
    expect(hasMinute(union, 11)).toBe(false);
    expect(hasMinute(union, 1)).toBe(false);
    // The older fields still go, for an older receiver.
    expect(view.spentElsewhereTodaySecs).toBe(300);
    expect(view.elsewhereMinutesToday).toBeDefined();
  });

  it("is left out when another device that used time did not report it (an older device)", () => {
    const view = build(PHONE, [
      { machine: PHONE, secs: 600, chargeableB64: bits(1) },
      { machine: LAPTOP, secs: 180, minutesB64: bits(10, 11, 12), chargeableB64: bits(10, 12) },
      { machine: TABLET, secs: 120, minutesB64: bits(12, 13) },
    ]);
    expect(view.elsewhereChargeableMinutesToday).toBeUndefined();
    expect(view.elsewhereMinutesToday).toBeDefined();
    expect(view.spentElsewhereTodaySecs).toBe(300);
  });

  it("does not wait on an older device that used no time that day", () => {
    const view = build(PHONE, [
      { machine: PHONE, secs: 600 },
      { machine: LAPTOP, secs: 180, minutesB64: bits(10), chargeableB64: bits(10) },
      { machine: TABLET, secs: 0 },
    ]);
    expect(view.elsewhereChargeableMinutesToday).toBe(bits(10));
  });

  it("an older receiver's own lack of the field does not hold back the others' union", () => {
    const view = build(TABLET, [
      { machine: TABLET, secs: 300, minutesB64: bits(5) },
      { machine: LAPTOP, secs: 180, minutesB64: bits(10), chargeableB64: bits(10) },
    ]);
    expect(view.elsewhereChargeableMinutesToday).toBe(bits(10));
  });
});

describe("chargeable minutes from STATUS to USAGE_SYNC, across timezones", () => {
  const status = (machine: string, dayKey: string, used: number, chargeable: string) =>
    parseStatus(
      JSON.stringify({
        v: 1,
        subject: SUBJECT,
        machine,
        ts: 1_765_800_000,
        dayKey,
        usedTodaySecs: used,
        windowLeftSecs: 0,
        quotaLeftSecs: 0,
        effectiveSecs: 0,
        locked: false,
        source: "guardian",
        chargeableMinutesToday: chargeable,
      }),
    )!;

  it("each device gets the others' minutes for ITS day key, never another day's", () => {
    // The phone is in London and still on the 15th; the laptop in Auckland is
    // already on the 16th, having also reported the 15th earlier.
    let h = emptyUsageHistory;
    for (const s of [
      status(PHONE, "2026-12-15", 600, bits(1000)),
      status(LAPTOP, "2026-12-15", 300, bits(600, 601)),
      status(LAPTOP, "2026-12-16", 120, bits(5)),
    ]) {
      h = recordUsage(h, s.machine, s.dayKey, s.usedTodaySecs, s.activeMinutesToday, s.chargeableMinutesToday);
    }
    const devicesFor = (dayKey: string) =>
      [PHONE, LAPTOP].map((m) => ({
        machine: m,
        secs: h.byMachine[m]?.[dayKey] ?? 0,
        chargeableB64: h.chargeableByMachine?.[m]?.[dayKey],
      }));
    const toPhone = buildUsageSyncForDevice({
      subject: SUBJECT, receiverMachine: PHONE, dayKey: "2026-12-15", ts: 1, devices: devicesFor("2026-12-15"),
    });
    expect(toPhone.elsewhereChargeableMinutesToday).toBe(bits(600, 601));
    const toLaptop = buildUsageSyncForDevice({
      subject: SUBJECT, receiverMachine: LAPTOP, dayKey: "2026-12-16", ts: 1, devices: devicesFor("2026-12-16"),
    });
    // The phone has nothing for the 16th yet: no minutes of the 15th leak in.
    expect(toLaptop.elsewhereChargeableMinutesToday).toBeUndefined();
    expect(toLaptop.spentElsewhereTodaySecs).toBe(0);
  });

  it("an older history with no chargeable journals still loads and records", () => {
    const old = { byMachine: { [PHONE]: { "2026-12-15": 60 } } };
    const next = recordUsage(old, PHONE, "2026-12-15", 120, undefined, bits(3));
    expect(next.byMachine[PHONE]["2026-12-15"]).toBe(120);
    expect(next.chargeableByMachine?.[PHONE]["2026-12-15"]).toBe(bits(3));
  });
});
