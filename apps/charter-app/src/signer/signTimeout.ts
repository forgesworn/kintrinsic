// A remote signer (the NIP-46 bunker) can simply never answer, and the
// library has no timeout of its own: a send waiting on it would hold its
// child's rule queue until the app reloads. Every remote sign is bounded.
import type { EventTemplate, NostrEvent } from "nostr-tools";
import type { GuardianOps } from "../wire/giftwrap";

/** How long a remote signer gets to answer one request. */
export const REMOTE_SIGN_TIMEOUT_MS = 2 * 60 * 1000;

/** The remote signer did not answer in time; nothing was signed for this send. */
export class SignTimeoutError extends Error {
  constructor() {
    super("Your approval app didn't answer within 2 minutes, so this was not sent.");
    this.name = "SignTimeoutError";
  }
}

/**
 * Settle with `work`, or reject with `SignTimeoutError` after `ms`. A result
 * that arrives after the timeout is dropped: the caller has already been told
 * it failed, so it is never published or recorded.
 */
export function withSignTimeout<T>(work: Promise<T>, ms = REMOTE_SIGN_TIMEOUT_MS): Promise<T> {
  return new Promise<T>((resolve, reject) => {
    let done = false;
    const timer = setTimeout(() => {
      done = true;
      reject(new SignTimeoutError());
    }, ms);
    work.then(
      (v) => {
        if (done) return;
        done = true;
        clearTimeout(timer);
        resolve(v);
      },
      (e: unknown) => {
        if (done) return;
        done = true;
        clearTimeout(timer);
        reject(e);
      },
    );
  });
}

/** The same guardian, with every remote call bounded. */
export function timeBoundGuardian(ops: GuardianOps, ms = REMOTE_SIGN_TIMEOUT_MS): GuardianOps {
  return {
    pubkey: ops.pubkey,
    signEvent: (t: EventTemplate): Promise<NostrEvent> => withSignTimeout(ops.signEvent(t), ms),
    nip44Encrypt: (recipient: string, plaintext: string): Promise<string> =>
      withSignTimeout(ops.nip44Encrypt(recipient, plaintext), ms),
  };
}
