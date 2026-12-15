package org.forgesworn.mycharter.web

import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Test

class BackupSaverTest {
    private val launched = mutableListOf<String>()
    private val written = mutableMapOf<String, ByteArray>()
    private val discarded = mutableListOf<String>()
    private var clock = 1_000L
    /** Sizes the provider reports; a document not listed has an unknown size. */
    private val sizes = mutableMapOf<String, Long>()

    private fun saver(failWrite: Boolean = false) = BackupSaver<String>(
        launch = { launched += it },
        write = { doc, bytes ->
            if (failWrite) throw java.io.IOException("disk full")
            written[doc] = bytes.copyOf()
        },
        discard = { discarded += it },
        size = { sizes[it] },
        now = { clock },
    )

    private val lost = """{"phase":"failed","error":"Nothing was saved: the backup was no longer held when the file was picked. Save it again."}"""

    @Test fun aPickerThatNeverAnswersFailsInsteadOfStayingBusy() {
        val s = saver()
        s.begin("A", "a.txt")
        assertEquals("busy", s.begin("B", "b.txt"))
        clock += BackupSaver.PICK_TIMEOUT_MS
        assertEquals("""{"phase":"failed","error":"The file picker didn't answer."}""", s.stateJson())
        assertEquals("started", s.begin("B", "b.txt"))
    }

    @Test fun aLateAnswerAfterTheTimeoutWritesNothingAndRemovesTheEmptyFile() {
        val s = saver()
        s.begin("A", "a.txt")
        clock += BackupSaver.PICK_TIMEOUT_MS
        sizes["doc1"] = 0L
        s.onPicked("doc1")
        assertEquals(emptyMap<String, ByteArray>(), written)
        assertEquals(listOf("doc1"), discarded)
        assertEquals(lost, s.stateJson())
    }

    @Test fun aLateAnswerNeverDeletesAFileThatMayBeAnEarlierBackup() {
        val s = saver()
        s.begin("A", "a.txt")
        clock += BackupSaver.PICK_TIMEOUT_MS
        sizes["old-backup"] = 412L
        s.onPicked("old-backup")
        s.onPicked("unknown-size")
        assertEquals(emptyList<String>(), discarded)
        assertEquals(lost, s.stateJson())
    }

    @Test fun aLateAnswerDoesNotLeaveAnEarlierSaveLookingLikeThisOne() {
        val s = saver()
        s.begin("A", "a.txt")
        s.onPicked("doc1")
        assertEquals("""{"phase":"saved","error":null}""", s.stateJson())
        s.onPicked("doc2")
        assertEquals(lost, s.stateJson())
        assertEquals(emptyList<String>(), discarded)
    }

    @Test fun aFailedWriteLeavesAFileWithAnythingInIt() {
        val s = saver(failWrite = true)
        s.begin("BACKUP", "x.txt")
        s.onPicked("doc1")
        assertEquals(emptyList<String>(), discarded)
        sizes["doc2"] = 0L
        s.begin("BACKUP", "x.txt")
        s.onPicked("doc2")
        assertEquals(listOf("doc2"), discarded)
    }

    @Test fun savedOnlyOnceTheBytesAreWritten() {
        val s = saver()
        assertEquals("started", s.begin("BACKUP", "kintrinsic-guardian-backup.txt"))
        assertEquals("""{"phase":"picking","error":null}""", s.stateJson())
        s.onPicked("doc1")
        assertEquals("""{"phase":"saved","error":null}""", s.stateJson())
        assertArrayEquals("BACKUP".toByteArray(), written["doc1"])
        assertEquals(listOf("kintrinsic-guardian-backup.txt"), launched)
    }

    @Test fun backingOutOfThePickerIsCancelledNotSaved() {
        val s = saver()
        s.begin("BACKUP", "x.txt")
        s.onPicked(null)
        assertEquals("""{"phase":"cancelled","error":null}""", s.stateJson())
        assertEquals(emptyMap<String, ByteArray>(), written)
    }

    @Test fun aFailedWriteIsFailedNotSaved() {
        val s = saver(failWrite = true)
        s.begin("BACKUP", "x.txt")
        s.onPicked("doc1")
        assertEquals("""{"phase":"failed","error":"Couldn't write the file."}""", s.stateJson())
    }

    @Test fun oneSaveAtATime() {
        val s = saver()
        s.begin("A", "a.txt")
        assertEquals("busy", s.begin("B", "b.txt"))
        s.onPicked("doc1")
        assertArrayEquals("A".toByteArray(), written["doc1"])
        assertEquals("started", s.begin("B", "b.txt"))
    }

    @Test fun anAnswerNobodyAskedForSavesNothingAndSaysSo() {
        val s = saver()
        sizes["doc1"] = 0L
        s.onPicked("doc1")
        assertEquals(lost, s.stateJson())
        assertEquals(emptyMap<String, ByteArray>(), written)
        assertEquals(listOf("doc1"), discarded)
    }

    @Test fun theSuggestedNameIsAPlainFileName() {
        assertEquals("mybackup1.txt", BackupSaver.safeName("my backup/1.txt"))
        assertEquals(BackupSaver.DEFAULT_NAME, BackupSaver.safeName("../back up.txt"))
        assertEquals(BackupSaver.DEFAULT_NAME, BackupSaver.safeName("../"))
        assertEquals(BackupSaver.DEFAULT_NAME, BackupSaver.safeName(""))
    }
}
