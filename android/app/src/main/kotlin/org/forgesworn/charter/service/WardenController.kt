package org.forgesworn.charter.service

import android.app.admin.DevicePolicyManager
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.util.Log
import org.forgesworn.charter.admin.Provisioning
import org.forgesworn.charter.enforce.ApkInstallOps
import org.forgesworn.charter.enforce.AppGateOps
import org.forgesworn.charter.enforce.blockedUnder
import org.forgesworn.charter.enforce.holdNotices
import org.forgesworn.charter.enforce.memoryOf
import org.forgesworn.charter.enforce.ruleNotices
import org.forgesworn.charter.enforce.visibleResetWanted
import org.forgesworn.charter.enforce.DnsFilterOps
import org.forgesworn.charter.enforce.DpmApkInstallOps
import org.forgesworn.charter.enforce.DpmAppGateOps
import org.forgesworn.charter.enforce.DpmRestrictionOps
import org.forgesworn.charter.enforce.hotspot.HotspotWish
import org.forgesworn.charter.enforce.RestrictionOps
import org.forgesworn.charter.enforce.UsageSource
import org.forgesworn.charter.enforce.UsageStatsSource
import org.forgesworn.charter.enforce.VpnDnsFilterOps
import org.forgesworn.charter.native.CharterCore
import org.forgesworn.charter.ui.LockActivity

/**
 * The orchestration seam between the Rust decision core and the Android enforce
 * ops (port-spec §3.3). Owns the tick→apply loop body; the service drives it on
 * a cadence and tests drive it directly. Injectable ops = mock/real discipline.
 */
