//! evdev input: reading key and pointer events off the passed
//! input fd.
//!
//! The seat hands the compositor an `/dev/input/event*` node; the
//! kernel speaks `struct input_event` on it (24 bytes on 64-bit:
//! `timeval` + `type: u16` + `code: u16` + `value: i32`). This
//! module parses those bytes directly — no libinput dependency
//! (libinput is not installed on the build host, and the parser is
//! twenty lines).
//!
//! `EV_KEY` events become [`KeyEvent`]s — except the mouse
//! buttons (`BTN_LEFT`..`BTN_TASK`, codes `0x110..=0x117`),
//! which become [`PointerEvent::Button`]s. `EV_REL` (relative
//! motion, wheel) and `EV_ABS` (absolute position) become
//! [`PointerEvent`]s. `EV_SYN` and anything else is read and
//! dropped.
//!
//! The fd is set non-blocking: the frame loop drains whatever is
//! available and moves on. A read error other than `WouldBlock`
//! means the fd died — on a session switch the seat revokes the
//! input fd (EVIOCREVOKE kills the open file description), so the
//! read fails and the compositor re-requests its inputs from the
//! seat instead of dying with it.

use std::io;
use std::os::fd::OwnedFd;

use rustix::fs::{fcntl_getfl, fcntl_setfl, OFlags};

/// One parsed evdev event (the fields the compositor cares about).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputEvent {
    /// evdev type: 1 = `EV_KEY`, 0 = `EV_SYN`, 2 = `EV_REL`, ...
    pub ty: u16,
    /// Event code (a key code for `EV_KEY`).
    pub code: u16,
    /// Event value (0 = release, 1 = press, 2 = autorepeat, for keys).
    pub value: i32,
}

/// Size of one `struct input_event` on 64-bit Linux.
pub const INPUT_EVENT_SIZE: usize = 24;

/// Parse as many whole events as the buffer holds. A trailing
/// partial event is returned as the leftover byte count so the
/// caller can keep it for the next read; the events themselves
/// are in order.
pub fn parse_events(buf: &[u8]) -> (Vec<InputEvent>, usize) {
    let mut events = Vec::new();
    let mut off = 0;
    while buf.len() - off >= INPUT_EVENT_SIZE {
        let e = &buf[off..off + INPUT_EVENT_SIZE];
        // Layout: tv_sec: i64, tv_usec: i64, type: u16, code: u16,
        // value: i32 (native endian).
        let ty = u16::from_ne_bytes([e[16], e[17]]);
        let code = u16::from_ne_bytes([e[18], e[19]]);
        let value = i32::from_ne_bytes([e[20], e[21], e[22], e[23]]);
        events.push(InputEvent { ty, code, value });
        off += INPUT_EVENT_SIZE;
    }
    (events, buf.len() - off)
}

/// evdev `EV_KEY`.
pub const EV_KEY: u16 = 1;
/// evdev `EV_REL`.
pub const EV_REL: u16 = 2;
/// evdev `EV_ABS`.
pub const EV_ABS: u16 = 3;

/// `EV_REL` code: relative X motion.
pub const REL_X: u16 = 0;
/// `EV_REL` code: relative Y motion.
pub const REL_Y: u16 = 1;
/// `EV_REL` code: horizontal wheel.
pub const REL_HWHEEL: u16 = 6;
/// `EV_REL` code: vertical wheel.
pub const REL_WHEEL: u16 = 8;

/// `EV_ABS` code: absolute X position.
pub const ABS_X: u16 = 0;
/// `EV_ABS` code: absolute Y position.
pub const ABS_Y: u16 = 1;

/// Mouse buttons are `EV_KEY` codes `0x110..=0x117`
/// (`BTN_LEFT`..`BTN_TASK`, from `linux/input-event-codes.h`).
/// They classify as pointer buttons, never keyboard keys.
pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;

/// True when an `EV_KEY` code is a pointer button rather than a
/// keyboard key.
pub fn is_pointer_button(code: u16) -> bool {
    (0x110..=0x117).contains(&code)
}

