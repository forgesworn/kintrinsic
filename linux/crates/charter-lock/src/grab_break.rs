//! Take the input from another client that holds a grab.
//!
//! The ward's apps are frozen while the lock is up, so a grab one of them
//! held (an open menu, a game capturing the mouse) is never let go. The X
//! server's own XKB private action "Ungrab" (the one behind `XF86Ungrab`)
//! deactivates every active grab without touching the client that held it.
//! The lock binds it to one unused keycode for a moment, fires that key with
//! XTEST, takes the grab, and puts the key back exactly as it was. Never
//! "ClsGrb": that one kills the grabbing client.
//!
//! A marker file records the borrowed key before it is changed, so a lock
//! killed part-way leaves nothing behind: the next lock puts it back first.

use std::error::Error;

use x11rb::connection::Connection;
use x11rb::protocol::xkb::{
    self, ConnectionExt as _, KeySymMap, MapPart, SetMapAux, SetMapAuxKeyActions, SetMapFlags, ID,
};
use x11rb::protocol::xproto::ConnectionExt as _;
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;
use x11rb::x11_utils::{Serialize as _, TryParse as _};

/// `XF86Ungrab`, the keysym the action is bound under.
pub const XF86_UNGRAB: u32 = 0x1008_fe20;

/// Where the borrowed key is recorded while it is bound.
const MARKER: &str = "/var/lib/charter/lock-ungrab-key";

/// The XKB action `Private(type=0x86, data="Ungrab")`.
pub fn ungrab_action() -> [u8; 8] {
    [0x86, b'U', b'n', b'g', b'r', b'a', b'b', 0]
}

/// The highest keycode with no symbols and no actions, the one least likely
/// to be on a real keyboard. `keys[i]` is `(symbol count, action count)` for
/// keycode `first + i`.
pub fn spare_keycode(first: u8, keys: &[(usize, u8)]) -> Option<u8> {
    keys.iter()
        .enumerate()
        .rev()
        .find(|(_, (syms, acts))| *syms == 0 && *acts == 0)
        .and_then(|(i, _)| u8::try_from(first as usize + i).ok())
}

/// Whether a key carries the binding the lock makes, whole or half made
/// (symbol set, action not yet), so a leftover is only ever cleared from a
/// key that still looks like ours.
pub fn is_our_binding(syms: &[u32], actions: &[[u8; 8]]) -> bool {
    syms == [XF86_UNGRAB] && (actions.is_empty() || actions == [ungrab_action()])
}

/// A borrowed key: which display and keycode, and its type/group/width
/// before it was changed (its symbols and actions were empty).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Borrowed {
    pub display: String,
    pub keycode: u8,
    pub kt_index: [u8; 4],
    pub group_info: u8,
    pub width: u8,
}

impl Borrowed {
    pub fn encode(&self) -> String {
        let k = self.kt_index;
        format!(
            "{} {} {} {} {} {} {} {}\n",
            self.display, self.keycode, k[0], k[1], k[2], k[3], self.group_info, self.width
        )
    }

    pub fn decode(s: &str) -> Option<Borrowed> {
        let f: Vec<&str> = s.split_whitespace().collect();
        if f.len() != 8 {
            return None;
        }
        let n = |i: usize| f[i].parse::<u8>().ok();
        Some(Borrowed {
            display: f[0].to_string(),
            keycode: n(1)?,
            kt_index: [n(2)?, n(3)?, n(4)?, n(5)?],
            group_info: n(6)?,
            width: n(7)?,
        })
    }
}

fn kbd() -> u16 {
    ID::USE_CORE_KBD.into()
}

/// The key range plus one key's symbols and actions, as the server has them.
struct KeyView {
    min: u8,
    max: u8,
    syms: Vec<KeySymMap>,
    acts: Vec<u8>,
    actions: Vec<xkb::Action>,
    first: u8,
}

fn read_keys(conn: &RustConnection) -> Result<KeyView, Box<dyn Error>> {
    let r = conn
        .xkb_get_map(
            kbd(),
            MapPart::KEY_SYMS | MapPart::KEY_ACTIONS,
            MapPart::from(0u16),
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0u16.into(),
            0,
            0,
            0,
            0,
            0,
            0,
        )?
        .reply()?;
    let syms = r.map.syms_rtrn.ok_or("no key symbols in the XKB map")?;
    let ka = r.map.key_actions.ok_or("no key actions in the XKB map")?;
    if r.first_key_sym != r.first_key_action || syms.len() != ka.acts_rtrn_count.len() {
        return Err("XKB map ranges do not line up".into());
    }
    Ok(KeyView {
        min: r.min_key_code,
        max: r.max_key_code,
        first: r.first_key_sym,
        syms,
        acts: ka.acts_rtrn_count,
        actions: ka.acts_rtrn_acts,
    })
}

