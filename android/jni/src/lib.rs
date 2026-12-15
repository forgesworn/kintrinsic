//! JNI surface for the Charter Android warden (port-spec §2).
//!
//! The Rust core owns decide/verify/schedule/crypto, single-sourced with the
//! Linux warden. Kotlin owns DevicePolicyManager enforcement and calls in here.
//! All payloads are UTF-8 JSON; hex is strict lowercase. Never call these from
//! the JVM main thread — every call takes the global warden lock.

mod breakglass;
#[cfg(test)]
mod dns_vectors;
mod dto;
pub mod install;
mod link;
pub mod outbox;
pub mod relay;
mod screen_lock;
pub mod system;
mod times;
mod warden;

use jni::objects::{JClass, JObject, JString};
use jni::sys::{jboolean, jint, jlong, jstring, JNI_FALSE};
use jni::JNIEnv;

use warden::{Warden, WARDEN};

/// Bump on any breaking change to this surface; Kotlin refuses a mismatch.
/// 2: `charterInit` takes the app's versionName (STATUS `appVersionName`).
/// 3: the local link — `charterLinkDiscovered`, `charterLinkKick`,
///    `charterLinkState`.
/// 4: the `debugging` clause — `charterDebuggingUntil` (and its
///    [`DEBUGGING_HOLD`] answer) and `charterSetDebuggingOpen`.
/// 5: times (§Times) — `charterDnsPlan` takes the clock (the web policy is
///    composed over the time running at that instant) and
///    `charterSetDefaultBrowser` is new.
/// 6: the `connections` clause — `charterConnections`.
/// 7: the guardian screen-lock reset — `charterTakeScreenLockReset`,
///    `charterReportScreenLockReset` and `charterSetScreenLockState`.
/// 8: the emergency-call report — `charterEmergencyCallUsed`.
/// 9: the usage-access report — `charterSetUsageAccess`.
/// 10: the visible-packages report — `charterSetVisiblePackages`.
pub const ABI_VERSION: jint = 11;

// ---- the debugging answer --------------------------------------------------
//
// The ONE place the values `charterDebuggingUntil` returns are defined (the
// Kotlin mirror is `CharterCore.DEBUGGING_*`, which points back here):
//
// - `0`  allowed, with no end (until a superseding clause revokes it);
// - `>0` allowed until that unix second (the window ends AT it);
// - [`DEBUGGING_BLOCKED`] (`-1`): blocked. No ward, no clause, a malformed
//   one, a body version this build does not implement, `allow: false`, an
//   expired window, a clause from before the current pairing, an
//   uninitialised warden, a panic. Kotlin sets `DISALLOW_DEBUGGING_FEATURES`.
//   Kotlin's own catch-all (a JNI throw, a refused `.so`) also reads `-1`.
// - [`DEBUGGING_HOLD`] (`-2`): unknown this tick, because the clause store
//   would not read. Kotlin writes NOTHING: setting the restriction makes the
//   platform turn adb off, and clearing it does not turn adb back on, so
//   blocking on a transient read error would end a guardian-opened window for
//   good. The next tick asks again.

/// `charterDebuggingUntil`: blocked (set the restriction).
pub const DEBUGGING_BLOCKED: i64 = -1;
/// `charterDebuggingUntil`: the clause store would not read; leave the
/// restriction exactly as it stands this tick.
pub const DEBUGGING_HOLD: i64 = -2;

// ---- helpers --------------------------------------------------------------

fn jstr(env: &mut JNIEnv, s: JString) -> Result<String, String> {
    env.get_string(&s)
        .map(|s| s.into())
        .map_err(|e| format!("bad jstring: {e}"))
}

fn opt_jstr(env: &mut JNIEnv, s: JString) -> Option<String> {
    if s.is_null() {
        return None;
    }
    env.get_string(&s).ok().map(|s| s.into())
}

