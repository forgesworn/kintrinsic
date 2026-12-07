import { nip19 } from "nostr-tools";

// Keys are stored as hex, but a key shown to a person is always an npub
// (NIP-19), in full or shortened: never hex.

/** The npub for a 64-hex pubkey, or null when it is not a real key. */
export function npubOf(hex: string | null | undefined): string | null {
  return typeof hex === "string" && /^[0-9a-f]{64}$/.test(hex) ? nip19.npubEncode(hex) : null;
}

/** A shortened npub (`npub1abcdefg…wxyz1234`) for prompts and banners. A value
 *  that is not a real key is passed through unchanged. */
export function shortNpub(hex: string): string {
  const npub = npubOf(hex);
  return npub ? `${npub.slice(0, 12)}…${npub.slice(-8)}` : hex;
}
