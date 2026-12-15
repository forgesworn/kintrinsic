package org.forgesworn.charter.enforce

import android.app.PendingIntent
import android.app.admin.DevicePolicyManager
import android.content.BroadcastReceiver
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageInstaller
import android.content.pm.PackageManager
import android.os.UserManager
import android.util.Log
import org.forgesworn.charter.admin.Provisioning
import org.forgesworn.charter.native.CharterCore
import java.io.File
import java.security.MessageDigest
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicReference

/**
 * The `install.apk` enact half (port-spec §3.5 / §2.4). The Rust core has
 * already verified the guardian-signed grant and parked a [CharterCore.PendingInstall];
 * this side performs the actual install on a locked-down (DISALLOW_INSTALL_APPS)
 * phone, where only the Device Owner can add a package.
 *
 * The security boundary is the **signing-continuity gate**: the guardian pinned
 * the exact signing-cert SHA-256 when they approved, and we recompute it from
 * the archive and refuse to commit unless it matches (the Android analog of the
 * Linux port's flatpak-remote/ref pin). The archive is first copied into this
 * app's private storage, and the signer, hash and version are read from that
 * copy and the install streams from it ([verifiedInstall]): the staging drop is
 * external storage a USB transfer can reach, so checking it there and then
 * reading it again would let a file swapped in between be installed. A
 * mismatch is TERMINAL: a swapped archive is never installed.
 */
interface ApkInstallOps {
    fun install(item: CharterCore.PendingInstall): CharterCore.InstallOutcome

    /**
     * Why the last attempt failed, in words a guardian can act on — it rides
     * back to the core and out on STATUS. Null when nothing has failed.
     */
    fun lastFailure(): String? = null
}

/**
 * Device-Owner-backed installer. Staged APKs live under [stagingDir]
 * (`<externalFiles>/staged/<packageName>.apk` by default — the parent-writable
 * drop the guardian's tooling / a USB transfer fills). A Device Owner's
 * [PackageInstaller] sessions commit silently (no user prompt), which is what
 * makes an unattended, guardian-approved install possible.
 *
 * ONE restriction is the exception to "silently, no prompt": `DISALLOW_INSTALL_APPS`
 * — Kintrinsic's own install-lockdown baseline — blocks `createSession()` for
 * EVERY caller, including the Device Owner's own session (confirmed against
 * AOSP `PackageInstallerService` and the platform docs: "This user restriction
 * also prevents device owners and profile owners installing apps"; caught live
 * on-device, issue #44 bootstrap round — 2026-07-22). [commit] lifts it for
 * exactly the span of one guardian-approved, signature-pinned install and
 * restores it in a `finally` — see [withInstallRestrictionLifted].
 */
/**
 * Where a downloaded APK is staged. External storage is preferred (a guardian
 * can drop a file there by hand — port-spec D7), but it is NOT always there:
 * `getExternalFilesDir` returns null while shared storage is unmounted, which
 * it routinely is when the service starts at boot. Internal storage always
 * exists, so it is the fallback.
 *
 * Never returns a relative path. `File(null, "staged")` yields one silently,
 * and since an Android process runs with `/` as its working directory, every
 * write then fails ENOENT against `/staged` — which is exactly how self-update
 * died on a real phone (2026-07-26).
 */
internal fun resolveStagingDir(external: File?, internalFiles: File): File {
    val base = external?.takeIf { it.isAbsolute } ?: internalFiles
    return File(base, STAGED_DIR)
}

private const val STAGED_DIR = "staged"

/** The private copy an install is verified and streamed from (see [verifiedInstall]). */
private const val VERIFY_DIR = "install-verify"

/** Lowercase hex SHA-256 of [file], or null if it will not read. */
internal fun sha256Of(file: File): String? = runCatching {
    val md = MessageDigest.getInstance("SHA-256")
    file.inputStream().use { input ->
        val buf = ByteArray(64 * 1024)
        while (true) {
            val n = input.read(buf)
            if (n < 0) break
            md.update(buf, 0, n)
        }
    }
    md.digest().joinToString("") { "%02x".format(it) }
}.getOrNull()

/**
 * Copy [source] to [dest], hashing the bytes written: their lowercase hex
 * SHA-256, or null once the copy passes [maxBytes] (the part copied is
 * deleted). Throws on an IO failure.
 */
private fun copyCapped(source: File, dest: File, maxBytes: Long): String? {
    val md = MessageDigest.getInstance("SHA-256")
    var total = 0L
    source.inputStream().use { input ->
        dest.outputStream().use { out ->
            val buf = ByteArray(64 * 1024)
            while (true) {
                val n = input.read(buf)
                if (n < 0) break
                total += n
                if (total > maxBytes) break
                md.update(buf, 0, n)
                out.write(buf, 0, n)
            }
        }
    }
    if (total > maxBytes) {
        dest.delete()
        return null
    }
    return md.digest().joinToString("") { "%02x".format(it) }
}

