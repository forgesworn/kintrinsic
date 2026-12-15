// Turning the emergency call button off waits for its own confirmation, which
// says plainly what the ward loses.
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createRoot, type Root } from "react-dom/client";
import { act } from "react";
import { LifelineEditor, buildLifeline } from "./Limits";
import type { Lifeline } from "../domain/types";

describe("LifelineEditor: the emergency call button", () => {
  let container: HTMLDivElement;
  let root: Root;
  beforeEach(() => {
    container = document.createElement("div");
    document.body.appendChild(container);
    act(() => {
      root = createRoot(container);
    });
  });
  afterEach(() => {
    act(() => root.unmount());
    container.remove();
  });

  const box = () =>
    [...container.querySelectorAll("label")]
      .find((l) => l.textContent?.includes("Show the emergency number"))!
      .querySelector("input")!;
  const button = (label: string) =>
    [...container.querySelectorAll("button")].find((b) => b.textContent?.trim() === label);

  const mount = (lifeline: Lifeline, onChange: (l: Lifeline) => void) =>
    act(() => {
      root.render(<LifelineEditor lifeline={lifeline} onChange={onChange} v2Ready wardName="Robin" />);
    });

  it("shows a lifeline that never chose as on", () => {
    mount(buildLifeline({ numbers: [{ label: "Mum", number: "07700900000" }] }), () => {});
    expect(box().checked).toBe(true);
  });

  it("asks before turning it off, naming the ward and what they lose", async () => {
    const onChange = vi.fn();
    const lifeline = buildLifeline({ numbers: [{ label: "Mum", number: "07700900000" }] });
    mount(lifeline, onChange);
    await act(async () => box().click());
    expect(onChange).not.toHaveBeenCalled();
    expect(container.textContent).toContain(
      "Robin will have no emergency call button on the lock screen",
    );

    await act(async () => button("Keep it on")!.click());
    expect(onChange).not.toHaveBeenCalled();
    expect(box().checked).toBe(true);
    expect(button("Turn it off")).toBeUndefined();

    await act(async () => box().click());
    await act(async () => button("Turn it off")!.click());
    expect(onChange).toHaveBeenCalledWith(
      expect.objectContaining({ emergencyServices: false, emergencyServicesChosen: true }),
    );
  });
});
