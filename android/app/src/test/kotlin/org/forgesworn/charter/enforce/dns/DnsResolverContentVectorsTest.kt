package org.forgesworn.charter.enforce.dns

import org.forgesworn.charter.native.CharterCore
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * The shared content vectors' host verdicts, through this resolver. The plans
 * are the ones the warden renders for each vector (`content_vector_plans.json`,
 * kept current by the jni crate's `dns_vectors` test), so a host the guardian
 * denied under an allowed site, or allowed under a denied one, is decided here
 * exactly as every other warden decides it.
 */
class DnsResolverContentVectorsTest {
    private fun q(name: String) = DnsQuestion(name, TYPE_A, 1, ByteArray(0))

    @Test fun every_shared_host_verdict_holds() {
        val raw = javaClass.classLoader!!
            .getResourceAsStream("dns/content_vector_plans.json")!!
            .bufferedReader().readText()
        val vectors = JSONObject(raw).getJSONArray("vectors")
        var checked = 0
        for (i in 0 until vectors.length()) {
            val v = vectors.getJSONObject(i)
            val plan = CharterCore.parseDnsPlan(v.getString("plan"))
            assertNotNull(v.getString("name"), plan)
            val resolver = DnsResolver(plan!!)
            val hosts = v.getJSONObject("hosts")
            for (host in hosts.keys()) {
                val allowed = hosts.getBoolean(host)
                val d = resolver.decide(q(host))
                assertEquals(
                    "${v.getString("name")}: $host",
                    allowed,
                    d !is DnsDecision.Block,
                )
                checked++
            }
        }
        assertTrue(checked > 0)
    }
}
