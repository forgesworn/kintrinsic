import { useState } from "react";
import type { Child, Device, SignerState } from "../domain/types";
import { Button } from "../components/ui";
import { allowlistNpubs, deviceNpub, localGuardianHex } from "./deviceKeys";

// Display only: each ward device's own public key as an npub, so a guardian
// running a private relay that admits gift wraps only for allowlisted
// recipients can add the device without fetching the key from the device
// itself. Nothing here changes pairing, key storage or the wire.

async function copy(text: string): Promise<boolean> {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch {
    return false;
  }
}

function pairedDate(ms: number): string {
  return new Date(ms).toLocaleDateString(undefined, { day: "numeric", month: "short", year: "numeric" });
}

/** One device's public key, for adding it to a relay allowlist. */
export default function DeviceKey({ device }: { device: Device }) {
  const npub = deviceNpub(device);
  const [copied, setCopied] = useState(false);
  const [error, setError] = useState("");

  return (
    <div className="stack" style={{ gap: 8 }}>
      <h3 className="card-title" style={{ margin: 0 }}>
        Device key
      </h3>
      {npub ? (
        <>
          <code
            aria-label={`Public key of ${device.label}`}
            style={{ fontFamily: "monospace", overflowWrap: "anywhere", userSelect: "all", fontSize: 13 }}
          >
            {npub}
          </code>
          <p className="card-sub" style={{ margin: 0 }}>
            This is a public key, safe to share. Add it to a private relay’s allowlist so
            messages for {device.label} get through.
          </p>
          <Button
            variant="secondary"
            block
            aria-label={`Copy the public key of ${device.label}`}
            onClick={async () => {
              setError("");
              if (await copy(npub)) setCopied(true);
              else setError("Select and copy the key above.");
            }}
          >
            {copied ? "Copied" : "Copy key"}
          </Button>
          {error && (
            <p role="alert" className="card-sub" style={{ margin: 0 }}>
              {error}
            </p>
          )}
        </>
      ) : (
        <p className="card-sub" style={{ margin: 0 }}>
          Key not known yet: pair this device again or read it on the device (About screen).
        </p>
      )}
      {device.pairedAt !== undefined && (
        <p className="card-sub" style={{ margin: 0 }}>
          Paired {pairedDate(device.pairedAt)}. The key changes if the device is paired again.
        </p>
      )}
    </div>
  );
}

/** "Copy keys for a relay allowlist": the guardian's npub, then every paired
 *  device of this ward with a known key, one per line. */
export function RelayAllowlistCopy({ child, signer }: { child: Child; signer: Pick<SignerState, "kind"> }) {
  const [message, setMessage] = useState("");
  const guardianHex = localGuardianHex(signer);

  return (
    <div className="stack" style={{ gap: 8 }}>
      <Button
        variant="secondary"
        block
        onClick={async () => {
          const npubs = allowlistNpubs(guardianHex, [child]);
          if (npubs.length === 0) {
            setMessage("No keys known yet.");
          } else if (await copy(npubs.join("\n"))) {
            setMessage(`${npubs.length} ${npubs.length === 1 ? "key" : "keys"} copied`);
          } else {
            setMessage("Couldn’t copy. Copy each device’s key from its page instead.");
          }
        }}
      >
        Copy keys for a relay allowlist
      </Button>
      <p className="card-sub" style={{ margin: 0 }}>
        Public keys only, one per line: {guardianHex ? "yours first, then " : ""}each paired device of{" "}
        {child.name}. Devices whose key isn’t known yet are left out.
        {!guardianHex && " Your guardian key is held by your signer, so add it to the list yourself."}
      </p>
      {message && (
        <p role="status" className="card-sub" style={{ margin: 0 }}>
          {message}
        </p>
      )}
    </div>
  );
}
