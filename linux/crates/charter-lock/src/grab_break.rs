//! Take the input from another client that holds a grab.
//!
//! The ward's apps are frozen while the lock is up, so a grab one of them
//! held (an open menu, a game capturing the mouse) is never let go. The X
//! server's own XKB private action "Ungrab" (the one behind `XF86Ungrab`)
//! deactivates every active grab without touching the client that held it.
//! The lock binds it to one keycode for a moment, fires that key with
//! XTEST, takes the grab, and puts the key back exactly as it was. Never
//! "ClsGrb": that one kills the grabbing client.
//!
//! The press must reach XKB whatever the ward has set, so the AccessX
//! filters that can swallow it (Slow Keys, Bounce Keys) are off for the
//! press only, and a keycode is borrowed even when none is free.
//!
//! A marker file records the borrowed key and the controls before either is
//! changed, so a lock killed part-way leaves nothing behind: the next lock
//! puts them back first.

use std::error::Error;

use x11rb::connection::Connection;
use x11rb::protocol::xkb::{
    self, BoolCtrl, ConnectionExt as _, Control, KeySymMap, MapPart, SetMapAux,
    SetMapAuxKeyActions, SetMapFlags, ID,
};
use x11rb::protocol::xproto::ConnectionExt as _;
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;
use x11rb::x11_utils::{Serialize as _, TryParse as _};

/// `XF86Ungrab`, the keysym the action is bound under.
pub const XF86_UNGRAB: u32 = 0x1008_fe20;

/// Where the borrowed key is recorded while it is bound.
const MARKER: &str = "/var/lib/charter/lock-ungrab-key";

/// The AccessX controls that can discard a key press: Slow Keys (a press
/// must be held) and Bounce Keys (a press soon after the last is dropped).
/// Sticky Keys, Mouse Keys and the AccessX shortcuts do not filter a key
/// that carries this action, and turning Sticky Keys off would drop the
/// ward's latched modifiers, so they are left alone.
pub const FILTERS: u32 = 0b110; // SLOW_KEYS | BOUNCE_KEYS

/// The XKB action `Private(type=0x86, data="Ungrab")`.
pub fn ungrab_action() -> [u8; 8] {
    [0x86, b'U', b'n', b'g', b'r', b'a', b'b', 0]
}

/// The keycode to borrow: the highest with no symbols and no actions (the
/// one least likely to be on a real keyboard), else the highest of all, its
/// whole description saved and put back. `keys[i]` is `(symbol count,
/// action count)` for keycode `first + i`, up to the maximum keycode. The
/// maximum itself is never used: Xorg leaves it out when it checks a SetMap
/// that sets actions alone, so actions on it are refused.
pub fn spare_keycode(first: u8, keys: &[(usize, u8)]) -> Option<u8> {
    let keys = &keys[..keys.len().checked_sub(1)?];
    let i = keys
        .iter()
        .rposition(|(syms, acts)| *syms == 0 && *acts == 0)
        .or_else(|| keys.len().checked_sub(1))?;
    u8::try_from(first as usize + i).ok()
}

/// Whether a key carries the binding the lock makes, whole or half made
/// (symbol set, action not yet), so a leftover is only ever cleared from a
/// key that still looks like ours.
pub fn is_our_binding(syms: &[u32], actions: &[[u8; 8]]) -> bool {
    syms == [XF86_UNGRAB] && (actions.is_empty() || actions == [ungrab_action()])
}

/// The enabled controls with the filters cleared, or `None` when none of
/// them is on (nothing to change, nothing to put back).
pub fn without_filters(enabled: u32) -> Option<u32> {
    (enabled & FILTERS != 0).then_some(enabled & !FILTERS)
}

/// A borrowed key: which display and keycode, its whole description before
/// it was changed, and the enabled controls when the filters were cleared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Borrowed {
    pub display: String,
    pub keycode: u8,
    pub kt_index: [u8; 4],
    pub group_info: u8,
    pub width: u8,
    pub syms: Vec<u32>,
    pub actions: Vec<[u8; 8]>,
    pub controls: Option<u32>,
}

/// More symbols than any key can have (4 groups of 255 levels).
const MAX_SYMS: usize = 4 * 255;