/// One pointer event, classified from an [`InputEvent`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerEvent {
    /// Relative motion: `dx` / `dy` in device units. `EV_REL`
    /// sends one axis per event, so the other component is 0.
    Relative { dx: i32, dy: i32 },
    /// Absolute position set: `ABS_X` (0) or `ABS_Y` (1) and its
    /// raw value. The value is taken as an output coordinate
    /// directly (clamped by the consumer) — there is no absinfo
    /// scaling in this slice, so a device whose axes do not
    /// already span the output would need one (a later piece).
    Absolute { axis: u16, value: i32 },
    /// Button press/release: evdev button code (`BTN_LEFT`,
    /// ...), pressed?
    Button { code: u16, pressed: bool },
    /// Wheel: `REL_WHEEL` (8, vertical) or `REL_HWHEEL` (6,
    /// horizontal), in discrete evdev steps — `REL_WHEEL` is
    /// positive when the wheel rotates up, `REL_HWHEEL`
    /// positive to the right. (The `wl_pointer` axis sign
    /// differs for vertical; the conversion lives in
    /// `pointer_axis`.)
    Axis { axis: u16, steps: i32 },
}

impl PointerEvent {
    /// Classify an [`InputEvent`]: `Some` for `EV_REL`,
    /// `EV_ABS`, and the `EV_KEY` button codes; `None` for
    /// anything else (keys, `EV_SYN`, unknown axes).
    pub fn from_event(ev: InputEvent) -> Option<Self> {
        match ev.ty {
            EV_REL => match ev.code {
                REL_X => Some(Self::Relative {
                    dx: ev.value,
                    dy: 0,
                }),
                REL_Y => Some(Self::Relative {
                    dx: 0,
                    dy: ev.value,
                }),
                REL_WHEEL | REL_HWHEEL => Some(Self::Axis {
                    axis: ev.code,
                    steps: ev.value,
                }),
                _ => None,
            },
            EV_ABS => match ev.code {
                ABS_X | ABS_Y => Some(Self::Absolute {
                    axis: ev.code,
                    value: ev.value,
                }),
                _ => None,
            },
            EV_KEY if is_pointer_button(ev.code) => match ev.value {
                0 => Some(Self::Button {
                    code: ev.code,
                    pressed: false,
                }),
                1 => Some(Self::Button {
                    code: ev.code,
                    pressed: true,
                }),
                _ => None,
            },
            _ => None,
        }
    }
}

/// A key press / release / autorepeat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyEvent {
    pub code: u16,
    pub state: KeyState,
}

/// Key state from the event value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyState {
    Released,
    Pressed,
    Repeat,
}

impl KeyEvent {
    /// Classify an [`InputEvent`]: `Some` for `EV_KEY`, `None`
    /// for anything else — including the mouse button codes,
    /// which are pointer buttons, not keys.
    pub fn from_event(ev: InputEvent) -> Option<Self> {
        if ev.ty != EV_KEY || is_pointer_button(ev.code) {
            return None;
        }
        let state = match ev.value {
            0 => KeyState::Released,
            1 => KeyState::Pressed,
            2 => KeyState::Repeat,
            _ => return None,
        };
        Some(Self {
            code: ev.code,
            state,
        })
    }

    /// A readable name for the key code (`KEY_ENTER`,
    /// `KEY_SPACE`, ...; unknown codes print as `KEY_<n>`).
    pub fn name(&self) -> String {
        key_name(self.code).to_string()
    }
}

