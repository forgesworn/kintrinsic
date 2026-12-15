#!/usr/bin/env node
// Lists dependency changes in every committed lockfile between two refs, for
// the draft release notes. Usage: lockfile-changes.mjs <from-ref> <to-ref>
// Prints markdown; "from" may be empty (first release) to list nothing.
import { execFileSync } from "node:child_process";
import { fileURLToPath } from "node:url";

const git = (args) => execFileSync("git", args, { encoding: "utf8", maxBuffer: 1 << 28 });

/** @returns {Map<string, Set<string>>} package name -> versions */
export function parseLock(path, text) {
  const out = new Map();
  const add = (name, version) => {
    if (!out.has(name)) out.set(name, new Set());
    out.get(name).add(version);
  };
  if (path.endsWith("Cargo.lock")) {
    for (const block of text.split(/^\[\[package\]\]\s*$/m).slice(1)) {
      const name = /^name = "([^"]+)"/m.exec(block)?.[1];
      const version = /^version = "([^"]+)"/m.exec(block)?.[1];
      if (name && version) add(name, version);
    }
  } else {
    const lock = JSON.parse(text);
    for (const [key, meta] of Object.entries(lock.packages ?? {})) {
      const idx = key.lastIndexOf("node_modules/");
      if (idx < 0 || !meta.version) continue;
      add(key.slice(idx + "node_modules/".length), meta.version);
    }
  }
  return out;
}

export function diffLocks(before, after) {
  const lines = [];
  const names = [...new Set([...before.keys(), ...after.keys()])].sort();
  for (const name of names) {
    const a = before.get(name) ?? new Set();
    const b = after.get(name) ?? new Set();
    const gone = [...a].filter((v) => !b.has(v)).sort();
    const came = [...b].filter((v) => !a.has(v)).sort();
    if (!gone.length && !came.length) continue;
    if (!gone.length) lines.push(`- added ${name} ${came.join(", ")}`);
    else if (!came.length) lines.push(`- removed ${name} ${gone.join(", ")}`);
    else lines.push(`- changed ${name} ${gone.join(", ")} -> ${came.join(", ")}`);
  }
  return lines;
}

function show(ref, path) {
  try {
    return git(["show", `${ref}:${path}`]);
  } catch {
    return null;
  }
}

export function report(from, to) {
  const paths = git(["ls-tree", "-r", "--name-only", to])
    .split("\n")
    .filter((p) => /(^|\/)(Cargo\.lock|package-lock\.json)$/.test(p));
  const out = ["Lockfile changes since " + (from || "(no previous release)") + ":", ""];
  if (!from) return out.concat("None listed: no previous release to compare.").join("\n");
  let any = false;
  for (const path of paths) {
    const newText = show(to, path);
    const oldText = show(from, path);
    const lines = diffLocks(oldText ? parseLock(path, oldText) : new Map(), parseLock(path, newText));
    if (!lines.length) continue;
    any = true;
    out.push(`${path}${oldText ? "" : " (new)"}`, ...lines, "");
  }
  if (!any) out.push("No lockfile changes.");
  return out.join("\n").trimEnd();
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const [from, to] = process.argv.slice(2);
  if (to === undefined) {
    console.error("usage: lockfile-changes.mjs <from-ref> <to-ref>");
    process.exit(2);
  }
  console.log(report(from, to));
}