impl Borrowed {
    /// `v2 display keycode kt0..kt3 group_info width controls|- nsyms syms… nacts acts…`
    pub fn encode(&self) -> String {
        let k = self.kt_index;
        let mut f = vec![
            "v2".to_string(),
            self.display.clone(),
            self.keycode.to_string(),
        ];
        f.extend(k.iter().map(u8::to_string));
        f.push(self.group_info.to_string());
        f.push(self.width.to_string());
        f.push(self.controls.map_or("-".into(), |c| format!("{c:x}")));
        f.push(self.syms.len().to_string());
        f.extend(self.syms.iter().map(|s| format!("{s:x}")));
        f.push(self.actions.len().to_string());
        f.extend(
            self.actions
                .iter()
                .map(|a| a.iter().map(|b| format!("{b:02x}")).collect::<String>()),
        );
        f.join(" ") + "\n"
    }

    /// The current format, or the first one (an empty key, no controls).
    pub fn decode(s: &str) -> Option<Borrowed> {
        let f: Vec<&str> = s.split_whitespace().collect();
        let u8_at = |i: usize| f.get(i)?.parse::<u8>().ok();
        if f.len() == 8 && f[0] != "v2" {
            return Some(Borrowed {
                display: f[0].to_string(),
                keycode: u8_at(1)?,
                kt_index: [u8_at(2)?, u8_at(3)?, u8_at(4)?, u8_at(5)?],
                group_info: u8_at(6)?,
                width: u8_at(7)?,
                syms: Vec::new(),
                actions: Vec::new(),
                controls: None,
            });
        }
        if f.first() != Some(&"v2") {
            return None;
        }
        let controls = match *f.get(9)? {
            "-" => None,
            c => Some(u32::from_str_radix(c, 16).ok()?),
        };
        let n_syms: usize = f.get(10)?.parse().ok().filter(|n| *n <= MAX_SYMS)?;
        let syms = f
            .get(11..11 + n_syms)?
            .iter()
            .map(|s| u32::from_str_radix(s, 16).ok())
            .collect::<Option<Vec<_>>>()?;
        let at = 11 + n_syms;
        let n_acts: usize = f.get(at)?.parse().ok().filter(|n| *n <= MAX_SYMS)?;
        let actions = f
            .get(at + 1..at + 1 + n_acts)?
            .iter()
            .map(|a| hex_action(a))
            .collect::<Option<Vec<_>>>()?;
        if f.len() != at + 1 + n_acts {
            return None;
        }
        Some(Borrowed {
            display: f[1].to_string(),
            keycode: u8_at(2)?,
            kt_index: [u8_at(3)?, u8_at(4)?, u8_at(5)?, u8_at(6)?],
            group_info: u8_at(7)?,
            width: u8_at(8)?,
            syms,
            actions,
            controls,
        })
    }
}

fn hex_action(s: &str) -> Option<[u8; 8]> {
    if s.len() != 16 || !s.is_ascii() {
        return None;
    }
    let mut a = [0u8; 8];
    for (i, b) in a.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(a)
}

