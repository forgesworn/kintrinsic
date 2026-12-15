package org.forgesworn.charter.service

import android.os.UserManager
import org.forgesworn.charter.enforce.RESTRICTIONS_CLEARED_ON_RELEASE
import org.forgesworn.charter.enforce.restrictionWrites
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * A released phone keeps no Kintrinsic restriction, even when the process died
 * between the release and the tick that would have lifted them: the clear is
 * reconciled against the platform, not keyed on what this process applied.
 */
class BaselineClearTest {

    @Test
    fun `a fresh process clears on its first uncharted tick`() {
        assertTrue(baselineClearDue(apply = false, cleared = false))
    }

    @Test
    fun `once verified clear it is not repeated, and a charter never clears`() {
        assertFalse(baselineClearDue(apply = false, cleared = true))
        assertFalse(baselineClearDue(apply = true, cleared = false))
        assertFalse(baselineClearDue(apply = true, cleared = true))
    }

    @Test
    fun `only what is set is cleared, and everything when the state will not read`() {
        val clear = RESTRICTIONS_CLEARED_ON_RELEASE.map { it to false }
        val set = setOf(UserManager.DISALLOW_FACTORY_RESET, UserManager.DISALLOW_SAFE_BOOT)
        assertEquals(
            set,
            restrictionWrites(clear, { it in set }).map { it.first }.toSet(),
        )
        assertEquals(RESTRICTIONS_CLEARED_ON_RELEASE.size, restrictionWrites(clear, null).size)
        assertTrue(restrictionWrites(clear) { false }.isEmpty())
    }
}
