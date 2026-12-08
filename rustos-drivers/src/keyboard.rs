//! PS/2 keyboard driver, scancode set 1.
//! Data port 0x60, status/command port 0x64 (bit 0 = output buffer full).

use crate::ports::PortIo;

pub const PS2_DATA_PORT: u16 = 0x60;
pub const PS2_STATUS_PORT: u16 = 0x64;

const SCANCODE_SHIFT_LEFT: u8 = 0x2A;
const SCANCODE_SHIFT_RIGHT: u8 = 0x36;
const SCANCODE_SHIFT_LEFT_RELEASE: u8 = 0xAA;
const SCANCODE_SHIFT_RIGHT_RELEASE: u8 = 0xB6;
const SCANCODE_CAPS_LOCK: u8 = 0x3A;
const SCANCODE_EXTENDED: u8 = 0xE0;

/// Map a make-code to (unshifted, shifted) ASCII. `None` = not a printable key.
fn scancode_map(code: u8) -> Option<(char, char)> {
    Some(match code {
        0x02 => ('1', '!'), 0x03 => ('2', '@'), 0x04 => ('3', '#'),
        0x05 => ('4', '$'), 0x06 => ('5', '%'), 0x07 => ('6', '^'),
        0x08 => ('7', '&'), 0x09 => ('8', '*'), 0x0A => ('9', '('),
        0x0B => ('0', ')'), 0x0C => ('-', '_'), 0x0D => ('=', '+'),
        0x0E => ('\u{8}', '\u{8}'), 0x0F => ('\t', '\t'),
        0x10 => ('q', 'Q'), 0x11 => ('w', 'W'), 0x12 => ('e', 'E'),
        0x13 => ('r', 'R'), 0x14 => ('t', 'T'), 0x15 => ('y', 'Y'),
        0x16 => ('u', 'U'), 0x17 => ('i', 'I'), 0x18 => ('o', 'O'),
        0x19 => ('p', 'P'), 0x1A => ('[', '{'), 0x1B => (']', '}'),
        0x1C => ('\n', '\n'),
        0x1E => ('a', 'A'), 0x1F => ('s', 'S'), 0x20 => ('d', 'D'),
        0x21 => ('f', 'F'), 0x22 => ('g', 'G'), 0x23 => ('h', 'H'),
        0x24 => ('j', 'J'), 0x25 => ('k', 'K'), 0x26 => ('l', 'L'),
        0x27 => (';', ':'), 0x28 => ('\'', '"'), 0x29 => ('`', '~'),
        0x2B => ('\\', '|'),
        0x2C => ('z', 'Z'), 0x2D => ('x', 'X'), 0x2E => ('c', 'C'),
        0x2F => ('v', 'V'), 0x30 => ('b', 'B'), 0x31 => ('n', 'N'),
        0x32 => ('m', 'M'), 0x33 => (',', '<'), 0x34 => ('.', '>'),
        0x35 => ('/', '?'), 0x39 => (' ', ' '),
        _ => return None,
    })
}

#[derive(Clone, Debug, Default)]
pub struct Keyboard {
    pub shift: bool,
    pub caps_lock: bool,
    extended: bool,
}

impl Keyboard {
    pub fn new() -> Self { Self::default() }

    /// Feed one scancode byte. Returns the typed character, if any.
    /// Shift press/release and Caps Lock update state and return `None`;
    /// key releases (code & 0x80) return `None`; extended (0xE0) codes
    /// (arrows, etc.) are consumed and return `None`.
    pub fn handle_scancode(&mut self, code: u8) -> Option<char> {
        if code == SCANCODE_EXTENDED {
            self.extended = true;
            return None;
        }
        if self.extended {
            self.extended = false;
            return None;
        }
        if code & 0x80 != 0 {
            match code {
                SCANCODE_SHIFT_LEFT_RELEASE | SCANCODE_SHIFT_RIGHT_RELEASE => self.shift = false,
                _ => {}
            }
            return None;
        }
        match code {
            SCANCODE_SHIFT_LEFT | SCANCODE_SHIFT_RIGHT => { self.shift = true; None }
            SCANCODE_CAPS_LOCK => { self.caps_lock = !self.caps_lock; None }
            _ => {
                let (plain, shifted) = scancode_map(code)?;
                let upper = self.shift ^ self.caps_lock;
                if plain.is_ascii_alphabetic() {
                    Some(if upper { shifted } else { plain })
                } else {
                    Some(if self.shift { shifted } else { plain })
                }
            }
        }
    }
}

