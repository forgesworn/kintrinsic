package org.forgesworn.mycharter.web

import android.content.Context
import android.webkit.JavascriptInterface
import org.forgesworn.mycharter.carrier.CarrierStore
import org.forgesworn.mycharter.carrier.InboxSpool
import org.forgesworn.mycharter.carrier.ProvisionPayload
import org.forgesworn.mycharter.carrier.RosterPayload
import org.forgesworn.mycharter.link.LinkJson
import org.forgesworn.mycharter.link.LocalLink
import org.forgesworn.mycharter.native.GuardianNative
import org.forgesworn.mycharter.service.Notifier
import org.forgesworn.mycharter.update.SelfUpdater

/**
 * `window.CharterCarrier` — what the console page sees. Exposure is safe
 * ONLY because UrlGate keeps every foreign origin out of this WebView.
 * The bridge is one-way and idempotent: the page pushes the provision
 * payload; the shell stores it and (re)starts the listening service.
 */
class CarrierBridge(
    private val store: CarrierStore,
    /** THIS shell's own version — read from the installed package, not a
     *  compile-time constant, so it can only ever report what is actually on
     *  the phone. See [version]. */
    private val versionName: String,
    private val versionCode: Long,
    private val selfUpdater: SelfUpdater,
    /** The application context, for the notification settings the console asks about. */
    private val context: Context,
    /** Saves a key backup through the system document picker. */
    private val backupSaver: BackupSaver<*>,
    private val onProvisioned: () -> Unit,
) {
    /**
     * Save a guardian key backup as a file the guardian picks. Returns
     * "started" or "busy"; [saveBackupState] says when it is written. The
     * page feature-detects both, as an older shell has neither.
     */
    @JavascriptInterface
    fun saveBackup(text: String, fileName: String): String = backupSaver.begin(text, fileName)

    /** `{"phase":"idle|picking|saved|cancelled|failed","error":…}` */
    @JavascriptInterface
    fun saveBackupState(): String = backupSaver.stateJson()

    @JavascriptInterface
    fun batterySettings(): String = """{"reconnectCapSecs":${store.reconnectCap()}}"""

    @JavascriptInterface
    fun setBatterySettings(json: String) {
        val o = runCatching { org.json.JSONObject(json) }.getOrNull() ?: return
        store.saveReconnectCap(o.optLong("reconnectCapSecs", 300))
        onProvisioned()
    }

    @JavascriptInterface
    fun isCarrier(): Boolean = true

    @JavascriptInterface
    fun provision(json: String) {
        val p = ProvisionPayload.parse(json) ?: return
        store.saveProvision(p)
        onProvisioned()
    }

    /**
     * The child/device roster (see [RosterPayload]) — a convenience for
     * naming a notification, never a dependency. A malformed push is
     * dropped, leaving whatever roster was already stored untouched; it
     * never clears a working roster over one bad push.
     */
    @JavascriptInterface
    fun roster(json: String) {
        val r = RosterPayload.parse(json) ?: return
        store.saveRoster(r)
        // The roster is also the local link's admission list (paired only).
        LocalLink.current?.refreshAllowed()
    }

    /**
     * Whether the guardian will actually be told about an emergency button press:
     * `{"notifications":bool,"channel":bool}` (the app's notifications are on; the
     * Emergencies channel is on, i.e. its importance is not NONE). Creates the
     * channel first if it does not exist yet. The page feature-detects it, as an
     * older shell has no such method.
     */
    @JavascriptInterface
    fun emergencyAlertState(): String = Notifier.emergencyAlertState(context)

    /**
     * Open the Emergencies channel's system settings, or the app's notification
     * settings when notifications are off entirely. Adds no runtime prompt.
     */
    @JavascriptInterface
    fun openEmergencyAlertSettings() {
        runCatching { Notifier.openEmergencyAlertSettings(context) }
    }

    /**
     * What this shell IS, as `{"versionName":…,"versionCode":…}`.
     *
     * The page cannot otherwise tell: there is no custom User-Agent, and a
     * WebView's content is served fresh from the site while the shell around
     * it only changes when a new APK is installed. That gap is what let the
     * ward-naming sit "shipped" for two days while decented's phone kept saying
     * "Your ward" (2026-08-06) — updating the page could never have fixed it.
     *
     * A shell OLDER than this method simply has no `version` on the bridge,
     * and the page reads that absence as "older than the release that added
     * it" — which is exactly true, and is the only honest answer available
     * without asking the shell something it cannot answer.
     */
    @JavascriptInterface
    fun version(): String =
        """{"versionName":"$versionName","versionCode":$versionCode}"""

    /**
     * D2 self-update: download `url` (an https Blossom mirror the signed
     * release event named), verify `sha256` over the bytes, then raise the
     * system install confirm. Returns "started" or "busy". Like everything
     * added to this bridge after the first release, the page must
     * feature-detect it — a current page routinely runs inside an old shell.
     */
    @JavascriptInterface
    fun installUpdate(url: String, sha256: String): String =
        selfUpdater.begin(url, sha256)

    /** `{"phase":"idle|downloading|verifying|waiting-user|done|failed","error":…}` */
    @JavascriptInterface
    fun installState(): String = selfUpdater.stateJson()

    // ---- local-network delivery (docs/local-network-design.md) -------------
    //
    // Every method is optional on the page side (feature-detected) and never
    // throws here: a link that is not running answers "unavailable" / empty,
    // and any native failure (even a stale .so) degrades the same way. The
    // native calls are quick lock-and-copy reads of in-memory state, so they
    // do not hold the WebView's bridge thread.

    /** The running link, or null. */
    private fun link(): LocalLink? = LocalLink.current?.takeIf { it.running }

    private inline fun native(fallback: String, call: () -> String): String =
        try { call() } catch (_: Throwable) { fallback }

    /** `{"v":1,"available":bool,"listening":bool,"sessions":[{"machine","since"}]}`.
     *  `available`: the listener runs, so a send is delivered or queued for
     *  the ward's next connection. `listening`: advertised on a Wi-Fi or
     *  Ethernet network right now. */
    @JavascriptInterface
    fun localInfo(): String = try {
        val l = link()
        LinkJson.infoJson(
            available = l != null,
            listening = l?.listening == true,
            sessionsJson = if (l != null) native("[]") { GuardianNative.guardianLinkSessions() } else "[]",
        )
    } catch (_: Throwable) {
        """{"v":1,"available":false,"listening":false,"sessions":[]}"""
    }

    /** `{"state":"sent"|"queued"|"rejected"|"unavailable"}` */
    @JavascriptInterface
    fun localSend(recipientHex: String, wrapJson: String): String {
        if (link() == null) return LinkJson.UNAVAILABLE_SEND
        return LinkJson.sendJson(
            native(LinkJson.UNAVAILABLE_SEND) { GuardianNative.guardianLinkSend(recipientHex, wrapJson) },
        )
    }

    /** `{"<wrapId>":{"state":…,"at":unix,"machine":hex}}` for the ids known. */
    @JavascriptInterface
    fun localDelivery(wrapIdsJson: String): String {
        if (link() == null) return "{}"
        return native("{}") { GuardianNative.guardianLinkDelivery(wrapIdsJson) }
    }

    /** `[{"id":wrapId,"machine":hex,"wrap":{…},"receivedAt":unix}]` — ward
     *  wraps received over the link, held until [localConsume]. */
    @JavascriptInterface
    fun localInbox(): String {
        val fromLink = if (link() == null) "[]" else native("[]") { GuardianNative.guardianLinkInbox() }
        // Plus the emergency audits that arrived over a relay (the carrier
        // holds them until consumed, so a press reaches Activity however late
        // the console is opened). Works with the home-network link off.
        return native(fromLink) { InboxSpool.merge(fromLink, store.inboxSpool()) }
    }

    @JavascriptInterface
    fun localConsume(idsJson: String) {
        native("") { store.consumeInboxSpool(idsJson); "" }
        if (link() == null) return
        native("") { GuardianNative.guardianLinkConsume(idsJson) }
    }

    companion object { const val JS_NAME = "CharterCarrier" }
}
