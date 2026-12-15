package org.forgesworn.charter.enforce

import android.app.admin.DevicePolicyManager
import android.content.ComponentName
import android.content.Context
import android.content.pm.PackageManager
import android.os.UserManager
import android.util.Log

/**
 * The Android enforce half (port-spec §3.5). Each capability is an interface
 * with a DevicePolicyManager-backed impl and a fake for JVM tests — the
 * mock/real discipline carried to Kotlin.
 */

/** Suspend/unsuspend the ward's app surface — the budget/schedule enactor +
 *  the standing per-app policy (D3). */
interface AppGateOps {
    /**
     * Level-triggered reconcile (I12). The suspend set is the UNION of every
     * source: when [locked] (time's up / outside hours) the whole launchable
     * surface except the deny-list; PLUS the standing per-app policy's set (a
     * blocklist's blocked apps, or everything outside an allowlist); PLUS the
     * schedule-driven per-app [ruleSuspensions] (apps the `appRules` clause
     * blocks right now); PLUS the named-times [bucketSuspensions] (apps whose
     * OWN bucket allowance is spent — this closes just that bucket, never the
     * whole device). [alwaysAvailable] is the one dimension that goes the
     * OTHER way — it is subtracted from the lock posture, not unioned in, for
     * the packages the family agreed may survive the lock. A package suspended
     * by ANY source stays suspended; only packages in NONE are unsuspended —
     * so the sources never fight. Everything is best-effort over the live
     * launchable surface. Returns packages that could not be changed (never
     * fatal).
     *
     * [suspendOnly] is the degraded form (F1): some per-app input could not be
     * read this tick, so the set is only ADDED to — whatever is suspended
     * stays suspended until every input reads again.
     */
    fun reconcile(
        locked: Boolean,
        appPolicy: org.forgesworn.charter.native.CharterCore.AppPolicy?,
        ruleSuspensions: Set<String> = emptySet(),
        listeningExempt: Set<String> = emptySet(),
        bucketSuspensions: Set<String> = emptySet(),
        alwaysAvailable: Set<String> = emptySet(),
        suspendOnly: Boolean = false,
    ): List<String>
    fun isSuspended(pkg: String): Boolean

    /** Apps a guardian rule names that the last [reconcile] could not suspend
     *  (a third-party Home with no system launcher to stand in), for STATUS. */
    fun unenforceableApps(): Set<String> = emptySet()

    /** Take down our Home pin, if any, for a release whatever the mode: the
     *  app it stood in for is unsuspended first. Never throws. */
    fun releaseHome() {}

    /**
     * Level-triggered "remove from device" (2026-08-27). [desired] is the set
     * that must be HIDDEN right now — gone from the launcher, the drawer and
     * Settings as if uninstalled ([android.app.admin.DevicePolicyManager.setApplicationHidden]).
     * Every package the warden hid that is NOT in [desired] is unhidden, so a
     * guardian dropping a name from the clause puts the app back.
     *
     * Its own dimension, deliberately NOT unioned into [reconcile]: hiding is a
     * standing tidy of the device, not a time-of-day posture. It survives a
     * pause, an unlock and an always-available exemption, because none of those
     * are answers to "should this app be on this phone at all?".
     *
     * Idempotent and difference-only: a tick where nothing moved must make no
     * binder calls at all (the [syncOnChange] discipline). Returns the packages
     * it could not change (never fatal).
     */
    fun reconcileHidden(desired: Set<String>): List<String>
}

/**
 * The set of launchable packages to suspend, the UNION of every source
 * (level-triggered, I12): the whole-device [locked] surface, the standing
 * per-app [appPolicy] posture (blocklist's blocked apps, or everything outside
 * an allowlist), the schedule-driven per-app [ruleSuspensions], and the
 * named-times [bucketSuspensions] (apps whose own bucket allowance is spent —
 * this closes just that bucket, never the whole device). A package asked for
 * by ANY source is in the set; only packages in NONE fall out (and get
 * unsuspended).
 *
 * Exemptions ([listeningExempt], [alwaysAvailable]) are subtracted from the
 * LOCK posture only, never from the standing policy or the per-app rules: they
 * are permission to survive a lock, never permission to dodge a block a
 * guardian set outright. An app blocked in the Apps clause stays blocked
 * whether it is making a noise or named as always available.
 *
 * Pure set logic — the JVM-testable seam the DPM reconcile applies.
 */
fun appSuspendSet(
    launchable: Collection<String>,
    locked: Boolean,
    appPolicy: org.forgesworn.charter.native.CharterCore.AppPolicy?,
    ruleSuspensions: Set<String>,
    listeningExempt: Set<String> = emptySet(),
    bucketSuspensions: Set<String> = emptySet(),
    alwaysAvailable: Set<String> = emptySet(),
): Set<String> {
    // The STANDING posture — what the guardian's app policy says regardless of
    // the clock. Kept separate from the lock posture below because exemptions
    // may never touch it.
    val standing: Set<String> = when {
        appPolicy == null -> emptySet()
        appPolicy.posture == "allowlist" -> launchable.toSet() - appPolicy.allowed.toSet()
        else -> appPolicy.blocked.toSet()
    }
    // The LOCK posture — the whole surface, and the only thing an exemption may
    // ever be subtracted from. Both exemptions are permission to survive a
    // LOCK: a story the family agreed may finish (`listening`, gated on audio
    // actually sounding), and an app they agreed is open at any hour
    // (`alwaysavailable`, gated on the lock reason, resolved by the caller).
    //
    // Subtracting from the lock posture ALONE is the fix for the hole this
    // function always claimed to close but did not: `union - listeningExempt`
    // also cancelled a standing blocklist, so an app the guardian blocked
    // outright came back at the lock if it was making a noise.
    val lockPosture: Set<String> =
        if (locked) launchable.toSet() - listeningExempt - alwaysAvailable else emptySet()
    // Union: a package suspended by the lock, the standing policy, a per-app
    // rule, OR its named-times bucket stays suspended — the dimensions never
    // cancel each other out.
    return lockPosture + standing + ruleSuspensions + bucketSuspensions
}

/**
 * The packages to HIDE — the `apps` clause's "remove from device" list,
 * narrowed to what this phone actually has and widened by nothing.
 *
 * Origin (2026-08-27): a ward's Samsung tablet arrived carrying a screenful of
 * OEM bloatware nobody in the family wanted, and since 0.6.9 locks USB
 * debugging by design there is no cable path to sweep it off — the tidy has to
 * come down the charter or not at all. Suspending those apps was the wrong
 * shape: a suspended app still sits in the drawer wearing a grey badge,
 * advertising itself and inviting a tap that goes nowhere.
 *
 * Deliberately unlike [appSuspendSet]: this reads NOTHING but
 * [org.forgesworn.charter.native.CharterCore.AppPolicy.hidden]. Not the
 * posture, not `blocked`, not `allowed`, not the lock, not a bucket — hiding
 * is a standing statement about which apps belong on the device, so no clock
 * and no exemption may move it. A pause lifts BLOCKING and leaves this exactly
 * where it stands (the pure logic here cannot even see a pause; see the call
 * site in `WardenController` for the contract that keeps it that way).
 *
 * Two narrowings, both non-negotiable:
 *  - `∩ installed` — a named package the phone never had is silently ignored,
 *    so a guardian pasting a list of bloatware package names that only half
 *    matches this model does not produce a tick of failure spam forever.
 *  - `− deny` — [denyListPackages] may NEVER be hidden. Hiding the launcher,
 *    the IME, Settings, the dialer or Kintrinsic itself would strand the ward on
 *    a phone she cannot use or call out of, and unlike a suspension there is no
 *    grey badge to explain it. The clause is not permitted to brick the device.
 *
 * Empty when there is no policy at all — nothing hidden, everything the warden
 * previously hid comes back.
 *
 * Pure set logic — the JVM-testable seam [AppGateOps.reconcileHidden] applies.
 */
fun appHideSet(
    policy: org.forgesworn.charter.native.CharterCore.AppPolicy?,
    installed: Collection<String>,
    deny: Set<String>,
): Set<String> {
    if (policy == null) return emptySet()
    return policy.hidden.toSet().intersect(installed.toSet()) - deny
}

/**
 * The LockTask allowlist as pure set logic: Kintrinsic, the phone stack, the
 * settings app that serves the shade's Wi-Fi and Bluetooth buttons, and the
 * live always-available set, deduped and order-stable. The JVM-testable seam
 * behind [org.forgesworn.charter.service.WardenController.lockTaskPackages].
 */