/// The common evdev key codes, by number (from
/// `linux/input-event-codes.h`). Anything not listed here prints
/// as `KEY_<n>` — the compositor logs the code either way.
pub fn key_name(code: u16) -> String {
    let name = match code {
        1 => "KEY_ESC",
        2 => "KEY_1",
        3 => "KEY_2",
        4 => "KEY_3",
        5 => "KEY_4",
        6 => "KEY_5",
        7 => "KEY_6",
        8 => "KEY_7",
        9 => "KEY_8",
        10 => "KEY_9",
        11 => "KEY_0",
        14 => "KEY_BACKSPACE",
        15 => "KEY_TAB",
        16 => "KEY_Q",
        17 => "KEY_W",
        18 => "KEY_E",
        19 => "KEY_R",
        20 => "KEY_T",
        21 => "KEY_Y",
        22 => "KEY_U",
        23 => "KEY_I",
        24 => "KEY_O",
        25 => "KEY_P",
        28 => "KEY_ENTER",
        29 => "KEY_LEFTCTRL",
        30 => "KEY_A",
        31 => "KEY_S",
        32 => "KEY_D",
        33 => "KEY_F",
        34 => "KEY_G",
        35 => "KEY_H",
        36 => "KEY_J",
        37 => "KEY_K",
        38 => "KEY_L",
        42 => "KEY_LEFTSHIFT",
        44 => "KEY_Z",
        45 => "KEY_X",
        46 => "KEY_C",
        47 => "KEY_V",
        48 => "KEY_B",
        49 => "KEY_N",
        50 => "KEY_M",
        54 => "KEY_RIGHTSHIFT",
        56 => "KEY_LEFTALT",
        57 => "KEY_SPACE",
        59 => "KEY_F1",
        60 => "KEY_F2",
        61 => "KEY_F3",
        62 => "KEY_F4",
        63 => "KEY_F5",
        64 => "KEY_F6",
        65 => "KEY_F7",
        66 => "KEY_F8",
        67 => "KEY_F9",
        68 => "KEY_F10",
        97 => "KEY_RIGHTCTRL",
        100 => "KEY_RIGHTALT",
        103 => "KEY_UP",
        105 => "KEY_LEFT",
        106 => "KEY_RIGHT",
        108 => "KEY_DOWN",
        125 => "KEY_LEFTMETA",
        126 => "KEY_RIGHTMETA",
        _ => return format!("KEY_{code}"),
    };
    name.to_string()
}

/// What one drain of the input fd produced, split by kind:
/// keyboard keys and pointer events, in arrival order within
/// each list.
#[derive(Debug, Default)]
pub struct InputBatch {
    pub keys: Vec<KeyEvent>,
    pub pointer: Vec<PointerEvent>,
}

/// What a drain of the input fd produced.
#[derive(Debug)]
pub enum Drain {
    /// Key and pointer events read this drain (either list may
    /// be empty, but not both).
    Events(InputBatch),
    /// Nothing available right now (`WouldBlock`).
    Empty,
    /// The fd reached EOF (a regular file or pipe whose writer
    /// closed) — the compositor stops polling it.
    Eof,
    /// The fd died (revoked on a session switch, or otherwise
    /// unreadable) — the compositor re-requests its inputs.
    Revoked(String),
}

/// A non-blocking reader over one input fd.
pub struct InputReader {
    fd: OwnedFd,
    /// Bytes of a partial event held over from the last read.
    pending: Vec<u8>,
    buf: [u8; 4096],
    /// The fd hit EOF on a previous drain (a pipe whose writer
    /// closed, or a regular file fully read). The next drain
    /// reports it; keys read before the EOF are delivered first.
    eof: bool,
}

impl InputReader {
    /// Take ownership of the fd and set it non-blocking.
    pub fn new(fd: OwnedFd) -> io::Result<Self> {
        let flags = fcntl_getfl(&fd)?;
        fcntl_setfl(&fd, flags | OFlags::NONBLOCK)?;
        Ok(Self {
            fd,
            pending: Vec::new(),
            buf: [0u8; 4096],
            eof: false,
        })
    }

    /// The raw fd, for the frame loop's poller.
    pub fn fd(&self) -> &OwnedFd {
        &self.fd
    }

