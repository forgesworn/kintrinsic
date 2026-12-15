package org.forgesworn.charter.ui

import org.forgesworn.charter.native.CharterCore
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * What the shade says after the emergency unlock's hold: "switched off" only
 * when the family switched it off; never that the guardian has been told,
 * because a saved alert is not a delivered one; and the numbers above only
 * when there are some (review 9, LO-1 and LO-7).
 */
class BreakGlassLineTest {

    private val saved = "Your alert is saved. It will be sent to your guardian when this phone is online."
    private val notSaved = "Your alert couldn't be saved, so your guardian may not get it."
    private val call = " You can call the numbers above now."
    private val switchedOff = "Emergency unlock isn't switched on for this phone."
    private val tryAgain = "Couldn't use the emergency unlock. Try again."

    private fun lineFor(raw: String, numbersAbove: Boolean = true) =
        breakGlassLine(CharterCore.parseBreakGlass(raw), numbersAbove)

    @Test
    fun `the calls scope says the alert is saved, never that the guardian was told`() {
        assertEquals(saved + call, lineFor("""{"allowed":true,"scope":"calls","secsLeft":600,"journaled":true}"""))
        assertEquals(notSaved + call, lineFor("""{"allowed":true,"scope":"calls","secsLeft":600,"journaled":false}"""))
        for (j in listOf(true, false)) {
            val line = lineFor("""{"allowed":true,"scope":"calls","secsLeft":600,"journaled":$j}""")
            assertFalse(line, line.contains("has been told"))
        }
    }

    @Test
    fun `with no numbers on the shade it points to none`() {
        assertEquals(saved, lineFor("""{"allowed":true,"scope":"calls","secsLeft":600,"journaled":true}""", false))
        assertEquals(notSaved, lineFor("""{"allowed":true,"scope":"calls","secsLeft":600,"journaled":false}""", false))
        assertFalse(breakGlassHoldLine(fullScope = false, mins = 10, numbersAbove = false).contains("numbers"))
        assertTrue(breakGlassHoldLine(fullScope = false, mins = 10, numbersAbove = true).contains("numbers above"))
        assertEquals(
            "Keep holding: this opens your whole phone for 10 minutes.",
            breakGlassHoldLine(fullScope = true, mins = 10, numbersAbove = false),
        )
    }

    @Test
    fun `a core that does not say whether it journaled is taken as having done so`() {
        val res = CharterCore.parseBreakGlass("""{"allowed":true,"scope":"calls","secsLeft":600}""")
        assertTrue(res.journaled)
        assertEquals(saved + call, breakGlassLine(res, numbersAbove = true))
    }

    @Test
    fun `the full scope unlocks, journaled or not`() {
        assertEquals("Unlocked.", lineFor("""{"allowed":true,"scope":"full","secsLeft":600,"journaled":true}"""))
        assertEquals("Unlocked.", lineFor("""{"allowed":true,"scope":"full","secsLeft":600,"journaled":false}"""))
    }

    @Test
    fun `only not-enabled says it is switched off`() {
        assertEquals(switchedOff, lineFor("""{"allowed":false,"reason":"not-enabled"}"""))
    }

    @Test
    fun `an error, an empty answer, an unparseable one or any other refusal is a fault to retry`() {
        for (raw in listOf(
            """{"error":"not initialized"}""",
            """{"error":"internal error (panic recovered)"}""",
            "",
            "not json",
            "{}",
            """{"allowed":false}""",
            """{"allowed":false,"reason":"something-new"}""",
        )) {
            assertEquals(raw, tryAgain, lineFor(raw))
        }
        assertEquals(tryAgain, breakGlassLine(null, numbersAbove = true))
    }

    @Test
    fun `an error key is read as an error, never as allowed`() {
        val res = CharterCore.parseBreakGlass("""{"error":"not initialized","allowed":true}""")
        assertFalse(res.allowed)
        assertEquals("error", res.reason)
    }

    @Test
    fun `a parsed answer keeps its fields`() {
        val res = CharterCore.parseBreakGlass("""{"allowed":true,"scope":"calls","secsLeft":900,"journaled":false}""")
        assertEquals(CharterCore.BreakGlassResult(true, "calls", 900, "", journaled = false), res)
    }
}