class WardenController(
    private val context: Context,
    private val dpm: DevicePolicyManager,
    private val admin: ComponentName,
    private val appGate: AppGateOps,
    private val restrictions: RestrictionOps,
    private val usage: UsageSource,
    private val install: ApkInstallOps,
    private val dnsFilter: DnsFilterOps,
    private val lock: LockController,
    private val warn: WarnNotifier = object : WarnNotifier {
        override fun warn(level: String, time: String?, then: String?) {}
    },
    private val installAccount: org.forgesworn.charter.enforce.InstallAccountOps =
        org.forgesworn.charter.enforce.PmInstallAccountOps(context),
    private val installNotice: org.forgesworn.charter.enforce.InstallWindowNotice =
        org.forgesworn.charter.enforce.NotificationInstallWindowNotice(context),
    /** Telling the ward an app was opened or paused for a while. Null in tests
     *  (and only there): the pure diff is exercised directly in
     *  `AppHoldNoticesTest`, so nothing here needs SharedPreferences to run. */
    private val holdNotifier: org.forgesworn.charter.enforce.HoldNotifier? = null,
    private val holdMemory: org.forgesworn.charter.enforce.HoldMemoryStore? = null,
    /** The same, for apps with their own agreed hours (`appRules`). Separate
     *  store: it answers which scheduled apps are shut, not which holds run. */
    private val ruleMemory: org.forgesworn.charter.enforce.RuleMemoryStore? = null,
    /** The guardian's screen-lock reset and the child's notice of it. Null in
     *  tests: its parts are exercised directly in `ScreenLockResetTest`. */
    private val screenLock: org.forgesworn.charter.enforce.ScreenLockResetStep? = null,
    /** "Activity on this phone": the debugging, pairing and version edges.
     *  Null in tests: the decisions are exercised directly in
     *  `ActivityLogTest`. Local only, never sent to the guardian. */
    private val activity: org.forgesworn.charter.enforce.ActivityWatcher? = null,
) {
    private var initialized = false
    /** When [init] last ran (unix secs), and with which mode — so a failed
     *  init is retried from the tick at [INIT_RETRY_SECS], not abandoned. */
    private var lastInitAttempt = 0L
    private var enforceMode = "enforce"
    /** The Device Owner baseline: applied, re-asserted and cleared. */
    private val baseline = BaselineSync(restrictions) { error, message ->
        if (error) Log.e(TAG, message) else Log.i(TAG, message)
    }
    /** Whether this tick wants the install lock up ([installLockWanted]), so
     *  clearing the baseline never takes it down. True until a tick decides. */
    private var installLockNow = true
    /** Whether we believe the hotspot service is running. Starts null (UNKNOWN):
     *  after a process restart a sticky-restarted service may be up while a
     *  fresh controller's `false` would swallow the stop edge — an expired
     *  grant would then never tear the AP down. Unknown ⇒ the first tick sends
     *  one reconciling start/stop either way (both are idempotent). */
    private var hotspotServiceRunning: Boolean? = null
    private var appliedDnsRevision: String? = null
    /** The usage-access app-op at the last check, null before the first; kept
     *  only to log when it changes. Never a latch: it is read every tick. */
    private var usageAccessHeld: Boolean? = null
    /** Whether usage access and the screen were both on at the last tick. */
    private var visibleWasOk = true
    /** The per-app inputs last read successfully, so a read error keeps them
     *  rather than lifting every block for the tick (F1). */
    private val appGateMemory = org.forgesworn.charter.enforce.AppGateMemory()
    /** Logged once per unreadable-pairing spell (F2), not once a tick. */
    private var pairingUnreadableLogged = false
    /** Each enforcement step runs on its own (05-B1): see [StepGuard]. */
    private val guard = StepGuard { message, error ->
        if (error == null) Log.i(TAG, message) else Log.e(TAG, message, error)
    }
    /** Whether the lock must stand in for a failing app gate, per ward. */
    private val degradedAppGate = DegradedAppGate()
    /** Wards currently locked because their app gate is failing (for the log). */
    private val degradedWards = mutableSetOf<String>()
    /** What the platform last refused of the while-locked restrictions. For the
     *  log only: the state itself is always read back from the platform. */
    private var lockedRestrictionsRefused: List<String> = emptyList()
    /** When a pinned-but-dead DNS filter was last re-dispatched (05-B7). */
    private var lastDnsRedispatchAt = 0L

    /** Interface over the lock surface so tests don't launch a real activity. */
    interface LockController {
        fun show(reason: String)
        fun hide()

        /** Bring a shade that is already up back in front of an app the ward
         *  opened from it, so a phone with its own screen lock never wakes inside
         *  that app. [screenOff] = the screen just went off. No-op by default. */
        fun raise(screenOff: Boolean) {}
    }

    /** Delivers child-facing moments (real notifications in production). */
    interface WarnNotifier {
        /** [time] names the named time the ward is in and [then] what follows
         *  ("Free time", "locked"); both null for a ward that uses no times. */
        fun warn(level: String, time: String? = null, then: String? = null)
        fun granted(minutes: Int) {}
        /** The guardian said no. A ward who asked deserves the answer wherever
         *  they are — an unseen answer is indistinguishable from being ignored. */
        fun denied() {}
    }

    /** Initialize the Rust warden over device-protected storage. */
    fun init(enforceMode: String = "enforce"): CharterCore.InitResult {
        lastInitAttempt = System.currentTimeMillis() / 1000
        this.enforceMode = enforceMode
        val res = runCatching {
            CharterCore.init(
                Provisioning.baseDir(context),
                enforceMode,
                Provisioning.ownVersionCode(context),
                Provisioning.ownVersionName(context),
            )
        }.getOrElse { t ->
            CharterCore.InitResult("", false, null, null, enforceMode, t.toString())
        }
        initialized = res.error == null
        if (!initialized) {
            // Nothing here is enforcing: no tick, no lock, no accrual. Loud,
            // and retried from the tick (see `tickAndApply`), never left for a
            // process restart that may not come.
            Log.e(TAG, "warden init failed (will retry): ${res.error}")
        } else if (res.transportUnavailable) {
            // Degraded, not failed (M6): cached clauses are still enforced.
            Log.e(TAG, "warden running WITHOUT transport: ${res.keyError}")
        }
        if (initialized) {
            // Count the boots we did NOT run through (S1). Safe mode disables
            // every third-party package, this one included, so a safe-mode
            // session leaves no tick, no lock and no report — the phone comes
            // back enforcing as though it never happened. The platform's boot
            // counter kept running regardless, so the gap between the count
            // we last ran under and this one is the holiday. Before the first
            // tick, so the first STATUS after a gap already carries it.
            noteBoot()
        }
        if (initialized && Provisioning.isDeviceOwner(context)) {
            // Allow the lock activity to hold LockTask — AND the phone stack,
            // so the in-call UI can surface over the pin. Without this a
            // lifeline call runs headless behind the lock: no hang-up, no
            // in-call controls (the 2026-07-24 on-device trap: a rejected
            // call rolled to voicemail with no way out). The dialer being
            // reachable opens nothing else — every other app stays suspended;
            // a locked phone is still a phone, per the lifeline design.
            // Empty always-available set: no decision has run yet, so this is
            // purely "the phone stack is reachable from the first moment."
            // `applyDecision` re-derives the full allowlist every tick.
            syncLockTaskPackages(emptySet())
            ensureUsageAccess()
            // The 10-min/1-min warnings need POST_NOTIFICATIONS; the lock
            // screen's "Call your guardian" (spec D9) needs CALL_PHONE; the
            // shade's End-call bar + call-state awareness need
            // READ_PHONE_STATE + ANSWER_PHONE_CALLS; the filtered guest
            // hotspot's own AP needs NEARBY_WIFI_DEVICES — all plain runtime
            // permissions, so DO self-grant works.
            for (perm in arrayOf(
                android.Manifest.permission.POST_NOTIFICATIONS,
                android.Manifest.permission.CALL_PHONE,
                android.Manifest.permission.READ_PHONE_STATE,
                android.Manifest.permission.ANSWER_PHONE_CALLS,
                android.Manifest.permission.NEARBY_WIFI_DEVICES,
            )) {
                runCatching {
                    dpm.setPermissionGrantState(
                        admin,
                        context.packageName,
                        perm,
                        android.app.admin.DevicePolicyManager.PERMISSION_GRANT_STATE_GRANTED,
                    )
                }
            }
        }
        return res
    }

    /**
     * Self-grant usage access (spike T6) and VERIFY the app-op actually
     * flipped. `setPermissionGrantState` returns false — it does not throw —
     * when a build refuses an app-op permission, so an unchecked call leaves
     * the foreground read rejected, the budget silently never accrues, and
     * the daily limit is dead (fail-safe, but dead). Caught on-metal twice:
     * spike T6, then again on GrapheneOS/bramble (2026-07-21, issue #42).
     * Checked every tick, with no latch: the ward can switch it off in
     * Settings at any time, so a check that once passed proves nothing. When
     * it is missing a Device Owner re-grants it, and the core is told either
     * way (it charges all screen-on time to the budget and, after a short
     * grace, locks a ward with a budget or groups until it is back). Manual
     * fallback:
     * `adb shell appops set org.forgesworn.charter android:get_usage_stats allow`.
     * Whether it is held now.
     */
    private fun ensureUsageAccess(): Boolean {
        var held = usageAccessAllowed()
        var granted: Boolean? = null
        if (!held && Provisioning.isDeviceOwner(context)) {
            granted = runCatching {
                dpm.setPermissionGrantState(
                    admin,
                    context.packageName,
                    android.Manifest.permission.PACKAGE_USAGE_STATS,
                    DevicePolicyManager.PERMISSION_GRANT_STATE_GRANTED,
                )
            }.getOrDefault(false)
            held = usageAccessAllowed()
        }
        if (held != usageAccessHeld) {
            if (held) {
                Log.i(TAG, "usage access held")
            } else {
                Log.e(
                    TAG,
                    "usage access NOT held (grant=$granted) — the meter cannot read the " +
                        "foreground; charging screen-on time instead and retrying each tick. " +
                        "Manual fallback: adb shell appops set ${context.packageName} " +
                        "android:get_usage_stats allow",
                )
            }
            usageAccessHeld = held
        }
        return held
    }

    private fun usageAccessAllowed(): Boolean = usageAccessHeldNow(context)

    /**
     * Hand the warden the platform boot counter so it can tally the boots it
     * missed (S1) — see [CharterNative.charterNoteBoot].
     *
     * `Settings.Global.BOOT_COUNT` is a plain global setting: readable by any
     * app, no permission, API 24+. A device that does not keep one reads 0,
     * which the warden treats as "no baseline" rather than as a gap — an
     * absent counter must never manufacture an accusation.
     */
    private fun noteBoot() {
        val bootCount = runCatching {
            android.provider.Settings.Global.getInt(
                context.contentResolver,
                android.provider.Settings.Global.BOOT_COUNT,
                0,
            ).toLong()
        }.getOrDefault(0L)
        runCatching { CharterCore.noteBoot(bootCount, System.currentTimeMillis() / 1000) }
    }

    /**
     * One relay round (blocking network IO — the slow worker's job): pull
     * guardian-signed clauses, emit the STATUS heartbeat. The Rust side holds
     * the warden lock only around state transitions, so the fast tick above is
     * never stalled by a slow relay. Null until the warden is initialized.
     */
    fun pollOnce(nowUnix: Long = System.currentTimeMillis() / 1000): CharterCore.PollResult? {
        if (!initialized) return null
        // Report the device's app inventory BEFORE the poll (STATUS is built in
        // it), so the guardian can pick apps to control by name (D3).
        runCatching {
            CharterCore.setInstalledApps(org.forgesworn.charter.enforce.launchableAppsJson(context))
        }
        // The browser an `onlyThese` time that lists sites implies allowed
        // (§Times). Unknown reports "" and the core adds nothing.
        runCatching {
            CharterCore.setDefaultBrowser(org.forgesworn.charter.enforce.defaultBrowserPackage(context))
        }
        return CharterCore.pollOnce(nowUnix)
    }

    /**
     * Drain guardian-approved installs the core has parked and enact each one
     * (port-spec §2.4). Runs on the slow worker (installs are blocking IO). The
     * core owns single-use + signing-cert pinning; we perform the platform
     * install, verifying signing continuity BEFORE commit, and report each
     * outcome so the directive clears (ok/terminal) or retries (transient).
     * Only the Device Owner can install onto the locked-down phone.
     */
    fun drainAndInstall(nowUnix: Long = System.currentTimeMillis() / 1000): Int {
        if (!initialized || !Provisioning.isDeviceOwner(context)) return 0
        // Draining counts an attempt per directive, and before the first
        // unlock the private copy in credential-encrypted storage cannot be
        // made: each round would spend an attempt on a certain failure.
        val pending = drainWhenUnlocked(userUnlockedNow(context)) {
            CharterCore.drainInstalls(nowUnix)
        }
        for (p in pending) {
            var reason = ""
            val outcome = try {
                install.install(p)
            } catch (t: Throwable) {
                Log.e(TAG, "install ${p.packageName} threw", t)
                reason = t.javaClass.simpleName
                CharterCore.InstallOutcome.TRANSIENT
            }
            if (outcome != CharterCore.InstallOutcome.OK && reason.isEmpty()) {
                reason = install.lastFailure() ?: "install failed"
            }
            Log.i(TAG, "install ${p.packageName} (${p.reqId.take(8)}…): $outcome")
            // The reason rides back so the guardian sees it on STATUS — a
            // directive retrying in silence is what cost two days.
            CharterCore.installResult(p.reqId, outcome, reason)
        }
        return pending.size
    }

    /** The span whose account we last published, and when we last recomputed
     *  it. Enumerating every installed package is not free, so an OPEN window
     *  is re-read at most once a [ACCOUNT_REFRESH_SECS] rather than every tick;
     *  a window that has just SHUT is always recomputed once more, because that
     *  final pass is the one the guardian actually reads. */
    private var accountedStart: Long? = null
    private var accountedEnd: Long? = null
    private var lastAccountAt: Long = 0

    /** The minutes-left the ward's notice currently shows, or null when no
     *  notice is up. Re-posting an identical notification every tick is pure
     *  binder traffic and battery on a child's phone — the same mistake that
     *  logged ~68 redundant restriction changes a minute on Robin's (2026-07-26).
     *  Only an actual change to what the ward would READ is worth a re-post. */
    private var noticeMinutes: Int? = null

    /** Idempotent: a cancel per tick is still a binder call per tick. Starts
     *  null (UNKNOWN) rather than "not shown", so the FIRST tick after a
     *  process restart always clears a notice a killed process may have left
     *  standing — a phone that re-locked while Kintrinsic was dead must never keep
     *  telling the ward that installs are open. */
    private fun hideNotice() {
        if (noticeMinutes == null && noticeEverChecked) return
        noticeEverChecked = true
        installNotice.hide()
        noticeMinutes = null
    }

    private var noticeEverChecked = false

    /**
     * Publish what came through the guardian's install window, and tell the
     * ward their phone is open while it is.
     *
     * Both halves are level-triggered off the span the core tracks, so a reboot
     * mid-window resumes correctly and a window that expired while the phone was
     * off still gets its closing account on the next tick.
     */
    private fun accountForInstallWindow(nowUnix: Long) {
        val span = CharterCore.maintenanceSpan(nowUnix)
        if (span == null) {
            hideNotice()
            return
        }

        if (span.open) {
            // From the window's REAL expiry. Deriving it from the core's cap
            // told a child with 30 minutes that they had 60 (2026-07-30) —
            // being told you have longer than you do is the one direction a
            // ward-facing number must never round. Unknown expiry ⇒ 0, which
            // the notice renders WITHOUT a duration rather than inventing one.
            val minutes = span.untilUnix
                ?.let { ((it - nowUnix).coerceAtLeast(0) + 59) / 60 }
                ?.toInt()
                ?: 0
            if (noticeMinutes != minutes) {
                installNotice.show(minutes)
                noticeMinutes = minutes
            }
        } else {
            hideNotice()
        }

        // Recompute when the span CHANGED (a new window, or one that just shut),
        // or when an open window's periodic refresh is due.
        val spanChanged = span.startedAt != accountedStart || span.endedAt != accountedEnd
        val refreshDue = span.open && nowUnix - lastAccountAt >= ACCOUNT_REFRESH_SECS
        if (!spanChanged && !refreshDue) return

        val endMs = (span.endedAt ?: nowUnix) * 1000
        val changes = installAccount.changesIn(span.startedAt * 1000, endMs)
        CharterCore.setInstallWindow(
            org.forgesworn.charter.enforce.installWindowJson(
                span.startedAt,
                span.endedAt,
                changes,
            ),
        )
        accountedStart = span.startedAt
        accountedEnd = span.endedAt
        lastAccountAt = nowUnix
    }

    /**
     * One loop iteration: read the world, ask the core, apply the decision.
     * Level-triggered everywhere — safe to call every tick and on every restart.
     *
     * The debugging step runs LAST and on every way out of the tick: a failed
     * init, a refused native core, an unreadable pairing, an unconfigured or
     * observing ward, and a tick that threw. See [syncDebugging].
     */
    fun tickAndApply(
        nowUnix: Long = System.currentTimeMillis() / 1000,
        screenWas: Boolean? = null,
    ): List<CharterCore.ChildDecision> =
        try {
            tickOnce(nowUnix, screenWas)
        } finally {
            // Guarded: a throw here must not replace the tick's own.
            guard.run("debugging") { syncDebugging(nowUnix) }
            // The ward's own log of what is out of the ordinary (pairing,
            // app updates). Guarded, and never able to change enforcement.
            activity?.let { watcher -> guard.run("activity") { observeActivity(watcher, nowUnix) } }
            // The screen-lock reset and its notice, on every way out of the
            // tick too: the notice must outlive a release, a failed init and
            // an unreadable pairing (A2, A5). The Device Owner part needs the
            // core; the notice needs only its history.
            screenLock?.let { step ->
                if (initialized && Provisioning.isDeviceOwner(context)) {
                    guard.run("screenLock") { step.platformTick(nowUnix) }
                }
                guard.run("screenLockNotice") { step.noticeTick() }
            }
        }

    private fun tickOnce(nowUnix: Long, screenWas: Boolean?): List<CharterCore.ChildDecision> {
        if (!initialized) {
            // A warden that failed to come up must not stay down for the life
            // of the process: until it exists nothing is enforced at all, and
            // the DPM state is frozen wherever it was last left. Retry, paced.
            if (nowUnix - lastInitAttempt >= INIT_RETRY_SECS || nowUnix < lastInitAttempt) {
                init(enforceMode)
            }
            if (!initialized) return emptyList()
        }
        val usageAccess = ensureUsageAccess()
        runCatching { CharterCore.setUsageAccess(usageAccess) }
        // The install lock, every tick and independent of the one-shot
        // baseline: a guardian's signed, expiring maintenance window stands it
        // down so a cabled phone can be repaired without removing Device
        // Owner, and so a ward can install or update an app from their store
        // for that span — and it comes straight back when the window shuts,
        // including after a reboot, because it is re-derived here rather than
        // latched.
        //
        // And ONLY while paired. A released phone must be left with no
        // Kintrinsic restriction at all (I17, and the clearBaseline contract),
        // but this line used to re-lock install every tick regardless: a
        // guardian who disconnected a phone to repair it over a cable got adb
        // (the baseline had stood down) and `adb install` refused
        // (INSTALL_FAILED_USER_RESTRICTED) — with no window to open, because
        // an unpaired ward has no guardian to sign one (2026-09-07).
        //
        // "Paired" includes a pairing record that exists but will not READ
        // (F2): the core reports it as paired, so the lock stays up while it
        // retries. A pairing answer that is itself an error, or a throw, is
        // treated the same way — held, never released on a read failure.
        val pairingRead = runCatching { CharterCore.pairingState() }
        val pairing = pairingRead.getOrNull()?.takeIf { it.error == null }
        if (pairing == null || pairing.pairingUnreadable) {
            if (!pairingUnreadableLogged) {
                Log.e(TAG, "pairing unreadable: holding the device as paired")
                pairingUnreadableLogged = true
            }
        } else if (pairingUnreadableLogged) {
            Log.i(TAG, "pairing readable again")
            pairingUnreadableLogged = false
        }
        if (Provisioning.isDeviceOwner(context)) {
            val maintenance = runCatching { CharterCore.maintenanceOpen(nowUnix) }.getOrDefault(false)
            val locked = installLockWanted(pairing, maintenance)
            installLockNow = locked
            runCatching { restrictions.setInstallLock(locked) }
            // Never let the account or the ward's notice break enforcement: a
            // PackageManager that throws must not stop the lock coming back.
            runCatching { accountForInstallWindow(nowUnix) }
        }
        // N1, second line: while the pairing cannot be read there is no ward
        // to decide for, and every "no ward" answer downstream means "release"
        // (unsuspend, unhide, drop the lock, unpin the web filter). Apply
        // nothing: the device stays as it stood, the same posture as a failed
        // init, until a poll reads the pairing again. The core holds too.
        if (pairing == null || pairing.pairingUnreadable) return emptyList()
        val subject = pairing.subject
        // Ward-on-primary (D1): the WHOLE phone is the ward's surface, so ANY
        // foreground app while the screen is interactive is the ward using
        // their time — the subject is a pubkey and foreground is a package;
        // they are different namespaces, never compared. Suspended-by-Kintrinsic
        // time credits zero in the core (FrozenByCharter). A null foreground
        // (idle or read failure) credits nothing (I22 — never let an
        // unreadable UsageStats stall the lock or fail open the budget).
        // The visible set is dropped while usage access or the screen is off,
        // and rebuilt from a long look back once both are on again.
        val screenOn = usage.screenInteractive()
        if (visibleResetWanted(usageAccess, screenOn, visibleWasOk)) usage.resetVisible()
        visibleWasOk = usageAccess && screenOn
        val fg = usage.foregroundPackage()
        // Picture-in-picture and split screen: the other visible apps, whose
        // groups are charged too. Reported every tick, so it never goes stale.
        runCatching { CharterCore.setVisiblePackages(usage.visiblePackages().filter { it != fg }) }
        val active = if (fg != null && subject != null) subject else null
        // The core credits the interval SINCE THE LAST TICK, so what matters is
        // whether the screen was lit for *that interval* — not what it reads
        // now. Between the screen going off and coming back on the loop runs at
        // a minute's cadence to save the battery, which makes the two boundary
        // ticks the only places those two answers differ: on wake, reading
        // "interactive" would bill the ward for the whole dark minute they
        // spent asleep. [CharterService] hands us the interval's real state
        // there; everywhere else the live reading is the interval's reading.
        val screen = screenWas ?: usage.screenInteractive()
        // The SAME foreground-package probe above feeds the bucket credit —
        // never a second probe. The core gates crediting on genuine activity
        // (active subject + screen interactive), so passing it unconditionally
        // here is safe: an idle/frozen tick simply credits nothing.
        val decisions = CharterCore.tick(active, screen, nowUnix, fg)

        // One ward's decision that throws must not drop the others' (05-B1).
        // applyDecision guards each of its own steps, so reaching the catch
        // here means something outside them failed; the lock is still put up
        // for a locked decision, on its own.
        for (d in decisions) {
            val ward = d.subject ?: ""
            val applied = guard.run("decision", ward) { applyDecision(d, nowUnix) }
            if (!applied && d.locked && d.enforceMode == CharterCore.Mode.ENFORCE) {
                guard.run("lockedRestrictions", ward) { syncLockedRestrictions(true, usageAccessLock(d)) }
                guard.run("lock", ward) { lock.show(d.reason) }
            }
        }
        return decisions
    }

    /**
     * The LockTask allowlist: Kintrinsic itself, the phone stack, the settings
     * app (Wi-Fi and Bluetooth from the shade), and whatever the
     * `alwaysavailable` clause opens right now.
     *
     * The phone stack is here so a lifeline call has a face — without it a call
     * runs headless behind the lock with no hang-up (the 2026-07-24 on-device
     * trap). The always-available set is here so the shade's Open row can
     * actually launch what it offers.
     *
     * RE-DERIVED EVERY TICK, never once at init: entries expire on their own
     * clock and a guardian edits the clause while the phone is locked. This was
     * a one-shot call until 2026-08-03, which would have pinned whatever the
     * set happened to be at boot.
     */
    private fun lockTaskPackages(alwaysAvailable: Set<String>, usageAccessLock: Boolean): Array<String> {
        val dialers = buildList {
            runCatching {
                val telecom = context.getSystemService(Context.TELECOM_SERVICE)
                    as android.telecom.TelecomManager
                telecom.defaultDialerPackage?.let { add(it) }
                telecom.systemDialerPackage?.let { add(it) }
            }
        }
        // The settings app behind the shade's Wi-Fi / Bluetooth buttons: a
        // locked ward can still get online for an open-at-any-hour app, or
        // connect their headphones. See [org.forgesworn.charter.ui.Connections].
        // Resolved once and kept (the settings app doesn't move); an empty
        // answer is not kept, so a lookup that failed early is retried.
        val connections = connectionPackages
            ?: org.forgesworn.charter.ui.Connections.settingsPackages(context)
                .also { if (it.isNotEmpty()) connectionPackages = it }
        // While the usage-access lock stands, the app serving its setting too
        // (Settings itself on most phones, already above), so the shade's
        // button can open it; dropped as soon as that lock lifts.
        val usageAccessPage = if (usageAccessLock) {
            listOfNotNull(
                org.forgesworn.charter.ui.Connections.systemPage(
                    context,
                    Intent(android.provider.Settings.ACTION_USAGE_ACCESS_SETTINGS),
                )?.`package`,
            )
        } else {
            emptyList()
        }
        return org.forgesworn.charter.enforce.lockTaskAllowlist(
            context.packageName,
            dialers,
            alwaysAvailable,
            connections,
            usageAccessPage,
        ).toTypedArray()
    }

    /** The last allowlist actually pushed, so a level-triggered caller doesn't
     *  re-issue an identical DPM call every tick — the same discipline
     *  [DpmRestrictionOps.applyTetherMode] follows after Robin's phone logged
     *  ~68 redundant restriction changes a minute (2026-07-26).
     *
     *  Records ONLY what was successfully pushed: a failed `setLockTaskPackages`
     *  (a SecurityException before Device Owner status settles, an
     *  IllegalArgumentException for a clause-named package that isn't
     *  installed, a transient binder failure) leaves this untouched, so the
     *  next tick sees the same target list as "still not applied" and retries
     *  — rather than believing a failed push already landed and never trying
     *  again until the always-available set happens to change for some
     *  unrelated reason (fix round 1, 2026-08-04). */
    @Volatile private var lastLockTaskPackages: List<String>? = null

    /** When the listening grace last reported runs out (`elapsedRealtime` ms), or
     *  null with none running. Read by the service for the dark alarm. */
    @Volatile var listeningGraceEndsAtMs: Long? = null
        private set

    /** The settings package(s) behind the shade's Wi-Fi / Bluetooth buttons. */
    @Volatile private var connectionPackages: List<String>? = null

    private fun syncLockTaskPackages(alwaysAvailable: Set<String>, usageAccessLock: Boolean = false) {
        val next = lockTaskPackages(alwaysAvailable, usageAccessLock).toList()
        lastLockTaskPackages = org.forgesworn.charter.enforce.syncOnChange(
            next,
            lastLockTaskPackages,
        ) { pkgs ->
            runCatching { dpm.setLockTaskPackages(admin, pkgs.toTypedArray()) }
                .onFailure { Log.w(TAG, "could not set LockTask packages", it) }
                .isSuccess
        }
        // After the packages: the platform keeps the features in the same
        // policy, which the packages call creates. Outside the compare above,
        // so it is re-read every time, including the first tick after an upgrade.
        syncLockTaskFeatures()
    }

    /**
     * Keep the phone's own screen lock during a lockout: OR
     * LOCK_TASK_FEATURE_KEYGUARD into the device owner's LockTask features
     * (see [org.forgesworn.charter.enforce.lockTaskFeaturesWithKeyguard]),
     * writing only when it is missing. Level-triggered and idempotent: a
     * failure is logged and retried on the next sync, and never throws.
     */
    private fun syncLockTaskFeatures() {
        runCatching {
            val current = dpm.getLockTaskFeatures(admin)
            val wanted = org.forgesworn.charter.enforce.lockTaskFeaturesWithKeyguard(current)
            if (wanted != current) {
                dpm.setLockTaskFeatures(admin, wanted)
                Log.i(TAG, "LockTask features $current -> $wanted: the screen lock stays during a lockout")
            }
        }.onFailure { Log.w(TAG, "could not set LockTask features", it) }
    }

    /**
     * The screen just went off (the service's receiver, on the worker): bring
     * the shade back in front of anything opened from it. Never throws.
     */
    fun raiseShade(screenOff: Boolean) {
        runCatching { lock.raise(screenOff) }
            .onFailure { Log.w(TAG, "could not raise the shade", it) }
    }

    /**
     * Apply one ward's decision — everything LEVEL-triggered off `locked`, and
     * everything gated on the staged-bring-up mode so Observe truly touches
     * nothing and FreezeOnly suspends without a lock surface (port-spec §3.3).
     */
    private fun applyDecision(d: CharterCore.ChildDecision, nowUnix: Long) {
        // Every step below runs under [guard] (05-B1): one that throws is
        // logged and retried next tick, and never stops the steps after it —
        // the lock surface at the end is ALWAYS reached.
        //
        // Restrictions gate on a charter EXISTING, never on lock activity — a
        // charted ward keeps the install-lockdown up during allowed hours too
        // (the critical fail-open the review caught). Observe applies nothing.
        val applyRestrictions = d.configured && d.enforceMode != CharterCore.Mode.OBSERVE
        val ward = d.subject ?: ""
        guard.run("baseline", ward) { syncBaseline(applyRestrictions, d.held, nowUnix) }
        // A release takes our Home pin down whatever the mode, Observe
        // included, where the app gate below does not run.
        if (d.subject == null) guard.run("homePin", ward) { appGate.releaseHome() }

        // Each effect on its own: a notification that throws must not swallow
        // the ones after it either.
        for (e in d.effects) guard.run("effects", ward) {
            when (e) {
                // The core re-arms these correctly (once each; after thaw / rising
                // edge / unbounded spell) — delivery is our only job.
                is CharterCore.Effect.Warn -> {
                    Log.i(TAG, "warn ${e.level}")
                    warn.warn(e.level, e.time, e.then)
                }
                is CharterCore.Effect.Granted -> {
                    Log.i(TAG, "granted ${e.minutes}")
                    warn.granted(e.minutes)
                }
                is CharterCore.Effect.Denied -> {
                    Log.i(TAG, "denied")
                    warn.denied()
                }
                is CharterCore.Effect.Audit -> Log.i(TAG, "audit ${e.outcome}")
            }
        }

        // Suspend: level-triggered from `locked` (whole device) PLUS the standing
        // per-app policy (blocked apps stay blocked even when unlocked) PLUS the
        // schedule-driven per-app RULE suspensions (apps the appRules clause
        // blocks right now — recomputed each tick since they turn on/off with the
        // clock). All unioned in ONE reconcile so they never fight; skipped
        // entirely in Observe. Each is its own charter dimension, independent of
        // schedule/budget. These JNI calls take the warden lock — they run on the
        // slow-safe worker thread (this whole tick is off the main thread).
        val appGateOk = if (d.enforceMode == CharterCore.Mode.OBSERVE) true else guard.run("appGate", ward) {
            // Named-times ("buckets"): apps whose OWN bucket allowance is spent
            // right now — its own charter dimension, exactly like the per-app
            // rule suspensions. Spending a bucket closes only ITS apps, never
            // the whole device.
            //
            // F1: a read that FAILED (a store error, a JNI error reply, a
            // throw) is not an empty answer. It keeps the last good one, and
            // the tick runs degraded: suspend-only, the hidden set untouched,
            // no "your app is open" notices — the previous DPM state is the
            // stricter answer until every input reads again.
            val inputs = appGateMemory.resolve(
                runCatching { CharterCore.appPolicy(nowUnix) },
                runCatching { CharterCore.appRuleSuspensions(nowUnix) },
                runCatching { CharterCore.bucketSuspensions(nowUnix) },
            )
            if (appGateMemory.transitioned) {
                if (inputs.degraded) {
                    Log.e(TAG, "per-app policy unreadable: keeping the last applied app state")
                } else {
                    Log.i(TAG, "per-app policy readable again")
                }
            }
            val appPolicy = inputs.appPolicy
            val ruleSuspensions = inputs.ruleSuspensions
            val bucketSuspensions = inputs.bucketSuspensions
            // Audio the family agreed may finish (spec 2026-07-29). The PLATFORM
            // says whether anything is actually sounding — a named app that
            // isn't playing is suspended like everything else, so the exemption
            // can't be squatted on by playing silence.
            val audioPlaying = runCatching {
                (context.getSystemService(android.content.Context.AUDIO_SERVICE)
                    as android.media.AudioManager).isMusicActive
            }.getOrDefault(false)
            val listening = runCatching {
                CharterCore.listeningView(nowUnix, d.locked, audioPlaying)
            }.getOrNull()
            // Remembered for the dark liveness alarm: the grace ending is a
            // moment the core cannot be probed for (the view latches state).
            listeningGraceEndsAtMs = listening?.secsLeft?.let {
                android.os.SystemClock.elapsedRealtime() + it * 1000
            }
            // Apps the family agreed are open at ANY hour (spec 2026-08-03).
            // Takes the lock REASON, not just `locked`: a stand-down and a
            // malformed charter must take everything, so the clause is asked
            // whether THIS lock is one it may outlive.
            val alwaysAvailable = runCatching {
                CharterCore.alwaysAvailable(nowUnix, d.locked, d.reason)
            }.getOrDefault(emptySet())
            // Level-triggered, exactly like the suspend set below: the clause
            // changes and entries expire, so the allowlist is re-derived here
            // rather than pinned at boot.
            syncLockTaskPackages(alwaysAvailable, usageAccessLock(d))
            // A reconcile that throws leaves the suspensions already in force
            // standing (the DPM state persists) and is retried next tick; the
            // lock surface below is reached regardless.
            appGate.reconcile(
                locked = d.locked,
                appPolicy = appPolicy,
                ruleSuspensions = ruleSuspensions,
                listeningExempt = listening?.exempt ?: emptySet(),
                bucketSuspensions = bucketSuspensions,
                alwaysAvailable = alwaysAvailable,
                suspendOnly = inputs.degraded,
            )
            // A rule the phone cannot carry out (a third-party Home with no
            // system launcher to stand in) is named in STATUS.
            runCatching { CharterCore.setUnenforceableApps(appGate.unenforceableApps()) }

            // "Remove from device" (2026-08-27): the apps clause's `hidden` list,
            // enacted OUTSIDE the union above because it answers a different
            // question. Suspension asks "may she open this now?"; hiding asks
            // "does this belong on the phone at all?" — so no lock, exemption,
            // bucket or pause moves it. It exists because a ward's Samsung
            // tablet arrived full of OEM bloatware and, since 0.6.9 locks USB
            // debugging by design, there is no cable path to sweep it off; the
            // tidy has to come down the charter.
            //
            // Level-triggered like everything else here: re-derived every tick,
            // with `reconcileHidden` making binder calls only on a difference.
            // Installedness is probed for the NAMED packages only —
            // `MATCH_UNINSTALLED_PACKAGES` under the hood, since a package we
            // already hid reads as uninstalled to any ordinary query.
            //
            // The pause contract: pausing lifts BLOCKING, it does not put
            // bloatware back. The core (`warden.rs` `app_policy`) therefore
            // still surfaces a PAUSED clause that names hidden apps — with its
            // posture lists emptied, so the suspend set above blocks nothing
            // while `hidden` here stays in force. A paused clause hiding
            // nothing arrives as null exactly as it always did.
            //
            // Only on a FRESH read of the policy (F1): a failed one would read
            // as "hide nothing" and put every hidden app back.
            if (inputs.appPolicyFresh) runCatching {
                val hidden = appPolicy?.hidden.orEmpty()
                appGate.reconcileHidden(
                    org.forgesworn.charter.enforce.appHideSet(
                        appPolicy,
                        org.forgesworn.charter.enforce.installedAmong(context, hidden),
                        org.forgesworn.charter.enforce.denyListPackages(context),
                    ),
                )
            }

            // An app that starts working and later stops working, with nothing
            // on the phone explaining either moment, is the silent change
            // Kintrinsic's transparency invariant forbids. Both edges are told.
            // `appPolicy` above has ALREADY dissolved live holds into its lists,
            // so it answers "and what is it now?" for a hold that just ended.
            // Not on a degraded tick (F1): nothing actually moved, and the
            // live-holds read shares the store that just failed.
            val notifier = holdNotifier.takeUnless { inputs.degraded }
            val memory = holdMemory
            if (notifier != null && memory != null) {
                runCatching {
                    val live = CharterCore.appHolds(nowUnix)
                    val previous = memory.read()
                    val notices = holdNotices(previous, live) { pkg ->
                        blockedUnder(appPolicy, pkg)
                    }
                    for (n in notices) notifier.post(n)
                    // Writes only when something actually moved — a quiet tick
                    // must not touch flash (the background-power pass, 0.6.4).
                    memory.write(memoryOf(live), previous)
                }
            }

            // The same courtesy for apps with their own agreed hours. These
            // turn on and off with the clock every tick and, until the
            // 2026-08-02 audit, said nothing at either edge — the transparency
            // invariant honoured for holds and forgotten for the clause right
            // beside it. Same notifier, so one app's notice replaces its own
            // rather than stacking two contradictory ones.
            val rules = ruleMemory
            if (notifier != null && rules != null) {
                runCatching {
                    val nowSuspended = ruleSuspensions.toSet()
                    val firstRun = rules.firstRun()
                    val previous = rules.read()
                    val notices = ruleNotices(previous, nowSuspended, firstRun) { pkg ->
                        blockedUnder(appPolicy, pkg)
                    }
                    for (n in notices) notifier.post(n)
                    rules.write(nowSuspended, previous)
                }
            }
        }

        // Tethering posture: level-triggered per tick like the app gate, so a
        // grant window ends the moment its `until` passes (re-locking auto-kills
        // a live hotspot — OS behavior). Only while a charter exists: the
        // baseline owns the un-charted "everything cleared" state (I17). The
        // "filtered" mode additionally hosts Kintrinsic's own filtered AP via the
        // hotspot service (started/stopped level-triggered on the transition).
        val tetherMode =
            if (applyRestrictions && Provisioning.isDeviceOwner(context)) {
                runCatching { CharterCore.tetheringMode(nowUnix) }.getOrDefault("blocked")
            } else {
                "blocked" // no charter / Observe ⇒ the baseline owns the state
            }
        if (applyRestrictions && Provisioning.isDeviceOwner(context)) {
            // Level-triggered against the real restriction state, so a throw
            // here is simply retried next tick (it used to latch the mode
            // before pushing it and never try again).
            guard.run("tether", ward) { restrictions.applyTetherMode(tetherMode) }
        }
        // Wi-Fi / Bluetooth posture (the `connections` clause): what the ward
        // may join, never the on/off switches. Same gate as tethering: only
        // while a charter exists, and the baseline's clear owns the rest. An
        // answer that could not be had changes nothing this tick.
        if (applyRestrictions && Provisioning.isDeviceOwner(context)) {
            val c = CharterCore.connections()
            if (c != null) {
                guard.run("connections", ward) {
                    restrictions.applyConnections(c.wifi, c.bluetooth)
                }
            }
        }
        // Debugging (adb) is not here: it runs once per tick, after every
        // decision, whether or not any charter is configured (see
        // [syncDebugging]).
        // A filtered clause is PERMISSION, not an instruction to hold an AP up
        // all day: the ward's own switch decides (see HotspotWish — the battery
        // reason is written up there). Drop the wish whenever the permission
        // isn't there, so a re-grant never resurrects an AP nobody asked for.
        if (tetherMode != "filtered") HotspotWish.reset()
        // Sync the hotspot service UNCONDITIONALLY: a filtered session must be
        // torn down when enforcement stops (charter removed / Observe), not only
        // when a grant expires — otherwise a live AP would outlive its charter.
        guard.run("hotspot", ward) { syncHotspotService(tetherMode == "filtered" && HotspotWish.on) }

        // Web-content filter: pin the DNS filter always-on (fail-soft, see
        // VpnDnsFilterOps; a dead tunnel is restarted below) exactly
        // while enforcing a PAIRED ward, and un-pin otherwise so staged bring-up
        // and an unpaired device truly touch nothing (I17: inert until paired).
        // Gating on a subject — not just mode — is load-bearing: an unpaired DO
        // device defaults to enforce mode, and pinning a lockdown VPN there would
        // (a) break "inert until charter" and (b) risk blocking ALL data on a
        // device with no guardian to fix it if the VPN ever failed to establish.
        // Reconciled against the real OS pin state (the pin persists across
        // reboots, so an in-memory flag would drift). Unlike the app gate, the
        // web filter has no ward to serve until a subject exists.
        val enforcing = d.enforceMode != CharterCore.Mode.OBSERVE && d.subject != null
        guard.run("dns", ward) {
            syncDnsPin(enforcing)
            if (enforcing) {
                // Composed over the time running NOW (§Times), so the revision
                // moves at a window boundary and the filter re-dispatches.
                val plan = runCatching { CharterCore.dnsPlan(nowUnix) }.getOrNull()
                val rev = plan?.revision ?: ""
                // A pinned filter whose tunnel is down lets DNS through
                // unfiltered while every setting still reads "pinned" (05-B7),
                // so the tunnel's liveness is checked too, not only the pin.
                val live = runCatching { dnsFilter.isLive() }.getOrDefault(false)
                if (dnsDispatchWanted(
                        rev, appliedDnsRevision, live, nowUnix,
                        lastDnsRedispatchAt, DNS_REDISPATCH_SECS,
                    )
                ) {
                    if (rev == appliedDnsRevision) {
                        Log.w(TAG, "DNS filter pinned but its tunnel is down: restarting it")
                        lastDnsRedispatchAt = nowUnix
                    }
                    // Latch the revision ONLY on a successful dispatch — a
                    // swallowed background-start failure must not mark an
                    // unreached plan as applied, or the new clause is silently
                    // dropped until the next revision change (mirrors the
                    // lock-surface success-only latch).
                    if (dnsFilter.apply(rev)) appliedDnsRevision = rev
                }
            }
        }

        // Lock surface: level-triggered too (a dropped edge can never strand the
        // ward), and only in full Enforce (FreezeOnly = suspend, no lock UI).
        // Reached whatever failed above (05-B1). An app gate that has failed
        // for a minute on end is stood in for by the lock ("degraded"), and
        // released on the first reconcile that succeeds.
        val gateFailing = degradedAppGate.record(ward, appGateOk, nowUnix)
        // An open full-scope emergency unlock outranks the stand-in lock, as
        // it outranks the core's own: the ward's way out must stay out.
        val degraded = standInLockWanted(gateFailing, d.locked, d.reason)
        if (degraded && degradedWards.add(ward)) {
            Log.e(TAG, "app gate failing for ${DegradedAppGate.DEGRADED_AFTER_SECS}s: locking until it recovers")
        } else if (!degraded && degradedWards.remove(ward)) {
            Log.i(TAG, "app gate recovered: lifting the degraded lock")
        }
        // Before the lock surface, so the shade's Wi-Fi and Bluetooth row is never
        // offered ahead of them. Follows the same condition as the surface below,
        // so a stand-in lock is closed too, and runs in every mode: Observe never
        // asks for them, and a move to it lifts whatever a locked Enforce left.
        guard.run("lockedRestrictions", ward) {
            syncLockedRestrictions(
                lockedRestrictionsWanted(d.enforceMode, d.locked, degraded),
                usageAccessLock(d),
            )
        }
        if (d.enforceMode == CharterCore.Mode.ENFORCE) {
            guard.run("lock", ward) {
                when {
                    d.locked -> lock.show(d.reason)
                    degraded -> lock.show(DegradedAppGate.DEGRADED_REASON)
                    else -> lock.hide()
                }
                // The level half of the screen-off raise: the broadcast is one
                // edge and can be missed. Cheap when nothing is in front.
                if (d.locked || degraded) lock.raise(screenOff = false)
            }
        }
    }

    /**
     * The Device Owner baseline: applied in full when a charter first appears,
     * then its standing part re-read and re-asserted every
     * [POSTURE_INTERVAL_SECS] for as long as the charter exists (05-G2, the
     * spec's `posture()`). It used to be applied once per process and never
     * looked at again, so a restriction that failed to set, or one the
     * platform later dropped, stayed missing until the next restart.
     *
     * Drift is logged loudly. Riding it on STATUS as an audit tag, as the spec
     * asks, needs a JNI entry point and a contract field; that is not done
     * here.
     */
    private fun syncBaseline(apply: Boolean, held: Boolean, nowUnix: Long) {
        if (!Provisioning.isDeviceOwner(context)) return
        baseline.sync(apply, installLockNow, nowUnix, held)
    }

    /**
     * The while-locked restrictions, level-triggered per tick against the
     * platform's real state. Nothing is cached, so a key that was refused is
     * tried again next tick. The shade reads the same real state for itself, so
     * a refusal hides its Wi-Fi and Bluetooth row for as long as it lasts.
     */
    private fun syncLockedRestrictions(wanted: Boolean, usageAccessLock: Boolean = false) {
        if (!Provisioning.isDeviceOwner(context)) return
        val refused = restrictions.applyLockedRestrictions(wanted, usageAccessLock).failed
        // Logged when the answer changes, not on every retry.
        if (refused != lockedRestrictionsRefused) {
            if (refused.isNotEmpty()) {
                Log.e(TAG, "while-locked restrictions: the platform refused $refused; retrying each tick")
            }
            lockedRestrictionsRefused = refused
        }
    }

    /**
     * Debugging (adb): the `debugging` clause alone owns
     * DISALLOW_DEBUGGING_FEATURES, level-triggered per tick so a window ends
     * the moment its `until` passes. Not the baseline: setting it there would
     * turn adb off again on every service restart.
     *
     * Unlike the other restrictions it does NOT wait for a configured charter
     * or leave Observe alone. A ward upgraded from a build whose testing
     * switch had CLEARED it would otherwise keep adb open for as long as it
     * stayed unconfigured or observing. Whenever this app is Device Owner:
     * - paired (and anything that cannot be told from paired: a failed init,
     *   a refused `.so`, a pairing that will not read — as [installLockWanted]
     *   holds them): the clause decides, and any native failure blocks;
     * - known unpaired (released): cleared, so un-chartering leaves no
     *   Kintrinsic restriction behind even where the baseline never ran;
     * - the clause store would not read this tick: nothing is written.
     *
     * Then the platform's own state is read back for STATUS `debuggingOpen`.
     * Runs after the decisions, so a baseline cleared this tick (a charter
     * going away) is put back in the same tick.
     */
    private var versionObserved = false

    /** A `Settings.Global` on/off switch: true for 1, false for 0, null for
     *  anything else, missing or unreadable (never an observation). */
    private fun globalSwitch(name: String): Boolean? = runCatching {
        when (android.provider.Settings.Global.getInt(context.contentResolver, name, -1)) {
            1 -> true
            0 -> false
            else -> null
        }
    }.getOrNull()

    /** Pairing (once the core is up, so a failed init is never read as an
     *  unpairing) and, once per process, the app version. The pure decisions
     *  and the baseline rules are in [org.forgesworn.charter.enforce.ActivityTriggers]. */
    private fun observeActivity(watcher: org.forgesworn.charter.enforce.ActivityWatcher, nowUnix: Long) {
        if (!versionObserved) {
            val info = runCatching { context.packageManager.getPackageInfo(context.packageName, 0) }.getOrNull()
            // Settled only once any entry is written; otherwise tried again next tick.
            if (info != null && watcher.observeVersion(info.versionName, info.longVersionCode, nowUnix)) {
                versionObserved = true
            }
        }
        if (initialized) {
            watcher.observePairing(runCatching { CharterCore.pairingState() }.getOrNull(), nowUnix)
        }
    }

    private fun syncDebugging(nowUnix: Long) {
        if (!Provisioning.isDeviceOwner(context)) {
            runCatching { CharterCore.setDebuggingOpen(null) }
            return
        }
        val pairing = runCatching { CharterCore.pairingState() }.getOrNull()?.takeIf { it.error == null }
        val until = if (debuggingPaired(pairing)) CharterCore.debuggingUntil(nowUnix) else CharterCore.DEBUGGING_BLOCKED
        try {
            debuggingWrite(pairing, until)?.let { restrictions.applyDebugging(it) }
        } finally {
            // Read back even when the write threw: STATUS reports what the
            // device did, not what was asked of it.
            val debugKey = android.os.UserManager.DISALLOW_DEBUGGING_FEATURES
            val open = runCatching { !restrictions.isRestrictionActive(debugKey) }.getOrNull()
            runCatching { CharterCore.setDebuggingOpen(open) }
            // The same read-back, for the ward's own log. A null is not an
            // observation, and nothing is observed while the warden is down:
            // a failed init blocks debugging (fail-closed), which is no
            // one's action. [until] is only a window end when it is positive.
            if (initialized) {
                activity?.observeDebugging(open, until.takeIf { it > 0 }, nowUnix)
                // The phone's real adb switch, a separate fact from the restriction.
                activity?.observeAdb(globalSwitch(android.provider.Settings.Global.ADB_ENABLED), nowUnix)
                // Wireless debugging is its own switch (not in the public SDK,
                // so read by name); a missing or unreadable value is no observation.
                activity?.observeAdbWifi(globalSwitch("adb_wifi_enabled"), nowUnix)
            }
        }
    }

    /** Start/stop the filtered-hotspot foreground service on the rising/falling
     *  edge of the "filtered" posture. Edge-triggered so we don't re-issue a
     *  start every 2s tick; the service itself is idempotent besides. The first
     *  tick always reconciles (state starts UNKNOWN — see the field doc). */
    private fun syncHotspotService(wanted: Boolean) {
        if (wanted == hotspotServiceRunning) return
        if (wanted) {
            ensureNearbyWifi()
            org.forgesworn.charter.service.CharterHotspotService.start(context)
        } else {
            org.forgesworn.charter.service.CharterHotspotService.stop(context)
        }
        hotspotServiceRunning = wanted
    }

    /**
     * Self-grant NEARBY_WIFI_DEVICES and VERIFY it, immediately before a
     * filtered session is brought up. `startLocalOnlyHotspot` throws
     * SecurityException without it on API 33+, and the hotspot service catches
     * that and retries every 30s — so a missing grant looked exactly like "the
     * hotspot is broken", with the system hotspot ALSO locked by the filtered
     * posture. Found on Rob's phone 2026-07-26; the emulator suite never caught
     * it because the instrumented tests grant the permission themselves.
     *
     * Verified rather than assumed, for the ensureUsageAccess reason:
     * setPermissionGrantState returns false — it does not throw — when a build
     * refuses, and GrapheneOS has refused a grant before (issue #42).
     */
    private fun ensureNearbyWifi() {
        if (!Provisioning.isDeviceOwner(context)) return
        val perm = android.Manifest.permission.NEARBY_WIFI_DEVICES
        if (context.checkSelfPermission(perm) == android.content.pm.PackageManager.PERMISSION_GRANTED) return
        runCatching {
            dpm.setPermissionGrantState(
                admin,
                context.packageName,
                perm,
                DevicePolicyManager.PERMISSION_GRANT_STATE_GRANTED,
            )
        }
        if (context.checkSelfPermission(perm) != android.content.pm.PackageManager.PERMISSION_GRANTED) {
            Log.w(
                TAG,
                "NEARBY_WIFI_DEVICES not granted — the filtered guest hotspot cannot start. " +
                    "Manual fallback: adb shell pm grant ${context.packageName} $perm",
            )
        }
    }

    private fun syncDnsPin(pin: Boolean) {
        if (!Provisioning.isDeviceOwner(context)) return
        val pinned = runCatching { dnsFilter.isPinned() }.getOrDefault(false)
        if (pin && !pinned) {
            dnsFilter.pinAlwaysOn()
        } else if (!pin && pinned) {
            dnsFilter.clear()
            appliedDnsRevision = null // re-entering enforce re-applies the plan
        }
    }

    /**
     * The production warn delivery: a high-priority notification with the
     * EXACT Linux copy (runtime.rs:350-382) — the child's heads-up moments
     * before the lock lands.
     */
    class NotificationWarnNotifier(private val context: Context) :
        WardenController.WarnNotifier {
        override fun granted(minutes: Int) {
            val nm = context.getSystemService(Context.NOTIFICATION_SERVICE)
                as android.app.NotificationManager
            val channel = android.app.NotificationChannel(
                "charter-warnings",
                "Time warnings",
                android.app.NotificationManager.IMPORTANCE_HIGH,
            )
            nm.createNotificationChannel(channel)
            nm.notify(
                2003,
                android.app.Notification.Builder(context, "charter-warnings")
                    .setContentTitle("Kintrinsic — more time!")
                    .setContentText("Your guardian added $minutes minutes.")
                    .setSmallIcon(android.R.drawable.ic_lock_idle_alarm)
                    .setContentIntent(CharterService.openApp(context))
                    .setAutoCancel(true)
                    .build(),
            )
        }

        override fun denied() {
            val nm = context.getSystemService(Context.NOTIFICATION_SERVICE)
                as android.app.NotificationManager
            nm.createNotificationChannel(
                android.app.NotificationChannel(
                    "charter-warnings",
                    "Time warnings",
                    android.app.NotificationManager.IMPORTANCE_HIGH,
                ),
            )
            nm.notify(
                2004,
                android.app.Notification.Builder(context, "charter-warnings")
                    .setContentTitle("Kintrinsic — not this time")
                    .setContentText("Your guardian said not this time.")
                    .setSmallIcon(android.R.drawable.ic_lock_idle_alarm)
                    .setContentIntent(CharterService.openApp(context))
                    .setAutoCancel(true)
                    .build(),
            )
        }

        override fun warn(level: String, time: String?, then: String?) {
            val nm = context.getSystemService(Context.NOTIFICATION_SERVICE)
                as android.app.NotificationManager
            val channel = android.app.NotificationChannel(
                "charter-warnings",
                "Time warnings",
                android.app.NotificationManager.IMPORTANCE_HIGH,
            ).apply { description = "Heads-up before screen time runs out" }
            nm.createNotificationChannel(channel)
            val text = org.forgesworn.charter.ui.WarnCopy.text(level, time, then)
            nm.notify(
                if (level == "one") 2002 else 2001,
                android.app.Notification.Builder(context, "charter-warnings")
                    .setContentTitle("Kintrinsic — time's almost up")
                    .setContentText(text)
                    .setSmallIcon(android.R.drawable.ic_lock_idle_alarm)
                    .setContentIntent(CharterService.openApp(context))
                    .setAutoCancel(true)
                    .build(),
            )
        }
    }

    companion object {
        private const val TAG = "WardenController"

        /** How often a warden that failed to initialise is tried again. */
        private const val INIT_RETRY_SECS = 30L

        /** Enumerating every installed package costs real time on a phone, so
         *  an open window's account refreshes on this cadence rather than every
         *  tick. A window that shuts is always accounted once more regardless. */
        private const val ACCOUNT_REFRESH_SECS = 30L

        /** How often the standing baseline is re-read and re-asserted (05-G2):
         *  the spec's "each slow tick". One restriction read per pass. */
        internal const val POSTURE_INTERVAL_SECS = 30L

        /** How often a pinned DNS filter whose tunnel is down is restarted. */
        private const val DNS_REDISPATCH_SECS = 30L

        /** The production wiring: DPM-backed ops + the real lock activity. */
        fun real(context: Context): WardenController {
            val dpm = Provisioning.dpm(context)
            val admin = Provisioning.adminComponent(context)
            val debuggable =
                (context.applicationInfo.flags and android.content.pm.ApplicationInfo.FLAG_DEBUGGABLE) != 0
            return WardenController(
                context = context,
                dpm = dpm,
                admin = admin,
                appGate = DpmAppGateOps(context, dpm, admin),
                restrictions = DpmRestrictionOps(dpm, admin, forceAllowDebugging = debuggable),
                usage = UsageStatsSource(context),
                install = DpmApkInstallOps(context),
                dnsFilter = VpnDnsFilterOps(context, dpm, admin),
                lock = ActivityLockController(context),
                warn = NotificationWarnNotifier(context),
                holdNotifier =
                    org.forgesworn.charter.enforce.NotificationHoldNotifier(context),
                holdMemory = org.forgesworn.charter.enforce.HoldMemoryStore(context),
                ruleMemory = org.forgesworn.charter.enforce.RuleMemoryStore(context),
                screenLock = org.forgesworn.charter.enforce.ScreenLockResetStep(
                    platform = org.forgesworn.charter.enforce.DpmScreenLockPlatform(context, dpm, admin),
                    tokens = org.forgesworn.charter.enforce.PrefsScreenLockTokenStore(context),
                    history = org.forgesworn.charter.enforce.FileScreenLockHistory.get(context),
                    core = org.forgesworn.charter.enforce.CoreScreenLock,
                    notice = org.forgesworn.charter.enforce.NotificationScreenLockNotice(context),
                    log = { Log.i(TAG, it) },
                ),
                activity = org.forgesworn.charter.enforce.ActivityWatcher(
                    log = org.forgesworn.charter.enforce.FileActivityLog.get(context),
                    memory = org.forgesworn.charter.enforce.PrefsActivityMemory(context),
                ),
            )
        }
    }
}

