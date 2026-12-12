//! Map Wayland keyboard keycodes to the bytes the pty gets.
//!
//! The `wl_keyboard` key field carries the raw evdev code by
//! protocol; the dispatch handler adds 8 at the boundary, so
//! everything in this module speaks XKB keycodes (evdev + 8),
//! like a client feeding xkbcommon. (Expecting evdev+8 on the
//! wire paired with our compositor sending it, and every key
//! was dead on KWin, which sends evdev.) No `modifiers` event
//! is consumed, so the client tracks Shift / Ctrl / Alt
//! itself from the modifier keys' own press/release events —
//! the `enter` event's held-keys list seeds the state, so a
//! Shift held before the window gains focus is still honored.
//! The mapping itself is a fixed US layout table (base +
//! shifted), not xkbcommon: the client never parses the
//! keymap the compositor sends, and a richer layout is a later
//! piece.
//!
//! What a key produces:
//! - a printable key: its character (shifted when Shift is
//!   held); with Ctrl held, a letter produces its control code
//!   (`Ctrl-C` → `0x03`, `Ctrl-D` → `0x04`, ...)
//! - Enter → `\r`, Tab → `\t`, Backspace → `0x7F`,
//!   Escape → `0x1B`
//! - Up/Down/Right/Left → the `ESC[A` / `ESC[B` / `ESC[C` /
//!   `ESC[D` sequences
//! - PageUp / PageDown → `ESC[5~` / `ESC[6~`; with Shift held
//!   they are scrollback keys instead (see [`scroll_key`]) and
//!   never reach the pty
//! - modifier keys and unknown keys: no bytes at all

/// XKB keycodes (evdev code + 8) for the modifier keys.
pub const KEY_LEFT_CTRL: u32 = 37; // evdev 29
pub const KEY_RIGHT_CTRL: u32 = 105; // evdev 97
pub const KEY_LEFT_SHIFT: u32 = 50; // evdev 42
pub const KEY_RIGHT_SHIFT: u32 = 62; // evdev 54
pub const KEY_LEFT_ALT: u32 = 64; // evdev 56
pub const KEY_RIGHT_ALT: u32 = 108; // evdev 100

/// XKB keycodes for the keys that produce control bytes or
/// escape sequences rather than a character.
pub const KEY_ENTER: u32 = 36; // evdev 28
pub const KEY_TAB: u32 = 23; // evdev 15
pub const KEY_BACKSPACE: u32 = 22; // evdev 14
pub const KEY_ESC: u32 = 9; // evdev 1
pub const KEY_UP: u32 = 111; // evdev 103
pub const KEY_DOWN: u32 = 116; // evdev 108
pub const KEY_LEFT: u32 = 113; // evdev 105
pub const KEY_RIGHT: u32 = 114; // evdev 106
pub const KEY_SPACE: u32 = 65; // evdev 57
pub const KEY_SLASH: u32 = 61; // evdev 53
pub const KEY_PAGE_UP: u32 = 112; // evdev 104
pub const KEY_PAGE_DOWN: u32 = 117; // evdev 109

/// What a scrollback key does. Shift+PageUp scrolls the view
/// one screenful toward older output, Shift+PageDown one
/// screenful toward the live bottom. These keys never reach
/// the pty — the client intercepts them before `key_to_bytes`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollKey {
    Up,
    Down,
}

/// Classify a key press as a scrollback key, if it is one.
/// Only Shift+PageUp / Shift+PageDown count: plain PageUp /
/// PageDown go to the pty (`ESC[5~` / `ESC[6~`, so programs
/// like `less` keep working), and Ctrl or Alt held means the
/// combination is not a scroll key.
pub fn scroll_key(key: u32, mods: &Modifiers) -> Option<ScrollKey> {
    if !mods.shift || mods.ctrl || mods.alt {
        return None;
    }
    match key {
        KEY_PAGE_UP => Some(ScrollKey::Up),
        KEY_PAGE_DOWN => Some(ScrollKey::Down),
        _ => None,
    }
}

/// Modifier state, tracked from the modifier keys' own
/// press/release events (and seeded from `enter`'s held-keys
/// list). `alt` is tracked but currently unused — Alt
/// combinations produce nothing in this slice, and the state is
/// kept so a later piece can add them without re-plumbing the
/// tracking.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Modifiers {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
}

impl Modifiers {
    /// Update the state for one modifier key press/release.
    /// Returns true when the key was a modifier.
    pub fn update(&mut self, key: u32, pressed: bool) -> bool {
        match key {
            KEY_LEFT_SHIFT | KEY_RIGHT_SHIFT => self.shift = pressed,
            KEY_LEFT_CTRL | KEY_RIGHT_CTRL => self.ctrl = pressed,
            KEY_LEFT_ALT | KEY_RIGHT_ALT => self.alt = pressed,
            _ => return false,
        }
        true
    }

