package org.forgesworn.charter.enforce

import java.io.File
import java.net.ServerSocket
import java.security.MessageDigest
import org.junit.After
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test

/** The url-sourced staging half of self-update (#44): download, pin the
 *  archive sha256, and never leave unverified bytes at the destination.
 *  Local server = a raw ServerSocket speaking just enough HTTP/1.1 (same
 *  pattern as HotspotProxyTest — android.jar has no com.sun httpserver). */
class UrlStagerTest {

    private lateinit var server: ServerSocket
    private lateinit var serverThread: Thread
    private lateinit var tmpDir: File
    /** Every `Range: bytes=N-` the server was asked for. */
    private val ranges = java.util.concurrent.CopyOnWriteArrayList<Int>()
    private val payload = ByteArray(300_000) { (it % 251).toByte() }
    private val payloadSha = MessageDigest.getInstance("SHA-256")
        .digest(payload)
        .joinToString("") { "%02x".format(it) }

    @Before
    fun setUp() {
        tmpDir = File.createTempFile("stager", "").apply { delete(); mkdirs() }
        server = ServerSocket(0)
        serverThread = Thread {
            try {
                while (true) {
                    val sock = server.accept()
                    Thread {
                        sock.use { s ->
                            val reader = s.getInputStream().bufferedReader()
                            val requestLine = reader.readLine() ?: return@use
                            // Drain headers to the blank line, keeping any Range.
                            var rangeFrom: Int? = null
                            while (true) {
                                val l = reader.readLine() ?: break
                                if (l.isEmpty()) break
                                if (l.startsWith("Range: bytes=")) {
                                    rangeFrom = l.removePrefix("Range: bytes=").substringBefore('-').toIntOrNull()
                                }
                            }
                            if (rangeFrom != null) ranges += rangeFrom
                            val out = s.getOutputStream()
                            val path = requestLine.split(" ").getOrNull(1) ?: ""
                            // A GitHub Release download 302s to its asset CDN;
                            // these stand in for that hop (and its failure modes).
                            val redirectTo = when (path) {
                                "/redirect" -> "/apk"
                                "/redirect-abs" -> "http://127.0.0.1:${server.localPort}/apk"
                                "/redirect-wrong" -> "/wrong-bytes"
                                "/redirect-missing" -> "/missing"
                                "/loop" -> "/loop"
                                else -> null
                            }
                            if (redirectTo != null) {
                                out.write(
                                    ("HTTP/1.1 302 Found\r\n" +
                                        "Location: $redirectTo\r\n" +
                                        "Content-Length: 0\r\n" +
                                        "Connection: close\r\n\r\n").toByteArray(),
                                )
                            } else if (path == "/cut") {
                                // Declares the whole, sends half, hangs up.
                                out.write(
                                    ("HTTP/1.1 200 OK\r\nContent-Length: ${payload.size}\r\n" +
                                        "Connection: close\r\n\r\n").toByteArray(),
                                )
                                out.write(payload, 0, payload.size / 2)
                            } else if (path == "/slow") {
                                out.write(
                                    ("HTTP/1.1 200 OK\r\nContent-Length: ${payload.size}\r\n" +
                                        "Connection: close\r\n\r\n").toByteArray(),
                                )
                                out.write(payload, 0, 1000)
                                out.flush()
                                Thread.sleep(1500)
                                runCatching { out.write(payload, 1000, payload.size - 1000) }
                            } else if (path == "/ranged" && rangeFrom != null && rangeFrom!! >= payload.size) {
                                out.write(
                                    ("HTTP/1.1 416 Range Not Satisfiable\r\n" +
                                        "Content-Range: bytes */${payload.size}\r\n" +
                                        "Content-Length: 0\r\n" +
                                        "Connection: close\r\n\r\n").toByteArray(),
                                )
                            } else if (path == "/offrange" && rangeFrom != null) {
                                // A broken server: answers any range with the whole, as a 206.
                                out.write(
                                    ("HTTP/1.1 206 Partial Content\r\n" +
                                        "Content-Range: bytes 0-${payload.size - 1}/${payload.size}\r\n" +
                                        "Content-Length: ${payload.size}\r\n" +
                                        "Connection: close\r\n\r\n").toByteArray(),
                                )
                                out.write(payload)
                            } else if (path == "/ranged" && rangeFrom != null) {
                                val from = rangeFrom!!
                                out.write(
                                    ("HTTP/1.1 206 Partial Content\r\n" +
                                        "Content-Range: bytes $from-${payload.size - 1}/${payload.size}\r\n" +
                                        "Content-Length: ${payload.size - from}\r\n" +
                                        "Connection: close\r\n\r\n").toByteArray(),
                                )
                                out.write(payload, from, payload.size - from)
                            } else if (path == "/ranged" || path == "/offrange") {
                                out.write(
                                    ("HTTP/1.1 200 OK\r\nContent-Length: ${payload.size}\r\n" +
                                        "Connection: close\r\n\r\n").toByteArray(),
                                )
                                out.write(payload)
                            } else if (path == "/nolength") {
                                // No Content-Length: only the streaming cap can stop it.
                                out.write("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".toByteArray())
                                out.write(payload)
                            } else if (requestLine.startsWith("GET /apk")) {
                                out.write(
                                    ("HTTP/1.1 200 OK\r\n" +
                                        "Content-Length: ${payload.size}\r\n" +
                                        "Connection: close\r\n\r\n").toByteArray(),
                                )
                                out.write(payload)
                            } else if (requestLine.startsWith("GET /wrong-bytes")) {
                                val bad = ByteArray(1000) { 7 }
                                out.write(
                                    ("HTTP/1.1 200 OK\r\n" +
                                        "Content-Length: ${bad.size}\r\n" +
                                        "Connection: close\r\n\r\n").toByteArray(),
                                )
                                out.write(bad)
                            } else {
                                out.write(
                                    ("HTTP/1.1 404 Not Found\r\n" +
                                        "Content-Length: 0\r\n" +
                                        "Connection: close\r\n\r\n").toByteArray(),
                                )
                            }
                            out.flush()
                        }
                    }.start()
                }
            } catch (_: Exception) {
                // server closed — test teardown
            }
        }
        serverThread.start()
    }

