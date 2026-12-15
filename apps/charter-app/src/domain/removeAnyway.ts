// What "Remove anyway" on one device does to the child it belongs to.
//
// A child's removal that could not be sent leaves each unreleased device
// marked. Forgetting one of them removes the child too only when no other
// device with a key is left: a phone paired since, or one with a different
// release waiting, still follows the child's rules and must not be dropped
// with them.

import type { Child } from "./types";

export interface RemoveAnywayPlan {
  /** The child goes with this device. */
  childGoes: boolean;
  /** Why the child stays, naming each device that keeps them; undefined when
   *  the child goes or this removal was never the child's. */
  staysNote?: string;
}

function remainingReason(d: Child["devices"][number]): string {
  if (d.releasePending?.action === "remove-child") return `${d.label}’s release did not go either`;
  if (d.releasePending) return `${d.label} has its own release waiting`;
  return `${d.label} is still connected and was never released`;
}

function joinAnd(parts: string[]): string {
  return parts.length <= 1 ? (parts[0] ?? "") : `${parts.slice(0, -1).join(", ")} and ${parts[parts.length - 1]}`;
}

export function removeAnywayPlan(child: Child, deviceId: string): RemoveAnywayPlan {
  const device = child.devices.find((d) => d.id === deviceId);
  if (device?.releasePending?.action !== "remove-child") return { childGoes: false };
  const others = child.devices.filter((d) => d.id !== deviceId && !!d.devicePubkey);
  if (others.length === 0) return { childGoes: true };
  return {
    childGoes: false,
    staysNote: `${child.name} stays, because ${joinAnd(others.map(remainingReason))}.`,
  };
}
