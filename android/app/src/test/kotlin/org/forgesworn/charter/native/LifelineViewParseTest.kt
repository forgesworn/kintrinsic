package org.forgesworn.charter.native

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * The emergency number on the shade: offered with no clause, an unreadable
 * answer, a legacy array or the flag absent. Only an explicit `false` hides it.
 */
class LifelineViewParseTest {

    @Test
    fun `no clause, an unreadable answer or a legacy array still offers it`() {
        for (raw in listOf("", "not json", """[{"label":"Mum","number":"07700900123"}]""")) {
            assertTrue(raw, CharterCore.parseLifelineView(raw).emergencyServices)
        }
    }

    @Test
    fun `the flag absent offers it`() {
        val v = CharterCore.parseLifelineView("""{"numbers":[{"label":"Mum","number":"07700900123"}]}""")
        assertTrue(v.emergencyServices)
        assertEquals(1, v.numbers.size)
    }

    @Test
    fun `only an explicit false hides it`() {
        assertFalse(CharterCore.parseLifelineView("""{"numbers":[],"emergencyServices":false}""").emergencyServices)
        assertTrue(CharterCore.parseLifelineView("""{"numbers":[],"emergencyServices":true}""").emergencyServices)
    }
}