fn out(env: &JNIEnv, s: &str) -> jstring {
    env.new_string(s)
        .map(|s| s.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

fn err_json(msg: &str) -> String {
    format!("{{\"error\":{}}}", serde_json::Value::String(msg.into()))
}

/// A package list for an enforcement path, or `{"error":…}` when it could not
/// be worked out. Never `""` or `[]` on a failure: to Kotlin an empty list
/// means "suspend nothing", and a read error must keep what it last applied
/// (F1).
fn policy_list_json(res: Result<Vec<String>, String>) -> String {
    match res.and_then(|v| serde_json::to_string(&v).map_err(|e| e.to_string())) {
        Ok(json) => json,
        Err(e) => err_json(&e),
    }
}

// ---- entry points ---------------------------------------------------------

#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterAbiVersion(
    _env: JNIEnv,
    _class: JClass,
) -> jint {
    ABI_VERSION
}

#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterInit(
    mut env: JNIEnv,
    _class: JClass,
    base_dir: JString,
    enforce_mode: JString,
    app_version_code: jlong,
    app_version_name: JString,
) -> jstring {
    let base = match jstr(&mut env, base_dir) {
        Ok(s) => s,
        Err(e) => return out(&env, &err_json(&e)),
    };
    let mode = jstr(&mut env, enforce_mode).unwrap_or_else(|_| "enforce".into());
    // Diagnostic only (STATUS `appVersionName`): a bad string is just unknown.
    let version_name = opt_jstr(&mut env, app_version_name).unwrap_or_default();
    let mut guard = WARDEN.lock().unwrap_or_else(|e| e.into_inner());
    // Idempotent: never clobber a live warden (e.g. MainActivity relaunching
    // while the service holds the locked enforcer state) — return the existing
    // one. A second init only updates the enforce mode.
    if let Some(w) = guard.as_mut() {
        w.set_enforce_mode(&mode);
        w.set_app_version_name(&version_name);
        return out(
            &env,
            &serde_json::to_string(&w.init_result()).unwrap_or_default(),
        );
    }
    // `Warden::init` no longer fails on the machine key (M6: it comes up
    // degraded instead); what is left is a base dir it cannot create or a
    // runtime it cannot build. Kotlin retries init on its tick either way.
    match Warden::init(&base, &mode, app_version_code.max(0) as u64) {
        Ok(mut w) => {
            w.set_app_version_name(&version_name);
            let res = serde_json::to_string(&w.init_result()).unwrap_or_default();
            *guard = Some(w);
            out(&env, &res)
        }
        Err(e) => out(&env, &err_json(&e)),
    }
}

#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterDeviceCode(
    env: JNIEnv,
    _class: JClass,
) -> jstring {
    with_warden(&env, |w| w.device_code())
}

#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterPairingState(
    env: JNIEnv,
    _class: JClass,
) -> jstring {
    with_warden(&env, |w| {
        serde_json::to_string(&w.pairing_state()).unwrap_or_default()
    })
}

#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterSetPairing(
    mut env: JNIEnv,
    _class: JClass,
    guardian_hex: JString,
    subject_hex: JString,
) -> jstring {
    let g = match jstr(&mut env, guardian_hex) {
        Ok(s) => s,
        Err(e) => return out(&env, &err_json(&e)),
    };
    let s = match jstr(&mut env, subject_hex) {
        Ok(s) => s,
        Err(e) => return out(&env, &err_json(&e)),
    };
    with_warden_mut(&env, |w| match w.set_pairing(&g, &s) {
        Ok(()) => serde_json::to_string(&w.pairing_state()).unwrap_or_default(),
        Err(e) => err_json(&e),
    })
}

/// The REAL pairing: paste the guardian's `bunker://` link from MyCharter.
/// Returns the new `PairingState` JSON, or `{"error": …}` with normie text.
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterPair(
    mut env: JNIEnv,
    _class: JClass,
    bunker_uri: JString,
    now_unix: jlong,
) -> jstring {
    let uri = match jstr(&mut env, bunker_uri) {
        Ok(s) => s,
        Err(e) => return out(&env, &err_json(&e)),
    };
    with_warden_mut(&env, |w| match w.pair(&uri, now_unix as u64) {
        Ok(state) => serde_json::to_string(&state).unwrap_or_default(),
        Err(e) => err_json(&e),
    })
}

/// Apply an offline relay code authorised by the pinned guardian.
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterUpdateRelays(
    mut env: JNIEnv,
    _class: JClass,
    code: JString,
    now_unix: jlong,
) -> jstring {
    let code = match jstr(&mut env, code) {
        Ok(s) => s,
        Err(e) => return out(&env, &err_json(&e)),
    };
    with_warden_mut(&env, |w| match w.update_relays(&code, now_unix as u64) {
        Ok(state) => serde_json::to_string(&state).unwrap_or_default(),
        Err(e) => err_json(&e),
    })
}

/// One slow-tick relay round: pull + authenticate + store CLAUSE wraps, then
/// emit the STATUS heartbeat. Blocking network IO — worker thread only.
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterPollOnce(
    env: JNIEnv,
    _class: JClass,
    now_unix: jlong,
) -> jstring {
    // Orchestrates its own locking: the relay network phases run with the
    // global warden lock RELEASED, so enforcement ticks are never stalled.
    // catch_unwind here (not with_warden — that would hold the lock): a panic
    // must never unwind across the FFI boundary.
    let res = std::panic::catch_unwind(|| {
        serde_json::to_string(&warden::poll_once_locked(&WARDEN, now_unix as u64))
            .unwrap_or_default()
    })
    .unwrap_or_else(|_| err_json("internal error (panic recovered)"));
    out(&env, &res)
}

