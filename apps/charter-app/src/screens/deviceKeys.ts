import { nip19 } from "nostr-tools";
import type { Child, Device } from "../domain/types";
import { isValidDevicePubkey } from "./offlineUnlock";

// Every key here leaves as an npub (NIP-19), never hex: keys are stored as hex
// and converted only at display and copy time.

/** The device's npub, or null when its stored key is not a real 64-hex key
 *  (never paired, half set up, or a demo `mockpub_…` device). */
export function deviceNpub(device: Pick<Device, "devicePubkey">): string | null {
  return isValidDevicePubkey(device.devicePubkey) ? nip19.npubEncode(device.devicePubkey) : null;
}

/**
 * The plain npubs for a relay allowlist, one per line with no labels: the
 * guardian first (when known), then each paired device of the given wards that
 * has a real key. Duplicates are dropped, keeping the first.
 */
export function allowlistNpubs(guardianHex: string | null, children: Pick<Child, "devices">[]): string[] {
  const hexes: string[] = [];
  if (isValidDevicePubkey(guardianHex)) hexes.push(guardianHex);
  for (const child of children) {
    for (const d of child.devices) {
      if (d.pairing === "paired" && isValidDevicePubkey(d.devicePubkey)) hexes.push(d.devicePubkey);
    }
  }
  return [...new Set(hexes)].map((hex) => nip19.npubEncode(hex));
}