/** Launches / dismisses the real [LockActivity]. */
class ActivityLockController(private val context: Context) : WardenController.LockController {
    @Volatile private var shown = false
    @Volatile private var shownReason: String? = null

    override fun show(reason: String) {
        // Level-triggered against the activity's real life, not only the
        // latch (05-B9): a lock the system destroyed, or one whose launch was
        // quietly refused, is launched again on the next tick. A lock whose
        // REASON changed under it is re-delivered too (singleTask, so the live
        // shade gets onNewIntent and repaints): a shade raised for a failing
        // app gate once stayed headlined "Unlocked" for eleven minutes after
        // the allowed hours had closed, because it was never told.
        if (!lockLaunchWanted(shown, lockAlive, shownReason, reason)) return
        // Latch `shown` ONLY on a successful launch. If the start is suppressed
        // (background-activity-launch limits), leave it false so the next
        // level-triggered tick retries — the ward is never left suspended with
        // no lock UI (the review's latch bug).
        try {
            context.startActivity(lockIntent(reason))
            shown = true
            shownReason = reason
        } catch (t: Throwable) {
            shown = false
        }
    }

    /**
     * On a phone with its own screen lock, bring the shade back in front of an
     * app the ward opened from it (the Open row, Wi-Fi or Bluetooth), so waking
     * shows the shade over the keyguard and never lands inside that app. On the
     * screen-off edge it raises whatever is in front; on the tick, only when the
     * keyguard has locked over an app the shade opened (see [shadeRaiseWanted]).
     *
     * Leaves [show]'s latch alone: the same singleTask intent, so the live shade
     * is moved to the front and gets onNewIntent, and the app behind it is
     * stopped rather than destroyed. Never raised over a call: the ringing or
     * in-call screen must stay in front.
     */
    override fun raise(screenOff: Boolean) {
        val reason = shownReason
        if (!shown || reason == null) return
        val coveredAt = coveredSince
        // The common tick: nothing opened from the shade is in front of it.
        // No binder reads unless something is.
        if (!screenOff && coveredAt == 0L) return
        val km = context.getSystemService(android.app.KeyguardManager::class.java) ?: return
        val secure = runCatching { km.isDeviceSecure }.getOrDefault(false)
        if (!secure) return
        val keyguardLocked = runCatching { km.isKeyguardLocked }.getOrDefault(false)
        // A failed read counts as a call: a hidden Answer button is the worse mistake.
        val inCall = runCatching {
            (context.getSystemService(Context.TELECOM_SERVICE) as android.telecom.TelecomManager).isInCall
        }.getOrDefault(true)
        val coveredFor = if (coveredAt == 0L) null else android.os.SystemClock.elapsedRealtime() - coveredAt
        if (!shadeRaiseWanted(screenOff, secure, keyguardLocked, coveredFor, inCall)) return
        try {
            context.startActivity(lockIntent(reason))
            coveredSince = 0L
        } catch (t: Throwable) {
            // Left set, so the next tick tries again.
            Log.w("ActivityLockController", "could not raise the shade", t)
        }
    }