fun lockTaskAllowlist(
    self: String,
    dialers: List<String>,
    alwaysAvailable: Set<String>,
    connections: List<String> = emptyList(),
    usageAccessPage: List<String> = emptyList(),
): List<String> = (listOf(self) + dialers + connections + usageAccessPage + alwaysAvailable.sorted()).distinct()

/**
 * The device owner's LockTask features with [DevicePolicyManager.LOCK_TASK_FEATURE_KEYGUARD]
 * added and every other bit kept exactly as found. The JVM-testable seam behind
 * [org.forgesworn.charter.service.WardenController.syncLockTaskFeatures].
 *
 * Without the keyguard bit, the platform disables the keyguard for as long as the
 * shade holds LockTask, even when the phone has a PIN: anyone who picked up a
 * locked-out phone could open the Open-row apps, the dialer and Settings with no
 * credential. With it, the phone's own lock stays, and the shade shows over it.
 *
 * Only this bit is added. NOTIFICATIONS, HOME and OVERVIEW would open quick
 * settings, a launcher and recents to a locked-out ward, so they are never set
 * here; whatever the platform default was (GLOBAL_ACTIONS) is left alone.
 */
fun lockTaskFeaturesWithKeyguard(current: Int): Int =
    current or DevicePolicyManager.LOCK_TASK_FEATURE_KEYGUARD

/**
 * Keeps only the packages that are part of the device's system image. Fail
 * closed: a package whose flags cannot be read (null, or a throw) is dropped.
 *
 * Anything chosen by the ward, or that a store app can claim by declaring an
 * intent filter, must pass this before it goes near the lock: LockTask allows
 * by package, so whatever is on the allowlist can open freely over the lock.
 */
internal fun systemPackagesOnly(packages: List<String>, appFlags: (String) -> Int?): List<String> =
    packages.filter { pkg ->
        val flags = runCatching { appFlags(pkg) }.getOrNull()
        flags != null && flags and android.content.pm.ApplicationInfo.FLAG_SYSTEM != 0
    }

/** [systemPackagesOnly]'s flag reader for this device. A package that cannot be
 *  found throws, and the filter treats that as unreadable. */
internal fun appFlagsOf(context: Context): (String) -> Int? {
    val pm = context.packageManager
    return { pkg -> pm.getApplicationInfo(pkg, 0).flags }
}

/**
 * The restrictions that hold only while the ward is locked. Settings stays
 * reachable from the shade's Wi-Fi and Bluetooth row, so these close the pages
 * that would otherwise undo the lock: adding or removing accounts; force-stopping,
 * disabling or clearing apps; changing default apps.
 *
 * Never in [BASELINE_RESTRICTIONS]: during allowed hours Settings behaves as it
 * always has. `DISALLOW_CONFIG_DEFAULT_APPS` arrived in API 34, which is this
 * app's minSdk, so it needs no version check.
 *
 * None of them gets in the way of this app. A Device Owner's
 * `setPackagesSuspended` runs as the system and is not gated on
 * `DISALLOW_APPS_CONTROL`, and setting that restriction only strips suspensions
 * made by other apps, not the admin's. The app does not use `AccountManager`.
 */
internal val LOCKED_RESTRICTIONS = listOf(
    UserManager.DISALLOW_MODIFY_ACCOUNTS,
    UserManager.DISALLOW_APPS_CONTROL,
    UserManager.DISALLOW_CONFIG_DEFAULT_APPS,
)

/** Every locked restriction at [locked]: on while locked, off otherwise. The
 *  usage-access lock ([usageAccessLock]) leaves DISALLOW_APPS_CONTROL off, so
 *  the setting it sends the ward to can be switched back on. */
internal fun lockedRestrictionTargets(
    locked: Boolean,
    usageAccessLock: Boolean = false,
): List<Pair<String, Boolean>> =
    LOCKED_RESTRICTIONS.map {
        it to (locked && !(usageAccessLock && it == UserManager.DISALLOW_APPS_CONTROL))
    }

/**
 * Whether the platform really has every locked restriction in force, which is
 * what the shade's Wi-Fi and Bluetooth row is gated on. An unreadable state
 * (null) is not in force.
 */
internal fun lockedRestrictionsInForce(isSet: ((String) -> Boolean)?): Boolean =
    isSet != null && LOCKED_RESTRICTIONS.all(isSet)

/** [lockedRestrictionsInForce], read from the platform. Fails closed when the
 *  read fails, including on a device where this app is not Device Owner. */
internal fun lockedRestrictionsInForce(dpm: DevicePolicyManager, admin: ComponentName): Boolean {
    val current = runCatching { dpm.getUserRestrictions(admin) }.getOrNull()
    return lockedRestrictionsInForce(current?.let { b -> { k: String -> b.getBoolean(k, false) } })
}

/**
 * Brings the restrictions to [desired], writing only the difference, one key at
 * a time: a key the platform refuses is reported and does not stop the rest.
 * Nothing is remembered between passes. Each one compares against the real
 * state, so a failed write is simply still different next tick and is retried.
 */
internal fun pushRestrictions(
    desired: List<Pair<String, Boolean>>,
    isSet: ((String) -> Boolean)?,
    write: (String, Boolean) -> Unit,
): PostureReport {
    val done = mutableListOf<String>()
    val failed = mutableListOf<String>()
    for ((key, on) in restrictionWrites(desired, isSet)) {
        runCatching { write(key, on) }
            .onSuccess { done += key }
            .onFailure { failed += key }
    }
    return PostureReport(done, failed)
}

/**
 * The level-triggered compare-then-push idiom, as pure logic: skip [push]
 * entirely when [next] equals [lastPushed] (the discipline
 * [DpmRestrictionOps.applyTetherMode] and
 * [org.forgesworn.charter.service.WardenController.syncLockTaskPackages] both
 * follow, after a phone once logged ~68 redundant restriction changes a
 * minute, 2026-07-26); otherwise call [push] and cache [next] ONLY if it
 * reports success. A failed push must leave the cache at [lastPushed]
 * UNCHANGED — record it as pushed anyway and a transient failure (a
 * SecurityException before Device Owner status settles, an
 * IllegalArgumentException for an uninstalled package, a binder hiccup) is
 * silently never retried, because the next tick's [next] would be identical
 * to what the cache already claims succeeded.
 *
 * The JVM-testable seam behind a DPM-calling `syncX` method: [push] is a
 * plain lambda, so no `Context`/`DevicePolicyManager` is needed to exercise
 * the retry-on-failure behavior.
 */
fun <T> syncOnChange(next: T, lastPushed: T?, push: (T) -> Boolean): T? =
    if (next == lastPushed) lastPushed else if (push(next)) next else lastPushed

/**
 * The `connections` posture as restriction targets plus the minimum Wi-Fi
 * security level (a DPM policy, not a user restriction).
 *
 * - Wi-Fi `saved`: `DISALLOW_ADD_WIFI_CONFIG` — the toggle and every network
 *   already saved keep working; no new network can be added.
 * - Wi-Fi `secured`: new networks allowed, but the minimum security level is
 *   `WIFI_SECURITY_PERSONAL`, so open ("free") networks are refused.
 * - Bluetooth `paired`: `DISALLOW_CONFIG_BLUETOOTH` — no pairing new devices;
 *   paired headphones still reconnect.
 * - `any` clears the lot.
 *
 * Anything unrecognised is the careful tier (`saved` / `paired`), matching the
 * core. The `saved` tier deliberately leaves the security level OPEN: raising
 * it would drop the ward off an open network they already rely on at home.
 */
internal data class ConnectionsTargets(
    val restrictions: List<Pair<String, Boolean>>,
    val minWifiSecurity: Int,
)

internal fun connectionsTargets(wifi: String, bluetooth: String): ConnectionsTargets {
    val tier = if (wifi == "secured" || wifi == "any") wifi else "saved"
    return ConnectionsTargets(
        restrictions = listOf(
            UserManager.DISALLOW_ADD_WIFI_CONFIG to (tier == "saved"),
            UserManager.DISALLOW_CONFIG_BLUETOOTH to (bluetooth != "any"),
        ),
        minWifiSecurity = if (tier == "secured") {
            android.app.admin.DevicePolicyManager.WIFI_SECURITY_PERSONAL
        } else {
            android.app.admin.DevicePolicyManager.WIFI_SECURITY_OPEN
        },
    )
}

/** Own the install-lockdown + anti-tamper restrictions (port-spec §3.4). */
interface RestrictionOps {
    /**
     * Apply the whole baseline restriction set — only once a charter exists
     * (I17). Every restriction is attempted on its own: one the platform
     * refuses no longer stops the ones after it being set (05-B1/05-G2).
     */
    fun applyBaseline(): PostureReport