impl KeyView {
    /// Symbols and action bytes of one keycode.
    fn key(&self, keycode: u8) -> Option<(&KeySymMap, Vec<[u8; 8]>)> {
        let i = keycode.checked_sub(self.first)? as usize;
        let sm = self.syms.get(i)?;
        let start: usize = self.acts[..i].iter().map(|c| *c as usize).sum();
        let n = *self.acts.get(i)? as usize;
        let acts = self
            .actions
            .get(start..start + n)?
            .iter()
            .map(|a| a.serialize())
            .collect();
        Some((sm, acts))
    }
}

/// Set one key's symbols, then its actions, nothing else. Two requests:
/// Xorg checks a SetMap's action counts against the key widths it held
/// before that request when only part of the key range is sent, so actions
/// for a key that had none are refused unless its symbols are already in.
fn set_key(
    conn: &RustConnection,
    view: &KeyView,
    keycode: u8,
    sym_map: KeySymMap,
    actions: Vec<[u8; 8]>,
) -> Result<(), Box<dyn Error>> {
    let total_syms = sym_map.syms.len() as u16;
    let syms_only = SetMapAux {
        syms: Some(vec![sym_map]),
        key_actions: actions.is_empty().then(|| SetMapAuxKeyActions {
            actions_count: vec![0],
            actions: Vec::new(),
        }),
        ..Default::default()
    };
    let n = u8::from(actions.is_empty());
    set_map(
        conn,
        view,
        (keycode, 1, total_syms),
        (keycode, n, 0),
        &syms_only,
    )?;
    if actions.is_empty() {
        return Ok(());
    }
    let n_acts = actions.len() as u16;
    let actions = actions
        .iter()
        .map(|b| xkb::Action::try_parse(b).map(|(a, _)| a))
        .collect::<Result<Vec<_>, _>>()?;
    let acts_only = SetMapAux {
        key_actions: Some(SetMapAuxKeyActions {
            actions_count: vec![n_acts as u8],
            actions,
        }),
        ..Default::default()
    };
    set_map(conn, view, (0, 0, 0), (keycode, 1, n_acts), &acts_only)
}

/// One XKB SetMap of `(first, count, total)` key symbols and key actions.
fn set_map(
    conn: &RustConnection,
    view: &KeyView,
    syms: (u8, u8, u16),
    acts: (u8, u8, u16),
    aux: &SetMapAux,
) -> Result<(), Box<dyn Error>> {
    conn.xkb_set_map(
        kbd(),
        SetMapFlags::from(0u16),
        view.min,
        view.max,
        0,
        0,
        syms.0,
        syms.1,
        syms.2,
        acts.0,
        acts.1,
        acts.2,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0u16.into(),
        aux,
    )?
    .check()?;
    Ok(())
}

fn restore(conn: &RustConnection, view: &KeyView, b: &Borrowed) -> Result<(), Box<dyn Error>> {
    let sm = KeySymMap {
        kt_index: b.kt_index,
        group_info: b.group_info,
        width: b.width,
        syms: Vec::new(),
    };
    set_key(conn, view, b.keycode, sm, Vec::new())
}

fn use_xkb(conn: &RustConnection) -> Result<(), Box<dyn Error>> {
    let v = conn.xkb_use_extension(1, 0)?.reply()?;
    if !v.supported {
        return Err("the X server's XKB is not usable".into());
    }
    Ok(())
}

/// Put back a key a killed lock left bound on this display. Only a key that
/// still carries exactly our binding is touched; anything else just drops
/// the marker.
pub fn clear_leftover(conn: &RustConnection, display: &str) {
    let Ok(text) = std::fs::read_to_string(MARKER) else {
        return;
    };
    let Some(b) = Borrowed::decode(&text) else {
        let _ = std::fs::remove_file(MARKER);
        return;
    };
    if b.display != display {
        return;
    }
    let outcome = use_xkb(conn).and_then(|_| {
        let view = read_keys(conn)?;
        let ours = view
            .key(b.keycode)
            .is_some_and(|(sm, acts)| is_our_binding(&sm.syms, &acts));
        if ours {
            restore(conn, &view, &b)?;
            eprintln!(
                "charter-lock: put back keycode {} left bound by an earlier lock",
                b.keycode
            );
        }
        Ok(())
    });
    match outcome {
        Ok(()) => {
            let _ = std::fs::remove_file(MARKER);
        }
        Err(e) => eprintln!("charter-lock: could not check the leftover key binding: {e}"),
    }
}