/// Submit a brokered ask (op = "time.extend", params JSON). Persists Pending
/// before publishing (M16); returns {"reqId": …} or {"error": …}. Blocking
/// network IO — worker thread only.
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterSubmitRequest(
    mut env: JNIEnv,
    _class: JClass,
    op: JString,
    params_json: JString,
) -> jstring {
    let op = match jstr(&mut env, op) {
        Ok(s) => s,
        Err(e) => return out(&env, &err_json(&e)),
    };
    let params = match jstr(&mut env, params_json) {
        Ok(s) => s,
        Err(e) => return out(&env, &err_json(&e)),
    };
    // The lock is held to validate the ask, never across the publish.
    let res = std::panic::catch_unwind(|| {
        match crate::warden::submit_request_locked(&WARDEN, &op, &params) {
            Ok(req_id) => format!("{{\"reqId\":\"{req_id}\"}}"),
            Err(e) => e.to_json(),
        }
    })
    .unwrap_or_else(|_| err_json("internal error (panic recovered)"));
    out(&env, &res)
}

/// Newest-first request records (`[RequestRecord]` JSON).
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterListRequests(
    env: JNIEnv,
    _class: JClass,
    limit: jint,
) -> jstring {
    with_warden(&env, |w| {
        serde_json::to_string(&w.list_requests(limit.max(0) as usize)).unwrap_or_default()
    })
}

/// Records for one reqId ("" = all).
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterQueryStatus(
    mut env: JNIEnv,
    _class: JClass,
    req_id: JString,
) -> jstring {
    let id = jstr(&mut env, req_id).unwrap_or_default();
    with_warden(&env, |w| {
        serde_json::to_string(&w.query_status(&id)).unwrap_or_default()
    })
}

/// Cancel a Pending ask; returns "true" iff it was Pending.
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterCancelRequest(
    mut env: JNIEnv,
    _class: JClass,
    req_id: JString,
) -> jstring {
    let id = jstr(&mut env, req_id).unwrap_or_default();
    with_warden(&env, |w| w.cancel_request(&id).to_string())
}

/// Every guardian-approved install currently parked (`[PendingInstall]` JSON),
/// oldest-first. Kotlin performs each install (verifying signing continuity)
/// then reports the outcome via `charterInstallResult`.
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterDrainInstalls(
    env: JNIEnv,
    _class: JClass,
    now_unix: jlong,
) -> jstring {
    with_warden(&env, |w| {
        serde_json::to_string(&w.drain_installs(now_unix as u64)).unwrap_or_default()
    })
}

/// Report an install outcome: `status` ∈ {"ok","terminal","transient"}. `ok`
/// and `terminal` clear the directive; `transient` leaves it for a retry.
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterInstallResult(
    mut env: JNIEnv,
    _class: JClass,
    req_id: JString,
    status: JString,
    reason: JString,
) -> jstring {
    let id = jstr(&mut env, req_id).unwrap_or_default();
    let status = jstr(&mut env, status).unwrap_or_default();
    let reason = jstr(&mut env, reason).unwrap_or_default();
    with_warden(&env, |w| {
        w.install_result(&id, &status, &reason);
        "{\"ok\":true}".to_string()
    })
}

/// Is a guardian's maintenance window open? Kotlin stands the install lock
/// down while it is, so a cabled phone can be repaired.
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterMaintenanceOpen(
    env: JNIEnv,
    _class: JClass,
    now: jlong,
) -> jstring {
    with_warden(&env, |w| {
        serde_json::json!({ "open": w.maintenance_open(now.max(0) as u64) }).to_string()
    })
}

/// A stuck update, as JSON, or "" when nothing is failing. Stamped onto STATUS
/// so the guardian sees "couldn't download it, 47 tries" instead of an Update
/// button that silently reappears.
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterInstallHealth(
    env: JNIEnv,
    _class: JClass,
    now: jlong,
) -> jstring {
    with_warden(&env, |w| w.install_health(now.max(0) as u64))
}

