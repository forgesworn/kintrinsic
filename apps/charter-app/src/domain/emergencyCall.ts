// The lock screen's emergency call button. The ward's device shows it unless a
// lifeline says `emergencyServices: false`, so a family that never chose has
// it on.
import type { DeviceStatus } from "../wire/status";
import type { Child, Device, Lifeline } from "./types";

/** The first Android versionCode (0.8.2) that shows the button unless told not to. */
export const EMERGENCY_BUTTON_DEFAULT_ON_VERSION = 58;

/**
 * Whether the emergency call button is on for this stored lifeline. Only an
 * off chosen in this version counts: earlier versions stored `false` as their
 * default and never sent it, so that `false` was never a choice and no device
 * ever acted on it.
 */
export function emergencyCallOn(l: Lifeline | undefined): boolean {
  return !(l?.emergencyServices === false && l.emergencyServicesChosen === true);
}

/**
 * The paired phones that may not show the emergency call button although it
 * is on here: none has yet been sent a lifeline that says so, and a phone on
 * an older Kintrinsic reads a lifeline without the flag (or none at all) as
 * off. No device confirms which lifeline it holds, so a sent one is the
 * best this app knows. A phone that reports a version with the button on by
 * default is never in doubt.
 */
export function emergencyButtonUnsure(
  child: Child,
  lifeline: Lifeline | undefined,
  deviceStatus: Record<string, DeviceStatus> = {},
): Device[] {
  if (!emergencyCallOn(lifeline)) return [];
  return child.devices.filter(
    (d) =>
      d.platform === "android" &&
      d.pairing === "paired" &&
      !!d.devicePubkey &&
      /^[0-9a-f]{64}$/.test(d.devicePubkey) &&
      !d.lifelineStated &&
      (deviceStatus[d.devicePubkey]?.appVersionCode ?? 0) < EMERGENCY_BUTTON_DEFAULT_ON_VERSION,
  );
}

/** A lifeline clause is only sent with at least one number. */
export function lifelineSendable(lifeline: Lifeline | undefined): boolean {
  return (lifeline?.numbers ?? []).some((n) => n.label.trim() && n.number.trim());
}