    private fun lockIntent(reason: String) = Intent(context, LockActivity::class.java).apply {
        addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_CLEAR_TOP)
        putExtra("reason", reason)
    }

    override fun hide() {
        shown = false
        shownReason = null
        // The lock activity observes HideLock via a broadcast and finishes.
        context.sendBroadcast(Intent(ACTION_HIDE_LOCK).setPackage(context.packageName))
    }

    companion object {
        const val ACTION_HIDE_LOCK = "org.forgesworn.charter.HIDE_LOCK"

        /** Whether a [LockActivity] instance exists right now: set in its
         *  onCreate, cleared in its onDestroy. Same process, so a plain flag. */
        @Volatile var lockAlive = false

        /** `elapsedRealtime` when an app the shade opened (Open row, Wi-Fi,
         *  Bluetooth) stopped the shade by covering it; 0 = nothing it opened is
         *  in front. Set in its onStop after such a launch, cleared in its
         *  onStart. Something it did not open (the emergency dialer from the
         *  bouncer, the in-call screen) never sets it, so the tick never raises
         *  the shade over those. */
        @Volatile var coveredSince = 0L
    }
}

/**
 * Whether [ActivityLockController.raise] brings the shade to the front, on a
 * device with a secure lock ([secure]) whose ward is locked:
 * - on the screen-off edge ([screenOff]), always: screen off re-locks, so
 *   waking shows the shade and never the app that was open;
 * - on the tick, only when the keyguard has locked over an app the shade
 *   opened that has covered it for at least [RAISE_GRACE_MS] ([coveredForMs];
 *   null = nothing it opened is in front). The grace keeps the tick off an app
 *   that is opening while the keyguard is still going away.
 * Never while [inCall]: the ringing or in-call screen stays in front.
 */