/// Write the marker whole or not at all: a private temporary file, synced,
/// then renamed over the marker.
fn write_marker(text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let tmp = format!("{MARKER}.tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(text.as_bytes())?;
    f.sync_all()?;
    std::fs::rename(&tmp, MARKER)
}

/// The marker's text, if it is a root-owned regular file.
fn read_marker() -> Option<String> {
    use std::os::unix::fs::MetadataExt as _;
    let m = std::fs::symlink_metadata(MARKER).ok()?;
    if !m.is_file() || m.uid() != 0 {
        return None;
    }
    std::fs::read_to_string(MARKER).ok()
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

/// Put a borrowed key back as it was: symbols, type, groups, width and
/// actions.
fn restore(conn: &RustConnection, view: &KeyView, b: &Borrowed) -> Result<(), Box<dyn Error>> {
    let sm = KeySymMap {
        kt_index: b.kt_index,
        group_info: b.group_info,
        width: b.width,
        syms: b.syms.clone(),
    };
    set_key(conn, view, b.keycode, sm, b.actions.clone())
}

fn enabled_controls(conn: &RustConnection) -> Result<u32, Box<dyn Error>> {
    Ok(conn
        .xkb_get_controls(kbd())?
        .reply()?
        .enabled_controls
        .into())
}

/// Set the filter controls to their bits in `enabled`; nothing else changes.
fn set_filters(conn: &RustConnection, enabled: u32) -> Result<(), Box<dyn Error>> {
    let zero = 0u8.into();
    conn.xkb_set_controls(
        kbd(),
        zero,
        zero,
        zero,
        zero,
        0u16.into(),
        0u16.into(),
        0u16.into(),
        0u16.into(),
        0,
        0,
        0u16.into(),
        BoolCtrl::from(FILTERS),
        BoolCtrl::from(enabled & FILTERS),
        Control::CONTROLS_ENABLED,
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
        0u32.into(),
        0u32.into(),
        0u16.into(),
        0u16.into(),
        &[0; 32],
    )?
    .check()?;
    Ok(())
}

fn use_xkb(conn: &RustConnection) -> Result<(), Box<dyn Error>> {
    let v = conn.xkb_use_extension(1, 0)?.reply()?;
    if !v.supported {
        return Err("the X server's XKB is not usable".into());
    }
    Ok(())
}

/// Put back a key (and the filter controls) a killed lock left changed on
/// this display. Only a key that still carries exactly our binding is
/// touched: the controls are cleared only while it does, so a key that no
/// longer looks ours (another server since, or already put back) means
/// there is nothing to undo. Anything else just drops the marker.
pub fn clear_leftover(conn: &RustConnection, display: &str) {
    let Some(text) = read_marker() else {
        return;
    };
    let Some(b) = Borrowed::decode(&text) else {
        eprintln!("charter-lock: ignoring an unreadable borrowed-key record");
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
            if let Some(c) = b.controls {
                set_filters(conn, c)?;
            }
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
/// input, then put the borrowed key and the controls back. Returns what
/// `seize` returned.
pub fn break_then_seize<T>(
    conn: &RustConnection,
    display: &str,
    seize: impl FnOnce() -> Result<T, Box<dyn Error>>,
) -> Result<T, Box<dyn Error>> {
    use_xkb(conn)?;
    conn.xtest_get_version(2, 2)?.reply()?;
    let view = read_keys(conn)?;
    let enabled = enabled_controls(conn)?;
    let counts: Vec<(usize, u8)> = view
        .syms
        .iter()
        .zip(&view.acts)
        .map(|(s, a)| (s.syms.len(), *a))
        .collect();
    let keycode = spare_keycode(view.first, &counts).ok_or("the keyboard has no keycodes")?;
    let (orig, orig_actions) = view.key(keycode).ok_or("keycode out of range")?;
    let cleared = without_filters(enabled);
    let borrowed = Borrowed {
        display: display.to_string(),
        keycode,
        kt_index: orig.kt_index,
        group_info: orig.group_info,
        width: orig.width,
        syms: orig.syms.clone(),
        actions: orig_actions,
        controls: cleared.map(|_| enabled),
    };
    if let Err(e) = write_marker(&borrowed.encode()) {
        eprintln!("charter-lock: could not record the borrowed key ({e}); going ahead");
    }
    let bound = KeySymMap {
        kt_index: [0; 4], // ONE_LEVEL, the canonical first type
        group_info: 1,
        width: 1,
        syms: vec![XF86_UNGRAB],
    };
    // The controls are cleared only once the key is bound (and put back
    // before it is), so a leftover key that is ours is the only sign that
    // they may need putting back.
    let mut filters_off = false;
    let result = set_key(conn, &view, keycode, bound, vec![ungrab_action()]).and_then(|_| {
        if let Some(c) = cleared {
            set_filters(conn, c)?;
            filters_off = true;
        }
        // KeyPress = 2, KeyRelease = 3, on the core keyboard's XTEST device.
        conn.xtest_fake_input(2, keycode, 0, x11rb::NONE, 0, 0, 0)?;
        conn.xtest_fake_input(3, keycode, 0, x11rb::NONE, 0, 0, 0)?;
        // A round trip, so both are processed before the grab is asked for.
        conn.get_input_focus()?.reply()?;
        seize()
    });
    // Always put the controls and the key back, whatever happened above.
    let controls = if filters_off {
        set_filters(conn, enabled)
    } else {
        Ok(())
    };
    match controls.and(restore(conn, &view, &borrowed)) {
        Ok(()) => {
            let _ = std::fs::remove_file(MARKER);
        }
        Err(e) => eprintln!(
            "charter-lock: could not put back keycode {keycode} or the key filters ({e}); the next lock will"
        ),
    }
    conn.flush()?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_highest_empty_key_is_borrowed_else_the_highest_key() {
        let keys = [(1, 0), (0, 0), (2, 1), (0, 0), (0, 1), (3, 0)];
        assert_eq!(spare_keycode(8, &keys), Some(11));
        // Every keycode filled: the highest is borrowed anyway.
        assert_eq!(spare_keycode(8, &[(1, 0), (0, 1), (1, 1)]), Some(9));
        assert_eq!(spare_keycode(250, &[(1, 0); 6]), Some(254));
        // Never the maximum keycode, even when it is the empty one.
        assert_eq!(spare_keycode(250, &[(1, 0), (1, 0), (0, 0)]), Some(251));
        assert_eq!(spare_keycode(8, &[(0, 0)]), None);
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
    fn only_slow_and_bounce_keys_are_cleared_and_only_when_on() {
        assert_eq!(
            u32::from(BoolCtrl::SLOW_KEYS | BoolCtrl::BOUNCE_KEYS),
            FILTERS
        );
        let sticky = u32::from(BoolCtrl::STICKY_KEYS);
        let mouse = u32::from(BoolCtrl::MOUSE_KEYS);
        assert_eq!(without_filters(sticky | mouse), None);
        assert_eq!(without_filters(0), None);
        let slow = u32::from(BoolCtrl::SLOW_KEYS);
        let bounce = u32::from(BoolCtrl::BOUNCE_KEYS);
        assert_eq!(without_filters(slow | sticky), Some(sticky));
        assert_eq!(without_filters(bounce), Some(0));
    }

    fn sample() -> Borrowed {
        Borrowed {
            display: ":0".into(),
            keycode: 255,
            kt_index: [0, 1, 2, 3],
            group_info: 2,
            width: 2,
            syms: vec![0xffc9, 0x1008ff20, 0x41, 0x61],
            actions: vec![
                [1, 2, 3, 4, 5, 6, 7, 8],
                [0; 8],
                [0xff; 8],
                [0x86, 0, 0, 0, 0, 0, 0, 9],
            ],
            controls: Some(0x0000_1c06),
        }
    }

    #[test]
    fn the_marker_round_trips_a_whole_key_and_the_controls() {
        let b = sample();
        assert_eq!(Borrowed::decode(&b.encode()), Some(b.clone()));
        let empty = Borrowed {
            syms: Vec::new(),
            actions: Vec::new(),
            controls: None,
            ..b
        };
        assert_eq!(Borrowed::decode(&empty.encode()), Some(empty));
    }

    #[test]
    fn the_first_marker_format_is_still_read() {
        assert_eq!(
            Borrowed::decode(":0 247 0 1 2 3 0 0\n"),
            Some(Borrowed {
                display: ":0".into(),
                keycode: 247,
                kt_index: [0, 1, 2, 3],
                group_info: 0,
                width: 0,
                syms: Vec::new(),
                actions: Vec::new(),
                controls: None,
            })
        );
    }

    #[test]
    fn a_junk_marker_is_rejected() {
        let good = sample().encode();
        assert_eq!(Borrowed::decode(":0 300 0 0 0 0 0 0"), None);
        assert_eq!(Borrowed::decode(":0 12"), None);
        assert_eq!(Borrowed::decode(""), None);
        assert_eq!(Borrowed::decode("v2"), None);
        // Cut short, a symbol count that does not match, trailing junk,
        // a bad action, a bad controls field.
        assert_eq!(Borrowed::decode(&good[..good.len() - 10]), None);
        assert_eq!(Borrowed::decode(&good.replace(" 4 ffc9", " 5 ffc9")), None);
        assert_eq!(Borrowed::decode(&format!("{} x", good.trim())), None);
        assert_eq!(
            Borrowed::decode(&good.replace("ffffffffffffffff", "fffffffffffffffz")),
            None
        );
        assert_eq!(Borrowed::decode(&good.replace(" 1c06 ", " zz ")), None);
        assert_eq!(Borrowed::decode("v2 :0 1 0 0 0 0 0 0 - 99999"), None);
    }
}
