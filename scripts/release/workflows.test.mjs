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

test("auto-merge is limited to npm development dependencies", () => {
  const wf = code(read("dependabot-auto-merge.yml"));
  assert.match(wf, /package-ecosystem == 'npm_and_yarn'/);
  assert.match(wf, /dependency-group == 'dev-minor'/);
  assert.doesNotMatch(wf, /cargo|github_actions|production-minor/);
});

test("every dependabot ecosystem has a seven-day cooldown", () => {
  const yml = readFileSync(join(ROOT, ".github", "dependabot.yml"), "utf8");
  const entries = yml.split(/^  - package-ecosystem:/m).slice(1);
  assert.ok(entries.length >= 3);
  for (const e of entries) assert.match(e, /cooldown:\s*\n\s+default-days: 7\b/, e.split("\n")[0]);
});

test("the auto-merge job finishes without merging when no other check exists", () => {
  const wf = read("dependabot-auto-merge.yml");
  assert.match(wf, /no other checks ran on this PR/);
  assert.match(wf, /\$empty" -ge 6/);
});

test("every reusable workflow and action is pinned to a commit", () => {
  for (const f of ["auto-release.yml", "release.yml", "release-artifacts.yml", "dependabot-auto-merge.yml"]) {
    for (const m of code(read(f)).matchAll(/^\s*(?:-\s*)?uses:\s*(\S+)/gm)) {
      if (m[1].startsWith("./")) continue;
      assert.match(m[1], /@[0-9a-f]{40}$/, `${f}: ${m[1]}`);
    }
  }
});