    /// Seed the state from the keys held down when the window
    /// gained focus (the `enter` event's keys array).
    pub fn seed(&mut self, held_keys: &[u32]) {
        self.shift = held_keys
            .iter()
            .any(|k| *k == KEY_LEFT_SHIFT || *k == KEY_RIGHT_SHIFT);
        self.ctrl = held_keys
            .iter()
            .any(|k| *k == KEY_LEFT_CTRL || *k == KEY_RIGHT_CTRL);
        self.alt = held_keys
            .iter()
            .any(|k| *k == KEY_LEFT_ALT || *k == KEY_RIGHT_ALT);
    }
}

/// The base and shifted character for a printable keycode, or
/// `None` when the key is not printable in this layout.
fn printable(key: u32) -> Option<(char, char)> {
    Some(match key {
        10 => ('1', '!'),
        11 => ('2', '@'),
        12 => ('3', '#'),
        13 => ('4', '$'),
        14 => ('5', '%'),
        15 => ('6', '^'),
        16 => ('7', '&'),
        17 => ('8', '*'),
        18 => ('9', '('),
        19 => ('0', ')'),
        20 => ('-', '_'),
        21 => ('=', '+'),
        24 => ('q', 'Q'),
        25 => ('w', 'W'),
        26 => ('e', 'E'),
        27 => ('r', 'R'),
        28 => ('t', 'T'),
        29 => ('y', 'Y'),
        30 => ('u', 'U'),
        31 => ('i', 'I'),
        32 => ('o', 'O'),
        33 => ('p', 'P'),
        34 => ('[', '{'),
        35 => (']', '}'),
        38 => ('a', 'A'),
        39 => ('s', 'S'),
        40 => ('d', 'D'),
        41 => ('f', 'F'),
        42 => ('g', 'G'),
        43 => ('h', 'H'),
        44 => ('j', 'J'),
        45 => ('k', 'K'),
        46 => ('l', 'L'),
        47 => (';', ':'),
        48 => ('\'', '"'),
        49 => ('`', '~'),
        51 => ('\\', '|'),
        52 => ('z', 'Z'),
        53 => ('x', 'X'),
        54 => ('c', 'C'),
        55 => ('v', 'V'),
        56 => ('b', 'B'),
        57 => ('n', 'N'),
        58 => ('m', 'M'),
        59 => (',', '<'),
        60 => ('.', '>'),
        61 => ('/', '?'),
        _ => return None,
    })
}