/// The sole ward's standing per-app policy AS ENFORCED AT `now` (`GrantApps`
/// JSON), "" when none applies, or `{"error":…}` when the clause cannot be
/// read (F1: Kotlin then keeps what it last applied). Any live time-boxed hold is already folded
/// into the lists, so Kotlin suspends the resulting package set exactly as
/// before, level-triggered. Takes the clock because a hold ends at an absolute
/// instant and must be re-resolved each tick.
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterAppPolicy(
    env: JNIEnv,
    _class: JClass,
    now: jlong,
) -> jstring {
    with_warden(&env, |w| w.app_policy(now).unwrap_or_else(|e| err_json(&e)))
}

/// The sole ward's LIVE app holds at `now` — a JSON array of
/// `{pkg, state, untilUnix}`, or "" when none. Kotlin diffs it against what it
/// last saw so the ward is told when an app opens for a while, and told again
/// when it goes back to its usual rule.
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterAppHolds(
    env: JNIEnv,
    _class: JClass,
    now: jlong,
) -> jstring {
    with_warden(&env, |w| w.app_holds(now))
}

/// The sole ward's per-app RULE suspensions for `now_unix` — the packages whose
/// `appRules` access is `Blocked` right now (blocked outright, or outside their
/// allowed hours) — as a JSON array of package ids, `[]` when none, or
/// `{"error":…}` when the clause cannot be read (F1). Schedule-
/// dependent, so it is recomputed each call. Kotlin unions this with the standing
/// per-app policy and suspends the union, level-triggered.
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterAppRuleSuspensions(
    env: JNIEnv,
    _class: JClass,
    now_unix: jlong,
) -> jstring {
    with_warden(&env, |w| policy_list_json(w.app_rule_suspensions(now_unix)))
}

/// The sole ward's per-bucket ("named time") suspensions at `now_unix` — the
/// packages whose bucket has spent either axis (day or week) right now — as a
/// JSON array of package ids, `[]` when none, or `{"error":…}` when the clause
/// cannot be read (F1). Extra-adjusted (a granted
/// `time.extend`/gift to a bucket lifts both walls today) and recomputed each
/// call, like [`charterAppRuleSuspensions`]. Kotlin unions this into the same
/// suspend set: spending a bucket suspends only ITS apps, never the device.
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterBucketSuspensions(
    env: JNIEnv,
    _class: JClass,
    now_unix: jlong,
) -> jstring {
    with_warden(&env, |w| policy_list_json(w.bucket_suspensions(now_unix)))
}

/// Every named bucket's day/week picture plus the labelled `askFirst` list —
/// `{"buckets":[BucketView...],"askFirst":[{"pkg","label"}]}` — the ward's own
/// mirror surface (spec D-Bus parity). Built for Task 9's Kotlin UI; not yet
/// consumed by any enforcement path.
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterBucketViews(
    env: JNIEnv,
    _class: JClass,
    now_unix: jlong,
) -> jstring {
    with_warden(&env, |w| w.bucket_views_json(now_unix))
}

/// The sole ward's tethering posture at `now_unix`: `"blocked"`, `"raw"`, or
/// `"filtered"` (the `tethering` clause). Recomputed per tick — time-boxed
/// grants end AT their `until`. Kotlin applies it level-triggered: blocked ⇒
/// DISALLOW_CONFIG_TETHERING; raw ⇒ tethering config free for the window;
/// filtered ⇒ system Wi-Fi hotspot stays locked while the Charter Hotspot runs.
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterTetheringMode(
    env: JNIEnv,
    _class: JClass,
    now_unix: jlong,
) -> jstring {
    with_warden(&env, |w| w.tethering_mode(now_unix).to_string())
}

/// The sole ward's Wi-Fi / Bluetooth posture (the `connections` clause):
/// `{"wifi":"saved|secured|any","bluetooth":"paired|any"}`, or `{"error":…}`
/// when the clause store will not read, in which case Kotlin keeps what it
/// last applied. Kotlin applies it level-triggered to DISALLOW_ADD_WIFI_CONFIG,
/// the minimum Wi-Fi security level and DISALLOW_CONFIG_BLUETOOTH.
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterConnections(
    env: JNIEnv,
    _class: JClass,
) -> jstring {
    with_warden(&env, |w| match w.connections_posture() {
        Ok(p) => serde_json::json!({
            "wifi": p.wifi.as_str(),
            "bluetooth": p.bluetooth.as_str(),
        })
        .to_string(),
        Err(e) => err_json(&e),
    })
}

