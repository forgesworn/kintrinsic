package org.forgesworn.charter.enforce.dns

import org.forgesworn.charter.native.CharterCore.DnsPlan

/** What to do with one DNS query, decided purely from the plan. */
sealed class DnsDecision {
    /** Answer NXDOMAIN — the domain is blocked. */
    object Block : DnsDecision()
    /** Resolve `target` upstream and answer under the queried name (SafeSearch/YouTube). */
    data class Rewrite(val target: String) : DnsDecision()
    /** Relay the query upstream unchanged. */
    object PassThrough : DnsDecision()
}

/**
 * Decides each DNS query from the effective plan. Precedence, top-down:
 *   1. the guardian's own lists: the longest suffix match among parent-deny
 *      and parent-allow decides, and a deny wins a tie (the shared
 *      `parent_verdict` rule), so a denied subdomain of an allowed site is
 *      blocked and an allowed subdomain of a denied one passes. A deny comes
 *      before everything: a site the guardian blocked is not served in its
 *      restricted form either;
 *   2. rewrite (forced SafeSearch / YouTube), which a guardian's allow does not
 *      lift — even in locked/allowlist modes a rewrite target is a controlled
 *      host, so it keeps search working under a tight policy;
 *   3. mode: locked ⇒ block; allowlist ⇒ pass only allow-listed (+subdomains);
 *      blocklist ⇒ block listed (+subdomains); unrestricted ⇒ pass.
 * Any unrecognized mode fails CLOSED (block) — future-proofing against version
 * skew between the Rust DnsMode enum and this APK; the shipped enum is a closed
 * 4-variant set, so this fallback is unreachable today.
 * Domain matching is suffix-aware: "bad.example" also blocks "x.bad.example".
 *
 * Whenever the plan restricts anything, the public DNS-over-HTTPS endpoints in
 * [DOH_ENDPOINTS] are refused too (05-G4), below a rewrite and a guardian's
 * explicit exception but above the mode. A browser set to a custom secure-DNS
 * provider would otherwise resolve every name through it, round this filter.
 */
class DnsResolver(private val plan: DnsPlan) {
    private val rewrites = plan.rewrites.associate { it.host.lowercase() to it.answer }

    /** Anything to protect: a restricting mode, or a forced rewrite. A plan
     *  that restricts nothing (the unpaired pass-through) leaves DoH alone. */
    private val guardsBypass =
        plan.mode != "unrestricted" || plan.rewrites.isNotEmpty() || plan.safeSearch

    fun decide(q: DnsQuestion): DnsDecision {
        val name = q.name.lowercase()
        val verdict = parentVerdict(name)
        if (verdict == false) return DnsDecision.Block
        rewrites[name]?.let { return DnsDecision.Rewrite(it) }
        if (verdict == true) return DnsDecision.PassThrough
        if (guardsBypass && matches(name, DOH_ENDPOINTS)) return DnsDecision.Block
        return when (plan.mode) {
            "locked" -> DnsDecision.Block
            "allowlist" -> if (matches(name, plan.allowDomains)) DnsDecision.PassThrough else DnsDecision.Block
            "blocklist" -> if (matches(name, plan.blockDomains)) DnsDecision.Block else DnsDecision.PassThrough
            "unrestricted" -> DnsDecision.PassThrough
            else -> DnsDecision.Block // unknown mode -> fail closed (version skew)
        }
    }

    /** The guardian's answer for `name`: false when a parent-deny entry is
     *  the longest match (a tie goes to the deny), true when a strictly
     *  longer parent-allow entry matches, null when neither list does. */
    private fun parentVerdict(name: String): Boolean? {
        val deny = longestMatch(name, plan.parentDeny)
        val allow = longestMatch(name, plan.allowExceptions)
        return when {
            deny != null && allow != null -> allow > deny
            deny != null -> false
            allow != null -> true
            else -> null
        }
    }

    /** Length of the longest entry in `set` that `name` equals or is a
     *  subdomain of, or null when none is. */
    private fun longestMatch(name: String, set: List<String>): Int? =
        set.map { it.lowercase() }
            .filter { name == it || name.endsWith(".$it") }
            .maxOfOrNull { it.length }

    /** True if `name` equals or is a subdomain of any entry in `set`. */
    private fun matches(name: String, set: List<String>): Boolean =
        set.any { d ->
            val dl = d.lowercase()
            name == dl || name.endsWith(".$dl")
        }
}

/**
 * Public DNS-over-HTTPS / DNS-over-TLS endpoints (suffix-matched). Refusing
 * their names stops a browser's custom secure-DNS setting from taking every
 * lookup round the filter; the resolvers' addresses are routed into the tunnel
 * as well (`KnownResolvers`), for a client that dials them by address.
 */
internal val DOH_ENDPOINTS = listOf(
    "dns.google",
    "dns64.dns.google",
    "cloudflare-dns.com",
    "one.one.one.one",
    "dns.quad9.net",
    "dns9.quad9.net",
    "dns10.quad9.net",
    "dns11.quad9.net",
    "doh.opendns.com",
    "doh.familyshield.opendns.com",
    "adguard-dns.com",
    "dns.adguard.com",
    "dns.nextdns.io",
    "doh.cleanbrowsing.org",
    "dns.mullvad.net",
    "dns.controld.com",
    "freedns.controld.com",
    "doh.libredns.gr",
    "dns.alidns.com",
    "doh.pub",
    "dns.twnic.tw",
    // Firefox's canary: NXDOMAIN here tells it to leave DoH off.
    "use-application-dns.net",
)