/** What [verifiedInstall] decided, and why in a guardian's words on failure. */
internal data class InstallVerdict(val outcome: CharterCore.InstallOutcome, val failure: String? = null)

/**
 * Verify and install [source] from a private copy: copy it to [privateCopy]
 * (unless it already is that file), hashing as it goes, then check the archive
 * hash ([pinnedSha256], when pinned), the signer ([pinnedSigner] among
 * [signers]) and the version ([minVersion] at most [archiveVersion]) all on
 * that copy, and hand that same copy to [commit]. Nothing reads [source] after
 * the copy. A file over [maxBytes] (the download cap) is refused for good, and
 * no more of it is copied. A copy made here is deleted afterwards.
 */
internal fun verifiedInstall(
    source: File,
    privateCopy: File,
    pinnedSha256: String?,
    pinnedSigner: String,
    minVersion: Long?,
    signers: (File) -> Set<String>?,
    archiveVersion: (File) -> Long?,
    commit: (File) -> CharterCore.InstallOutcome,
    maxBytes: Long = UrlStager.DEFAULT_MAX_BYTES,
): InstallVerdict {
    val copied = source.canonicalPath != privateCopy.canonicalPath
    val tooLarge = InstallVerdict(CharterCore.InstallOutcome.TERMINAL, "the app is larger than an update may be")
    try {
        val sha = if (copied) {
            val copy = runCatching {
                privateCopy.parentFile?.mkdirs()
                copyCapped(source, privateCopy, maxBytes)
            }
            if (copy.isFailure) {
                return InstallVerdict(CharterCore.InstallOutcome.TRANSIENT, "couldn't copy the app to check it")
            }
            copy.getOrNull() ?: return tooLarge
        } else {
            if (privateCopy.length() > maxBytes) return tooLarge
            if (pinnedSha256 != null) sha256Of(privateCopy) else null
        }
        if (pinnedSha256 != null && sha != pinnedSha256.lowercase()) {
            return InstallVerdict(CharterCore.InstallOutcome.TERMINAL, "the download didn't match its checksum")
        }
        val digests = signers(privateCopy)
        if (digests.isNullOrEmpty()) {
            return InstallVerdict(CharterCore.InstallOutcome.TERMINAL, "couldn't read who signed the app")
        }
        if (digests.none { it == pinnedSigner.lowercase() }) {
            return InstallVerdict(CharterCore.InstallOutcome.TERMINAL, "the app isn't signed by the approved key")
        }
        if (minVersion != null) {
            val version = archiveVersion(privateCopy)
                ?: return InstallVerdict(CharterCore.InstallOutcome.TERMINAL, "couldn't read the app's version")
            if (version < minVersion) {
                return InstallVerdict(
                    CharterCore.InstallOutcome.TERMINAL,
                    "the download is an older version ($version) than approved ($minVersion)",
                )
            }
        }
        return InstallVerdict(commit(privateCopy))
    } finally {
        if (copied) privateCopy.delete()
    }
}