    /**
     * The spec's `posture()` check (05-G2): re-read the standing part of the
     * baseline and put back anything that is missing. Level-triggered and
     * cheap (one read, writes only on a difference), so the warden calls it
     * on a slow cadence for as long as a charter exists. Leaves alone the
     * restrictions another level-triggered path owns: the install lock (a
     * guardian's maintenance window stands it down) and the tethering config
     * (a tethering grant lifts it).
     */
    fun reassertPosture(): PostureReport

    /**
     * Set ONLY the install lock, level-triggered every tick and independent of
     * the one-shot baseline — so a guardian's maintenance window can stand it
     * down and, just as importantly, so it comes back the moment the window
     * shuts (including across a reboot, since it is re-derived each tick).
     *
     * "The install lock" is both install restrictions together; see the
     * implementation for why one of them is not enough.
     */
    fun setInstallLock(locked: Boolean)

    /**
     * Clear every Kintrinsic restriction ([RESTRICTIONS_CLEARED_ON_RELEASE])
     * against the platform's REAL state, not a remembered flag: Device Owner
     * policy outlives the process, so a release that the process died in the
     * middle of must still be cleaned up by the next one. Each key is cleared
     * on its own, only where it is set (all of them when the state will not
     * read); the report's `failed` is what the platform refused, to retry.
     * With [keepInstallLock] the install-lock keys are left as they are: the
     * tick has already set them, and a paired phone keeps them.
     */
    fun clearBaseline(keepInstallLock: Boolean = false): PostureReport
    fun isRestrictionActive(key: String): Boolean

    /**
     * Level-triggered tethering posture ("blocked" | "raw" | "filtered"),
     * re-asserted each tick like the app-gate reconcile. "blocked" locks all
     * tethering config (re-applying it auto-kills a live hotspot — OS
     * behavior); "raw" frees it for the granted window; "filtered" frees
     * config but locks the SYSTEM Wi-Fi hotspot, leaving only Kintrinsic's own
     * local-only AP legal. Anything unrecognized is treated as "blocked".
     */
    fun applyTetherMode(mode: String)

    /**
     * Level-triggered adb posture (the `debugging` clause), re-asserted each
     * tick. `false` sets `DISALLOW_DEBUGGING_FEATURES`, which makes the
     * platform turn adb off; `true` clears it, which does NOT turn adb back
     * on (the ward device's user does that in Developer options).
     */
    fun applyDebugging(allowed: Boolean)

    /**
     * Level-triggered Wi-Fi / Bluetooth posture (the `connections` clause),
     * re-asserted each tick. Never touches the radios' on/off switches — only
     * what the ward may JOIN: see [connectionsTargets].
     */
    fun applyConnections(wifi: String, bluetooth: String)

    /**
     * Level-triggered [LOCKED_RESTRICTIONS]: on while the ward is locked in
     * Enforce, off otherwise. The report names any key the platform refused.
     */
    fun applyLockedRestrictions(locked: Boolean, usageAccessLock: Boolean = false): PostureReport
}

/**
 * What one baseline pass did: the restrictions it had to (re)set because they
 * were not in force, and the ones the platform refused. On a re-assertion a
 * non-empty [reasserted] is drift — something took a restriction away.
 */
data class PostureReport(
    val reasserted: List<String> = emptyList(),
    val failed: List<String> = emptyList(),
)

/**
 * The writes that bring the user restrictions to [desired], in [desired]'s
 * order (the order is load-bearing for tethering; see
 * [DpmRestrictionOps.applyTetherMode]). [isSet] reads the current state; null
 * means the state could not be read, and then every restriction is written,
 * because an unread state is never assumed to be right (fail-closed). Writes
 * happen only on a difference, so a level-triggered caller costs one read a
 * pass rather than a binder write per restriction.
 */
internal fun restrictionWrites(
    desired: List<Pair<String, Boolean>>,
    isSet: ((String) -> Boolean)?,
): List<Pair<String, Boolean>> =
    desired.filter { (key, on) -> isSet == null || isSet(key) != on }

/**
 * The tethering posture as ordered restriction targets. "filtered" locks the
 * system Wi-Fi hotspot BEFORE freeing the config, and "blocked" locks config
 * before freeing the hotspot key, so there is never a moment where both are
 * clear and raw system tethering is legal. Anything unrecognised is "blocked".
 */
internal fun tetherTargets(mode: String): List<Pair<String, Boolean>> = when (mode) {
    "raw" -> listOf(
        UserManager.DISALLOW_CONFIG_TETHERING to false,
        UserManager.DISALLOW_WIFI_TETHERING to false,
    )
    "filtered" -> listOf(
        UserManager.DISALLOW_WIFI_TETHERING to true,
        UserManager.DISALLOW_CONFIG_TETHERING to false,
    )
    else -> listOf(
        UserManager.DISALLOW_CONFIG_TETHERING to true,
        UserManager.DISALLOW_WIFI_TETHERING to false,
    )
}

/** The budget loop's input: foreground package + screen interactivity. */
interface UsageSource {
    fun foregroundPackage(): String?
    fun screenInteractive(): Boolean

    /** Every package with a visible activity, the foreground one included:
     *  picture-in-picture and split screen show more than one. Read after
     *  [foregroundPackage], from the same events. */
    fun visiblePackages(): List<String> = emptyList()

    /** Forget the visible set; the next read rebuilds it from a long look
     *  back, so an app already open is still seen. */
    fun resetVisible() {}
}

/**
 * Which activities are visible, from the platform's usage events: resumed, or
 * paused but not yet stopped (a picture-in-picture window is paused and still
 * showing). Fed incrementally, so an activity resumed long before the last
 * query is still known. Not thread-safe: one reader.
 */
internal class VisibleActivities {
    private val state = LinkedHashMap<String, Pair<String, Int>>()

    /** One event, in order: [type] is a `UsageEvents.Event` type. */
    fun feed(type: Int, pkg: String, cls: String?) {
        val key = "$pkg/${cls.orEmpty()}"
        when (type) {
            android.app.usage.UsageEvents.Event.ACTIVITY_RESUMED,
            android.app.usage.UsageEvents.Event.ACTIVITY_PAUSED,
            -> {
                state.remove(key)
                state[key] = pkg to type
            }
            android.app.usage.UsageEvents.Event.ACTIVITY_STOPPED,
            ACTIVITY_DESTROYED,
            -> state.remove(key)
            // Nothing outlives a restart of the phone.
            android.app.usage.UsageEvents.Event.DEVICE_SHUTDOWN,
            android.app.usage.UsageEvents.Event.DEVICE_STARTUP,
            -> state.clear()
        }
    }

    fun clear() = state.clear()

    /** The visible packages, the latest resumed first. */
    fun packages(): List<String> =
        state.values.reversed().sortedByDescending { it.second == android.app.usage.UsageEvents.Event.ACTIVITY_RESUMED }
            .map { it.first }.distinct()

    private companion object {
        /** `UsageEvents.Event.ACTIVITY_DESTROYED`, a system-API constant. */
        const val ACTIVITY_DESTROYED = 24
    }
}

/**
 * Feeds [VisibleActivities] from repeated usage-event queries. The platform
 * stores an event after stamping it, so one stamped just before a query can
 * land after it: each read goes back [OVERLAP_MS] over the last, and an event
 * already fed (same stamp, type, package and class) is not fed twice. Not
 * thread-safe: one reader.
 */
internal class VisibleUsageReader {
    data class Row(val timeStamp: Long, val type: Int, val pkg: String, val cls: String?)

    private val visible = VisibleActivities()

    /** Where the last read ended (ms); 0 before the first, or after a reset. */
    private var queriedTo = 0L

    /** Rows fed whose stamp the next read may cover again. */
    private val seen = HashSet<Row>()

    /**
     * Read the events up to [now] through [query] (from, to) and feed the new
     * ones. Returns the latest package resumed in the last [LOOKBACK_MS], if
     * any. A query that throws resets the set and rethrows.
     */
    fun read(now: Long, query: (Long, Long) -> List<Row>): String? {
        val from = if (queriedTo == 0L) now - VISIBLE_LOOKBACK_MS else minOf(queriedTo - OVERLAP_MS, now - LOOKBACK_MS)
        val rows = try {
            query(from, now)
        } catch (t: Throwable) {
            reset()
            throw t
        }
        var latest: String? = null
        for (r in rows) {
            if (seen.add(r)) visible.feed(r.type, r.pkg, r.cls)
            if (r.type == android.app.usage.UsageEvents.Event.ACTIVITY_RESUMED && r.timeStamp >= now - LOOKBACK_MS) {
                latest = r.pkg
            }
        }
        seen.removeAll { it.timeStamp < now - OVERLAP_MS }
        queriedTo = now
        return latest
    }