/// Break every active grab on this display, then call `seize` to take the
/// input, then put the borrowed key back. Returns what `seize` returned.
pub fn break_then_seize(
    conn: &RustConnection,
    display: &str,
    seize: impl FnOnce() -> Result<bool, Box<dyn Error>>,
) -> Result<bool, Box<dyn Error>> {
    use_xkb(conn)?;
    conn.xtest_get_version(2, 2)?.reply()?;
    let view = read_keys(conn)?;
    let counts: Vec<(usize, u8)> = view
        .syms
        .iter()
        .zip(&view.acts)
        .map(|(s, a)| (s.syms.len(), *a))
        .collect();
    let keycode = spare_keycode(view.first, &counts).ok_or("no unused keycode to borrow")?;
    let (orig, _) = view.key(keycode).ok_or("keycode out of range")?;
    let borrowed = Borrowed {
        display: display.to_string(),
        keycode,
        kt_index: orig.kt_index,
        group_info: orig.group_info,
        width: orig.width,
    };
    if let Err(e) = std::fs::write(MARKER, borrowed.encode()) {
        eprintln!("charter-lock: could not record the borrowed key ({e}); going ahead");
    }
    let bound = KeySymMap {
        kt_index: [0; 4], // ONE_LEVEL, the canonical first type
        group_info: 1,
        width: 1,
        syms: vec![XF86_UNGRAB],
    };
    let result = set_key(conn, &view, keycode, bound, vec![ungrab_action()]).and_then(|_| {
        // KeyPress = 2, KeyRelease = 3, on the core keyboard's XTEST device.
        conn.xtest_fake_input(2, keycode, 0, x11rb::NONE, 0, 0, 0)?;
        conn.xtest_fake_input(3, keycode, 0, x11rb::NONE, 0, 0, 0)?;
        // A round trip, so both are processed before the grab is asked for.
        conn.get_input_focus()?.reply()?;
        seize()
    });
    // Always put the key back, whatever happened above.
    match restore(conn, &view, &borrowed) {
        Ok(()) => {
            let _ = std::fs::remove_file(MARKER);
        }
        Err(e) => eprintln!(
            "charter-lock: could not put back keycode {keycode} ({e}); the next lock will"
        ),
    }
    conn.flush()?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_highest_empty_key_is_borrowed() {
        let keys = [(1, 0), (0, 0), (2, 1), (0, 0), (0, 1), (3, 0)];
        assert_eq!(spare_keycode(8, &keys), Some(11));
        assert_eq!(spare_keycode(8, &[(1, 0), (0, 1)]), None);
        assert_eq!(spare_keycode(8, &[]), None);
    }

    #[test]
    fn the_action_is_the_ungrab_private_action_never_clsgrb() {
        let a = ungrab_action();
        assert_eq!(a[0], 0x86);
        assert_eq!(&a[1..7], b"Ungrab");
        assert_ne!(&a[1..7], b"ClsGrb");
    }

    #[test]
    fn only_a_key_carrying_exactly_our_binding_is_ours() {
        assert!(is_our_binding(&[XF86_UNGRAB], &[ungrab_action()]));
        assert!(is_our_binding(&[XF86_UNGRAB], &[]));
        assert!(!is_our_binding(
            &[XF86_UNGRAB],
            &[[0x86, b'C', b'l', b's', b'G', b'r', b'b', 0]]
        ));
        assert!(!is_our_binding(&[], &[]));
        assert!(!is_our_binding(&[0x71], &[ungrab_action()]));
        assert!(!is_our_binding(
            &[XF86_UNGRAB, XF86_UNGRAB],
            &[ungrab_action(), ungrab_action()]
        ));
    }

    #[test]
    fn the_marker_round_trips_and_rejects_junk() {
        let b = Borrowed {
            display: ":0".into(),
            keycode: 247,
            kt_index: [0, 1, 2, 3],
            group_info: 0,
            width: 0,
        };
        assert_eq!(Borrowed::decode(&b.encode()), Some(b));
        assert_eq!(Borrowed::decode(":0 300 0 0 0 0 0 0"), None);
        assert_eq!(Borrowed::decode(":0 12"), None);
        assert_eq!(Borrowed::decode(""), None);
    }
}
