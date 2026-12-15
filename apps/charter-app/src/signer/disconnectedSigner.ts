import type { SignerKind, SignerState } from "../domain/types";
import type { Signer } from "./Signer";

/** What every send refuses with while no real signer is connected. */
export const NOT_CONNECTED_MESSAGE = "Not sent: your signer isn't connected. Reconnect it and try again.";

/**
 * The signer a production build holds when there is no usable one: nothing
 * paired yet, approval turned off, or a saved Signet/Heartwood choice with no
 * way to reach it. It never reports connected, and every send throws, so no
 * rule, release or answer can be recorded as sent when nothing was signed.
 */
export class DisconnectedSigner implements Signer {
  private state: SignerState;

  constructor(autoSign = false) {
    this.state = { connected: false, kind: "none", autoSign };
  }

  status(): SignerState {
    return { ...this.state };
  }

  guardianPubkey(): string | null {
    return null;
  }

  async connect(kind: SignerKind): Promise<SignerState> {
    throw new Error(
      kind === "heartwood"
        ? "Heartwood can't be used with Kintrinsic yet."
        : "That approval method isn't available here. Set up on this phone, or connect Signet with its link.",
    );
  }

  async disconnect(): Promise<void> {}

  async setAutoSign(on: boolean): Promise<void> {
    this.state = { ...this.state, autoSign: on };
  }

  private refuse(): never {
    throw new Error(NOT_CONNECTED_MESSAGE);
  }

  async signClause(): Promise<never> {
    this.refuse();
  }

  async signAppRulesWithout(): Promise<never> {
    this.refuse();
  }

  async signClauses(): Promise<never> {
    this.refuse();
  }

  async signUpdateClause(): Promise<never> {
    this.refuse();
  }

  async signDebuggingClause(): Promise<never> {
    this.refuse();
  }

  async signScreenLockReset(): Promise<never> {
    this.refuse();
  }

  async releaseDevice(): Promise<never> {
    this.refuse();
  }

  async releaseDevices(): Promise<never> {
    this.refuse();
  }

  async sendPairOffer(): Promise<never> {
    this.refuse();
  }

  async signDecision(): Promise<never> {
    this.refuse();
  }
}