    fun packages(): List<String> = visible.packages()

    fun reset() {
        visible.clear()
        seen.clear()
        queriedTo = 0L
    }

    companion object {
        /** How far back the latest resume is looked for. */
        const val LOOKBACK_MS = 10_000L

        /** How far each read goes back over the last. */
        const val OVERLAP_MS = 10_000L

        /** The first look back for visible activities, and after a reset. */
        const val VISIBLE_LOOKBACK_MS = 6 * 60 * 60_000L
    }
}

/**
 * Whether the visible set should be dropped and rebuilt this tick: on the way
 * into usage access or the screen being off, and on the way back out, so an
 * app opened while it was off (picture-in-picture, split screen) is seen from
 * the long look back. [wasOk] is whether both were on at the last tick; a
 * tick that stays on, or stays off, keeps the set.
 */
internal fun visibleResetWanted(usageAccess: Boolean, screenOn: Boolean, wasOk: Boolean): Boolean =
    (usageAccess && screenOn) != wasOk

/**
 * The packages Kintrinsic must NEVER suspend — suspending them would break the
 * lock experience or trap the ward (I23; is_valid_freeze_target analog).
 */
fun denyListPackages(context: Context): Set<String> {
    val pm = context.packageManager
    // The current default launcher and every system one are load-bearing:
    // never hidden, whatever the clause says.
    return baseDenyList(context) + listOfNotNull(resolveDefaultLauncher(pm)) +
        homeLaunchers(pm).filter { it.system }.map { it.pkg }
}

/** The fixed part of [denyListPackages]: Kintrinsic, the phone stack, the
 *  settings app and the keyboard. Home is decided per tick ([homePlan]). */
internal fun baseDenyList(context: Context): Set<String> = setOf(
    context.packageName, // never suspend ourselves / the lock UI
    "com.android.settings",
    "com.android.systemui",
    "com.android.phone",
    "com.android.dialer",
    "com.android.emergency",
    "com.android.inputmethod.latin",
)

/** The package Home resolves to now, or null when none is chosen (the
 *  platform's chooser answers as `android`). */
private fun resolveDefaultLauncher(pm: PackageManager): String? {
    val intent = android.content.Intent(android.content.Intent.ACTION_MAIN).apply {
        addCategory(android.content.Intent.CATEGORY_HOME)
    }
    return pm.resolveActivity(intent, PackageManager.MATCH_DEFAULT_ONLY)
        ?.activityInfo?.packageName?.takeIf { it != "android" }
}

/** One installed, enabled Home activity. */
internal data class HomeLauncher(
    val pkg: String,
    val activity: String,
    val system: Boolean,
    val suspended: Boolean,
)

/**
 * Every installed, enabled Home activity, highest priority first. Settings'
 * boot-time FallbackHome and the platform's chooser are not launchers.
 */
private fun homeLaunchers(pm: PackageManager): List<HomeLauncher> {
    val intent = android.content.Intent(android.content.Intent.ACTION_MAIN).apply {
        addCategory(android.content.Intent.CATEGORY_HOME)
    }
    return runCatching { pm.queryIntentActivities(intent, 0) }.getOrDefault(emptyList())
        .sortedByDescending { it.priority }
        .mapNotNull { ri ->
            val ai = ri.activityInfo ?: return@mapNotNull null
            val app = ai.applicationInfo ?: return@mapNotNull null
            if (ai.packageName in NOT_LAUNCHERS || !app.enabled || !ai.enabled) return@mapNotNull null
            val flags = app.flags
            HomeLauncher(
                pkg = ai.packageName,
                activity = ai.name,
                system = flags and android.content.pm.ApplicationInfo.FLAG_SYSTEM != 0,
                suspended = flags and android.content.pm.ApplicationInfo.FLAG_SUSPENDED != 0,
            )
        }
}

private val NOT_LAUNCHERS = setOf("android", "com.android.settings")

/** Enumerate launchable packages in this user (live, never a stale list, I23). */
fun launchablePackages(context: Context): List<String> = launchableSuspension(context).keys.toList()

/**
 * Launchable packages in this user, in query order, each with whether the
 * platform reports it suspended right now. Read from the same launcher query
 * ([android.content.pm.ApplicationInfo.FLAG_SUSPENDED]), so knowing costs no
 * extra calls. A package whose flags are missing reads as not suspended, which
 * only ever makes [suspendWrites] write more, never less.
 */
fun launchableSuspension(context: Context): Map<String, Boolean> {
    val pm = context.packageManager
    val intent = android.content.Intent(android.content.Intent.ACTION_MAIN).apply {
        addCategory(android.content.Intent.CATEGORY_LAUNCHER)
    }
    val out = LinkedHashMap<String, Boolean>()
    for (ri in pm.queryIntentActivities(intent, 0)) {
        val ai = ri.activityInfo ?: continue
        val flags = ai.applicationInfo?.flags ?: 0
        val suspended = flags and android.content.pm.ApplicationInfo.FLAG_SUSPENDED != 0
        out[ai.packageName] = (out[ai.packageName] ?: false) || suspended
    }
    return out
}

/**
 * The packages a reconcile must actually suspend: the ones in [suspendSet] the
 * platform does not already report as suspended ([alreadySuspended]).
 *
 * Suspending an app that is already suspended with the same parameters is not
 * a free no-op. The platform keeps its old behaviour of announcing it as a
 * change anyway (`ACTION_PACKAGES_SUSPENDED` to the launcher and every other
 * listener), so a locked phone that re-suspended its whole app list on every
 * tick woke the launcher once a minute all night with the screen off, and
 * every two seconds with it on. The difference discipline of
 * [restrictionWrites] and [syncOnChange], applied to the heaviest call the
 * tick makes. Unsuspending is left as it was: lifting a suspension that is not
 * there announces nothing, and it is the half that must never be skipped.
 */
internal fun suspendWrites(
    launchable: List<String>,
    suspendSet: Set<String>,
    alreadySuspended: (String) -> Boolean,
): List<String> = launchable.filter { it in suspendSet && !alreadySuspended(it) }

/**
 * What the warden has HIDDEN, remembered across ticks and reboots.
 *
 * This has to be persisted, and the reason is the whole trick: a hidden package
 * drops out of `queryIntentActivities` — the device stops admitting it exists.
 * So the warden cannot re-derive "what did I hide?" by looking; it would find
 * nothing, unhide nothing, and a package dropped from the clause would stay
 * invisible forever with no way back short of a factory reset. The memory IS
 * the undo.
 *
 * A plain string-set under one key: this is a small set that is rewritten
 * whole, never merged.
 */
class HiddenAppsStore(context: Context) {
    // Lazy so merely CONSTRUCTING the ops object never touches storage — the
    // production wiring builds it eagerly and a first tick is not guaranteed.
    private val prefs by lazy {
        context.getSharedPreferences("charter-hidden-apps", Context.MODE_PRIVATE)
    }

    fun read(): Set<String> = prefs.getStringSet(KEY, emptySet())?.toSet() ?: emptySet()

    /** Writes ONLY on a real change — a quiet tick must not touch flash (this
     *  runs on every enforcement tick). A defensive copy goes in, because
     *  SharedPreferences does not copy the set it is handed. */
    fun write(next: Set<String>, previous: Set<String>) {
        if (next == previous) return
        prefs.edit().putStringSet(KEY, HashSet(next)).apply()
    }

    companion object {
        private const val KEY = "charter.hiddenApps"
    }
}

/**
 * Which of [packages] this device actually has, hidden ones included.
 *
 * `MATCH_UNINSTALLED_PACKAGES` is the point: a package the warden has hidden
 * reads as uninstalled to every ordinary query, so without this flag the
 * hide-set would empty itself the tick after it took effect and the warden
 * would immediately unhide everything it just hid.
 *
 * Probes only the named packages rather than enumerating the whole device —
 * `getInstalledApplications` costs real time on a phone (the same reason the
 * install account refreshes on a cadence instead of every tick), and the clause
 * names a handful of packages, not thousands.
 */
fun installedAmong(context: Context, packages: Collection<String>): Set<String> {
    if (packages.isEmpty()) return emptySet()
    val pm = context.packageManager
    return packages.filterTo(HashSet()) { installedInfo(pm, it) != null }
}

