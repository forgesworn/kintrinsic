# Changelog

## 0.86.0 (2026-12-23)

### Features

- use ForgeSworn QR for the guardian and family screens

### Bug Fixes

- read APK signers with the pinned build-tools when publishing a draft (release)



## 0.85.0 (2026-12-17)

### Features

- report chargeable minutes and pairing-floor refusals on STATUS (android)
- report chargeable minutes and pairing-floor refusals on STATUS (charterd)
- carry the device's own problem reports in the payload, not a publish-time splice (status)
- show refused pre-pairing rules and unblockable home screens (charter-app)
- pool only chargeable minutes across a child's devices (charter-app)
- show the phone's own problem reports, with what to do (charter-app)
- let a guardian remove a device that can never answer (charter-app)
- send the emergency call button as on unless turned off (charter-app)
- add a --reannounce mode for partial relay publication (release)
- device npubs, relay-allowlist copy; guardian 0.2.6 (#48) (charter-app)
- a disconnected phone keeps its home-network link until a deadline the carrier enforces (carrier)
- the carrier roster says when a device was disconnected and never carries an empty name (app)
- emergency alerts get their own channel, one row for strangers and no repeat for a rebuilt press (carrier)
- the roster names released devices, and audits get their own dedup list (carrier)
- a press the ward held until the guardian disconnected it still reaches Activity (app)
- warn on the home screen when this phone will not alert for an emergency button (app)
- judge a carrier-held press's freshness from when the carrier checked it (app)
- keep every emergency audit for the console, one row per press (carrier)
- forward the press time on an audit verdict (jni-guardian)
- show an unknown emergency control, say what is known, and never crash on an unknown outcome (app)
- the shade's emergency call button reports to the guardian (android)
- the warden journals an emergency-call audit, and its journal is fsynced (ABI 8) (android)
- tell the guardian on every use of the ward's emergency-call button (carrier)
- show every use of the ward's emergency-call button in Activity (app)
- Activity on this phone, a permanent log of what is out of the ordinary (android)
- a screen-lock record knows when its notice was acknowledged (android)
- say when a phone's screen lock can't be reset remotely (guardian)
- report when a phone can never take a reset token (screen-lock)
- apply the guardian's screen-lock reset and always tell the child (android)
- ward side of the screen-lock reset (ABI 7) (android-jni)
- verify and deliver screen-lock resets (core)
- screen-lock reset kind, payload and STATUS fields (wire)
- reset a ward phone's screen lock, and show its screen-lock state (guardian)
- own QR encoder from @forgesworn/qr
- stretch the dark liveness alarm to 5 minutes on Longer battery (ward)
- step the amount by twenty as well as five (app)
- let the ward pick how much time to ask for, and the guardian grant beyond it (ask)
- tiered Wi-Fi and Bluetooth access set by the guardian
- reach Wi-Fi and Bluetooth from the Android lock screen
- add configurable battery and responsiveness behaviour
- --from-draft writes the channel's download manifest itself (release)
- pin the sysadmin's release cert and describe the in-place rotation (release)
- make the v3 rotation lineage from the old key and the new public certificate (release)
- tagged releases build and sign in CI into a draft; the maintainer verifies and announces it (release)
- opt-in app lock — charter-applock arms fapolicyd only after a permissive self-test, disarms in one command, and STATUS reports appLockArmed (linux)
- a Linux ward's card says whether its app lock is armed (guardian)
- no project relay is a default; each pairing keeps the relays it was made with (relays)
- GitHub Releases serve the files, Blossom mirrors them, the signed Nostr event stays the update signal (release)
- relay health, an enforcement gap, an admin pause and a dead transport reach the guardian (status)
- the child's home screen — time left first, About this device behind it, and an icon (ward)
- "Remove from device" — an additive `hidden` list the ward enforces with setApplicationHidden (apps)

### Bug Fixes

- never thaw a locked ward, and leave other consoles alone (charterd)
- break a grab whatever the keyboard settings, and keep the lock window in place (charter-lock)
- end a locked ward's console logins and thaw only as a last resort (charterd)
- take the input back when another client holds it (charter-lock)
- show setup's own warnings, read a final config line with no newline, and wait for the lock once per install (setup)
- a phone whose version shows the emergency button by default is not in doubt (charter-app)
- let go of the setup lock before an error dialog, and bound the package's wait (setup)
- retire a gift only once every ward's ledger holding it is saved (charterd)
- while enforcement is paused, neither the guardian's rules nor the local limits read as in force (charterd)
- end a ward's release only once setup or --cron-guard has succeeded (setup)
- at the cap, a trusted midnight's chain merges its oldest days under the older key (schedule)
- count a second flooded on a relay capping its pages below 100 (relay)
- a zombie or a process already killed this tick does not keep the escape sweep going (charterd)
- one run at a time, locked before the starting state is read (setup)
- save a damaged gift record once it is started again (gifts)
- only programs on root-owned paths decide whether a refresh disarms (applock)
- keep the poll stamp no later than what a relay owes, and let it move back (poll)
- bring the Mint tray's lockfile up to date, and check every lock in CI (release)
- say when a phone may not show the emergency call button yet (charter-app)
- never delete a picked document that may be an existing backup (carrier)
- keep the child when "Remove anyway" leaves another device (charter-app)
- a poll stamp ahead of the clock counts as none (transport)
- a site the guardian denied is not served in its restricted form (android)
- fill the new update-health fields (charterd)
- keep a hold approved for a device while its own app rules are edited (charter-app)
- leave the install queue undrained until the first unlock (android)
- approved store 0711, approved launchers gone on purge, scripts under test (packaging)
- let each ward run only its own approved programs (applock)
- weigh the guardian's denies against allows by longest match in the DNS filter (android)
- say whether the guardian's rules or the local limits are in force (console)
- own clause path keeps the pairing floor, files oldest first, takes gifts by id and seals them on release (android)
- file an approved program under the ward recorded as asking (charterd)
- keep an app-open hold approved while the app rules are open (charter-app)
- apply every filed gift and retire each once the ledger is saved (charterd)
- read the inbox once per round and move its since only past a complete window (android)
- poll the relays with one inbox read and keep the last good poll across a restart (charterd)
- keep the day's set-aside time until a clock's return is complete (charterd)
- say when a store cannot hold per-child approvals, and repair the rest (charter-sys)
- backfill owed stretches before flooded seconds (relay)
- record the Home pin before setting it, and lift it on any release (android)
- bound gift id retention and keep used ids across a release (spine)
- rebuild the visible set when usage access or the screen comes back (android)
- keep the Home pin record in device-protected storage (android)
- keep sweeping while an escaped process is found, killed or not (charterd)
- stop a lost picker answer leaving the backup save stuck (carrier)
- an unreachable relay owes the window it missed (relay)
- exempt only a system launcher from suspension (android)
- keep a flooded second owed and keep every relay gap until read (relay)
- drop to the child in pactl itself so the timeout kill reaches it (charterd)
- repeat the escape sweep until it finds nothing (charterd)
- judge a looping sound stream by its process, not its thread (charterd)
- strip invisible format characters from ward-supplied text (charter-app)
- tie a learning window's sanction to its own profile and an untraced browser (charterd)
- keep per-device overrides written while a rule page is open (charter-app)
- leave the install queue alone when the update clause will not read (android)
- cap the private copy of a staged APK and hash it as it is copied (android)
- keep readable ledgers when only their owner record will not read (android)
- answer only the confirm prompt the guardian sees (charter-app)
- keep each approved program for the child it was granted to (charterd)
- leave persistence frozen after a failed restore if it was (charter-app)
- catch usage events stored after the read that their stamp precedes (android)
- give up on a remote signer that does not answer (charter-app)
- never let a leftover partial download strand a self-update (android)
- resend rules to one device, and keep unsent app rule removals (charter-app)
- page until nothing new, resume unfinished windows, read the inbox once (relay)
- keep a forward clock step untrusted across a reboot (charterd)
- kill only what the locked ward started outside their slice (charterd)
- send an ask without holding the warden lock (android)
- keep an app approval's hold apart from its answer (charter-app)
- charge every visible app's group, not only the latest resumed (android)
- base the pairing floor on min(paired_at, now) and report its refusals (core)
- keep a refused self-update, report it, and download updates with resume (android)
- accept gifts by id rather than behind the issuedAt floor (spine)
- record a key backup only once it really left the screen (guardian)
- drop curator blocks a guardian allow covers, and test Firefox on the shared vectors (content)
- verify and install an APK from one private copy (android)
- count shared minutes once when the guardian sends no chargeable bitmap (schedule)
- rollback only undoes this run, survives a hung-up terminal; opt-out, removal and purge handling for the cron guard; record-first moves; sudo-verified admins; end running crontab/at processes (setup)
- after re-rendering rules, check the session's programs and disarm if any are refused (applock)
- bind the usage and extension ledgers to the pairing (android)
- roll a failed restore back to the old key and family (charter-app)
- land extensions with the budget baseline, after the interval, in the ledger's tz (android)
- keep the usage-access lock's way out open (android)
- latch the charter at init and never clear the baseline on a held tick (android)
- queue rule saves per child and apply them as patches (charter-app)
- make the usage-access grace one per day and keep it across restarts (android)
- make an approved program runnable by the ward (charter-sys)
- count usage access as held when the app-op defers to a granted permission (android)
- keep the install lock when clearing the baseline on a paired phone (android)
- keep exec.allow hashing off the async workers and one per caller (charterd)
- confirm only an accepted ask, and refresh the lock's choices (lock)
- label device limits as a fallback for a child bound to a guardian (console)
- lock a metered ward whose usage ledger will not read (android)
- do not charge screen time while the ward is frozen behind the lock (charterd)
- file a request under the asking child's own binding (charterd)
- tell the device when an app rule is removed (charter-app)
- wake the worker on a click instead of waiting for the next poll (tray)
- do not trust a clock stepped forward since boot (charterd)
- sanction a learning window only on the real, untouched runtime (charterd)
- send standing rules to a newly paired device (charter-app)
- treat an unknown reset-token status as unknown, not inactive (android)
- clear restrictions against the platform's real state when uncharted (android)
- give the morning half of a midnight-crossing window to the next day (schedule)
- refuse an APK release announcement with no signing cert (core)
- lock only for an unreadable time clause, and never overwrite an unreadable ledger (android)
- stamp rendered rules with the template hash and re-render on upgrade (applock)
- skip windows the spring-forward gap swallows when finding the next opening (core)
- serialise local time adjustments under a per-uid lock with unique temp files (charter-time)
- recover from a damaged consumed-id file and purge expired ids (core)
- evaluate the unreadable-schedule stand-in as unparseable (core)
- keep a device until its release is really sent (charter-app)
- retract Kintrinsic's own Firefox and DNS policy when the package is removed (packaging)
- file a content clause machine-wide even when it names a ward (core)
- bound wrap queries with until and page back on a full result (core)
- refuse while a paired session is still loading (evaluator)
- check usage access every tick and keep metering when it is off (android)
- retire earlier init generations on init and shutdown (evaluator)
- tie the dependabot merge to the checked commit and allow-list check results (ci)
- kill a blocked app that ignores SIGTERM (charterd)
- require a signable-in second administrator, roll back on failure, guard cron and at (setup)
- take the input before the freeze and keep VT switching until it is held (lock)
- roll the usage ledger under its old timezone before re-keying (core)
- treat any enforceable clause as a charter and persist the latch (android)
- offer the emergency number by default and repaint the shade when the lifeline changes (android)
- say the emergency alert is saved, never that the guardian was told (android)
- keep every accepted gift until the warden applies it (core)
- let an open emergency unlock outrank the stand-in lock (android)
- name app asks from the guardian's own records (charter-app)
- pool the budget on chargeable minutes, not all activity (core)
- stop a frozen ward's sound card looping its last buffer (charterd)
- let a guardian's deny beat a broader allow by suffix (core)
- kill a locked ward's processes that run outside their frozen slice (charterd)
- clear every stored clause on release (core)
- never let a missing signer read as connected or sent (charter-app)
- take a time extension's end of day from the ward's own clauses (core)
- collect clauses up to 30 days old and refuse an earlier pairing's (core)
- a failed preferred-mirror probe falls back to a verified mirror (release)
- pin the anvil reusable workflows to a commit (release)
- read the version code from the verified artifact (release)
- hold an emergency unlock in memory when its window cannot be saved (android)
- limit auto-merge to npm dev dependencies, add cooldown and lockfile notes (release)
- wait for stored events, reconnect with backoff, keep newest clause (evaluator)
- drop the rust cache from the .deb build job (release)
- apply morning half of midnight-crossing windows to the following day (schedule)
- every carrier post keeps the shade under the platform cap, and an emergency waits briefly for its cancels to land (android)
- the emergency countdown is called off the moment the shade is covered, not only when the screen goes off (android)
- a salvaged audit journal is moved aside before the merge is written, so it is merged once (android)
- a 3-2-1 countdown the ward cannot see never completes, and only one counts at a time (android)
- the emergency button never calls after the ward backs out of the phone's own lock (android)
- an emergency row is never refused for a full shade (carrier)
- the audit journal binds every entry to its guardian, refuses while unpaired, and gives back a spool it set aside (android)
- review 9 guardian fixes: unpaired asks fold into one row, released phones are worded by order and aged out, the spool keeps what it holds (carrier)
- the emergency button never escalates after the ward closes a dialler, nor launches after a sleep (android)
- a lifeline button counting down survives a repaint, and cancelling it keeps the advice (android)
- an emergency press is retried past the minute in which the warden sets an unreadable journal aside (android)
- the home-network grace for a disconnected phone is a deadline the carrier enforces, not a paired entry (app)
- the shade's own focus decides when it is clear, and an untold guardian still leaves the numbers to call (android)
- a press from a disconnected phone is worded by whether it came before or after the disconnect, and every emergency audit from it lands (app)
- the emergency button judges each route by the shade's state, and shows the Emergency SOS advice from the start (android)
- the lock shade is repainted on a configuration change, never recreated (android)
- break-glass says the guardian was told only when the press was journaled, and "switched off" only when it is (android)
- a disconnected ward keeps its home-network link for ten seconds, so its release answer arrives (app)
- a persistent spool read error heals, break-glass says if it was journaled, and a release never leaves old presses for the next guardian (android)
- the spool remembers consumed presses, syncs its directory and salvages a damaged file (carrier)
- break-glass runs on its own thread, says it is working, and survives a failure (android)
- the emergency button confirms a dialler on the shade's stop, and reports its route status to the live view (android)
- show every emergency-call press and every override, and stop claiming the dialler opened (app)
- a read error never sets the audit spool aside, and a release never waits for a relay (android)
- the emergency button reports every press and tries each dialler route in turn (android)
- the warden sets aside an unreadable spool and sends held audits on a guardian release (android)
- a press that also came over the home network still lands days later (carrier)
- keep the emergency-audit spool safe from strangers, crashes and races (carrier)
- the emergency button opens the emergency dialler whether or not the keyguard is locked (android)
- the activity log's second review (android)
- the activity log's review fixes (android)
- a damaged screen-lock record never crashes the shade (android)
- never register the ringing watch after the service stops (android)
- no screen-lock reset can go untold, and the review's lows (android)
- say a lasting reset-token refusal once, not every minute (android)
- repaint the lock shade once the phone's storage unlocks (android)
- a home-network 'failed' ACK is not final, and no PIN save prompt (guardian)
- seal the reset PIN to the device, and fix the review's lows (screen-lock)
- move the reset to kind 31122 and keep its PIN out of Debug (screen-lock)
- keep the phone's own screen lock during a lockout (android)
- forget screen-lock resets in recording order (android-jni)
- watch always-available expiry, ignore a past grace end, say 15 minutes (ward)
- close gaps in the Longer battery dark alarm (ward)
- stop re-suspending the whole app list every tick (android)
- leave dialer and calling as they were (android)
- close Settings and dialer escapes from the lock (android)
- keep the baseline up when the store fails under a lock (warden)
- respawn a dead relay poller, build break-glass audits once, keep loopback test-only
- recover ward connections with authenticated multiple relays
- the ward's DNS plan reads the web clause where the broker stores it (android)
- a lock shade never reads "Unlocked" and follows the lock's reason; the DNS tunnel's end of stream counts as dead; the liveness round's DNS and restriction hooks do what they say (android)
- the rotation lineage lets the old key's installs keep the apps' own signature permissions; Kintrinsic 0.1.16 (release)
- the draft release carries the channel's published asset name (ci)
- read APK signers with the pinned build-tools apksigner, and show its output when the read fails (release)
- accepting the SDK licences no longer fails the APK jobs (ci)
- app lock — unconfined programs cannot switch into a user-namespace profile while armed, and wards cannot run aa-exec (linux)
- app lock hardening — whole filesystems watched, user namespaces restricted while armed, every ELF type held to the trees, the apt hook respects an emergency stop (linux)
- app lock review fixes — libraries, no ward content trusted, FUSE and USB closed off, a trial that survives reboot, honest STATUS (linux)
- review follow-ups — a failing app gate raises a degraded lock after 60 s, a hung relay poll is restarted like a wedged tick, the debug receiver needs DUMP, DNS drops log once per thousand, step failures are tracked per ward (android)
- ward liveness — every enforcement step fails closed on its own, the tick survives Doze, the baseline is re-asserted, the DNS filter sees public resolvers and its backlog is bounded (android)
- ward 0.6.12 and guardian 0.1.14 — JNI rebuilt against current core, fail-safe parity with Linux, no path treats an error as no restrictions (android)
- order ward STATUS by seq, show ward health and its age, and expire asks after 24 h (guardian)
- 0.7.9 — the Firefox policy, learning launchers and fapolicyd trust are writable under the unit, only a root Xorg is trusted, and unsaved usage pauses screen time (charterd)
- fail safe on shared subjects, clock excursions, torn clauses, loose keys and oversize relay frames (core)
- a flickered DPMS state is not idle, retraction only touches files that carry our fingerprint, and unresolvable apps are not listed (charterd)
- the enact path opens the bound, resolved candidate under openat2 and can never block the tick (charterd)
- review nits — on_grant respects a concurrent expiry, empty rate windows are dropped, --replace must be standalone, a two-segment dotted Exec stays visible
- a pre-marker install still retracts a deleted content clause; the watchdog budget fits a slow relay tick (charterd)
- exec.allow opens the candidate with openat2 RESOLVE_BENEATH, closing the canonicalize-then-open race (charterd)
- screen time is charged while the monitor is powered on, read from X DPMS, never from logind hints (charterd)
- an unusable machine secret is an error the daemon can carry, not a panic (transport)
- the sudoers scan actually matches sudoers syntax, the timezone is validated on both writers, and the log-out offer comes last (setup)
- a probe panic is a missed tick not a dead daemon, systemd restarts and watchdogs charterd, and an enforcement gap or admin pause is recorded (charterd)
- one guardian subject binds one child, and a malformed subject purges nothing (charterd)
- the inventory sees snap and /usr/local apps, and a dotted native command is not mistaken for a flatpak (charterd)
- removing the web-content clause retracts the Firefox/DNS policy; a store error keeps the last one (charterd)
- exec.allow containment is checked on the resolved path, so a symlink cannot leave the managed tree (charterd)
- the pasted pairing link is parsed by the one shared validator, so the https App Link form pairs (console)
- a clause whose store write fails is reported as write-failed, not accepted (broker)
- postinst warns loudly when charterd is not enabled and active after install (deb)
- charter-setup merges the env file, resolves the timezone properly, closes the other routes to root, and charter pair says where pairing lives (setup)
- the lock follows screen geometry changes and re-raises itself every tick (lock)
- a pending ask expires after 24 h, and one caller cannot flood the guardian (broker)
- re-pairing asks first, rolls back a half-done bind, and purges the old subject's clauses (pair)
- exec.allow inspects and admits a candidate by streaming, with a 512 MiB ceiling (effects)
- a clause-store subject that is not exactly 64 lowercase hex is rejected, not sanitised (store)
- a machine key with loose permissions or the wrong owner is refused, never read or replaced (signer)
- a closed socket is not a delivery, an unreachable relay set is an error, and a query is bounded in bytes (relay)
- curator ids are normalised, rejected entries are visible, and an unknown clause version fails closed (content)
- a learning app with a malformed domain or a non-https url is rejected at parse (proto)
- secret key material is zeroized on drop (crypto)
- a locked or idle session is not charged as screen time (charterd)
- paused budgets, DST days, unknown clause versions and the pooled floor all fail safe (schedule)
- a clock rollback never rolls the ledger's day back and resets the quota (usage)
- a backwards clock step forces a STATUS emit instead of silencing the feed (status)
- a directory walk skips an entry it cannot list, and the atomic writer's temp is unique per writer (persistence)
- a clause store that cannot be read is fail-safe on the single-child path too (enforcer)
- a tz change never re-dates yesterday's pools to today (extensions)
- a torn clause file holds the warden's last decision again, instead of reading as 'nothing set' (android)
- damaged family data is set aside, never overwritten with an empty household (store)
- a guardian's own site can't be swallowed by a catalogue entry that shares its name (named-times)
- a grant from earlier in the week still counts toward the weekly cap shown (progress)
- one unreadable cached list costs that curator's votes, not every curator's (curator)
- a give or take-back at the computer applies on its own day only (local-adjust)
- the ledger the guardian's given minutes live in survives a restart (extensions)
- the per-child usage ledger survives the power button (usage)
- a budget clause that is there and will not parse locks, instead of lifting the cap (budget)
- one corrupt clause file costs that dimension, not the child's whole policy (clauses)
- a clause store we cannot read refuses the event instead of accepting it with no replay floor (broker)
- a paused budget with no caps is zero for the enforcer too, not unbounded (budget)
- a parent-denied site is never also published as an allowed exception (content)
- every grant op is validated at parse — a verified grant can't carry params outside the contract (proto)
- a poll examines every wrap it fetched — junk wraps can't crowd out the guardian's (transport)
- the fapolicyd default-deny ships as a reference, not live — and its allow-anchor is the right way round (packaging)
- a wake time at or after bedtime is refused, not turned into a permanent lockout (limits)
- window→process attribution comes from the X server, not from properties the ward can edit (metering)
- actions the lock spawns get a clean environment — the unlock code never reaches a ward process (lock)
- the noexec tmpfs mounts are enabled for the next boot, not started under a live desktop (setup)
- charterd no longer waits for the network before it enforces (systemd)
- an unreadable machine key is never silently replaced with a new identity (identity)
- the weekly named-time pool resets on the same day as the weekly budget (named-times)
- every clause gets a strictly increasing issuedAt, not just stand-down (signer)
- a stranger's STATUS is dropped before it is stored (guardian)
- blocked/allowed sites are vetted as domains — a pasted URL no longer signs and enforces nothing (web)
- a counted name over 32 characters is refused at save, not dropped on the wire (named-times)
- named times warn when a ward is too old to honour them (limits)
- removing a child releases their devices first; Disconnect asks before it signs a RELEASE (family)
- a guardian can turn break-glass off — 'off' is said on the wire, not omitted (lifeline)
- the corrupt-key recovery screen restores the backup the app actually makes (guardian)
- strip every admin group the guard knows about, then verify the child really lost root (setup)
- the pairing token is 0600 from the moment it exists, not after the write (pairing)
- accept the https App Link form of a pairing link, not only bare bunker:// (pairing)
- a released phone drops the install lock instead of re-locking it every tick (ward)
- never strand a device on a dead mirror — canonical Blossom URLs + sha-derived fallback (update)



## 0.84.0 (2026-08-12)

### Features

- stage hash-verified deb updates from signed relay events (charterd)
- in-app self-update — Blossom download, sha256 pin, PackageInstaller confirm (carrier)
- publish signed kind-30063 release events + Blossom mirrors from the publish scripts (release)
- update manifests come from signed relay events, origin JSON demoted to fallback (app)
- verify + adapt kind-30063 release events into UpdateManifest shape (app)
- kind-30063 software release events verified against a pinned release key (verify)
- nostr release-key ceremony script + custody notes (release)

### Bug Fixes

- verify mirrors with a redirect-refusing full-body GET, resolving one CDN hop (release)



## 0.83.0 (2026-08-10)

### Features

- bundle the guardian console into the APK (D1, decentralized stack) (carrier)

### Bug Fixes

- alert once per emergency unlock, not once per redelivery (mycharter)



## 0.82.0 (2026-08-07)

### Features

- show whose key this phone is about to pin, before it pins it (ward)



## 0.81.1 (2026-08-07)

### Bug Fixes

- the `real`-gated test fixture missed the new caller_uid field (charterd)



## 0.81.0 (2026-08-07)

### Features

- keep the guardian key sealed, and say what you're signing (mycharter)
- close the safe-mode holiday, and count the boots we slept through (ward)
- choose the time model, and let a website carry a policy (mycharter)
- charge by the open-window set, not the focused window (charterd)
- the named-costs time model — no baseline, no waiver, count once (core)
- a website can carry a policy — the `site:` identity and a free flag (core)

### Bug Fixes

- a half-written vault must leave no trace (mycharter)
- remote unpair works on Linux, and a sibling can't read your asks (warden)
- a release build no longer signs itself with the debug key (android)
- a phone must PROVE it was paired before it can be claimed (mycharter)



## 0.80.2 (2026-08-06)

### Bug Fixes

- check for a newer page when the app returns to the foreground (mycharter)



## 0.80.1 (2026-08-06)

### Bug Fixes

- 0.1.6 — a freshly-installed app no longer calls itself out of date (mycharter)



## 0.80.0 (2026-08-04)

### Features

- dismiss a repeat ask without answering it (mycharter)
- a denial never renders "Approve"; locality from signer kind (mycharter)
- confirm gate knows which decision it is, skips for local (mycharter)
- push the child/device roster to the carrier bridge (mycharter)
- resolve a device pubkey to child+device name in notifications (carrier)

### Bug Fixes

- a ward cannot turn a dormant device on herself (mycharter)
- gender-neutral copy in Approvals dismiss + Always-available help (mycharter)



## 0.79.0 (2026-08-04)

### Features

- surface out-of-hours use to guardian and ward alike
- Always available section — name the apps open at any hour (mycharter)
- GrantAlwaysAvailable — apps open at any hour, standing or expiring (wire)
- out-of-hours counter — a fact about the day, not a pool of time (usage)
- an Open row for the apps open at any hour (shade)
- resolve alwaysavailable each tick; level-trigger the LockTask allowlist (warden)
- always_available_view — which apps may be opened through a lock (jni)
- alwaysavailable clause — apps open at any hour, by name (proto)

### Bug Fixes

- shade's Open row now consults the app gate before offering a button (I3) (mycharter)
- give the out-of-hours line its own scope word (I2) (mycharter)
- guard the guardian's out-of-hours week line against stale devices (C1) (mycharter)
- make the out-of-hours vector reader's guard check completeness (mycharter)
- out-of-hours line can no longer contradict the week card (mycharter)
- surface always-available's too-old note, document the clause in contract.md (mycharter)
- always-available parity gate, drop lint suppressions, versionCode 39 (mycharter)
- out-of-hours must not credit the unlocked→locked transition tick (usage)
- only cache the LockTask allowlist on a confirmed DPM success (warden)
- an exemption may not beat a standing block; add alwaysAvailable seam (enforce)



## 0.78.0 (2026-08-03)

### Features

- honest attribution — name the game, and say what we can't see
- unrecognised time, user-installed marks, Minecraft launch signature (mycharter)
- count the time Charter can't identify, and show what the ward installed (charterd)
- attribute and stop a game by its command line (charterd)
- cmdline: identity form — name the game, not the launcher (core)

### Bug Fixes

- match charterd's day-boundary tz, defence-in-depth strip, re-attach on re-entering Counted (mycharter)
- restrict Minecraft signature to Counted, fix parity/userInstalled copy, day-guard unrecognised time (mycharter)
- a gifted minute must move the child's clock; tolerate cmdline identities on Android (ward)
- stat the kernel's exe link for ownership, and drop the limb that kept accusing children (charterd)
- suppress only on what the kernel stat'd, and fail learning closed on an unknown inventory (charterd)
- trust only what the kernel resolves, and let an editor open a child's homework (charterd)
- let flatpaks back into the inventory, and stop the unrecognised counter accusing ordinary use (charterd)
- close the FIFO/symlink DoS in app inventory scanning, redefine unrecognised time (charterd)
- gate site-app sanction on runtime ownership (C2), share exe-link reads (C3) (charterd)
- close the ungated flatpak/bare-name learning bypass (C1) (charterd)



## 0.77.0 (2026-08-03)

### Features

- segment the listening picker by device too (mycharter)
- segment app pickers by device (mycharter)



## 0.76.2 (2026-08-03)

### Bug Fixes

- a refresh must not steal the reader's scroll place; release 0.7.4 (console)



## 0.76.1 (2026-08-03)

### Bug Fixes

- clamp time.extend exp to the device's real validity cap (mycharter)
- close three guardian-side bugs from named-times hardware round (mycharter)



## 0.76.0 (2026-08-03)

### Features

- named times — one family time model (free/counted/on-request groups)
- group-aware asks, holds-from-asks, give-to-group, group progress (mycharter)
- Named times — one editor for free/counted/on-request groups (mycharter)
- weekly buckets v-rule, group gifts/asks, app.open, askFirst, group progress (mycharter-wire)
- ward mirror group rows + group/on-request asks (android)
- buckets enforced — meter, weekly walls, suspend-on-spend, group gifts (android)
- group rows, group asks, ask-to-open (linux-ward)
- weekly group walls, group gifts/extends, STATUS group progress (charterd)
- route per-group time.extend grants through the enactor (spine)
- bucket asks, app.open op, askFirst hint, STATUS group progress (proto)
- per-group additive pools; gift learns groupId (extension)
- week-keyed bucket meters beside the day meters (usage)
- weekly allowances — daily and/or weekly caps per group (buckets)

### Bug Fixes

- collapsed Apps row must count what the wire actually signs (named-times)
- move F1 allowlist strip from applyAppsFragment to appsToGrant (N1 regression) (named-times)
- close allowlist askFirst fail-open, paused progress wall, weekly bucket bar (final review F1-F3) (named-times)
- the "you can open it" copy must not outlive the hold (minor a) (android)
- app.open minutesGranted + clause-before-grant ordering (N1, N2) (mycharter)
- app.open GRANT shape, device-override composition (C1d, C2) (mycharter)
- a grant is not forever — re-offer "ask again" after Enacted (android)
- register AppOpenEnactor; fix Android's dead submit path (linux,android)
- app.open gets a real GRANT — {pkg, minutesGranted} (C1) (core)
- Named times review round 2 — 2 critical fixes + 1 identity fix (mycharter)
- Named times review round 1 — 2 critical + 4 important fixes (mycharter)
- a denied group/app-open ask is re-askable, not permanent (android)
- buckets-only wards meter/enforce; bucket week rolls on its own tz (android)
- binding bucket remainder, validated gift group routing (charterd)
- honour the buckets clause's own week-roll policy; fail-soft dead branch (spine)



## 0.75.0 (2026-08-02)

### Features

- say so when a control does nothing on one of the ward's devices (parity)

### Bug Fixes

- close five silent-failure bugs found in the full-codebase audit (audit)



## 0.74.0 (2026-08-02)

### Features

- enforce the apps clause — standing lists AND holds bind a laptop (linux)



## 0.73.0 (2026-08-02)

### Features

- hold an app open or shut for a while, and let it end itself (apps)



## 0.72.0 (2026-08-02)

### Features

- say when a device has no browser to open its learning sites in
- three measured sites, and a way to add your own (mycharter)
- Chromium becomes a site-app runtime, not a browser (charterd)
- site-app launch identity, rendered and checked in one place (charterd)

### Bug Fixes

- blocking Google Chrome was silently inert (charterd)



## 0.71.0 (2026-08-02)

### Features

- a tray menu Mint draws itself (linux)



## 0.70.3 (2026-08-01)

### Bug Fixes

- stop running a second relay client in the background (mycharter)
- the phone rests when the screen is off (ward)



## 0.70.2 (2026-08-01)

### Bug Fixes

- a split rule now offers each device only its own apps (mycharter)



## 0.70.1 (2026-08-01)

### Bug Fixes

- the per-device switch said the opposite of what was true (mycharter)



## 0.70.0 (2026-08-01)

### Features

- each section is now somewhere you can tell you are (mycharter)



## 0.69.1 (2026-08-01)

### Bug Fixes

- the tray no longer dies when the desktop isn't ready yet (linux)



## 0.69.0 (2026-08-01)

### Features

- a tray clock that says how much is left, and opens the whole picture



## 0.68.0 (2026-07-31)

### Features

- the ward's computer says what it's doing, and a parent can change it there



## 0.67.1 (2026-07-31)

### Bug Fixes

- a grant to an overdrawn ward buys the minutes it says (enforcer)



## 0.67.0 (2026-07-31)

### Features

- a device says what limits it is enforcing, so the phone stops lying by omission



## 0.66.0 (2026-07-31)

### Features

- say what's true about a ward before giving them time (mycharter)

### Bug Fixes

- granted time is spent, so the lock actually comes back (enforcer)



## 0.65.0 (2026-07-31)

### Features

- the pairing code counts down and vanishes when it expires (console)

### Bug Fixes

- let the daemon write /etc/charter so a scanned pairing can land (charterd)



## 0.64.3 (2026-07-31)

### Bug Fixes

- send the pair offer on a deliberate press, and never hide a refused approval (mycharter)



## 0.64.2 (2026-07-31)

### Bug Fixes

- never show a pairing QR that has no token in it (console)



## 0.64.1 (2026-07-31)

### Bug Fixes

- drop the unused url parameter from the mock signer (lint)



## 0.64.0 (2026-07-31)

### Features

- send a pair offer after scanning a computer's QR (mycharter)
- scan-to-pair QR, wait-for-phone Connect page, optional child ID (console)
- unpaired wards listen for a pair offer and pin it (charterd)
- one-time pairing token + pair-offer acceptance rules (charterd)
- publish + poll PAIR_OFFER, surfacing the authenticated seal author (wire)
- PAIR_OFFER kind 31117 + payload with constant-time token compare (wire)



## 0.63.1 (2026-07-31)

### Bug Fixes

- tell the ward how long they actually have



## 0.63.0 (2026-07-30)

### Features

- a window a ward can see, and an account of what came through it



## 0.62.1 (2026-07-30)

### Bug Fixes

- a reload no longer forgets that installs are open



## 0.62.0 (2026-07-30)

### Features

- a guardian can close an install window early



## 0.61.0 (2026-07-30)

### Features

- a ward can update their apps, when their guardian says so



## 0.60.0 (2026-07-29)

### Features

- a story may finish — listening through the lock



## 0.59.0 (2026-07-29)

### Features

- a ward's colour is editable, not a one-time choice (mycharter)



## 0.58.1 (2026-07-29)

### Bug Fixes

- say which ward, and mean it when you say "Connected" (mycharter)



## 0.58.0 (2026-07-29)

### Features

- every device keeps a way out, unless a guardian removes it



## 0.57.2 (2026-07-29)

### Bug Fixes

- the shape claim was really a timezone claim (test)



## 0.57.1 (2026-07-29)

### Bug Fixes

- three ways the dormant posture lied about itself



## 0.57.0 (2026-07-28)

### Features

- a device that is off until its guardian opens it



## 0.56.3 (2026-07-28)

### Bug Fixes

- never offer a call a device cannot place (android)



## 0.56.2 (2026-07-28)

### Bug Fixes

- don't send a parent to the phone they're holding (charter-app)



## 0.56.1 (2026-07-28)

### Bug Fixes

- never ship a library the release build did not produce (build)



## 0.56.0 (2026-07-28)

### Features

- one visual language for the family's screens (android)



## 0.55.2 (2026-07-28)

### Bug Fixes

- a switched-off device must not veto the guardian (charter-app)



## 0.55.1 (2026-07-28)

### Bug Fixes

- say the time left the way the ward's own app says it (charter-app)



## 0.55.0 (2026-07-28)

### Features

- a claimed phone gets the standing charter by itself (charter-app)



## 0.54.1 (2026-07-28)

### Bug Fixes

- hold the D-Bus connection open — device-only boxes served for one line (linux)



## 0.54.0 (2026-07-28)

### Features

- a tray for the ward — time left at a glance, and a way to ask (linux)



## 0.53.2 (2026-07-28)

### Bug Fixes

- the parent-facing cable setup switches on the time meter too (provision)



## 0.53.1 (2026-07-28)

### Bug Fixes

- the stand-down's lever must reach every ward, honestly (charter-app)
- a failed display-manager restart must not go quiet forever (linux)
- a ward with no rules is still stoppable, and the shade says why (android)
- a lift must free the ward, even on a slow clock (core)



## 0.53.0 (2026-07-27)

### Features

- set allowed hours for the whole week at once (charter-app)



## 0.52.1 (2026-07-27)

### Bug Fixes

- a lock that ends its own session must not take the display (linux)



## 0.52.0 (2026-07-27)

### Features

- charterd enforces the stand-down too (linux)



## 0.51.1 (2026-07-27)

### Bug Fixes

- a locked device speaks for the ward, not the chattiest one (charter-app)



## 0.51.0 (2026-07-27)

### Features

- Finish now — the inverse of Give time (charter-app)



## 0.50.0 (2026-07-27)

### Features

- enforce the stand-down, and make the ward's minute real (android)



## 0.49.0 (2026-07-27)

### Features

- guardian stand-down — "finish up now", then done for today (core)



## 0.48.0 (2026-07-27)

### Features

- keep the ward switcher on screen while setting limits (charter-app)



## 0.47.2 (2026-07-27)

### Bug Fixes

- don't lose a ward's ask because her phone isn't set up yet (charter-app)



## 0.47.1 (2026-07-27)

### Bug Fixes

- offer an unclaimed phone once, not under every ward (charter-app)



## 0.47.0 (2026-07-27)

### Features

- offer a phone that paired with you but isn't set up here (charter-app)



## 0.46.4 (2026-07-27)

### Bug Fixes

- a rule that never travelled must not read as done (charter-app)



## 0.46.3 (2026-07-27)

### Bug Fixes

- don't say the minutes were sent when nothing was sent (charter-app)



## 0.46.2 (2026-07-27)

### Bug Fixes

- grant usage access at the cable, and verify it took (provision)



## 0.46.1 (2026-07-26)

### Bug Fixes

- don't offer Give time to a phone that can't accept it (charter-app)



## 0.46.0 (2026-07-26)

### Features

- tell the ward the answer, wherever they are (android)



## 0.45.0 (2026-07-26)

### Features

- give a child time without them having to ask



## 0.44.2 (2026-07-26)

### Bug Fixes

- a denied ask still read "Asked! Your guardian will see it shortly" (android)



## 0.44.1 (2026-07-26)

### Bug Fixes

- a release published while the app was open was invisible (charter-app)



## 0.44.0 (2026-07-26)

### Features

- the ward holds the switch for their own guest hotspot (android)



## 0.43.1 (2026-07-26)

### Bug Fixes

- the filtered guest hotspot could never start on a real phone (android)



## 0.43.0 (2026-07-26)

### Features

- a stuck update is visible, and a stuck phone is rescuable



## 0.42.1 (2026-07-26)

### Bug Fixes

- self-update died at boot — staging path captured before unlock (android)



## 0.42.0 (2026-07-26)

### Features

- the guardian can see what a paired laptop is running



## 0.41.1 (2026-07-26)

### Bug Fixes

- stop deleting APKs a phone may still be fetching (release)



## 0.41.0 (2026-07-25)

### Features

- a torch on the shade, switchable by the guardian (android)



## 0.40.0 (2026-07-25)

### Features

- time buckets — "Play is an hour a day", end to end

### Bug Fixes

- a bucket follows the game a launcher started (linux)



## 0.39.0 (2026-07-25)

### Features

- the per-device rules UI — split any control, per device (app)
- per-device rules engine + say what a child's devices actually are (app)



## 0.38.0 (2026-07-25)

### Features

- the shade carries the phone's vital signs — clock, charge, reach (android)



## 0.37.0 (2026-07-24)

### Features

- MyCharter lifeline v2 knobs behind a self-lifting ship-order guard (app)
- alert the guardian the moment a break-glass override lands (carrier)
- break-glass override — instant, offline-capable, loudly transparent (android)
- lifeline v2 shade — 5 numbers, regional emergency entry, hold-to-call friction (android)
- JNI surfaces lifeline v2 (numbers + emergencyServices + breakGlass) (android)
- lifeline v2 wire — 5 numbers, emergencyServices flag, breakGlass config (acceptance first) (core)



## 0.36.2 (2026-07-24)

### Bug Fixes

- in-call passthrough + End-call bar — the trapped-call P0 (0.3.1) (android)



## 0.36.1 (2026-07-24)

### Bug Fixes

- out-of-window schedule extensions burn wall-clock and re-lock (on-device fail-open) (core)



## 0.36.0 (2026-07-24)

### Features

- every notification taps through to its app (decented's request) (android)



## 0.35.0 (2026-07-24)

### Features

- union weekly picture — 'both at once' segment + softened overdraft wash; B3b docs (app)
- USAGE_SYNC 31115 publisher — per-device elsewhere views, change-gated (app)
- STATUS activeMinutesToday intake + minute-journal history + union weekly totals (app)
- TS MinuteSet — byte-identical to Rust (frozen vectors) (app)



## 0.34.0 (2026-07-24)

### Features

- ingest USAGE_SYNC → pooled budget enforcement + STATUS activeMinutesToday (warden)
- pooled quota — cap − |own ∪ elsewhere|, scalar fallback, period-roll safe (core)
- USAGE_SYNC transport poll + broker ingest via reserved store key (core)
- verify_usage_sync — guardian-pinned, ts-monotonic, fail-closed bitmap (core)
- USAGE_SYNC 31115 wire payload + STATUS activeMinutesToday (frozen vectors) (core)
- UsageLedger journals per-minute activity (survives snapshot, clears on day roll) (core)
- MinuteSet 1440-bit day bitmap with frozen b64url vectors (core)



## 0.33.1 (2026-07-24)

### Bug Fixes

- SHA-pin Swatinem/rust-cache — unblocks the release strict-action-pins gate (ci)



## 0.33.0 (2026-07-24)

### Features

- the weekly picture (B1) — a child's screen-time week on Activity (app)



## 0.32.0 (2026-07-24)

### Features

- single canonical download place — in-app card points to charter.signet.you/download; add front-door sync script



## 0.31.2 (2026-07-24)

### Bug Fixes

- in-app camera works — CAMERA perm + WebChromeClient grants the WebView's getUserMedia (0.1.1) (carrier)



## 0.31.1 (2026-07-24)

### Bug Fixes

- status push now reaches the UI — accept the host object, not just a JSON string (0.3.3) (console)



## 0.31.0 (2026-07-23)

### Features

- CHARTER_CONSOLE_DEBUG status line — limits-dir readability + child count for field diagnosis (console)



## 0.30.5 (2026-07-23)

### Bug Fixes

- service worker no longer hijacks artifact downloads as SPA navigations (charter-app)



## 0.30.4 (2026-07-23)

### Bug Fixes

- the app finally PAINTS — attach the webview via build_gtk, not the raw X11 handle (0.3.2) (console)



## 0.30.3 (2026-07-23)

### Bug Fixes

- auto-reload once when a new version takes control — kills the close-reopen-twice update dance (charter-app)



## 0.30.2 (2026-07-23)

### Bug Fixes

- device row wraps on phone width; lifeline editor uses the app Button (charter-app)



## 0.30.1 (2026-07-23)

### Bug Fixes

- restored household no longer clobbered by the persist-on-change effect (charter-app)



## 0.30.0 (2026-07-23)

### Features

- v2 household backup — one blob restores key + children + devices + rules (charter-app)



## 0.29.0 (2026-07-23)

### Features

- ward 0.2.9 — tapping the time-left widget opens the Charter app (android)



## 0.28.0 (2026-07-23)

### Features

- ward 0.2.8 — hotspot credentials visible (notification + mirror), h/m/s time-left format (android)



## 0.27.1 (2026-07-23)

### Bug Fixes

- 'Rest of today' hotspot window is now selectable (charter-app)



## 0.27.0 (2026-07-23)

### Features

- 'Get the MyCharter app' download card on Home — manifest-driven, hidden inside the carrier (charter-app)



## 0.26.0 (2026-07-23)

### Features

- publish MyCharter carrier APK 0.1.0 — the guardian-side app goes live (release)



## 0.25.1 (2026-07-23)

### Bug Fixes

- tint the ward main window fully dark; document the deliberate non-directBoot carrier decision (D2 custody trade) (android)



## 0.25.0 (2026-07-22)

### Features

- live_guardian send-lifeline + fix JSON-null 'detail' rendering; Pixel 8 on-metal evidence (android)



## 0.24.0 (2026-07-22)

### Features

- ward mirror (D8) + communication lifeline (D9)
- lifeline authoring — guardian numbers clause (D9), Limits editor + wire (charter-app)
- lock-screen 'Call your guardian' (D9) + ward mirror screen + time-left widget (D8) (android)
- schedule_view (D8 mirror) via the shared spine composer + JNI (android)
- warden lifeline read-surface + charterLifeline JNI (fail-closed) (android)
- lifeline clause kind (store_key 9) + fail-closed LifelineBody (D9) (proto)



## 0.23.0 (2026-07-22)

### Features

- MyCharter carrier APK — always-on guardian notifications, no FCM (D5) (android)
- fire_ask example — one-shot test REQUEST for carrier e2e rounds (carrier)
- always-on foreground listener — websocket sub, classify, urgent ward-request notifications (carrier)
- NIP-01 relay framing with 48h jitter-safe since window (carrier)
- hand the guardian key to the MyCharter carrier shell when present (charter-app)
- provision store + CharterCarrier JS bridge (strict payload parse) (carrier)
- :carrier module — MyCharter WebView shell with origin-locked navigation (carrier)
- guardian JNI surface + .so build script (16 KB gate) (carrier)
- charter-guardian-jni crate — pure gift-wrap classify core (carrier)



## 0.22.4 (2026-07-22)

### Bug Fixes

- ship the self-update artifact as a non-testOnly release build (#44) (android)



## 0.22.3 (2026-07-22)

### Bug Fixes

- a stale RELEASE from before a re-pair no longer re-unpairs the device (#49 sibling) (android)
- DISALLOW_INSTALL_APPS blocks the Device Owner's own installer too (#44) (android)



## 0.22.2 (2026-07-22)

### Bug Fixes

- refuse an unpinnable Charter self-approval instead of silently skipping (#44) (mycharter)



## 0.22.1 (2026-07-22)

### Bug Fixes

- pin versionCode when approving Charter's own install ask (#44) (mycharter)



## 0.22.0 (2026-07-22)

### Features

- catalog Charter itself — the self-update bootstrap approval (#44) (mycharter)



## 0.21.1 (2026-07-22)

### Bug Fixes

- versioned .apk.txt artifact path — vhost + cache-skew workaround (#44, #46) (release)



## 0.21.0 (2026-07-22)

### Features

- publish-apk script — the self-update artifact pipeline (#44) (release)
- see device versions + one-tap Update Charter (#44) (mycharter)
- url-sourced installs — download, pin sha256, hand to the DO installer (#44) (android)
- update clause parks a url self-install when the device is behind (#44) (jni)
- devices report their app versionCode (#44) (status)
- update clause — guardian-directed self-update wire (#44) (proto)



## 0.20.2 (2026-07-21)

### Bug Fixes

- omit sub-minute usage from the ward lock screen (android)
- verify the usage-access self-grant instead of trusting it (android)



## 0.20.1 (2026-07-21)

### Bug Fixes

- harden the Charter Hotspot — egress guard + lifecycle races (tethering)



## 0.20.0 (2026-07-21)

### Features

- guardian UI + wire contract + cross-stack vectors (tethering)
- CharterHotspotService + controller wiring (tethering)
- default-off clause + Charter Hotspot filtering doorman (tethering)

### Bug Fixes

- close trailing-dot filter bypass + proxy socket-set leak (tethering)
- close review findings — IP-literal fail-open + robustness (tethering)
- tear down filtered hotspot on un-charter; avoid VPN tun iface (tethering)



## 0.19.0 (2026-07-20)

### Features

- Linux terminates blocked/out-of-window apps (per-app enforcement) (per-app)
- Android suspends blocked/out-of-window apps (per-app enforcement) (per-app)
- MyCharter emits the appRules clause + real allowed-hours editor (per-app)
- contract foundation for per-app control (block + allowed-hours) (per-app)



## 0.18.1 (2026-07-20)

### Bug Fixes

- make exec.allow actually bind the source path (was dead on real hw) (charterd)



## 0.18.0 (2026-07-20)

### Features

- offline guardian unlock — challenge/response, no PIN, no network (unlock)



## 0.17.1 (2026-07-20)

### Bug Fixes

- harden auth, pairing, lock, and CI across the stack (review)



## 0.17.0 (2026-07-19)

### Features

- device-only learning — the no-phone path (0.3.1) (linux/console)
- device-only learning fallback in child config + resolution (spine)
- Learning section — time-free apps with verified Khan pin (app)
- learning bucket in the loop + status + app inventory (charterd)
- pinned learning-app launchers (learning_apps enactor) (charterd)
- foreground bucket attribution (focus.rs) (charterd)
- bucketed tick + learning cap fallback (spine)
- learning clause v1 + golden vectors (proto)
- learning bucket in the usage ledger (schedule)
- one professional app — charter-console replaces five dialogs (linux)
- real download button in the setup guide (charter-app)
- normie-ready computer onboarding (app,linux)
- host the Linux installer for download (charter-app)
- wire release signing to pipeline secrets, not a local key (android)
- charter-provision.sh scripted fallback (DO + cable pair) (android/provision)
- "set up with a cable" UI — WebUSB provisioning end-to-end (pwa/provision)
- same-origin release APK fetch + sha256 for transparency (pwa/provision)
- preflight -> install -> set-device-owner -> cable-pair sequence (pwa/provision)
- typed WebUSB adb session wrapper (connect/shell/push) (pwa/provision)
- pin + apply the DNS filter from WardenController (fail-closed) (android/web)
- CharterVpnService — split-tunnel DNS filter (block/rewrite/relay) (android/web)
- DnsResolver — plan -> block/rewrite/passthrough (suffix-aware) (android/web)
- minimal DNS wire codec (parse question, NXDOMAIN, A/AAAA answer) (android/web)
- CharterCore.dnsPlan() — typed DNS plan across the JNI boundary (android/web)
- charterDnsPlan() export — surface the DNS plan to Kotlin (jni/web)
- Warden::web_dns_plan() — evaluate content clause -> DnsFilterPlan (jni/web)
- phone-reported app inventory — pick apps by name (D3 UX) (apps)
- author standing per-app policy (D3 v1) (mycharter/apps)
- standing per-app control (D3 v1) — wire + phone enforcement (android/apps)
- parent-authoritative web-content authoring (v1) (mycharter/web)
- ward-facing "Ask for an app" screen (android/ui)
- a "Not now" on an install ask reaches the phone (mycharter/install)
- publish real install.apk grants — catalog-pinned cert (mycharter/install)
- guardian-approved install.apk — DO silent install, cert-pinned (android/install)
- parent-gated unpair/re-pair via a guardian-signed device RELEASE
- encrypted guardian-key backup + restore — kill the key-loss cliff (charter-app)
- grant-arrival notification; fix sign-crash on non-hex device keys (app+android)
- the offline outbound spool — asks made offline reach the guardian (port-spec §2.2) (android)
- install.apk — the additive op for guardian-approved Android installs (port-spec §5.4) (contract)
- time warnings, ask outcomes, live child status — the humane layer (android+app)
- the ask-for-more-time loop — locked phones are no longer dead ends (android)
- one-scan QR onboarding — no typing, no camera permission, either direction (pairing)

### Bug Fixes

- pause the screen-time meter during suspend/hibernate (linux/time)
- let a ward shut down, sleep and hibernate (linux/polkit)
- a scannable laptop QR + a real camera scanner in MyCharter (pairing)
- serve the installer under its real name (charter-app)
- serve the installer under a whitelisted extension (charter-app)
- always-on VPN without lockdown (fail-soft) — lockdown breaks all internet (android/web)
- gate the DNS-filter pin on a paired ward (I17 inert-until-charter) (android/web)
- address final-review findings (stderr, signer gate, one-tap copy) (provision)
- fail closed on a content-clause envelope read error (jni/web)
- empty the app catalog — drop a fabricated entry (mycharter/install)



## charter (Linux warden) 0.3.1 (2026-07-18)

### Features

- **device-only learning** — the no-phone path: "Learning time" section in the
  on-computer Charter app (Khan Academy toggle, verified pin) via new
  `charter-settings --set-learning/--clear-learning` (GrantLearning JSON on
  stdin, fail-closed); ChildConfig carries a fail-soft learning field
- precedence per whole-child doctrine: a guardian learning clause always wins;
  a time-governing guardian suppresses device-only learning; an un-governed
  child uses the device list
- setup guide + setup.txt now explain Learning time


## charter (Linux warden) 0.3.0 (2026-07-17)

### Features

- **learning buckets** — guardian-designated learning apps are time-free:
  focused time credits a separate learning meter instead of draining the
  screen budget (learning clause v1, per-child; optional daily cap — past it,
  learning charges screen, never locks)
- site learning apps materialise as resolver-pinned Chromium app windows
  (Khan Academy seed with a MEASURED domain closure; the embed's
  "Watch on YouTube" walk-out dies at the resolver)
- native learning apps by root-owned exec identity or flatpak id; guardian-
  vouched own-project paths (advisory, labelled)
- foreground attribution via xprop → /proc identity (fail-closed to screen);
  STATUS + TimeLeft + `charter status` + MyCharter child card show
  learning-today; root-owned installed-app inventory published on STATUS
- MyCharter: Learning section in the child's rules (catalogue, program
  picker, own-project vouch, cap)

### Notes

- charter-console (device-only) learning editor is a fast-follow; the
  guardian-phone path is complete end-to-end
- new deb deps: x11-utils (Depends), chromium (Suggests)


## 0.16.0 (2026-07-07)

### Features

- pairing UI + relay slow tick (android/app)
- real bunker:// pairing + relay clause-poll + STATUS heartbeat (android/jni)
- Android device kind, hardened pairing, live last-seen (port-spec §5.2, §5.3) (charter-app)

### Bug Fixes

- first live relay round — rustls provider, INTERNET permission, poll diagnostics (android)
- percent-decode bunker-URI relay values on device+CLI; PWA emits literal wss:// (port-spec §5.1) (pairing)



## 0.15.0 (2026-07-06)

### Features

- Device Owner enforcer — real suspension + lock + install-lockdown (android/app)
- real warden core over shared crates (android/jni)
- Device Owner app skeleton + Rust JNI bridge, emulator-proven (android)

### Bug Fixes

- close review fail-opens — install-lockdown, staged modes, lock safety (android)



## 0.14.2 (2026-07-06)

### Bug Fixes

- never fake-approve a device ask offline; bound wrap freshness (charter-app)



## 0.14.1 (2026-07-05)

### Bug Fixes

- compute grant exp in the locked dimension's tz, never the phone's (charter-app)



## 0.14.0 (2026-07-05)

### Features

- ingest device asks; approve/deny publishes a signed GRANT (charter-app)
- 'Ask for more time' primary on the lock panel (charter-lock,charterd)



## 0.13.0 (2026-07-05)

### Features

- the child's schedule on the lock panel; fix next-open overcount (charterd,charter-lock)
- dialog-card UI over the dimmed desktop (charter-lock)
- alpha admin escape chord (Ctrl+Alt+Shift+Q) (charter-lock)
- real text rendering — software canvas + vendored TTF (charter-lock)
- deliver 10-/1-minute warnings to the child via notify-send (charterd)
- pass the locked child's uid to the lock (Log out target) (charterd)
- interactive lock — Log out / Shut down / Suspend buttons (charter-lock)
- pure UI model — action buttons + click hit-testing (charter-lock)

### Bug Fixes

- capture the desktop before mapping the lock window (charter-lock)
- correct lock copy off-edge; ~2s enforcement tick (charterd)
- survive a wedged logind; thaw before terminate (charterd,charter-lock)
- resolve the active display via VTNr / the kernel's active VT (charterd)
- resolve the active session's display via its TTY -> the Xorg serving that VT (charterd)
- IncludeInferiors overlay draws + journal forensics (charter-lock)
- draw via the composite overlay so the panel survives a frozen compositor (charter-lock)
- resolve the lock's XAUTHORITY from the display's Xorg -auth cookie (charterd)
- non-blocking action exec (panel stays live vs a frozen session) (charter-lock)
- reap the spawned notify-send (no zombie leak in the daemon) (charterd)



## 0.12.3 (2026-07-03)

### Bug Fixes

- scope root SDK vitest to its own tests (exclude apps/**) (ci)



## 0.12.2 (2026-07-03)

### Bug Fixes

- pin @vitest/coverage-v8 to match vitest 2.1.x (coverage provider crashed on 4.x mismatch) (ci)



## 0.12.1 (2026-07-03)

### Bug Fixes

- reconcile child freeze level-triggered (edge-freeze lost if child logs in after lock) (charterd)



## 0.12.0 (2026-07-03)

### Features

- set up the guardian on this phone + pair-this-laptop screen (mycharter)
- wire the local signer into the store (select + enable + reconnect) (mycharter)
- createLocalSigner — local-key guardian signer (self-sign) (mycharter)
- guardian bunker:// pairing-URI + npub builders (mycharter)
- persisted local guardian key store (get-or-create/clear) (mycharter)

### Bug Fixes

- local signer honors the in-app confirm gate + persists autoSign (mycharter)
- harden pairing-copy fallback + disable copy button while busy (mycharter)
- enableLocalSigner failure-rollback + mount-reconnect state correction (mycharter)



## 0.11.0 (2026-07-02)

### Features

- STATUS relay subscription (unwrap -> onStatus) (mycharter)
- consume the device STATUS feed (parse + unwrap + merge) (mycharter)
- emit the per-child STATUS feed to the guardian (kind 31114) (charterd)
- STATUS build glue + gift-wrapped emit_status (charterd)
- CHARTER_DEVICE_STATUS=31114 + StatusPayload wire type (proto)
- CHARTER_ENFORCE observe/freeze-only/enforce mode (charterd)

### Bug Fixes

- blank field keeps the current limit (no retype) (charter-settings)
- don't fail-closed the browser on an unconfigured host (charterd)
- resolve the locked child's real display + Xauthority (charterd)
- freeze the child's whole user slice (Cinnamon/Mint fix) (charterd)
- freeze the full systemd cgroup-v2 app-slice path (charterd)



## 0.10.0 (2026-07-01)

### Features

- IA pass — Home onboards then glances, Family manages, in-app guide (charter-app)



## 0.9.0 (2026-07-01)

### Features

- honest early-companion reframe (computer-first) (charter-app)



## 0.8.0 (2026-07-01)

### Features

- serve the setup guide as /setup.txt (nginx-static-friendly) (charter-app)



## 0.7.0 (2026-07-01)

### Features

- add /setup guide (human + AI-readable) (charter-app)

### Bug Fixes

- onboarding buttons scroll to their setup section (charter-app)



## 0.6.0 (2026-07-01)

### Features

- production starts clean — no demo family (charter-app)



## 0.5.0 (2026-07-01)

### Features

- graphical guardian pairing (bunker:// paste -> pin + bind) (charterd)
- lock-out recovery — never-lock-parent guard + admin recovery + thaw fail-safe (charterd)
- on-screen device pairing code (GUI + QR) (charterd)
- emit the device pairing code at boot (charterd)
- real device pairing — parse + store the device pubkey (mycharter)
- wire the real Signet signer + bunker:// pairing UI (mycharter)
- child resolver (store Child -> signer ChildTarget) (mycharter)
- RealSigner + Signet (NIP-46) transport — the signing core (mycharter)
- signed-inner NIP-59 gift-wrap of a CLAUSE (real crypto) (mycharter)
- Policy->CLAUSE wire mapping (remote-signing foundation) (mycharter)
- runtime precedence flip — Signet-first enforcement (charterd)
- ChildConfig — optional guardian subject binding + setup write (charterd)
- MultiChildEnforcer consumes EffectivePolicy (Signet-first) (charterd)
- child_policy::resolve_effective — Signet-first precedence (charterd)
- broker routes per-child clauses by subject (charterd)
- ClausePayload.subject — per-child clause targeting (charter-proto)
- ChildClauseStore — per-(subject,kind) authenticated clause store (charter-sys)
- multi-child wiring — per-child loop, settings picker, setup seeding
- multi-child enforcer — independent per-child times (charterd)
- graphical "Charter Setup" wizard — no terminal needed (setup)
- normie GUI to set device-only screen-time limits (charter-settings)
- device-only limits — standalone parental controls, no guardian (charterd)
- the lock screen shows why (schedule vs daily limit) (enforce)
- lock-display host config + parent install runbook (packaging)
- on-display lock screen + real Vt/Session control (charter-lock)
- wire the live CLI — real exec probe + pairing view + dispatch (charter-cli)
- live org.forgesworn.Charter1 zbus server + signal bridge (charterd)
- wire the real subscribe->verify->enact->enforce loop (charterd)
- real zbus client proxy for org.forgesworn.Charter1 (charter-ipc)
- real nostr relay transport (rustls-backed wss) (charter-sys)
- real shell-out/sysfs enactor ports (cgroup/flatpak/fapolicyd) (charter-sys)
- real OS-query ports (mount/account/polkit/systemctl) (charter-sys)
- real machine signer — load/generate key + schnorr sign (charter-sys)
- file-backed WebPolicy/Dns/ApprovedExec enactors (Step 2, verified) (charter-sys)
- real on-disk persistence (Step 1, verified) (charter-sys)
- Phase 9 packaging — installable .deb + lockdown assets (charter-linux)
- web enforcer feeds cached curator lists into the evaluator (charterd)
- refresh_curator_lists ingest driver, wired into poll_once (charterd)
- TransportFacade::poll_curator_lists + MockTransport scripting (charterd)
- CuratorListStore port (rollback-protected cache) wired into SystemLayer (sys)
- poll_curator_lists — fetch, verify (author+sig), dedup replaceable (transport)
- curator web-list wire parser (kind 30100 -> CuratorList) (transport)
- serde on CuratorList/CuratorEntry/Rating for cache round-trip (content)
- curator web-list tag vocabulary (namespace + rating tokens) (primitives)
- web content enforcer — load clause, evaluate, render, materialize via ports (change-detected, fail-closed, audit tags) (charterd)
- WebPolicyOps + DnsFilterOps ports (mock recorders + compile-only real) (sys)
- DNS-filter renderer — modes, forced SafeSearch + YouTube-restrict CNAMEs (webpolicy)
- charter-webpolicy crate — Firefox policies.json renderer (allowlist/blocklist/locked + hardening) (webpolicy)
- surface parentAllow as allow_exceptions for the DNS layer (content)
- add CHARTER_CURATOR_WEB_LIST kind (30100, provisional) (primitives)
- add ClauseKind::Content variant (store_key 3) (proto)
- blocklist posture — curator blocks + categories + parent override (content)
- allowlist posture — curator quorum + parent override (content)
- EffectiveWebPolicy + evaluator core with fail-closed paths (content)
- domain normalization helper (content)
- charter-content crate scaffold + GrantContent clause type (content)
- Stage 0/1 — device pairing, ask-to-install, onboarding (charter-app)
- Charter family-management PWA (parent app) (charter-app)
- Phase 8 gui-cli (autonomous core) — CLI + web UI (linux)
- Phase 7 time-extend-enactor — today-only additive extension (linux)
- Phase 6 schedule-budget-enforcer — time engine + min(window,quota) (linux)
- Phase 5 exec-gate-approved-store — hash-not-path exec broker (linux)
- Phase 4 install-flatpak-enactor — first brokered op end-to-end (linux)
- Phase 3 charterd-skeleton — fail-closed broker spine (mock transport) (linux)
- Phase 2 transport-pairing-audit — NIP-44/59 + bunker:// + relay (linux)
- Phase 1 grant-verify-core — proto + verify on real nostr vectors (linux)
- Phase 0 workspace-foundation — shared crates, sys layer, DOB guard (linux)

### Bug Fixes

- remediate pre-test review findings (device + PWA) (charter)
- remediate adversarial-review findings on the 3 normie features (charterd)
- remediate adversarial-review findings (2 fail-opens + test gaps) (charterd)
- polish — lead Home with child status, compact onboarding, PWA cleanups (charter-app)
- paused beats revoked — fail-closed precedence per spec §4.3 (content)
- address review findings — strip DNS root dot so parentDeny can't be bypassed (content)
- remediate review findings across the warden core (linux)



## 0.4.0 (2026-06-28)

### Features

- ship MyCharter + guide to main for charter.mysignet.app (charter-app)



## 0.3.0 (2026-05-25)

### Features

- initial consumer SDK implementation (Charter Phase 1α)



## 0.2.0 (2026-05-25)

### Features

- initial consumer SDK implementation (Charter Phase 1α)