/// The bytes one key press sends to the pty, given the current
/// modifiers. `None` means the key produces nothing (a modifier
/// key itself, an unknown key, or an Alt combination).
pub fn key_to_bytes(key: u32, mods: &Modifiers) -> Option<Vec<u8>> {
    match key {
        KEY_ENTER => Some(vec![b'\r']),
        KEY_TAB => Some(vec![b'\t']),
        KEY_BACKSPACE => Some(vec![0x7F]),
        KEY_ESC => Some(vec![0x1B]),
        KEY_UP => Some(b"\x1b[A".to_vec()),
        KEY_DOWN => Some(b"\x1b[B".to_vec()),
        KEY_RIGHT => Some(b"\x1b[C".to_vec()),
        KEY_LEFT => Some(b"\x1b[D".to_vec()),
        KEY_PAGE_UP => Some(b"\x1b[5~".to_vec()),
        KEY_PAGE_DOWN => Some(b"\x1b[6~".to_vec()),
        KEY_SPACE => {
            // Ctrl-Space is NUL (0x00) on a real terminal.
            if mods.ctrl {
                Some(vec![0x00])
            } else {
                Some(vec![b' '])
            }
        }
        _ => {
            let (base, shifted) = printable(key)?;
            if mods.alt {
                // Alt combinations: nothing in this slice.
                return None;
            }
            if mods.ctrl {
                // Ctrl + letter → control code; Ctrl + anything
                // else → nothing (no control code exists for it).
                let lower = base.to_ascii_lowercase();
                if lower.is_ascii_lowercase() {
                    return Some(vec![(lower as u8) & 0x1F]);
                }
                // Ctrl-[ is ESC, Ctrl-\ is FS, Ctrl-] is GS.
                return match base {
                    '[' => Some(vec![0x1B]),
                    '\\' => Some(vec![0x1C]),
                    ']' => Some(vec![0x1D]),
                    _ => None,
                };
            }
            let c = if mods.shift { shifted } else { base };
            let mut buf = [0u8; 4];
            Some(c.encode_utf8(&mut buf).as_bytes().to_vec())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mods() -> Modifiers {
        Modifiers::default()
    }

    #[test]
    fn letters_digits_and_shift() {
        let m = mods();
        assert_eq!(key_to_bytes(38, &m), Some(b"a".to_vec())); // A
        let mut shift = mods();
        shift.shift = true;
        assert_eq!(key_to_bytes(38, &shift), Some(b"A".to_vec()));
        assert_eq!(key_to_bytes(10, &m), Some(b"1".to_vec()));
        assert_eq!(key_to_bytes(10, &shift), Some(b"!".to_vec()));
        assert_eq!(key_to_bytes(20, &shift), Some(b"_".to_vec()));
        assert_eq!(key_to_bytes(61, &m), Some(b"/".to_vec()));
        assert_eq!(key_to_bytes(61, &shift), Some(b"?".to_vec()));
        assert_eq!(key_to_bytes(65, &m), Some(b" ".to_vec()));
    }

    #[test]
    fn control_keys_and_arrows() {
        let m = mods();
        assert_eq!(key_to_bytes(KEY_ENTER, &m), Some(vec![b'\r']));
        assert_eq!(key_to_bytes(KEY_TAB, &m), Some(vec![b'\t']));
        assert_eq!(key_to_bytes(KEY_BACKSPACE, &m), Some(vec![0x7F]));
        assert_eq!(key_to_bytes(KEY_ESC, &m), Some(vec![0x1B]));
        assert_eq!(key_to_bytes(KEY_UP, &m), Some(b"\x1b[A".to_vec()));
        assert_eq!(key_to_bytes(KEY_DOWN, &m), Some(b"\x1b[B".to_vec()));
        assert_eq!(key_to_bytes(KEY_RIGHT, &m), Some(b"\x1b[C".to_vec()));
        assert_eq!(key_to_bytes(KEY_LEFT, &m), Some(b"\x1b[D".to_vec()));
        // Plain PageUp / PageDown go to the pty as the
        // application sequences (Shift+ them is scrollback —
        // see scroll_keys_need_shift — and never reaches here).
        assert_eq!(key_to_bytes(KEY_PAGE_UP, &m), Some(b"\x1b[5~".to_vec()));
        assert_eq!(key_to_bytes(KEY_PAGE_DOWN, &m), Some(b"\x1b[6~".to_vec()));
    }

    #[test]
    fn scroll_keys_need_shift() {
        let m = mods();
        let mut shift = mods();
        shift.shift = true;
        assert_eq!(scroll_key(KEY_PAGE_UP, &shift), Some(ScrollKey::Up));
        assert_eq!(scroll_key(KEY_PAGE_DOWN, &shift), Some(ScrollKey::Down));
        // No Shift: not a scroll key (it goes to the pty).
        assert_eq!(scroll_key(KEY_PAGE_UP, &m), None);
        assert_eq!(scroll_key(KEY_PAGE_DOWN, &m), None);
        // Other keys, even with Shift: not scroll keys.
        assert_eq!(scroll_key(KEY_UP, &shift), None);
        assert_eq!(scroll_key(38, &shift), None);
        // Ctrl or Alt held: not a scroll key.
        let mut ctrl_shift = shift;
        ctrl_shift.ctrl = true;
        assert_eq!(scroll_key(KEY_PAGE_UP, &ctrl_shift), None);
        let mut alt_shift = shift;
        alt_shift.alt = true;
        assert_eq!(scroll_key(KEY_PAGE_DOWN, &alt_shift), None);
    }

    #[test]
    fn ctrl_letters_produce_control_codes() {
        let mut ctrl = mods();
        ctrl.ctrl = true;
        assert_eq!(key_to_bytes(54, &ctrl), Some(vec![0x03])); // Ctrl-C
        assert_eq!(key_to_bytes(40, &ctrl), Some(vec![0x04])); // Ctrl-D
        assert_eq!(key_to_bytes(38, &ctrl), Some(vec![0x01])); // Ctrl-A
        assert_eq!(key_to_bytes(26, &ctrl), Some(vec![0x05])); // Ctrl-E
        assert_eq!(key_to_bytes(10, &ctrl), None); // Ctrl-1: nothing
        assert_eq!(key_to_bytes(34, &ctrl), Some(vec![0x1B])); // Ctrl-[
    }

    #[test]
    fn modifiers_and_unknown_keys_produce_nothing() {
        let mut m = mods();
        assert!(m.update(KEY_LEFT_SHIFT, true));
        assert!(m.shift);
        assert!(m.update(KEY_LEFT_SHIFT, false));
        assert!(!m.shift);
        assert!(!m.update(38, true)); // 'a' is not a modifier
        assert_eq!(key_to_bytes(KEY_LEFT_SHIFT, &m), None);
        assert_eq!(key_to_bytes(67, &m), None); // F1: nothing
        assert_eq!(key_to_bytes(999, &m), None);
        // Seeding from the enter keys list.
        let mut seeded = mods();
        seeded.seed(&[KEY_LEFT_CTRL, 38]);
        assert!(seeded.ctrl);
        assert!(!seeded.shift);
    }
}
