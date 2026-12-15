//! The shared content vectors' host verdicts, through the Firefox
//! `WebsiteFilter` this crate renders: a URL is blocked when a `Block`
//! pattern matches it and no `Exceptions` pattern does.

use charter_content::{
    evaluate_content, host_matches, CuratorEntry, CuratorList, GrantContent, Rating,
};
use charter_webpolicy::render_firefox_policies;
use serde_json::Value;

#[derive(serde::Deserialize)]
struct VecFile {
    vectors: Vec<VecCase>,
}

#[derive(serde::Deserialize)]
struct VecCase {
    name: String,
    clause: GrantContent,
    #[serde(default)]
    lists: Vec<VecList>,
    expect: VecExpect,
}

#[derive(serde::Deserialize)]
struct VecList {
    curator: String,
    entries: Vec<VecEntry>,
}

#[derive(serde::Deserialize)]
struct VecEntry {
    domain: String,
    rating: String,
}

#[derive(serde::Deserialize)]
struct VecExpect {
    #[serde(default)]
    hosts: std::collections::BTreeMap<String, bool>,
}

fn rating(s: &str) -> Rating {
    match s {
        "kid-safe" => Rating::KidSafe,
        "block" => Rating::Block,
        other => Rating::Category(other.trim_start_matches("category:").to_string()),
    }
}

/// Firefox's match patterns as this crate writes them.
fn pattern_matches(pattern: &str, host: &str) -> bool {
    if pattern == "<all_urls>" {
        return true;
    }
    let Some(h) = pattern
        .strip_prefix("*://")
        .and_then(|p| p.strip_suffix("/*"))
    else {
        panic!("unexpected pattern {pattern}");
    };
    match h.strip_prefix("*.") {
        Some(parent) => host.ends_with(&format!(".{parent}")),
        None => host == h,
    }
}

fn list(filter: &Value, key: &str) -> Vec<String> {
    filter[key]
        .as_array()
        .map(|a| a.iter().map(|v| v.as_str().unwrap().to_string()).collect())
        .unwrap_or_default()
}

fn firefox_allows(doc: &Value, host: &str) -> bool {
    let filter = &doc["policies"]["WebsiteFilter"];
    if filter.is_null() {
        return true;
    }
    let blocked = list(filter, "Block")
        .iter()
        .any(|p| pattern_matches(p, host));
    let excepted = list(filter, "Exceptions")
        .iter()
        .any(|p| pattern_matches(p, host));
    !blocked || excepted
}

#[test]
fn firefox_reaches_every_shared_host_verdict() {
    let v: VecFile = charter_testkit::golden::load_json("content/content_vectors.json");
    let mut checked = 0;
    for case in &v.vectors {
        let lists: Vec<CuratorList> = case
            .lists
            .iter()
            .map(|l| CuratorList {
                curator: l.curator.clone(),
                entries: l
                    .entries
                    .iter()
                    .map(|e| CuratorEntry {
                        domain: e.domain.clone(),
                        rating: rating(&e.rating),
                    })
                    .collect(),
            })
            .collect();
        let policy = evaluate_content(&case.clause, &lists);
        let doc = render_firefox_policies(&policy);
        for (host, allowed) in &case.expect.hosts {
            let got = firefox_allows(&doc, host);
            // Firefox cannot except an allowed site's siblings while blocking
            // one denied subdomain, so it blocks the whole site but its bare
            // host: stricter, never looser, and only in that shape.
            let known_strict = *allowed
                && !got
                && policy
                    .allow_domains
                    .iter()
                    .chain(&policy.allow_exceptions)
                    .any(|a| {
                        host != a
                            && host_matches(host, a)
                            && policy.parent_deny.iter().any(|d| host_matches(d, a))
                    });
            assert!(
                got == *allowed || known_strict,
                "{} host {host}: firefox {got}, expected {allowed}",
                case.name
            );
            checked += 1;
        }
    }
    assert!(checked > 0);
}