/// PS/2 keyboard wired to I/O ports, with its own `Keyboard` state.
pub struct Ps2Keyboard<P: PortIo> {
    io: P,
    pub keyboard: Keyboard,
}

impl<P: PortIo> Ps2Keyboard<P> {
    pub fn new(io: P) -> Self { Self { io, keyboard: Keyboard::new() } }
    pub fn into_inner(self) -> P { self.io }
    pub fn io_mut(&mut self) -> &mut P { &mut self.io }

    /// Poll once: if the status port says a byte is ready, read it and
    /// decode it. Returns the typed character, if any.
    pub fn poll(&mut self) -> Option<char> {
        if self.io.read_u8(PS2_STATUS_PORT) & 0x01 == 0 { return None; }
        let code = self.io.read_u8(PS2_DATA_PORT);
        self.keyboard.handle_scancode(code)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::MockPorts;
    #[test]
    fn letters_and_shift() {
        let mut k = Keyboard::new();
        assert_eq!(k.handle_scancode(0x1E), Some('a')); // a
        assert_eq!(k.handle_scancode(0x9E), None); // a release
        assert_eq!(k.handle_scancode(SCANCODE_SHIFT_LEFT), None);
        assert_eq!(k.handle_scancode(0x1E), Some('A'));
        assert_eq!(k.handle_scancode(0x02), Some('!')); // shift+1
        assert_eq!(k.handle_scancode(SCANCODE_SHIFT_LEFT_RELEASE), None);
        assert_eq!(k.handle_scancode(0x1E), Some('a'));
    }
    #[test]
    fn caps_lock_toggles() {
        let mut k = Keyboard::new();
        assert_eq!(k.handle_scancode(SCANCODE_CAPS_LOCK), None);
        assert_eq!(k.handle_scancode(0x1E), Some('A'));
        assert_eq!(k.handle_scancode(SCANCODE_CAPS_LOCK), None);
        assert_eq!(k.handle_scancode(0x1E), Some('a'));
        // Shift + caps = lowercase.
        k.handle_scancode(SCANCODE_CAPS_LOCK);
        k.handle_scancode(SCANCODE_SHIFT_LEFT);
        assert_eq!(k.handle_scancode(0x1E), Some('a'));
    }
    #[test]
    fn digits_punctuation_space_enter() {
        let mut k = Keyboard::new();
        assert_eq!(k.handle_scancode(0x02), Some('1'));
        assert_eq!(k.handle_scancode(0x39), Some(' '));
        assert_eq!(k.handle_scancode(0x1C), Some('\n'));
        assert_eq!(k.handle_scancode(0x27), Some(';'));
        k.handle_scancode(SCANCODE_SHIFT_LEFT);
        assert_eq!(k.handle_scancode(0x27), Some(':'));
    }
    #[test]
    fn extended_and_unknown_codes_are_ignored() {
        let mut k = Keyboard::new();
        assert_eq!(k.handle_scancode(0xE0), None);
        assert_eq!(k.handle_scancode(0x48), None); // up arrow, extended
        assert_eq!(k.handle_scancode(0xFF), None);
        assert_eq!(k.handle_scancode(0x1E), Some('a')); // state recovered
    }
    #[test]
    fn ps2_poll_reads_ports() {
        let mut kb = Ps2Keyboard::new(MockPorts::new());
        assert_eq!(kb.poll(), None); // status bit clear
        kb.io_mut().set(PS2_STATUS_PORT, 0x01);
        kb.io_mut().set(PS2_DATA_PORT, 0x1E);
        assert_eq!(kb.poll(), Some('a'));
    }
}
