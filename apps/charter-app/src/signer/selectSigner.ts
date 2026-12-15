import type { Policy, SignerState } from "../domain/types";
import type { ChildTarget } from "./realSigner";
import type { Signer } from "./Signer";
import { createMockSigner, type ConfirmGate } from "./mockSigner";
import { createSignetSigner } from "./signetSigner";
import { createLocalSigner } from "./localSigner";
import { DisconnectedSigner } from "./disconnectedSigner";
import { mockSignerAllowed } from "./signerMode";
import type { LocalRouteHooks } from "./routePublish";

export interface SelectSignerDeps {
  resolveChild: (childId: string) => ChildTarget | undefined;
  /** The child's current policy list (app-scope aggregation — see RealSigner). */
  childPolicies: (childId: string) => Policy[];
  confirmGate: ConfirmGate;
  /** Home-network delivery bookkeeping, shared by both real signers. */
  localRoute?: LocalRouteHooks;
  /** Whether the mock may stand in when there is no real signer. Defaults to
   *  `mockSignerAllowed()`; never true in a production build. */
  allowMock?: boolean;
}

/**
 * Pick the concrete Signer for a persisted signer state:
 *   kind "local"  → the local-key self-signer (this phone holds the key)
 *   bunkerUri set  → the Signet NIP-46 bunker signer
 *   otherwise      → a disconnected signer that refuses every send (the
 *                    mock only in tests or an explicit demo)
 * `kind` "local" is checked FIRST so it never carries a bunkerUri.
 */
export function selectSigner(signerState: SignerState, deps: SelectSignerDeps): Signer {
  if (signerState.kind === "local") {
    return createLocalSigner({
      resolveChild: deps.resolveChild,
      childPolicies: deps.childPolicies,
      confirmGate: deps.confirmGate,
      localRoute: deps.localRoute,
      // Start disconnected (mount effect reconnects), but carry autoSign forward.
      initial: { connected: false, kind: "local", autoSign: signerState.autoSign },
    });
  }
  if (signerState.bunkerUri) {
    return createSignetSigner({
      getBunkerUri: async () => signerState.bunkerUri!,
      resolveChild: deps.resolveChild,
      childPolicies: deps.childPolicies,
      localRoute: deps.localRoute,
    });
  }
  if (deps.allowMock ?? mockSignerAllowed()) {
    return createMockSigner({ initial: signerState, confirmGate: deps.confirmGate });
  }
  return new DisconnectedSigner(signerState.autoSign);
}