/** Drain the install queue only once the user has unlocked since boot, when
 *  credential-encrypted storage (where a staged update is copied and
 *  verified) is readable. Before then nothing is drained, so no attempt is
 *  counted: the core counts one as each directive is drained. */
internal fun <T> drainWhenUnlocked(userUnlocked: Boolean, drain: () -> List<T>): List<T> =
    if (userUnlocked) drain() else emptyList()

/** The platform's answer to "has the user unlocked since boot?". A call that
 *  fails reads as locked: the queue waits, and loses nothing by waiting. */
internal fun userUnlockedNow(context: Context): Boolean = runCatching {
    context.getSystemService(android.os.UserManager::class.java).isUserUnlocked
}.getOrDefault(false)

internal fun shadeRaiseWanted(
    screenOff: Boolean,
    secure: Boolean,
    keyguardLocked: Boolean,
    coveredForMs: Long?,
    inCall: Boolean,
): Boolean = secure && !inCall &&
    (screenOff || (keyguardLocked && coveredForMs != null && coveredForMs >= RAISE_GRACE_MS))

/** See [shadeRaiseWanted]. */
internal const val RAISE_GRACE_MS = 2_000L

/** The usage-access app-op, read from the platform (see [usageAccessHeld]). A
 *  read that throws is read as not held: the strict direction, since it only
 *  charges time. */
