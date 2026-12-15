import test from "node:test";
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtempSync, mkdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const SCRIPT = join(dirname(fileURLToPath(import.meta.url)), "lockfile-changes.mjs");
const cargo = (pkgs) => pkgs.map(([n, v]) => `[[package]]\nname = "${n}"\nversion = "${v}"\n`).join("\n");
const npm = (pkgs) =>
  JSON.stringify({ packages: { "": { name: "root" }, ...Object.fromEntries(pkgs.map(([n, v]) => [`node_modules/${n}`, { version: v }])) } });

test("lists added, removed and changed packages between two tags", () => {
  const dir = mkdtempSync(join(tmpdir(), "lockdiff-"));
  const run = (...a) => execFileSync("git", a, { cwd: dir, encoding: "utf8" });
  try {
    run("init", "-q");
    run("config", "user.email", "t@example.invalid");
    run("config", "user.name", "t");
    mkdirSync(join(dir, "linux"));
    writeFileSync(join(dir, "linux", "Cargo.lock"), cargo([["serde", "1.0.1"], ["gone", "0.1.0"]]));
    writeFileSync(join(dir, "package-lock.json"), npm([["vitest", "4.0.0"]]));
    run("add", "-A");
    run("commit", "-qm", "a");
    run("tag", "v1");
    writeFileSync(join(dir, "linux", "Cargo.lock"), cargo([["serde", "1.0.2"], ["new", "2.0.0"]]));
    writeFileSync(join(dir, "package-lock.json"), npm([["vitest", "4.0.0"]]));
    run("commit", "-qam", "b");
    run("tag", "v2");
    const out = execFileSync("node", [SCRIPT, "v1", "v2"], { cwd: dir, encoding: "utf8" });
    assert.match(out, /linux\/Cargo\.lock/);
    assert.match(out, /- changed serde 1\.0\.1 -> 1\.0\.2/);
    assert.match(out, /- added new 2\.0\.0/);
    assert.match(out, /- removed gone 0\.1\.0/);
    assert.doesNotMatch(out, /package-lock\.json\n/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
