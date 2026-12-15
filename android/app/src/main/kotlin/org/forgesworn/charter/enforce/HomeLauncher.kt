package org.forgesworn.charter.enforce

import android.content.Context

/**
 * Our pin of a system launcher as Home ([system]), standing in for the
 * third-party Home a guardian rule names ([forPkg]).
 */
data class HomePin(val system: String, val forPkg: String)

/** What the app gate does about Home this tick (see [homePlan]). */
data class HomePlan(
    /** Never suspended this tick: every usable system launcher, and a
     *  third-party Home that is not to be suspended. */
    val exempt: Set<String>,
    /** The pin that should stand after this tick; null for none of ours. */
    val pin: HomePin?,
    /** A third-party Home a rule names that cannot be suspended, because no
     *  system launcher can stand in; reported in STATUS. */
    val unenforceable: String?,
)

/**
 * Only a system launcher is exempt from suspension automatically. A
 * third-party Home a guardian rule names ([named]: blocked, outside an
 * allowlist, over its group limit or under an app rule; never the whole-device
 * lock) is suspended like any app, with a system launcher pinned as Home in its
 * place so the phone always has one. With no usable system launcher it is left
 * alone and reported.
 *
 * [currentHome] is the Home the platform resolves now (our pin, while it
 * stands), null when none is chosen. [systemLaunchers] are the installed,
 * enabled system launchers, preferred first. [pinned] is the pin we hold, if
 * any, and [installed] says whether a third-party Home is still installed. On a
 * [degraded] tick (the rule inputs could not be read afresh) a pin is kept.
 */
fun homePlan(
    currentHome: String?,
    systemLaunchers: List<String>,
    pinned: HomePin?,
    named: (String) -> Boolean,
    installed: (String) -> Boolean,
    degraded: Boolean = false,
): HomePlan {
    val system = systemLaunchers.toSet()
    // The third-party Home in question: the one our pin stands in for, else
    // the current Home when it is not a system one.
    val third = pinned?.forPkg?.takeIf(installed) ?: currentHome?.takeIf { it !in system }
        ?: return HomePlan(system + listOfNotNull(currentHome), null, null)
    val wanted = named(third) || (degraded && pinned?.forPkg == third)
    if (!wanted) return HomePlan(system + third, null, null)
    val fallback = pinned?.system?.takeIf { it in system } ?: systemLaunchers.firstOrNull()
        ?: return HomePlan(system + third, null, third)
    return HomePlan(system, HomePin(fallback, third), null)
}

/**
 * Where the Home pin we hold is remembered, so only our own is ever cleared.
 * Device-protected storage, opened on first use: the warden starts and ticks
 * before the first unlock, when credential-encrypted storage is not there.
 * Every call reports a failure rather than throwing; the caller then changes
 * nothing that tick and tries again on the next.
 */
class HomePinStore(private val context: Context) {
    private val prefs by lazy {
        context.createDeviceProtectedStorageContext().getSharedPreferences("home_pin", Context.MODE_PRIVATE)
    }

    /** The pin recorded (null for none), or a failure when it cannot be read. */
    fun read(): Result<HomePin?> = runCatching {
        val system = prefs.getString(SYSTEM, null)
        val forPkg = prefs.getString(FOR, null)
        if (system != null && forPkg != null) HomePin(system, forPkg) else null
    }

    /** Record [pin] (null for none); false when it could not be saved. */
    fun write(pin: HomePin?): Boolean = runCatching {
        val e = prefs.edit()
        if (pin == null) e.clear() else e.putString(SYSTEM, pin.system).putString(FOR, pin.forPkg)
        e.commit()
    }.getOrDefault(false)

    private companion object {
        const val SYSTEM = "system"
        const val FOR = "for"
    }
}