internal fun usageAccessHeldNow(context: Context): Boolean = runCatching {
    val appOps = context.getSystemService(Context.APP_OPS_SERVICE) as android.app.AppOpsManager
    val mode = appOps.unsafeCheckOpNoThrow(
        android.app.AppOpsManager.OPSTR_GET_USAGE_STATS,
        android.os.Process.myUid(),
        context.packageName,
    )
    usageAccessHeld(mode) {
        context.checkSelfPermission(android.Manifest.permission.PACKAGE_USAGE_STATS) ==
            android.content.pm.PackageManager.PERMISSION_GRANTED
    }
}.getOrDefault(false)

/**
 * Whether an app-op [mode] grants usage access. `MODE_DEFAULT` means "fall back
 * to the permission", so it is held exactly when [permissionGranted] says so
 * (asked only then).
 */
internal fun usageAccessHeld(mode: Int, permissionGranted: () -> Boolean): Boolean = when (mode) {
    android.app.AppOpsManager.MODE_ALLOWED -> true
    android.app.AppOpsManager.MODE_DEFAULT -> permissionGranted()
    else -> false
}

/** Whether [d] is the usage-access stand-in lock, whose way out is a setting. */
internal fun usageAccessLock(d: CharterCore.ChildDecision): Boolean =
    d.locked && d.reason == CharterCore.USAGE_ACCESS_REASON