    @After
    fun tearDown() {
        server.close()
        serverThread.join(2_000)
        tmpDir.deleteRecursively()
    }

    private fun url(path: String) = "http://127.0.0.1:${server.localPort}$path"

    @Test
    fun stagesAndVerifiesMatchingHash() {
        val dest = File(tmpDir, "org.forgesworn.charter.apk")
        val r = UrlStager().stage(url("/apk"), payloadSha, dest)
        assertEquals(UrlStager.StageResult.OK, r)
        assertTrue(dest.exists())
        assertArrayEquals(payload, dest.readBytes())
    }

    @Test
    fun deletesOnHashMismatch() {
        val dest = File(tmpDir, "org.forgesworn.charter.apk")
        val wrong = "0".repeat(64)
        val r = UrlStager().stage(url("/apk"), wrong, dest)
        assertEquals(UrlStager.StageResult.HASH_MISMATCH, r)
        assertFalse("unverified bytes must never remain", dest.exists())
    }

    @Test
    fun httpErrorIsNetwork() {
        val dest = File(tmpDir, "org.forgesworn.charter.apk")
        val r = UrlStager().stage(url("/missing"), payloadSha, dest)
        assertEquals(UrlStager.StageResult.NETWORK, r)
        assertFalse(dest.exists())
    }

    @Test
    fun connectionRefusedIsNetwork() {
        // A port nothing listens on: bind + close to reserve a dead one.
        val dead = ServerSocket(0).use { it.localPort }
        val dest = File(tmpDir, "org.forgesworn.charter.apk")
        val r = UrlStager().stage("http://127.0.0.1:$dead/apk", payloadSha, dest)
        assertEquals(UrlStager.StageResult.NETWORK, r)
        assertFalse(dest.exists())
    }

    @Test
    fun staleDestinationIsReplaced() {
        val dest = File(tmpDir, "org.forgesworn.charter.apk")
        dest.writeBytes(ByteArray(10) { 1 })
        val r = UrlStager().stage(url("/apk"), payloadSha, dest)
        assertEquals(UrlStager.StageResult.OK, r)
        assertArrayEquals(payload, dest.readBytes())
    }

    // --- stageAny: the 2026-08-27 lesson — a dead named url must not strand a ward ---

    @Test
    fun stageAnyFallsThroughADeadMirrorToAGoodOne() {
        val dest = File(tmpDir, "org.forgesworn.charter.apk")
        val r = UrlStager().stageAny(listOf(url("/missing"), url("/apk")), payloadSha, dest)
        assertEquals(UrlStager.StageResult.OK, r)
        assertArrayEquals(payload, dest.readBytes())
    }