/// The sole ward's debugging posture at `now_unix` (the `debugging` clause).
/// The values are defined once, above [`DEBUGGING_BLOCKED`]. Recomputed per
/// tick — a window ends AT its `until`. Kotlin applies it level-triggered to
/// DISALLOW_DEBUGGING_FEATURES.
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterDebuggingUntil(
    _env: JNIEnv,
    _class: JClass,
    now_unix: jlong,
) -> jlong {
    let guard = WARDEN.lock().unwrap_or_else(|e| e.into_inner());
    // An uninitialised warden or a panic is "blocked", never "allowed", and a
    // panic must not unwind across the FFI boundary.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        guard
            .as_ref()
            .map_or(DEBUGGING_BLOCKED, |w| w.debugging_until(now_unix))
    }))
    .unwrap_or(DEBUGGING_BLOCKED)
}

/// Kotlin reports what the platform actually did with
/// DISALLOW_DEBUGGING_FEATURES, read back after each tick's debugging step:
/// `1` = not set (adb allowed), `0` = set (blocked), anything else = could not
/// be read. Rides STATUS as `debuggingOpen` (absent while unknown).
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterSetDebuggingOpen(
    env: JNIEnv,
    _class: JClass,
    state: jint,
) -> jstring {
    let open = match state {
        1 => Some(true),
        0 => Some(false),
        _ => None,
    };
    with_warden_mut(&env, |w| {
        w.set_debugging_open(open);
        "{\"ok\":true}".to_string()
    })
}

// ---- screen-lock reset (ABI 7) ---------------------------------------------

/// Take the guardian's accepted screen-lock reset, clearing it: exactly one
/// call ever sees each one. Returns
/// - `""` when none is waiting;
/// - `{"id":"<32 hex>","newPin":"<empty, or 4–16 digits>","ts":<issuedAt>}`
///   for one to apply (`newPin` `""` means remove the screen lock);
/// - `{"error":"…"}` when the warden is not initialised (or a panic was
///   caught). A directive never has an `error` key.
///
/// The PIN lives only in this answer: never on disk, in a log, in STATUS or
/// in an AUDIT. Kotlin reports the outcome with `charterReportScreenLockReset`.
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterTakeScreenLockReset(
    env: JNIEnv,
    _class: JClass,
) -> jstring {
    let mut guard = WARDEN.lock().unwrap_or_else(|e| e.into_inner());
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match guard.as_mut() {
        Some(w) => w.take_screen_lock_reset(),
        None => zeroize::Zeroizing::new(err_json("not initialized")),
    }))
    .unwrap_or_else(|_| zeroize::Zeroizing::new(err_json("internal error (panic recovered)")));
    out(&env, &res)
}

/// Report the outcome of a reset taken with `charterTakeScreenLockReset`:
/// `result` ∈ {`applied`, `failed`, `not_ready`, `notice_failed`}, `at_unix`
/// when it was decided. Replaces that id's `accepted` on STATUS
/// `screenLockResets` and queues the `screenlock.reset` AUDIT. Returns
/// `{"ok":true,"recorded":true}`; `{"ok":true,"recorded":false}` when the id
/// has no `accepted` outcome to replace (one final outcome per id); or
/// `{"error":"…"}` for an unknown result or a malformed id.
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterReportScreenLockReset(
    mut env: JNIEnv,
    _class: JClass,
    id: JString,
    result: JString,
    at_unix: jlong,
) -> jstring {
    let id = jstr(&mut env, id).unwrap_or_default();
    let result = jstr(&mut env, result).unwrap_or_default();
    with_warden_mut(&env, |w| {
        match w.report_screen_lock_reset(&id, &result, at_unix.max(0) as u64) {
            Ok(recorded) => serde_json::json!({ "ok": true, "recorded": recorded }).to_string(),
            Err(e) => err_json(&e),
        }
    })
}

/// What the platform says about the screen lock, each tick: `secure`
/// (`KeyguardManager.isDeviceSecure`), `reset_ready`
/// (`DevicePolicyManager.isResetPasswordTokenActive`) and `reset_supported`
/// (false once `setResetPasswordToken` has thrown `SecurityException`: the
/// platform refuses reset tokens on this device for good). Rides STATUS as
/// `screenLockSecure` / `screenLockResetReady` / `screenLockResetSupported`.
/// Returns `{"ok":true,"changed":bool}`; a change goes out on the next poll
/// rather than waiting for the heartbeat.
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterSetScreenLockState(
    env: JNIEnv,
    _class: JClass,
    secure: jboolean,
    reset_ready: jboolean,
    reset_supported: jboolean,
) -> jstring {
    with_warden_mut(&env, |w| {
        let changed = w.set_screen_lock_state(
            secure != JNI_FALSE,
            reset_ready != JNI_FALSE,
            reset_supported != JNI_FALSE,
        );
        serde_json::json!({ "ok": true, "changed": changed }).to_string()
    })
}

