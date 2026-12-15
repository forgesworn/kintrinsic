package org.forgesworn.charter.ui

import org.forgesworn.charter.native.CharterCore
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * A shade that stays up for the same reason still follows the guardian's
 * lifeline: a corrected number, the emergency button or the emergency unlock
 * repaints it, and a read that fails repaints nothing.
 */
class LifelineRepaintTest {
    private val mum = CharterCore.LifelineView(numbers = listOf(CharterCore.LifelineNumber("Mum", "07700900123")))

    @Test
    fun `a changed lifeline repaints the shade`() {
        val corrected = CharterCore.LifelineView(numbers = listOf(CharterCore.LifelineNumber("Mum", "07700900999")))
        assertTrue(lifelineRepaintWanted(mum, corrected))
        assertTrue(lifelineRepaintWanted(mum, mum.copy(emergencyServices = false)))
        assertTrue(lifelineRepaintWanted(mum, mum.copy(breakGlass = CharterCore.BreakGlass(true, "full", 10))))
        assertTrue(lifelineRepaintWanted(mum, CharterCore.LifelineView()))
    }

    @Test
    fun `the same lifeline, a failed read or no render yet repaints nothing`() {
        assertFalse(lifelineRepaintWanted(mum, mum.copy()))
        assertFalse(lifelineRepaintWanted(mum, null))
        assertFalse(lifelineRepaintWanted(null, mum))
    }

    @Test
    fun `an error reply is a failed read, not an empty lifeline`() {
        assertNull(CharterCore.lifelineIfRead("""{"error":"not initialized"}"""))
        assertEquals(CharterCore.LifelineView(), CharterCore.lifelineIfRead(""))
        assertEquals(
            listOf(CharterCore.LifelineNumber("Mum", "07700900123")),
            CharterCore.lifelineIfRead("""{"numbers":[{"label":"Mum","number":"07700900123"}]}""")?.numbers,
        )
    }
}
