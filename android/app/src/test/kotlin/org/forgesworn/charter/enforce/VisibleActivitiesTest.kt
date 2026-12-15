package org.forgesworn.charter.enforce

import android.app.usage.UsageEvents.Event
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

/** Picture-in-picture and split screen show more than the latest resumed app:
 *  every visible one is reported, so its group is charged. */
class VisibleActivitiesTest {

    @Test
    fun `a picture-in-picture video stays visible behind the app opened over it`() {
        val v = VisibleActivities()
        v.feed(Event.ACTIVITY_RESUMED, "com.video", "Player")
        // Into picture-in-picture: paused, still showing; then notes opens.
        v.feed(Event.ACTIVITY_PAUSED, "com.video", "Player")
        v.feed(Event.ACTIVITY_RESUMED, "com.notes", "Main")
        assertEquals(listOf("com.notes", "com.video"), v.packages())
        // Closed: stopped, gone.
        v.feed(Event.ACTIVITY_STOPPED, "com.video", "Player")
        assertEquals(listOf("com.notes"), v.packages())
    }

    @Test
    fun `split screen keeps both resumed, and an ordinary switch drops the old one`() {
        val v = VisibleActivities()
        v.feed(Event.ACTIVITY_RESUMED, "com.game", "Main")
        v.feed(Event.ACTIVITY_RESUMED, "com.notes", "Main")
        assertEquals(setOf("com.game", "com.notes"), v.packages().toSet())
        v.feed(Event.ACTIVITY_PAUSED, "com.game", "Main")
        v.feed(Event.ACTIVITY_STOPPED, "com.game", "Main")
        assertEquals(listOf("com.notes"), v.packages())
    }

    // --- reading events: late-stored ones, failures and resets ---

    private fun row(ts: Long, type: Int, pkg: String, cls: String = "Main") = VisibleUsageReader.Row(ts, type, pkg, cls)

    /** A usage store whose rows can be added after the stamps they carry. */
    private class Store {
        val rows = mutableListOf<VisibleUsageReader.Row>()
        val froms = mutableListOf<Long>()
        var fail = false
        val query: (Long, Long) -> List<VisibleUsageReader.Row> = { from, to ->
            froms += from
            if (fail) throw IllegalStateException("read failed")
            rows.filter { it.timeStamp in from..to }.sortedBy { it.timeStamp }
        }
    }

    @Test
    fun `an event stored after a read that its stamp falls before is still fed`() {
        val store = Store()
        val reader = VisibleUsageReader()
        store.rows += row(50_000, Event.ACTIVITY_RESUMED, "com.video")
        store.rows += row(60_000, Event.ACTIVITY_PAUSED, "com.video")
        store.rows += row(61_000, Event.ACTIVITY_RESUMED, "com.notes")
        assertEquals("com.notes", reader.read(70_000, store.query))
        assertEquals(listOf("com.notes", "com.video"), reader.packages())
        // The video closes at 99 s, but the event lands only after the read at 100 s.
        assertEquals(null, reader.read(100_000, store.query))
        store.rows += row(99_000, Event.ACTIVITY_STOPPED, "com.video")
        reader.read(105_000, store.query)
        assertEquals(listOf("com.notes"), reader.packages())
        // Read again over the same stretch: nothing fed twice changes the set.
        reader.read(106_000, store.query)
        assertEquals(listOf("com.notes"), reader.packages())
    }

    @Test
    fun `a failed read drops the set and the next rebuilds it from the long look back`() {
        val store = Store()
        val reader = VisibleUsageReader()
        val start = VisibleUsageReader.VISIBLE_LOOKBACK_MS
        store.rows += row(start + 1_000, Event.ACTIVITY_RESUMED, "com.video")
        store.rows += row(start + 2_000, Event.ACTIVITY_PAUSED, "com.video")
        store.rows += row(start + 3_000, Event.ACTIVITY_RESUMED, "com.notes")
        reader.read(start + 5_000, store.query)
        assertEquals(listOf("com.notes", "com.video"), reader.packages())
        store.fail = true
        assertTrue(runCatching { reader.read(start + 20_000, store.query) }.isFailure)
        assertEquals(emptyList<String>(), reader.packages())
        store.fail = false
        reader.read(start + 40_000, store.query)
        assertEquals(40_000L, store.froms.last())
        assertEquals(listOf("com.notes", "com.video"), reader.packages())
    }

    @Test
    fun `a reset forgets the set and the next read looks back hours`() {
        val store = Store()
        val reader = VisibleUsageReader()
        val start = VisibleUsageReader.VISIBLE_LOOKBACK_MS
        store.rows += row(start + 1_000, Event.ACTIVITY_RESUMED, "com.game")
        reader.read(start + 5_000, store.query)
        reader.read(start + 30_000, store.query)
        assertEquals(start + 5_000 - VisibleUsageReader.OVERLAP_MS, store.froms.last())
        reader.reset()
        assertEquals(emptyList<String>(), reader.packages())
        reader.read(start + 60_000, store.query)
        assertEquals(60_000L, store.froms.last())
        assertEquals(listOf("com.game"), reader.packages())
    }

    @Test
    fun `the set is dropped on the way into usage access or the screen off, and rebuilt on the way out`() {
        assertFalse(visibleResetWanted(usageAccess = true, screenOn = true, wasOk = true))
        assertTrue(visibleResetWanted(usageAccess = true, screenOn = false, wasOk = true))
        assertTrue(visibleResetWanted(usageAccess = false, screenOn = true, wasOk = true))
        assertFalse(visibleResetWanted(usageAccess = false, screenOn = false, wasOk = false))
        // Back on: rebuilt, so an app opened while access was off is seen.
        assertTrue(visibleResetWanted(usageAccess = true, screenOn = true, wasOk = false))
    }

    @Test
    fun `an app opened in picture-in-picture while access was off is seen once it is back`() {
        val store = Store()
        val reader = VisibleUsageReader()
        val start = VisibleUsageReader.VISIBLE_LOOKBACK_MS
        store.rows += row(start + 1_000, Event.ACTIVITY_RESUMED, "com.notes")
        reader.read(start + 2_000, store.query)
        var wasOk = true
        // Access off: queries see nothing while the video goes into picture-in-picture.
        if (visibleResetWanted(usageAccess = false, screenOn = true, wasOk = wasOk)) reader.reset()
        wasOk = false
        reader.read(start + 10_000) { _, _ -> emptyList() }
        store.rows += row(start + 20_000, Event.ACTIVITY_RESUMED, "com.video")
        store.rows += row(start + 21_000, Event.ACTIVITY_PAUSED, "com.video")
        store.rows += row(start + 22_000, Event.ACTIVITY_RESUMED, "com.notes")
        reader.read(start + 100_000) { _, _ -> emptyList() }
        // Access back, well past the overlap.
        if (visibleResetWanted(usageAccess = true, screenOn = true, wasOk = wasOk)) reader.reset()
        reader.read(start + 120_000, store.query)
        assertTrue("com.video" in reader.packages())
    }
}