/// The ward-facing "your charter" mirror (spec D8): `{"locked","minutesLeft",
/// "detail","lines"}` JSON, or "" when no charter is configured yet.
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterScheduleView(
    env: JNIEnv,
    _class: JClass,
    now_unix: jlong,
) -> jstring {
    with_warden(&env, |w| w.schedule_view(now_unix))
}

/// The ward's lifeline numbers (`lifeline` clause) as `[{"label","number"}]`
/// JSON, or "" when none apply. The lock screen renders one call button per
/// entry (spec D9 — a locked phone is still a phone).
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterLifeline(
    env: JNIEnv,
    _class: JClass,
) -> jstring {
    with_warden(&env, |w| w.lifeline())
}

/// The ward breaks the glass: an immediate emergency unlock, loudly
/// journaled for the guardian. Returns `{"allowed",...}` JSON: on success
/// `{"allowed":true,"scope","secsLeft","journaled":bool}` (`journaled` false
/// means the guardian may never be told; absent reads as true), otherwise
/// `{"allowed":false,"reason"}`. Refused only when the guardian hasn't enabled
/// it — never for lack of network.
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterBreakGlass(
    env: JNIEnv,
    _class: JClass,
    now_unix: jlong,
) -> jstring {
    with_warden_mut(&env, |w| w.break_glass(now_unix as u64))
}

/// The ward used the shade's emergency-call button (its hold and cancel window
/// completed, and the ward app asked the phone to open its emergency dialler;
/// not proof the dialler appeared or a call was placed): journal the `call.emergency` audit for the
/// guardian, dated by `now_unix`, the press. Returns `{"ok":true}`,
/// `{"ok":false,"reason":"…"}` (unpaired, or the journal would not write) or
/// `{"error":"not initialized"}`; Kotlin treats anything but `ok:true` as
/// "not reported". Never touches the network.
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterEmergencyCallUsed(
    env: JNIEnv,
    _class: JClass,
    now_unix: jlong,
) -> jstring {
    with_warden_mut(&env, |w| w.emergency_call_used(now_unix.max(0) as u64))
}

/// The ward's effective web-content policy as a `DnsFilterPlan` wrapper
/// (`{"revision","plan"}`), or "" when not paired. Kotlin applies it in a
/// DO-pinned VpnService, level-triggered on the revision.
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterDnsPlan(
    env: JNIEnv,
    _class: JClass,
    now_unix: jlong,
) -> jstring {
    // N1: with the pairing unreadable there is no subject, and the plan would
    // be "" — "not paired", which the VPN serves as unrestricted. An error
    // instead: Kotlin's `dnsPlan` reads that as the locked (block-all) plan.
    with_warden(&env, |w| match w.require_readable_pairing() {
        Ok(()) => w.web_dns_plan_at(now_unix),
        Err(e) => err_json(&e),
    })
}

/// Report the device's default browser package (resolved by Kotlin from the
/// platform's `http` handler; "" = unknown). An `onlyThese` time that lists
/// sites implies it allowed (§Times). `{"ok":true}`.
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterSetDefaultBrowser(
    mut env: JNIEnv,
    _class: JClass,
    pkg: JString,
) -> jstring {
    let pkg = opt_jstr(&mut env, pkg).unwrap_or_default();
    with_warden_mut(&env, |w| {
        w.set_default_browser(&pkg);
        "{\"ok\":true}".to_string()
    })
}

/// Report, before each tick, the packages with a visible activity besides the
/// foreground one (picture-in-picture, split screen), as a JSON array of
/// strings. Every limited group among them is charged too. Returns
/// `{"ok":true}`.
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterSetVisiblePackages(
    mut env: JNIEnv,
    _class: JClass,
    pkgs_json: JString,
) -> jstring {
    let json = opt_jstr(&mut env, pkgs_json).unwrap_or_default();
    with_warden_mut(&env, |w| {
        w.set_visible_packages(&json);
        "{\"ok\":true}".to_string()
    })
}

/// Report, every app-gate pass, the apps a guardian rule names that this
/// phone cannot suspend (a JSON string array; ABI 11). STATUS carries them as
/// `unenforceableApps`. Returns `{"ok":true}`.
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterSetUnenforceableApps(
    mut env: JNIEnv,
    _class: JClass,
    pkgs_json: JString,
) -> jstring {
    let json = opt_jstr(&mut env, pkgs_json).unwrap_or_default();
    with_warden_mut(&env, |w| {
        w.set_unenforceable_apps(&json);
        "{\"ok\":true}".to_string()
    })
}