    @Test
    fun stageAnyStopsAtTheFirstSuccess() {
        val dest = File(tmpDir, "org.forgesworn.charter.apk")
        val dead = ServerSocket(0).use { it.localPort }
        // A refused connection AFTER the good mirror must never be reached; if
        // it were, it would still not change the outcome — but the test pins
        // the ordering by putting the good mirror first.
        val r = UrlStager().stageAny(listOf(url("/apk"), "http://127.0.0.1:$dead/apk"), payloadSha, dest)
        assertEquals(UrlStager.StageResult.OK, r)
    }

    @Test
    fun stageAnyIsNetworkWhenEveryMirrorIsDead() {
        val dest = File(tmpDir, "org.forgesworn.charter.apk")
        val r = UrlStager().stageAny(listOf(url("/missing"), url("/gone")), payloadSha, dest)
        assertEquals(UrlStager.StageResult.NETWORK, r)
        assertFalse(dest.exists())
    }

    @Test
    fun stageAnyIsTerminalOnlyWhenEveryMirrorServesWrongBytes() {
        val dest = File(tmpDir, "org.forgesworn.charter.apk")
        val wrong = "0".repeat(64)
        assertEquals(
            UrlStager.StageResult.HASH_MISMATCH,
            UrlStager().stageAny(listOf(url("/apk"), url("/apk")), wrong, dest),
        )
        // A mismatch beside an unreachable mirror is NOT terminal: the poisoned
        // one is not proof the pin is wrong while another source is unknown.
        assertEquals(
            UrlStager.StageResult.NETWORK,
            UrlStager().stageAny(listOf(url("/apk"), url("/missing")), wrong, dest),
        )
        assertFalse(dest.exists())
    }

    @Test
    fun stageAnyRecoversFromAPoisonedNamedUrl() {
        // The clause's url serves wrong bytes; a fallback serves the pinned ones.
        val dest = File(tmpDir, "org.forgesworn.charter.apk")
        val r = UrlStager().stageAny(listOf(url("/wrong-bytes"), url("/apk")), payloadSha, dest)
        assertEquals(UrlStager.StageResult.OK, r)
        assertArrayEquals(payload, dest.readBytes())
    }

    @Test
    fun contentAddressedFallbacksAreCanonicalBlossomAddresses() {
        val sha = "a1ea84592cccd0e0356c1183c62d81d59c007bb8ce3b26f401c2500a122f768c"
        val urls = UrlStager.contentAddressedFallbacks(sha.uppercase())
        assertEquals(
            listOf(
                "https://nostr.download/$sha.apk",
                "https://nostr.download/$sha",
                "https://blossom.primal.net/$sha.apk",
                "https://blossom.primal.net/$sha",
            ),
            urls,
        )
        assertTrue(UrlStager.contentAddressedFallbacks("not-a-sha").isEmpty())
        assertTrue(UrlStager.contentAddressedFallbacks("").isEmpty())
    }

    // --- redirects: GitHub Releases (the primary host) answer 302 ---

    /** A stager that may follow redirects onto the loopback http test server. */
    private fun following() = UrlStager(redirectSchemes = setOf("https", "http"))

    @Test
    fun followsARedirectAndStillPinsTheHash() {
        val dest = File(tmpDir, "org.forgesworn.charter.apk")
        assertEquals(UrlStager.StageResult.OK, following().stage(url("/redirect"), payloadSha, dest))
        assertArrayEquals(payload, dest.readBytes())
        dest.delete()
        assertEquals(UrlStager.StageResult.OK, following().stage(url("/redirect-abs"), payloadSha, dest))
        assertArrayEquals(payload, dest.readBytes())
    }

    @Test
    fun aRedirectOffHttpsIsRefusedInProduction() {
        // The default policy is https-only: this hop lands on http, so it is
        // NETWORK and nothing is fetched — never a downgrade.
        val dest = File(tmpDir, "org.forgesworn.charter.apk")
        assertEquals(UrlStager.StageResult.NETWORK, UrlStager().stage(url("/redirect"), payloadSha, dest))
        assertFalse(dest.exists())
    }

