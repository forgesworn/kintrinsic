import test from "node:test";
import assert from "node:assert/strict";
import { chmodSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { spawnSync } from "node:child_process";
import { tmpdir } from "node:os";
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
  assert.match(wf, /EMPTY_POLLS:-6/);
});

test("every reusable workflow and action is pinned to a commit", () => {
  for (const f of ["auto-release.yml", "release.yml", "release-artifacts.yml", "dependabot-auto-merge.yml"]) {
    for (const m of code(read(f)).matchAll(/^\s*(?:-\s*)?uses:\s*(\S+)/gm)) {
      if (m[1].startsWith("./")) continue;
      assert.match(m[1], /@[0-9a-f]{40}$/, `${f}: ${m[1]}`);
    }
  }
});

// Run the real merge step's script against a fake `gh`.
function mergeStep() {
  const wf = read("dependabot-auto-merge.yml");
  const body = wf.slice(wf.indexOf("        run: |\n") + "        run: |\n".length);
  return body.split("\n").map((l) => l.slice(10)).join("\n");
}

function runMerge({ diff, diffFails = false, checks, mergeFails = false }) {
  const dir = mkdtempSync(join(tmpdir(), "automerge-"));
  try {
    const gh = join(dir, "gh");
    writeFileSync(
      gh,
      `#!/usr/bin/env bash
case "$2" in
  diff) ${diffFails ? "exit 1" : `printf '%s' "$FAKE_DIFF"`} ;;
  checks) printf '%s' "$FAKE_CHECKS" ;;
  merge) echo "$@" >> "$FAKE_LOG"; ${mergeFails ? "exit 1" : "exit 0"} ;;
esac
`,
    );
    chmodSync(gh, 0o755);
    const log = join(dir, "log");
    const r = spawnSync("bash", ["-c", mergeStep()], {
      encoding: "utf8",
      env: {
        PATH: `${dir}:${process.env.PATH}`,
        PR_URL: "https://example.invalid/pr/1",
        HEAD_SHA: "abc123",
        SELF: "auto-merge",
        FAKE_DIFF: diff ?? "package.json\npackage-lock.json\n",
        FAKE_CHECKS: JSON.stringify(checks ?? []),
        FAKE_LOG: log,
        EMPTY_POLLS: "2",
        POLL_SECS: "0",
      },
    });
    let merged = "";
    try {
      merged = readFileSync(log, "utf8");
    } catch {}
    return { status: r.status, out: r.stdout + r.stderr, merged };
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}
const c = (name, bucket) => ({ name, bucket });

test("merge: all other checks pass -> merges, pinned to the checked commit", () => {
  const r = runMerge({ checks: [c("ci", "pass"), c("lint", "skipping"), c("auto-merge", "pending")] });
  assert.equal(r.status, 0);
  assert.match(r.merged, /--match-head-commit abc123/);
});

test("merge: a head mismatch makes the merge fail and the job end without merging", () => {
  const r = runMerge({ checks: [c("ci", "pass")], mergeFails: true });
  assert.equal(r.status, 1);
  assert.match(r.out, /not merged/);
});

test("merge: any bucket outside pass/skipping/pending refuses, including unknown ones", () => {
  for (const bucket of ["fail", "cancel", "waiting", "stale", "error", "something-new", undefined]) {
    const r = runMerge({ checks: [c("ci", "pass"), c("x", bucket)] });
    assert.equal(r.status, 1, String(bucket));
    assert.equal(r.merged, "", String(bucket));
  }
});

test("merge: pending keeps waiting and then times out without merging when it never finishes", () => {
  const r = runMerge({ checks: [c("ci", "pass"), c("slow", "pending")] });
  assert.equal(r.status, 1);
  assert.match(r.out, /timed out/);
  assert.equal(r.merged, "");
});

test("merge: no other checks, or only skipped ones, is not merged", () => {
  for (const checks of [[], [c("auto-merge", "pending")], [c("a", "skipping")]]) {
    const r = runMerge({ checks });
    assert.equal(r.status, 0);
    assert.equal(r.merged, "");
    assert.match(r.out, /not auto-merged/);
  }
});

test("merge: a failed, empty or out-of-scope diff is never merged", () => {
  const ok = [c("ci", "pass")];
  for (const o of [{ diffFails: true }, { diff: "" }, { diff: "package.json\nsrc/x.ts\n" }]) {
    const r = runMerge({ checks: ok, ...o });
    assert.equal(r.merged, "", JSON.stringify(o));
  }
  assert.equal(runMerge({ checks: ok, diffFails: true }).status, 1);
  assert.equal(runMerge({ checks: ok, diff: "" }).status, 1);
});