/**
 * Whether the baseline must be cleared this tick: no charter to apply it for
 * ([apply] false), and not yet verified clear since the last time one was
 * ([cleared], false at process start). Not keyed on what this process applied:
 * Device Owner restrictions outlive the process, so a release the process
 * died in must still be cleaned up, and a refused clear is retried.
 */
internal fun baselineClearDue(apply: Boolean, cleared: Boolean): Boolean = !apply && !cleared

/**
 * The Device Owner baseline: applied in full when a charter first appears,
 * then its standing part re-read and re-asserted every
 * [WardenController.POSTURE_INTERVAL_SECS] for as long as the charter exists
 * (05-G2, the spec's `posture()`), and cleared against the platform's real
 * state when there is none.
 *
 * The clear runs after the tick has set the install lock, so it leaves the
 * install-lock keys alone whenever that lock is wanted: a paired phone with no
 * charter, or in Observe, keeps it.
 */
internal class BaselineSync(
    private val restrictions: RestrictionOps,
    private val log: (error: Boolean, message: String) -> Unit,
) {
    private var applied = false
    /** Verified clear since the baseline last applied; false at start, so the
     *  first uncharted tick reconciles (see [baselineClearDue]). */
    private var cleared = false
    /** When the standing baseline was last re-read, unix secs. */
    private var lastPostureAt = 0L

    /** [held]: the core could not read its store this tick, so an unconfigured
     *  answer is a guess and nothing is cleared on it. */
    fun sync(apply: Boolean, installLock: Boolean, nowUnix: Long, held: Boolean = false) {
        if (apply && !applied) {
            // Latched before the call on purpose: a partial apply must still
            // be cleared if the charter goes away, and the keys that failed
            // are retried by the posture pass below.
            applied = true
            lastPostureAt = nowUnix
            val report = restrictions.applyBaseline()
            if (report.failed.isNotEmpty()) {
                log(true, "baseline: the platform refused ${report.failed}; retrying on the posture cadence")
            }
        } else if (apply && postureDue(nowUnix, lastPostureAt, WardenController.POSTURE_INTERVAL_SECS)) {
            lastPostureAt = nowUnix
            val report = restrictions.reassertPosture()
            if (report.reasserted.isNotEmpty()) log(true, "posture drift: re-asserted ${report.reasserted}")
            if (report.failed.isNotEmpty()) log(true, "posture: the platform refused ${report.failed}")
        } else if (!held && baselineClearDue(apply, cleared)) {
            // Against the real state, not [applied]: a process that died
            // mid-release left restrictions this one never applied.
            val report = restrictions.clearBaseline(keepInstallLock = installLock)
            applied = false
            cleared = report.failed.isEmpty()
            if (report.reasserted.isNotEmpty()) log(false, "baseline cleared: ${report.reasserted}")
            if (!cleared) log(true, "baseline: the platform refused to clear ${report.failed}; retrying each tick")
        }
        if (apply) cleared = false
    }
}