    /// Read whatever is available and return the key and pointer
    /// events in it. Reads until `WouldBlock`; a partial event at
    /// the end of a read is kept for the next drain. Keys and
    /// pointer events that arrived before an EOF are delivered
    /// before the EOF is reported.
    pub fn drain(&mut self) -> Drain {
        if self.eof {
            return Drain::Eof;
        }
        let mut batch = InputBatch::default();
        loop {
            match rustix::io::read(&self.fd, &mut self.buf) {
                Ok(0) => {
                    self.eof = true;
                    return if batch.keys.is_empty() && batch.pointer.is_empty() {
                        Drain::Eof
                    } else {
                        Drain::Events(batch)
                    };
                }
                Ok(n) => {
                    self.pending.extend_from_slice(&self.buf[..n]);
                    let (events, leftover) = parse_events(&self.pending);
                    self.pending.drain(..self.pending.len() - leftover);
                    for ev in events {
                        if let Some(key) = KeyEvent::from_event(ev) {
                            batch.keys.push(key);
                        }
                        if let Some(pointer) = PointerEvent::from_event(ev) {
                            batch.pointer.push(pointer);
                        }
                    }
                }
                Err(e) if e == rustix::io::Errno::AGAIN => {
                    return if batch.keys.is_empty() && batch.pointer.is_empty() {
                        Drain::Empty
                    } else {
                        Drain::Events(batch)
                    };
                }
                Err(e) => return Drain::Revoked(e.to_string()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;

    fn event_bytes(ty: u16, code: u16, value: i32) -> [u8; 24] {
        let mut b = [0u8; 24];
        b[16..18].copy_from_slice(&ty.to_ne_bytes());
        b[18..20].copy_from_slice(&code.to_ne_bytes());
        b[20..24].copy_from_slice(&value.to_ne_bytes());
        b
    }

    #[test]
    fn parse_key_events_and_ignore_syn() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&event_bytes(EV_KEY, 30, 1)); // KEY_A press
        buf.extend_from_slice(&event_bytes(0, 0, 0)); // EV_SYN
        buf.extend_from_slice(&event_bytes(EV_KEY, 30, 0)); // KEY_A release
        buf.extend_from_slice(&event_bytes(EV_REL, REL_X, 5)); // REL_X +5
        let (events, leftover) = parse_events(&buf);
        assert_eq!(leftover, 0);
        assert_eq!(events.len(), 4);
        let keys: Vec<_> = events
            .iter()
            .filter_map(|e| KeyEvent::from_event(*e))
            .collect();
        assert_eq!(
            keys,
            vec![
                KeyEvent {
                    code: 30,
                    state: KeyState::Pressed
                },
                KeyEvent {
                    code: 30,
                    state: KeyState::Released
                },
            ]
        );
        assert_eq!(keys[0].name(), "KEY_A");
        // The REL event is a pointer event, not a key.
        let pointer: Vec<_> = events
            .iter()
            .filter_map(|e| PointerEvent::from_event(*e))
            .collect();
        assert_eq!(pointer, vec![PointerEvent::Relative { dx: 5, dy: 0 }]);
    }

    #[test]
    fn parse_pointer_events() {
        // Relative motion, both axes (one event per axis).
        assert_eq!(
            PointerEvent::from_event(InputEvent {
                ty: EV_REL,
                code: REL_X,
                value: -3
            }),
            Some(PointerEvent::Relative { dx: -3, dy: 0 })
        );
        assert_eq!(
            PointerEvent::from_event(InputEvent {
                ty: EV_REL,
                code: REL_Y,
                value: 7
            }),
            Some(PointerEvent::Relative { dx: 0, dy: 7 })
        );
        // Absolute position.
        assert_eq!(
            PointerEvent::from_event(InputEvent {
                ty: EV_ABS,
                code: ABS_X,
                value: 300
            }),
            Some(PointerEvent::Absolute {
                axis: ABS_X,
                value: 300
            })
        );
        assert_eq!(
            PointerEvent::from_event(InputEvent {
                ty: EV_ABS,
                code: ABS_Y,
                value: 200
            }),
            Some(PointerEvent::Absolute {
                axis: ABS_Y,
                value: 200
            })
        );
        // Wheel (vertical and horizontal).
        assert_eq!(
            PointerEvent::from_event(InputEvent {
                ty: EV_REL,
                code: REL_WHEEL,
                value: -1
            }),
            Some(PointerEvent::Axis {
                axis: REL_WHEEL,
                steps: -1
            })
        );
        assert_eq!(
            PointerEvent::from_event(InputEvent {
                ty: EV_REL,
                code: REL_HWHEEL,
                value: 2
            }),
            Some(PointerEvent::Axis {
                axis: REL_HWHEEL,
                steps: 2
            })
        );
        // Mouse buttons are pointer events, never keys.
        assert_eq!(
            PointerEvent::from_event(InputEvent {
                ty: EV_KEY,
                code: BTN_LEFT,
                value: 1
            }),
            Some(PointerEvent::Button {
                code: BTN_LEFT,
                pressed: true
            })
        );
        assert_eq!(
            PointerEvent::from_event(InputEvent {
                ty: EV_KEY,
                code: BTN_LEFT,
                value: 0
            }),
            Some(PointerEvent::Button {
                code: BTN_LEFT,
                pressed: false
            })
        );
        assert_eq!(
            KeyEvent::from_event(InputEvent {
                ty: EV_KEY,
                code: BTN_LEFT,
                value: 1
            }),
            None
        );
        assert!(is_pointer_button(BTN_LEFT));
        assert!(is_pointer_button(0x117));
        assert!(!is_pointer_button(30));
        // Unknown axes and SYN classify as neither.
        assert_eq!(
            PointerEvent::from_event(InputEvent {
                ty: EV_REL,
                code: 2,
                value: 1
            }),
            None
        );
        assert_eq!(
            PointerEvent::from_event(InputEvent {
                ty: 0,
                code: 0,
                value: 0
            }),
            None
        );
    }

    #[test]
    fn drain_splits_keys_and_pointer() {
        let (reader, writer) = rustix::pipe::pipe().unwrap();
        let mut r = InputReader::new(reader).unwrap();
        rustix::io::write(&writer, &event_bytes(EV_KEY, 30, 1)).unwrap(); // KEY_A
        rustix::io::write(&writer, &event_bytes(EV_REL, REL_Y, -4)).unwrap();
        rustix::io::write(&writer, &event_bytes(EV_KEY, BTN_LEFT, 1)).unwrap();
        match r.drain() {
            Drain::Events(batch) => {
                assert_eq!(batch.keys.len(), 1);
                assert_eq!(batch.keys[0].code, 30);
                assert_eq!(
                    batch.pointer,
                    vec![
                        PointerEvent::Relative { dx: 0, dy: -4 },
                        PointerEvent::Button {
                            code: BTN_LEFT,
                            pressed: true
                        },
                    ]
                );
            }
            other => panic!("expected events, got {other:?}"),
        }
        drop(writer);
    }

    #[test]
    fn parse_keeps_partial_event() {
        let mut buf = event_bytes(EV_KEY, 28, 1).to_vec();
        buf.extend_from_slice(&[0u8; 10]); // half an event
        let (events, leftover) = parse_events(&buf);
        assert_eq!(events.len(), 1);
        assert_eq!(leftover, 10);
    }

    #[test]
    fn drain_reads_pipe_and_reports_eof() {
        let (reader, writer) = rustix::pipe::pipe().unwrap();
        let mut r = InputReader::new(reader).unwrap();
        // No writer data yet: the write end is still open, so the
        // drain is empty, not EOF.
        assert!(matches!(r.drain(), Drain::Empty));
        // Feed one key press through the pipe.
        rustix::io::write(&writer, &event_bytes(EV_KEY, 57, 1)).unwrap(); // KEY_SPACE
        match r.drain() {
            Drain::Events(batch) => {
                assert_eq!(batch.keys.len(), 1);
                assert_eq!(batch.keys[0].name(), "KEY_SPACE");
                assert_eq!(batch.keys[0].state, KeyState::Pressed);
                assert!(batch.pointer.is_empty());
            }
            other => panic!("expected events, got {other:?}"),
        }
        // Close the writer: the next drain hits EOF.
        drop(writer);
        assert!(matches!(r.drain(), Drain::Eof));
        // The reader's fd number is a real fd.
        assert!(r.fd().as_raw_fd() >= 0);
    }

    #[test]
    fn key_names_cover_common_codes() {
        assert_eq!(key_name(1), "KEY_ESC");
        assert_eq!(key_name(28), "KEY_ENTER");
        assert_eq!(key_name(103), "KEY_UP");
        assert_eq!(key_name(9999), "KEY_9999");
    }
}
