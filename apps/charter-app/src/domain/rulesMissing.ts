// A paired device that says it holds no guardian clause while this app holds
// rules for its ward. A device paired after the rules were saved was never
// sent them; it shows as connected while nothing is enforced.

import type { Child, Device, Policy } from "./types";
import type { DeviceStatus } from "../wire/status";

/** Whether a policy carries anything a device enforces. */
function enforceable(p: Policy): boolean {
  if (p.scope.kind === "app") return true;
  return !!(
    p.schedule ||
    p.budget ||
    p.buckets ||
    (p.times && p.times.length > 0) ||
    p.apps?.enabled ||
    p.web ||
    p.learning ||
    p.connections ||
    p.tethering ||
    p.blocked
  );
}

/** True when the child has rules and this paired device reports none. */
export function rulesMissingOnDevice(child: Child, device: Device, status: DeviceStatus | undefined): boolean {
  if (device.pairing !== "paired" || status?.source !== "unconstrained") return false;
  return child.policies.some(enforceable);
}
