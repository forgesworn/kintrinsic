package org.forgesworn.charter.enforce

import android.util.Log
import java.io.File
import java.net.HttpURLConnection
import java.net.URL
import java.security.MessageDigest

/**
 * The url-sourced staging half of self-update (#44): fetch the archive the
 * guardian's `update` clause names, hashing WHILE streaming, and only place
 * it at `dest` when the digest equals the clause's pin — unverified bytes
 * never sit at the destination the installer reads. The installer then
 * independently re-verifies signing-cert continuity before commit (two pins,
 * both must hold).
 */
class UrlStager(
    /**
     * Schemes a redirect may land on: https only in production, so a
     * redirect can never downgrade the transport. Unit tests widen it to
     * reach a loopback http server.
     */
    private val redirectSchemes: Set<String> = setOf("https"),
    /** How long one staging run may take in all, across every source. Past it
     *  the download stops as a network failure, keeping what it has, and the
     *  next run resumes from there. */
    private val deadlineMs: Long = DEFAULT_DEADLINE_MS,
) {

    enum class StageResult {
        /** Downloaded and digest-verified; `dest` holds the bytes. */
        OK,

        /** The bytes hashed to something else — poisoned or corrupt. TERMINAL. */
        HASH_MISMATCH,

        /** Connect/read/HTTP failure — retry next tick. TRANSIENT. */
        NETWORK,
    }

    /**
     * Stage from the first of [urls] that serves bytes hashing to
     * [expectedSha256]. The clause names ONE url, and on 2026-08-27 that one
     * was a purged CDN path: every ward on 0.6.3 retried it (HTTP 404) every
     * tick for as long as the clause stood, while a healthy mirror it was never
     * told about sat next to it. The archive is content-addressed and pinned,
     * so ANY source that serves the right bytes is as good as the named one —
     * a wrong source fails closed on the hash, never open.
     *
     * Result: OK on the first success; otherwise HASH_MISMATCH only when EVERY
     * attempt served wrong bytes (a poisoned clause — TERMINAL), else NETWORK
     * (something was unreachable — retry next tick).
     */
    fun stageAny(
        urls: List<String>,
        expectedSha256: String,
        dest: File,
        maxBytes: Long = DEFAULT_MAX_BYTES,
    ): StageResult {
        var sawNetwork = false
        var sawMismatch = false
        val deadline = System.nanoTime() + deadlineMs * 1_000_000
        for (url in urls.distinct()) {
            when (stage(url, expectedSha256, dest, maxBytes, deadline)) {
                StageResult.OK -> return StageResult.OK
                StageResult.HASH_MISMATCH -> sawMismatch = true
                StageResult.NETWORK -> sawNetwork = true
            }
        }
        return if (sawMismatch && !sawNetwork) StageResult.HASH_MISMATCH else StageResult.NETWORK
    }

    /**
     * [maxBytes] caps the download: the artifact's size when the caller knows
     * it, else [DEFAULT_MAX_BYTES]. A body past the cap is aborted mid-stream
     * — before hashing completes — so an endless or inflated response can
     * never fill the device's storage. It cannot be the pinned archive, so it
     * counts as wrong bytes from that source.
     */
    fun stage(
        url: String,
        expectedSha256: String,
        dest: File,
        maxBytes: Long = DEFAULT_MAX_BYTES,
        deadlineNanos: Long = System.nanoTime() + deadlineMs * 1_000_000,
    ): StageResult {
        // A non-absolute destination can never be written to: an Android
        // process's working directory is `/`. Catch it HERE with a distinct
        // message rather than letting it surface as an ENOENT that reads like
        // a network fault and retries forever (2026-07-26, Robin's phone).
        val parent = dest.parentFile
        if (!dest.isAbsolute || parent == null) {
            Log.e(TAG, "stage $url: refusing a non-absolute destination ${dest.path}")
            return StageResult.NETWORK
        }
        if (!parent.isDirectory && !parent.mkdirs()) {
            Log.e(TAG, "stage $url: cannot create staging dir ${parent.path}")
            return StageResult.NETWORK
        }
        // A download cut short (a network drop, the deadline, a killed
        // process) leaves its bytes in a `.part` named by the pinned digest,
        // and the next run asks only for the rest. The archive is
        // content-addressed, so any source's rest will do; the whole is still
        // hashed before it is used. A `.part` left by another digest (an older
        // build's, perhaps larger) can never complete this one: it goes.
        val tmp = partFile(dest, expectedSha256)
        dropOtherParts(dest, tmp)
        val digest = MessageDigest.getInstance("SHA-256")
        var have = if (tmp.isFile) tmp.length() else 0L
        if (have > maxBytes) {
            tmp.delete()
            have = 0L
        }
        if (have > 0) {
            try {
                hashInto(tmp, digest)
            } catch (t: Exception) {
                Log.w(TAG, "stage $url: cannot read the partial download: ${t.message}")
                tmp.delete()
                digest.reset()
                have = 0L
            }
        }
        if (have > 0) {
            // A whole archive already here (the last run was cut off between
            // the last byte and the rename) is used as it is.
            val sofar = (digest.clone() as MessageDigest).digest().toHex()
            if (sofar == expectedSha256.lowercase()) {
                dest.delete()
                if (tmp.renameTo(dest)) return StageResult.OK
                Log.w(TAG, "stage $url: rename failed")
                tmp.delete()
                return StageResult.NETWORK
            }
            if (have >= maxBytes) {
                // At the cap and still not the archive: nothing can be added.
                tmp.delete()
                digest.reset()
                have = 0L
            }
        }
        var conn: HttpURLConnection? = null
        try {
            conn = openFollowing(url, have) ?: return StageResult.NETWORK
            val resumed = have > 0 && conn.responseCode == 206 &&
                rangeContinues(conn.getHeaderField("Content-Range"), have)
            if (have > 0 && !resumed && conn.responseCode != 200) {
                // 416, or a range that is not the rest of ours: what we hold
                // does not fit what is served, so start again from byte 0.
                Log.w(TAG, "stage $url: HTTP ${conn.responseCode} for a resume at $have; starting afresh")
                conn.disconnect()
                conn = null
                tmp.delete()
                have = 0L
                conn = openFollowing(url, 0L) ?: return StageResult.NETWORK
            }
            if (!resumed) {
                have = 0L
                digest.reset()
            }
            val declared = conn.contentLengthLong
            if (declared >= 0 && have + declared > maxBytes) {
                Log.e(TAG, "stage $url: declares ${have + declared} bytes, over the $maxBytes cap")
                tmp.delete()
                return StageResult.HASH_MISMATCH
            }
            var total = have
            var overCap = false
            var outOfTime = false
            conn.inputStream.use { input ->
                java.io.FileOutputStream(tmp, resumed).use { out ->
                    val buf = ByteArray(64 * 1024)
                    while (true) {
                        if (System.nanoTime() > deadlineNanos) {
                            outOfTime = true
                            break
                        }
                        val n = input.read(buf)
                        if (n < 0) break
                        total += n
                        if (total > maxBytes) {
                            overCap = true
                            break
                        }
                        digest.update(buf, 0, n)
                        out.write(buf, 0, n)
                    }
                }
            }
            if (overCap) {
                Log.e(TAG, "stage $url: body passed the $maxBytes-byte cap — aborted")
                tmp.delete()
                return StageResult.HASH_MISMATCH
            }
            if (outOfTime) {
                Log.w(TAG, "stage $url: out of time at $total bytes; resuming next run")
                return StageResult.NETWORK
            }
            if (declared >= 0 && total < have + declared) {
                // Cut short of what it declared: a dropped link, not wrong bytes.
                Log.w(TAG, "stage $url: cut off at $total of ${have + declared} bytes; resuming next run")
                return StageResult.NETWORK
            }
            val got = digest.digest().toHex()
            if (got != expectedSha256.lowercase()) {
                Log.e(TAG, "stage $url: sha256 $got != pinned $expectedSha256")
                tmp.delete()
                return StageResult.HASH_MISMATCH
            }
            dest.delete()
            if (!tmp.renameTo(dest)) {
                // Same directory, so a failed rename is an IO-level problem.
                Log.w(TAG, "stage $url: rename failed")
                tmp.delete()
                return StageResult.NETWORK
            }
            return StageResult.OK
        } catch (t: Exception) {
            // Kept for the next run to resume.
            Log.w(TAG, "stage $url: ${t.javaClass.simpleName}: ${t.message}")
            return StageResult.NETWORK
        } finally {
            conn?.disconnect()
        }
    }

    /**
     * Open [url] and follow at most [MAX_REDIRECTS] redirects BY HAND — the
     * platform's own following is off because it would cross schemes
     * silently. A GitHub Release download (the primary host) 302s once to
     * GitHub's asset CDN; up to 0.6.12 / 0.1.14 every redirect was refused and
     * such a source fell through to Blossom. Following is safe because the
     * bytes are pinned to the sha256 (and, at install, the signing cert)
     * whoever serves them; each hop must still land on an allowed scheme.
     * Returns a connection answering 200, or null (logged) for anything else.
     */
    private fun openFollowing(url: String, from: Long = 0L): HttpURLConnection? {
        var current = URL(url)
        for (hop in 0..MAX_REDIRECTS) {
            val conn = (current.openConnection() as HttpURLConnection).apply {
                connectTimeout = CONNECT_TIMEOUT_MS
                readTimeout = READ_TIMEOUT_MS
                instanceFollowRedirects = false
                if (from > 0) setRequestProperty("Range", "bytes=$from-")
            }
            val code = try {
                conn.responseCode
            } catch (t: Exception) {
                conn.disconnect()
                throw t
            }
            // A resume also hands back a 416 (or any 206): the caller decides
            // whether what it holds still fits.
            if (code == 200 || (from > 0 && (code == 206 || code == 416))) return conn
            val location = conn.getHeaderField("Location")
            conn.disconnect()
            if (code !in REDIRECT_CODES) {
                Log.w(TAG, "stage $url: HTTP $code from $current")
                return null
            }
            if (location.isNullOrBlank()) {
                Log.w(TAG, "stage $url: HTTP $code without a Location")
                return null
            }
            val next = URL(current, location)
            if (next.protocol.lowercase() !in redirectSchemes) {
                Log.w(TAG, "stage $url: refusing a redirect off https to $next")
                return null
            }
            if (hop == MAX_REDIRECTS) {
                Log.w(TAG, "stage $url: more than $MAX_REDIRECTS redirects")
                return null
            }
            current = next
        }
        return null
    }

    private fun hashInto(file: File, digest: MessageDigest) {
        file.inputStream().use { input ->
            val buf = ByteArray(64 * 1024)
            while (true) {
                val n = input.read(buf)
                if (n < 0) break
                digest.update(buf, 0, n)
            }
        }
    }

    /** Delete every `.part` for [dest] but [keep]: one per package at most. */
    private fun dropOtherParts(dest: File, keep: File) {
        val ours = Regex(Regex.escape(dest.name) + """(\.[0-9a-f]{64})?\.part""")
        dest.parentFile?.listFiles()?.forEach { f ->
            if (ours.matches(f.name) && f.name != keep.name) {
                Log.i(TAG, "dropping a stale partial download ${f.name}")
                f.delete()
            }
        }
    }

    companion object {
        private const val TAG = "UrlStager"

        /** Where the download of the archive pinned to [sha256] collects. */
        internal fun partFile(dest: File, sha256: String): File =
            File(dest.parentFile, "${dest.name}.${sha256.lowercase()}.part")

        /**
         * Whether a 206's `Content-Range` is the rest of the [have] bytes we
         * hold: it starts at our offset, and the whole is longer than that.
         */
        internal fun rangeContinues(contentRange: String?, have: Long): Boolean {
            val m = Regex("""^bytes (\d+)-(\d+)/(\d+|\*)$""").matchEntire(contentRange?.trim() ?: return false)
                ?: return false
            val start = m.groupValues[1].toLongOrNull() ?: return false
            val end = m.groupValues[2].toLongOrNull() ?: return false
            if (start != have || end < start) return false
            val total = m.groupValues[3]
            return total == "*" || (total.toLongOrNull() ?: return false) > have
        }

        private fun ByteArray.toHex(): String = joinToString("") { "%02x".format(it) }
        private const val CONNECT_TIMEOUT_MS = 15_000
        private const val READ_TIMEOUT_MS = 60_000

        /** The whole-run budget: well inside a poll's life, and long enough
         *  for most of an update on a slow link; the rest resumes next run. */
        const val DEFAULT_DEADLINE_MS: Long = 8 * 60_000L

        /**
         * The download cap when the caller has no signed size to hold the
         * bytes to (the `update` clause and the shell bridge carry none).
         */
        const val DEFAULT_MAX_BYTES: Long = 256L * 1024 * 1024

        /** Redirect hops one source may take; a GitHub download needs one. */
        const val MAX_REDIRECTS = 5
        private val REDIRECT_CODES = setOf(301, 302, 303, 307, 308)

        /**
         * The Blossom servers releases are published to
         * (scripts/release/publish-release.mjs DEFAULT_BLOSSOM). Keep in sync
         * with the carrier's ApkStager.
         */
        internal val BLOSSOM_SERVERS = listOf("https://nostr.download", "https://blossom.primal.net")

        /**
         * Canonical content-addressed URLs (BUD-01 `https://server/<sha>[.ext]`)
         * for an archive pinned to [sha256] — where the bytes live regardless
         * of what the clause named. Extension-bearing first: blossom.primal.net
         * serves `<sha>.apk` direct-200 where the bare form redirects, and this
         * stager refuses redirects. Empty for a malformed pin.
         */
        fun contentAddressedFallbacks(sha256: String): List<String> {
            val sha = sha256.lowercase()
            if (!Regex("^[0-9a-f]{64}$").matches(sha)) return emptyList()
            return BLOSSOM_SERVERS.flatMap { listOf("$it/$sha.apk", "$it/$sha") }
        }
    }
}
