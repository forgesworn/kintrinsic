package org.forgesworn.charter.enforce

import org.forgesworn.charter.native.CharterCore.InstallOutcome
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Test
import java.io.File
import java.nio.file.Files

/** An archive is checked and installed from one private copy, so a file
 *  swapped in the staging drop after the check is never what is installed. */
class VerifiedInstallTest {
    private val good = "good archive".toByteArray()
    private val evil = "swapped archive".toByteArray()

    private fun dirs(): Pair<File, File> {
        val root = Files.createTempDirectory("verified-install").toFile()
        return File(root, "external/app.apk").apply { parentFile!!.mkdirs(); writeBytes(good) } to
            File(root, "private/app.apk")
    }

    private fun signersOf(f: File) = setOf(if (f.readBytes().contentEquals(good)) "aa" else "bb")

    @Test
    fun `a swap after the check is not what gets installed`() {
        val (source, copy) = dirs()
        var installed: ByteArray? = null
        val v = verifiedInstall(
            source, copy, sha256Of(source), "AA", 3,
            signers = { f ->
                // The ward's script swaps the drop the moment it is checked.
                source.writeBytes(evil)
                signersOf(f)
            },
            archiveVersion = { 3 },
            commit = { f -> installed = f.readBytes(); InstallOutcome.OK },
        )
        assertEquals(InstallOutcome.OK, v.outcome)
        assertArrayEquals(good, installed)
        assertFalse("the private copy is cleaned up", copy.exists())
    }

    @Test
    fun `a wrong signer, hash or older version is refused for good`() {
        val (source, copy) = dirs()
        fun run(sha: String?, signer: String, version: Long) = verifiedInstall(
            source, copy, sha, signer, 5,
            signers = ::signersOf,
            archiveVersion = { version },
            commit = { InstallOutcome.OK },
        )
        assertEquals(InstallOutcome.TERMINAL, run(sha256Of(source), "bb", 5).outcome)
        assertEquals(InstallOutcome.TERMINAL, run("00".repeat(32), "aa", 5).outcome)
        val older = run(sha256Of(source), "aa", 4)
        assertEquals(InstallOutcome.TERMINAL, older.outcome)
        assertEquals(true, older.failure?.contains("older version"))
        assertEquals(InstallOutcome.OK, run(sha256Of(source), "aa", 5).outcome)
    }

    @Test
    fun `a staged file over the download cap is refused for good, and not copied whole`() {
        val (source, copy) = dirs()
        source.writeBytes(ByteArray(200_000) { 1 })
        var committed = false
        var copiedSize = -1L
        val v = verifiedInstall(
            source, copy, null, "aa", null,
            signers = { f -> copiedSize = f.length(); setOf("aa") },
            archiveVersion = { 1 },
            commit = { committed = true; InstallOutcome.OK },
            maxBytes = 100_000,
        )
        assertEquals(InstallOutcome.TERMINAL, v.outcome)
        assertEquals(-1L, copiedSize)
        assertFalse(committed)
        assertFalse(copy.exists())
        // At the cap it goes through, hashed as it was copied.
        source.writeBytes(ByteArray(100_000) { 1 })
        val ok = verifiedInstall(
            source, copy, sha256Of(source), "aa", null,
            signers = { setOf("aa") },
            archiveVersion = { 1 },
            commit = { InstallOutcome.OK },
            maxBytes = 100_000,
        )
        assertEquals(InstallOutcome.OK, ok.outcome)
    }
}
