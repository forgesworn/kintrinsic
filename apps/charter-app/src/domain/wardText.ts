// Text a ward's device supplies (an app's label, an ask's reason) is shown
// to the guardian. Invisible format characters in it (bidi overrides,
// zero-width spaces and joiners) can reorder or hide what is read, so they
// are removed before it is stored or shown. The joins inside an emoji, and
// the tags of a flag like England's, are the one use kept.

const ZWJ = 0x200d;
const BLACK_FLAG = 0x1f3f4;
const isTag = (cp: number) => cp >= 0xe0020 && cp <= 0xe007f;
const PICTOGRAPHIC = /\p{Extended_Pictographic}/u;
/** A variation selector or skin tone, which sits between a pictograph and its joiner. */
const isModifier = (ch: string) => {
  const cp = ch.codePointAt(0)!;
  return cp === 0xfe0f || (cp >= 0x1f3fb && cp <= 0x1f3ff);
};
const FORMAT = /\p{Cf}/u;

/** `s` without invisible format characters, emoji kept whole. */
export function cleanWardText(s: string): string {
  if (!FORMAT.test(s)) return s;
  const chars = [...s];
  let out = "";
  let inFlagTags = false;
  for (let i = 0; i < chars.length; i++) {
    const ch = chars[i];
    const cp = ch.codePointAt(0)!;
    if (!FORMAT.test(ch)) {
      inFlagTags = cp === BLACK_FLAG;
      out += ch;
      continue;
    }
    if (isTag(cp) && inFlagTags) {
      out += ch;
      continue;
    }
    inFlagTags = false;
    if (cp === ZWJ) {
      // Keep a joiner only between two pictographs (an emoji sequence).
      let j = i - 1;
      while (j >= 0 && isModifier(chars[j])) j--;
      const before = j >= 0 && PICTOGRAPHIC.test(chars[j]);
      const after = i + 1 < chars.length && PICTOGRAPHIC.test(chars[i + 1]);
      if (before && after) out += ch;
    }
  }
  return out;
}

/** `cleanWardText` for an optional value. */
export function cleanOptionalWardText(s: string | undefined): string | undefined {
  return s === undefined ? undefined : cleanWardText(s);
}
