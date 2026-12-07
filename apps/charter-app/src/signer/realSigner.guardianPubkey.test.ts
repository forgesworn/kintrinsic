import { describe, expect, it } from "vitest";
import { generateSecretKey, getPublicKey, nip19 } from "nostr-tools";
import type { GuardianOps } from "../wire/giftwrap";
import type { SignerKind } from "../domain/types";
import { RealSigner } from "./realSigner";
import { allowlistNpubs } from "../screens/deviceKeys";

// The relay-allowlist copy takes the guardian key from whichever signer is
// connected. For a remote signer (Signet, or Heartwood over a bunker) that is
// the key the bunker reported via NIP-46 `get_public_key`, not anything held
// on this phone.
const USER_KEY = getPublicKey(generateSecretKey());

function remoteSigner(): RealSigner {
  const ops: GuardianOps = {
    pubkey: USER_KEY,
    signEvent: async () => {
      throw new Error("not used");
    },
    nip44Encrypt: async () => {
      throw new Error("not used");
    },
  };
  return new RealSigner({
    connectGuardian: async () => ops,
    publish: async () => undefined,
    resolveChild: () => undefined,
    now: () => 1_700_000_000,
  });
}

describe("RealSigner.guardianPubkey", () => {
  it("is null until a signer is connected, and null again after disconnect", async () => {
    const signer = remoteSigner();
    expect(signer.guardianPubkey()).toBeNull();
    await signer.connect("heartwood");
    expect(signer.guardianPubkey()).toBe(USER_KEY);
    await signer.disconnect();
    expect(signer.guardianPubkey()).toBeNull();
  });

  it.each<SignerKind>(["signet", "heartwood", "local"])("gives the connected %s guardian key, first in the allowlist as an npub", async (kind) => {
    const signer = remoteSigner();
    await signer.connect(kind);
    const [first] = allowlistNpubs(signer.guardianPubkey(), []);
    expect(first.startsWith("npub1")).toBe(true);
    expect(nip19.decode(first)).toEqual({ type: "npub", data: USER_KEY });
  });
});
