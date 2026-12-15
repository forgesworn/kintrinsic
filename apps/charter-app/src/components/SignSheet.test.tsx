// The confirm sheet answers only the prompt it shows, by that prompt's id, and
// a new prompt's confirm waits a moment so a double tap on the last one cannot
// confirm it.
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createRoot, type Root } from "react-dom/client";
import { act } from "react";
import type { PendingSignature } from "../store/store";

const ctx = {
  pendingSignature: null as PendingSignature | null,
  resolveSignature: vi.fn(),
};
vi.mock("../store/store", async (orig) => ({
  ...(await orig<typeof import("../store/store")>()),
  useCharter: () => ctx,
}));

import { CONFIRM_ARM_MS, SignSheet } from "./SignSheet";

const prompt = (id: string): PendingSignature => ({
  id,
  action: "clause",
  signerLabel: "This phone",
  signerKind: "local",
  detail: `Change ${id}`,
});

describe("SignSheet", () => {
  let container: HTMLDivElement;
  let root: Root;
  beforeEach(() => {
    vi.useFakeTimers();
    ctx.resolveSignature.mockReset();
    container = document.createElement("div");
    document.body.appendChild(container);
    act(() => {
      root = createRoot(container);
    });
  });
  afterEach(() => {
    act(() => root.unmount());
    container.remove();
    vi.useRealTimers();
  });

  const render = () =>
    act(() => {
      root.render(<SignSheet />);
    });
  const confirm = () => container.querySelectorAll<HTMLButtonElement>(".sheet button")[0];

  it("answers with the shown prompt's id, and only once its confirm is armed", async () => {
    ctx.pendingSignature = prompt("sig_a");
    render();
    act(() => confirm().click());
    expect(ctx.resolveSignature).not.toHaveBeenCalled();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(CONFIRM_ARM_MS);
    });
    act(() => confirm().click());
    expect(ctx.resolveSignature).toHaveBeenCalledWith("sig_a", true);

    // The next prompt arrives: the second tap of a double tap lands on it
    // and confirms nothing.
    ctx.resolveSignature.mockReset();
    ctx.pendingSignature = prompt("sig_b");
    render();
    act(() => confirm().click());
    expect(ctx.resolveSignature).not.toHaveBeenCalled();
    expect(container.textContent).toContain("Change sig_b");
  });
});