/// Report, every tick, whether the platform grants this app usage access
/// (`held`). Without it the meter is blind: see `Warden::set_usage_access`.
/// `{"ok":true}`.
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterSetUsageAccess(
    env: JNIEnv,
    _class: JClass,
    held: jboolean,
) -> jstring {
    with_warden_mut(&env, |w| {
        w.set_usage_access(held != JNI_FALSE);
        "{\"ok\":true}".to_string()
    })
}

/// The install window as THIS DEVICE saw it:
/// `{"startedAt":N,"endedAt":N|null,"open":bool}`, or `{}` when none has ever
/// opened here. Mutating — it records the open/close edges as it observes them,
/// which is what survives a guardian closing the window early.
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterMaintenanceSpan(
    env: JNIEnv,
    _class: JClass,
    now: jlong,
) -> jstring {
    with_warden_mut(&env, |w| w.maintenance_span(now.max(0) as u64))
}

/// Kotlin reports what changed during that span (only the platform knows
/// package install times); it rides the next STATUS as the guardian's account.
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterSetInstallWindow(
    mut env: JNIEnv,
    _class: JClass,
    report_json: JString,
) -> jstring {
    let json = jstr(&mut env, report_json).unwrap_or_default();
    with_warden_mut(&env, |w| {
        w.set_install_window(&json);
        "{\"ok\":true}".to_string()
    })
}

/// Kotlin reports the platform boot counter it is running under
/// (`Settings.Global.BOOT_COUNT`); the warden counts the boots it MISSED and
/// rides the tally on STATUS, which is the only trace a safe-mode holiday
/// leaves behind (S1).
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterNoteBoot(
    env: JNIEnv,
    _class: JClass,
    boot_count: jlong,
    now_unix: jlong,
) -> jstring {
    with_warden_mut(&env, |w| {
        w.note_boot(boot_count.max(0) as u64, now_unix.max(0) as u64);
        "{\"ok\":true}".to_string()
    })
}

/// Kotlin reports the device's installed launchable apps (JSON `[{pkg,label}]`);
/// they ride the next STATUS so the guardian can pick apps by name.
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterSetInstalledApps(
    mut env: JNIEnv,
    _class: JClass,
    apps_json: JString,
) -> jstring {
    let json = jstr(&mut env, apps_json).unwrap_or_default();
    with_warden_mut(&env, |w| {
        w.set_installed_apps(&json);
        "{\"ok\":true}".to_string()
    })
}

#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterIngestClause(
    mut env: JNIEnv,
    _class: JClass,
    event_json: JString,
    now_unix: jlong,
) -> jstring {
    let ev = match jstr(&mut env, event_json) {
        Ok(s) => s,
        Err(e) => return out(&env, &err_json(&e)),
    };
    with_warden_mut(&env, |w| {
        serde_json::to_string(&w.ingest_clause(&ev, now_unix as u64)).unwrap_or_default()
    })
}

/// `foreground_pkg` is the SAME single foreground-package probe Kotlin already
/// makes for the screen credit (`WardenController.tickAndApply`) — never a
/// second probe. It attributes this tick's elapsed interval to a named-times
/// bucket ("Play") alongside the ordinary screen credit, when the package
/// belongs to one.
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterTick(
    mut env: JNIEnv,
    _class: JClass,
    active_subject_hex: JString,
    screen_interactive: jni::sys::jboolean,
    now_unix: jlong,
    foreground_pkg: JString,
) -> jstring {
    let active = opt_jstr(&mut env, active_subject_hex);
    let fg = opt_jstr(&mut env, foreground_pkg);
    let screen = screen_interactive != 0;
    with_warden_mut(&env, |w| {
        let decisions = w.tick(active.as_deref(), screen, now_unix, fg.as_deref());
        serde_json::to_string(&decisions).unwrap_or_default()
    })
}

#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterTimeLeft(
    env: JNIEnv,
    _class: JClass,
    _subject_hex: JString,
    now_unix: jlong,
) -> jstring {
    with_warden(&env, |w| {
        serde_json::to_string(&w.time_left(now_unix)).unwrap_or_default()
    })
}

#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterLockInfo(
    env: JNIEnv,
    _class: JClass,
    _subject_hex: JString,
    now_unix: jlong,
) -> jstring {
    with_warden(&env, |w| {
        serde_json::to_string(&w.lock_info(now_unix)).unwrap_or_default()
    })
}

