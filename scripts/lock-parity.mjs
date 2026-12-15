#!/usr/bin/env node
// Lock-parity guard (port-spec section 1.4). The shared core is built into the
// Linux warden, the console and the Android .so files, so every version core
// resolves for a package that a shipped lock also resolves MUST appear in that
// lock; otherwise the "same" core compiles against different dependency code
// on different substrates. The consumer may resolve EXTRA versions (its own
// platform dependencies); a core version it lacks is skew.
//
// Existing skew is recorded in scripts/lock-parity.baseline so CI can fail on
// NEW skew without being permanently red. The baseline only shrinks: an entry
// that no longer applies must be deleted (the check fails until it is), and
// reconciling the locks is the way to empty it.
// Usage: node scripts/lock-parity.mjs [--write-baseline]   (exit 1 on drift)
import { existsSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { parseLock } from "./release/lockfile-changes.mjs";

const ROOT = join(dirname(fileURLToPath(import.meta.url)), "..");
export const CORE_LOCK = "core/Cargo.lock";
export const SHIPPED_LOCKS = [
  "linux/Cargo.lock",
  "android/jni/Cargo.lock",
  "android/jni-guardian/Cargo.lock",
  "apps/charter-console/Cargo.lock",
];

/** Skew lines for core's lock against one consumer's lock (both parsed). */
export function skew(core, other) {
  const out = [];
  for (const [name, versions] of [...core].sort()) {
    if (!other.has(name)) continue; // a core-only crate is fine
    const have = other.get(name);
    const missing = [...versions].filter((v) => !have.has(v)).sort();
    if (missing.length) out.push(`${name} core=${missing.join(",")} not in {${[...have].sort().join(",")}}`);
  }
  return out;
}

export function check(read = (p) => readFileSync(join(ROOT, p), "utf8")) {
  const core = parseLock(CORE_LOCK, read(CORE_LOCK));
  const problems = [];
  for (const path of SHIPPED_LOCKS) {
    for (const line of skew(core, parseLock(path, read(path)))) problems.push(`${path}: ${line}`);
  }
  return problems;
}

export const BASELINE = join(ROOT, "scripts", "lock-parity.baseline");

/** { fresh, stale } relative to a baseline (array of recorded skew lines). */
export function compare(problems, baseline) {
  const known = new Set(baseline);
  const now = new Set(problems);
  return {
    fresh: problems.filter((p) => !known.has(p)),
    stale: baseline.filter((b) => !now.has(b)),
  };
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const problems = check();
  if (process.argv.includes("--write-baseline")) {
    writeFileSync(BASELINE, problems.join("\n") + (problems.length ? "\n" : ""));
    console.log(`wrote ${problems.length} skew line(s) to scripts/lock-parity.baseline`);
    process.exit(0);
  }
  const baseline = existsSync(BASELINE) ? readFileSync(BASELINE, "utf8").split("\n").filter(Boolean) : [];
  const { fresh, stale } = compare(problems, baseline);
  for (const p of fresh) console.error(`NEW LOCK SKEW ${p}`);
  for (const b of stale) console.error(`FIXED, remove from scripts/lock-parity.baseline: ${b}`);
  if (fresh.length || stale.length) process.exit(1);
  console.log(`lock parity OK: no new skew (${baseline.length} known, see scripts/lock-parity.baseline)`);
}
