package org.forgesworn.charter.service

import android.app.admin.DevicePolicyManager
import android.content.ComponentName
import android.content.Context
import android.content.ContextWrapper
import android.content.SharedPreferences
import android.content.pm.ApplicationInfo
import org.forgesworn.charter.enforce.DpmAppGateOps
import org.forgesworn.charter.enforce.HomePin
import org.forgesworn.charter.enforce.HomePinStore
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.File
import java.nio.file.Files

/** The warden starts and ticks before the first unlock (LOCKED_BOOT_COMPLETED),
 *  when credential-encrypted storage throws: building it, and an app-gate pass
 *  whose records will not read, must not crash the service. */
class DirectBootTest {

    /** A SharedPreferences held in memory. */
    private class MemPrefs : SharedPreferences {
        val map = HashMap<String, Any?>()
        override fun getAll(): Map<String, *> = HashMap(map)
        override fun getString(key: String?, defValue: String?) = map[key] as String? ?: defValue
        @Suppress("UNCHECKED_CAST")
        override fun getStringSet(key: String?, defValues: Set<String>?) = map[key] as Set<String>? ?: defValues
        override fun getInt(key: String?, defValue: Int) = map[key] as Int? ?: defValue
        override fun getLong(key: String?, defValue: Long) = map[key] as Long? ?: defValue
        override fun getFloat(key: String?, defValue: Float) = map[key] as Float? ?: defValue
        override fun getBoolean(key: String?, defValue: Boolean) = map[key] as Boolean? ?: defValue
        override fun contains(key: String?) = map.containsKey(key)
        override fun registerOnSharedPreferenceChangeListener(l: SharedPreferences.OnSharedPreferenceChangeListener?) {}
        override fun unregisterOnSharedPreferenceChangeListener(l: SharedPreferences.OnSharedPreferenceChangeListener?) {}
        override fun edit(): SharedPreferences.Editor = object : SharedPreferences.Editor {
            val pending = HashMap<String, Any?>()
            var clear = false
            override fun putString(k: String?, v: String?) = apply { pending[k!!] = v }
            override fun putStringSet(k: String?, v: Set<String>?) = apply { pending[k!!] = v }
            override fun putInt(k: String?, v: Int) = apply { pending[k!!] = v }
            override fun putLong(k: String?, v: Long) = apply { pending[k!!] = v }
            override fun putFloat(k: String?, v: Float) = apply { pending[k!!] = v }
            override fun putBoolean(k: String?, v: Boolean) = apply { pending[k!!] = v }
            override fun remove(k: String?) = apply { pending[k!!] = null }
            override fun clear() = apply { clear = true }
            override fun commit(): Boolean {
                if (clear) map.clear()
                for ((k, v) in pending) if (v == null) map.remove(k) else map[k] = v
                return true
            }
            override fun apply() { commit() }
        }
    }

    private val dpm: DevicePolicyManager = run {
        // No public constructor: allocated bare; every stubbed call answers a default.
        val f = Class.forName("sun.misc.Unsafe").getDeclaredField("theUnsafe").apply { isAccessible = true }
        val unsafe = f.get(null)
        unsafe.javaClass.getMethod("allocateInstance", Class::class.java)
            .invoke(unsafe, DevicePolicyManager::class.java) as DevicePolicyManager
    }

    /** Device-protected storage: works, or throws too when [broken]. */
    private inner class DeContext(private val dir: File, private val broken: Boolean) : ContextWrapper(null) {
        private val prefs = HashMap<String, MemPrefs>()
        override fun getPackageName() = "org.forgesworn.charter"
        override fun getSharedPreferences(name: String?, mode: Int): SharedPreferences {
            if (broken) throw IllegalStateException("device-protected storage unavailable")
            return prefs.getOrPut(name!!) { MemPrefs() }
        }
        override fun getFilesDir(): File = dir
        override fun createDeviceProtectedStorageContext(): Context = this
    }

    /** Before the first unlock: credential-encrypted storage throws. */
    private inner class LockedContext(deBroken: Boolean = false) : ContextWrapper(null) {
        private val de = DeContext(Files.createTempDirectory("de").toFile(), deBroken)
        override fun getPackageName() = "org.forgesworn.charter"
        override fun getApplicationContext(): Context = this
        override fun getApplicationInfo() = ApplicationInfo()
        override fun getSystemService(name: String): Any? =
            if (name == Context.DEVICE_POLICY_SERVICE) dpm else null
        override fun getSharedPreferences(name: String?, mode: Int): SharedPreferences =
            throw IllegalStateException("SharedPreferences in credential encrypted storage are not available until after user is unlocked")
        override fun getFilesDir(): File = throw IllegalStateException("credential encrypted storage locked")
        override fun getCacheDir(): File = throw IllegalStateException("credential encrypted storage locked")
        override fun getNoBackupFilesDir(): File = throw IllegalStateException("credential encrypted storage locked")
        override fun createDeviceProtectedStorageContext(): Context = de
    }

    @Test
    fun `the controller builds before the first unlock`() {
        WardenController.real(LockedContext())
    }

    @Test
    fun `the install queue is not drained before the first unlock`() {
        assertEquals(false, userUnlockedNow(LockedContext()))
        var drained = 0
        val none = drainWhenUnlocked(userUnlockedNow(LockedContext())) {
            drained++
            listOf("update")
        }
        assertEquals(emptyList<String>(), none)
        assertEquals("no attempt is counted", 0, drained)
        assertEquals(listOf("update"), drainWhenUnlocked(true) { drained++; listOf("update") })
        assertEquals(1, drained)
    }

    @Test
    fun `the Home pin record lives in device-protected storage`() {
        val store = HomePinStore(LockedContext())
        assertEquals(null, store.read().getOrThrow())
        assertTrue(store.write(HomePin("sys", "third")))
        assertEquals(HomePin("sys", "third"), store.read().getOrThrow())
    }

    @Test
    fun `a pin record that will not read changes nothing and does not throw`() {
        val ctx = LockedContext(deBroken = true)
        val store = HomePinStore(ctx)
        assertTrue(store.read().isFailure)
        assertTrue(!store.write(null))
        val gate = DpmAppGateOps(ctx, dpm, ComponentName("org.forgesworn.charter", "Admin"))
        val failed = gate.reconcile(
            locked = true,
            appPolicy = null,
            ruleSuspensions = setOf("com.example.game"),
            listeningExempt = emptySet(),
            bucketSuspensions = emptySet(),
            alwaysAvailable = emptySet(),
            suspendOnly = false,
        )
        assertEquals(emptyList<String>(), failed)
        assertEquals(emptySet<String>(), gate.unenforceableApps())
    }
}