/// Packages that may keep playing through the lock + the grace remaining.
/// `audio_playing` comes from the platform (`AudioManager.isMusicActive`) —
/// the exemption is about audio actually sounding, not about an app being named.
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterListeningView(
    env: JNIEnv,
    _class: JClass,
    now_unix: jlong,
    locked: jni::sys::jboolean,
    audio_playing: jni::sys::jboolean,
) -> jstring {
    with_warden_mut(&env, |w| {
        w.listening_view(now_unix as u64, locked != 0, audio_playing != 0)
    })
}

/// Packages that may be OPENED though the device is locked. Takes the lock
/// REASON because only "schedule" and "budget" exempt anything — a
/// stand-down or a malformed charter never does.
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterAlwaysAvailable(
    mut env: JNIEnv,
    _class: JClass,
    now_unix: jlong,
    locked: jni::sys::jboolean,
    lock_reason: JString,
) -> jstring {
    let reason = match jstr(&mut env, lock_reason) {
        Ok(s) => s,
        Err(e) => return out(&env, &err_json(&e)),
    };
    with_warden(&env, |w| {
        w.always_available_view(now_unix as u64, locked != 0, &reason)
    })
}

#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterSetEnforceMode(
    mut env: JNIEnv,
    _class: JClass,
    mode: JString,
) {
    if let Ok(m) = jstr(&mut env, mode) {
        if let Some(w) = WARDEN.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            w.set_enforce_mode(&m);
        }
    }
}

#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterShutdown(
    _env: JNIEnv,
    _class: JClass,
    _obj: JObject,
) {
    *WARDEN.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

// ---- local link -----------------------------------------------------------

/// Kotlin's NsdManager result: the FULL current set of guardian carrier
/// addresses, `{"addrs":["192.168.1.5:47615"]}` → `{"ok":true}`. Never blocks
/// on the network.
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterLinkDiscovered(
    mut env: JNIEnv,
    _class: JClass,
    addrs_json: JString,
) -> jstring {
    let json = match jstr(&mut env, addrs_json) {
        Ok(s) => s,
        Err(e) => return out(&env, &err_json(&e)),
    };
    with_warden(&env, |w| match w.link_discovered(&json) {
        Ok(()) => "{\"ok\":true}".into(),
        Err(e) => err_json(&e),
    })
}

/// Network change, screen-on, liveness alarm: retry the link now (its timers
/// stop while the phone sleeps). `{"ok":true}`.
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterLinkKick(
    env: JNIEnv,
    _class: JClass,
) -> jstring {
    with_warden(&env, |w| {
        w.link_kick();
        "{\"ok\":true}".into()
    })
}

/// The link snapshot (`connected`, `sessions`, `candidates`, `remembered`,
/// `outbox`, `lastError`) plus `running` and `appliedSeq`, or
/// `{"running":false,…}` while there is no link.
#[no_mangle]
pub extern "system" fn Java_org_forgesworn_charter_native_CharterNative_charterLinkState(
    env: JNIEnv,
    _class: JClass,
) -> jstring {
    with_warden(&env, |w| w.link_state_json())
}

// ---- lock plumbing --------------------------------------------------------

fn with_warden(env: &JNIEnv, f: impl FnOnce(&Warden) -> String) -> jstring {
    // Recover from a poisoned lock instead of bricking every later call, and
    // never let a panic unwind across the FFI boundary (UB) — surface an error.
    let guard = WARDEN.lock().unwrap_or_else(|e| e.into_inner());
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match guard.as_ref() {
        Some(w) => f(w),
        None => err_json("not initialized"),
    }))
    .unwrap_or_else(|_| err_json("internal error (panic recovered)"));
    out(env, &res)
}

fn with_warden_mut(env: &JNIEnv, f: impl FnOnce(&mut Warden) -> String) -> jstring {
    let mut guard = WARDEN.lock().unwrap_or_else(|e| e.into_inner());
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match guard.as_mut() {
        Some(w) => f(w),
        None => err_json("not initialized"),
    }))
    .unwrap_or_else(|_| err_json("internal error (panic recovered)"));
    out(env, &res)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// F1: a policy list that could not be worked out reaches Kotlin as an
    /// error, never as the `[]` that means "suspend nothing".
    #[test]
    fn a_failed_policy_list_is_an_error_not_an_empty_list() {
        assert_eq!(policy_list_json(Ok(vec!["a.b".into()])), r#"["a.b"]"#);
        assert_eq!(policy_list_json(Ok(Vec::new())), "[]");
        let e = policy_list_json(Err("apps clause unreadable".into()));
        let v: serde_json::Value = serde_json::from_str(&e).unwrap();
        assert_eq!(v["error"], "apps clause unreadable");
    }
}