/**
 * The [android.content.pm.ApplicationInfo] for [pkg] if the device really has
 * it, hidden included; null otherwise.
 *
 * `MATCH_UNINSTALLED_PACKAGES` widens the query far enough to see a hidden
 * package — but it also drags in the ghosts of packages removed with their data
 * kept, so `FLAG_INSTALLED` narrows it back. A hidden package keeps that flag
 * (hiding marks the package hidden for the user, not uninstalled), a ghost does
 * not: the flag is exactly the line between "here but invisible" and "gone".
 * Chasing a ghost would mean a `setApplicationHidden` call that fails every
 * tick forever, which is the failure spam this whole path must not produce.
 */
private fun installedInfo(
    pm: PackageManager,
    pkg: String,
): android.content.pm.ApplicationInfo? {
    val info = runCatching {
        pm.getApplicationInfo(pkg, PackageManager.MATCH_UNINSTALLED_PACKAGES)
    }.getOrNull() ?: return null
    val installed = info.flags and android.content.pm.ApplicationInfo.FLAG_INSTALLED != 0
    return if (installed) info else null
}

/**
 * Labels for packages the warden has HIDDEN, as `(pkg, label)` — the inventory
 * entries no launcher query can produce any more, since hiding removes the
 * package from `queryIntentActivities`.
 *
 * Without this the guardian's app picker would lose an app the moment she hid
 * it, leaving her no row to un-hide from: the tidy would be one-way, which is
 * exactly the trap Kintrinsic must never build. Deliberately kept OUT of
 * [launchableAppsPairs] — the shade's Open row is built from that list, and a
 * button that opens a hidden app is a button that does nothing.
 *
 * A package that is genuinely gone (uninstalled while hidden) is dropped; a
 * package whose label cannot be read falls back to its own name.
 */
fun hiddenAppsPairs(context: Context, hidden: Set<String>): List<Pair<String, String>> {
    if (hidden.isEmpty()) return emptyList()
    val pm = context.packageManager
    val deny = denyListPackages(context)
    return hidden.filterNot { it in deny }.sorted().mapNotNull { pkg ->
        val info = installedInfo(pm, pkg) ?: return@mapNotNull null
        pkg to runCatching { pm.getApplicationLabel(info).toString() }.getOrDefault(pkg)
    }
}

/**
 * Installed launchable apps as `(pkg, label)` pairs, excluding the deny-list —
 * the shared query-and-dedupe loop behind [launchableAppsJson] (the guardian's
 * app-picker source) and the shade's Open-row inventory. Deduped by package;
 * labels are the friendly display names. The two callers must never drift on
 * the deny-list or the dedupe, so neither may duplicate this loop.
 */
fun launchableAppsPairs(context: Context): List<Pair<String, String>> {
    val pm = context.packageManager
    // A third-party Home is listed, so a guardian can name it ([homePlan]).
    val deny = baseDenyList(context) + homeLaunchers(pm).filter { it.system }.map { it.pkg }
    val intent = android.content.Intent(android.content.Intent.ACTION_MAIN).apply {
        addCategory(android.content.Intent.CATEGORY_LAUNCHER)
    }
    val seen = HashSet<String>()
    val out = mutableListOf<Pair<String, String>>()
    for (ri in pm.queryIntentActivities(intent, 0)) {
        val pkg = ri.activityInfo.packageName
        if (pkg in deny || !seen.add(pkg)) continue
        val label = runCatching { ri.loadLabel(pm).toString() }.getOrDefault(pkg)
        out.add(pkg to label)
    }
    return out
}

/**
 * The package the platform would open an `http` link with, or null when it
 * cannot say. Pure so the "no default chosen" case is host-testable.
 *
 * When no default browser is set the platform answers with its own chooser
 * (package `android`); that is not a browser and must never be allowlisted.
 * Null means the core adds nothing: an `onlyThese` time that lists sites then
 * cannot reach them rather than a browser being guessed (§Times — the closed
 * direction).
 */
fun browserPackageOrNull(resolved: String?): String? =
    resolved?.trim()?.takeIf { it.isNotEmpty() && it != "android" }

/**
 * The device's default browser package, for an `onlyThese` time that lists
 * sites (§Times): the web runtime it implies allowed. Asked of the package
 * manager (the app holds QUERY_ALL_PACKAGES) on the slow tick; a throw reads
 * as unknown.
 */
fun defaultBrowserPackage(context: Context): String? = runCatching {
    val intent = android.content.Intent(
        android.content.Intent.ACTION_VIEW,
        android.net.Uri.parse("http://example.com/"),
    ).addCategory(android.content.Intent.CATEGORY_BROWSABLE)
    val ri = context.packageManager.resolveActivity(
        intent,
        android.content.pm.PackageManager.MATCH_DEFAULT_ONLY,
    )
    browserPackageOrNull(ri?.activityInfo?.packageName)
}.getOrNull()

/** Installed launchable apps as JSON `[{"pkg":…,"label":…}]`, excluding the
 *  deny-list — the guardian's app-picker source (rides STATUS). Deduped by
 *  package; labels are the friendly display names.
 *
 *  Packages the warden has HIDDEN are appended with `"hidden": true` (2026-08-27).
 *  They must appear, or the picker loses the app the moment it is hidden and
 *  the guardian has nothing to un-hide from — a one-way tidy. The flag is
 *  emitted ONLY on those entries: an ordinary app's object is byte-for-byte
 *  what every shipped guardian already parses, so nothing older has to change
 *  to keep working. */
fun launchableAppsJson(context: Context): String {
    val arr = org.json.JSONArray()
    val seen = HashSet<String>()
    for ((pkg, label) in launchableAppsPairs(context)) {
        if (!seen.add(pkg)) continue
        arr.put(org.json.JSONObject().put("pkg", pkg).put("label", label))
    }
    // `seen` guards the seam between the two sources: a package the warden
    // believes it hid but that is somehow still launchable (a hide that failed,
    // a stale memory) must appear once, not twice.
    for ((pkg, label) in hiddenAppsPairs(context, HiddenAppsStore(context).read())) {
        if (!seen.add(pkg)) continue
        arr.put(org.json.JSONObject().put("pkg", pkg).put("label", label).put("hidden", true))
    }
    return arr.toString()
}

/**
 * What the shade's Open row should offer: the live always-available packages
 * that the device can actually launch, as `(pkg, label)` sorted by label.
 *
 * `alwaysAvailable` only answers the LOCK question ("does this clause outlive
 * this particular lock?" — [org.forgesworn.charter.native.CharterCore.alwaysAvailable]).
 * It says nothing about the OTHER dimensions [appSuspendSet] unions in: the
 * standing per-app policy, the schedule-driven per-app rules, and the
 * named-times bucket suspensions. Before this took [appPolicy]/
 * [ruleSuspensions]/[bucketSuspensions], the row painted a button for a named
 * app on an ALLOWLIST posture that didn't name it, or that was outright
 * blocklisted, or whose own bucket was spent — [appSuspendSet] was correctly
 * keeping it suspended regardless, so the button was guaranteed to do
 * nothing at every tap, not merely stale (review finding I3, 2026-08-04).
 * Mirrors [appSuspendSet]'s non-lock terms exactly, restricted to the
 * packages that matter here — the LOCK term is not repeated because
 * `alwaysAvailable` has already resolved it.
 *
 * Defaulted so every existing call site (and test) that has no opinion on the
 * standing policy keeps behaving exactly as before: no policy, no rules, no
 * spent buckets ⇒ nothing here is filtered beyond the inventory check below.
 *
 * An app named in the clause but absent from the inventory is dropped — it was
 * uninstalled since the guardian chose it, and a button that opens nothing is
 * worse than no button. An empty result means render NO row: a family that
 * never sets this clause sees the shade exactly as it is today.
 */
fun openRowEntries(
    alwaysAvailable: Set<String>,
    inventory: List<Pair<String, String>>,
    appPolicy: org.forgesworn.charter.native.CharterCore.AppPolicy? = null,
    ruleSuspensions: Set<String> = emptySet(),
    bucketSuspensions: Set<String> = emptySet(),
): List<Pair<String, String>> {
    val standing: Set<String> = when {
        appPolicy == null -> emptySet()
        appPolicy.posture == "allowlist" -> alwaysAvailable - appPolicy.allowed.toSet()
        else -> appPolicy.blocked.toSet()
    }
    val live = alwaysAvailable - standing - ruleSuspensions - bucketSuspensions
    return inventory.filter { it.first in live }.sortedBy { it.second.lowercase() }
}

