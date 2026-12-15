//! `charterd` — daemon entrypoint for the privileged broker spine.
//!
//! The decision core (lifecycle reducer, single-use-atomic broker, enactor
//! registry, schedule/budget enforcer, verification) lives in the `charterd`
//! library and is exercised test-first against mocks. Built with `--features
//! real` (the provisioned host / VM), `main` boots the real runtime in
//! `charterd::runtime`: it provisions the machine key, loads the pinned pairing,
//! assembles the broker over the live OS ports (gift-wrap relay transport,
//! cgroup freezer, fapolicyd, flatpak/exec enactors), and runs the
//! subscribe -> verify -> enact -> enforce loop.
//!
//! The default (mock) build has no privileged effects to honour, so it boots,
//! announces its identity, and stays resident under systemd — the unit is
//! installable + addressable without doing work it cannot yet do.

#[cfg(feature = "real")]
fn main() {
    use charterd::runtime::{run, DaemonConfig};

    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a.ends_with("-approved")) {
        std::process::exit(approved_command(&args));
    }

    eprintln!("charterd: starting — broker spine for org.forgesworn.charterd");

    let mut config = DaemonConfig::default();
    // The managed child's uid (derives the freeze target) is host-specific.
    if let Ok(uid) = std::env::var("CHARTER_MANAGED_UID") {
        if let Ok(uid) = uid.parse() {
            config.managed_uid = uid;
        }
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("charterd: build tokio runtime");

    if let Err(e) = rt.block_on(run(config)) {
        eprintln!("charterd: fatal: {e}");
        std::process::exit(1);
    }
}

/// Root's local hold on approved programs, run in place of the daemon:
/// `--list-approved` lists them as `<uid or shared> <sha256>`;
/// `--withdraw-approved [<uid>] <sha256>` withdraws one (the copy, its
/// launcher and its trust; no uid names a shared entry from before
/// per-child approvals).
#[cfg(feature = "real")]
fn approved_command(args: &[String]) -> i32 {
    use charter_sys::effects::{ApprovedExecStore as _, RealApprovedExecStore, RealTrustDb};
    if unsafe { libc::geteuid() } != 0 {
        eprintln!("charterd: approved programs are root's to manage");
        return 1;
    }
    let rt = match tokio::runtime::Builder::new_current_thread().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("charterd: {e}");
            return 1;
        }
    };
    let store = RealApprovedExecStore::default();
    let rest: Vec<&str> = args[1..].iter().map(String::as_str).collect();
    match (args[0].as_str(), rest.as_slice()) {
        ("--list-approved", []) => match rt.block_on(store.list_owned()) {
            Ok(all) => {
                for (owner, sha) in all {
                    let who = owner.map_or("shared".to_string(), |u| u.to_string());
                    println!("{who} {sha}");
                }
                0
            }
            Err(e) => {
                eprintln!("charterd: {e}");
                1
            }
        },
        ("--withdraw-approved", [sha]) | ("--withdraw-approved", [_, sha]) => {
            let owner = match rest.as_slice() {
                [uid, _] => match uid.parse::<u32>() {
                    Ok(u) => Some(u),
                    Err(_) => {
                        eprintln!("charterd: not a uid: {uid}");
                        return 2;
                    }
                },
                _ => None,
            };
            match rt.block_on(charterd::enactors::exec_allow::withdraw_approval(
                &store,
                &RealTrustDb,
                owner,
                sha,
            )) {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("charterd: {e}");
                    1
                }
            }
        }
        _ => {
            eprintln!(
                "usage: charterd --list-approved | charterd --withdraw-approved [<uid>] <sha256>"
            );
            2
        }
    }
}

#[cfg(not(feature = "real"))]
fn main() {
    use std::{thread, time::Duration};

    // Stderr so systemd-journald captures it without a logging dep.
    eprintln!("charterd: starting — broker spine for org.forgesworn.charterd");
    eprintln!(
        "charterd: enforcement effects (freeze/lock/fapolicyd/flatpak/relay/zbus) \
         bind on a provisioned host built with --features real; this is the mock skeleton."
    );

    // Stay resident so the systemd unit reports active and `systemctl stop`
    // (SIGTERM) ends it cleanly.
    loop {
        thread::sleep(Duration::from_secs(3600));
    }
}