/**
 * Whether the while-locked restrictions should hold: exactly when the lock
 * surface is up, which is only ever in Enforce. [degraded] is the stand-in lock
 * for a failing app gate; it puts up the same shade with the same row.
 */
internal fun lockedRestrictionsWanted(
    mode: CharterCore.Mode,
    locked: Boolean,
    degraded: Boolean,
): Boolean = mode == CharterCore.Mode.ENFORCE && (locked || degraded)

/** The core's reason for an unlocked decision while a full-scope emergency
 *  unlock is open. */
internal const val BREAK_GLASS_REASON = "breakglass"

/**
 * Whether the stand-in lock for a failing app gate goes up this tick: while the
 * gate has been failing long enough ([gateFailing]), unless the core has lifted
 * the lock for an open full-scope emergency unlock. The emergency unlock
 * outranks every lock, the stand-in included, and its restrictions with it.
 */
internal fun standInLockWanted(gateFailing: Boolean, locked: Boolean, reason: String): Boolean =
    gateFailing && !(!locked && reason == BREAK_GLASS_REASON)

/**
 * Whether [ActivityLockController.show] must (re)launch the shade: it was never
 * launched, its activity has died (05-B9), or the lock's reason has changed
 * since it was launched, so the shade's copy and its self-dismiss rule follow
 * the lock actually in force.
 */
internal fun lockLaunchWanted(shown: Boolean, alive: Boolean, shownReason: String?, reason: String): Boolean =
    !(shown && alive && shownReason == reason)

/**
 * Whether the install lock must be up (F2). [pairing] is null when the pairing
 * answer could not be had at all (an error reply or a throw): that is held as
 * paired, like a record that exists but will not read, because releasing a
 * device is never the answer to a read failure. Only a readable "unpaired"
 * stands it down, and a guardian's open maintenance window.
 */
internal fun installLockWanted(pairing: CharterCore.PairingState?, maintenanceOpen: Boolean): Boolean =
    (pairing?.paired ?: true) && !maintenanceOpen

/**
 * Whether the debugging step treats the device as paired: the same rule as
 * [installLockWanted]. A pairing answer that could not be had at all (null: an
 * error reply, a throw, a failed init, a refused `.so`) or a record that will
 * not read counts as paired; only a readable "unpaired" does not.
 */
internal fun debuggingPaired(pairing: CharterCore.PairingState?): Boolean =
    pairing == null || pairing.paired || pairing.pairingUnreadable

/**
 * What the debugging step writes this tick: true = clear
 * DISALLOW_DEBUGGING_FEATURES (allowed), false = set it (blocked), null =
 * write nothing. [until] is [CharterCore.debuggingUntil].
 *
 * A known-unpaired device is cleared: a released phone keeps no Kintrinsic
 * restriction. A paired one follows the clause, any negative answer blocks,
 * except [CharterCore.DEBUGGING_HOLD], the store that would not read: setting
 * the restriction turns adb off and clearing it does not turn it back on, so
 * blocking on a transient error would end an opened window for good.
 */
internal fun debuggingWrite(pairing: CharterCore.PairingState?, until: Long): Boolean? = when {
    !debuggingPaired(pairing) -> true
    until == CharterCore.DEBUGGING_HOLD -> null
    else -> until >= 0
}
