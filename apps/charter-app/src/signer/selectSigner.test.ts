import { afterEach, describe, expect, it } from "vitest";
import { clearGuardianKey } from "./guardianKey";
import { selectSigner } from "./selectSigner";
import { bootSignerState } from "./signerMode";

const deps = { resolveChild: () => undefined, childPolicies: () => [], confirmGate: () => true };

afterEach(() => clearGuardianKey());

describe("selectSigner", () => {
  it("selects a working local signer for kind 'local' (connects offline)", async () => {
    const s = selectSigner({ connected: false, kind: "local", autoSign: false }, deps);
    const st = await s.connect("local");
    expect(st).toMatchObject({ connected: true, kind: "local", label: "This phone" });
  });

  it("selects the Signet signer when a bunkerUri is present", () => {
    const s = selectSigner(
      { connected: false, kind: "signet", autoSign: false, bunkerUri: "bunker://deadbeef?relay=wss://r" },
      deps,
    );
    expect(s.status()).toMatchObject({ connected: false, kind: "none" }); // RealSigner pre-connect
  });

  it("falls back to the mock signer otherwise", () => {
    const s = selectSigner({ connected: false, kind: "none", autoSign: true }, deps);
    expect(s.status()).toMatchObject({ autoSign: true });
  });

  it("carries persisted autoSign into the local signer", async () => {
    const s = selectSigner({ connected: false, kind: "local", autoSign: true }, deps);
    await s.connect("local");
    expect(s.status().autoSign).toBe(true);
  });

  it("never hands a production build the mock: no signer means every send throws", async () => {
    const s = selectSigner({ connected: true, kind: "heartwood", autoSign: true }, { ...deps, allowMock: false });
    expect(s.status()).toMatchObject({ connected: false, kind: "none", autoSign: true });
    await expect(s.connect("heartwood")).rejects.toThrow(/Heartwood/);
    expect(s.status().connected).toBe(false);
    await expect(s.signClause("c1", { id: "p1", scope: { kind: "device" } })).rejects.toThrow(/isn't connected/);
    await expect(s.releaseDevice("ab".repeat(32), ["wss://r"])).rejects.toThrow(/isn't connected/);
    await expect(s.signDecision("r1", "approved")).rejects.toThrow(/isn't connected/);
  });
});

describe("bootSignerState", () => {
  it("never boots an external signer as connected", () => {
    expect(bootSignerState({ connected: true, kind: "heartwood", autoSign: true }, false)).toEqual({
      connected: false,
      kind: "none",
      autoSign: true,
      reconnect: "heartwood",
    });
    expect(bootSignerState({ connected: true, kind: "signet", autoSign: false }, false)).toEqual({
      connected: false,
      kind: "none",
      autoSign: false,
      reconnect: "signet",
    });
    expect(bootSignerState({ connected: true, kind: "none", autoSign: false }, false)).toEqual({
      connected: false,
      kind: "none",
      autoSign: false,
    });
  });

  it("keeps a Signet link to connect again, and leaves the local key alone", () => {
    const uri = "bunker://deadbeef?relay=wss://r";
    expect(bootSignerState({ connected: true, kind: "signet", autoSign: true, bunkerUri: uri }, false)).toEqual({
      connected: false,
      kind: "signet",
      autoSign: true,
      bunkerUri: uri,
      reconnect: "signet",
    });
    const local = { connected: false, kind: "local" as const, autoSign: true };
    expect(bootSignerState(local, false)).toBe(local);
  });
});