    @Test
    fun aRedirectLoopIsBounded() {
        val dest = File(tmpDir, "org.forgesworn.charter.apk")
        assertEquals(UrlStager.StageResult.NETWORK, following().stage(url("/loop"), payloadSha, dest))
        assertFalse(dest.exists())
    }

    @Test
    fun wrongBytesBehindARedirectAreAMismatch() {
        val dest = File(tmpDir, "org.forgesworn.charter.apk")
        assertEquals(
            UrlStager.StageResult.HASH_MISMATCH,
            following().stage(url("/redirect-wrong"), payloadSha, dest),
        )
        assertFalse("unverified bytes must never remain", dest.exists())
    }

    @Test
    fun stageAnyTriesGithubFirstThenFallsBackToBlossom() {
        // GitHub (named first) redirects to a dead asset → the Blossom mirror.
        val dest = File(tmpDir, "org.forgesworn.charter.apk")
        val r = following().stageAny(listOf(url("/redirect-missing"), url("/apk")), payloadSha, dest)
        assertEquals(UrlStager.StageResult.OK, r)
        assertArrayEquals(payload, dest.readBytes())
    }

    @Test
    fun stageAnyMovesOnWhenTheFirstSourceServesWrongBytesViaRedirect() {
        val dest = File(tmpDir, "org.forgesworn.charter.apk")
        val r = following().stageAny(listOf(url("/redirect-wrong"), url("/apk")), payloadSha, dest)
        assertEquals(UrlStager.StageResult.OK, r)
        assertArrayEquals(payload, dest.readBytes())
    }

    @Test
    fun aFieldedStyleSourceListStillReachesBlossomWhenGithubIsRefused() {
        // What a redirect-refusing path sees: GitHub's hop is refused, the
        // next source serves the pinned bytes directly.
        val dest = File(tmpDir, "org.forgesworn.charter.apk")
        val r = UrlStager().stageAny(listOf(url("/redirect"), url("/apk")), payloadSha, dest)
        assertEquals(UrlStager.StageResult.OK, r)
    }

    // --- byte cap: an inflated or endless body never fills storage ---

    @Test
    fun aDeclaredLengthOverTheCapIsRefusedBeforeReading() {
        val dest = File(tmpDir, "org.forgesworn.charter.apk")
        val r = UrlStager().stage(url("/apk"), payloadSha, dest, maxBytes = 1_000)
        assertEquals(UrlStager.StageResult.HASH_MISMATCH, r)
        assertFalse(dest.exists())
        assertFalse(UrlStager.partFile(dest, payloadSha).exists())
    }

    @Test
    fun anUndeclaredBodyIsAbortedMidStreamAtTheCap() {
        val dest = File(tmpDir, "org.forgesworn.charter.apk")
        val r = UrlStager().stage(url("/nolength"), payloadSha, dest, maxBytes = 1_000)
        assertEquals(UrlStager.StageResult.HASH_MISMATCH, r)
        assertFalse(dest.exists())
        assertFalse(UrlStager.partFile(dest, payloadSha).exists())
        // At or under the cap the same body stages fine.
        val ok = UrlStager().stage(url("/nolength"), payloadSha, dest, maxBytes = payload.size.toLong())
        assertEquals(UrlStager.StageResult.OK, ok)
        assertArrayEquals(payload, dest.readBytes())
    }

    @Test
    fun everyOversizeSourceIsTerminalAndTheDefaultCapIs256MiB() {
        val dest = File(tmpDir, "org.forgesworn.charter.apk")
        assertEquals(256L * 1024 * 1024, UrlStager.DEFAULT_MAX_BYTES)
        val r = UrlStager().stageAny(listOf(url("/nolength"), url("/apk")), payloadSha, dest, maxBytes = 1_000)
        assertEquals(UrlStager.StageResult.HASH_MISMATCH, r)
        assertFalse(dest.exists())
    }

    // --- resume and deadline: a slow link still gets there ---

    @Test
    fun aCutDownloadResumesFromWhereItStopped() {
        val dest = File(tmpDir, "org.forgesworn.charter.apk")
        val cut = UrlStager().stage(url("/cut"), payloadSha, dest)
        assertEquals(UrlStager.StageResult.NETWORK, cut)
        val part = UrlStager.partFile(dest, payloadSha)
        assertEquals(payload.size / 2L, part.length())
        val r = UrlStager().stage(url("/ranged"), payloadSha, dest)
        assertEquals(UrlStager.StageResult.OK, r)
        assertEquals(listOf(payload.size / 2), ranges.toList())
        assertArrayEquals(payload, dest.readBytes())
        assertFalse(part.exists())
    }

