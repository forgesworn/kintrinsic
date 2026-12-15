import { describe, expect, it } from "vitest";
import { cleanWardText } from "./wardText";

describe("cleanWardText", () => {
  it("removes bidi overrides and zero-width characters", () => {
    expect(cleanWardText("BBC‮ Bitesize‬")).toBe("BBC Bitesize");
    expect(cleanWardText("Ro​blox⁦x⁩﻿")).toBe("Robloxx");
    expect(cleanWardText("a‍b")).toBe("ab");
  });

  it("keeps ordinary emoji whole", () => {
    const family = "\u{1F468}‍\u{1F469}‍\u{1F467}";
    const rainbow = "\u{1F3F3}️‍\u{1F308}";
    const england = "\u{1F3F4}\u{E0067}\u{E0062}\u{E0065}\u{E006E}\u{E0067}\u{E007F}";
    const thumbs = "\u{1F44D}\u{1F3FD}";
    for (const e of [family, rainbow, england, thumbs, "Minecraft ⛏️"]) {
      expect(cleanWardText(e)).toBe(e);
    }
  });

  it("drops tag characters outside a flag", () => {
    expect(cleanWardText("x\u{E0067}y")).toBe("xy");
  });
});
