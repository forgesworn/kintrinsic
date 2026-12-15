package org.forgesworn.charter.service

import android.app.AppOpsManager
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

/** The usage-access app-op: `MODE_DEFAULT` falls back to the permission, so an
 *  honest family whose phone reports it is not locked out. */
class UsageAccessHeldTest {

    @Test
    fun `allowed is held and errored or ignored is not`() {
        assertTrue(usageAccessHeld(AppOpsManager.MODE_ALLOWED) { false })
        assertFalse(usageAccessHeld(AppOpsManager.MODE_IGNORED) { true })
        assertFalse(usageAccessHeld(AppOpsManager.MODE_ERRORED) { true })
    }

    @Test
    fun `default follows the permission`() {
        assertTrue(usageAccessHeld(AppOpsManager.MODE_DEFAULT) { true })
        assertFalse(usageAccessHeld(AppOpsManager.MODE_DEFAULT) { false })
    }
}