    @Test
    fun aRunOutOfTimeStopsAndKeepsWhatItHas() {
        val dest = File(tmpDir, "org.forgesworn.charter.apk")
        val r = UrlStager(redirectSchemes = setOf("http"), deadlineMs = 300)
            .stageAny(listOf(url("/slow")), payloadSha, dest)
        assertEquals(UrlStager.StageResult.NETWORK, r)
        assertFalse(dest.exists())
        assertTrue(UrlStager.partFile(dest, payloadSha).length() >= 1000)
        // The next run picks up the rest.
        assertEquals(UrlStager.StageResult.OK, UrlStager().stage(url("/ranged"), payloadSha, dest))
        assertArrayEquals(payload, dest.readBytes())
    }

    // --- a leftover partial download never strands an update ---

    @Test
    fun aLeftoverPartFromAnotherArchiveIsDroppedAndTheDownloadStartsAfresh() {
        val dest = File(tmpDir, "org.forgesworn.charter.apk")
        // An older build's partial (larger than this one) and a pre-digest one.
        val older = UrlStager.partFile(dest, "a".repeat(64)).apply { writeBytes(ByteArray(400_000) { 1 }) }
        val legacy = File(tmpDir, "org.forgesworn.charter.apk.part").apply { writeBytes(ByteArray(10) { 2 }) }
        val other = File(tmpDir, "org.other.apk.part").apply { writeBytes(ByteArray(10) { 3 }) }
        val r = UrlStager().stage(url("/ranged"), payloadSha, dest)
        assertEquals(UrlStager.StageResult.OK, r)
        assertTrue(ranges.isEmpty())
        assertArrayEquals(payload, dest.readBytes())
        assertFalse(older.exists())
        assertFalse(legacy.exists())
        assertTrue(other.exists())
    }

    @Test
    fun aPartThatTheServerCannotContinueIsRefetchedInTheSameAttempt() {
        val dest = File(tmpDir, "org.forgesworn.charter.apk")
        // Our own digest's part, but longer than the archive: the server says 416.
        val part = UrlStager.partFile(dest, payloadSha)
        part.writeBytes(payload + ByteArray(5_000) { 9 })
        val r = UrlStager().stage(url("/ranged"), payloadSha, dest)
        assertEquals(UrlStager.StageResult.OK, r)
        assertEquals(listOf(payload.size + 5_000), ranges.toList())
        assertArrayEquals(payload, dest.readBytes())
        assertFalse(part.exists())
    }

    @Test
    fun aRangeThatDoesNotStartAtOurOffsetIsRefetchedFromTheStart() {
        val dest = File(tmpDir, "org.forgesworn.charter.apk")
        val part = UrlStager.partFile(dest, payloadSha)
        part.writeBytes(payload.copyOfRange(0, 1_000))
        val r = UrlStager().stage(url("/offrange"), payloadSha, dest)
        assertEquals(UrlStager.StageResult.OK, r)
        assertEquals(listOf(1_000), ranges.toList())
        assertArrayEquals(payload, dest.readBytes())
    }

    @Test
    fun aCompletePartIsVerifiedAndUsedWithoutFetching() {
        val dest = File(tmpDir, "org.forgesworn.charter.apk")
        UrlStager.partFile(dest, payloadSha).writeBytes(payload)
        val r = UrlStager().stage(url("/missing"), payloadSha, dest)
        assertEquals(UrlStager.StageResult.OK, r)
        assertTrue(ranges.isEmpty())
        assertArrayEquals(payload, dest.readBytes())
    }

    @Test
    fun aContentRangeContinuesOnlyFromOurOffsetIntoALongerWhole() {
        assertTrue(UrlStager.rangeContinues("bytes 100-299/300", 100))
        assertTrue(UrlStager.rangeContinues("bytes 100-299/*", 100))
        assertFalse(UrlStager.rangeContinues("bytes 0-299/300", 100))
        assertFalse(UrlStager.rangeContinues("bytes 100-99/100", 100))
        assertFalse(UrlStager.rangeContinues("bytes 100-150/100", 100))
        assertFalse(UrlStager.rangeContinues("bytes */300", 100))
        assertFalse(UrlStager.rangeContinues(null, 100))
    }
}
