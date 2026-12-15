import test from "node:test";
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { check, compare, skew } from "../lock-parity.mjs";
import { parseLock } from "./lockfile-changes.mjs";

const cargo = (pkgs) => pkgs.map(([n, v]) => `[[package]]\nname = "${n}"\nversion = "${v}"\n`).join("\n");
const parse = (pkgs) => parseLock("Cargo.lock", cargo(pkgs));

test("a core version missing from a consumer is skew; extras and core-only crates are not", () => {
  const core = parse([["url", "2.5.9"], ["only-core", "1.0.0"], ["same", "1.0.0"]]);
  const other = parse([["url", "2.5.8"], ["same", "1.0.0"], ["same", "1.1.0"], ["extra", "3.0.0"]]);
  assert.deepEqual(skew(core, other), ["url core=2.5.9 not in {2.5.8}"]);
});

test("a package with several versions is compared per version", () => {
  const core = parse([["getrandom", "0.2.0"], ["getrandom", "0.3.0"]]);
  const other = parse([["getrandom", "0.2.0"], ["getrandom", "0.3.0"]]);
  assert.deepEqual(skew(core, other), []);
});

test("compare reports new skew and baseline entries that no longer apply", () => {
  assert.deepEqual(compare(["a", "b"], ["b", "c"]), { fresh: ["a"], stale: ["c"] });
});

test("the committed locks have no skew beyond the committed baseline", () => {
  const root = join(dirname(fileURLToPath(import.meta.url)), "..", "..");
  execFileSync("node", [join(root, "scripts", "lock-parity.mjs")], { encoding: "utf8" });
  assert.ok(Array.isArray(check()));
});
