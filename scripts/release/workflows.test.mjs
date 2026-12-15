import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = join(dirname(fileURLToPath(import.meta.url)), "..", "..");
const read = (f) => readFileSync(join(ROOT, ".github", "workflows", f), "utf8");
const code = (text) => text.split("\n").filter((l) => !/^\s*#/.test(l)).join("\n");

test("no job in release-artifacts.yml restores a cache", () => {
  const wf = code(read("release-artifacts.yml"));
  assert.doesNotMatch(wf, /uses:\s*actions\/cache/i);
  assert.doesNotMatch(wf, /uses:\s*Swatinem\/rust-cache/i);
  assert.doesNotMatch(wf, /uses:\s*[^\s]*\/(cache|sccache|rust-cache)[^\s]*@/i);
  // setup-node / setup-java / setup-python restore a cache through `cache:`.
  assert.doesNotMatch(wf, /^\s*cache(-[a-z]+)?\s*:/m);
});
