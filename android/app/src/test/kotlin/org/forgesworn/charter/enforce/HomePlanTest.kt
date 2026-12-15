package org.forgesworn.charter.enforce

import org.junit.Assert.assertEquals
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
}
