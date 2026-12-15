// The lock screen's emergency call button. The ward's device shows it unless a
// lifeline says `emergencyServices: false`, so a family that never chose has
// it on.
import type { Lifeline } from "./types";

/**
 * Whether the emergency call button is on for this stored lifeline. Only an
 * off chosen in this version counts: earlier versions stored `false` as their
 * default and never sent it, so that `false` was never a choice and no device
 * ever acted on it.
 */
export function emergencyCallOn(l: Lifeline | undefined): boolean {
  return !(l?.emergencyServices === false && l.emergencyServicesChosen === true);
}