class DpmApkInstallOps(
    private val context: Context,
    /** Resolved PER INSTALL, not once at construction: storage that was
     *  unavailable at boot becomes available later, and a value captured then
     *  would stay wrong for the whole life of the process. */
    private val stagingDirFor: () -> File = {
        resolveStagingDir(context.getExternalFilesDir(null), context.filesDir)
    },
    private val stager: UrlStager = UrlStager(),
    private val dpm: DevicePolicyManager = Provisioning.dpm(context),
    private val admin: ComponentName = Provisioning.adminComponent(context),
) : ApkInstallOps {

    @Volatile private var failure: String? = null

    override fun lastFailure(): String? = failure

    override fun install(item: CharterCore.PendingInstall): CharterCore.InstallOutcome {
        failure = null
        // Idempotence (I1 / §2.4): a re-driven directive whose package is already
        // present at the same-or-newer version is a no-op success — never a
        // second install, never a failure.
        val installed = installedVersion(item.packageName)
        if (installed != null && (item.versionCode == null || installed >= item.versionCode)) {
            Log.i(TAG, "already present ${item.packageName} v$installed (>= ${item.versionCode}); ok")
            return CharterCore.InstallOutcome.OK
        }

        // Sources: parent-staged local files (port-spec D7) or a url the
        // guardian's clause named (self-update, #44) — which stages first,
        // then rides the same verification + commit path.
        if (item.source != "staged" && item.source != "url") {
            Log.e(TAG, "unsupported install source '${item.source}'")
            return CharterCore.InstallOutcome.TERMINAL
        }

        // A url download is staged in private storage from the start; a staged
        // drop is wherever the guardian put it, and is copied before checking.
        val apk = if (item.source == "url") {
            File(File(context.filesDir, STAGED_DIR), "${item.packageName}.apk")
        } else {
            File(stagingDirFor(), "${item.packageName}.apk")
        }
        if (item.source == "url") {
            val url = item.url
            val pinnedApkSha = item.apkSha256
            if (url.isNullOrBlank() || pinnedApkSha.isNullOrBlank()) {
                Log.e(TAG, "url install without url/apkSha256 — refusing")
                return CharterCore.InstallOutcome.TERMINAL
            }
            // The clause's url first, then every canonical mirror the pin
            // implies — a dead named url must not strand a ward (2026-08-27).
            val sources = listOf(url) + UrlStager.contentAddressedFallbacks(pinnedApkSha)
            // An archive already staged and still matching its pin (a retry
            // after an install failure) is used as it is, not fetched again.
            val staged = apk.isFile && sha256Of(apk) == pinnedApkSha.lowercase()
            when (if (staged) UrlStager.StageResult.OK else stager.stageAny(sources, pinnedApkSha, apk)) {
                UrlStager.StageResult.HASH_MISMATCH -> {
                    failure = "the download didn't match its checksum"
                    return CharterCore.InstallOutcome.TERMINAL
                }
                UrlStager.StageResult.NETWORK -> {
                    failure = "couldn't download the update"
                    return CharterCore.InstallOutcome.TRANSIENT
                }
                UrlStager.StageResult.OK -> Unit // fall through to the gate below
            }
        }
        if (!apk.isFile) {
            // The approval can outrun the bytes (the parent hasn't dropped the
            // file yet). Retry next tick rather than burning the directive.
            Log.w(TAG, "staged APK not present yet: ${apk.absolutePath}")
            return CharterCore.InstallOutcome.TRANSIENT
        }

        // The gate, on a private copy: hash, signer and version, then the
        // install streams from that same copy.
        val privateCopy = if (item.source == "url") {
            apk
        } else {
            File(File(context.filesDir, VERIFY_DIR), "${item.packageName}.apk")
        }
        val verdict = verifiedInstall(
            source = apk,
            privateCopy = privateCopy,
            pinnedSha256 = item.apkSha256,
            pinnedSigner = item.signerCertSha256,
            minVersion = item.versionCode,
            signers = { signingCertSha256Set(it.absolutePath) },
            archiveVersion = { archiveVersionCode(it.absolutePath) },
            commit = { commit(item.packageName, it) },
        )
        if (verdict.failure != null) {
            failure = verdict.failure
            Log.e(TAG, "install of ${item.packageName} refused: ${verdict.failure}")
        }
        // A url download is kept only while it may yet be installed.
        if (item.source == "url" && verdict.outcome == CharterCore.InstallOutcome.OK) apk.delete()
        return verdict.outcome
    }

    private fun archiveVersionCode(path: String): Long? =
        context.packageManager.getPackageArchiveInfo(path, 0)?.longVersionCode

    private fun installedVersion(pkg: String): Long? = try {
        val info = context.packageManager.getPackageInfo(pkg, 0)
        info.longVersionCode
    } catch (e: PackageManager.NameNotFoundException) {
        null
    }

    /**
     * The SHA-256 of each cert that signed this archive (lowercase hex). Uses
     * `apkContentsSigners` — the set that actually signed these bytes — so it
     * matches the digest Kintrinsic pins when the guardian approves.
     */
    private fun signingCertSha256Set(path: String): Set<String>? {
        val info = context.packageManager
            .getPackageArchiveInfo(path, PackageManager.GET_SIGNING_CERTIFICATES) ?: return null
        val signing = info.signingInfo ?: return null
        val signers = signing.apkContentsSigners ?: return null
        if (signers.isEmpty()) return null
        val md = MessageDigest.getInstance("SHA-256")
        return signers.map { sig ->
            md.reset()
            md.digest(sig.toByteArray()).joinToString("") { "%02x".format(it) }
        }.toSet()
    }

    private fun commit(pkg: String, apk: File): CharterCore.InstallOutcome =
        withInstallRestrictionLifted { commitLocked(pkg, apk) }

    /**
     * `DISALLOW_INSTALL_APPS`, once set, blocks `PackageInstaller.createSession()`
     * for every caller with no built-in device-owner exemption — not something
     * privilege alone works around. The narrow, intentional exception: lift it
     * for exactly the span of [block], and restore it to whatever it was
     * beforehand (a `finally`, so an exception or an early return still leaves
     * the ward's phone no more open than the install itself took). Restoring
     * to the PRIOR state (not unconditionally re-adding) keeps this correct
     * even if called before Kintrinsic's baseline is applied.
     */
    private fun <T> withInstallRestrictionLifted(block: () -> T): T {
        val wasRestricted = dpm.getUserRestrictions(admin)
            .getBoolean(UserManager.DISALLOW_INSTALL_APPS, false)
        if (wasRestricted) {
            runCatching { dpm.clearUserRestriction(admin, UserManager.DISALLOW_INSTALL_APPS) }
        }
        try {
            return block()
        } finally {
            if (wasRestricted) {
                runCatching { dpm.addUserRestriction(admin, UserManager.DISALLOW_INSTALL_APPS) }
            }
        }
    }

    private fun commitLocked(pkg: String, apk: File): CharterCore.InstallOutcome {
        val installer = context.packageManager.packageInstaller
        val params = PackageInstaller.SessionParams(
            PackageInstaller.SessionParams.MODE_FULL_INSTALL,
        ).apply { setAppPackageName(pkg) }

        val sessionId = try {
            installer.createSession(params)
        } catch (t: Throwable) {
            Log.e(TAG, "createSession failed for $pkg", t)
            return CharterCore.InstallOutcome.TRANSIENT
        }

        val outcome = AtomicReference(CharterCore.InstallOutcome.TRANSIENT)
        val latch = CountDownLatch(1)
        val action = "$RESULT_ACTION.$sessionId"
        val receiver = object : BroadcastReceiver() {
            override fun onReceive(c: Context, i: Intent) {
                val status = i.getIntExtra(
                    PackageInstaller.EXTRA_STATUS,
                    PackageInstaller.STATUS_FAILURE,
                )
                outcome.set(
                    when (status) {
                        PackageInstaller.STATUS_SUCCESS -> CharterCore.InstallOutcome.OK
                        // Retryable: out of space, or the session was aborted.
                        PackageInstaller.STATUS_FAILURE_STORAGE,
                        PackageInstaller.STATUS_FAILURE_ABORTED,
                        -> CharterCore.InstallOutcome.TRANSIENT
                        // A DO commit should never need user action; if it does,
                        // something is wrong with our privilege — don't loop on it.
                        PackageInstaller.STATUS_PENDING_USER_ACTION -> {
                            Log.e(TAG, "install of $pkg needs user action — not silent-capable")
                            CharterCore.InstallOutcome.TERMINAL
                        }
                        // Bad archive / conflicting/invalid/incompatible: terminal.
                        else -> {
                            val msg = i.getStringExtra(PackageInstaller.EXTRA_STATUS_MESSAGE)
                            Log.e(TAG, "install of $pkg failed: status=$status msg=$msg")
                            CharterCore.InstallOutcome.TERMINAL
                        }
                    },
                )
                latch.countDown()
            }
        }

        context.registerReceiver(receiver, IntentFilter(action), Context.RECEIVER_NOT_EXPORTED)
        try {
            val session = installer.openSession(sessionId)
            session.use { s ->
                apk.inputStream().use { input ->
                    s.openWrite("base.apk", 0, apk.length()).use { out ->
                        input.copyTo(out)
                        s.fsync(out)
                    }
                }
                val intent = Intent(action).setPackage(context.packageName)
                val pi = PendingIntent.getBroadcast(
                    context,
                    sessionId,
                    intent,
                    PendingIntent.FLAG_MUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
                )
                s.commit(pi.intentSender)
            }
            // Block the slow-tick worker until the installer reports back.
            if (!latch.await(COMMIT_TIMEOUT_SECS, TimeUnit.SECONDS)) {
                Log.w(TAG, "install of $pkg timed out awaiting result")
                return CharterCore.InstallOutcome.TRANSIENT
            }
            return outcome.get()
        } catch (t: Throwable) {
            Log.e(TAG, "install of $pkg threw", t)
            return CharterCore.InstallOutcome.TRANSIENT
        } finally {
            runCatching { context.unregisterReceiver(receiver) }
        }
    }

    companion object {
        private const val TAG = "DpmApkInstallOps"
        private const val RESULT_ACTION = "org.forgesworn.charter.INSTALL_RESULT"
        private const val COMMIT_TIMEOUT_SECS = 90L
    }
}

/** A scriptable install op for tests — records attempts, returns a set outcome. */
class FakeApkInstallOps(
    var outcome: CharterCore.InstallOutcome = CharterCore.InstallOutcome.OK,
) : ApkInstallOps {
    val attempts = mutableListOf<CharterCore.PendingInstall>()
    @Volatile private var failure: String? = null

    override fun lastFailure(): String? = failure

    override fun install(item: CharterCore.PendingInstall): CharterCore.InstallOutcome {
        failure = null
        attempts.add(item)
        return outcome
    }
}
