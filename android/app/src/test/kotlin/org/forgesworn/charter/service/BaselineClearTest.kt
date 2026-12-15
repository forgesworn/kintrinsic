package org.forgesworn.charter.service

import android.os.UserManager
import org.forgesworn.charter.enforce.BASELINE_RESTRICTIONS
import org.forgesworn.charter.enforce.INSTALL_LOCK_RESTRICTIONS
import org.forgesworn.charter.enforce.PostureReport
import org.forgesworn.charter.enforce.RESTRICTIONS_CLEARED_ON_RELEASE
import org.forgesworn.charter.enforce.RestrictionOps
import org.forgesworn.charter.enforce.baselineClearKeys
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

    /** The platform's restrictions as a set, for driving [BaselineSync] in the
     *  order the tick does. */
    private class FakeOps : RestrictionOps {
        val set = mutableSetOf<String>()
        override fun applyBaseline(): PostureReport {
            set += BASELINE_RESTRICTIONS
            return PostureReport()
        }
        override fun reassertPosture() = PostureReport()
        override fun setInstallLock(locked: Boolean) {
            if (locked) set += INSTALL_LOCK_RESTRICTIONS else set -= INSTALL_LOCK_RESTRICTIONS.toSet()
        }
        override fun clearBaseline(keepInstallLock: Boolean): PostureReport {
            val keys = baselineClearKeys(keepInstallLock).filter { it in set }
            set -= keys.toSet()
            return PostureReport(reasserted = keys)
        }
        override fun isRestrictionActive(key: String) = key in set
        override fun applyTetherMode(mode: String) {}
        override fun applyDebugging(allowed: Boolean) {}
        override fun applyConnections(wifi: String, bluetooth: String) {}
        override fun applyLockedRestrictions(locked: Boolean, usageAccessLock: Boolean) = PostureReport()
    }

    @Test
    fun `a paired phone with no charter keeps the install lock the tick just set`() {
        val ops = FakeOps()
        ops.set += UserManager.DISALLOW_FACTORY_RESET
        val sync = BaselineSync(ops) { _, _ -> }
        // The tick's order: install lock first, then the decision's baseline.
        ops.setInstallLock(true)
        sync.sync(apply = false, installLock = true, nowUnix = 100)
        assertTrue(ops.set.containsAll(INSTALL_LOCK_RESTRICTIONS))
        assertFalse(UserManager.DISALLOW_FACTORY_RESET in ops.set)
    }

    @Test
    fun `a released phone clears the install lock with the rest`() {
        val ops = FakeOps()
        ops.set += BASELINE_RESTRICTIONS
        val sync = BaselineSync(ops) { _, _ -> }
        ops.setInstallLock(false)
        sync.sync(apply = false, installLock = false, nowUnix = 100)
        assertTrue(ops.set.isEmpty())
    }

    @Test
    fun `a tick that only held never clears the baseline`() {
        val ops = FakeOps()
        ops.set += BASELINE_RESTRICTIONS
        val sync = BaselineSync(ops) { _, _ -> }
        sync.sync(apply = false, installLock = true, nowUnix = 100, held = true)
        assertTrue(ops.set.containsAll(BASELINE_RESTRICTIONS))
    }
}