class DpmAppGateOps(
    private val context: Context,
    private val dpm: DevicePolicyManager,
    private val admin: ComponentName,
) : AppGateOps {

    /** What we hid, so we can put it back — a hidden package stops answering
     *  launcher queries, so this memory is the only route home. */
    private val hiddenStore = HiddenAppsStore(context)

    /** The system launcher we pinned as Home, if any. */
    private val homePins = HomePinStore(context)

    @Volatile private var unenforceable: Set<String> = emptySet()

    /** Whether a recorded pin has been set in this process. The platform
     *  cannot be asked, so the first pass after a start sets it again. */
    private var pinSetThisProcess = false

    override fun unenforceableApps(): Set<String> = unenforceable

    override fun reconcile(
        locked: Boolean,
        appPolicy: org.forgesworn.charter.native.CharterCore.AppPolicy?,
        ruleSuspensions: Set<String>,
        listeningExempt: Set<String>,
        bucketSuspensions: Set<String>,
        alwaysAvailable: Set<String>,
        suspendOnly: Boolean,
    ): List<String> {
        // Whose Home pin stands must be known before anything moves: a record
        // that will not read changes nothing this tick, and is tried again.
        val pinned = homePins.read().getOrElse {
            Log.w(TAG, "the Home pin record will not read; changing nothing this tick (${it.javaClass.simpleName})")
            return emptyList()
        }
        val pm = context.packageManager
        val base = baseDenyList(context)
        val suspendedNow = LinkedHashMap(launchableSuspension(context))
        // Every Home app is in play, launchable or not: a third-party one a
        // rule names is suspended like any app (see [homePlan]).
        val homes = homeLaunchers(pm)
        for (h in homes) if (!h.system) suspendedNow[h.pkg] = (suspendedNow[h.pkg] ?: false) || h.suspended
        val considered = suspendedNow.keys.filter { it !in base }
        val thirdHomes = homes.filter { !it.system }.map { it.pkg }.toSet()
        val namedSet = appSuspendSet(considered, false, appPolicy, ruleSuspensions, emptySet(), bucketSuspensions)
        val currentHome = resolveDefaultLauncher(pm)
        var plan = homePlan(
            currentHome = currentHome,
            systemLaunchers = homes.filter { it.system }.map { it.pkg }.distinct(),
            pinned = pinned,
            named = { it in namedSet },
            installed = { it in thirdHomes },
            degraded = suspendOnly,
        )
        val failed = mutableListOf<String>()
        // A Home that is exempt, or will stand in, must not stay suspended
        // (the exempt set is left out of the reconcile below).
        fun unsuspendExempt() {
            val stuck = homes.filter { it.suspended && it.pkg in plan.exempt && it.pkg !in failed }
                .map { it.pkg }.distinct()
            if (stuck.isEmpty()) return
            failed += runCatching { dpm.setPackagesSuspended(admin, stuck.toTypedArray(), false).toList() }
                .getOrDefault(stuck)
        }
        unsuspendExempt()
        // The pin goes up BEFORE the third-party Home is suspended, so the
        // phone is never left without one, and is recorded before it is set,
        // so a pin of ours is never one nothing knows to clear. If it cannot
        // be set, that Home is not suspended and STATUS says so.
        var recorded = pinned
        val want = plan.pin
        if (want != null && homePinDue(want, pinned, currentHome, pinSetThisProcess)) {
            val target = homes.firstOrNull { it.system && it.pkg == want.system }
            val (record, ok) = if (target == null || want.system in failed) {
                pinned to false
            } else {
                setHomePin(want, pinned, pinOps(target))
            }
            recorded = record
            if (ok) {
                if (!pinSetThisProcess || want != pinned) Log.i(TAG, "pinned ${want.system} as Home in place of ${want.forPkg}")
                pinSetThisProcess = true
            } else {
                if (want.forPkg !in unenforceable) {
                    Log.w(TAG, "could not pin ${want.system} as Home; leaving ${want.forPkg} unsuspended")
                }
                plan = HomePlan(plan.exempt + want.forPkg, null, want.forPkg)
                unsuspendExempt()
            }
        }
        unenforceable = setOfNotNull(plan.unenforceable)

        val deny = base + plan.exempt
        val launchable = considered.filter { it !in deny }
        if (launchable.isNotEmpty()) {
            // The set to suspend: the UNION of the whole-device lock, the standing
            // per-app policy (blocklist ⇒ its blocked apps; allowlist ⇒ everything
            // outside allowed), the schedule-driven per-app rule suspensions, and
            // the named-times bucket suspensions — so the sources never fight (a
            // package blocked by ANY stays suspended).
            val suspendSet: Set<String> = appSuspendSet(
                launchable,
                locked,
                appPolicy,
                ruleSuspensions,
                listeningExempt,
                bucketSuspensions,
                alwaysAvailable,
            )
            // Only what is not suspended already: see [suspendWrites].
            val toSuspend = suspendWrites(launchable, suspendSet) { suspendedNow[it] == true }.toTypedArray()
            // Degraded (F1): never lift a suspension on a tick that could not read
            // every per-app input — the previous state is the stricter answer.
            val toUnsuspend =
                if (suspendOnly) emptyArray() else launchable.filter { it !in suspendSet }.toTypedArray()
            // setPackagesSuspended returns the packages it FAILED to change — treat
            // as "does not exist / retry next tick", log every one, never swallow.
            if (toSuspend.isNotEmpty()) failed += dpm.setPackagesSuspended(admin, toSuspend, true)
            if (toUnsuspend.isNotEmpty()) failed += dpm.setPackagesSuspended(admin, toUnsuspend, false)
        }
        // Our pin comes down only once the third-party Home is unsuspended
        // (above, or exempt and never suspended), and only our own.
        val lift = recorded
        if (plan.pin == null && lift != null && lift.forPkg !in failed) liftPin(lift)
        if (failed.isNotEmpty()) Log.w(TAG, "could not update: ${failed.joinToString()}")
        return failed
    }

    /** The pin calls, against the platform and [homePins]; [target] is the
     *  launcher activity an add pins. */
    private fun pinOps(target: HomeLauncher? = null) = object : HomePinOps {
        override fun record(pin: HomePin?) = homePins.write(pin)
        override fun clear(system: String) =
            runCatching { dpm.clearPackagePersistentPreferredActivities(admin, system) }.isSuccess
        override fun add(pin: HomePin) = target != null && runCatching {
            dpm.addPersistentPreferredActivity(admin, homeFilter(), ComponentName(target.pkg, target.activity))
        }.isSuccess
    }

    /** Clear [pin], ours, then its record; false (retried) if either fails. */
    private fun liftPin(pin: HomePin): Boolean {
        val ops = pinOps()
        val cleared = ops.clear(pin.system) && ops.record(null)
        if (cleared) {
            pinSetThisProcess = false
            Log.i(TAG, "Home pin on ${pin.system} lifted")
        } else {
            Log.w(TAG, "could not lift the Home pin on ${pin.system}; retrying")
        }
        return cleared
    }

    override fun releaseHome() {
        val pin = homePins.read().getOrNull() ?: return
        val done = releaseHomePin(pin, unsuspend = {
            val stuck = runCatching { dpm.setPackagesSuspended(admin, arrayOf(pin.forPkg), false).toList() }
                .getOrDefault(listOf(pin.forPkg))
            // A package that is gone needs nothing lifted.
            pin.forPkg !in stuck || installedAmong(context, listOf(pin.forPkg)).isEmpty()
        }, ops = pinOps())
        if (done) {
            pinSetThisProcess = false
            Log.i(TAG, "Home pin on ${pin.system} lifted on release")
        }
    }

    private fun homeFilter() = android.content.IntentFilter(android.content.Intent.ACTION_MAIN).apply {
        addCategory(android.content.Intent.CATEGORY_HOME)
        addCategory(android.content.Intent.CATEGORY_DEFAULT)
    }

    override fun isSuspended(pkg: String): Boolean =
        try {
            dpm.isPackageSuspended(admin, pkg)
        } catch (e: PackageManager.NameNotFoundException) {
            false
        }

    override fun reconcileHidden(desired: Set<String>): List<String> {
        // Belt and braces over [appHideSet]'s own subtraction: whatever route a
        // package took to get here, the deny-list is never hidden. Stranding the
        // ward on a phone with no launcher, no keyboard or no dialer is not a
        // failure mode worth one binder call's saving.
        val target = desired - denyListPackages(context)
        val remembered = hiddenStore.read()
        val toHide = target - remembered
        val toUnhide = remembered - target
        // The difference discipline (see [syncOnChange]): a settled device makes
        // NO calls here. Hiding is level-triggered like the suspend reconcile,
        // and this runs every tick — re-asserting an unchanged set would be the
        // ~68-redundant-changes-a-minute mistake again, on a heavier call.
        if (toHide.isEmpty() && toUnhide.isEmpty()) return emptyList()
        val failed = mutableListOf<String>()
        val next = remembered.toMutableSet()
        for (pkg in toHide) {
            if (setHidden(pkg, true)) next.add(pkg) else failed.add(pkg)
        }
        for (pkg in toUnhide) {
            // A failed unhide stays REMEMBERED so the next tick retries it —
            // forgetting it would leave the app invisible with nothing left on
            // the device that knows to bring it back. The one exception is a
            // package that is simply gone: nothing to unhide and nothing to
            // retry, so it leaves the memory rather than failing forever.
            when {
                setHidden(pkg, false) -> next.remove(pkg)
                installedAmong(context, listOf(pkg)).isEmpty() -> next.remove(pkg)
                else -> failed.add(pkg)
            }
        }
        hiddenStore.write(next, remembered)
        if (failed.isNotEmpty()) Log.w(TAG, "could not hide/unhide: ${failed.joinToString()}")
        return failed
    }

    /** One [DevicePolicyManager.setApplicationHidden] call, never fatal: it
     *  throws for a package this user does not have, and a single bad name in
     *  the clause must not take the rest of the reconcile down with it. */
    private fun setHidden(pkg: String, hide: Boolean): Boolean =
        runCatching { dpm.setApplicationHidden(admin, pkg, hide) }.getOrDefault(false)

    companion object {
        private const val TAG = "DpmAppGateOps"
    }
}

