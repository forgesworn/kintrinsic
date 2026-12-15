package org.forgesworn.charter.enforce

import android.app.usage.UsageEvents.Event
import org.junit.Assert.assertEquals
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
}
