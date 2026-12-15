package org.forgesworn.charter.enforce

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/** Only a system launcher is exempt automatically: a third-party Home a rule
 *  names is suspended like any app, with a system launcher pinned in its
 *  place, and never at the cost of the phone having no Home. */
class HomePlanTest {
    private val pixel = "com.google.android.apps.nexuslauncher"
    private val feed = "com.example.feedlauncher"
    private val installed = { pkg: String -> pkg == feed }

    @Test
    fun `a system Home is exempt even when a rule names it`() {
        val p = homePlan(pixel, listOf(pixel), null, named = { true }, installed = installed)
        assertTrue(pixel in p.exempt)
        assertNull(p.pin)
        assertNull(p.unenforceable)
    }

    @Test
    fun `a third-party Home no rule names stays exempt, with no pin`() {
        val p = homePlan(feed, listOf(pixel), null, named = { false }, installed = installed)
        assertEquals(setOf(pixel, feed), p.exempt)
        assertNull(p.pin)
    }

    @Test
    fun `a third-party Home a rule names is suspended and the system launcher pinned`() {
        val p = homePlan(feed, listOf(pixel), null, named = { it == feed }, installed = installed)
        assertEquals(setOf(pixel), p.exempt)
        assertEquals(HomePin(pixel, feed), p.pin)
        assertNull(p.unenforceable)
    }

    @Test
    fun `while pinned the rule is still followed, and the pin lifts with it`() {
        val pin = HomePin(pixel, feed)
        // The pin makes the system launcher the current Home.
        val held = homePlan(pixel, listOf(pixel), pin, named = { it == feed }, installed = installed)
        assertEquals(pin, held.pin)
        assertTrue(feed !in held.exempt)
        val lifted = homePlan(pixel, listOf(pixel), pin, named = { false }, installed = installed)
        assertNull(lifted.pin)
        assertTrue(feed in lifted.exempt)
    }

    @Test
    fun `an uninstalled third-party Home lifts the pin`() {
        val p = homePlan(pixel, listOf(pixel), HomePin(pixel, feed), named = { true }, installed = { false })
        assertNull(p.pin)
        assertTrue(pixel in p.exempt)
    }

    @Test
    fun `with no system launcher the third-party Home is left alone and reported`() {
        val p = homePlan(feed, emptyList(), null, named = { it == feed }, installed = installed)
        assertEquals(setOf(feed), p.exempt)
        assertNull(p.pin)
        assertEquals(feed, p.unenforceable)
    }

    @Test
    fun `a degraded tick keeps the pin`() {
        val pin = HomePin(pixel, feed)
        val p = homePlan(pixel, listOf(pixel), pin, named = { false }, installed = installed, degraded = true)
        assertEquals(pin, p.pin)
    }

    @Test
    fun `the pinned launcher is kept while still usable, else the first one`() {
        val other = "com.android.launcher3"
        val kept = homePlan(other, listOf(pixel, other), HomePin(other, feed), named = { it == feed }, installed = installed)
        assertEquals(HomePin(other, feed), kept.pin)
        val moved = homePlan(feed, listOf(pixel), HomePin(other, feed), named = { it == feed }, installed = installed)
        assertEquals(HomePin(pixel, feed), moved.pin)
    }

    @Test
    fun `no Home chosen exempts every system launcher`() {
        val p = homePlan(null, listOf(pixel), null, named = { true }, installed = installed)
        assertEquals(setOf(pixel), p.exempt)
        assertNull(p.pin)
    }

    // --- the pin itself: recorded before it is set, lifted only when ours ---

    private class FakeOps(
        var recordOk: Boolean = true,
        var clearOk: Boolean = true,
        var addOk: Boolean = true,
    ) : HomePinOps {
        val calls = mutableListOf<String>()
        var record: HomePin? = null
        override fun record(pin: HomePin?): Boolean {
            calls += "record $pin"
            if (recordOk) record = pin
            return recordOk
        }
        override fun clear(system: String): Boolean { calls += "clear $system"; return clearOk }
        override fun add(pin: HomePin): Boolean { calls += "add $pin"; return addOk }
    }

    @Test
    fun `the pin is recorded before it is set`() {
        val ops = FakeOps()
        val want = HomePin(pixel, feed)
        assertEquals(want to true, setHomePin(want, null, ops))
        assertEquals(listOf("record $want", "add $want"), ops.calls)
    }

    @Test
    fun `a pin whose record will not save is never set`() {
        val ops = FakeOps(recordOk = false)
        val want = HomePin(pixel, feed)
        assertEquals(null to false, setHomePin(want, null, ops))
        assertTrue(ops.calls.none { it.startsWith("add") })
    }

    @Test
    fun `a pin the platform refuses is still recorded, so it is lifted`() {
        val ops = FakeOps(addOk = false)
        val want = HomePin(pixel, feed)
        val (record, ok) = setHomePin(want, null, ops)
        assertFalse(ok)
        assertEquals(want, record)
    }

    @Test
    fun `moving launcher takes the old pin down first, while it is recorded`() {
        val other = "com.android.launcher3"
        val ops = FakeOps()
        val old = HomePin(other, feed)
        val want = HomePin(pixel, feed)
        assertEquals(want to true, setHomePin(want, old, ops))
        assertEquals(listOf("clear $other", "record null", "record $want", "add $want"), ops.calls)
        // If the old one will not come down, the new one is not set.
        val stuck = FakeOps(clearOk = false)
        assertEquals(old to false, setHomePin(want, old, stuck))
        assertEquals(listOf("clear $other"), stuck.calls)
    }

    @Test
    fun `a recorded pin is set again once after a start`() {
        val pin = HomePin(pixel, feed)
        assertTrue(homePinDue(pin, pin, currentHome = pixel, setThisProcess = false))
        assertFalse(homePinDue(pin, pin, currentHome = pixel, setThisProcess = true))
        assertTrue(homePinDue(pin, pin, currentHome = feed, setThisProcess = true))
        assertTrue(homePinDue(pin, null, currentHome = pixel, setThisProcess = true))
    }

    @Test
    fun `a release unsuspends the app first, then lifts the pin and its record`() {
        val pin = HomePin(pixel, feed)
        val ops = FakeOps()
        var unsuspended = false
        assertTrue(releaseHomePin(pin, { unsuspended = true; true }, ops))
        assertTrue(unsuspended)
        assertEquals(listOf("clear $pixel", "record null"), ops.calls)
        // While the app stays suspended the pin stays: Home is never a suspended app.
        val held = FakeOps()
        assertFalse(releaseHomePin(pin, { false }, held))
        assertTrue(held.calls.isEmpty())
    }
}