/**
 * The load-bearing install-lockdown (I28) + the clock-tamper close
 * (DISALLOW_CONFIG_DATE_TIME, I7) + casual-tamper guards.
 */
internal val BASELINE_RESTRICTIONS = listOf(
    UserManager.DISALLOW_INSTALL_APPS,
    UserManager.DISALLOW_INSTALL_UNKNOWN_SOURCES,
    UserManager.DISALLOW_CONFIG_DATE_TIME,
    UserManager.DISALLOW_FACTORY_RESET,
    UserManager.DISALLOW_ADD_USER,
    // The ward cannot swap in their own VPN or a private DoH resolver that
    // would bypass the Kintrinsic DNS filter (web-content enforcement).
    UserManager.DISALLOW_CONFIG_VPN,
    UserManager.DISALLOW_CONFIG_PRIVATE_DNS,
    // Tethering hands tethered clients RAW upstream internet (kernel-forwarded
    // around the VPN + Private DNS) — default-closed; a guardian grant lifts it.
    UserManager.DISALLOW_CONFIG_TETHERING,
    // Safe mode disables EVERY third-party package, a Device Owner
    // included: no CharterService, no VPN, no lock, no app suspension,
    // and — because nothing is running — no report that any of it
    // stopped. Long-press Power from the lock screen, "Reboot to safe
    // mode", and the phone is unmanaged for as long as the ward stays
    // there (S1, review 2026-08-07).
    //
    // These two were held back on purpose while there was no way out of a
    // wedged warden: taking away the OS's own escape hatches before ours
    // existed would have been a way to brick a child's phone (port-spec
    // D9/I27). Ours has since shipped — break-glass (jni/breakglass.rs +
    // LockActivity) gives a full offline unlock from the lock screen, so
    // the deferral no longer has anything to wait for.
    //
    // The boot-count tamper signal is the belt to this brace: a ward who
    // finds some other way to boot unwarded still shows up on the
    // guardian's STATUS as an unexplained gap.
    UserManager.DISALLOW_SAFE_BOOT,
    // Developer Options survives the freeze deny-list (the ward keeps
    // Settings), and USB debugging from there is adb: force-stop the
    // warden, flip the usage-stats app-op, and the day's accrual stops
    // without anything appearing to be off.
    //
    // Listed here only so [clearBaseline] removes it on un-chartering.
    // It is NOT in the applied baseline or the posture keys: the `debugging` clause
    // owns it through [applyDebugging] (see below).
    UserManager.DISALLOW_DEBUGGING_FEATURES,
)

/**
 * What un-chartering clears: the baseline, plus the restrictions owned by their
 * own per-tick steps (only a filtered-tethering session sets the hotspot key;
 * the `connections` posture; the locked set). It must leave NO Kintrinsic
 * restriction behind.
 */
internal val RESTRICTIONS_CLEARED_ON_RELEASE = BASELINE_RESTRICTIONS + listOf(
    UserManager.DISALLOW_WIFI_TETHERING,
    UserManager.DISALLOW_ADD_WIFI_CONFIG,
    UserManager.DISALLOW_CONFIG_BLUETOOTH,
) + LOCKED_RESTRICTIONS

/** The install lock: set and lifted only by [RestrictionOps.setInstallLock]. */
internal val INSTALL_LOCK_RESTRICTIONS = listOf(
    UserManager.DISALLOW_INSTALL_APPS,
    UserManager.DISALLOW_INSTALL_UNKNOWN_SOURCES,
)

/** What clearing the baseline clears: everything Kintrinsic sets, less the
 *  install lock when it is to stay. */
internal fun baselineClearKeys(keepInstallLock: Boolean): List<String> =
    if (keepInstallLock) RESTRICTIONS_CLEARED_ON_RELEASE - INSTALL_LOCK_RESTRICTIONS.toSet()
    else RESTRICTIONS_CLEARED_ON_RELEASE

