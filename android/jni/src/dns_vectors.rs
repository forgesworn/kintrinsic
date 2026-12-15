//! The shared content vectors, rendered into the DNS plans this warden hands
//! Kotlin, kept as a fixture the app's own DNS resolver test reads
//! (`android/app/src/test/resources/dns/content_vector_plans.json`). The
//! Kotlin test checks each host verdict; this one checks the fixture is what
//! the shared evaluator and renderer produce today, and that the reference
//! decision agrees with the vectors. Regenerate with
//! `CHARTER_WRITE_DNS_VECTORS=1 cargo test dns_vectors`.

use std::collections::BTreeMap;
use std::path::PathBuf;

use charter_content::{
    evaluate_content, host_allowed, CuratorEntry, CuratorList, GrantContent, Rating,
};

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
    hosts: BTreeMap<String, bool>,
}

fn rating(s: &str) -> Rating {
    match s {
        "kid-safe" => Rating::KidSafe,
        "block" => Rating::Block,
        other => Rating::Category(other.trim_start_matches("category:").to_string()),
    }
}

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn fixture_path() -> PathBuf {
    root().join("android/app/src/test/resources/dns/content_vector_plans.json")
}

/// The fixture as the shared code renders it now.
fn render() -> String {
    let raw = std::fs::read_to_string(
        root().join("core/crates/charter-testkit/vectors/content/content_vectors.json"),
    )
    .expect("shared content vectors");
    let file: VecFile = serde_json::from_str(&raw).expect("vectors parse");
    let mut out = Vec::new();
    for case in &file.vectors {
        if case.expect.hosts.is_empty() {
            continue;
        }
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
        for (host, allowed) in &case.expect.hosts {
            assert_eq!(
                host_allowed(&policy, host),
                *allowed,
                "{}: reference verdict for {host}",
                case.name
            );
        }
        let wrapped = crate::warden::wrap_plan(&charter_webpolicy::render_dns_filter(&policy));
        out.push(serde_json::json!({
            "name": case.name,
            "plan": wrapped,
            "hosts": case.expect.hosts,
        }));
    }
    assert!(!out.is_empty());
    let mut s = serde_json::to_string_pretty(&serde_json::json!({ "vectors": out }))
        .expect("fixture serialises");
    s.push('\n');
    s
}

#[test]
fn the_dns_fixture_is_what_the_shared_vectors_render() {
    let want = render();
    let path = fixture_path();
    if std::env::var_os("CHARTER_WRITE_DNS_VECTORS").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &want).unwrap();
    }
    let have = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(
        have == want,
        "{} is stale: regenerate with CHARTER_WRITE_DNS_VECTORS=1 cargo test dns_vectors",
        path.display()
    );
}
