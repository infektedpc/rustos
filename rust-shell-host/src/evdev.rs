//! evdev -> seat-event translation: the host's real input path.
//!
//! The seat daemon hands the host the GPU fd plus input fds
//! (`SeatAccess(gpu)`, `SeatAccess(input0)`, `SeatAccess(input1)`
//! in manifest order). Which node is keyboard vs mouse depends
//! on enumeration order, so every input fd runs through the
//! same translator: it classifies by event type, not by device.
//!
//! Translation contract (what the tok-ui shell components
//! actually consume, verified in shell/terminal.js +
//! launcher.js):
//! - printable keys (US layout, shift tracked) -> `type` events
//!   (ui.onInput text);
//! - Enter/Backspace/Tab/Escape/arrows/Home/End/Delete/
//!   PageUp/PageDown -> `key` events with those exact names
//!   (ui.onKey; terminal maps them to PTY bytes itself);
//! - Ctrl+letter -> `key` "ctrl+<letter>" (terminal KEY_BYTES);
//! - relative motion accumulates into a clamped pointer
//!   position; absolute axes scale from the device range
//!   (virtio-tablet reports 0..=32767; EVIOCGABS is queried at
//!   open, 32767 is the fallback);
//! - BTN_LEFT press/release -> pointer down/up at the current
//!   position. Other buttons are ignored (the shell has no
//!   right-click surface yet) — never silently turned into
//!   left clicks.
//!
//! Key autorepeat (value 2) repeats type/key events, like a
//! real keyboard. Modifier-only presses produce nothing.

use crate::protocol::SeatEvent;

pub const EV_SYN: u16 = 0;
pub const EV_KEY: u16 = 1;
pub const EV_REL: u16 = 2;
pub const EV_ABS: u16 = 3;
pub const REL_X: u16 = 0;
pub const REL_Y: u16 = 1;
pub const ABS_X: u16 = 0;
pub const ABS_Y: u16 = 1;
pub const BTN_LEFT: u16 = 0x110;

/// One decoded evdev record (`struct input_event` without the
/// timestamp: type, code, value).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EvdevEvent {
    pub ty: u16,
    pub code: u16,
    pub value: i32,
}

/// Decode one `struct input_event` from raw bytes. The kernel
/// struct is `timeval` (2 x i64 on 64-bit) + u16 + u16 + i32 =
/// 24 bytes on both x86_64 and riscv64. Returns None on a short
/// buffer (caller keeps the partial tail).
pub fn decode_event(bytes: &[u8]) -> Option<EvdevEvent> {
    if bytes.len() < 24 {
        return None;
    }
    let ty = u16::from_ne_bytes([bytes[16], bytes[17]]);
    let code = u16::from_ne_bytes([bytes[18], bytes[19]]);
    let value = i32::from_ne_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    Some(EvdevEvent { ty, code, value })
}

pub const EVENT_BYTES: usize = 24;

/// Stateful translator: modifiers + pointer position. One per
/// host (shared across input fds — shift state must survive
/// whichever node the keyboard landed on; in practice only one
/// node sends keys).
pub struct EvdevTranslator {
    width: i32,
    height: i32,
    x: i32,
    y: i32,
    shift: bool,
    ctrl: bool,
    abs_max_x: i32,
    abs_max_y: i32,
}