class DpmRestrictionOps(
    private val dpm: DevicePolicyManager,
    private val admin: ComponentName,
    /**
     * True only for a debuggable (debug) build: [applyDebugging] then keeps
     * `DISALLOW_DEBUGGING_FEATURES` cleared whatever the `debugging` clause
     * says, so a developer's adb session survives being charted. A release
     * build follows the clause alone.
     */
    private val forceAllowDebugging: Boolean = false,
) : RestrictionOps {

    /**
     * What [applyBaseline] sets. `DISALLOW_DEBUGGING_FEATURES` is excluded,
     * always: applying that restriction makes the platform turn ADB_ENABLED
     * off, and clearing it does not turn it back on. A baseline (or the 30 s
     * [reassertPosture]) that set it, followed by a tick that cleared it for
     * an allowed window, would switch adb off again on every service restart.
     * A newly charted device is therefore blocked from its first tick, not
     * its first instant.
     */
    private val baseline = BASELINE_RESTRICTIONS - UserManager.DISALLOW_DEBUGGING_FEATURES

    /**
     * Only ACTS on a difference. Blindly re-adding restrictions that are
     * already set cost a child's phone ~68 redundant binder calls a minute,
     * all day, each one logged by the system (observed on Robin's phone,
     * 2026-07-26).
     *
     * Each restriction is set on its own: an OEM that refuses one key used to
     * throw out of the loop and leave every key after it unset, and the
     * warden latched the baseline as applied anyway (05-B1/05-G2).
     */
    override fun applyBaseline(): PostureReport = assertRestrictions(baseline)

    override fun reassertPosture(): PostureReport = assertRestrictions(postureKeys)

    private fun assertRestrictions(keys: List<String>): PostureReport {
        val current = runCatching { dpm.getUserRestrictions(admin) }.getOrNull()
        val isSet: ((String) -> Boolean)? = current?.let { b -> { k: String -> b.getBoolean(k, false) } }
        val done = mutableListOf<String>()
        val failed = mutableListOf<String>()
        // Unknown current state (a read that failed) → apply, never assume.
        for ((key, on) in restrictionWrites(keys.map { it to true }, isSet)) {
            runCatching {
                if (on) dpm.addUserRestriction(admin, key) else dpm.clearUserRestriction(admin, key)
            }
                .onSuccess { done += key }
                .onFailure {
                    failed += key
                    Log.e(TAG, "could not set $key", it)
                }
        }
        @Suppress("DEPRECATION")
        runCatching {
            if (!dpm.autoTimeRequired) {
                dpm.setAutoTimeRequired(admin, true)
                done += AUTO_TIME_REQUIRED
            }
        }.onFailure {
            failed += AUTO_TIME_REQUIRED
            Log.e(TAG, "could not require automatic time", it)
        }
        return PostureReport(done, failed)
    }

    /**
     * The install lock is TWO restrictions, not one, and standing down only the
     * first is how a maintenance window comes to *look* open while refusing
     * every install anyway.
     *
     * `DISALLOW_INSTALL_APPS` closes every `PackageInstaller` session.
     * `DISALLOW_INSTALL_UNKNOWN_SOURCES` closes the sources an ordinary store
     * app may install FROM — and on GrapheneOS there is no privileged Play
     * Store: sandboxed Play is an unprivileged app, so it is itself an "unknown
     * source". Lifting only `DISALLOW_INSTALL_APPS` there leaves Play exactly as
     * blocked as before. So both move together, for the same signed span.
     *
     * This does NOT widen the guardian-approved staged-APK install: a Device
     * Owner's own silent session was never unknown-sources-gated, which is why
     * [ApkInstallOps] still lifts `DISALLOW_INSTALL_APPS` alone.
     */
    private val installLock = INSTALL_LOCK_RESTRICTIONS

    /** The standing part of the baseline that [reassertPosture] owns: all of
     *  it except the install lock ([setInstallLock]) and the tethering config
     *  ([applyTetherMode]), which are re-derived every tick by their own
     *  paths and are deliberately lifted by guardian grants. */
    private val postureKeys: List<String> =
        baseline - installLock.toSet() - UserManager.DISALLOW_CONFIG_TETHERING

    override fun setInstallLock(locked: Boolean) {
        val current = runCatching { dpm.getUserRestrictions(admin) }.getOrNull()
        for (r in installLock) {
            // Fail-closed on an unreadable state: re-apply the lock rather than
            // assume it is already right.
            val isSet = current?.getBoolean(r, false)
            if (locked && isSet != true) {
                dpm.addUserRestriction(admin, r)
            } else if (!locked && isSet != false) {
                dpm.clearUserRestriction(admin, r)
            }
        }
    }

    override fun clearBaseline(keepInstallLock: Boolean): PostureReport {
        val current = runCatching { dpm.getUserRestrictions(admin) }.getOrNull()
        val isSet: ((String) -> Boolean)? = current?.let { b -> { k: String -> b.getBoolean(k, false) } }
        val done = mutableListOf<String>()
        val failed = mutableListOf<String>()
        for ((key, _) in restrictionWrites(baselineClearKeys(keepInstallLock).map { it to false }, isSet)) {
            runCatching { dpm.clearUserRestriction(admin, key) }
                .onSuccess { done += key }
                .onFailure {
                    failed += key
                    Log.e(TAG, "could not clear $key", it)
                }
        }
        runCatching {
            dpm.setMinimumRequiredWifiSecurityLevel(DevicePolicyManager.WIFI_SECURITY_OPEN)
        }
        @Suppress("DEPRECATION")
        runCatching {
            if (dpm.autoTimeRequired) {
                dpm.setAutoTimeRequired(admin, false)
                done += AUTO_TIME_REQUIRED
            }
        }.onFailure {
            failed += AUTO_TIME_REQUIRED
            Log.e(TAG, "could not stop requiring automatic time", it)
        }
        return PostureReport(done, failed)
    }

    /**
     * Level-triggered against the platform's REAL state, not a remembered
     * mode. This used to latch the mode before pushing it, so one throw left
     * the posture wrong for the rest of the process, and a restriction that
     * drifted was never put back (05-B1/05-G2). Now each pass reads the
     * restrictions and writes only the difference, which keeps the binder
     * cost the old latch was there to save (Robin's phone, 2026-07-26) and
     * heals drift within a tick. The write order is [tetherTargets]'s.
     */
    override fun applyTetherMode(mode: String) {
        val current = runCatching { dpm.getUserRestrictions(admin) }.getOrNull()
        val isSet: ((String) -> Boolean)? = current?.let { b -> { k: String -> b.getBoolean(k, false) } }
        for ((key, on) in restrictionWrites(tetherTargets(mode), isSet)) {
            if (on) dpm.addUserRestriction(admin, key) else dpm.clearUserRestriction(admin, key)
        }
    }

    /**
     * Level-triggered like [applyTetherMode]: read the real restrictions and
     * write only the difference. Blocked unless the clause allows it or this
     * is a debuggable build. An unreadable state writes the desired value
     * rather than assuming it is already right.
     */
    override fun applyDebugging(allowed: Boolean) {
        val blocked = !(allowed || forceAllowDebugging)
        val current = runCatching { dpm.getUserRestrictions(admin) }.getOrNull()
        val isSet: ((String) -> Boolean)? = current?.let { b -> { k: String -> b.getBoolean(k, false) } }
        val target = listOf(UserManager.DISALLOW_DEBUGGING_FEATURES to blocked)
        for ((key, on) in restrictionWrites(target, isSet)) {
            if (on) dpm.addUserRestriction(admin, key) else dpm.clearUserRestriction(admin, key)
        }
    }

    /** Level-triggered like [applyTetherMode]: read, write the difference. */
    override fun applyConnections(wifi: String, bluetooth: String) {
        val t = connectionsTargets(wifi, bluetooth)
        val current = runCatching { dpm.getUserRestrictions(admin) }.getOrNull()
        val isSet: ((String) -> Boolean)? = current?.let { b -> { k: String -> b.getBoolean(k, false) } }
        for ((key, on) in restrictionWrites(t.restrictions, isSet)) {
            if (on) dpm.addUserRestriction(admin, key) else dpm.clearUserRestriction(admin, key)
        }
        val level = runCatching { dpm.minimumRequiredWifiSecurityLevel }.getOrNull()
        if (level != t.minWifiSecurity) {
            dpm.setMinimumRequiredWifiSecurityLevel(t.minWifiSecurity)
        }
    }

    /** Level-triggered like [applyTetherMode], and every key on its own: see
     *  [pushRestrictions]. */
    override fun applyLockedRestrictions(locked: Boolean, usageAccessLock: Boolean): PostureReport {
        val current = runCatching { dpm.getUserRestrictions(admin) }.getOrNull()
        val isSet: ((String) -> Boolean)? = current?.let { b -> { k: String -> b.getBoolean(k, false) } }
        return pushRestrictions(lockedRestrictionTargets(locked, usageAccessLock), isSet) { key, on ->
            if (on) dpm.addUserRestriction(admin, key) else dpm.clearUserRestriction(admin, key)
        }
    }

    override fun isRestrictionActive(key: String): Boolean {
        val bundle = dpm.getUserRestrictions(admin)
        return bundle.getBoolean(key, false)
    }

    companion object {
        private const val TAG = "DpmRestrictionOps"
        /** How [PostureReport] names the automatic-time requirement, which is
         *  a DPM policy rather than a user restriction. */
        const val AUTO_TIME_REQUIRED = "auto_time_required"
    }
}

class UsageStatsSource(private val context: Context) : UsageSource {

    @Volatile private var lastForeground: String? = null

    /** The visible activities, fed from every event read since the last reset. */
    private val visible = VisibleUsageReader()

    override fun visiblePackages(): List<String> = synchronized(visible) { visible.packages() }

    override fun resetVisible() = synchronized(visible) { visible.reset() }

    override fun foregroundPackage(): String? {
        val usm = context.getSystemService(Context.USAGE_STATS_SERVICE)
            as? android.app.usage.UsageStatsManager
        if (usm == null) {
            resetVisible()
            return lastForeground
        }
        return try {
            val latestPkg = synchronized(visible) {
                visible.read(System.currentTimeMillis()) { from, to ->
                    val events = usm.queryEvents(from, to) ?: throw IllegalStateException("no usage events")
                    val ev = android.app.usage.UsageEvents.Event()
                    val rows = ArrayList<VisibleUsageReader.Row>()
                    while (events.hasNextEvent()) {
                        events.getNextEvent(ev)
                        rows += VisibleUsageReader.Row(ev.timeStamp, ev.eventType, ev.packageName, ev.className)
                    }
                    rows
                }
            }
            // A successful query with a fresh resume updates our memory; an empty
            // window keeps the last-known (the app may have resumed before the
            // lookback and is still foreground). A read FAILURE (below) also
            // preserves it — so a transient UsageStats failure never looks like
            // "idle" and silently stops budget accrual (I22 — fail closed). The
            // visible set is dropped then, and rebuilt by the next good read.
            if (latestPkg != null) lastForeground = latestPkg
            lastForeground
        } catch (t: Throwable) {
            android.util.Log.w(TAG, "UsageStats read failed; holding last foreground", t)
            lastForeground
        }
    }

    override fun screenInteractive(): Boolean {
        val pm = context.getSystemService(Context.POWER_SERVICE) as? android.os.PowerManager
        return pm?.isInteractive ?: true
    }

    private companion object {
        const val TAG = "UsageStatsSource"
    }
}
