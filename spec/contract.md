# Charter Protocol — Contract v0.1

**Status:** draft (pre-v1)
**Date:** 2026-05-08 (roles amended 2026-07-22 — face/vault split)
**Scope:** the wire-level contract between the four Charter-aware roles. Clauses, methods, deny responses, audit events, authorisation. Implementation lives elsewhere: Signet's bunker (`signet-app`) is the canonical enforcement implementation.

---

## What this document is

The Charter protocol is the wire surface that:

- A **guardian app / Charter dashboard** writes against (to issue / amend / revoke clauses for a dependant).
- A **consumer app** (game, browser app, anything that signs in via a ward's Signet) reads against (sign requests get refused with structured deny responses; audit events surface decisions back to the guardian).
- A **bunker** enforces (Signet's NIP-46 server is the v1 implementation; other bunkers can implement the same contract).

This document specifies **what data crosses the wire and what shape it has**. It does not specify UI, internal data layout, or implementation language.

If you're building a game and want it to be Charter-aware, this is the document to read. If you're building a wardship dashboard (a guardian's Charter dashboard), this is also the document. The Charter consumer SDK (when one exists) will be a thin wrapper over this contract.

## Stability

- **v0.x:** unstable; field names + shapes can change. Do not ship consumer apps against v0.x outside of co-developed integration partners (e.g. ExampleGame as the marquee P1 integration).
- **v1.0:** stable. Wire breaking changes after v1.0 require a `v` field bump and migration guidance.

The schema-version field on every clause carries the version (currently `v: 1` for all clauses).

## Roles

| Role | Meaning |
|------|---------|
| **Guardian surface** | The app the guardian *converses with*: the one inbox where every ask lands (time extensions, app/install requests, sign-in exceptions) and where clauses are authored. The canonical implementation is the **Charter console** — the MyCharter web app (`apps/charter-app`, charter.mysignet.app) plus its native carrier APK (`android/carrier`) for reliable wake. Other surfaces can implement the same wire. |
| **Vault** | The custody + signing engine: holds the guardian (and dependants') keys and signs the surface's rulings — **silently**; the vault never prompts for wardship decisions. **Signet** is the vault (embeddable inside the Charter app for Charter-only families, standalone for Nostr-native families). During bootstrap, MyCharter's local browser key fulfils this role; custody hands up to Signet (see the 2026-07-22 face/vault design). |
| **Bunker** | The NIP-46 server (Signet's, in the vault) that enforces clauses at sign-time. |
| **Consumer app** | A game (or any app) that the ward signs into using their Charter-managed Signet identity. Reads structured deny responses, enforces its own in-app clauses when Charter-aware, and emits asks it cannot decide to the guardian surface. |

> **One surface, one vault (design decision 2026-07-22).** The full rationale —
> four-layer reversibility, the never-prompts rule, embeddable packaging — is in
> `docs/superpowers/specs/2026-07-22-approvals-architecture-face-and-vault-design.md`.
> Earlier drafts of this contract named Signet as "the guardian app" that
> approves; that role is now split as above. Nothing on the wire changes: asks
> are gift-wraps addressed to the guardian pubkey, whoever renders them.

> **Wardship lexicon.** Charter's relationship model is *wardship*: the adult is
> the **guardian**, the minor is the **ward**. This wire contract keeps the
> protocol / data-model terms **`dependant`** and — in the multi-child model —
> **`child`** as the on-wire name for the ward, i.e. *a ward == a `dependant` ==
> the `subject` pubkey*. The code identifiers (`dependantId`, `subject`,
> `multi_child`, `per-child`) stay byte-stable across repos; only the
> human-facing vocabulary is guardian/ward.

## Clauses

A **Charter** is the bundle of bounded permissions a guardian grants to a dependant for a specific interaction context. The unit of permission is a **clause**.

Charter v1 ships one clause; the others are reserved namespaces:

| Clause | Status | Purpose |
|--------|--------|---------|
| `schedule` | **v1 implemented** | When the dependant may sign — weekly windows + per-date overrides + paused state. |
| `budget` | **v1 implemented (device-enforced)** | How much per-day / per-week time is allowed. Enforced by `charterd`, not at bunker sign-time. |
| `spend` | reserved | Spend caps + approval thresholds. |
| `content` | reserved | Rating cap + category filters. |
| `comms` | reserved | Friend allowlist + voice/DM permissions. |

Clauses can attach at two scopes:

- **Per-origin:** on a `RememberedGrant` for a specific (dependant, scope, origin) tuple. "Tom can play Roblox 4-8pm".
- **Dep-default:** on the dependant record itself, applied to ANY sign request that doesn't have a per-origin override. "Tom can't game after 9pm, period."

Per-origin and dep-default of the same clause type compose by **intersection**: per-origin can never extend the dep-default's allowed envelope. (See Sign-time enforcement.)

## Clause data shapes

### Schedule (v1)

```ts
interface GrantSchedule {
  v: 1;
  /** IANA timezone identifier (e.g. "Europe/London"). Required.
   *  Stamped at issue time; stays consistent across devices regardless
   *  of the receiving device's local tz. Both clock-times AND
   *  override-date keys are interpreted in this tz. */
  tz: string;
  /** When set, blocks ALL signs while the schedule is active. */
  paused?: boolean;
  /** Recurring weekly windows. Empty / missing = no weekly windows. */
  weekly: WeeklySchedule;
  /** Per-date overrides (`YYYY-MM-DD` keys, in `tz`).
   *  Replace the weekly entry for that date entirely. Empty array =
   *  blocked all day. Omit the date key to fall through to weekly. */
  overrides?: Record<string, ScheduleWindow[]>;
  /** Unix seconds — when the guardian issued the schedule. Used for LWW
   *  during cross-device sync (see Sync). Carried in audit events. */
  issuedAt: number;
}

interface WeeklySchedule {
  mon?: ScheduleWindow[];
  tue?: ScheduleWindow[];
  wed?: ScheduleWindow[];
  thu?: ScheduleWindow[];
  fri?: ScheduleWindow[];
  sat?: ScheduleWindow[];
  sun?: ScheduleWindow[];
}

interface ScheduleWindow {
  /** "HH:MM" (00-23, 00-59) in the schedule's `tz`. */
  start: string;
  /** "HH:MM" — must satisfy `start < end` strictly. No midnight
   *  crossings (split into two day-bound windows). */
  end: string;
  /** Named-time id (see §Times). Absent = Free time. A tagged window runs
   *  that time's posture; where it overlaps an untagged window it wins
   *  (carves). Additive at v1: a pre-times ward ignores it and runs the
   *  window as Free time (version-gated guardian-side). */
  time?: string;
}
```

**Empty-vs-paused:** `weekly = {}` and no overrides means a no-op (always allowed; matches absence of schedule). `paused: true` means everything blocked. The two states are distinct.

**Validation invariants:**
- `tz` must round-trip through `Intl.DateTimeFormat` without RangeError.
- `start` and `end` must match `^([01]\d|2[0-3]):([0-5]\d)$`.
- `start < end` strictly. Zero-duration / inverted windows are invalid.
- Override date keys must match `^\d{4}-\d{2}-\d{2}$` and parse as a real calendar date.

### Budget (v1 — device-enforced)

The `budget` clause is **device-enforced**: the bunker validates + stores it like
`schedule`, but (unlike a sign-time clause) it does **not** emit a sign-time
`clause_blocked:budget` deny — the bunker holds no usage state. Charter for Linux
(`charterd`) caches the signed clause, accounts **active** session usage, and
enforces `effective = min(window-left, quota-left)`.

```ts
interface GrantBudget {
  v: 1;
  /** IANA timezone — day/week resets happen at local midnight in this tz. */
  tz: string;
  /** Per-day cap in minutes. Absent = no daily cap. */
  dailyMinutes?: number | null;
  /** Per-week cap in minutes. Absent = no weekly cap. */
  weeklyMinutes?: number | null;
  /** Week boundary for the weekly reset. Default 'mon'. */
  weekStart?: 'sun' | 'mon';
  /** When true, blocks all time (quota = 0). Distinct from absent. */
  paused?: boolean;
  /** Soft tombstone — guardian revoked the budget (no constraint). */
  revoked?: boolean;
  /** Unix seconds — LWW + rollback protection (monotonic per kind). */
  issuedAt: number;
}
```

**Reset semantics:** daily at 00:00 local-tz; weekly at 00:00 local-tz on
`weekStart`. `quota_left = min over present caps of (cap − used)`, saturating ≥0;
absent caps unconstrained; `paused` ⇒ 0; `revoked` ⇒ no constraint. Usage counts
**Active** time only (idle / locked / suspended / charter-frozen excluded) and
survives a daemon restart without refilling.

**Residual: a forward clock jump still consumes a reset.** The boundary above
is computed off the device's own wall clock, not a monotonic clock, because the
reset is defined in local wall-clock time (00:00 in `tz`) and has to be. If the
device's RTC is stepped forward across a day or week boundary — a wrong clock
found and corrected by NTP, a battery-dead RTC catching up on next boot, a ward
setting the date ahead by hand — the day/week rolls exactly once, same as at a
real boundary, and the counters it carried are gone. A later NTP correction
that steps the clock back down does **not** restore what that forward roll
consumed: there is no journal of a boundary crossed, only the counters
themselves, and once they have reset there is nothing to replay them from.
This is closed in one direction only: `issuedAt` rollback protection and the
`week_key_of` walk-back mean a clock going **backwards** cannot mint extra
quota or re-open a bucket that already closed, but a spurious **forward** jump
is not itself detected or corrected by the clause arithmetic — it is
accepted as a real boundary crossing, the same as `budget`'s and `buckets`'
shared day/week arithmetic. The Linux warden's usage ledgers add their own
guard against it (below): what a detected forward step rolled is set aside
and merged back when the clock returns.

**The usage ledger's own day/week keys are a separate high-water mark, with a
smaller, bounded residual.** The ward's day and week keys only move forward,
so a backward clock step never refills a quota. A clock that returns from a
future excursion of more than a day drops the key back without zeroing usage;
the next real midnight then resets normally. Setting the clock needs no root
on Linux: whoever answers the device's NTP query sets it, and a ward may run
their own router. So the Linux warden compares the wall clock with the boot
clock (`CLOCK_BOOTTIME`) against an anchor kept across reboots, and a forward
step of more than five minutes leaves the clock untrusted, even while it
reads as synchronised: the ledgers keep their counters and the spent time
set aside before the roll, and when the clock comes back what was spent
either side of the step is merged. It stays untrusted, across reboots, until
the clock comes back or a day of synchronised running has passed since the
step. Untrusted never locks, and an honest forward correction still rolls
the day at midnight. Residual: a forward-then-back cycle the warden cannot
see as a step (under five minutes, or held for a day of synchronised
running) can still gain one refill. Android's Device Owner blocks setting
the clock.

`charter_set_budget` / `charter_set_default_budget` mirror the schedule methods
`(dependantId, [...scope keys], GrantBudget | null)`; the device authenticates
the signed clause against the pinned guardian + monotonic `issuedAt` before
caching. A shared `budget_vectors.json` pins the arithmetic both repos load.

### Content (v1 — device-enforced)

The `content` clause is **device-enforced**, like `budget`: it does not emit a
sign-time `clause_blocked:content` deny — there is no per-request check at the
bunker. Charter for Linux (`charterd`: Firefox policy + DNS) and Android (a
DO-pinned DNS-filter `VpnService`) each cache the signed clause and enforce it
locally against the device's DNS / browser traffic. Unlike `schedule` and
`budget`, `content` is **machine-wide** — it is not routed per-child on
multi-child devices, even when it carries a `subject` (see Device-broker
transport, below).

```ts
interface GrantContent {
  v: 1;
  /** IANA timezone identifier. Optional — carried for parity with the other
   *  clauses; content enforcement is not itself time-of-day dependent. */
  tz?: string;
  /** Base posture: `allowlist` (only `parentAllow` + curator-admitted
   *  domains resolve) or `blocklist` (everything resolves except
   *  `blockCategories` + `parentDeny`). */
  posture: 'allowlist' | 'blocklist';
  /** Coarse, parent-set policy selector. NOT derived from a date of birth. */
  ageTier: 'young' | 'older';
  /** Curator pubkeys (hex) whose signed domain lists are a trusted input to
   *  an allowlist posture. Empty / missing = no curator lists subscribed. */
  curators?: string[];
  /** Curators required to jointly admit a domain into an allowlist.
   *  Default 2, floored at 1. */
  quorumN?: number;
  /** Category blocks (blocklist posture). Free-form category identifiers. */
  blockCategories?: string[];
  /** Google/Bing SafeSearch enforcement. Defaults ON when unspecified. */
  safeSearch?: boolean;
  /** YouTube restricted-mode level. Default `off`. */
  youtubeRestrict?: 'off' | 'moderate' | 'strict';
  /** Explicit per-domain overrides layered on top of posture + curator
   *  lists / category blocks. */
  parentAllow?: string[];
  parentDeny?: string[];
  /** When true, blocks ALL web (fail-closed) — checked BEFORE `revoked`, so
   *  a clause with both set stays locked. Distinct from absent. */
  paused?: boolean;
  /** Soft tombstone — guardian revoked the content clause: web goes
   *  unrestricted (no constraint), unless `paused` also wins. */
  revoked?: boolean;
  /** Unix seconds — LWW + rollback protection (monotonic per kind). */
  issuedAt: number;
}
```

**`parentAllow` and `parentDeny` precedence.** Both lists match a host and
all its subdomains. Between them the **longest matching entry wins, and a
deny wins a tie**: with `example.com` allowed and `chat.example.com` denied,
`chat.example.com` and its subdomains never load while the rest of
`example.com` does; with `example.com` denied and `school.example.com`
allowed, only the school's site loads. Whatever the guardian's two lists
decide outranks curators, categories and posture: a curator cannot admit a
subdomain of a denied site, and a guardian's allow lifts a narrower curator
or category block. Only when neither list matches does the posture decide.
`EffectiveWebPolicy` carries `parentDeny` as its own field alongside
`allowExceptions` (the allows not also denied), and so does the DNS plan,
so every enforcer can apply this rule; the shared vectors in
`content/content_vectors.json` pin it per host. A browser policy that
cannot express a deny inside an allowed site (Firefox's `WebsiteFilter`,
whose exceptions beat its blocks) narrows that allow to the bare host
rather than let the denied subdomain load.

`content` has **store_key 3** in the per-clause-kind rollback-protected clause
store. The full `ClauseKind` set (wire tag → store key) is `schedule` (1),
`budget` (2), `content` (3), `apps` (4), `learning` (5), `apprules` (6),
`tethering` (7), `update` (8), `lifeline` (9), `buckets` (10),
`maintenance` (11), `gift` (12), `standdown` (13), `listening` (14),
`alwaysavailable` (15), `debugging` (16), `times` (17), `connections` (18). Three device-local, non-clause slots share the same
rollback-protected store and never cross the wire: `100` (cached USAGE_SYNC),
`101` (the stand-down grace pin) and `102` (the install-window span). It is
parsed and evaluated by the
shared, pure `charter-content` crate (`GrantContent` → `EffectiveWebPolicy`,
no I/O, no clock) that both the Linux and Android enforcers call.

### Learning (v1 — device-enforced)

The `learning` clause designates **time-free learning apps**: focused time in
one credits a separate *learning* bucket instead of draining the screen-time
budget (homework must not cost leisure time). Device-enforced like `budget`;
the bunker validates + stores only. Attribution is by OS-side identity of the
**foreground window** (never window titles — those are page-controlled): site
apps are materialised on-device as resolver-pinned Chromium app windows whose
launcher cmdline carries `--class=charter-<id>` + the domain pin; native apps
match a root-owned executable path or flatpak id — EXCEPT a flatpak/bare-name
identity the device's own app inventory flags `userInstalled`, which never
credits the free bucket regardless of ownership (see `AppRef.userInstalled` in
the Apps section: the exe-ownership check alone cannot distinguish a genuine
system flatpak from a `flatpak install --user` impostor of the same app id).
Fail-closed: any attribution failure, absent/paused clause, or spent cap
charges the screen bucket.

```ts
type LearningAppKind = 'site' | 'native';

interface LearningApp {
  /** [a-z0-9-] slug — launcher filename + attribution marker. */
  id: string;
  label: string;
  kind: LearningAppKind;
  /** site: VERIFIED registrable-domain closure the app window may resolve
   *  (subdomains implied). Measured against the live site, never guessed. */
  domains?: string[];
  /** site: launch URL. */
  url?: string;
  /** native: absolute exec path, or flatpak app id. */
  exec?: string;
  /** native, ward-writable path (their own project): guardian-vouched —
   *  attribution honours it but the identity is advisory, not enforced. */
  trusted?: boolean;
}

interface GrantLearning {
  v: 1;
  apps: LearningApp[];
  /** Daily learning cap in minutes; absent = uncapped. Past the cap,
   *  learning time charges the screen bucket — learning apps never lock. */
  capMinutes?: number;
  /** Lift the whole policy (everything charges screen again). */
  paused?: boolean;
  issuedAt: number;
}
```

**Validation (fail-closed):** site apps require `url` + non-empty `domains`;
native require `exec`; ids must be [a-z0-9-] slugs. STATUS gains optional
`learningTodaySecs` (absent when no clause is in force — pre-learning payloads
stay byte-identical). **Boundary (v1):** the learning bucket does not survive a
screen-time lock — once the ward is locked, the whole session is locked,
learning apps included. "Lock-except-learning" is a possible v2.
`learning_clause_vectors.json` pins producer (TS) and consumer (Rust) — the
same file asserts both sides.

**The site-app runtime (device behaviour, Linux — no wire effect).** Charter
installs a Chromium-family browser on a ward's machine so site apps can run
resolver-pinned. That makes it a **runtime, not a browser**: Firefox is the
ward's browser and the only one Charter can govern (`policies.json`); there is
no Chromium managed-policy renderer. So **while a child has any site app in
force, an unsanctioned Chromium-family process of theirs is terminated** by the
same sweep that enforces `appRules`. This is implied by the clause rather than
being a separate control — a "block Chromium too" toggle is one a guardian can
forget, and forgetting it leaves an ungoverned browser beside a governed one.
Native learning apps do not trigger it; withdrawing every site app lifts it.

**Sanctioned** means the process's argument **multiset** equals exactly what the
device rendered for that app — same tokens, no extras, nothing missing — with
`--user-data-dir` checked for presence and uniqueness only. Multiset rather than
sequence so a browser reordering its own argv cannot un-sanction a child's
homework window mid-lesson. Renderer/GPU children inherit their browser's
sanction by ancestry. The **resolver pin is the boundary; the class marker is
only the meter**: a ward who retypes a sanctioned command line by hand gets the
same sandbox, which is why an approximate match must never be accepted — a
genuine marker beside a permissive pin would otherwise be an unpinned browser
whose time was free. A sanctioned window also survives an **explicit** `appRules`
block naming the runtime binary, so a family whose runtime is Chrome and who
also block Chrome do not thereby kill their child's educational windows.

STATUS gains optional `siteRuntimeMissing: true` — set only when site apps are
in force and no runtime is installed, so nothing can open. Reported because the
alternative is silence: the device retries forever, and a guardian who ticks a
site and sees nothing happen has no way to find out why.

### Time buckets (v1/v2 — device-enforced)

The `buckets` clause (wire tag `"buckets"`, store key `10`) gives a NAMED SET
of apps its own **daily and/or weekly allowance** — "Play is an hour a day",
"Play is five hours a week", or both at once. It generalises the `learning`
bucket: where learning time is FREE (it never drains the day), a bucket here
is CAPPED. Replace-the-set like `appRules`, so it reuses the per-(subject,
kind) monotonic `issuedAt` rollback protection with no per-bucket store
keying.

**Spending a bucket closes THAT BUCKET, never the device.** The ward keeps the
rest of their day — homework, messages, whatever they were half-way through —
and only the bucket's own apps stop. That is the difference between "games are
done for today" and "your computer is confiscated", and it is why this is not
expressed as a second device lock. When a bucket carries both a daily and a
weekly cap, they are **independently binding** — never summed or averaged —
so whichever axis exhausts first closes the bucket.

Members carry the same identity vocabulary as `appRule.pkg`, so a bucket
listing a laptop's games never matches anything on a phone — "limit this on his
laptop only" needs no per-device setting.

```ts
interface AppBucket {
  /** Stable [a-z0-9-] slug — the key the device's day/week counters live under. */
  id: string;
  /** The name the family uses for it ("Play"). */
  label: string;
  /** On-device identities: Android package id, or Linux exec path / flatpak id. */
  apps: string[];
  /** The bucket's daily allowance, in minutes (1..=1440). At least one of
   *  dailyMinutes/weeklyMinutes is required; both may be set. */
  dailyMinutes?: number;
  /** The bucket's weekly allowance, in minutes (1..=10080). */
  weeklyMinutes?: number;
}

interface GrantBuckets {
  v: 1 | 2;
  buckets: AppBucket[];
  /** Lift every bucket (nothing is capped) without deleting the set. */
  paused?: boolean;
  /** Week-start day for the weekly axis: 'sun' | 'mon'. Absent = 'mon' —
   *  mirrors GrantBudget.weekStart. */
  weekStart?: 'sun' | 'mon';
  /** IANA tz the day/week boundary is computed in — same discipline as `budget`. */
  tz: string;
  issuedAt: number;
}
```

**Versioning rule (compat) — `v: 2` adds the weekly axis.** `dailyMinutes`
went from required to optional; `weeklyMinutes` (1..=10080) is new; **at least
one of the two is required per bucket**. The device accepts both `v: 1` and
`v: 2` bodies. **Producer rule:** MyCharter emits `v: 1` whenever every bucket
in the set has a `dailyMinutes` value (so an unchanged all-daily set stays
byte-identical to what a pre-weekly ward already understands); it emits `v: 2`
the moment **any** bucket in the set is **weekly-only**. A pre-weekly ward does
not recognise `v: 2` and — per the buckets fail-open doctrine above — caps
**nothing** until it updates: honest and never confiscating, and surfaced in
the editor's parity note. **Week convention is identical to the `budget`
clause**: the same `week_key_of` calendar-day walk-back to `weekStart`
(default `mon`), computed in the enforcement tz.

**Attribution** is by the **foreground window**, reusing the `learning`
clause's probe and the `appRules` identity matcher — so what is metered is
exactly what is stopped. An app merely running in the background spends
nothing. Bucket time is ALSO ordinary screen time: an hour of Minecraft is an
hour of Play *and* an hour of the day's budget. The device now credits a
week-keyed meter (`bucket_week_secs`) beside the existing day meter
(`bucket_today_secs`), zeroed on the week roll — one attribution, two ledgers.

**Group extension pool ("ask for more Play time" / a gift to a group).** A
granted `time.extend` or `gift` naming this bucket (see below) lands in a
per-group, today-only additive pool: `ExtensionLedger::apply_bucket(now,
reqId, minutes, bucketId)`, read back via `bucket_extra_secs(now, bucketId)`.
It shares the ledger's one idempotent-by-`reqId` applied-list with the
whole-device `schedule`/`budget` pools (so a single `reqId` can never land in
both), but is keyed by bucket id in its own map — a sibling pool, never a
variant of the whole-device `Dimension` enum. The **effective spent** the
device evaluates per axis is `spent − extra`: the extra **lifts BOTH the
daily and weekly wall today** —
granting "Play" 20 extra minutes gives 20 minutes of headroom against whichever
axis (or both) is currently binding, not a separate third pool.

**Fail-safe direction (deliberately opposite to `learning`):** a paused,
malformed or unparseable `buckets` body caps **nothing**. `learning` fails to
`Screen` because an error must never make time *free*; a cap fails to *open*
because an error must never *confiscate* an app the ward is entitled to.
Neither lets an error quietly favour the enforcement side. Validation is
fail-closed on both ends: slug ids, unique per clause, 1–32 char label, 1–64
apps, `dailyMinutes` in 1..=1440, `weeklyMinutes` in 1..=10080, at least one of
the two present, `v == 1 || v == 2`.

**Privacy boundary:** enforcement needs the DEVICE to count per-app time
locally; it does not need to report it. STATUS may carry per-BUCKET seconds
("Play: 45m of 60m") and **never** per-app minutes — per-app detail is where
reflection tips into monitoring (see the per-device design memo). STATUS gains
optional `groups?: [{ id, daySecs, weekSecs }]` (spent seconds, day- and
week-keyed, capped at 12 entries — mirrors `MAX_BUCKETS`) so the guardian's app
can show progress on both axes ("Play: 45m of 60m today · 2h10 of 5h this
week"). Absent until a `buckets` clause is in force; a payload somehow
claiming more than the cap is **truncated on parse, not rejected** — losing an
otherwise-trustworthy STATUS over a malformed tail would hide real numbers the
guardian is owed.

A weekly-only bucket, wire example (MyCharter emits `v: 2` because the set has
no `dailyMinutes` at all):

```jsonc
{
  "v": 2,
  "buckets": [
    { "id": "play", "label": "Play", "apps": ["com.mojang.minecraftpe"], "weeklyMinutes": 300 }
  ],
  "weekStart": "mon",
  "tz": "Europe/London",
  "issuedAt": 1732550400
}
```

And the matching STATUS excerpt:

```jsonc
{ "groups": [ { "id": "play", "daySecs": 1320, "weekSecs": 4800 } ] }
```

### Gifted time (v1 — device-enforced)

The `gift` clause (wire tag `"gift"`, store key `12`) is minutes the guardian
gave **without being asked**. It exists because a GRANT must echo a pending
REQUEST (`verify_grant` rejects any grant whose `reqId`/`nonce` does not bind to
one), so answering an ask was the ONLY way to add time: with nothing
outstanding — or having said no and thought better of it — a guardian's only
lever was editing the `schedule`, i.e. rewriting a standing rule to settle a
one-off.

```ts
interface GiftBody {
  v: 1;
  issuedAt: number;
  /** Unique per gift — the device ledger applies each id exactly once. */
  id: string;
  minutes: number;
  /** Unix seconds; end of day in the CHILD's tz. Dead after this. */
  expiresAt: number;
  /** The named-times bucket this gift tops up. Absent = the whole-device
   *  schedule/budget pool, exactly as before named times existed. */
  groupId?: string;
  /** The TIME these minutes buy (§Times): a named-time id. Absent = Free
   *  time, byte-identical to before. Lands in that time's own extension
   *  pool; out of any window the device then runs that time's posture.
   *  Unknown id on a times-aware ward ⇒ no extra time (fail-safe); a
   *  pre-times ward ignores the field and lands the minutes as Free time,
   *  the same documented gap as `groupId`. */
  time?: string;
}
```

**Additive, not replace-the-state** — the one clause that is. A gift lands in
the same today-only `ExtensionLedger` a granted `time.extend` does (to the
enforcer the two are the same thing, so the lock math, the time-left readout
and STATUS need no new cases), and that ledger is idempotent by id. The clause
is re-read every tick, so `id` — not the clause slot — is what keeps one gift
to one application; a SECOND gift is a new id and therefore genuinely adds
again. Gifts are accepted **by id, not latest-wins**, so the per-(subject,
kind) `issuedAt` floor does **not** apply to them: relays serve newest first,
and the newer of two gifts would otherwise shut out the older. A gift still
needs a valid signature from the pinned guardian, must not predate the
pairing, and is refused once its `expiresAt` has passed. Replay protection is
by id: a device remembers each applied gift's `id` until that gift expires,
so a replayed gift is either remembered or already dead.

**Gift id retention.** A device remembers a gift's `id` for at most
`172800` s (2 days) after its `issuedAt`, so it refuses a gift whose
`issuedAt` is more than `172800` s before its clock, and one whose
`expiresAt` is more than `172800` s after its `issuedAt`. The guardian sends
`expiresAt` at the end of the ward's day (at most 25 hours after
`issuedAt`), well inside this. A release does not forget used ids: every gift
the device holds, applied or not, is retired and its `id` kept until the gift
expires, so a release and re-pair cannot apply one gift twice, and a gift
still waiting at the release is never applied. A retired `id` is refused
unless it is the gift the slot already holds. If the device's record of gift
ids is damaged (present but unreadable), it is started again and every gift
whose `issuedAt` is before that moment is refused: the ids it held are lost.
The new record is saved at once, so that moment does not move on, and the
damaged one is copied aside (`103.json.damaged`) and logged; if the save
fails, the first such moment holds until the process ends.

Because the clause slot holds only the latest gift, a device files each
accepted gift under its `id` (a device-local record, store key `103`; a
release keeps it, with every gift in it retired), and keeps it until the
gift is applied to a durable extension ledger or expires. Two gifts in one poll, in either order, an older gift
arriving after a newer one, or a restart between acceptance and application
therefore lose nothing. Wardens apply every live filed gift, not just the
slot's (`charter_spine::gifts`). Every other clause kind in one poll is
filed oldest `issuedAt` first.

**Which pool** is the DEVICE's call, never the guardian's: minutes charged to
the budget pool while a closed window is what is holding the ward out would
never unlock anything (the same M7 routing the ward's own ask uses). Locked on
`schedule` ⇒ the schedule pool; otherwise the budget pool.

**Fail-safe direction (as `maintenance`, opposite to `buckets`):** this clause
LOOSENS enforcement, so every uncertainty resolves to *no extra time* — wrong
`v`, an empty `id` (nothing to deduplicate on, so it would top up forever),
`minutes` of 0 or above `MAX_GIFT_MINUTES` (1440), or an `expiresAt` at or
before now. `expiresAt` is exclusive, and it is what stops a phone that spent
the evening offline waking tomorrow to yesterday's half hour.

**`groupId` — give time to a named bucket.** Present ⇒ the minutes land in
that bucket's own per-group pool — `ExtensionLedger::apply_bucket(now, reqId,
minutes, bucketId)`, keyed separately from (never a variant of) the
whole-device `Dimension::Schedule`/`Dimension::Budget` pools; absent ⇒ exactly
today's behaviour, unchanged. Stays `v: 1` — the field is additive and the body
does not deny unknown keys, so **an old ward simply ignores `groupId` and
lands the gift as device time anyway**. That is documented and deliberate: it
errs generous
(never "Mum gave me time and nothing happened"), and the gap closes on its own
the moment the ward updates — worth noting in the guardian's parity copy, not
worth gating the whole gift on.

### Stand-down — "finish up now" (v1 — device-enforced)

The `standdown` clause (wire tag `"standdown"`, store key `13`) is the guardian
saying **finish up now, then you're done for today**. It is the inverse of
`gift`, and the two are deliberately symmetric: where a gift ADDS minutes, a
stand-down CAPS them.

```ts
interface StandDownBody {
  v: 1;
  issuedAt: number;
  /** Unique per stand-down — the device pins first-sight against this. */
  id: string;
  /** Unix seconds; end of day in the WARD's tz. The midnight lapse. */
  expiresAt: number;
  /** Seconds of warning owed before the lock lands. Device clamps to 1..=600. */
  graceSecs: number;
}
```

**Both wardens enforce it** (Android 0.5.0+, `charterd` 0.4.0+). An OLDER warden
takes the clause, ignores it, and keeps reporting the ward as allowed — so a
family mid-upgrade can see a locked phone beside an "allowed" laptop. The grace
rule is shared (`charter_spine::standdown`) rather than reimplemented per
platform, because first-sight pinning is easy to get subtly wrong in ways that
only show up as a lock that never lands.

**Not a second kind of lock.** A stand-down caps the ward's remaining time at
`graceSecs` and then holds it at zero, so everything downstream is the machinery
that already exists: the 60-second warning already emitted by the enforcer fires
as the warning, the time-left readout counts down so the ward *watches* the
grace elapse rather than being told about it, and at zero the ordinary lock
appears — with the learning exemption, the lifeline and break-glass all
unchanged. A separate lock path is where a ward gets trapped, so there isn't
one. `LockReason` gains `StandDown` (STATUS `lockReason: "standdown"`) purely so
the ward is told *which* wall she met: a spent budget waits for tomorrow, a
closed window waits for the window, but a stand-down waits for a **person**.

**Replace-the-state, and lifting is the same clause.** "Allow back on" publishes
a stand-down whose `expiresAt` is **at or before its own `issuedAt`**. One code
path calls and clears, and because the per-(subject, kind) monotonic `issuedAt`
floor orders them, a lift can never be reordered behind the call it lifts. The
device recognises a lift by that relation — `expiresAt <= issuedAt` never
stands — NOT by comparing `expiresAt` with its own clock: the relation compares
the guardian's clock with itself, so a device running minutes behind her cannot
misread the message that frees the ward as a fresh stand-down (and, past the
grace, lock her with it).

**The lapse is device-held.** A stand-down claiming to stand longer than
`MAX_STANDDOWN_LIFE_SECS` (36 h) past its own `issuedAt` does not stand at all.
The honest maximum is "the rest of today" in the ward's tz; anything beyond it
is a client bug, and doubt fails open — never into a week-long lock.

**Precedence: the cap is applied AFTER both extension pools.** That ordering is
the entire reason a `gift` cannot quietly undo a deliberate stand-down — no
special case, just the order of operations. An unbounded charter (no clauses at
all) is capped too, so a ward with no rules is still stoppable.

**The grace clock belongs to the DEVICE, not the guardian.** The lock instant is
deliberately absent from the wire. The device pins the moment it FIRST saw a
given `id` and counts from there, persisted in device-local store key `101`
(`{"id":…,"startedAt":…}` — not a clause; nothing signs it and it never crosses
the wire). Were the instant stamped `issuedAt + graceSecs`, relay transit would
eat into the warning and a phone that spent an hour offline would reconnect and
cut the ward off with none at all. Persisting it is the symmetric requirement: an
in-memory pin would restart the grace on every boot, so the lock would never
land.

**Fail-safe direction (OPPOSITE to `gift`, and this is the point):** this clause
TIGHTENS enforcement, so every uncertainty resolves to *no lock* — wrong `v`, an
empty `id` (nothing to pin first-sight against), or an `expiresAt` at or before
now. The governing principle is that doubt must never invent a state harsher OR
looser than what the guardian signed; both directions land on the standing
charter. This direction matters more than the gift's: a malformed clause that
locks a ward out of her own phone while her guardian believes she is fine is a
worse failure than one that leaves her alone, and the guardian can see it did not
apply and simply try again. `graceSecs` is CLAMPED rather than refused (0 ⇒ 60,
above 600 ⇒ 600) — zero would cut her off mid-sentence and an absurd value would
mean the stand-down never arrives, and neither is worth discarding the clause
over.

### Apps (v1 — device-enforced)

The `apps` clause (wire tag `"apps"`, store key `4`) is the **standing per-app
policy** for one child: `blocklist` blocks `blocked`; `allowlist` runs ONLY
`allowed` (everything else suspended). It is independent of the time lock — a
blocked app stays blocked during allowed screen time. `paused` lifts the whole
clause (the guardian surface's "off").

```ts
type HoldState = 'allowed' | 'blocked';

/** A time-boxed departure from the standing lists, for ONE app. */
interface AppHold {
  /** On-device identity — the same vocabulary as AppRule.pkg. */
  pkg: string;
  state: HoldState;
  /** ABSOLUTE unix seconds. The hold ends AT this instant. */
  untilUnix: number;
}

interface GrantApps {
  v: 1;
  posture: 'blocklist' | 'allowlist';
  blocked?: string[];
  allowed?: string[];
  paused?: boolean;
  /** Time-boxed overrides of the lists above; omitted when empty. */
  holds?: AppHold[];
  /** Presentation hint: apps the guardian surface should offer an "ask to
   *  open" affordance for, instead of a flat block. Every listed pkg MUST
   *  also be in `blocked`. */
  askFirst?: string[];
  /** Apps the device REMOVES from the ward's surface entirely ("Remove from
   *  device"): gone from the launcher, drawer and Settings as if
   *  uninstalled; put back when dropped from this list. Independent of
   *  posture and NOT lifted by `paused`. */
  hidden?: string[];
  issuedAt: number;
}
```

**`hidden` — remove from device (ward Kintrinsic ≥ 0.6.10 / versionCode 41,
Android only).** A tablet ships full of OEM apps nobody asked for, and since
0.6.9 a ward device refuses USB debugging by construction, so there is no cable
to clean it with — the warden's own Device Owner power is the only honest tool.
Every pkg in `hidden` is hidden with `setApplicationHidden` (it vanishes from
the launcher, the drawer and Settings' app list as if uninstalled; storage on
the system partition is unaffected either way), and un-hidden the moment the
guardian drops it from the list — the warden remembers what it hid so a later
clause can undo it, and keeps reporting hidden apps in the STATUS inventory
(`AppRef.hidden`) so the guardian can list them to put back. It is a **device
tidy, not a time-of-day policy**: independent of `posture`/`blocked`/
`allowed`, and deliberately **not lifted by `paused`** — pausing app blocks for
an hour must not make the junk reappear. The warden's deny-list (itself,
Settings, SystemUI, the dialer, the launcher, the IME) can never be hidden.
Additive at `v: 1`: an older warden ignores the field and the app simply
stays, gated by posture as before; guardian surfaces version-gate instead
(MyCharter: `wardenSupport.appHide`). charterd never hides apps (`linux:
NEVER`).

**Holds** exist because a guardian who wants a one-off ("let him on the browser
for an hour") otherwise has to edit a standing RULE and remember to put it back.
`untilUnix` is absolute rather than a duration for the same reason
`maintenance.untilUnix` is: a duration restarts every time the stored clause is
re-read, and the window never shuts. The expiry is enforced by the ward's own
device — never by a timer on the guardian's surface, which the OS freezes the
moment it is backgrounded.

**Resolution (fail-closed), recomputed every tick:** the device enforces
`effective_at(now)`, not the clause as authored —

1. drop holds with `untilUnix <= now`;
2. drop holds with `untilUnix > issuedAt + 24h` (`MAX_APP_HOLD_SECS`) — the
   fail-closed reading of an over-long LOOSENING is to refuse it;
3. drop past the 64th hold (`MAX_APP_HOLDS`);
4. apply the survivors in clause order (last writer wins per `pkg`): under
   `blocklist`, `allowed` removes from `blocked` and `blocked` adds to it; under
   `allowlist`, `allowed` adds to `allowed` and `blocked` removes from it;
5. `paused` beats every hold.

Enforcement downstream then reads posture + lists exactly as before. Because
resolution is level-triggered from an absolute instant, a reboot inside a hold
does not extend it by a second, and a device switched off for a whole hold comes
back to its standing rule with nothing to undo.

`holds` is **additive at `v: 1`**: a warden that predates it ignores the field
and keeps enforcing the standing lists rather than rejecting the clause. Guardian
surfaces version-gate the feature instead (MyCharter: `wardenSupport.appHold`,
ward Charter ≥ versionCode 36).

**`askFirst` — on-request apps (named times).** A **pure presentation hint**,
also additive at `v: 1`: apps the guardian surface should render as "Ask to
open" rather than a flat "Blocked". **Every `askFirst` pkg MUST also appear in
`blocked`** — enforcement reads `blocked` only and never consults `askFirst`,
so an on-request app is genuinely closed until asked-for and granted on every
warden, old or new. An old warden that has never heard of `askFirst` ignores
the field and keeps enforcing `blocked` exactly as before: blocked, no ask
button, fail **closed** — never fail open. An updated warden additionally
offers the ask affordance for exactly the same set, wired to the new `app.open`
op below.

```jsonc
{
  "v": 1,
  "posture": "blocklist",
  "blocked": ["com.mojang.minecraftpe"],
  "askFirst": ["com.mojang.minecraftpe"],
  "issuedAt": 1732550400
}
```

**Ward-facing:** an app that starts working and later stops working with nothing
on the phone explaining either moment is the silent change Charter's transparency
invariant forbids. Both edges are announced to the ward, and the end wording is
read from the resolved policy rather than assumed from the hold's direction.

**Linux (charterd ≥ 0.7.1).** The same resolved clause feeds the per-app
sweep (SIGTERM, then SIGKILL for a process still running two ticks later)
alongside `appRules` and spent buckets — the shared
`GrantApps::effective_at` does the resolving, so a hold ends at the same
instant on every platform. Two Linux-specific rules:

- **`allowlist` is scoped to the machine's own app inventory** (the identities
  STATUS reports and the guardian ticked): every inventory app not on the
  resolved `allowed` list is blocked, and ONLY inventory apps. Android's
  "everything else" is the enumerable launchable-package set; on Linux the
  sweep kills processes, so the set must be enumerable too or an allowlist
  would take down the session itself. An empty inventory blocks nothing.
- **Sanctioned learning windows survive any blocked pkg** (the existing
  `sweep_decision` rule), so an allowlist that omits the browser cannot kill a
  child's pinned homework window.

Before 0.7.1 charterd stored this clause and never read it — the standing
lists and holds alike were Android-only. Guardian surfaces gate on charterd
0.7.1 / versionCode 701.

**The inventory itself, and `AppRef.userInstalled` (charterd ≥ 0.7.5, honest
attribution).** STATUS's `apps` (`AppRef[]`) is built by scanning `.desktop`
launcher dirs for `pkg` (resolved exec path or flatpak app id) + `label`,
skipping hidden/non-Application/Charter's-own/no-`Exec` entries. Two dir sets
are scanned, and every entry carries which one it came from:

```ts
interface AppRef {
  pkg: string;
  label: string;
  /** true only for an entry from a ward-writable scan dir; absent (root-owned) otherwise. */
  userInstalled?: boolean;
  /** true while the warden hides this app under the `apps` clause's `hidden`
   *  list (ward Kintrinsic ≥ 0.6.10). Reported from the warden's own memory
   *  of what it hid, so the guardian can still list it to put it back. */
  hidden?: boolean;
}
```

- **Root-owned** (unflagged): `/usr/share/applications`,
  `/var/lib/flatpak/exports/share/applications` (system flatpaks).
- **Ward-writable** (`userInstalled: true`): the managed user's own
  `~/.local/share/applications` and
  `~/.local/share/flatpak/exports/share/applications` (`flatpak install
  --user`) — so the guardian can SEE a ward-installed launcher (Prism,
  MultiMC, any `--user` flatpak) exist at all, which the pre-0.7.5 inventory
  never scanned. Flagging is what makes showing a ward-writable entry safe:
  the guardian is told plainly it came from the ward's own writable area, not
  presented as if it were an inventory the ward has no way to have altered.
  When the identical resolved identity appears from both a root dir and a
  managed user's dir, the root-owned entry wins (unflagged) — a ward cannot
  launder a root identity's trust by dropping their own copy of the same
  `.desktop` file into their writable dir.

**The `userInstalled` asymmetry (extends §Learning's ownership rule).** A
`learning` app whose identity is flagged `userInstalled` in the inventory
**never credits the free learning bucket**, even when its running process
looks enforcement-grade. This closes a hole the exe-ownership check (below)
cannot: a real system flatpak and a `flatpak install --user` impostor of the
*same* app id land on the identical `app-flatpak-<id>-<pid>.scope` cgroup and
the identical root-owned `/usr/bin/bwrap` — nothing about the *running
process* tells them apart. The inventory's own knowledge (which dir the
`.desktop` entry came from) is the only signal that can. **Capping and
blocking are UNAFFECTED** — restricting a user-installed identity is
self-harm only, never a way to make time free, so `appRules`/`buckets`
enforcement reads the same `pkg` exactly as before.

A guardian-vouched (`trusted: true`) learning app is **exempt from this gate**
— the same exemption the ownership check already gives it. A parent who runs
`flatpak install --user` for their child and then deliberately ticks that
exact app as learning has vouched for it themselves; charging it to the
screen budget anyway would be the "learning never worked and said nothing"
failure class, reproduced by the very control meant to prevent it.

**An UNKNOWN inventory is not an EMPTY one.** Until the device's inventory
scan has answered at least once, this gate has nothing to consult — and a
ward can arrange exactly that with no privilege (a hung FUSE mount at
`~/.local/share/applications` wedges the scan, which times out and backs
off). While the inventory is unknown, the learning arm that DEPENDS on it
fails **closed** to screen time — learning's documented fail direction —
rather than reading the absent set as "nothing here is user-installed" and
handing the impostor free time. The `trusted` exemption and the arms gated by
exe ownership never consulted the inventory and are unaffected.

### App rules (v1 — device-enforced)

The `appRules` clause (wire tag `"apprules"`, store key `6`) governs **specific
apps/games** (as opposed to the whole-device `schedule`). One clause carries the
child's FULL per-app rule set — replace-the-set semantics like `learning`, so it
reuses the per-(subject, kind) monotonic `issuedAt` rollback protection with no
per-app store keying. Each rule blocks an app outright and/or constrains it to
its own allowed hours (a `GrantSchedule`, so the same tz-aware evaluator governs
it, on top of the device schedule).

```ts
interface AppRule {
  /** On-device identity: Android package id, a Linux exec path / flatpak id,
   *  or a Linux `cmdline:` id (see "Identity vocabulary" below). */
  pkg: string;
  /** Display name (guardian-facing); advisory. */
  label?: string;
  /** Blocked outright — may never open, regardless of schedule. */
  blocked: boolean;
  /** Optional allowed-hours; usable only INSIDE these windows. */
  schedule?: GrantSchedule;
}

interface GrantAppRules {
  v: 1;
  rules: AppRule[];
  issuedAt: number;
}
```

**Enforcement (fail-safe):** the device evaluates each rule at every tick —
`blocked` wins outright; otherwise an app with a per-app schedule is usable only
when that schedule is Open/Unbounded, and Blocked when Locked or the schedule
won't parse (never fail-open). Blocked/out-of-window apps are suspended (Android
`DevicePolicyManager`) or closed (Linux: SIGTERM, then SIGKILL through a pidfd
if the process is still running two ticks later; it is reported closed only
once it has gone). Apps with no rule are unaffected by this clause.

**Linux lock and the escape sweep.** A Linux lock freezes the ward's whole
user slice. A job the ward scheduled with cron or `at` runs outside it, in the
system slice, so while the ward is locked (and before the lock is shown)
whatever they started outside their slice is SIGKILLed, in passes repeated
until two in a row find nothing, bounded in count and time; a fork chain
faster than the bound is taken up on the next tick, and the journal says so.
What is the ward's is judged by the audit login uid, which `pam_loginuid`
sets for cron and `at` jobs and the ward cannot change: a guardian's
`sudo -u`, a service running as the ward, another user's slice, a session
scope and anything carrying uid 0 are spared. Setup closes the source by
naming the wards in `cron.deny` and `at.deny`.

**Identity vocabulary (the `pkg` string, Linux ≥ 0.7.5 / versionCode 705).**
`pkg` is a bare string in one of three forms — no wire-shape change, the
`AppRule`/`AppBucket` interfaces above are unchanged:

| Form | Example | Matches |
|---|---|---|
| Flatpak app id | `org.prismlauncher.PrismLauncher` | the process's cgroup scope |
| Exec path | `/usr/bin/minecraft-launcher` | the resolved exe or argv0, full path or basename |
| `cmdline:<substring>` | `cmdline:net.minecraft.client.main.Main` | a substring of any token in the process's own command line |

`cmdline:` names the **game, not the launcher**. Minecraft's real process is a
JVM, not the launcher that started it — `org.prismlauncher.PrismLauncher` or
`/usr/bin/minecraft-launcher` only ever matches whichever launcher happens to
be installed, and a ward can rename the binary, install a different launcher
(Prism, MultiMC, ATLauncher, Modrinth), or run `java -jar` directly with none
at all. `cmdline:net.minecraft.client.main.Main` matches the JVM's main class
regardless of how it was started, covering all of those at once and every
launcher that does not yet exist. Evading it means patching the jar — a
different order of effort than a rename.

The substring after the prefix must be **at least 8 characters** once
whitespace is stripped, matched case-sensitively against each NUL-split
`cmdline` token and the joined line. Shorter than that, it fails to recognise
the identity at all (`None`, no match) rather than under-matching — a needle a
handful of characters long would match almost any process on the machine,
turning a rule meant to name one game into an accidental blanket one. That is
a deliberate CAP on the vocabulary, not an enforcement decision: recognising
the form is pure, matching a live process against the needle is the
enforcer's job, same as the other two forms.

**Compatibility.** A pre-0.7.5 charterd does not know this form exists — it
compares `pkg` as a literal string against an exe path or a flatpak cgroup
scope, so a `cmdline:` entry never matches anything, on EITHER side. In a
`blocked`/capped list that is a loosening (the entry silently does nothing),
so it fails **open** there — the same direction every other version-gated
capability is required to fail. MyCharter version-gates offering the form at
all behind capability `cmdlineIdentity` (linux ≥ versionCode 705), exactly like
`wardenSupport.appHold` gates holds on old wardens.

### Times — Free time, Learning time and other named times (v1 — device-enforced)

The `times` clause (wire tag `"times"`, store key `17`) defines a child's
**named times**: kinds of screen time with their own posture. **Free time** is
the background — it has no entry here; it IS the standing `apps` / `content` /
`apprules` / `buckets` / `learning` clauses, and an untagged `ScheduleWindow`
runs it. A named time is run by a `ScheduleWindow` tagged with its `id`, or by
a `gift` / `time.extend` carrying its `id`. A device is in exactly one time at
any instant, or locked. Design rationale: `docs/times-design.md`.

```ts
type TimePosture = 'everythingExcept' | 'onlyThese';

interface NamedTime {
  /** [a-z0-9-]{1,32}; unique within the clause; never "free" (reserved). */
  id: string;
  /** Display name, 1..60 chars. */
  label: string;
  posture: TimePosture;
  // everythingExcept — departures from Free time (ignored under onlyThese):
  blockApps?: string[];   // additionally blocked (AppRule.pkg vocabulary)
  unblockApps?: string[]; // removed from Free time's `apps.blocked`
  denySites?: string[];   // additionally denied registrable domains
  undenySites?: string[]; // removed from Free time's `parentDeny` / category blocks
  // onlyThese — the whole statement (ignored under everythingExcept):
  apps?: string[];        // the only apps that run (plus the implied web runtime, below)
  /** The only sites that resolve: `LearningApp`s of kind `site` (id, label,
   *  url, verified `domains` closure) — the SAME shape and validation as the
   *  `learning` clause, so Linux renders each as a resolver-pinned window by
   *  the existing path and Android's DNS allowlist is the union of every
   *  `domains`. A bare domain could neither be launched nor pinned. */
  sites?: LearningApp[];
  /** Default false: time spent here drains neither the daily/weekly budget
   *  nor any bucket, and budget exhaustion does not lock this time. */
  countsAgainstBudget?: boolean;
}

interface GrantTimes {
  v: 1;
  /** Up to MAX_NAMED_TIMES (16); labels up to MAX_TIME_LABEL_LEN (60). */
  times: NamedTime[];
  issuedAt: number;
}
```

Replace-the-set, per child (sent identically to every device), LWW by
`issuedAt` under the usual per-(subject, kind) rollback protection. An
*only these* time with neither `apps` nor `sites` is valid on the wire and
runs nothing; guardian surfaces refuse to save one.

**Which time is it now** (device, every tick, from the device's own `schedule`
clause): take today's windows (the date override, else weekly). Inside a tagged
window ⇒ that time — two tagged windows overlapping resolve to the earlier
`start`, then array order (guardian surfaces refuse to emit the overlap).
Else inside an untagged window ⇒ Free time. Else locked by schedule. A tag
whose id the current `times` clause does not carry, or no `times` clause at
all, **locks that span** ("Nothing is set up for this time yet"): a named
window is a restriction relative to Free, and opening it as Free would grant
exactly what the guardian meant to withhold. An unparseable `times` body, or
one whose `v` is too high, is treated as absent — every tagged window locks,
untagged windows are unaffected.

**Per-time extension pools.** The `ExtensionLedger` gains pools keyed by
named-time id beside the existing whole-device `schedule`/`budget` pools
(which remain Free time's) and the bucket pools. Inside a window that is not
otherwise locked, the window decides and no pool burns. When the window's own
time cannot run — the device is **outside every window**, or the window's
time is Free (or a `countsAgainstBudget` named time) and the **budget is
spent** — the device falls through to the pools, in this order: Free's pool
for the dimension that is locking (schedule pool when outside every window,
budget pool when budget-locked — exactly today's M7 routing), then the named
time whose pool was most recently topped up and still has minutes, which the
device then runs as that named time; nothing left ⇒ locked. So "30 minutes of
Learning time" given at 17:30 to a child whose Free budget ran out inside the
16:00–19:00 window unlocks the device *as Learning time*, not as Free. Pools
are today-only and idempotent by id exactly as before. `windowLeftSecs` under
any time is the seconds until the end of the contiguous span of that same
time (a pool-run span ends when the pool does).

**Composition** (pure, in the shared crates; both wardens call it). Given Free
time's resolved standing policy — `apps` after `effective_at(now)`, and
`content` — and the active `NamedTime`:

- `everythingExcept`: `apps.blocked := (blocked ∪ blockApps) \ unblockApps`
  under Free's own posture; `content.parentDeny := (parentDeny ∪ denySites) \
  undenySites`; `content.parentAllow := parentAllow ∪ undenySites`. All else
  carries unchanged.
- `onlyThese`: `apps.posture := allowlist`, `apps.allowed := apps`. When
  `sites` is non-empty: `content.posture := allowlist`, `curators := []`,
  `parentAllow := ⋃ sites[].domains`, SafeSearch / YouTube-restrict carried
  from Free, and the device's **sanctioned web runtime is implied allowed** —
  Linux renders a resolver-pinned site window per listed site exactly as the
  `learning` clause does, and **sweeps unsanctioned Chromium-family processes
  while the time is in force** by the same rule as "any site app in force"
  (Firefox, unlisted, is swept by the allowlist; `policies.json` is untouched);
  Android allows its default browser package behind the DNS allowlist. When
  `sites` is empty, Free's web rules carry and no browser runs unless listed
  in `apps`. **Linux, unknown inventory:** the `apps` allowlist is scoped to
  the machine's inventory, and "an empty inventory blocks nothing" would make
  an `onlyThese` time run as Free until the scan answers — a state a ward can
  arrange without privilege (see §Apps). While the inventory is UNKNOWN an
  `onlyThese` time is therefore **locked** (`lockReason: 'schedule'`), the
  same fail direction as the learning arm that depends on the inventory.
- **A named time's own additions are never inert.** Under `everythingExcept`:
  if Free's `apps` is `paused`, the composed clause is un-paused with
  `blocked := blockApps` only (Free's lists stay off, as the guardian meant);
  if Free's `content` is `revoked` or absent and the time has `denySites`, a
  blocklist clause with `parentDeny := denySites` is synthesised; a `paused`
  content (block ALL web) carries, being the more restrictive state. Over an
  `allowlist` Free posture, `blockApps` remove from `allowed` and
  `unblockApps` add to it (as a hold folds). Under `onlyThese` with `sites`,
  a Free `parentDeny` naming a listed site's domain is dropped (deny would
  otherwise beat the allow the time just stated).
- In every time: `apprules`, `buckets`, `hidden` and `alwaysavailable` apply
  unchanged on top, and sanctioned learning windows survive (the existing
  `sweep_decision` rule). A named time can never loosen those. For
  `alwaysavailable` that means a named app stays runnable inside a time (an
  `onlyThese` time does not suspend it, an `everythingExcept` time's
  `blockApps` does not ban it), bounded by what Free time itself would run:
  an app Free time blocks outright, leaves off its allowlist or hides stays
  unrunnable. A stand-down still removes it (see "Always available"). Label
  length is counted in Unicode code points on both stacks.
- `countsAgainstBudget: false` (the default): usage charges neither the
  screen budget nor any bucket; budget exhaustion never locks this time. A
  bucket that is already spent stays blocked (caps apply in every time), but
  nothing done inside a non-counting time accrues to one — a guardian who
  wants a weekend *everything except* time to count sets the flag. A named
  pool never lifts a budget lock the core makes immune to every pool (a
  paused budget, an unsupported budget `v`, or the fail-safe budget that
  stands in while usage cannot be saved); a non-counting *window* does open
  over those states, since it charges and burns nothing and is bounded by a
  window the guardian signed.

**Ward-facing.** The lock surface says what is next — "Locked until Learning
time at 09:00" — and the ask-for-more-time affordance offers a type when the
child has any named time (default: inside a window now ⇒ that window's time;
else the time whose window most recently ended today, else the next one up
today, else Free). Unlocked in a named time, the
ward's status shows "<Time> until HH:MM" and, for *only these*, what is
allowed; the 10-/1-minute warnings name the time and what follows. A span
locked because its tag is unknown reports `lockReason: 'schedule'` (so a
current guardian app parses it) with the ward-facing copy above. STATUS
gains `activeTime?: string` (the named-time id in force; absent when Free or
locked) — pre-times payloads stay byte-identical.

**Compatibility.** The `times` clause is new (store key 17); `ScheduleWindow.
time`, `GiftBody.time` and the `time.extend` `time` field are additive at
`v: 1`. A pre-times ward ignores all of them and runs tagged windows and typed
gifts as Free time — a loosening in the documented direction, version-gated
guardian-side: `wardenSupport.times = { android: 49, linux: 800 }` (ward
Kintrinsic 0.7.0, charterd 0.8.0).

### Tethering (v1 — device-enforced, Android)

The `tethering` clause (wire tag `"tethering"`, store key `7`) governs the ward's
**hotspot/tethering** posture. It is **default-blocked**: a phone hotspot hands
tethered devices raw upstream internet, kernel-forwarded around the on-device
DNS/VPN filter (verified on Android 13–16 and GrapheneOS), so it is a clean
bypass unless closed. Replace-the-state, per-(subject, kind) monotonic `issuedAt`.

```ts
type TetherAllow = "none" | "raw" | "filtered";

interface GrantTethering {
  v: 1;
  issuedAt: number;
  allow: TetherAllow;
  /** Unix seconds when the allowance ends (ends AT this instant). Absent =
   *  until a superseding clause revokes it. Meaningless (and omitted) on `none`. */
  until?: number;
}
```

**Enforcement (fail-safe, level-triggered per tick):**
- `none` / no clause / a malformed clause ⇒ **blocked**: `DISALLOW_CONFIG_TETHERING`
  (locks Wi-Fi + USB + Bluetooth tethering; re-applying it auto-terminates a live
  hotspot — OS behavior). This is in the Device Owner baseline.
- `raw` ⇒ tethering config freed for the granted window. Tethered devices get
  UNFILTERED internet; the ward's own device stays filtered. The guardian UI must
  state this plainly.
- `filtered` ⇒ **Charter Hotspot**: the system Wi-Fi hotspot is locked
  (`DISALLOW_WIFI_TETHERING`, which leaves the app's own local-only AP legal),
  and Charter hosts a local-only AP whose guests egress through an in-app
  filtering proxy applying the SAME policy as the DNS filter (`content` clause).
  Guests that don't use the proxy get no route (fail-closed). The proxy grants
  guests the **public internet only**: the address each tunnel actually connects
  to (post-DNS) is re-vetted, refusing loopback/link-local/RFC1918/ULA/CGNAT —
  a rebinding name or raw private IP can never reach the phone or the home LAN. No competing
  parental-control product filters shared connections.

A grant with `until` ends AT that instant — the next tick re-applies the block
(auto-killing any live session). `until` recomputed each tick, like `appRules`;
no alarms.

### Connections — Wi-Fi and Bluetooth (v1 — device-enforced, Android)

The `connections` clause (wire tag `"connections"`, store key `18`) sets how
much of Wi-Fi and Bluetooth the ward may change on their own. Switching either
radio **on and off is never governed**: a phone that cannot reach the home
Wi-Fi or the ward's own headphones stops being useful for the things the family
agreed are fine, and a switch grants no screen time. The tiers govern joining
**new** things. Replace-the-state, per-(subject, kind) monotonic `issuedAt`.

```ts
interface GrantConnections {
  v: 1;
  issuedAt: number;
  /** saved   = only networks already saved on the device;
   *  secured = new networks, but only ones with a password (no open Wi-Fi);
   *  any     = no limit. */
  wifi: "saved" | "secured" | "any";
  /** paired = only devices already paired; any = may pair new devices. */
  bluetooth: "paired" | "any";
}
```

**Enforcement (level-triggered per tick, while a charter exists):**
- Wi-Fi `saved` ⇒ `DISALLOW_ADD_WIFI_CONFIG`. `secured` ⇒ that restriction
  cleared and the minimum Wi-Fi security level raised to
  `WIFI_SECURITY_PERSONAL`, so open networks are refused (including an open
  network already saved). `any` ⇒ both cleared. `saved` leaves the security
  level open on purpose: raising it would drop the ward off an open network
  they already use.
- Bluetooth `paired` ⇒ `DISALLOW_CONFIG_BLUETOOTH`. `any` ⇒ cleared.
- **No clause = `any` / `any`**, what every ward had before the kind existed,
  so an update changes nothing until a guardian chooses. A clause that is
  stored but **malformed**, carries an unknown tier, or has a body `v` other
  than 1 is the careful tier, `saved` / `paired`: it still leaves known
  networks and paired headphones working and disconnects nothing. A clause
  store that will not read changes nothing that tick.
- Un-chartering clears all three, like the rest of the baseline.
- The lock shade's Wi-Fi and Bluetooth buttons open the platform's own pages,
  where the same restrictions hold, and the shade says in plain words which
  tiers are in force.

A ward that predates this kind does not know the tag and refuses the clause,
so the guardian surface version-gates it (`wardenSupport`).

### Debugging (v1 — device-enforced, Android)

The `debugging` clause (wire tag `"debugging"`, store key `16`) lets the
guardian open **USB and wireless debugging (adb)** on one ward device for a
while: during a hardware test round, or to collect a log. It is
**default-blocked**. adb can force-stop the warden, revoke the usage-stats
app-op and read the ward's data, so an open debugging window is a reduced
posture and the guardian UI must say so plainly.

```ts
interface GrantDebugging {
  v: 1;
  issuedAt: number;
  allow: boolean;
  /** Unix seconds when the allowance ends (ends AT this instant). Absent =
   *  until a superseding clause revokes it. Meaningless (and omitted) when
   *  `allow` is false. */
  until?: number;
}
```

**Targeting.** Unlike the other kinds, a debugging clause is addressed to
**one device**: the guardian gift-wraps it to that device's key only, still
carrying the child `subject`. Each device caches the clauses it receives, so
the child's other devices keep their own (absent, so blocked) state.
Replace-the-state, per-(subject, kind) monotonic `issuedAt` on each device.

**Enforcement (fail-safe, level-triggered per tick):**
- no clause / a malformed clause / `v` other than 1 / `allow: false` /
  `now >= until` / a clause issued before the device's current pairing
  (`issuedAt < paired_at`) ⇒ **blocked**: `DISALLOW_DEBUGGING_FEATURES` is
  set. The platform turns adb off when it is applied. The pairing floor
  matters because a re-paired device keeps its key and refetches its old
  clauses: without it, an `allow: true` sent before the unpairing would open
  adb again while the guardian's record says off.
- `allow: true` and not expired ⇒ the restriction is **cleared**. Clearing it
  does not turn adb back on: the ward device's user re-enables USB debugging
  in Developer options.
- The restriction is owned by this clause alone, not by the Device Owner
  baseline or its periodic re-assertion. A re-assertion that set it and a
  tick that cleared it again would turn adb off on every service restart.
  A newly charted device is therefore blocked from its first tick, a window
  of one tick.
- The step runs on every tick of a paired Device Owner ward, whether or not
  any other clause has configured it and in every enforcement mode. A ward
  that cannot read its pairing or its native library blocks. A stored clause
  that will not parse is malformed and blocks. A ward that cannot read its
  clause store this tick leaves the restriction as it is, because blocking on
  a transient read error would turn adb off for good. That hold is bounded:
  it blocks instead when the last answer it read was blocked, or allowed
  with an `until` that has since passed, and after 3 holds in a row.
- A debuggable (debug) build of the ward app is always allowed.
- STATUS carries `debuggingOpen`, read back from the platform, so the
  guardian sees what the device actually did rather than what was sent.
- The ward's own screen shows that debugging is allowed, and until when (a
  ward can always see what is being enforced).

A ward that predates this kind does not know the tag and refuses the clause,
so the toggle is offered only for wards that implement it.

### Listening — audio at the lock (v1 — device-enforced, Android)

The `listening` clause (wire tag `"listening"`, store key `14`) is the family's
agreed answer to a small, recurring cruelty: the lock landing mid-chapter. It
names the apps that may keep **playing** when the screen shades, and for how
long. The screen still locks; nothing new may start.

```ts
type ListeningMode = 'stop' | 'continue' | 'grace';

interface GrantListening {
  v: 1;
  issuedAt: number;
  /** `stop` = the lock takes everything (the behaviour before this clause).
   *  `continue` = a story may finish, for as long as the lock stands.
   *  `grace` = a story may finish, within `graceMinutes`. */
  mode: ListeningMode;
  /** `grace` only. Device refuses 0 or > MAX_LISTENING_GRACE_MINUTES (240). */
  graceMinutes?: number;
  /** Packages that count as listening. Empty ⇒ nothing is exempt. */
  apps?: string[];
}
```

**Audio must actually be playing.** The verdict takes the platform's own
"is audio playing" signal as a required input, not a courtesy: without it a
named app keeps itself alive through every lock by playing silence. The
guardian's list says *which* apps may; producing sound says *when*.

**The grace clock is the DEVICE's**, pinned on first sight of the lock (the
same discipline as `standdown`, and for the same reason: a reboot must not
restart it). It is measured as **elapsed since the lock**, never as
`end − now`, so a clock that jumps backwards cannot mint a longer grace than
the guardian granted.

**Fail-safe direction (CLOSED, opposite to `lifeline`'s break-glass):** this
clause LOOSENS enforcement — it keeps an app alive past a lock — so a wrong
`v`, an unlisted package, a `grace` with no or an absurd `graceMinutes`, or no
audio all resolve to `stop`. Break-glass fails the other way because the harm
there is a ward stranded with no way out; the harm here is a story ending
early.

**Platform scope: Android only.** `charterd` stores the clause and does not
read it — a Linux lock freezes the whole user slice, so audio stops regardless.
A guardian setting this for a laptop-only ward is authoring a rule that machine
cannot keep; the mode is deliberately indistinguishable from `stop` on the
wire, so a guardian surface must version-gate rather than infer.

### Always available — apps open at any hour (v1 — device-enforced, Android)

The `alwaysavailable` clause (wire tag `"alwaysavailable"`, store key `15`) is
the family's answer to the apps a lock shouldn't reach at all: an audiobook
player at 2am, a messaging app at a sleepover. It names packages that may
launch and keep running through a lock, standing or until an absolute
instant.

```ts
interface AlwaysAvailableEntry {
  pkg: string;
  /** Unix seconds; the grant ends AT this instant. Absent ⇒ standing, no end. */
  untilUnix?: number;
}

interface GrantAlwaysAvailable {
  v: 1;
  issuedAt: number;
  /** Empty ⇒ nothing is exempt. */
  apps: AlwaysAvailableEntry[];
}
```

**`untilUnix` is an ABSOLUTE instant, never a duration** — mirrors `AppHold`.
A duration restarts every time the stored clause is re-read, and the grant
would never end.

**The exemption is narrow on purpose, and only in one direction.** A package
in `apps` is exempt from a `schedule` or `budget` lock ONLY, and it stays
runnable inside every named time (which never locks the device; see the
Times section, "In every time"). Nothing else lifts a block from it. What unites those
two, and separates them from the reasons below, is not "the device reached
this on its own clock" — a device set to **dormant** (`schedule.paused`,
"off unless a guardian opens it") reaches `schedule` too, with no clock
involved at all. What unites them is that both are **DEFAULT-STATE locks**:
the ordinary shape of the device when nobody has just done anything to it — a
closed window, a spent budget, a device that is off unless and until someone
turns it on. The always-available naming IS the standing exception to that
default state, chosen once and left in force, exactly as its name says:
**always** available means available through the default, not just through a
schedule window's edges. It is **never** exempt from a `standdown`: that is
an ACTIVE guardian intervention — stop, right now — and if an app could sit
outside a moment like that the button would stop meaning anything (the
lifeline still reaches her either way, so nothing is lost by holding the line
there). It is **never** exempt from a malformed charter, either: an
untrustworthy charter is not a state Charter can distinguish from any other,
so nothing it names can be trusted to be a safe app. And it never overrides a
**standing block in Free time's `apps` clause** — the guardian's outright "no"
always wins over her own "except this one, sometimes". The device subtracts the
always-available set from the LOCK-DRIVEN posture only, never from Free
time's own allow/block list.

**Inside a named time** the device is unlocked, so there is no lock to
subtract from. The warden instead keeps each live named app runnable in the
policy it hands the enforcer: added to the allowlist of an `onlyThese` time,
taken off the blocklist of an `everythingExcept` time, in either case only if
Free time's own `apps` clause would run it (not blocked, on its allowlist when
it has one, not `hidden`; a stored Free `apps` clause the device cannot use, being
unparseable or of an unknown version, implies nothing, so no app is kept on its
strength). A time's own list can never ban or omit it. A
stand-down locks the device and runs no named time, so it removes the app, as
above.

Founder's ruling (2026-08-04), verbatim in substance: *"if that tablet is off
until a request has been accepted or approved, or I just say it's now on — if
that is set up, so a specific app is always available, then that's the way it
should be."* A dormant device is not a form of enforcement to except an app
FROM; it is simply the default the naming was always meant to stand outside
of.

**Fail-safe direction (CLOSED, same as `listening`):** this clause LOOSENS
enforcement, so a wrong `v`, a lock reason outside `schedule`/`budget`, or an
expired entry all resolve to "not exempt" — the behaviour before this clause
existed. An expired entry is inert, not poison: it drops out and the rest of
the list stands.

**Platform scope: Android only.** `charterd` stores the clause and does not
read it — a Linux lock freezes the whole user slice, so an exempted app is
frozen along with everything else regardless of what the clause says; there is
no per-process carve-out to freeze around. A guardian setting this for a
laptop-only ward is authoring a rule that machine cannot keep.

### Maintenance — the install window (v1 — device-enforced, Android)

The `maintenance` clause (wire tag `"maintenance"`, store key `11`) opens the
ward's device for installs for a bounded window. It exists because the Device
Owner baseline holds `DISALLOW_INSTALL_APPS` **and**
`DISALLOW_INSTALL_UNKNOWN_SOURCES` permanently, and on GrapheneOS sandboxed
Play is itself an "unknown source" — so lifting one alone silently does
nothing.

```ts
interface GrantMaintenance {
  v: 1;
  issuedAt: number;
  /** ABSOLUTE unix seconds — the window ends AT this instant. */
  untilUnix: number;
}
```

`untilUnix` is absolute for the same reason `apps.holds` is: a duration
restarts every time the stored clause is re-read, and the window never shuts.
Level-triggered per tick, so a reboot inside a window neither extends nor
cancels it. The device also keeps a **device-local span record** (store key
`102`, `{"startedAt":…,"endedAt"?:…}` — not a clause, nothing signs it, it
never crosses the wire) so the ward's own notice and the guardian's account of
the window survive the clause being superseded; closing a window early would
otherwise destroy the record of when it began.

**Fail-safe direction (CLOSED):** this clause loosens enforcement, so doubt
resolves to a shut window — the restrictions are re-applied every tick from the
baseline, and only a live, well-formed clause holds them off.

### Update — self-update (v1 — device-enforced, Android)

The `update` clause (wire tag `"update"`, store key `8`) tells a ward's device
to run a given version of its own Charter app or newer. A ward phone refuses
adb installs by construction (`DISALLOW_INSTALL_APPS`), so **self-update is the
only upgrade path** — which is exactly why it is a clause rather than an
out-of-band chore.

```ts
interface GrantUpdateApp {
  v: 1;
  packageName: string;      // must be the app's OWN package
  versionCode: number;      // positive; level-triggered (already-newer = no-op)
  versionName: string;
  url: string;              // https:// only
  apkSha256: Hex32;         // checked by the stager, before install
  signerCertSha256: Hex32;  // signing-cert continuity, checked before commit
}
```

**Both digests are load-bearing and checked at different moments:** the archive
sha256 in the stager (are these the bytes we were promised?) and the signing
certificate in the installer (is this the same publisher?). A signer change is
refused rather than installed — an update that could re-sign the warden would
be a complete bypass of everything else in this document.

Level-triggered: a device already at or past `versionCode` does nothing, so the
clause is safe to leave standing. Attempts and the last error are retained for
STATUS rather than retried silently forever — a device that cannot update needs
to be able to say so.

**`url` names a source, not the only source.** The archive is content-addressed
by `apkSha256`, so a device MAY also try the canonical Blossom address of that
hash on the release mirrors (`https://<server>/<sha256>[.apk]`) when the named
`url` fails; every source is held to the same sha256 + signing-cert pins, so a
wrong mirror fails closed. That Blossom fallback exists from ward 0.6.10; older
wards fetch the named `url` alone, so they rely on the guardian naming a
directly-servable Blossom address. A device MAY follow redirects, https to
https only and at most five hops; wards up to 0.6.12 follow none. So a guardian
names the release's GitHub Release download (see *Software release
announcements* below) only when every one of the ward's phones has reported
version 0.6.13 (versionCode 44) or later, and otherwise — older or unreported
— a canonical Blossom address that answers 200 directly. Never a CDN redirect
target (one was purged under the 0.6.9 release and every ward that trusted it
alone retried HTTP 404 indefinitely, 2026-08-27). The guardian's own shell is
handled the same way: GitHub from shell 0.1.15, Blossom below it.

**Platform scope: Android, and Linux from 0.7.12 (versionCode 712).** An
older `charterd` stores this clause and never reads it; its parent installs
the `.deb` by hand, as before.

#### On Linux (from 0.7.12)

The guardian taps **Install update** on a Linux device; `charterd` installs a
release it has itself verified, as root, and only with that consent. Nothing
installs on its own: without a standing clause naming a newer version, the
staged `.deb` just waits, as it always has.

The guardian fills the same shape from the `charter-deb` feed:

- `packageName`: `"kintrinsic"` (the Debian package). Any other value is
  refused.
- `versionCode` / `versionName`: the release's.
- `url`: the `.deb` download (same naming rules as for Android).
- `apkSha256`: the `.deb`'s sha256 (the field name is historical).
- `signerCertSha256`: the release key, `RELEASE_PUBKEY_HEX` (x-only, hex).
  This is the Linux equivalent of the signing-certificate continuity check:
  `charterd` refuses a clause that names any other key.

**Two keys must agree.** `charterd` installs only when the guardian's clause
AND a kind-30063 `charter-deb` announcement, verified against the compiled-in
release key, name the same `versionCode` and the same sha256. A guardian key
alone cannot push arbitrary bytes onto the machine, and the release key alone
cannot make a family's machine install anything.

Rules:

- Level-triggered. Installed `versionCode >= ` the clause's: nothing happens.
- The bytes are the staged file from the release check when its sha256
  matches; otherwise `charterd` fetches `url` (then the Blossom address of
  the hash) under the same sha256 + size pins and stages it the same way. A
  mismatch is dropped, never installed.
- The install runs outside `charterd`'s own service, because the package's
  `postinst` restarts `charterd`:
  `systemd-run --unit=kintrinsic-update-<versionCode> --collect` running the
  package's root-owned helper `/usr/lib/charter/install-update`, which runs
  `dpkg --configure -a` (a power cut may have left dpkg interrupted), then
  `apt-get install -y <staged .deb>` with `DEBIAN_FRONTEND=noninteractive`,
  and writes the exit code and the tail of stderr to a result file that
  `charterd` reads on its next round. The staged file and the result live in
  a root-only directory.
- At most one attempt per `versionCode` every 6 hours. An attempt is counted
  only once an agreeing announcement is in hand: unreachable release relays
  or a missing announcement are noted, not counted, and retried. Attempts and
  the last error ride STATUS `updateHealth`, exactly as on Android; a record
  no stored clause names any more is dropped.
- A downgrade (`versionCode` below the installed one) is refused.

### Software release announcements (kind 30063)

Releases of the apps themselves are announced by an addressable kind-30063
event signed by the **release key** — a trust anchor compiled into every
client, separate from any guardian key (it signs "the latest artifact on
channel X is these bytes", never device policy). Channels (the `d` tag):
`charter-apk` (the ward app), `mycharter-apk` (the Kintrinsic guardian app),
`charter-deb` (Kintrinsic for Linux).

```text
kind 30063, content = release notes
["d", <channel>]
["version", <versionName>]          e.g. "0.6.13"
["version_code", <positive int>]    strictly-greater comparison only
["x", <sha256 of the artifact>]     lowercase hex
["size", <bytes>]
["cert", <signing-cert sha256>]     APK channels only; required there (an APK
                                    announcement without it is refused)
["url", <https url>]                one or more, in preference order
```

**Transport is not the trust anchor.** The event signature, the `x` hash and
(for APKs) the `cert` are; any host that serves bytes matching `x` is as good
as another. So the `url` tags are ordered by reliability: first the GitHub
Release download,
`https://github.com/forgesworn/kintrinsic/releases/download/<tag>/<asset>`,
with one tag per artifact (`ward-v<ver>`, `guardian-v<ver>`, `linux-v<ver>`);
then the canonical Blossom addresses (`https://<server>/<sha256>[.ext]`, the
blob's root address, never a CDN redirect target). Publishers name nothing
else.

A consumer tries the urls **in order**, verifies the sha256 (and size; for an
APK, the signing cert before install) of whatever it fetched, and on any
failure — transport, HTTP status, wrong bytes, a body larger than the signed
`size` — moves on to the next. It MAY
follow redirects (a GitHub download answers 302 to GitHub's asset CDN), but
only to https and at most five hops. Clients fielded before GitHub Releases
(ward ≤ 0.6.12, charterd ≤ 0.7.9, guardian ≤ 0.1.14) refuse every redirect:
charterd skips the GitHub url and fetches from Blossom, and wards and shells
are named a Blossom address by the guardian. That is why a release is not
announced unless a Blossom mirror answers 200 directly. The same split shows in the
origin-JSON manifests (`charter-apk.json`, `mycharter-apk.json`,
`charter-deb.json`): `url` is that direct-200 Blossom address, `urls` the
ordered list.

There is no freshness window: downgrade safety is the strictly-greater
`version_code` comparison, so a replayed old event is a no-op. Announcements
are published to public relays only — no relay run by the project is a
default (Kintrinsic is decentralised by design; `CHARTER_EXTRA_RELAYS` adds
one back for a publish without making it load-bearing) — and a publish that
fewer than two relays accepted is flagged. Golden vector:
`core/crates/charter-testkit/vectors/nostr/software_release.json`.

### Enforcement parity — which warden reads which clause

Every clause is **authorable for any ward**, but the two wardens do not read the
same set. A clause a device stores and never reads is the worst failure mode in
this system: the guardian is told nothing, the ward notices nothing, and the
rule simply does not exist. Guardian surfaces MUST version- and platform-gate
against this table rather than assume parity (MyCharter: `wardenSupport`).

| Clause | Linux `charterd` | Android ward | Note |
|---|---|---|---|
| `schedule` (1) | enforced | enforced | |
| `budget` (2) | enforced | enforced | |
| `content` (3) | **partial** — Firefox `policies.json` only | enforced (DNS-filter `VpnService`) | Linux renders a DNS plan it does not yet apply, so SafeSearch / YouTube-restrict do not take effect there, and only Firefox is governed |
| `apps` (4) | enforced (≥ 0.7.1) | enforced | Linux `allowlist` is scoped to the machine's `.desktop` inventory — see the Apps section |
| `learning` (5) | enforced | **stored, inert** | |
| `apprules` (6) | enforced | enforced | |
| `tethering` (7) | n/a (no hotspot to govern) | enforced | |
| `update` (8) | enforced (≥ 0.7.12; `.deb`, two-key) | enforced | Linux installs only what the guardian clause and the release announcement both name |
| `lifeline` (9) | **stored, inert** | enforced | no call/torch/break-glass on the Linux lock |
| `buckets` (10) | enforced | enforced | |
| `maintenance` (11) | n/a (no install lock) | enforced | |
| `gift` (12) | enforced | enforced | |
| `standdown` (13) | enforced | enforced | |
| `listening` (14) | **stored, inert** | enforced | a Linux lock freezes the slice, so audio stops regardless |
| `alwaysavailable` (15) | **stored, inert** | enforced (≥ versionCode 39) | a Linux lock freezes the whole user slice, so an exempted app is frozen with everything else regardless of what the clause says |
| `debugging` (16) | n/a (no adb to govern) | enforced (≥ versionCode 47) | addressed to one device, not to every device of the child |
| `times` (17) | enforced (≥ 0.8.0 / 800) | enforced (≥ versionCode 49) | tagged schedule windows and typed gifts on an older warden run as Free time — version-gated guardian-side |
| `connections` (18) | n/a (network settings are not governed) | enforced (≥ versionCode 52) | |

"**stored, inert**" means the clause is authenticated against the pinned
guardian and cached exactly as any other — rollback protection and all — and
then never consulted. It is a gap to close, not a design; "n/a" is a genuine
platform difference with nothing to enforce.

### Device brokering — `time.extend` (v1, frozen)

Charter for Linux brokers a child "ask for more time" request. The guardian
approves it by **signing a gift-wrapped GRANT** (the device-brokering surface,
not a sign-time clause). Frozen wire shape:

```ts
interface TimeExtendRequestParams { minutesRequested: number /* u16, 1..=1440 */; reason?: string /* ≤280, private */; limitHit: 'schedule' | 'budget' | 'bucket'; bucketId?: string; time?: string /* named-time id, §Times */; }
interface TimeExtendGrantParams   { minutesGranted: number   /* u16, 0..=1440 */; limitHit: 'schedule' | 'budget' | 'bucket'; bucketId?: string; time?: string /* echoed verbatim */; }
```

- **`time` — which kind of time the minutes buy (§Times).** Additive at v1.
  The ward sets it from the ids its current `times` clause carries (default
  per §Times); the grant **echoes it verbatim** so the params-echo check stays
  exact. To answer with a *different* type the guardian surface sends a
  `minutesGranted: 0` grant (closing the ask) plus a `gift` carrying the wanted
  `time`, both wrapped to the asking device only. Device-side a typed grant
  lands in that time's pool (`ExtensionLedger::apply_time`), never Free's;
  an unknown id enacts no extra time. `time` on a `bucket`-hit grant is
  ignored (a bucket pool is already a pool).

- `MAX_EXTEND_MINUTES = 1440` (24h); minutes are **`u16`** on both sides.
- `minutesRequested` is the ward's **opening bid, not a ceiling**: the device
  validates a grant's `minutesGranted` against `0..=MAX_EXTEND_MINUTES` only,
  never against the request, so the guardian may grant **less or more** than
  asked; `minutesGranted: 0` is a no-op. The **grant echoes `limitHit`** so the
  device's params-echo check is exact. Ward surfaces offer the ward a choice of
  amount — 10 min, 20 min, 1 hour, and (where a keyboard is to hand) a typed
  amount in `1..=1440` — rather than a fixed figure, since a fixed opening ask
  paired with a guardian surface that only stepped *down* from it made that
  figure the most a child could ever be given in one answer.
- The grant `exp` is **today-only additive** and idempotent by `reqId`; the
  device discards it on the day roll. The extension offsets only the
  dimension named by `limitHit`. The device's actual validity cap is
  end-of-day in its **enforcement tz** — the schedule clause's tz, else the
  budget clause's tz, else UTC when NEITHER clause exists
  (`charter-spine::enforcer_runtime::time_extend_eod`, the LATER of the two
  local midnights when both a schedule and a budget clause exist) — and a
  grant whose `exp` lands more than 300s past that cap is rejected
  (`EnactError::Terminal`), silently from the guardian app's point of view
  (the grant still publishes; the device just never enacts it). The
  **buckets clause's tz is NOT consulted** for this cap, even for a
  `bucket`-hit extension on a named-times-only ward that has neither a
  schedule nor a budget — the guardian side clamps its signed `exp` to this
  same rule before publishing (`wire/grant.ts`'s `deviceExtendCapEod`) so it
  never signs a grant the device would silently drop. A future ward release
  may teach the device to consult the buckets clause's own tz for this cap
  too (matching how it already keys the bucket's own extension-pool
  rollover by it); once that ships, the guardian-side clamp can relax to
  match.
- The child-authored `reason` rides **only** the E2E gift-wrapped request and
  **never** appears in audit tags or local logs.
- **`bucket` — a named-times group hit its allowance instead of the
  whole-device wall.** `LimitHit` gains `'bucket'`; when it is used, `bucketId`
  names the specific bucket and is **echoed verbatim** from the request into
  the grant, exactly like `limitHit` itself. `bucketId` is absent for the
  whole-device dimensions (`schedule`/`budget`), and absent bytes from a
  pre-buckets device or guardian still parse as unset — nothing new to
  ship-order. Device-side, a granted `bucket` extension calls
  `ExtensionLedger::apply_bucket(now, reqId, minutes, bucketId)` — a separate,
  bucket-id-keyed pool (read back via `bucket_extra_secs(now, bucketId)`), not
  a variant of `Dimension` and never touching the device's `schedule`/`budget`
  pools (see "Group extension pool" above). The PWA is a deployed web app, so
  the guardian side understands `'bucket'` the moment it ships; there is no
  stale-guardian window to design around.

A `bucket`-hit extend, request/grant pair:

```jsonc
// REQUEST params
{ "minutesRequested": 20, "reason": "just finishing this build", "limitHit": "bucket", "bucketId": "play" }
// GRANT params (guardian granted less than asked)
{ "minutesGranted": 15, "limitHit": "bucket", "bucketId": "play" }
```

### App-open ask — `app.open` (v1)

A new brokered op, `app.open`: a child-authored ask to open, or keep open past
a hold's end, an app the `apps` clause presently gates via `blocked`/
`askFirst` (named times' "On request" policy). It rides the **identical**
REQUEST envelope and transport as `install.*`/`exec.allow`/`time.extend`
(`reqId`/`nonce`/`subject`/`machine`/`ts`), so nothing about brokering itself
is new — only the params shape and what answering it means.

```ts
interface AppOpenRequestParams {
  /** On-device app identity — same vocabulary as appRules/buckets. */
  pkg: string;
  /** Display-only, bounded like `reason` (mirrors InstallApkRequestParams). */
  label?: string;
  /** u16, 1..=1440 when present. */
  minutesRequested?: number;
  /** ≤280 chars, private — never appears in audit/logs. */
  reason?: string;
}
```

**`app.open`'s GRANT is a minimal answer SIGNAL, shaped exactly like
`time.extend`'s** (fixed 2026-08-03, review round 1 — the original design
gave it no grant params at all, which meant an ALLOW could never verify:
`verify_grant`'s `Decision::Allow` arm unconditionally parses op-specific
params before any signature/id check runs, so "no params to parse" and "this
grant is forged" were indistinguishable, and a real allow left the ward's
pending-ask record stuck `Pending` forever — see `charter-proto`'s
`AppOpenGrantParams` and `charter-spine`'s `AppOpenEnactor`, a deliberate
no-op enactor registered purely so the lifecycle reaches `Enacted`). The
guardian's one-tap answer is two separate things:

1. The GRANT itself — `{ pkg, minutesGranted }`. `pkg` is the TRUSTED
   SIGNER's own echo of the REQUEST's `pkg`, by convention — same as every
   other op's params on this wire: `verify_grant` binds `reqId`/`nonce`/`op`
   to the pending request but never cross-checks `pkg` (or any op's params)
   against it, and the ward keeps no copy of a pending request's params to
   compare against. The signed GRANT is the sole authority. `minutesGranted`
   is a u16 0..=1440 (`0` on a deny). The GRANT closes the loop in the ward's
   UI exactly like any other op's grant, but **enacts nothing on its own** —
   there is no OS effect tied to receiving it.
2. **Only on allow:** the guardian ALSO re-signs the standing `apps` clause
   with a time-boxed `AppHold { pkg, state: 'allowed', untilUnix }` — the
   identical machinery already shipped for "allow Vanadium for an hour". This
   is what actually opens the app; the GRANT above is answer-only. A deny
   needs no clause change at all; the app is already `blocked`, and stays
   that way.

```ts
interface AppOpenGrantParams {
  /** Echoed verbatim from the REQUEST. */
  pkg: string;
  /** u16, 0..=1440. `0` on a deny — never parsed as a duration in that case. */
  minutesGranted: number;
}
```

A REQUEST carrying `app.open`:

```jsonc
{
  "v": 1,
  "op": "app.open",
  "reqId": "3f9c1a7e2b6d4c8a9f0e1d2c3b4a59683f9c1a7e2b6d4c8a9f0e1d2c3b4a5968",
  "nonce": "8a12f0e3c9b7d6a54321fedcba0987658a12f0e3c9b7d6a54321fedcba098765",
  "subject": "…",
  "machine": "…",
  "ts": 1732550400,
  "params": {
    "pkg": "com.mojang.minecraftpe",
    "label": "Minecraft",
    "minutesRequested": 30,
    "reason": "almost done building"
  }
}
```

Its GRANT, on allow:

```jsonc
{
  "v": 1,
  "op": "app.open",
  "reqId": "3f9c1a7e2b6d4c8a9f0e1d2c3b4a59683f9c1a7e2b6d4c8a9f0e1d2c3b4a5968",
  "nonce": "8a12f0e3c9b7d6a54321fedcba0987658a12f0e3c9b7d6a54321fedcba098765",
  "decision": "allow",
  "ts": 1732550400,
  "exp": 1732636800,
  "params": { "pkg": "com.mojang.minecraftpe", "minutesGranted": 30 }
}
```

### Device-broker transport (v1)

> **Coordination status (updated 2026-07-22).** `charterd` (Charter for Linux)
> has **frozen** the transport below and pins it with `charter-proto` golden
> vectors. The guardian half is **built and live in MyCharter** (local-key
> vault mode): request intake (`subscribeRequests`), the Approvals inbox, the
> local guardian signer, and the native carrier APK's wake channel. A
> Signet-bunker vault mode (the guardian surface asks Signet to decrypt/sign
> over NIP-46 instead of the local key) is the designed hand-up and is **not
> yet built** in signet-app. Items tagged **[decide]** are genuine cross-repo
> choices that need Signet sign-off before the Signet-side half ships.

**Nostr kinds (single-sourced; no divergent numbers).** Inner rumor kinds
`CHARTER_DEVICE_REQUEST = 31111`, `GRANT = 31112`, `CLAUSE = 31113`,
`AUDIT = 31000`; the outbound `CHARTER_DEVICE_STATUS = 31114` and the reserved
inbound `CHARTER_DEVICE_USAGE_SYNC = 31115` (both contract-frozen but
device-deferred — see the STATUS and consolidation subsections below) round out
the namespace, with the guardian's one-shot commands `CHARTER_DEVICE_RELEASE =
31116` (the unpair) and `CHARTER_DEVICE_SCREEN_LOCK_RESET = 31122` (see
"Screen-lock reset"). Every charter-device event carries the marker tag
`["t", "charter-device"]`. Delivery is **NIP-59 gift-wrapped** (`SEAL = 13`,
`GIFT_WRAP = 1059`) for private, durable store-and-forward.

**Signed-inner-event gift-wrap (load-bearing).** A guardian→machine **GRANT
(31112)** and **CLAUSE (31113)** are **fully-signed NIP-01 events** (valid
`id` + BIP-340 `sig` by the **pinned guardian key**), and are then *sealed*
(13) and *wrapped* (1059) — they are **NOT** bare NIP-59 rumors. The device
re-derives the inner `id`, verifies the inner schnorr `sig`, and checks the
author == pinned guardian **before** acting (a GRANT) or caching (a CLAUSE). A
hostile relay can delay/drop but can **never forge** a grant or a clause. The
gift-wrap spread MUST preserve the inner `sig`.

**Delivery window.** A device opens a wrap whose `created_at` is at most
`172800` s (2 days) ahead of its clock, whatever it holds. Behind its clock,
the bound depends on the inner kind: a wrap holding a CLAUSE (31113) opens up
to `2592000` s (30 days) old, because a clause carries its own signature and
`issuedAt` floor; every other kind (GRANT, RELEASE, USAGE_SYNC, screen-lock
reset, pair offer) keeps the 2-day bound and its own freshness rules. The
device reads its whole inbox (every gift wrap `#p`-tagged to it) in one query
per poll, asking `since = now - 30 days` on its first poll after start and
on its first poll after more than an hour without a successful one;
otherwise `since = now - 2 days`. A successful poll is one in which at least
one relay was **read across the whole window** (below). A device therefore
collects a clause sent while it was off or offline for up to 30 days. Older
than that, it does not, and the guardian must resend. The query also carries
`until = now + 2 days`, which the device enforces on what a relay returns: a
wrap from further ahead would not open, and asking for one would let
future-dated junk fill a relay's newest-first result for good.

**Paging.** Every page asks `limit: 500`, but relays commonly cap a page
lower and then send `EOSE`, so the size of a page proves nothing. After any
page that brought a new event id, the device asks again with `until` = the
oldest `created_at` seen (inclusive; ids are deduplicated), until a page
brings no new id. A page whose events all share one second and bring nothing
new is followed by a step below that second before stopping. A page whose
events fall outside the filter the device sent (a relay that ignores
`until`, say) does not finish the read.

**Flooded seconds.** `until` cannot split a second, so when one second holds
more events than a relay serves in a page, the rest of that second cannot be
paged to: junk stamped with the same second as a guardian's wrap could hide
it. A page of one second alone that brings nothing new marks that second
**flooded** on that relay when the relay may have cut it short: it holds 100
or more events (a guardian's wraps to one device never share a second that
densely); or it holds as many as the largest page this relay was shown, in
this read, to cut short (a page below it brought events it had room for),
which covers a relay capping its pages below 100; or the step below it still
brings events, which it had room for. A short last page with nothing below
it never counts: a lone wrap in its own second is not a flood. The read
still steps below a flooded second, so older events are read, but the second
stays owed by that relay, which is then not read across the whole window.
Later polls ask for it again with `since = until =` that second; once a page
of it falls short of both bounds it has been read. Each poll reports how many seconds were found
flooded (`PollCounts.flooded_seconds`).

A relay read that ends at a page with nothing new, with no flooded second
in the window, has been **read across the whole window**.

A device bounds each relay read: at most 8 pages, 4096 events and 8 MiB of
event content, shared by every page of that read. A read that stops at one
of these, at an error, a timeout or a page without `EOSE`, leaves the
relay's window unfinished. The device keeps, per relay and in memory, the
stretches that relay still owes (gaps), and the span of every window it has
asked of it. Each poll reads the newest events first (2 pages while the
relay owes anything, all 8 otherwise), then, with the pages left, the
relay's gaps and any part of this window it was never asked for, newest
first, with flooded single seconds last so they cannot starve an older
stretch. A relay that cannot be reached, or times out before serving
anything, owes the whole of that poll's window. A relay owes a stretch
until a read covers it: a dead or flooded relay keeps its gaps even after
`since` has moved on, and is asked for them when it answers again, within
the same page and byte bounds. The gap list is
bounded at 16 per relay by merging the two nearest gaps into one wider one
(never by dropping one), and a gap is forgotten only once it is older than
30 days, the deepest a poll looks back.

**Several relays.** The window counts as read when **any one** relay was
read across it: the guardian publishes to every relay, so one good relay is
enough to move `since` on. A dead, flooded or lying relay only keeps its own
gaps, which cost at most its page budget per poll and never hold `since`
back while another relay reads in full. If no relay reads the whole window,
`since` stays where it was, and the next poll asks again (after an hour,
for the full 30 days) while the gaps continue: every event is still read,
over several polls, except one a flooded second hides, which stays owed and
reported. The gaps are not kept across a restart; a poll stamp is: the
time of the last poll a relay read in full, or the oldest second any relay
still owes when that is older. A restart within the hour of that stamp looks
back two days, not the full 30 days, and one with anything owed from before
the last good poll takes the full 30. The stamp is written when it moves on
(at most every five minutes) and at once whenever it moves back: something
older is owed, or the clock was put back. A stamp ahead of the clock (made
while it ran fast) says nothing and is not kept. A release forgets it.

**Clauses from an earlier pairing.** A device refuses a clause whose
`issuedAt` is more than `172800` s (2 days) before the `paired_at` of its
current pairing. The 30-day lookback could otherwise feed a re-paired device
the rules its earlier pairing was given; the 2-day grace allows for the
guardian's clock and for clauses signed while the pairing was being made.
`paired_at` is the device's own clock at pairing (no guardian-signed time is
kept with it), so the floor's base is `min(paired_at, now)`: a clock that ran
days fast while pairing must not refuse every clause once it is put right.
While the floor is refusing clauses, STATUS carries `pairingFloorRefusals`,
the number of distinct clauses it has refused, so the guardian's app can say
so (usually: the device clock was wrong when it paired; re-pair it).

**Envelopes** (the inner event `content`, JSON, `camelCase`; bytes pinned by
`charter-proto` golden vectors — 32-byte ids/nonces are lowercase hex):

```ts
// REQUEST (31111, machine → guardian)
interface RequestPayload { v: 1; op: 'install.flatpak'|'exec.allow'|'time.extend'|'app.open';
  reqId: Hex32; nonce: Hex32; subject: Hex32; machine: Hex32; ts: number; params: OpParams; }
// GRANT (31112, guardian → machine, inner event signed by the pinned guardian)
interface GrantPayload   { v: 1; op: …; reqId: Hex32; nonce: Hex32; decision: 'allow'|'deny';
  ts: number; exp: number /* exp > ts; device accepts within ±300s skew */; params: OpParams; }
// CLAUSE (31113, guardian → machine, inner event signed) — body is the kind's shape (Clause data shapes, above)
interface ClausePayload  { v: 1 /* required; any other value refuses the clause */;
  kind: 'schedule'|'budget'|'content'|'apps'|'learning'|'apprules'|'tethering'|'update'|'lifeline'|
        'buckets'|'maintenance'|'gift'|'standdown'|'listening'|'alwaysavailable'|'debugging'|'times'|'connections';
  subject?: Hex32 /* the child this clause targets (== Signet dependantId); absent = the pairing's sole subject_pubkey, back-compat */;
  issuedAt: number; body: object; }
```

The GRANT echoes the request's `reqId`+`nonce` verbatim and (for install/exec)
the **exact** approved `params`; only `time.extend`'s and `app.open`'s
`minutesGranted` may be clamped ≤ requested (`0` on a deny). Enact authority
is the **signed grant**, never the request — except `app.open`, whose GRANT
enacts nothing at all (see "App-open ask" above): its `{pkg, minutesGranted}`
is an answer signal only, and the guardian's ALSO-signed `apps` clause
carrying an `AppHold` is what actually opens the app.

**Pending-ask lifetime (24h) and per-caller rate caps
(`charter-spine::broker`, commit 7ba043b).** A REQUEST the device is still
waiting on an answer for is tracked `Pending`; after **`PENDING_TTL_SECS` =
24h** from the device's own submit time it ages out to `Expired` (terminal)
on the device itself, and a GRANT that later arrives for it is
**authenticated but not enacted** — the pending record already left the state
a GRANT can act on (002c211, "on_grant respects a concurrent expiry"). A
guardian holding a signer with no live connection to the device — a phone in
a pocket, a laptop asleep — can therefore approve an ask the device has
already given up on; the guardian has no signal that this happened beyond the
silence itself, which is why a guardian surface MUST treat an ask past this
age as expired rather than still-actionable (the guardian PWA enforces this
itself — `domain/askExpiry.ts` — rather than trusting only its own UI to stay
consistent with it). Separately, caps are keyed on the **local caller**
(`caller_uid: Option<u32>`, the requesting OS or D-Bus user identity on that
device; root or an unidentified caller share one bucket) rather than on the
subject or device: a caller is capped at **8 outstanding** asks (`Pending` or
`Enacting`, not yet terminal) and **12 submits per rolling hour**; either cap
over-limit refuses the new REQUEST at the device with
`BrokerError::RateLimited`, a ward-facing message the device is meant to show
rather than a bare protocol code.

**Per-child CLAUSE — optional `subject` (additive, back-compat).** A CLAUSE MAY
carry an optional `subject: Hex32` naming the child it targets (== the Signet
`dependantId`; the same opaque, PII-free pubkey as `RequestPayload.subject`).
**Absent** `subject` means the pairing's sole `subject_pubkey` — the single-child
default, which keeps every existing `charter-proto` golden vector valid. With
`subject` present, one pairing carries independent policy for many children. Two
consequences follow:

- **Rollback protection is per-`(subject, kind)`.** The monotonic `issuedAt`
  high-water mark is tracked independently for each child and clause kind, so a
  hostile relay can neither revert one child's clause nor replay another child's.
- **A clause for an unbound subject is authenticated + cached but inert.** If the
  named `subject` is not yet bound to a local account, the clause is still verified
  against the pinned guardian and cached — it simply has no effect until the admin
  creates the binding, at which point it applies. Caching (not rejecting) avoids a
  binding-ordering race; the clause is guardian-signed, so it is authentic
  regardless of arrival order.

The **trust root is unchanged**: there is still exactly **one pinned guardian**,
and every CLAUSE is its fully-signed inner event. Per-child keying changes *which
subject* a clause addresses, never *who* may author it.

**Pairing — `bunker://` grammar, and its https App Link wrapper.**
`charterd`/`charter-cli`/`charter-setup` pin the guardian from
`bunker://<guardian-pubkey>?relay=wss://…&kind=charter`: a valid 64-hex
guardian pubkey, ≥1 `wss://` relay, and `kind=charter`. Query values are
**percent-decoded before** the `wss://` prefix check runs — a browser
guardian's `encodeURIComponent` emits `relay=wss%3A%2F%2F…`, and a literal
prefix check used to reject every PWA-minted link wholesale.
The **QR-scannable form is an https App Link** wrapping the identical
`bunker://…` URI in its `#fragment` —
`https://<any host>/pair#bunker://<guardian-pubkey>?relay=…&kind=charter` — so
a scan that lands in a browser instead of the app still leaves the ward (or a
parent pasting into the console) holding something pairable. The wrapper is
accepted from **any host**: trust rests on the pinned guardian key inside the
fragment, not the wrapper's origin. Both forms are normalised to the bare
`bunker://…` string by one shared parser
(`charter_transport::pairing::validate_and_normalize`, commit 1a6e432) that
`charterd`'s own pin path and `charter-console`'s pasted-link field both call,
so the surfaces that accept a pairing link cannot drift on what counts as a
valid one.
**[decide]** Whether `kind=charter` rides the `bunker://` URI itself or the
app-initiated `nostrconnect://` connect-metadata (and whether `ws://localhost`
is allowed for local dev) is a Signet-coordinated choice; both the daemon
(`pin_from_connect`) and the CLI validator move in lockstep when it settles.
First-run pairing is admin-only; re-pairing requires admin or the existing
guardian's signed authorization (never the managed user).

**Device audit (31000).** `charterd` emits a **machine-authored**,
gift-wrapped-to-guardian audit per decision: tags
`["t","charter-device"]`, `["outcome", …]`, `["op", …]`; **content is always
empty**; no child content, exec source path, `time.extend` reason, or DOB ever
appears. The outcome vocabulary is `enacted | denied | failed | locked | thawed
| override`, plus, under `["op","screenlock.reset"]`, the screen-lock reset
results (see "Screen-lock reset"). The `override` outcome carries two ops,
`["op","unlock.breakglass"]` (the break-glass override) and
`["op","call.emergency"]` (the emergency call event), both below.

**Break-glass override event (frozen 2026-07-24; design memo
`docs/superpowers/specs/2026-07-24-lifeline-incall-and-break-glass.md`).**
When the ward activates the emergency override, the device emits the standard
device audit with tags `["t","charter-device"]`, `["outcome","override"]`,
`["op","unlock.breakglass"]`, `["scope","calls"|"full"]`,
`["durationSecs","<n>"]`, `["at","<unix secs>"]` — content empty, no reason
text, no PII. `at` is an additive tag: the moment the ward pressed the
override, stable across wrap rebuilds (the gift-wrap's own `created_at` is
stamped when the wrap is built, which is the next poll after the press even if
the phone is offline, so it can be well before the wrap reaches a relay; a wrap
rebuilt after a day offline gets a new id and a new time). A consumer may
decline an `at` later than the wrap's own `created_at`, or implausibly old
(the guardian app uses 30 days), and date by `created_at` instead, while still
keying on it. Consumers fold copies of one override by `(machine, at)`, and an
older ward that omits `at` is dated by the rumor's `created_at` instead. The
override itself **never waits on the wire**: offline, the event is journaled
durably and emitted on reconnect. Guardian side: the carrier notifies
immediately on any `outcome=override` audit; MyCharter renders it in Activity
and the week. Configuration rides the **lifeline clause** as an additive
optional field — `breakGlass?: { enabled: boolean, scope: "calls"|"full",
durationMinutes: number }` (**absent = enabled**, full scope, 10 minutes — the
safety net must not depend on a guardian having configured anything — so the
guardian app MUST send an explicit `enabled: false` to turn it off) — and the lifeline `numbers` cap grows **1..3 →
1..5** plus an optional platform-sourced emergency entry
(`emergencyServices?: boolean`; the device resolves the region-correct number
itself, never a wire-carried digit string). **Absent = on**, like `breakGlass`:
the emergency-services button shows whenever the phone can place a call,
including with no lifeline clause at all or one that cannot be read, and only
an explicit `emergencyServices: false` hides it. The guardian app always sends
the field explicitly, `true` or `false`; absent is read as on only so that an
older or partial clause can never take the button away. Device-side acceptance of the
wider shapes MUST ship before MyCharter authors them (fail-closed validation
would otherwise render no lifeline at all).

The clause also carries **`torch?: boolean`** — offer the ward a torch on the
shade. A locked phone is still a light: a child walking home in the dark should
not have to use the emergency unlock just to see, and teaching them that the
break-glass button is for ordinary things devalues it. Off when absent, so
pre-torch payloads stay byte-identical. Unlike the wider `numbers` shapes this
needs **no ship-order guard**: the body does not deny unknown fields, so an
older ward simply ignores it rather than rejecting the clause. The device hides
the affordance entirely on hardware with no flash — never a dead control — and
the torch deliberately keeps burning if the shade goes away (a light that
snuffed itself out on unlock would be a nasty surprise halfway down a lane).
**[decide]** This kind/tagging differs from signet-app's existing guardian-
authored audit feed (`["t","audit"]`); reconcile to either a distinct device-
audit kind or a shared `["t","audit"]` + device-outcome vocabulary, and decide
whether to also wrap audits to the **dependant** when `audit_transparency` is
set (the device parses but does not yet act on that flag).

**Emergency call event (ABI 8, ward 0.8.1; additive).** Every time the ward
holds the lock shade's own emergency-call control to completion, through its
hold and then its 3-second cancel window, the device emits the standard device
audit with tags `["t","charter-device"]`, `["outcome","override"]`,
`["op","call.emergency"]`, `["at","<unix secs>"]` — content empty. Nothing else
rides on it: **never** a number, a duration, a reason or any PII. It is reported
on every completed press, whether or not a route to a dialler resolved, started,
threw or was refused. A cancelled countdown, including one cancelled by the
screen going off or by the shade being covered, emits nothing. The countdown is also cancelled, never
completed, when the phone slept through part of it, when the shade stops
showing its button, or when the shade is covered (another window takes the
screen or the focus), since in each case the ward could not have seen or
stopped it. While one press counts down, no other call button starts a second. It means:
the control completed its hold and cancel window, and the ward app then tried,
in turn and as far as each is available, the phone's emergency dialler, the
phone's own lock screen (which has an Emergency call button), its system dialler
and, last, a direct call (which may place the call outright). It tries each only
while its shade is uncovered with the screen on, so a press that completes while
the shade is covered, or just as the screen goes off, may try none of them. It
is not proof that anything appeared or that a call was placed. A lifeline entry
that merely happens to be an emergency number does not emit it.

`at` follows the break-glass rules exactly: the moment the press completed,
stable across wrap rebuilds; a consumer dates by `at` unless it is later than
the wrap's `created_at` or more than 30 days old, in which case it dates by
`created_at`. Like the override, it **never waits on the wire**: offline, the
event is journaled durably (the journal is flushed to disk as it is written, the
same journal as the override, and one wrap per press however many rounds it
waits) and emitted on reconnect. A journal that cannot be read is left alone
while that may be passing, and a press made meanwhile is reported as not
journaled; one that stays unreadable across four attempts over at least a
minute (running out of memory or file descriptors does not count) is set aside
and a fresh one started. Only the newest journal set aside this way, or set
aside as damaged, is read again: on each good read of the journal, and once it
parses it is merged back and deleted. It is moved out of the way before the
merged journal is written, so it is merged once even if it cannot then be
deleted. An older one is not read while a newer one remains. The ward app hands the report to the warden
before it records the press on the phone, and retries a refused one a few
times while the process lives. Consumers fold copies of one press by
`(machine, at)` **per op**, so a break-glass press and an emergency call in the
same second are two events.

On a phone without a usable emergency dialler, the unlocked fallback opens the
system dialler, where any number can be dialled; the control is reported all
the same.

**A guardian's release and the held audits.** When a guardian releases the
phone, the device makes one best-effort publish of every audit still held (this
event, the override and the screen-lock outcomes) to the guardian doing the
releasing, and then clears the journal, so nothing a ward pressed under one
guardian is ever told to the next. The journal is cleared at once and the
release never waits for a relay: the publish carries on in the background. A
journal the phone cannot read at that moment is set aside (kept on the phone,
never read again by the warden, and removed if it cannot be moved) rather than
left for a later round. A damaged one (not text, or text that does not parse) is set
aside as any damaged journal is: the warden may read it again, but it never
parses, so nothing in it is ever merged back. A phone journals an audit only while it is paired, and
stamps it on the phone with the guardian it is paired to; an older entry with
no stamp is stamped with the guardian paired when the warden next considers it.
An audit stamped for one guardian is never sent to another, even if the clear
failed. Each of those audits is also
offered to the local link, which carries them while the guardian still accepts
the session, so a release that arrived over the home network may carry them
back over it while the relays are down. A release that arrives with no relay,
or to relays that refuse, drops them.

The outcome is `override` on purpose: a carrier notifies immediately on any
`outcome=override` audit, so a carrier that predates this event still alerts
(it fails towards alerting), with the break-glass wording ("Emergency unlock
used"); a carrier that knows the op words it as an emergency call. A consumer
meeting an unknown `op` under `outcome=override` SHOULD say that an emergency
control was used rather than assume an unlock.

### Device STATUS feed — `CHARTER_DEVICE_STATUS = 31114` (v1 wire; emission deferred)

> **Coordination status.** The STATUS wire below is **frozen** in this contract,
> but **device emission is deferred** — `charterd` does not yet emit it (it needs
> the guardian/PWA half to exist). One feed, **two** consumers: the MyCharter PWA
> renders it for the guardian, and the multi-device consolidation aggregator (next
> subsection) sums it. Items tagged **[decide]** are genuine cross-repo choices
> that need Signet sign-off before either side ships.

A **machine-authored**, gift-wrapped-to-guardian status event, **one per child
per device** (the inner event `content`, JSON, `camelCase`):

```ts
// STATUS (31114, machine → guardian, gift-wrapped)
interface StatusPayload {
  v: 1;
  subject: Hex32;            // which child
  machine: Hex32;            // which device (== Pairing.machine) — the aggregation key
  ts: number;
  dayKey: string;            // 'YYYY-MM-DD' in the budget clause's tz (the daily reset boundary)
  weekKey?: string;          // ISO week key in the budget tz, when a weekly cap is set
  usedTodaySecs: number;     // THIS device's raw contribution today  → aggregation input
  usedWeekSecs?: number;     // THIS device's raw contribution this week
  windowLeftSecs: number;    // device's local view: schedule window left → display
  quotaLeftSecs: number;     // device's local view: budget quota left    → display
  effectiveSecs: number;     // min(window, quota) on this device         → display
  locked: boolean;
  lockReason?: 'schedule' | 'budget' | 'malformed' | 'standdown';
  source: 'guardian' | 'device-only' | 'unconstrained';   // which policy is in force for this child now
  pausedByAdmin?: boolean;         // an admin PAUSED enforcement on this device (Recovery tool) — on purpose
  enforcementGapSecs?: number;     // Linux: seconds this device went WITHOUT a running warden before it came back
  relayUnreachablePolls?: number;  // consecutive relay polls, most recent run, where every relay was unreachable
  transportUnavailable?: boolean;  // this device could not construct its own relay transport this run
  usageUnsaved?: boolean;          // this device's usage record has failed to save continuously for >=5 min; screen time is held PAUSED as a fail-safe while true
  clockSteppedBackFrom?: number;   // present only on the FIRST status after this device's clock stepped below its own previous ts; equals that previous ts
  seq?: number;                    // per-device sequence, strictly increasing across restarts (incl. a wipe) — the ORDERING signal once present; see below
  appLockArmed?: boolean;          // Linux: the app lock (fapolicyd) is armed and enforcing right now; a Linux warden that has it always sends true/false
  debuggingOpen?: boolean;         // Android: adb is allowed right now (DISALLOW_DEBUGGING_FEATURES is not set); a ward that implements `debugging` sends true/false, or leaves it out when it cannot read the platform
  activeTime?: string;             // §Times: the named-time id in force right now; absent when Free time or locked (pre-times payloads stay byte-identical)
  screenLockSecure?: boolean;      // Android: a secure screen lock (PIN, pattern or password) is set right now, as the platform reports it
  screenLockResetReady?: boolean;  // Android: a guardian screen-lock reset can be applied right now (the reset token is active)
  screenLockResetSupported?: boolean; // Android: false = the platform refuses a reset token on this device for good (it had a screen lock before Kintrinsic became Device Owner); see "Screen-lock reset"
  screenLockResets?: { id: string; result: string; at: number }[]; // Android: recent screen-lock reset outcomes, newest first, at most 16 — see "Screen-lock reset"
  pairingFloorRefusals?: number; // distinct clauses refused as older than this pairing since the warden started (at most 256); absent when none — see "Clauses from an earlier pairing"
  chargeableMinutesToday?: string; // THIS device's chargeable minutes today (learning excluded), MinuteSet base64url; absent when none — see USAGE_SYNC
  updateHealth?: {                 // our own update keeps failing; absent when nothing is stuck
    packageName: string;
    versionCode?: number;
    attempts: number;              // attempts so far, each counted as it starts
    sinceUnix: number;             // when the directive was first parked
    lastError?: string;
    terminal?: true;               // the platform refused this update for good; tried again only after a long back-off
    retryAtUnix?: number;          // with `terminal`: when it is next tried
  };
  usageAccessOff?: true;           // Android: the platform denies the ward app usage access, so the meter is blind
  unreadableClauses?: string[];    // stored clause kinds (wire `kind`, or the store key as a decimal string for a kind this build does not know) that are present but will not read
  ledgerUnreadable?: true;         // Android: a usage or extension ledger will not read; a stand-in meters in its place
  unenforceableApps?: string[];    // Android: packages a guardian rule names that the phone cannot suspend (a third-party Home with no system launcher to fall back to)
}
```

The device's own problem reports (`usageAccessOff`, `unreadableClauses`,
`ledgerUnreadable`, `unenforceableApps`, and `updateHealth.terminal`) are absent
in the ordinary state, never `false` or empty: absent means nothing to report.

**A consumer MUST NOT reject a STATUS it cannot fully name.** An unrecognised
`lockReason` (or `source`) has to DEGRADE — drop the field, keep the report —
never invalidate the payload. `lockReason` is display-only, and the rest of a
heartbeat is still perfectly good without it. MyCharter got this wrong until
2026-07-27: it returned null on any unknown reason, so a phone on newer firmware
reporting a word that build had never heard of vanished from the guardian's view
entirely — no last-seen, no time-left — and read as a **dead phone** rather than
a new vocabulary. That made every future clause kind a deployment trap, since
devices self-update on their own schedule and will always be able to run ahead of
a guardian's app.

The three `source` values match the device's `PolicySource` exactly: `guardian`
(a paired guardian's per-child clauses), `device-only` (the local fallback), and
`unconstrained` (a bound child the guardian hasn't set *and* with no device-only
limits yet — the absent-clause semantics named in the Authority section below).

**`unrecognisedTodaySecs?: number` (charterd ≥ 0.7.5, honest attribution).**
Foreground-screen seconds today that are **not vouched for** AND **not matched
by any identity any of the child's clauses currently name** (`learning`,
`buckets`, `appRules`, the standing `apps` clause — the process's ancestors
walked too, the same way `bucket_id_for` already does, so a guardian-governed
launcher and the game it spawns are judged as one thing).

**Not vouched for is exactly ONE thing:** the exe's owner is a **known,
non-root uid** — the ward could have written or replaced that binary. That
owner uid is read by `stat`ing the kernel's magic symlink `/proc/<pid>/exe`
itself, never the path string it renders to (see the mount-namespace forgery
below).

**SCOPE — what this field does NOT count, and why (binding).** A
**ward-authored payload run by a root-owned interpreter** (`java -jar
~/x.jar`, `python3 ~/game.py`) is **deliberately not counted**. Such a rule
was specified and withdrawn twice; the shape *"a root-owned program with the
ward's own file in its argv"* is not decidable from outside, because it is
equally the shape of a repacked jar and of **a system app opening the child's
own document**. Both separating rules attempted produced false accusations on
a real machine: a suffix + exec-bit test flagged `xed ~/homework.py` and
`evince ~/essay.pdf`; an interpreter allowlist keyed on the exe basename
flagged `drawing ~/art.png`, because the reference distro ships **130
`#!/usr/bin/python*` launchers in `/usr/bin` alone** (581 shebang launchers in
total, including the image editor and the desktop's own tools), every one of
which resolves `/proc/<pid>/exe` to the interpreter. The governing principle
wins: *absence of evidence must never become a finding* — a false "Charter
couldn't identify 3h" about a child is worse than missing a bypass.

So this field's scope is **software running from a ward-owned executable**,
which covers the realistic routes (a renamed binary, a home-installed
launcher and its bundled JRE, an AppImage) and not the skilled one (a
repacked jar under the system JVM). **A consumer must not present this number
as a complete account of unvouched software** — it is a floor, not a total.
Deliberate under-reporting in the safe direction is the design.

**Unknown ownership NEVER accrues.** A failed `stat` is not evidence: a
process that exits between the probe and the stat, or a `/proc/<pid>/exe` the
warden could never read, yields no owner and must never become a finding. Same
fail direction as a failed probe.

**Sandboxed apps have KNOWN ownership (normative; corrected for charterd ≥
0.7.5's magic-symlink rule).** A warden that reads ownership off the *rendered*
exe path sees nothing for a sandboxed app — a flatpak's `/proc/<pid>/exe`
renders `/app/bin/<foo>`, which exists inside the sandbox's own mount namespace
and not on the host — and so treats every flatpak as "unknown". A warden that
stats the magic symlink (as it MUST, per the rule below) resolves the real
inode through any namespace and therefore knows the owner. The resulting
verdicts are:

| sandboxed app | owner uid | `unrecognisedTodaySecs` |
|---|---|---|
| **system** flatpak (`/var/lib/flatpak`, root-owned) | `0` | never accrues |
| **`flatpak install --user`** (under the ward's own home, ward-owned) | the ward's | **accrues** unless a clause names it |

The second row is deliberate: a ward-installed sandboxed app the guardian has
not named is exactly the software this field reports. Naming it in any clause
(`learning`, `buckets`, `appRules`, `apps`) silences it, as for any other
ward-owned executable. Verified live against a real system flatpak and against
a ward-owned binary behind a namespace-only path.

**Suppression trusts KERNEL-RESOLVED IDENTITY ONLY.** Of everything an
identity matcher can read, only `/proc/<pid>/exe` comes from the kernel;
**argv0, the rest of argv, and the cgroup path are all written by the ward —
and stay ward-written when the exe is root-owned**, because the ward launches
the process and hands it both. Wide matching over all of them is right where a
match *restricts* — a forged field only gets the ward's own process killed, so
enforcement keeps every arm — and wrong where a match *spares*, because each
ward-writable field is then an off switch the ward holds. Each forgery below
was verified live against a governed identity, each earning no free time and
stopped by nothing, each previously silencing this counter:

<!-- The verbatim reproduction commands are omitted from this narrative (they
     are a paste-ready recipe); each row describes the technique and the field
     it forges. All were verified live and are closed by the single rule below. -->

| forgery (technique) | ward-writable field |
|---|---|
| copy a governed binary's name onto another binary | the basename of `exe` |
| launch with a spoofed argv0 | argv0 |
| wrap the process in a self-named unprivileged user scope | the cgroup path |
| put a `cmdline:` needle in your own argv | argv |
| launder any of the above through a root-owned ancestor inside the forged scope | argv + cgroup, past a root-exe gate |

The last row is why an earlier revision — "believe the `cmdline:`/flatpak
arms when the exe is root-owned" — was inert exactly where it had to bite:
the ward writes the argv and names the scope of the root-owned programs they
launch. So suppression is ONE rule: an exact governed match on the
kernel-resolved `exe` path — the process's own, or an ancestor's own (each
ancestor judged by its exe path alone, or being *started by* a forgery is the
way around it). A governed `cmdline:` identity (the system JVM running
Minecraft) is indistinguishable by construction from the pasted needle, so it
cannot suppress here; that supported path stays un-accused one level up — a
live bucket hit or a learning credit settles the same seconds, never both
credited and unrecognised.

**Ownership must be read from the magic symlink, not the rendered path.**
`/proc/<pid>/exe` is a *magic* symlink: `readlink` renders a path string
reconstructed for the reader's own mount namespace, while a `stat` **through**
the link is resolved by the kernel to the executable's real inode. On a
distro with unprivileged user namespaces enabled — the reference platform — an
unprivileged user-namespace bind mount (verbatim command kept out of the
public repo) needs no privilege and leaves the link *rendering* as
`/usr/bin/wc`, a genuine root-owned distro binary, to every reader outside the
namespace. Measured live: the rendered path stat'd **uid 0**, the magic
symlink **uid 1000**. Since root ownership gates free learning time (§Learning
above), the site-app runtime check, and this counter, a warden implementation
MUST take the owner uid from `stat("/proc/<pid>/exe")` and MUST NOT stat the
readlink result. The rendered string stays correct for identity and display.
The same rule covers a second case: a binary unlinked after launch renders
`<path> (deleted)`, which no longer resolves, so a path-based lookup returns
"unknown" — and "unknown never accrues" would turn one `rm` into permanent
silence.

Day-keyed on the same boundary as
`usedTodaySecs`/`learningTodaySecs`; **absent when zero or unknown**, so a
device that has never seen anything unrecognised stays byte-identical to a
pre-0.7.5 payload. The ward sees the same number on their own surfaces —
Charter's transparency invariant does not carve out an exception for what it
cannot identify.

**Why NOT "absent from the device's inventory" (the original design, revised
after review against a real machine).** That reading is a false accusation
waiting to happen: Charter's own lock shade (a `.desktop` `Exec=` naming one
binary while a different one actually runs), a browser installed as a
wrapper script (`Exec=` names the wrapper; the real binary an `exec` away is
a different path), a multi-process suite (LibreOffice's real process is
`soffice.bin`, never what any `.desktop` names), and anything installed as a
snap or under `/usr/local` (never scanned by the inventory at all) would ALL
have accrued hours of "Charter couldn't identify this" about a child's
completely ordinary afternoon — worse than the bypass this feature exists to
name. It was also forgeable in the SUPPRESSING direction: a single
ward-writable `.desktop` entry naming `~/.local/bin/java` would zero the
counter forever. The definition above is a POSITIVE signal instead — *"your
child spent time in software Charter can't vouch for"* — and it does not
depend on the inventory staying complete. Nothing about its suppression side
is closed "by construction": a ward cannot make their own binary root-owned,
but they can trivially make it *share a name* with a governed one, wear a
governed argv0, sit in a hand-made `app-flatpak-*` scope, or quote a
`cmdline:` needle. It is closed by the kernel-resolved-only rule above —
by refusing to read what the ward can write.

**PRIVACY RULE — binding.** `unrecognisedTodaySecs` is **one aggregate
number, and only ever that**. STATUS carries no per-app usage today by
design, and this field is no exception: naming *which* unrecognised program
ran — a path, a class name, a label, anything that would let the guardian
single out one running thing on the machine — would be per-app behavioural
reporting of a child, exactly the kind of ambient surveillance Charter
refuses to do. The guardian learns *"Charter couldn't identify this much
screen time,"* which is grounds for a conversation, not a dossier; joined
against `apps`'s `userInstalled` entries (immediately above) they can draw
their own conclusion without Charter narrating the session for them. No
future revision of this field may add a path/pkg/label sibling — a new,
separately-justified field would be required, and it would have to clear the
same bar.

**`enforcementGap?: { unexplainedBoots: number; lastNoticedAt: number }`
(ward ≥ 2026-08-07, S1).** Boots this device went through with **no warden
running**. Absent — never a zero — when there have been none.

A warden cannot witness its own absence. Android safe mode disables every
third-party package, a Device Owner included, so a safe-mode session produces
no tick, no lock, no app suspension and no report; the phone comes back
enforcing as though the holiday never happened. `DISALLOW_SAFE_BOOT` closes
the door, and this counts anyone who finds another one. What the platform
keeps regardless is its own boot counter, so the warden records the count it
last ran under and treats daylight beyond the expected +1 as boots it missed.
`lastNoticedAt` is when it *noticed*, never when the gap began — nothing was
running then to see it, and a start time would be a guess.

Three cases are **not** a gap and MUST NOT be reported as one: the same count
again (a service restart inside one boot), exactly one more (the ordinary
reboot being run through right now), and a count that went **backwards** (the
platform reset it — a wipe or a restore — so the baseline is retaken rather
than reporting hundreds of unwarded boots). A device whose platform keeps no
boot counter reports nothing: an absent counter must never manufacture an
accusation.

The counter is **monotone for the life of the install** — there is no
acknowledge-and-clear, because a counter a ward can reset by waiting is not a
counter. It is a **floor and a fact, not an accusation**: a flash, a restore
or a platform-level force-stop lands here too, and a guardian surface MUST
present it as "the warden was not running for N boots" and leave the reading
to the family. Numbers only, per the privacy rule below — it never names what
ran while nothing was watching.

**`pausedByAdmin?: boolean`, `enforcementGapSecs?: number`,
`relayUnreachablePolls?: number`, `transportUnavailable?: boolean`
(charterd Linux runtime; 03-G5/04-G6/B4/relay-health follow-up).** Four
absent-unless-true/non-zero runtime facts, mirrored from `charterd`'s
world-readable state file onto this wire so a quiet STATUS feed is never
mistaken for a dead device. `pausedByAdmin` says the Recovery tool paused
enforcement on purpose; `enforcementGapSecs` is Linux's seconds-shaped
account of a warden gap, deliberately a **different field** from
`enforcementGap` above — that one is Android's boot-count-shaped account of
the same idea, and the two platforms are not coerced into one shape.
`relayUnreachablePolls` counts consecutive polls where every relay in the
device's set was unreachable (distinct from `Ok(vec![])`, which is "reached,
nothing new"). `transportUnavailable` says the device could not even
construct its relay transport this run (an unusable machine secret, B4) —
cached clauses are still being enforced regardless of any of these four.

**`usageUnsaved?: boolean`.** Present and `true` only when the ward's usage
record has failed to save continuously for five minutes or more. While it is
`true` the ward holds the child's screen time PAUSED as a fail-safe, rather
than keep enforcing against a count it can no longer persist. Same
absent-unless-true posture as `pausedByAdmin` and `transportUnavailable`
above: an older ward that has never seen this condition never sends the
field, and a consumer must default it to `false`, never leave it undefined.

**`clockSteppedBackFrom?: number` (guardian-admission fix, review
2026-09-27).** Present **only** on the first STATUS a device emits after its
own wall clock is found to be below its previously emitted `ts`, and equal to
that previous `ts` exactly — the device's own signed vouching that a lower
`ts` is a genuine clock step, not a relay replaying an old wrap out of order.
Every other STATUS, including the device's own next ordinary heartbeat once
its clock has moved on again, omits it. It still exists and still decides
whether a consumer shows a "clock went backwards" note, but — once `seq`
(below) is present on both sides — it no longer decides which reading is
current.

**`seq?: number` (guardian-admission fix, review round 2, R2-2/R2-3).** A
per-device sequence a device MAY send, guaranteed to strictly increase
across restarts, including a wipe (seeded from wall-clock ms when the
device's own state is fresh, so a wiped device still sorts after whatever it
last sent). This closes a hole `ts` + `clockSteppedBackFrom` left open: the
marker's size is entirely device-controlled and reusable, so a genuine but
OLD step-back STATUS could be re-published by anyone (the gift wrap is
public on the relays) and, for as long as its marker still reached the
consumer's stored `ts`, be admitted as current again and again, displacing a
newer reading (R2-2). A restart also drops a consumer's in-memory
`clockSteppedBackFrom` bookkeeping, so a forced reboot alone could freeze a
consumer's view for as long as the wrap jitter allows (R2-3). A persisted,
monotonic `seq` is immune to both: a replay's `seq` can never be newer than
what it already lost to, and it survives a restart by construction.

**`appLockArmed?: boolean` (Linux, charterd releases after 0.7.9).** Whether the
ward laptop's **app lock** is armed and enforcing right now: fapolicyd
running, not permissive, with the rules `charter-applock arm` rendered for
the device's wards, so a program the ward downloaded or wrote into their own
files (or onto a USB stick) cannot be executed. Arming is a local, opt-in
guardian action on the device (`charter-applock arm`, or
`charter-setup --arm-app-lock`), never a clause and never automatic, so this
field is a report, not a command. Unlike the absent-unless-true fields
above, a Linux warden that knows about the app lock **always** sends it,
`true` or `false`, because "not armed" is something a guardian can act on;
**absent** means the device has no such control (Android, whose platform
sandbox is the equivalent) or predates the field, and a consumer must show
it as "unknown", never as "off". `true` requires every link at once
(Kintrinsic's rules file, the compiled rule set, enforcing mode and a live
daemon, rules that cover **every** current ward account on the device, and
no ward able to write near the top of a tree the rules trust by path);
anything missing reads as `false`, so a ward added after arming reads
`false` until the lock is extended to them. A boolean only: which programs
were denied never appears on this wire.

**Admission rule.** A consumer orders two STATUS readings for the same
device as follows, in order:

1. **Both readings carry `seq`.** Ordering is by `seq` alone — `ts` is not
   consulted for ordering at all. A strictly greater `seq` is admitted as
   current; an equal or lesser `seq` is a duplicate re-delivery or a replay
   / out-of-order delivery and is ignored.
2. **Only the incoming reading carries `seq`** (the device just adopted it,
   so the consumer's stored reading has nothing to compare `seq` against):
   the incoming reading is admitted if its `ts` is at or after the stored
   `ts`, or up to five minutes behind it (the upgrade itself — a device
   restart — can land a hair behind the last pre-upgrade heartbeat), or its
   `clockSteppedBackFrom` reaches or passes the stored `ts` (rule 4, still
   available beyond that tolerance). Anything else is a replay from before
   the device adopted `seq` and is ignored.
3. **Only the stored reading carries `seq`** (a replay from before the
   device adopted it, or a device that has regressed and lost its counter):
   never admitted, however new its `ts` looks — a bare `ts` proves nothing
   once this device is known to carry a sequence. A consumer SHOULD log this
   once per occurrence rather than fail silently, since it means either a
   relay is serving stale traffic or a device has regressed.
4. **Neither reading carries `seq`** (an older device, e.g. Android until it
   adopts this field): the pre-`seq` rule, unchanged — the stored current
   reading is whichever has the larger `ts`, UNLESS a lower-`ts` STATUS
   carries `clockSteppedBackFrom >= ` the stored `ts` (the device vouching
   that THIS is the moment its clock stepped back past what's currently
   shown). Any other lower-`ts` STATUS — no marker, or a stale one that no
   longer reaches the stored `ts` — is ignored as a replay or an
   out-of-order delivery. Equal `ts` is always a no-op.

Whenever a reading is admitted under rule 1 or 2 above, a consumer marks it
as clock-affected ("clock went backwards") when the admitted reading carries
`clockSteppedBackFrom`, OR its `ts` is below the reading it displaced — and
clears that note under the same rule as before: once a later admitted
reading's `ts` reaches or passes the recorded `clockSteppedBackFrom`, or a
bounded amount of time has passed, whichever comes first. The guardian PWA
implements all of this in `store/deviceStatusAdmit.ts`.

**Privacy.** Numbers + enums only — **no** child content, exec source path,
`time.extend` reason, name, or DOB ever appears. Delivery is E2E NIP-59
gift-wrapped to the guardian. `source` tells the PWA whether the guardian's
clauses or the device-only fallback is currently in force for that child;
`machine` + `dayKey` + the raw `usedTodaySecs` / `usedWeekSecs` are exactly the
inputs the consolidation aggregator needs (next subsection).

**[decide]** (Signet sign-off): the emission cadence; whether to also gift-wrap
the status to the **dependant** when `audit_transparency` is set (the device
parses but does not yet act on that flag); the exact field set.

### Scan-to-pair — `CHARTER_DEVICE_PAIR_OFFER = 31117` (guardian → machine)

An **unpaired** ward shows a QR carrying its machine key **and a one-time
token**:

```
charter://pair?m=<machine-hex-64>&t=<token-hex-32>
```

The guardian's phone scans it and replies with a PAIR_OFFER, gift-wrapped to
that machine key:

```jsonc
// PAIR_OFFER (31117, guardian → machine, inner event signed, gift-wrapped)
{
  "token": "<32 lowercase hex>",   // echoed from the ward's screen
  "relays": ["wss://…"],           // where the guardian will publish clauses
  "ts": 1730000000                 // seconds; the device bounds staleness on it
}
```

**Relays are per pairing, not a global default.** Whatever relay list a
pairing actually used — this offer's `relays`, or the guardian's compiled-in
defaults if it named none — is stored on that pairing (`pairing.json`'s
`relays` on `charterd`; the Android ward's own pairing record) and read from
there until an explicit guardian relay change. Changes to defaults do not
rewrite existing custom relay lists. **Legacy single-relay recovery:** on upgrade,
an old pairing containing `relay.trotters.cc` keeps that endpoint and adds
`wss://relay.snort.social`, `wss://nos.lol` and `wss://relay.primal.net`, preserving
other endpoints, the guardian, machine, subject, audit flag and pairing time.
The PWA also repairs old paired records with no relay list. This is applied
once: `relays_updated_at: 0` on the warden (`relaysUpdatedAt: 0` in the PWA)
marks completion. New pairings set this marker too. Later guardian choices
are honoured; Trotters is never added to a pairing that did not already use it
(old PWA records without a relay list are back-filled with their historic
Trotters relay plus the public defaults).

**Why this is safe, and the one rule that makes it so.** The payload names **no
guardian pubkey**. The device pins the **authenticated seal author** — the key
that actually sealed the wrap. A forged payload can therefore only ever
nominate its own sender, which is the whole point. *Never* pin a key read out
of the payload.

The token is the proof of **physical presence**: knowing it means having looked
at the ward's screen, the same trust basis as typing on the machine. Therefore:

- 32 lowercase hex (16 random bytes), compared in **constant time**.
- **Single use** — spent the moment a pin succeeds.
- **600-second TTL**, enforced against both the stored mint time and the
  offer's own `ts`; a future-dated `ts` is refused as clock-skew forgery.
- Stored **0600, root-only**. If the ward's own account could read it, the
  child could pair the laptop to a phone they control and grant themselves
  unlimited time. Minting is privileged (`charter-pair-invite`, pkexec'd);
  `49-charter.rules` denies the managed child pkexec.
- **A contested token pins nobody.** Two distinct keys presenting the same
  token means it leaked; the device refuses both rather than coin-flip on who
  owns the ward. The parent simply shows a fresh code.

The unpaired ward opens **only** this door, and only while a live token exists
— with no QR on screen it never even queries the relay.

**The offline path remains normative.** Scanning needs both devices online;
`bunker://` pasted into `charter-pair` is the no-internet fallback and is
unchanged. Its `--subject` is **optional**: MyCharter has no dependant pubkey
to give, so absent one the device mints a subject locally, exactly as the scan
path does.

### Offline relay recovery — `CHARTER_DEVICE_RELAYS = 31118` (guardian → machine)

The guardian exports a fully signed NIP-01 event as JSON, transferred locally
to the ward. No relay is needed to create or apply the code when the guardian
key is held locally; an external signer still needs its own transport. This
changes transport endpoints without re-pairing or clearing clauses, pending
asks or usage. Android accepts it under About this device → Change relays;
Linux uses `charter-pair --relay-code` with the JSON on stdin, under the
existing root/polkit write boundary, then restarts the warden.

The event has kind **31118**, `created_at` in Unix seconds, tags
`["t","charter-device"]` and `["p",<machine>]`, and content:

```jsonc
{ "machine": "<machine hex pubkey>", "relays": ["wss://one.example", "wss://two.example"] }
```

The warden requires the pinned guardian author, a valid canonical event ID
and BIP-340 signature, both tags, and a matching payload machine. It rejects
future events, events more than 600 seconds old, events predating the pairing,
and events at or below the last applied `relays_updated_at`. Relay lists must
contain 2–10 distinct secure endpoints after URL normalisation, without URL
credentials or fragments. Validation completes before any change; the new
pairing record is persisted before replacing the live transport. The accepted
event's `created_at` becomes `relays_updated_at`, surviving restarts to prevent
replay. The guardian records the list after the user confirms its application
on the ward. Automatic recovery never overrides a subsequent signed change.
Golden vector: `nostr/relay_config.json`, generated by `gen-nostr-vectors.mjs`.

**Private-relay access.** Updated wardens and guardians answer NIP-42 `AUTH`
challenges with kind-22242 proofs bound to that connection's relay URL and
challenge, signed by their stable machine or guardian key. A successful proof
retries the subscription or publish. Rejection stays a transport failure;
other configured relays continue independently. NIP-59 gift wraps retain
their ephemeral outer authors, so relay allowlists must authorise authenticated
connections rather than require the gift-wrap author to equal the stable key.
The carrier subscribes to the union of paired-device relays and public defaults.

### Screen-lock reset — `CHARTER_DEVICE_SCREEN_LOCK_RESET = 31122` (guardian → machine, Android)

A guardian must always be able to get into a ward's phone. The way in is a
**screen-lock reset**: the guardian sets the phone's own screen lock to a PIN
they choose, or removes it. It is honest by construction: **every reset is
recorded on the ward's device, where the ward can always look, and the device
shows the ward a notice**. No command, flag or later message can make a reset
silent or erase the record of it. Whoever holds the device can dismiss the
notice, a guardian included; the record stays. A ward with no screen lock is normal and supported;
nothing here requires one.

This is a one-shot imperative, like the RELEASE (31116, the parent-gated
unpair), and it follows the RELEASE's rules wherever this section is silent.
(The RELEASE has no section of its own; its rules are restated here.)

**Envelope.** A fully signed NIP-01 inner event: kind `31122`, tags exactly
`[["t","charter-device"]]`, `created_at` = `issuedAt`, signed by the **pinned
guardian key** — the same rule as RELEASE. On the multi-key model (several
guardian keys), any key allowed to sign CLAUSEs may sign it. It is sealed
(13) and gift-wrapped (1059) to the one device it targets, exactly like a
RELEASE, and never fanned out to the child's other devices. Content (JSON,
this field order):

```ts
interface ScreenLockResetPayload {
  v: 1;
  id: string;           // exactly 32 lowercase hex characters: 16 fresh random bytes per reset
  machine: Hex32;       // the device this reset targets (== that device's machine pubkey)
  issuedAt: number;     // the guardian's TRUE wall clock when it signed (unix secs)
  epk: Hex32;           // x-only pubkey of the one-use key the PIN is sealed with
  newPinSealed: string; // the new PIN, sealed to `machine` (below): 1 to 512 base64 characters
}
```

**The sealed PIN.** The PIN is never in the content in the clear, because
remote signers must never see it: a guardian who signs with a NIP-46 bunker
hands it this content to sign (`sign_event`) and the signed event to encrypt
for the seal (`nip44_encrypt`), and the bunker's prompts, history and logs are
outside the guardian app's control. So before anything is signed, the
guardian app makes a fresh secp256k1 key from its own random source, sets
`epk` to its x-only pubkey, and sets
`newPinSealed = nip44_v2_encrypt(plaintext, conversation_key(ephemeral_sk, machine))`.
It then discards the key. The `plaintext` is the new PIN as a JSON string:
`"123456"`, or `""` to remove the screen lock (with the quotes; a NIP-44
plaintext cannot be empty). It is exactly a double quote, `""` or 4 to 16
ASCII digits, and a double quote: no escapes and no spaces. Every PIN, and a
removal, pads to NIP-44's 32-byte minimum, so every seal is 132 base64
characters and its length says nothing about the PIN. Only the device's
machine key opens it, with `conversation_key(machine_sk, epk)`.

`issuedAt` must be the guardian's real clock, never a strictly increasing
counter that can run ahead of it: the device bounds freshness on this field,
and never on the seal or wrap `created_at`, which are jittered. Unknown
fields are tolerated, as on a RELEASE. Golden vector (hand-written, not
generated; fixed test keys and nonces make its seals deterministic):
`core/crates/charter-testkit/vectors/screen_lock/screen_lock_reset_vectors.json`.

**Acceptance (Android ward), in this order:**

1. **Authenticate.** The kind, the payload shape (`v == 1`, the `id` rule
   above, `epk` 64 lowercase hex, `newPinSealed` 1 to 512 base64
   characters; a plaintext `newPin` with no seal is refused), the inner
   event id and BIP-340 signature, the author
   == the pinned guardian, `machine` == this device, and the **pairing epoch**:
   `issuedAt >= paired_at`, so a reset signed before the current pairing is
   void, as a RELEASE is. Anything that fails is refused and **nothing is
   recorded**.
2. **Already answered.** An `id` the device has already answered changes
   nothing. Beyond the 16 outcomes it reports, the device remembers the ids
   of the next 112 it has dropped (128 in all), so a re-delivery stays a
   no-op unless that many resets arrive within the relays' two-day window.
3. **Window.** `now - 3600 <= issuedAt <= now + 300`, both edges inclusive:
   one hour back, five minutes forward, much tighter than a RELEASE's two
   days, because a reset is an "I am standing here now" action. Outside it,
   the device records `rejected_time`: its clock and the guardian's disagree,
   or the reset arrived more than an hour late.
4. **Floor.** `issuedAt` must be strictly greater than the `issuedAt` of the
   last **accepted** reset. Otherwise the device records `superseded`. Two
   resets signed in the same second: the second is superseded.
5. **Open the seal.** Only for a reset that has passed steps 1 to 4, so a
   re-delivery never yields a plaintext. The device opens `newPinSealed` with
   its machine key and `epk`. If it will not open (sealed to another key, or
   altered), or the plaintext is not exactly the form above, the device
   records `failed`. Nothing then waits for the platform, the floor does not
   move, and a reset the platform has not taken yet is left as it is.
6. **Accepted.** The floor and an `accepted` record are written durably
   **before** the platform can see the reset. If that write fails, the reset
   is not accepted, and the guardian, seeing no result, sends again. The
   accepted reset waits for the platform **in memory only**. A newer accepted
   reset replaces one the platform has not taken yet, which is then recorded
   `superseded`. A crash before the platform takes it loses it, which is the
   safe direction: the record stays `accepted` with no final result.

An outcome of steps 3 to 5 whose record cannot be written is not kept, even
in memory: the device answers as if the record had failed, and the next
delivery decides it afresh. Otherwise a restart would forget what the
guardian was told. A platform result (below) whose write fails is kept in
memory and written again on each tick until it lands.

A device opens a reset's wrap until it is two days old (see "Delivery
window"), and may see it on every poll until then; the local link may also
resend. Steps 2 to 4 make every re-delivery a no-op.

**Result.** The ward app applies the reset with the platform's reset-password
token and reports one of four results, which replaces `accepted`:

| `result` | Meaning |
|---|---|
| `accepted` | Received and handed to the platform; no final result yet. |
| `applied` | The screen lock was changed (or removed). |
| `failed` | The platform refused it or threw; or (recorded by the device, step 5) the sealed PIN would not open with this device's key, or held no PIN. |
| `not_ready` | The device's reset token is not active. On a device that already has a screen lock, it activates at the next unlock after it is set. |
| `notice_failed` | The ward's notice could not be recorded, so the device did not reset: there is no reset without a notice. |
| `rejected_time` | Outside the window (step 3). |
| `superseded` | Not newer than an accepted reset (step 4), or replaced before the platform took it. |

Exactly one outcome is recorded per `id`. `accepted` is the only one ever
replaced, and only by one of the four platform results. A guardian app shows
an `accepted` still unconfirmed an hour after the send as received but not
confirmed: the device may have restarted before the platform took it.

**The ward is told.** The ward app keeps an append-only screen-lock history in
device-protected storage, never containing a PIN, and shows a notice
("Your guardian changed your screen lock at 19:42 on 14 Nov. Ask them for the
new PIN." / "…removed your screen lock…") until the child acknowledges it on
the device. Acknowledgement is only ever a tap on the device, never a
command. The device cannot know who tapped, so a guardian holding the phone
can dismiss the notice; the history still keeps the reset, with no way to
delete it. The ward app refuses (answers `failed`) any reset whose `id` its
history already holds, even one the device core has long since forgotten, and
every reset it applies starts a new history record with its own unacknowledged
notice: reusing an old, acknowledged `id` can never make a reset silent. The
ward app's home screen also lists every reset with when its notice was
acknowledged (or "not seen yet"), alongside other local activity, and none of
it leaves the device.

**The record survives a release.** The device keeps its last 16 outcomes
(dropping the earliest recorded first), the answered ids and the floor in
device-protected storage, outside everything a RELEASE clears,
and the ward's history likewise. A re-paired device therefore still refuses a
replay, and its outcomes stay visible on STATUS (to whichever guardian it is
then paired with: ids and results only).

**Delivery.** Relays and the local link, like a RELEASE. Over the link the
ACK reports what the device did, never `ignored`: accepted → `applied`;
already answered → `unchanged`; `superseded` → `superseded`; `rejected_time`
→ `expired`; unauthentic, malformed or before the pairing → `refused`; the
sealed PIN would not open (step 5), or the record could not be written →
`failed`. The guardian app shows a problem ACK at once rather than waiting for
STATUS. A wrap the relays could not take, which the guardian's carrier holds
until the device is on the home network, is shown as held. A ward that predates this kind never
polls it and ACKs it `ignored`, so the guardian offers the reset only to a ward
whose version implements it **and** whose STATUS carries `screenLockSecure`.
Linux has no screen lock to reset: `charterd` does not poll this kind and
ACKs it `ignored`.

**STATUS.** `screenLockSecure` (a secure screen lock is set right now),
`screenLockResetReady` (a reset can be applied right now),
`screenLockResetSupported` (whether the platform will hold a reset token on
this device at all) and `screenLockResets` (the recorded outcomes,
`{id, result, at}`, newest first, at most 16; `at` is when the device recorded
the result, on its own clock). The guardian looks up its own `id`. A change to
any of them goes out on the device's next poll rather than waiting for the
heartbeat. Absent means a device with no such control, or one that has nothing
to report yet.

`screenLockResetSupported` is `false` when the platform refuses the reset
token outright (on Android, `setResetPasswordToken` throws
`SecurityException`). That happens for good on a phone that had a screen lock
and was unlocked before the ward app became its Device Owner: Android then
switches escrow tokens off, and only setting the device up again from a
factory reset brings them back. `screenLockResetReady` is then `false` too,
but no unlock will change it, so a guardian app shows that the device cannot
be reset remotely rather than "ready after the next unlock". Absent means
unknown, never `false`.

**AUDIT.** Each final outcome (`applied`, `failed`, `not_ready`,
`notice_failed`, `rejected_time`, `superseded`; not `accepted`) emits the
standard device audit with tags `["t","charter-device"]`,
`["outcome",<result>]`, `["op","screenlock.reset"]`, `["id",<id>]`,
`["at",<unix secs>]`, content empty. It is journaled durably and emitted on
the next successful poll, like the break-glass override event.

**The PIN.** It exists in the guardian app's sealing call, sealed in the
signed event, and opened in the ward's memory until the ward app takes it.
It never reaches the guardian's signer, local or remote. It is never written
to disk, never logged, and never put in STATUS or AUDIT, on either side. A
diagnostic of a refused reset names the rule it broke, never its content.

### Multi-device usage consolidation — `CHARTER_DEVICE_USAGE_SYNC = 31115` (reserved; contract-complete)

> **Coordination status (updated 2026-07-24, B3a).** IMPLEMENTED on the device
> side: **both wardens** (Linux `charterd` + Android JNI, via the shared spine
> broker) now ingest `USAGE_SYNC`, verify it against the pinned guardian
> (`charter-verify::verify_usage_sync` — same signed-inner-event gift-wrap as a
> CLAUSE, monotonic by `ts`), cache it per subject, and enforce the **pooled**
> budget (`cap − |own ∪ elsewhere|` under the union rule, scalar fallback).
> Both wardens also emit `activeMinutesToday` in STATUS (and, from the
> chargeable-minutes extension below, `chargeableMinutesToday`). **No new trust root.**
> The guardian-side aggregator/publisher is ALSO live (B3b, same day):
> MyCharter builds each device its elsewhere view from the STATUS feed and
> publishes guardian-signed USAGE_SYNC wraps, change-gated with per-subject
> strictly-monotonic `ts`. Items tagged
> **[decide]** still want Signet sign-off; the bitmap layout is frozen by
> cross-stack vectors (`charter-testkit/vectors/usage_sync/`).

**TRUST BOUNDARY — binding (S10, review 2026-08-07).** The figures consolidated
here are **self-reported by the devices**. A machine's signature on its STATUS
authenticates *who is reporting*; **nothing authenticates that the number is
true**, and everything downstream — the aggregator, the USAGE_SYNC payload, the
wardens' pooled enforcement, the guardian's weekly picture — inherits that.

A ward who extracts one device's machine key can under-report that device and
so enlarge their share of the pool on every SIBLING device. The precondition is
full compromise of a device they already control, which by itself defeats
enforcement *on* that device, so the delta is **cross-device only**. That is the
honest size of it — real, bounded, and not a reason to distrust the ordinary
case.

There is no fix at this layer and none is planned: a device is the only witness
to its own screen time, and a guardian's phone cannot see a laptop's foreground
window. The intended direction is to make dishonesty **visible** rather than
impossible — per-`(device, day)` monotonic counters, so a reported total can
never go *down*, plus a regression flag the guardian is shown. That is a
reflection surface, in keeping with the rest of Charter, not a lock. Any future
change here MUST NOT be described as making the numbers trustworthy.

**Keystone — identity is device-independent.** A child is **one** subject pubkey;
N devices each bind a local account to that subject. The guardian sends **one**
budget clause per subject and every device caches it — so the **cap** is shared
for free. Only **usage** must be consolidated.

**Aggregation model.** The guardian's backend (Signet) sums each subject's
`usedTodaySecs` / `usedWeekSecs` across all that subject's devices (from the
STATUS feed above) per `(subject, dayKey)` / `(subject, weekKey)`, and returns
each device a **spent-elsewhere** value — the sum of all *other* devices' usage
(this device excluded, so there is no double-count). It is delivered as a new
reserved inbound event, **guardian-signed** (the same pinned authority as a
CLAUSE — no new trust root):

```ts
// USAGE_SYNC (31115, guardian → machine, inner event signed, gift-wrapped)
interface UsageSyncPayload {
  v: 1;
  subject: Hex32;
  ts: number;
  dayKey: string;
  spentElsewhereTodaySecs: number;    // Σ usage of all OTHER devices today
  weekKey?: string;
  spentElsewhereWeekSecs?: number;    // Σ usage of all OTHER devices this week
  /**
   * UNION-RULE EXTENSION (additive, optional — see below): the union of all
   * OTHER devices' active minutes today, as a base64url 1440-bit bitmap
   * (bit i = minute i of dayKey local time was active on ≥1 other device).
   */
  elsewhereMinutesToday?: string;
  /**
   * CHARGEABLE-MINUTES EXTENSION (additive, optional): the union of all
   * OTHER devices' chargeable minutes today (their STATUS
   * `chargeableMinutesToday`), same encoding. Learning minutes are not in it.
   */
  elsewhereChargeableMinutesToday?: string;
}
```

**Union-rule extension (product-decided 2026-07-24; wire additive).** Summing
scalars double-counts *simultaneous* use (the child gaming on the laptop while
chatting on the phone would burn budget twice). The decided semantics: a
child's pooled usage is the **union of active minutes across their devices,
counted once**. To carry it: (1) each device's STATUS gains an optional
`activeMinutesToday` base64url 1440-bit bitmap alongside `usedTodaySecs`
(same self-reported trust class, no content — activity on/off per local
minute); (2) USAGE_SYNC gains the optional `elsewhereMinutesToday` above (the
guardian-side union of the *other* devices' bitmaps); (3) an enforcer that has
both computes `pooledUsed = |ownMinutes ∪ elsewhereMinutes|` and uses it in
place of `spentElsewhere + localUsed` (which remains the fallback when either
bitmap is absent — degrading to the scalar model, never failing). Bitmaps are
per-`dayKey` in the device's local tz, same as `usedTodaySecs`; the weekly
figure sums the daily unions. Freshness/monotonicity/offline rules are
unchanged — a stale or missing elsewhere-bitmap only *under*-counts the pool.

**Chargeable minutes (additive).** `activeMinutesToday` marks every active
minute, learning included, because learning is still screen time in the
guardian's picture. Learning is time-free for the budget, though, so the pool
must not union it: a minute of learning on the laptop would otherwise spend
the phone's allowance. So each device's STATUS also carries
`chargeableMinutesToday` (the minutes that drained its own budget: learning
excluded), the guardian unions the other devices' into USAGE_SYNC
`elsewhereChargeableMinutesToday`, and the device computes
`pooledUsed = |ownChargeable ∪ elsewhereChargeable|` (floored at its own
`usedTodaySecs`). The guardian sends `elsewhereChargeableMinutesToday` only
when every other device with `usedTodaySecs > 0` reported
`chargeableMinutesToday`. A view without it (an older guardian, or an older
device in the pool) but with `elsewhereMinutesToday` takes
`min(usedTodaySecs + spentElsewhereTodaySecs, |ownActive ∪ elsewhereActive|)`,
floored at the device's own `usedTodaySecs`: the scalar sum counts minutes on
two devices at once twice and the all-activity union counts learning, so each
only over-counts and the smaller is used. A view with neither bitmap takes the
scalar sum.

**Device enforcement extension (pure, additive layer).** Budget enforcement moves
from

```
quota_left = min over present caps of (cap − used)
```

to

```
quota_left = min over present caps of (cap − spentElsewhere − localUsed)   // saturating ≥ 0
```

where `spentElsewhere` **excludes this device** (no double-count) and `localUsed`
stays the device's own live usage ledger and keeps accruing between syncs. This is
one optional additive input to the enforcer (a `ConsolidatedUsage { daily, weekly }`)
— it does **not** rewrite the existing budget arithmetic.

**Durability / freshness.** `spentElsewhere` is durable per `(subject, dayKey)` /
`(subject, weekKey)`, **monotonic by `ts`** (a fresher `ts` supersedes; a stale
relay replay with an older `ts` is rejected), and implicitly **resets to 0 when
the period key rolls** (new day/week → 0 until that period's first sync). No `exp`
is needed.

**Offline + reconcile (the online constraint, made honest).** Offline, a device
enforces `cap − stale_spentElsewhere − localUsed` — siblings' *new* offline usage
is invisible, so a **bounded cross-device over-spend is possible** during an
offline window. On reconnect every device reports its full local usage via STATUS,
the aggregator re-sums and pushes fresh spent-elsewhere; if the consolidated total
now exceeds the cap, every device's `quota_left` saturates to 0 and **all lock**.
Over-spend is thus *caught and corrected on reconnect* — matching the
fail-safe-offline philosophy: offline you get per-device cap enforcement, not
consolidated.

**Trust boundary.** Usage is **device-self-reported**. `charterd` runs as root and
the managed child does not control it, so within-family device self-reports are
trusted (the anti-casual threat model). A replay of an old *lower* spent-elsewhere
(which would grant more time) is resisted by the `ts`-monotonic rule.

**[decide]** (Signet sign-off): the kind number `31115`; **guardian-signed** vs a
separately-pinned aggregator key (**recommend guardian-signed** — reuses the
pinned authority, no new trust root); the sync cadence; the offline fail-direction
— reset-to-0 vs **persist-last-known** (**recommend persist-last-known**); an
optional value-monotonic-within-period hardening on top of `ts`-monotonic; the
precise daily/weekly period-key derivation; and for the union-rule extension, the
bitmap encoding (base64url of 180 bytes proposed) + whether a weekly bitmap set
is carried or the weekly figure is derived guardian-side (**recommend derive**).

### Local link (v1) — direct guardian ↔ ward delivery on a home network

A second route for the **same** NIP-59 gift wraps, between a guardian carrier
(the Android guardian app) and its paired wards on one local network. It adds
no Nostr kind and changes no envelope, clause or grant shape: a wrap sent over
the local link is byte-identical to its relay copy (same event id), and the
receiver unwraps and verifies it exactly as it would a relay event. The link
never carries authority of its own. Relays remain the durable route; both
sides publish every wrap to relays in parallel with the local send. Design
rationale and the support matrix: `docs/local-network-design.md`.

**Roles and discovery.** The guardian carrier listens and advertises; wards
connect out and never advertise. Service type `_kintrinsic._tcp` (domain
`local`), instance name `Kintrinsic <4 random hex>` chosen once per install,
TXT `v=1` and nothing else. Discovery is a hint: identity is established only
by the handshake. The carrier listens on IPv4, preferring port 47615, and
accepts only private (10/8, 172.16/12, 192.168/16) and link-local (169.254/16)
peer addresses. A ward also retries the last address that completed a
handshake.

**Framing.** TCP. Each frame is a 4-byte big-endian length `N`,
`1 ≤ N ≤ 262144`, then `N` bytes of UTF-8 JSON: an array whose first element
is the frame type. A zero, oversized or unparsable frame closes the
connection. Unknown frame types are ignored (forward compatibility) but count
towards rate limits.

**Handshake** (5 s deadline). All values are lowercase hex; `cw`, `cg` are 32
fresh random bytes; `G` is the guardian key, `M` the ward's machine key;
signatures are BIP-340 over the SHA-256 of the UTF-8 string shown.

| # | Direction | Frame | Signature input |
|---|---|---|---|
| 1 | ward → guardian | `["HELLO",{"v":1,"challenge":cw}]` | — |
| 2 | guardian → ward | `["CHALLENGE",{"v":1,"guardian":G,"challenge":cg,"sig":sg}]` | `"kintrinsic-local-v1/guardian\n"+cw+"\n"+cg+"\n"+G` |
| 3 | ward → guardian | `["AUTH",{"machine":M,"sig":sw}]` | `"kintrinsic-local-v1/ward\n"+cw+"\n"+cg+"\n"+G+"\n"+M` |
| 4 | guardian → ward | `["READY",{"v":1}]` | — |

The ward sends step 3 only if `G` is its **pinned guardian** and `sg`
verifies, so a stranger never learns the machine key. The guardian sends
step 4 only if `M` is one of its **paired** devices and `sw` verifies. Any
failure closes the connection without a reason. The guardian answers HELLO
with CHALLENGE even to strangers; that reveals only `G`, which relays already
carry as a `p` tag.

**Session frames** (after READY):

- `["EVENT", wrap]` — guardian → ward: a kind-1059 wrap whose single `p` tag
  is `M`; ward → guardian: a kind-1059 wrap whose single `p` tag is `G`. The
  receiver checks the id and outer signature before accepting it.
- `["OK", wrapId, accepted, reason]` — receipt only: the wrap was accepted
  for processing (ward) or stored (guardian). Not proof of application.
- `["ACK", {"wrap":wrapId,"result":R,"ts":t,"sig":s}]` — ward → guardian, for
  each guardian wrap received over this link, after the broker has processed
  it. `s` signs `"kintrinsic-local-v1/ack\n"+G+"\n"+M+"\n"+wrapId+"\n"+R+"\n"+t`
  (`t` decimal unix seconds). The guardian accepts an ACK only from the
  session authenticated as `M`, for a wrap it sent to `M`.
- `["PING", n]` / `["PONG", n]` — the ward pings every 120 s; either side
  closes after 330 s without a frame.

`R` reports what the device's broker did, judged from its own state:

| `R` | Meaning |
|---|---|
| `applied` | Verified, and this delivery made it the device's state: the clause is now the stored clause for its `(subject, kind)`; the grant moved its request to Enacted or Denied; the release applied; the screen-lock reset was accepted. |
| `unchanged` | Verified, and already held: the same inner event is the stored clause, or the request was already answered. |
| `superseded` | An authentic clause not newer than the stored one; the stored clause stays in effect. |
| `expired` | A grant outside its validity window, or for an ask already expired or closed. |
| `refused` | Failed verification or validation, or no matching pending ask. |
| `failed` | Authentic, but could not be recorded or enacted. |
| `ignored` | A kind the device does not act on over the link. |

`applied` for `install.*` records the approval; it is not proof that the
operating system completed an installation. A screen-lock reset maps its
outcome onto the same words (see "Screen-lock reset"); `applied` there means
accepted, and the platform's own result arrives on STATUS. An `app.open` allow is applied
on a device only when both its GRANT and that device's `apps` CLAUSE report
`applied` or `unchanged`.

**Verification is unchanged.** A ward passes every locally received wrap to
the same unwrap and broker handlers as relay polling (`Broker::ingest_local`
→ `on_clause` / `on_grant` / release / usage-sync), so pinning, inner
signatures, freshness, nonce and consumed-`reqId` checks and the per-
`(subject, kind)` `issuedAt` floor all apply. The guardian console passes
every locally received wrap to the same unwrap and seal/machine checks as its
relay poll. Duplicates across routes collapse on the existing identities
(inner event, `reqId`, floors), and an older relay copy of a clause cannot
overwrite a newer local one. The session itself carries no channel
encryption or per-frame authentication: integrity rests on the per-message
signatures (inner events and ACKs) and the NIP-59 encryption of every wrap.

**Bounds.** Guardian: 8 unauthenticated connections (at most 2 from one
source address), 16 sessions, 4 per machine; ward: 4 sessions. Either side
closes a session that sends more than 600 frames in 60 s, well above a full
backlog flushed in both directions. Held wraps are bounded by count (the
guardian's inbound store also by total size, 8 MiB) and time-limited on both
sides, and a wrap too large for one frame is never held (see the design
note).

**Compatibility.** Additive. Peers without the link use relays only. A
carrier without the link methods leaves the console relay-only. Browser
guardians are relay-only. A future `v` increment is negotiated by HELLO and
CHALLENGE carrying `v`; a peer that does not recognise `v` closes. Golden
vectors for the three signature inputs live in
`core/crates/charter-link/tests/vectors/local-link-v1.json`.

### Authority + identity model (per-child, multi-device)

- **One pinned guardian** signs **every** CLAUSE and every USAGE_SYNC. Per-child
  and per-device keying changes *which subject / period* an event addresses, never
  the trust root — there is always exactly one pinned guardian authority.
- A **child = a subject pubkey**, independent of any device; an admin binds local
  account(s) to that subject (the privileged pairing step). **Device-only** limits
  are the **fallback**: an unpaired device, an offline gap, or a child the guardian
  has never set. **No-local-authority** holds: only root (the guardian acting
  locally) or the pinned guardian may set policy — **never** the managed child.
- **Whole-child precedence.** For a bound child with **≥1** guardian clause, the
  guardian owns **both** dimensions (an absent dimension = *unconstrained*, the
  guardian's intent); device-only applies **only** to children the guardian has
  never touched; otherwise unconstrained (the existing absent-clause semantics). A
  malformed guardian **schedule** fail-safe **locks that child**; a malformed
  guardian **budget** fail-**opens** (no cap) — the schedule remains the fail-safe
  gate. Both behaviors are scoped per child, so one child's bad clause can never
  affect a sibling.

## NIP-46 methods

Charter methods are vendor-prefixed `charter_*`. They live alongside the standard NIP-46 methods (`sign_event`, `get_public_key`, `nip44_encrypt`, etc.) on the same `kind: 24133` transport.

### Authorisation

`charter_*` methods may only be called by trusted-app pairings whose `kind` field is `'charter'`. The bunker rejects calls from `kind: 'app'` (or absent) pairings with:

```json
{
  "id": "<request id>",
  "result": "",
  "error": "charter:not_authorised"
}
```

Charter pairings are established the same way as regular trusted-app pairings (Signet) but the connecting app advertises `kind: 'charter'` in its `nostrconnect://` connect-metadata. The guardian sees and approves the elevated authority on the pair confirmation screen ("Pair Charter? This app will manage time, spend and content rules for {dep}").

Existing pairings (those without a `kind` field) are treated as `'app'` — auto-promotion is explicitly rejected.

### `charter_set_schedule`

Set or clear the per-origin schedule on a specific grant.

**Request:**

```json
{
  "id": "<request id>",
  "method": "charter_set_schedule",
  "params": [
    "<dependantId hex>",
    "<scope>",
    "<origin>",
    "<schedule JSON | null>"
  ]
}
```

- `dependantId`: 64-char hex pubkey.
- `scope`: scope string from Signet's scope inference (e.g. `"sign-in"`).
- `origin`: full origin string (e.g. `"https://roblox.com"`).
- The 4th param is either a JSON-encoded `GrantSchedule` or the literal `null` (= clear the schedule).

**Behaviour:** the bunker validates the schedule shape (rejecting on validation error), looks up the matching grant (creating one with `decision: 'allow', decidedAt: now` if none exists), saves the schedule field, and audits the policy change.

**Response (success):**

```json
{
  "id": "<request id>",
  "result": "{\"ok\":true}",
  "error": ""
}
```

**Response (validation error):**

```json
{
  "id": "<request id>",
  "result": "",
  "error": "charter:invalid_schedule"
}
```

The error message includes a human-readable hint after the colon — implementations MAY include `:` followed by a short description (e.g. `charter:invalid_schedule:end must be after start`).

### `charter_set_default_schedule`

Set or clear the dep-level default schedule.

**Request:**

```json
{
  "id": "<request id>",
  "method": "charter_set_default_schedule",
  "params": [
    "<dependantId hex>",
    "<schedule JSON | null>"
  ]
}
```

**Response:** same shape as `charter_set_schedule`.

### Future methods (reserved)

`charter_set_budget`, `charter_set_spend`, `charter_set_content`, `charter_set_comms` follow the same pattern: `(dependantId, [...scope keys], clause | null)`. Reserved in the namespace; not callable in v1.

`charter_get_schedule` / `charter_get_default_schedule` — read-side methods. Reserved; v1 dashboards read schedules via the existing dependant + grants sync rather than per-call lookup.

## Sign-time enforcement (consumer-facing)

Consumer apps (games) don't call `charter_*` methods directly. They call the standard NIP-46 `sign_event` and parse the response. When a clause blocks the sign, the bunker returns a structured error.

### Effective-schedule resolution

When a sign request `(dependantId, scope, origin)` arrives, the bunker computes the effective schedule:

1. `perOrigin = grant?.schedule` for the (dependant, scope, origin) tuple
2. `depDefault = dependant.defaultSchedule`
3. `effective = intersect(perOrigin, depDefault)` — pairwise window intersection. If either side has `paused: true`, the result is paused. If either is undefined, the other passes through.
4. If `effective` is undefined OR `isWithinSchedule(effective, now)` returns `{ allowed: true }` → proceed with the existing sign flow.
5. Otherwise → respond with the structured deny below.

This applies to sign requests whether or not a grant exists. Step 2 (dep-default) is what closes the unknown-origin bypass — a fresh sign-in to a never-seen-before origin during locked hours is silently refused (not enqueued for guardian approval at midnight).

Explicit deny grants (`grant.decision === 'deny'`) take precedence over schedule — a denied origin stays denied regardless of clock.

### Deny response shape

```json
{
  "id": "<request id>",
  "result": "",
  "error": "charter:clause_blocked:schedule:outside_allowed_hours"
}
```

The error format is **colon-delimited** with three meaningful segments after the namespace:

```
charter:clause_blocked:<clause>:<reason>
```

| Segment | v1 values |
|---------|-----------|
| Namespace | always `charter` |
| Action | `clause_blocked` for clause-driven denies; `not_authorised` / `invalid_schedule` / `not_found` etc. for method-call errors. |
| Clause | `schedule` (v1). Reserved: `budget`, `spend`, `content`, `comms`. |
| Reason | `outside_allowed_hours` (v1 schedule). `paused` for the `paused: true` case. Reserved per-clause as new clauses ship. |

### Structured data on deny (optional, behind a per-call hint)

The error string conveys the structured reason. Some consumers want richer metadata — e.g. "back at 4pm". v1 does NOT include this in the standard response (`error` is a string-only field per NIP-46). Implementations MAY emit additional metadata via:

- An audit event the consumer's clientPubkey is gift-wrapped to receive (see Audit), OR
- A future `charter_query_clause_status` companion call (reserved; not in v1).

**Why no inline `data` field in v1:** the NIP-46 response shape (`{id, result, error}`) is fixed, and adding non-standard fields fragments tooling. Pushing structured metadata into a side-channel (audit subscription) keeps the wire response standard.

### Privacy in deny responses

The deny error string carries the clause + reason but **not** the next-allowed time, schedule shape, or any timestamp. A curious or malicious game cannot infer the child's sleep window from the response itself. Consumers wanting "back at 4pm" UX must subscribe to the audit channel (see Audit) where the guardian has explicitly granted visibility.

## Audit events

The bunker emits a kind-31000 audit event for every clause-driven decision (allow under clause, blocked by clause). Audit events are **gift-wrapped (NIP-59)** to:

1. The guardian's pubkey (canonical, always emitted).
2. The dependant's paired-child client pubkey, if one exists AND the dep's `auditVisibility` resolves to visible (Signet's audit-log dual-address gift-wrap).
3. **(reserved for v1.x)** the consumer app's pubkey, if the dep's grant for this origin opts in. Not implemented in v1.

### Audit event shape

The unsigned rumor (kind 31000) before gift-wrap:

```json
{
  "kind": 31000,
  "pubkey": "<guardian pubkey>",
  "created_at": <unix seconds>,
  "tags": [
    ["t", "audit"],
    ["d", "<dependantId>:<ms timestamp>"],
    ["k", "<event kind being signed>"],
    ["outcome", "clause-blocked"],
    ["origin", "<origin>"],
    ["clause", "schedule"],
    ["reason", "outside-allowed-hours"],
    ["schedule-source", "per-origin" | "dep-default" | "intersection"],
    ["schedule-issued", "<unix seconds>"],
    ["next-allowed", "<unix seconds>"]
  ],
  "content": ""
}
```

The `clause` and `reason` tags compose: `clause` identifies which Charter clause refused (one of the reserved clause names), `reason` identifies the specific cause within that clause. The same naming structure appears in the wire error string (`charter:clause_blocked:<clause>:<reason>`).

**Privacy contract:** `content` is always empty. Tags carry only routing + classification + guardian-only metadata. The dependant's content (the template they were trying to sign) never appears in the audit log.

### Outcomes

| `outcome` tag value | Meaning |
|---------------------|---------|
| `approved` | Guardian prompt approved. |
| `denied` | Guardian prompt denied. |
| `auto-approved` | Allowed under existing grant or auto-stage policy. |
| `auto-denied` | Refused under existing deny grant. |
| `clause-blocked` | Refused by a Charter clause (v1: schedule). |
| `ceremony-complete` | Lifecycle: independence ceremony completed. |

The `clause` tag and downstream metadata tags only appear on `clause-blocked` outcomes.

## Cross-device sync

Charter clauses sync via the existing #143 grants-sync rail (per-origin) and #121 dependant-sync rail (dep-default). The sync wires now carry the `schedule` and `defaultSchedule` fields respectively.

**LWW posture:** schedule freshness is independent of the underlying record's freshness. A grant's `decidedAt` and a schedule's `issuedAt` are independently merged — the newer schedule wins regardless of which side has the newer grant decision. Remote breaks ties on equal `issuedAt`.

**Validation on receive:** sync receivers MUST validate inbound schedules (same invariants as `validateSchedule`). Malformed schedules are dropped without rejecting the rest of the record.

## Cross-stack constant parity (§5.6)

These magic numbers ride the wire between the guardian PWA (TypeScript) and the
wardens (Rust). If the two stacks disagree on any one, valid messages are
**silently rejected** — a wrap outside the jitter window, a grant outside the
skew window, a kind that doesn't match. They are pinned by a parity test on
each stack (`core/crates/charter-spine/tests/contract_constants.rs` and
`apps/charter-app/src/wire/contractConstants.test.ts`); change a value here and
you change it in both, or a red test tells you which stack drifted.

| Constant | Value | Rust | PWA |
|---|---|---|---|
| Wrap freshness jitter | `172800` (2 days) | `nip59::MAX_JITTER_SECS` | `MAX_WRAP_JITTER_SECS` |
| CLAUSE wrap maximum age | `2592000` (30 days) | `nip59::CLAUSE_WRAP_MAX_AGE_SECS` | (device-side only) |
| Long poll lookback after start or a gap over | `3600` s | `nip59::POLL_RESYNC_GAP_SECS` | (device-side only) |
| CLAUSE grace before `paired_at` | `172800` (2 days) | `CLAUSE_PAIRING_GRACE_SECS` | (device-side only) |
| Grant freshness skew | `300` s | `verify::FRESHNESS_SKEW_SECS` | (device-side only) |
| Max `time.extend` minutes | `1440` | `MAX_EXTEND_MINUTES` | `MAX_EXTEND_MINUTES` |
| Max child `reason`/`label` len | `280` | `MAX_REASON_LEN` | `MAX_REASON_LEN` |
| Max named times per `times` clause | `16` | `MAX_NAMED_TIMES` | `MAX_NAMED_TIMES` |
| Max named-time label len | `60` | `MAX_TIME_LABEL_LEN` | `MAX_TIME_LABEL_LEN` |
| Warn thresholds | `600` / `60` s | `enforcer` (10-/1-min) | (device-side only) |
| STATUS heartbeat | `60` s | warden `STATUS_HEARTBEAT_SECS` | (device-side only) |
| Screen-lock reset window | `3600` back / `300` s ahead | `SCREEN_LOCK_RESET_MAX_AGE_SECS` / `SCREEN_LOCK_RESET_MAX_AHEAD_SECS` | (device-side only) |
| Kinds | 1059/13/31111/31112/31113/31114/31000/31116/31117/31118/31122/30100 | `primitives::kinds` | `wire/*` |
| Marker tag | `["t","charter-device"]` | `kinds::marker_tag()` | `MARKER` |

## Versioning

- Clauses carry `v: 1` today. Future bumps signal incompatible shape changes.
- **A body whose `v` exceeds the highest version an implementation implements
  MUST be treated exactly as an unreadable clause of that kind — never
  evaluated by the rules of an earlier version.** Parsers ignore unknown
  fields, so a future body otherwise deserialises cleanly into the old shape
  and is enforced with whatever its bump changed silently dropped: a `budget`
  that moved to `dailySeconds` would read as *no cap*, and a `tethering` body
  would keep its `raw` arm, i.e. unfiltered upstream internet. The required
  behaviour is therefore each kind's own fail-safe: `schedule` locks
  (malformed), `budget` reads as `paused` (quota 0 on both axes), `tethering`
  is `blocked`, `debugging` is `blocked`, `connections` is `saved` / `paired`,
  `content` fails closed, and a
  capping kind such as `buckets` caps nothing.
- The contract version (this document) is `v0.1` — pre-stable.
- The NIP-46 method namespace is `charter_*`; we do not draft an upstream NIP until the namespace stabilises (matches the `heartwood_*` discipline).

## Reserved error codes

| Error | Meaning |
|-------|---------|
| `charter:not_authorised` | Caller's pairing is not `kind: 'charter'`. |
| `charter:invalid_schedule` | Schedule failed `validateSchedule`. |
| `charter:not_found` | Dependant or grant referenced does not exist. |
| `charter:clause_blocked:schedule:outside_allowed_hours` | Sign refused outside schedule windows. |
| `charter:clause_blocked:schedule:paused` | Sign refused while schedule is paused. |
| `charter:method_not_supported` | Unknown `charter_*` method. |

Future codes follow `charter:<action>` or `charter:clause_blocked:<clause>:<reason>`.

## Charter-aware consumer apps (the in-app layer) — v0 draft

> **Status.** Drafted 2026-07-23 against the face/vault design (D6: three
> enforcement layers, one adjudication point). ExampleGame is the marquee
> template implementation — this section is written so ANY app can adopt it,
> never as a private first-party hookup. Shapes marked **frozen** reuse wire
> machinery already proven on-metal; items tagged **[decide]** need sign-off
> (Signet's and/or the template app's) before either side ships.

A **Charter-aware app** participates in the wardship at the layer only it can
enforce — its own insides (session length, feature gates, mods, spend). The
division of labour is fixed by design D6:

- The app **enforces silently** from standing clauses it holds.
- When it hits an ask its clauses cannot decide, it **emits a REQUEST** to the
  guardian surface — the same one inbox as device time asks — and honours the
  signed GRANT (or its absence) that comes back.
- The app **never grows a second voice** to the guardian: no in-app parent
  PIN, no email-a-code, no separate notification channel. One inbox, one
  brand asking questions.

### Ask/grant wire (frozen shapes, reused machinery)

Consumer asks ride the existing device-brokering kinds — REQUEST 31111 /
GRANT 31112, gift-wrapped (1059), guardian-pubkey-addressed — with the same
`RequestPayload` envelope (`v/op/reqId/nonce/subject/machine/ts/params`) and
the same params-echo rule on grants. New `op` values (namespace `app.*`):

```ts
// The generic in-app ask. `askKind` scopes the request inside the app;
// the guardian surface renders `summary` verbatim (≤120 chars, ward-visible
// language, no markup).
interface AppAskRequestParams {
  appId: string;          // the app's stable id (Android pkg / origin) — must
                          // match the identity the transport authenticated
  askKind: string;        // app-defined, e.g. "mod.install", "feature.enable",
                          // "session.extend"
  summary: string;        // "Robin asks to install the Dragons mod"
  detail?: object;        // app-defined payload the grant echoes verbatim
}
interface AppAskGrantParams {
  appId: string;          // echo
  askKind: string;        // echo
  detail?: object;        // echo — the app enacts EXACTLY what was approved
  standing?: boolean;     // guardian chose "…and make this a rule" (D7); the
                          // app MAY cache the outcome for identical asks, and
                          // the surface ALSO authors the matching clause —
                          // the clause is authoritative, the flag is a hint
}
```

- `op: "app.ask"` for the lot — the surface routes/renders on `askKind`.
  **[decide]** one generic op vs. an enumerated op per ask family
  (`app.mod.install`, …): generic keeps the device/proto layer closed to
  app-specific churn (preferred); enumerated gives typed params. Proposal:
  generic, with `askKind` conventions documented per template app.
- Deny is the existing signed 0-value grant pattern (an answered "not now"),
  never silence; unanswered asks expire client-side like `time.extend`.

### In-app clauses (standing policy the app enforces)

**[decide]** (surface + template app): the in-app rule set rides either
(a) the existing per-app `apprules` clause grown an `scopes` map, or (b) a new
`appscopes` clause kind (store_key from the next free number at freeze time).
Proposal: **(b)** — `apprules` is device-enforced (suspension) and its
consumer is the warden; in-app scopes are app-enforced and their consumer is
the app. Distinct enforcement points, distinct clauses (mirrors the
`schedule`-vs-`budget` split).

```ts
// Proposal sketch — freezes only at [decide] sign-off.
interface GrantAppScopes {
  v: 1;
  appId: string;
  // App-defined scope rules; the app is the only interpreter. Examples:
  // { "mods": {"posture": "allowlist", "allowed": ["dragons"]},
  //   "chat":  {"enabled": false},
  //   "session": {"dailyMinutes": 45} }
  scopes: Record<string, object>;
  issuedAt: number;
}
```

### Transport & identity **[decide — the load-bearing choice]**

How does the app's ask reach the relay, and what key signs/wraps it?

- **(T1) Via the ward's Signet session (proposed).** The app is signed in
  through the ward's Signet (NIP-46); it calls a `charter_app_ask` method on
  that session; the **bunker** wraps/publishes the REQUEST to the guardian
  pubkey and returns the GRANT outcome over the same session. Trust story:
  the bunker authenticates the app session (origin == `appId`), so a foreign
  app cannot impersonate ExampleGame; the app needs no Nostr plumbing of its
  own; clause delivery (`appscopes`) rides the same session state. Cost: a
  new NIP-46 method needs Signet sign-off (same coordination lane as
  `charter_set_schedule`).
- **(T2) App-held machine key, direct relay publish.** The app mints a
  keypair and speaks the device-broker transport itself (what `charterd`
  does). No Signet dependency, works for non-Nostr apps — but attribution is
  self-claimed (`appId` unverifiable), pairing UX must be built per app, and
  it bypasses the bunker's enforcement seat. Kept as the documented fallback
  for apps outside the Signet ecosystem; not the template path.

Proposal: **T1 primary** — it is exactly the "Signet enforces, Charter
adjudicates" split, and the sign-in session is the only place `appId`
attribution is real.

### Audit

Every app ask + outcome emits the standard audit event (kind 31000) with
`clause: "appscopes"` and the existing outcome vocabulary (`approved` /
`denied` / `auto-approved` / `expired`). The ward-visibility rule follows
the audit section above unchanged; `summary` MAY appear in audit content,
`detail` MUST NOT (it is app-private, like `reason` on `time.extend`).

### What the template app must demonstrate (ExampleGame acceptance list)

1. Reads an `appscopes` clause and enforces at least two scope kinds silently.
2. Emits an `app.ask` on an undecidable gate; renders "asked / granted /
   not now" states honestly in-game (ward-warm copy, no dark patterns).
3. Enacts a grant exactly (`detail` echo), including a deny.
4. Handles offline: cached clauses keep enforcing; asks queue or fail
   honestly; no fail-open on relay loss.
5. Never prompts the guardian itself (the one-voice rule).

## Implementation status

| Component | Status |
|-----------|--------|
| Schedule clause data model | Implemented in Signet (`forgesworn/signet-app` `7e88c98`) |
| Sign-time enforcement | Implemented (`16401fa`) |
| Cross-device sync | Implemented (`55ddad7`) |
| Deny error string format | Aligned to this contract (commit follows). Both `charter:clause_blocked:schedule:outside_allowed_hours` and `:paused` reasons emitted. |
| Audit event tags | Aligned to this contract (commit follows). `clause` + `reason` tag separation applied. |
| `charter_set_schedule` NIP-46 method | Not yet implemented. Phase 4 of the Signet schedule rollout. Blocked on encryption-key threading inside `useBunkerServer`. |
| `charter_set_default_schedule` NIP-46 method | Not yet implemented. Same phase. |
| Authorisation gate (`kind: 'charter'`) | Type field added (`19d538a`); enforcement gate ships with phase 4 method dispatch. |
| Per-child CLAUSE `subject` (kind 31113) | **Contract-frozen + device-consumed this session.** `charterd` ingests per-`(subject, kind)` clauses and resolves whole-child precedence (guardian over device-only); absent `subject` stays the single-child default, golden vectors unchanged. |
| Device STATUS feed (kind 31114) | **Contract-frozen + device-emits.** `charterd` publishes per guardian-bound child, gift-wrapped to the guardian (throttled: displayable state-change + 60s heartbeat), numbers/enums only. The PWA-consume half + live pairing exercise remain; `usedWeekSecs`/`weekKey` are aggregator-deferred. |
| Multi-device USAGE_SYNC (kind 31115) | **Contract-frozen but device-deferred.** Consolidation protocol fully specified; reserved — no device code this session. |
| Guardian surface (MyCharter + carrier APK) | **Live (2026-07-22).** Request intake, Approvals inbox, local-key signing/GRANTs, clause authoring incl. `tethering`/`update`/`lifeline`; the carrier APK holds the relay socket for reliable wake. Signet-bunker vault mode: designed, not yet built. |
| `lifeline` clause (store_key 9) | **Shipped device+surface (2026-07-22).** Guardian numbers callable from the ward's lock screen (spec D9); fail-closed body validation both ends. |
| `standdown` clause (store_key 13) | **Android PROVEN on hardware 2026-07-27** (warning + lockout on a real ward's phone); **Linux code-complete** in charterd 0.4.0, not yet run on a laptop.|
| Local link (v1) | **Code-complete, hardware verification pending.** Guardian carrier listener, Linux and Android ward clients, console routing and signed ACKs. No new kind; vectors unchanged. |

## References

- Charter positioning — `forgesworn/signet-plans/docs/plans/2026-05-08-charter-positioning.md`
- Signet schedule design (clause-internal implementation) — `forgesworn/signet-app/docs/superpowers/specs/2026-05-08-per-origin-schedule-design.md`
- NIP-46 — Nostr Connect (the underlying transport)
- NIP-59 — Gift wrap (used for audit events)
- Signet — audit-log dual-address gift-wrap
- Signet — per-origin grants + sync
- Signet — trusted-app pairings (`kind` field added in `19d538a`)
- Signet — Charter clause #1 implementation tracker (this work)

### Android battery scheduling in signed device configuration

Kind 31118 may additionally carry `battery` in its content:

```json
{"machine":"<machine hex pubkey>","relays":["wss://one.example","wss://two.example"],"battery":{"screenOffSecs":300,"ordinarySecs":60,"requestBoost":true,"openingBoost":true,"boostSecs":120}}
```

The existing guardian signature, machine binding, ten-minute TTL, pairing epoch
and persisted `relays_updated_at` replay floor cover the entire configuration.
All validation precedes persistence. Allowed screen-off steps are 120/300/600
seconds; ordinary-use steps 30/60/120; request windows 60/120/180. Both boost
flags must be booleans. Invalid signed values are rejected atomically.
Absent `battery` preserves a previously configured choice, defaulting to
Balanced on an older pairing. Invalid local battery metadata defaults without
making the pairing identity unreadable. The Android ward alone uses these
values; Linux preserves the metadata but retains its existing cadence.

This uses the existing offline signed-code transfer, including when relays
are unavailable. The guardian console goes through its authorised signer
(including NIP-46 when selected). It does not publish this code as a clause or
claim remote receipt. The ward applies it in About this device; the guardian
must confirm the current relay list before signing because this configuration
also confirms that list. Older ward software rejects the additional field;
upgrade the ward before using battery codes. No enforcement permissions or
watchdog timings are changed. Golden vector: `nostr/battery_config.json`.