impl EvdevTranslator {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width: width as i32,
            height: height as i32,
            x: width as i32 / 2,
            y: height as i32 / 2,
            shift: false,
            ctrl: false,
            abs_max_x: 32767,
            abs_max_y: 32767,
        }
    }

    pub fn set_abs_max(&mut self, max_x: i32, max_y: i32) {
        if max_x > 0 {
            self.abs_max_x = max_x;
        }
        if max_y > 0 {
            self.abs_max_y = max_y;
        }
    }

    pub fn pointer(&self) -> (i32, i32) {
        (self.x, self.y)
    }

    fn clamp(&mut self) {
        self.x = self.x.clamp(0, (self.width - 1).max(0));
        self.y = self.y.clamp(0, (self.height - 1).max(0));
    }

    /// Translate one evdev record into zero or more seat events.
    pub fn translate(&mut self, ev: EvdevEvent) -> Vec<SeatEvent> {
        match ev.ty {
            EV_REL => match ev.code {
                REL_X => {
                    self.x += ev.value;
                    self.clamp();
                    vec![self.pointer_event("move")]
                }
                REL_Y => {
                    self.y += ev.value;
                    self.clamp();
                    vec![self.pointer_event("move")]
                }
                _ => Vec::new(),
            },
            EV_ABS => match ev.code {
                ABS_X => {
                    self.x = scale_abs(ev.value, self.abs_max_x, self.width);
                    vec![self.pointer_event("move")]
                }
                ABS_Y => {
                    self.y = scale_abs(ev.value, self.abs_max_y, self.height);
                    vec![self.pointer_event("move")]
                }
                _ => Vec::new(),
            },
            EV_KEY => self.translate_key(ev.code, ev.value),
            _ => Vec::new(),
        }
    }

    fn pointer_event(&self, kind: &str) -> SeatEvent {
        SeatEvent::Pointer {
            kind: kind.to_string(),
            x: self.x,
            y: self.y,
        }
    }

    fn translate_key(&mut self, code: u16, value: i32) -> Vec<SeatEvent> {
        // Pointer buttons first: they are EV_KEY codes too.
        if (0x110..=0x117).contains(&code) {
            if code == BTN_LEFT {
                return match value {
                    1 => vec![self.pointer_event("down")],
                    0 => vec![self.pointer_event("up")],
                    _ => Vec::new(),
                };
            }
            return Vec::new();
        }
        match code {
            42 | 54 => {
                // KEY_LEFTSHIFT / KEY_RIGHTSHIFT
                self.shift = value != 0;
                return Vec::new();
            }
            29 | 97 => {
                // KEY_LEFTCTRL / KEY_RIGHTCTRL
                self.ctrl = value != 0;
                return Vec::new();
            }
            56 | 100 | 125 | 126 => return Vec::new(), // alt/meta: no shell surface yet
            _ => {}
        }
        if value == 0 {
            return Vec::new(); // releases produce nothing; press+repeat act
        }
        if let Some(name) = named_key(code) {
            return vec![SeatEvent::Key {
                component: None,
                key: name.to_string(),
            }];
        }
        if self.ctrl {
            if let Some(letter) = letter_key(code) {
                return vec![SeatEvent::Key {
                    component: None,
                    key: format!("ctrl+{letter}"),
                }];
            }
            return Vec::new();
        }
        match printable_key(code, self.shift) {
            Some(ch) => vec![SeatEvent::Type {
                component: None,
                text: ch.to_string(),
            }],
            None => Vec::new(),
        }
    }
}

fn scale_abs(value: i32, max: i32, extent: i32) -> i32 {
    if max <= 0 || extent <= 1 {
        return 0;
    }
    ((value.clamp(0, max) as i64 * (extent as i64 - 1)) / max as i64) as i32
}

/// Named keys the shell components handle (terminal KEY_BYTES +
/// launcher onKey). Names are the components' contract.
fn named_key(code: u16) -> Option<&'static str> {
    Some(match code {
        1 => "Escape",
        14 => "Backspace",
        15 => "Tab",
        28 => "Enter",
        102 => "Home",
        103 => "ArrowUp",
        104 => "PageUp",
        105 => "ArrowLeft",
        106 => "ArrowRight",
        107 => "End",
        108 => "ArrowDown",
        109 => "PageDown",
        111 => "Delete",
        _ => return None,
    })
}

fn letter_key(code: u16) -> Option<char> {
    Some(match code {
        16 => 'q',
        17 => 'w',
        18 => 'e',
        19 => 'r',
        20 => 't',
        21 => 'y',
        22 => 'u',
        23 => 'i',
        24 => 'o',
        25 => 'p',
        30 => 'a',
        31 => 's',
        32 => 'd',
        33 => 'f',
        34 => 'g',
        35 => 'h',
        36 => 'j',
        37 => 'k',
        38 => 'l',
        44 => 'z',
        45 => 'x',
        46 => 'c',
        47 => 'v',
        48 => 'b',
        49 => 'n',
        50 => 'm',
        _ => return None,
    })
}

