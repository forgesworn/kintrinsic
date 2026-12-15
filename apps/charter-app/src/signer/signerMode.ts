import type { SignerState } from "../domain/types";

/**
 * The mock signs nothing, so it may only exist in the test suite or a dev
 * server started with `VITE_DEMO_SIGNER=1`. A production build never gets it.
 */
export function mockSignerAllowed(): boolean {
  if (import.meta.env.PROD) return false;
  return import.meta.env.MODE === "test" || import.meta.env.VITE_DEMO_SIGNER === "1";
}

/**
 * The signer state a fresh load may claim. Only the local key reconnects by
 * itself; a Signet pairing waits for the guardian to connect again, and a
 * Signet or Heartwood choice with no link has nothing to reconnect to. None of
 * them may boot as connected. With the mock allowed the state is kept as is.
 */
export function bootSignerState(saved: SignerState, allowMock = mockSignerAllowed()): SignerState {
  if (allowMock || saved.kind === "local") return saved;
  if (saved.bunkerUri) {
    return { connected: false, kind: "signet", autoSign: saved.autoSign, bunkerUri: saved.bunkerUri, reconnect: "signet" };
  }
  const lost = saved.kind === "signet" || saved.kind === "heartwood" ? saved.kind : saved.reconnect;
  return { connected: false, kind: "none", autoSign: saved.autoSign, ...(lost ? { reconnect: lost } : {}) };
}