/// US-layout printable character for a key code.
fn printable_key(code: u16, shift: bool) -> Option<char> {
    if let Some(letter) = letter_key(code) {
        return Some(if shift {
            letter.to_ascii_uppercase()
        } else {
            letter
        });
    }
    let (plain, shifted) = match code {
        2 => ('1', '!'),
        3 => ('2', '@'),
        4 => ('3', '#'),
        5 => ('4', '$'),
        6 => ('5', '%'),
        7 => ('6', '^'),
        8 => ('7', '&'),
        9 => ('8', '*'),
        10 => ('9', '('),
        11 => ('0', ')'),
        12 => ('-', '_'),
        13 => ('=', '+'),
        26 => ('[', '{'),
        27 => (']', '}'),
        39 => (';', ':'),
        40 => ('\'', '"'),
        41 => ('`', '~'),
        43 => ('\\', '|'),
        51 => (',', '<'),
        52 => ('.', '>'),
        53 => ('/', '?'),
        57 => (' ', ' '),
        _ => return None,
    };
    Some(if shift { shifted } else { plain })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: u16, value: i32) -> EvdevEvent {
        EvdevEvent {
            ty: EV_KEY,
            code,
            value,
        }
    }

    #[test]
    fn decode_input_event_layout() {
        let mut bytes = [0u8; 24];
        bytes[16..18].copy_from_slice(&EV_KEY.to_ne_bytes());
        bytes[18..20].copy_from_slice(&28u16.to_ne_bytes());
        bytes[20..24].copy_from_slice(&1i32.to_ne_bytes());
        assert_eq!(
            decode_event(&bytes),
            Some(EvdevEvent {
                ty: EV_KEY,
                code: 28,
                value: 1
            })
        );
        assert_eq!(decode_event(&bytes[..20]), None);
    }

    #[test]
    fn typing_shift_ctrl_and_named_keys() {
        let mut tr = EvdevTranslator::new(640, 480);
        // e c h o space h i Enter  ==  "echo hi" + Enter
        let mut texts = String::new();
        for code in [18u16, 46, 35, 24, 57, 35, 23] {
            for ev in tr.translate(key(code, 1)) {
                if let SeatEvent::Type { text, .. } = ev {
                    texts.push_str(&text);
                }
            }
            assert!(tr.translate(key(code, 0)).is_empty());
        }
        assert_eq!(texts, "echo hi");
        assert_eq!(
            tr.translate(key(28, 1)),
            vec![SeatEvent::Key {
                component: None,
                key: "Enter".into()
            }]
        );
        // Shift+H, then ctrl+c.
        tr.translate(key(42, 1));
        assert_eq!(
            tr.translate(key(35, 1)),
            vec![SeatEvent::Type {
                component: None,
                text: "H".into()
            }]
        );
        tr.translate(key(42, 0));
        tr.translate(key(29, 1));
        assert_eq!(
            tr.translate(key(46, 1)),
            vec![SeatEvent::Key {
                component: None,
                key: "ctrl+c".into()
            }]
        );
        tr.translate(key(29, 0));
        // Arrows + backspace named; autorepeat acts.
        assert_eq!(
            tr.translate(key(103, 2)),
            vec![SeatEvent::Key {
                component: None,
                key: "ArrowUp".into()
            }]
        );
        assert_eq!(
            tr.translate(key(14, 1)),
            vec![SeatEvent::Key {
                component: None,
                key: "Backspace".into()
            }]
        );
    }

    #[test]
    fn pointer_rel_abs_and_buttons() {
        let mut tr = EvdevTranslator::new(640, 480);
        assert_eq!(tr.pointer(), (320, 240));
        tr.translate(EvdevEvent {
            ty: EV_REL,
            code: REL_X,
            value: 10,
        });
        tr.translate(EvdevEvent {
            ty: EV_REL,
            code: REL_Y,
            value: -5,
        });
        assert_eq!(tr.pointer(), (330, 235));
        // Clamped at edges.
        tr.translate(EvdevEvent {
            ty: EV_REL,
            code: REL_X,
            value: 100000,
        });
        assert_eq!(tr.pointer().0, 639);
        // Absolute: full-scale maps to last pixel.
        tr.translate(EvdevEvent {
            ty: EV_ABS,
            code: ABS_X,
            value: 32767,
        });
        tr.translate(EvdevEvent {
            ty: EV_ABS,
            code: ABS_Y,
            value: 0,
        });
        assert_eq!(tr.pointer(), (639, 0));
        // Left button down/up at position; right button ignored.
        assert_eq!(
            tr.translate(key(BTN_LEFT, 1)),
            vec![SeatEvent::Pointer {
                kind: "down".into(),
                x: 639,
                y: 0
            }]
        );
        assert!(tr.translate(key(0x111, 1)).is_empty());
        assert_eq!(
            tr.translate(key(BTN_LEFT, 0)),
            vec![SeatEvent::Pointer {
                kind: "up".into(),
                x: 639,
                y: 0
            }]
        );
    }
}
