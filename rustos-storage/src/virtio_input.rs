//! The virtio-input driver (Desktop Phase 1): one virtio input
//! device over the mmio transport — a keyboard, mouse, or tablet
//! as an evdev event stream.
//!
//! The device is QEMU's `virtio-keyboard-device`,
//! `virtio-mouse-device`, or `virtio-tablet-device` on the `virt`
//! machine, found by probing the DTB's virtio-mmio slots for
//! device ID 18 (the kernel does the scan — this driver only
//! knows the slot base it is handed). One slot is one device:
//! a keyboard and a mouse are two slots, two devices. The device
//! ID is the same for all three, so the driver tells them apart
//! by the event bitmaps the device reports, not by the ID (see
//! [`classify_input`]).
//!
//! The protocol is the virtio 1.x input device (spec §5.8), and
//! every wire fact below is checked against the Linux header
//! `include/uapi/linux/virtio_input.h` and QEMU's
//! `hw/input/virtio-input.c` (both fetched 2026-12-01), not
//! guessed:
//!
//! * Device ID 18; two virtqueues — queue 0 is the eventq
//!   (device → driver), queue 1 is the statusq (driver → device).
//! * Feature bits: **none** — the spec's feature-bits section
//!   says "None", so the driver negotiates `VERSION_1` only.
//!   QEMU's `virtio_input_get_features` returns the offered bits
//!   unchanged, which for this device is just `VERSION_1`.
//! * One event is `struct virtio_input_event` — **8 bytes**:
//!   `type` le16, `code` le16, `value` le32 — the evdev
//!   type/code/value triple in little-endian order. [`VirtioInputEvent`]
//!   is that struct, with `ev_type` for `type` (`type` is a Rust
//!   keyword).
//! * Config space is `struct virtio_input_config` — 136 bytes:
//!   `select` u8, `subsel` u8, `size` u8, `reserved[5]`, then a
//!   128-byte union (`string` / `bitmap` / `abs` / `ids`). To
//!   query, the driver writes `select` and `subsel`, then checks
//!   `size` — zero means the select/subsel pair is unsupported
//!   — then reads that many bytes from offset 8. The driver MUST
//!   NOT write config fields other than `select`/`subsel`, so
//!   the select write is a read-modify-write of the dword at
//!   config + 0, changing only its low two bytes.
//! * Device initialization (spec §5.8.5) is: query the device
//!   for its supported event types/codes, then populate the
//!   eventq with receive buffers. The driver SHOULD keep the
//!   eventq populated; the buffers MUST be device-writable and
//!   at least 8 bytes.
//!
//! QEMU behaviour the driver leans on (from
//! `hw/input/virtio-input.c`):
//!
//! * Both queues are created with size 64
//!   (`virtio_add_queue(vdev, 64, ...)`), so the driver asks for
//!   64 event buffers and 8 status buffers and errors out if the
//!   device offers less.
//! * The device only sends events once `DRIVER_OK` is set
//!   (`vinput->active`), and it batches events until it sees an
//!   `EV_SYN`/`SYN_REPORT`, then pops one eventq buffer per
//!   event and writes exactly 8 bytes into each. If the eventq
//!   runs short mid-batch, the whole batch is dropped — so the
//!   driver posts all 64 buffers at bring-up and reposts each
//!   one the moment it is drained.
//! * The device never needs a kick for the eventq: it pops
//!   buffers when host input arrives (`handle_evt` is a no-op),
//!   so the driver does not notify queue 0. The statusq IS
//!   kicked: the driver notifies queue 1 after publishing a
//!   status event, and QEMU's `handle_sts` pops it, reads the
//!   8-byte event, and completes it at once.
//! * `get_config` fills the whole config image for the
//!   currently selected select/subsel pair, and `set_config`
//!   records select/subsel from a config write — so the query
//!   is one dword write (select/subsel) followed by dword reads
//!   (size, then the payload).
//!
//! The IRQ: the device has no register that reports its IRQ
//! number. On the `virt` machine the IRQ is a platform property
//! — slot `i` (base `0x10001000 + i * 0x1000`) is IRQ `1 + i`,
//! from the DTB scan (see `virtio_mmio.rs`' docs). The kernel
//! wires the PLIC from the DTB and calls [`VirtioInputDevice::drain_events`]
//! from the trap handler; the driver only exposes the
//! interrupt-status read and acknowledge ([`VirtioInputDevice::interrupt_status`],
//! [`VirtioInputDevice::ack_interrupt`]) for that handler.
//!
//! The hot path allocates nothing: [`VirtioInputDevice::drain_events`]
//! decodes completed events into a caller-provided slice, and
//! [`VirtioInputDevice::poll_event`] returns one event at a time.
//! The only allocation is the queue memory, leaked once at
//! bring-up like the net driver's.

use alloc::boxed::Box;
use core::ptr::addr_of;

use crate::ahci::Mmio;
use crate::virtio_blk::{UsedElem, VirtqDesc};
use crate::virtio_mmio::{
    legacy_used_offset, negotiate, status as dev_status, TransportVersion, VirtioError,
    VirtioMmio, FEAT_VERSION_1, VIRTIO_DEV_INPUT,
};

/// Descriptor flags (spec §2.6.5): NEXT chains to `next`, WRITE
/// means the device writes the buffer. (Same values as the blk,
/// gpu, and net drivers — the wire format is one spec.)
pub const DESC_F_NEXT: u16 = 1;
pub const DESC_F_WRITE: u16 = 2;

/// Eventq entries: 64, QEMU's queue size for this device. The
/// driver posts all 64 at bring-up and reposts on drain, so a
/// batch is never dropped for lack of buffers.
pub const EVENT_QUEUE_SIZE: u16 = 64;
/// Statusq entries: 8. The statusq is single-flight (one
/// descriptor reused per send), so 8 is generous.
pub const STATUS_QUEUE_SIZE: u16 = 8;
/// One event on the wire, in bytes:
/// `sizeof(struct virtio_input_event)`.
pub const EVENT_LEN: usize = 8;
/// Largest config payload the driver reads: the 128-byte
/// `string`/`bitmap` union of `struct virtio_input_config`.
pub const CONFIG_PAYLOAD_LEN: usize = 128;
/// Poll bound for one statusq completion: a device that has not
/// completed in this many used-index reads is declared dead.
/// (The status handler completes a status event in the same
/// notify call on QEMU, so this is a dead-device tripwire, not
/// a tuned wait.)
pub const POLL_ITERS: u32 = 10_000_000;
/// Drain bound: at most this many events per
/// [`VirtioInputDevice::drain_events`] call, so a trap handler
/// that drains a chatty device cannot spin forever. The caller
/// passes a slice at least this long to drain a full ring; any
/// remainder stays queued for the next call.
pub const MAX_DRAIN: usize = 64;

/// Config-space `select` values (Linux `virtio_input.h`:
/// `enum virtio_input_config_select`).
pub mod cfg {
    /// No selection.
    pub const UNSET: u8 = 0x00;
    /// Device name, in `u.string` (`subsel` is zero).
    pub const ID_NAME: u8 = 0x01;
    /// Serial number, in `u.string` (`subsel` is zero).
    pub const ID_SERIAL: u8 = 0x02;
    /// Bus/vendor/product/version, in `u.ids` (`subsel` is zero).
    pub const ID_DEVIDS: u8 = 0x03;
    /// Input properties, in `u.bitmap` (`subsel` is zero).
    pub const PROP_BITS: u8 = 0x10;
    /// Supported event codes, in `u.bitmap` (`subsel` is the
    /// event type, an [`ev`](crate::virtio_input::ev) constant).
    pub const EV_BITS: u8 = 0x11;
    /// Absolute-axis info, in `u.abs` (`subsel` is the axis, an
    /// [`abs`](crate::virtio_input::abs) constant).
    pub const ABS_INFO: u8 = 0x12;
}

/// Config-space field offsets inside `struct
/// virtio_input_config` (select 0, subsel 1, size 2, payload 8).
pub mod cfg_off {
    pub const SELECT: u32 = 0;
    pub const SIZE: u32 = 2;
    pub const DATA: u32 = 8;
}

/// evdev event types (Linux `input-event-codes.h`: `EV_*`).
pub mod ev {
    /// Synchronization (a report boundary).
    pub const SYN: u16 = 0x00;
    /// Key or button press/release.
    pub const KEY: u16 = 0x01;
    /// Relative axis motion.
    pub const REL: u16 = 0x02;
    /// Absolute axis position.
    pub const ABS: u16 = 0x03;
    /// Miscellaneous.
    pub const MSC: u16 = 0x04;
    /// Switch (e.g. lid, tablet mode).
    pub const SW: u16 = 0x05;
    /// LED state.
    pub const LED: u16 = 0x11;
    /// Sound (beep).
    pub const SND: u16 = 0x12;
    /// Key autorepeat parameters.
    pub const REP: u16 = 0x14;
    /// Force feedback.
    pub const FF: u16 = 0x15;
    /// Power button.
    pub const PWR: u16 = 0x16;
    /// Force-feedback status.
    pub const FF_STATUS: u16 = 0x17;
}

/// `EV_SYN` codes.
pub mod syn {
    /// One report (a batch of events) is complete.
    pub const REPORT: u16 = 0;
    /// Configuration change.
    pub const CONFIG: u16 = 1;
    /// Multitouch report.
    pub const MT_REPORT: u16 = 2;
    /// Events were dropped (the consumer resynchronizes).
    pub const DROPPED: u16 = 3;
}

/// `EV_REL` codes.
pub mod rel {
    pub const X: u16 = 0x00;
    pub const Y: u16 = 0x01;
    pub const Z: u16 = 0x02;
    pub const RX: u16 = 0x03;
    pub const RY: u16 = 0x04;
    pub const RZ: u16 = 0x05;
    pub const HWHEEL: u16 = 0x06;
    pub const DIAL: u16 = 0x07;
    pub const WHEEL: u16 = 0x08;
    pub const MISC: u16 = 0x09;
    pub const WHEEL_HI_RES: u16 = 0x0b;
    pub const HWHEEL_HI_RES: u16 = 0x0c;
}

/// `EV_ABS` codes.
pub mod abs {
    pub const X: u16 = 0x00;
    pub const Y: u16 = 0x01;
    pub const Z: u16 = 0x02;
    pub const RX: u16 = 0x03;
    pub const RY: u16 = 0x04;
    pub const RZ: u16 = 0x05;
    pub const THROTTLE: u16 = 0x06;
    pub const RUDDER: u16 = 0x07;
    pub const WHEEL: u16 = 0x08;
    pub const GAS: u16 = 0x09;
    pub const BRAKE: u16 = 0x0a;
    pub const HAT0X: u16 = 0x10;
    pub const HAT0Y: u16 = 0x11;
    pub const PRESSURE: u16 = 0x18;
    pub const DISTANCE: u16 = 0x19;
    pub const TILT_X: u16 = 0x1a;
    pub const TILT_Y: u16 = 0x1b;
    pub const TOOL_WIDTH: u16 = 0x1c;
    pub const VOLUME: u16 = 0x20;
}

/// `EV_KEY` codes for ordinary keys (Linux `input-event-codes.h`:
/// `KEY_*`). Buttons live at `0x100` and up — see [`btn`].
pub mod key {
    /// Reserved (not a real key).
    pub const RESERVED: u16 = 0;
    pub const ESC: u16 = 1;
    pub const N1: u16 = 2;
    pub const N2: u16 = 3;
    pub const N3: u16 = 4;
    pub const N4: u16 = 5;
    pub const N5: u16 = 6;
    pub const N6: u16 = 7;
    pub const N7: u16 = 8;
    pub const N8: u16 = 9;
    pub const N9: u16 = 10;
    pub const N0: u16 = 11;
    pub const MINUS: u16 = 12;
    pub const EQUAL: u16 = 13;
    pub const BACKSPACE: u16 = 14;
    pub const TAB: u16 = 15;
    pub const Q: u16 = 16;
    pub const W: u16 = 17;
    pub const E: u16 = 18;
    pub const R: u16 = 19;
    pub const T: u16 = 20;
    pub const Y: u16 = 21;
    pub const U: u16 = 22;
    pub const I: u16 = 23;
    pub const O: u16 = 24;
    pub const P: u16 = 25;
    pub const LEFTBRACE: u16 = 26;
    pub const RIGHTBRACE: u16 = 27;
    pub const ENTER: u16 = 28;
    pub const LEFTCTRL: u16 = 29;
    pub const A: u16 = 30;
    pub const S: u16 = 31;
    pub const D: u16 = 32;
    pub const F: u16 = 33;
    pub const G: u16 = 34;
    pub const H: u16 = 35;
    pub const J: u16 = 36;
    pub const K: u16 = 37;
    pub const L: u16 = 38;
    pub const SEMICOLON: u16 = 39;
    pub const APOSTROPHE: u16 = 40;
    pub const GRAVE: u16 = 41;
    pub const LEFTSHIFT: u16 = 42;
    pub const BACKSLASH: u16 = 43;
    pub const Z: u16 = 44;
    pub const X: u16 = 45;
    pub const C: u16 = 46;
    pub const V: u16 = 47;
    pub const B: u16 = 48;
    pub const N: u16 = 49;
    pub const M: u16 = 50;
    pub const COMMA: u16 = 51;
    pub const DOT: u16 = 52;
    pub const SLASH: u16 = 53;
    pub const RIGHTSHIFT: u16 = 54;
    pub const KPASTERISK: u16 = 55;
    pub const LEFTALT: u16 = 56;
    pub const SPACE: u16 = 57;
    pub const CAPSLOCK: u16 = 58;
    pub const F1: u16 = 59;
    pub const F2: u16 = 60;
    pub const F3: u16 = 61;
    pub const F4: u16 = 62;
    pub const F5: u16 = 63;
    pub const F6: u16 = 64;
    pub const F7: u16 = 65;
    pub const F8: u16 = 66;
    pub const F9: u16 = 67;
    pub const F10: u16 = 68;
    pub const NUMLOCK: u16 = 69;
    pub const SCROLLLOCK: u16 = 70;
    pub const KP7: u16 = 71;
    pub const KP8: u16 = 72;
    pub const KP9: u16 = 73;
    pub const KPMINUS: u16 = 74;
    pub const KP4: u16 = 75;
    pub const KP5: u16 = 76;
    pub const KP6: u16 = 77;
    pub const KPPLUS: u16 = 78;
    pub const KP1: u16 = 79;
    pub const KP2: u16 = 80;
    pub const KP3: u16 = 81;
    pub const KP0: u16 = 82;
    pub const KPDOT: u16 = 83;
    pub const F11: u16 = 87;
    pub const F12: u16 = 88;
    pub const KPENTER: u16 = 96;
    pub const RIGHTCTRL: u16 = 97;
    pub const KPSLASH: u16 = 98;
    pub const SYSRQ: u16 = 99;
    pub const RIGHTALT: u16 = 100;
    pub const HOME: u16 = 102;
    pub const UP: u16 = 103;
    pub const PAGEUP: u16 = 104;
    pub const LEFT: u16 = 105;
    pub const RIGHT: u16 = 106;
    pub const END: u16 = 107;
    pub const DOWN: u16 = 108;
    pub const PAGEDOWN: u16 = 109;
    pub const INSERT: u16 = 110;
    pub const DELETE: u16 = 111;
    pub const LEFTMETA: u16 = 125;
    pub const RIGHTMETA: u16 = 126;
    pub const MENU: u16 = 139;
    pub const F13: u16 = 183;
    pub const F14: u16 = 184;
    pub const F15: u16 = 185;
    pub const F16: u16 = 186;
    pub const F17: u16 = 187;
    pub const F18: u16 = 188;
    pub const F19: u16 = 189;
    pub const F20: u16 = 190;
    pub const F21: u16 = 191;
    pub const F22: u16 = 192;
    pub const F23: u16 = 193;
    pub const F24: u16 = 194;
}

/// `EV_KEY` codes for buttons (`BTN_*`, `0x100` and up). The
/// `BTN_MISC` boundary is what separates keys from buttons for
/// classification: a plain key is below it, a button at or
/// above it.
pub mod btn {
    /// First button code; keys are below this.
    pub const MISC: u16 = 0x100;
    /// First mouse button code.
    pub const MOUSE: u16 = 0x110;
    pub const LEFT: u16 = 0x110;
    pub const RIGHT: u16 = 0x111;
    pub const MIDDLE: u16 = 0x112;
    pub const SIDE: u16 = 0x113;
    pub const EXTRA: u16 = 0x114;
    pub const FORWARD: u16 = 0x115;
    pub const BACK: u16 = 0x116;
    pub const TASK: u16 = 0x117;
    pub const TOUCH: u16 = 0x14a;
}

/// `EV_LED` codes.
pub mod led {
    pub const NUML: u16 = 0;
    pub const CAPSL: u16 = 1;
    pub const SCROLLL: u16 = 2;
    pub const COMPOSE: u16 = 3;
    pub const KANA: u16 = 4;
    pub const SLEEP: u16 = 5;
    pub const SUSPEND: u16 = 6;
    pub const MUTE: u16 = 7;
    pub const MISC: u16 = 8;
    pub const MAIL: u16 = 9;
    pub const CHARGING: u16 = 10;
}

/// One input event: `struct virtio_input_event` (Linux
/// `virtio_input.h`) — `type` le16, `code` le16, `value` le32,
/// 8 bytes, no padding. The field is named `ev_type` because
/// `type` is a Rust keyword; on the wire it is `type`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(C)]
pub struct VirtioInputEvent {
    pub ev_type: u16,
    pub code: u16,
    pub value: i32,
}

impl VirtioInputEvent {
    /// Build an event from its evdev triple.
    pub const fn new(ev_type: u16, code: u16, value: i32) -> Self {
        Self { ev_type, code, value }
    }

    /// Decode the 8 wire bytes (little-endian) into an event.
    pub fn from_bytes(bytes: &[u8; EVENT_LEN]) -> Self {
        Self {
            ev_type: u16::from_le_bytes([bytes[0], bytes[1]]),
            code: u16::from_le_bytes([bytes[2], bytes[3]]),
            value: i32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
        }
    }

    /// Encode an event into its 8 wire bytes (little-endian).
    pub fn to_bytes(self) -> [u8; EVENT_LEN] {
        let mut out = [0u8; EVENT_LEN];
        out[0..2].copy_from_slice(&self.ev_type.to_le_bytes());
        out[2..4].copy_from_slice(&self.code.to_le_bytes());
        out[4..8].copy_from_slice(&self.value.to_le_bytes());
        out
    }

    /// True for an `EV_SYN` / `SYN_REPORT` — the end of one
    /// report (batch) of events.
    pub fn is_syn_report(&self) -> bool {
        self.ev_type == ev::SYN && self.code == syn::REPORT
    }
}

/// What kind of device a virtio-input slot turned out to be,
/// from its event bitmaps (see [`classify_input`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputKind {
    /// Reports `EV_KEY` codes below `BTN_MISC` and no pointer
    /// axes — a keyboard.
    Keyboard,
    /// Reports relative (`EV_REL`) or absolute (`EV_ABS`) axes
    /// — a mouse or a tablet (both are pointers here; the
    /// kernel tells them apart with [`VirtioInputDevice::has_abs`]).
    Mouse,
    /// Neither keys nor pointer axes (a bare switch, an LED-only
    /// device, or a device that reported no bitmaps at all).
    Unknown,
}

/// Absolute-axis range and calibration: `struct
/// virtio_input_absinfo` (Linux `virtio_input.h`) — `min`,
/// `max`, `fuzz`, `flat`, `res`, all le32 on the wire. The
/// kernel needs `min`/`max` to map a tablet's absolute
/// coordinates onto screen pixels.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AbsInfo {
    pub min: i32,
    pub max: i32,
    pub fuzz: i32,
    pub flat: i32,
    pub res: i32,
}

/// Classify a device from the three event bitmaps it reported
/// (each a little-endian bit array: bit `n` set means event
/// code `n` is supported for that type).
///
/// * A pointer first: relative axes (`REL_X`/`REL_Y`) or
///   absolute axes (`ABS_X`/`ABS_Y`) make it a [`InputKind::Mouse`]
///   — a tablet with buttons is a pointer with buttons, and a
///   mouse with keys is still a mouse.
/// * Otherwise a keyboard: any `EV_KEY` code below `BTN_MISC`
///   (`0x100`) — a real key, not a button — makes it a
///   [`InputKind::Keyboard`].
/// * Otherwise [`InputKind::Unknown`]: a device with only
///   buttons, only switches, or no bitmaps at all.
///
/// Code 0 (`KEY_RESERVED`) is not a key and does not count.
pub fn classify_input(key_bits: &[u8], rel_bits: &[u8], abs_bits: &[u8]) -> InputKind {
    let bit = |bits: &[u8], code: u16| -> bool {
        let i = (code / 8) as usize;
        i < bits.len() && bits[i] & (1u8 << (code % 8)) != 0
    };
    if bit(rel_bits, rel::X)
        || bit(rel_bits, rel::Y)
        || bit(abs_bits, abs::X)
        || bit(abs_bits, abs::Y)
    {
        return InputKind::Mouse;
    }
    for code in 1..btn::MISC {
        if bit(key_bits, code) {
            return InputKind::Keyboard;
        }
    }
    InputKind::Unknown
}

/// The available ring (spec §2.6.6): flags, index, one entry
/// per descriptor, and the used-event field the driver never
/// sets. `N` is the queue size.
#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct AvailRing<const N: usize> {
    pub flags: u16,
    pub idx: u16,
    pub ring: [u16; N],
    pub used_event: u16,
}

impl<const N: usize> Default for AvailRing<N> {
    fn default() -> Self {
        // (No derive: arrays only implement `Default` up to
        // length 32, and these rings are 64 and 8.)
        Self { flags: 0, idx: 0, ring: [0u16; N], used_event: 0 }
    }
}

/// The used ring (spec §2.6.8): flags, index, one entry per
/// descriptor, and the avail-event field the driver never sets.
/// `N` is the queue size.
#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct UsedRing<const N: usize> {
    pub flags: u16,
    pub idx: u16,
    pub ring: [UsedElem; N],
    pub avail_event: u16,
}

impl<const N: usize> Default for UsedRing<N> {
    fn default() -> Self {
        // (No derive: arrays only implement `Default` up to
        // length 32, and these rings are 64 and 8.)
        Self { flags: 0, idx: 0, ring: [UsedElem::default(); N], avail_event: 0 }
    }
}

/// The queue memory: both queues' descriptor tables and rings,
/// the 64 eight-byte event buffers, and the one status buffer,
/// in one allocation. 4096-byte aligned, laid out as TWO legacy
/// queue blocks: the event block at +0 (descriptor table,
/// avail ring right after it, used ring at
/// `legacy_used_offset(EVENT_QUEUE_SIZE)` = 4096), the status
/// block at +8192 (same shape, used ring at 8192 +
/// `legacy_used_offset(STATUS_QUEUE_SIZE)` = 12288), then the
/// event buffers and the status buffer. Modern mode addresses
/// the six rings individually; legacy mode hands the device
/// each block's page frame number and the device derives the
/// same three addresses per block — one layout serves both.
/// Event buffer `i` is the target of descriptor `i` (one
/// descriptor per buffer: the device writes exactly one 8-byte
/// event into each).
#[repr(C, align(4096))]
pub struct InputQueueMemory {
    pub ev_descs: [VirtqDesc; EVENT_QUEUE_SIZE as usize],
    pub ev_avail: AvailRing<{ EVENT_QUEUE_SIZE as usize }>,
    _ev_pad: [u8; EV_PAD_LEN],
    pub ev_used: UsedRing<{ EVENT_QUEUE_SIZE as usize }>,
    _inter_pad: [u8; INTER_BLOCK_PAD_LEN],
    pub st_descs: [VirtqDesc; STATUS_QUEUE_SIZE as usize],
    pub st_avail: AvailRing<{ STATUS_QUEUE_SIZE as usize }>,
    _st_pad: [u8; ST_PAD_LEN],
    pub st_used: UsedRing<{ STATUS_QUEUE_SIZE as usize }>,
    pub ev_buf: [[u8; EVENT_LEN]; EVENT_QUEUE_SIZE as usize],
    pub st_buf: [u8; EVENT_LEN],
}

/// Padding between the event avail ring and the event used ring,
/// so `ev_used` lands at `legacy_used_offset(EVENT_QUEUE_SIZE)`:
/// the descriptor table ends at `EVENT_QUEUE_SIZE * 16` and the
/// avail ring follows it immediately, so the pad is the gap up
/// to the first 4096-byte boundary.
const EV_PAD_LEN: usize = legacy_used_offset(EVENT_QUEUE_SIZE)
    - (core::mem::size_of::<[VirtqDesc; EVENT_QUEUE_SIZE as usize]>()
        + core::mem::size_of::<AvailRing<{ EVENT_QUEUE_SIZE as usize }>>());

/// Padding between the event used ring and the status block, so
/// `st_descs` lands at +8192: the event block's used ring ends
/// at `legacy_used_offset(EVENT_QUEUE_SIZE)` plus the used
/// ring's size, and the status block starts at the next 8192
/// boundary (two 4096-byte blocks back to back).
const INTER_BLOCK_PAD_LEN: usize = 8192
    - (legacy_used_offset(EVENT_QUEUE_SIZE)
        + core::mem::size_of::<UsedRing<{ EVENT_QUEUE_SIZE as usize }>>());

/// Padding between the status avail ring and the status used
/// ring, so `st_used` lands at 8192 +
/// `legacy_used_offset(STATUS_QUEUE_SIZE)`: the same gap as the
/// event block's, for the 8-entry queue.
const ST_PAD_LEN: usize = legacy_used_offset(STATUS_QUEUE_SIZE)
    - (core::mem::size_of::<[VirtqDesc; STATUS_QUEUE_SIZE as usize]>()
        + core::mem::size_of::<AvailRing<{ STATUS_QUEUE_SIZE as usize }>>());

// The legacy layout is pinned at compile time: if a field
// changes size, the build fails here instead of the device
// reading the rings at the wrong addresses on a legacy boot.
const _: () = assert!(core::mem::align_of::<InputQueueMemory>() == 4096);
const _: () = assert!(
    core::mem::offset_of!(InputQueueMemory, ev_used) == legacy_used_offset(EVENT_QUEUE_SIZE)
);
const _: () = assert!(core::mem::offset_of!(InputQueueMemory, st_descs) == 8192);
const _: () = assert!(
    core::mem::offset_of!(InputQueueMemory, st_used)
        == 8192 + legacy_used_offset(STATUS_QUEUE_SIZE)
);

impl Default for InputQueueMemory {
    fn default() -> Self {
        Self {
            ev_descs: [VirtqDesc::default(); EVENT_QUEUE_SIZE as usize],
            ev_avail: AvailRing::default(),
            _ev_pad: [0u8; EV_PAD_LEN],
            ev_used: UsedRing::default(),
            _inter_pad: [0u8; INTER_BLOCK_PAD_LEN],
            st_descs: [VirtqDesc::default(); STATUS_QUEUE_SIZE as usize],
            st_avail: AvailRing::default(),
            _st_pad: [0u8; ST_PAD_LEN],
            st_used: UsedRing::default(),
            ev_buf: [[0u8; EVENT_LEN]; EVENT_QUEUE_SIZE as usize],
            st_buf: [0u8; EVENT_LEN],
        }
    }
}

/// Order prior descriptor/ring writes before the device sees
/// the new available index (spec §2.6). On RISC-V that is a
/// `fence`; on the host (where the "device" is the same
/// thread's test code) it is a no-op. (Same shape as the block,
/// GPU, and net drivers — each owns its fence.)
#[cfg(target_arch = "riscv64")]
fn memory_barrier() {
    unsafe {
        core::arch::asm!("fence");
    }
}

#[cfg(not(target_arch = "riscv64"))]
fn memory_barrier() {}

/// One virtio input device: the mmio transport plus its two
/// queues and the probed bitmaps. `M` is the register access
/// (the kernel's volatile MMIO pointer, or a simulated device
/// in host tests).
pub struct VirtioInputDevice<M: Mmio> {
    transport: VirtioMmio<M>,
    /// The queue memory, leaked at init (the device holds its
    /// physical address for the device's lifetime).
    queue: &'static mut InputQueueMemory,
    /// What the bitmaps said this device is.
    kind: InputKind,
    /// The device name (`ID_NAME` query), as raw bytes.
    name: [u8; CONFIG_PAYLOAD_LEN],
    /// Valid bytes in `name`.
    name_len: u8,
    /// `EV_KEY` bitmap (bit `n` = key/button code `n`).
    key_bits: [u8; CONFIG_PAYLOAD_LEN],
    /// Valid bytes in `key_bits`.
    key_len: u8,
    /// `EV_REL` bitmap.
    rel_bits: [u8; CONFIG_PAYLOAD_LEN],
    /// Valid bytes in `rel_bits`.
    rel_len: u8,
    /// `EV_ABS` bitmap.
    abs_bits: [u8; CONFIG_PAYLOAD_LEN],
    /// Valid bytes in `abs_bits`.
    abs_len: u8,
    /// `ABS_X` range, when the device reports `EV_ABS`/`ABS_X`.
    abs_x: Option<AbsInfo>,
    /// `ABS_Y` range, when the device reports `EV_ABS`/`ABS_Y`.
    abs_y: Option<AbsInfo>,
    /// Event available-ring index the driver will publish next.
    ev_avail_idx: u16,
    /// Event used-ring index the driver has consumed up to.
    ev_used_idx: u16,
    /// Status available-ring index the driver will publish next.
    st_avail_idx: u16,
    /// Status used-ring index the driver has consumed up to.
    st_used_idx: u16,
}

// The queue memory is a leaked `&'static mut` behind a
// single-hart, polling-only driver: the kernel touches this
// device with interrupts off on the trap path, never from two
// CPUs at once (there is only one hart). Marking it `Send`
// lets the kernel hold it in a static, the same way the block,
// GPU, and net drivers do.
unsafe impl<M: Mmio + Send> Send for VirtioInputDevice<M> {}

impl<M: Mmio> VirtioInputDevice<M> {
    /// Bring up the device at the slot `mmio` addresses: probe,
    /// the status dance, feature negotiation (`VERSION_1` — the
    /// only feature this device type defines — in modern mode,
    /// nothing in legacy mode), the config
    /// queries (name, `EV_KEY`/`EV_REL`/`EV_ABS` bitmaps,
    /// absolute-axis info), both queue setups, the 64 event
    /// buffers posted, and `DRIVER_OK`. Returns the ready
    /// device, or the first step that failed.
    pub fn new(mmio: M) -> Result<Self, VirtioError> {
        let mut transport = VirtioMmio::new(mmio);
        let probe = transport.probe(VIRTIO_DEV_INPUT)?;
        let version: TransportVersion = probe.version;
        let legacy = version.is_legacy();
        // Reset, then the status dance (spec §3.1): ACKNOWLEDGE,
        // DRIVER, negotiate, FEATURES_OK (confirmed by re-read),
        // queues, DRIVER_OK.
        transport.set_status(0);
        transport.set_status(dev_status::ACKNOWLEDGE);
        transport.set_status(dev_status::ACKNOWLEDGE | dev_status::DRIVER);
        let offered = transport.device_features();
        // VERSION_1 is mandatory only in modern mode: a legacy
        // device by definition does not offer it, and the legacy
        // queue layout does not need it.
        if !legacy && offered & FEAT_VERSION_1 == 0 {
            return Err(VirtioError::NoVersion1);
        }
        // No device-specific feature bits exist for virtio-input
        // (spec §5.8.3: "None"), so VERSION_1 is the whole
        // negotiation in modern mode — nothing else is asked
        // for — and in legacy mode nothing is asked for at all.
        let wanted = if legacy { 0 } else { FEAT_VERSION_1 };
        let (accepted, _) = negotiate(offered, wanted);
        transport.set_driver_features(accepted);
        transport.set_status(
            dev_status::ACKNOWLEDGE | dev_status::DRIVER | dev_status::FEATURES_OK,
        );
        if transport.status() & dev_status::FEATURES_OK == 0 {
            return Err(VirtioError::FeaturesRejected);
        }
        let mut dev = Self {
            transport,
            queue: Box::leak(Box::new(InputQueueMemory::default())),
            kind: InputKind::Unknown,
            name: [0u8; CONFIG_PAYLOAD_LEN],
            name_len: 0,
            key_bits: [0u8; CONFIG_PAYLOAD_LEN],
            key_len: 0,
            rel_bits: [0u8; CONFIG_PAYLOAD_LEN],
            rel_len: 0,
            abs_bits: [0u8; CONFIG_PAYLOAD_LEN],
            abs_len: 0,
            abs_x: None,
            abs_y: None,
            ev_avail_idx: 0,
            ev_used_idx: 0,
            st_avail_idx: 0,
            st_used_idx: 0,
        };
        // Config queries (spec §5.8.5 step 1): the device name
        // and the three event bitmaps, then the absolute-axis
        // info for the axes a pointer reports. The queries run
        // into local buffers first (a method call borrows the
        // whole device, so its fields cannot be passed as the
        // output at the same time).
        let mut name = [0u8; CONFIG_PAYLOAD_LEN];
        let mut key_bits = [0u8; CONFIG_PAYLOAD_LEN];
        let mut rel_bits = [0u8; CONFIG_PAYLOAD_LEN];
        let mut abs_bits = [0u8; CONFIG_PAYLOAD_LEN];
        let name_len = dev.query_payload(cfg::ID_NAME, 0, &mut name);
        let key_len = dev.query_bitmap(ev::KEY, &mut key_bits);
        let rel_len = dev.query_bitmap(ev::REL, &mut rel_bits);
        let abs_len = dev.query_bitmap(ev::ABS, &mut abs_bits);
        let kind = classify_input(
            &key_bits[..key_len as usize],
            &rel_bits[..rel_len as usize],
            &abs_bits[..abs_len as usize],
        );
        let abs_x = if bitmap_bit(&abs_bits[..abs_len as usize], abs::X) {
            dev.query_abs_info(abs::X)
        } else {
            None
        };
        let abs_y = if bitmap_bit(&abs_bits[..abs_len as usize], abs::Y) {
            dev.query_abs_info(abs::Y)
        } else {
            None
        };
        dev.name = name;
        dev.name_len = name_len;
        dev.key_bits = key_bits;
        dev.key_len = key_len;
        dev.rel_bits = rel_bits;
        dev.rel_len = rel_len;
        dev.abs_bits = abs_bits;
        dev.abs_len = abs_len;
        dev.kind = kind;
        dev.abs_x = abs_x;
        dev.abs_y = abs_y;
        // Both queues: 64 event entries and 8 status entries is
        // the driver's size; the device must support at least
        // that (QEMU offers 64 for both).
        for (q, want) in [(0u32, EVENT_QUEUE_SIZE), (1u32, STATUS_QUEUE_SIZE)] {
            dev.transport.select_queue(q);
            let max = dev.transport.queue_num_max();
            if max < want as u32 {
                return Err(VirtioError::QueueTooSmall);
            }
        }
        let ev_desc_pa = addr_of!(dev.queue.ev_descs) as u64;
        let st_desc_pa = addr_of!(dev.queue.st_descs) as u64;
        if legacy {
            // Legacy mode: each queue is one contiguous block
            // handed to the device as a page frame number — the
            // descriptor table's address IS the block base (the
            // event block at the struct's start, the status
            // block at +8192) — and the device derives the
            // avail/used addresses from it.
            dev.transport
                .setup_queue_legacy(0, EVENT_QUEUE_SIZE, ev_desc_pa);
            dev.transport
                .setup_queue_legacy(1, STATUS_QUEUE_SIZE, st_desc_pa);
        } else {
            let ev_avail_pa = addr_of!(dev.queue.ev_avail) as u64;
            let ev_used_pa = addr_of!(dev.queue.ev_used) as u64;
            dev.transport.setup_queue(
                0,
                EVENT_QUEUE_SIZE,
                ev_desc_pa,
                ev_avail_pa,
                ev_used_pa,
            );
            let st_avail_pa = addr_of!(dev.queue.st_avail) as u64;
            let st_used_pa = addr_of!(dev.queue.st_used) as u64;
            dev.transport.setup_queue(
                1,
                STATUS_QUEUE_SIZE,
                st_desc_pa,
                st_avail_pa,
                st_used_pa,
            );
        }
        // Post all 64 event buffers before DRIVER_OK, so the
        // device can start filling them the moment it goes live
        // (spec §5.8.5 step 2): buffer `i` is descriptor `i`,
        // device-writable, one 8-byte event each. No notify:
        // the device pops buffers when host input arrives, it
        // does not wait for a kick.
        let mut ev_avail_idx: u16 = 0;
        for i in 0..EVENT_QUEUE_SIZE as usize {
            dev.queue.ev_descs[i] = VirtqDesc {
                addr: addr_of!(dev.queue.ev_buf[i]) as u64,
                len: EVENT_LEN as u32,
                flags: DESC_F_WRITE,
                next: 0,
            };
            dev.queue.ev_avail.ring[i] = i as u16;
            ev_avail_idx = ev_avail_idx.wrapping_add(1);
        }
        dev.queue.ev_avail.idx = ev_avail_idx;
        dev.ev_avail_idx = ev_avail_idx;
        memory_barrier();
        dev.transport.set_status(
            dev_status::ACKNOWLEDGE
                | dev_status::DRIVER
                | dev_status::FEATURES_OK
                | dev_status::DRIVER_OK,
        );
        Ok(dev)
    }

    /// What kind of device this is (from the probed bitmaps).
    pub fn kind(&self) -> InputKind {
        self.kind
    }

    /// The device name (`ID_NAME` query), as raw bytes — no NUL
    /// terminator (the spec: strings do not include one).
    pub fn name(&self) -> &[u8] {
        &self.name[..self.name_len as usize]
    }

    /// True when the device reports the `EV_KEY` code `code`
    /// (a key below `BTN_MISC`, or a button at/above it).
    pub fn has_key(&self, code: u16) -> bool {
        bitmap_bit(&self.key_bits[..self.key_len as usize], code)
    }

    /// True when the device reports the `EV_REL` code `code`.
    pub fn has_rel(&self, code: u16) -> bool {
        bitmap_bit(&self.rel_bits[..self.rel_len as usize], code)
    }

    /// True when the device reports the `EV_ABS` code `code`.
    pub fn has_abs(&self, code: u16) -> bool {
        bitmap_bit(&self.abs_bits[..self.abs_len as usize], code)
    }

    /// The absolute-axis range for `ABS_X` or `ABS_Y` (`None`
    /// for any other axis, or when the device reports no info
    /// for the axis).
    pub fn abs_info(&self, axis: u16) -> Option<AbsInfo> {
        match axis {
            abs::X => self.abs_x,
            abs::Y => self.abs_y,
            _ => None,
        }
    }

    /// Poll for one completed event, if any has arrived: decode
    /// it and repost its buffer (same head index, same
    /// descriptor) so the ring stays full. Returns `None` when
    /// no eventq entry has completed. A malformed completion is
    /// dropped — the caller sees `None` — and its buffer is
    /// still reposted when the head is valid; a completion with
    /// a head past the ring is dropped without reposting, so a
    /// bogus head cannot poison the available ring. (The
    /// driver passes every well-formed event through,
    /// including types it does not recognize — the spec says to
    /// ignore unrecognized events, and ignoring is the
    /// consumer's job, not the transport's.)
    pub fn poll_event(&mut self) -> Option<VirtioInputEvent> {
        let used_idx = unsafe {
            core::ptr::read_volatile(addr_of!(self.queue.ev_used.idx))
        };
        if used_idx == self.ev_used_idx {
            return None;
        }
        let elem =
            self.queue.ev_used.ring[(self.ev_used_idx as usize) % (EVENT_QUEUE_SIZE as usize)];
        self.ev_used_idx = self.ev_used_idx.wrapping_add(1);
        let head = elem.id as usize;
        // The event lives in buffer `head`: the device writes
        // exactly one 8-byte event per buffer.
        let event = if head < EVENT_QUEUE_SIZE as usize && elem.len as usize == EVENT_LEN {
            let bytes = self.queue.ev_buf[head];
            Some(VirtioInputEvent::from_bytes(&bytes))
        } else {
            None
        };
        // Repost the buffer, whatever happened — unless the
        // head itself is bogus, in which case there is no real
        // buffer to repost and the ring just runs one short.
        if head < EVENT_QUEUE_SIZE as usize {
            let slot = (self.ev_avail_idx as usize) % (EVENT_QUEUE_SIZE as usize);
            self.queue.ev_avail.ring[slot] = head as u16;
            self.ev_avail_idx = self.ev_avail_idx.wrapping_add(1);
            self.queue.ev_avail.idx = self.ev_avail_idx;
            memory_barrier();
        }
        event
    }

    /// Drain completed events into the caller's slice — the
    /// trap-handler entry point. No allocation: the caller owns
    /// the scratch (a `[VirtioInputEvent; 64]` in a static
    /// drains a full ring). At most `MAX_DRAIN` events come
    /// back per call, and never more than the slice holds, so
    /// the call is bounded even if the device is chatty; any
    /// remainder stays queued for the next call. Returns the
    /// number of events written.
    pub fn drain_events(&mut self, out: &mut [VirtioInputEvent]) -> usize {
        let cap = out.len().min(MAX_DRAIN);
        let mut n = 0;
        while n < cap {
            match self.poll_event() {
                Some(ev) => {
                    out[n] = ev;
                    n += 1;
                }
                None => break,
            }
        }
        n
    }

    /// Send one status event to the device on the statusq —
    /// the feedback direction (spec §5.8.6: e.g. an `EV_LED`
    /// event to set a keyboard LED). Single-flight, like the
    /// net driver's transmit: one 8-byte descriptor, published,
    /// notified, and polled to completion before returning.
    /// The buffer must live for the call (the descriptor points
    /// at the driver's own status buffer, and the device is
    /// done with it when the used entry lands).
    pub fn send_status(&mut self, event: &VirtioInputEvent) -> Result<(), VirtioError> {
        self.queue.st_buf = event.to_bytes();
        let buf_pa = addr_of!(self.queue.st_buf) as u64;
        self.queue.st_descs[0] = VirtqDesc {
            addr: buf_pa,
            len: EVENT_LEN as u32,
            flags: 0,
            next: 0,
        };
        // Publish descriptor 0 on the status available ring:
        // the ring slot first, then the index — the device
        // reads the index to learn a new entry exists.
        let slot = (self.st_avail_idx as usize) % (STATUS_QUEUE_SIZE as usize);
        self.queue.st_avail.ring[slot] = 0;
        self.st_avail_idx = self.st_avail_idx.wrapping_add(1);
        self.queue.st_avail.idx = self.st_avail_idx;
        memory_barrier();
        self.transport.notify(1);
        // Poll the status used index until it advances past
        // what the driver has consumed. The device writes it
        // (volatile: the read must not be cached or hoisted out
        // of the loop).
        let mut iters = 0u32;
        loop {
            let used_idx = unsafe {
                core::ptr::read_volatile(addr_of!(self.queue.st_used.idx))
            };
            if used_idx != self.st_used_idx {
                break;
            }
            iters += 1;
            if iters >= POLL_ITERS {
                return Err(VirtioError::Timeout);
            }
        }
        // The completed entry must be the chain head (0). The
        // used length is 8 for a status event — the device read
        // the whole event — so a short length is a device bug,
        // reported as a bad status.
        let elem =
            self.queue.st_used.ring[(self.st_used_idx as usize) % (STATUS_QUEUE_SIZE as usize)];
        self.st_used_idx = self.st_used_idx.wrapping_add(1);
        if elem.id != 0 || elem.len as usize != EVENT_LEN {
            return Err(VirtioError::DeviceStatus(1));
        }
        Ok(())
    }

    /// The pending interrupt bits (InterruptStatus register),
    /// for the trap handler: bit 0 is a used-buffer
    /// notification, bit 1 a configuration change. The IRQ
    /// number itself is not here — it comes from the DTB slot
    /// scan (slot `i` is IRQ `1 + i`); this is only the
    /// per-device status the handler reads once the PLIC has
    /// routed the interrupt to it.
    pub fn interrupt_status(&mut self) -> u32 {
        self.transport.interrupt_status()
    }

    /// Acknowledge (and so clear) pending interrupt bits, for
    /// the trap handler after draining.
    pub fn ack_interrupt(&mut self, bits: u32) {
        self.transport.ack_interrupt(bits);
    }

    /// The register block, for tests (a host-test seam, the
    /// same shape as the transport's own `mmio_mut`: the
    /// simulated-device tests feed events through it — the
    /// device acts spontaneously, so the test must poke the
    /// sim after bring-up).
    #[cfg(test)]
    pub fn mmio_mut(&mut self) -> &mut M {
        self.transport.mmio_mut()
    }

    /// Select a config item (`select`/`subsel`) and return its
    /// `size` byte — 0 when the device does not support the
    /// pair. The write is a read-modify-write of the dword at
    /// config + 0, changing only its low two bytes: the spec
    /// forbids writing any config field other than
    /// `select`/`subsel`. The size byte is byte 2 of the same
    /// aligned dword, so no unaligned config access is ever
    /// needed (the shared `Mmio` trait only does dwords).
    fn select_config(&mut self, select: u8, subsel: u8) -> u8 {
        let mut head = [0u8; 4];
        self.transport.read_config(cfg_off::SELECT, &mut head);
        head[0] = select;
        head[1] = subsel;
        self.transport.write_config(cfg_off::SELECT, &head);
        let mut head2 = [0u8; 4];
        self.transport.read_config(cfg_off::SELECT, &mut head2);
        head2[cfg_off::SIZE as usize]
    }

    /// Query one config item and copy its payload (at most
    /// `CONFIG_PAYLOAD_LEN` bytes) into `out`. Returns the
    /// number of valid bytes in `out` (0 when unsupported).
    fn query_payload(&mut self, select: u8, subsel: u8, out: &mut [u8; CONFIG_PAYLOAD_LEN]) -> u8 {
        let size = self.select_config(select, subsel);
        let take = (size as usize).min(CONFIG_PAYLOAD_LEN);
        if take > 0 {
            self.transport.read_config(cfg_off::DATA, &mut out[..take]);
        }
        take as u8
    }

    /// Query an `EV_BITS` bitmap for one event type into `out`.
    /// Returns the number of valid bytes in `out`.
    fn query_bitmap(&mut self, ev_type: u16, out: &mut [u8; CONFIG_PAYLOAD_LEN]) -> u8 {
        self.query_payload(cfg::EV_BITS, ev_type as u8, out)
    }

    /// Query the `ABS_INFO` for one absolute axis. The current
    /// header's struct is 20 bytes (5 × le32); an older device
    /// reporting 16 (no `res`) is accepted with `res` zero.
    /// Returns `None` when the device reports no info for the
    /// axis.
    fn query_abs_info(&mut self, axis: u16) -> Option<AbsInfo> {
        let size = self.select_config(cfg::ABS_INFO, axis as u8);
        if (size as usize) < 16 {
            return None;
        }
        let mut buf = [0u8; 20];
        let take = (size as usize).min(20);
        self.transport.read_config(cfg_off::DATA, &mut buf[..take]);
        let word = |off: usize| -> i32 {
            i32::from_le_bytes(buf[off..off + 4].try_into().unwrap())
        };
        Some(AbsInfo {
            min: word(0),
            max: word(4),
            fuzz: word(8),
            flat: word(12),
            res: word(16),
        })
    }
}

/// True when bit `code` is set in the little-endian bitmap
/// `bits` (bit `n` = code `n`).
fn bitmap_bit(bits: &[u8], code: u16) -> bool {
    let i = (code / 8) as usize;
    i < bits.len() && bits[i] & (1u8 << (code % 8)) != 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio_mmio::reg;
    use crate::virtio_mmio::NoGuestPageSize;
    use alloc::vec::Vec;

    /// A simulated virtio-input device: the mmio registers plus
    /// scripted config tables (name, event bitmaps, absolute
    /// info) and an event injector. The queue memory is the
    /// driver's own leaked allocation, reached through the
    /// addresses the driver programs — the sim reads guest
    /// memory through host pointers, exactly like `SimVirtioNet`.
    struct SimVirtioInput {
        /// Feature banks the device offers (VERSION_1 only, in
        /// the high bank — this device type defines no other
        /// features).
        features_lo: u32,
        features_hi: u32,
        /// Which feature bank is selected (0 or 1).
        feat_sel: u32,
        /// Which driver-feature bank is selected (0 or 1).
        drv_feat_sel: u32,
        /// Driver features written per bank.
        drv_lo: u32,
        drv_hi: u32,
        /// Device status byte.
        status: u8,
        /// Currently selected queue.
        queue_sel: u32,
        /// Largest queue size the device offers, per queue.
        queue_max: u32,
        /// Queue size the driver requested, per queue.
        queue_num: [u32; 2],
        /// Transport version this sim reports (1 = legacy,
        /// 2 = modern). A legacy sim offers no `VERSION_1`
        /// feature bit, and its queues are programmed with
        /// QueueNum/QueueAlign/QueuePFN instead of the modern
        /// address registers.
        legacy: bool,
        /// Legacy queue alignment, per queue (from the
        /// QueueAlign write).
        queue_align: [u32; 2],
        /// Legacy queue block PFN, per queue (from the QueuePFN
        /// write).
        queue_pfn: [u32; 2],
        /// The guest page shift (QEMU's `guest_page_shift`):
        /// one per device, not per queue — `ctz32` of the last
        /// `GuestPageSize` write, 0 until one happens, reset to
        /// 0 by a device reset (`Status` = 0), as QEMU's
        /// `virtio_mmio_reset` does. QEMU places each queue at
        /// `PFN << guest_page_shift` on its QueuePFN write, so
        /// a driver that never writes `GuestPageSize` gets its
        /// queues at the raw PFNs.
        guest_page_shift: u32,
        /// The queue addresses the device uses, per queue: each
        /// queue's PFN shifted by `guest_page_shift`, computed
        /// on its QueuePFN write (see `legacy_queue_placed`).
        /// With the driver's `GuestPageSize` = 4096 write these
        /// are PFN << 12; without it, the raw PFNs — unmapped
        /// low memory on real QEMU.
        legacy_queue_base: [u64; 2],
        /// True block bases, handed to the sim by the test after
        /// init (see `set_legacy_blocks`): the host heap sits
        /// above 2^44, so the 32-bit PFNs the driver wrote cannot
        /// name the blocks — QEMU knows the true addresses
        /// because it is the hypervisor; the test tells the sim
        /// the same way. 0 until set.
        legacy_block: [u64; 2],
        /// Queue addresses per queue (0 = eventq, 1 = statusq).
        desc_addr: [u64; 2],
        avail_addr: [u64; 2],
        used_addr: [u64; 2],
        /// Next eventq available-ring entry the sim has not consumed.
        next_ev_avail: u16,
        /// Next eventq used-ring slot to write.
        next_ev_used: u16,
        /// Next statusq available-ring entry the sim has not processed.
        next_st_avail: u16,
        /// Next statusq used-ring slot to write.
        next_st_used: u16,
        /// The device name (`ID_NAME`).
        name: &'static str,
        /// Event bitmaps and their valid lengths, in bytes.
        key_bits: [u8; CONFIG_PAYLOAD_LEN],
        key_len: u8,
        rel_bits: [u8; CONFIG_PAYLOAD_LEN],
        rel_len: u8,
        abs_bits: [u8; CONFIG_PAYLOAD_LEN],
        abs_len: u8,
        /// Absolute-axis info, when the device reports the axis.
        abs_x: Option<AbsInfo>,
        abs_y: Option<AbsInfo>,
        /// Currently selected config item.
        cfg_select: u8,
        cfg_subsel: u8,
        /// Status events the sim saw on the statusq, in order.
        pub status_events: Vec<VirtioInputEvent>,
        /// When set, statusq notifications do nothing: the
        /// driver times out (a dead device).
        pub never_complete_status: bool,
        /// Pending interrupt bits (InterruptStatus register).
        pub irq_status: u32,
    }

    fn set_bit(bits: &mut [u8; CONFIG_PAYLOAD_LEN], code: u16) {
        bits[(code / 8) as usize] |= 1u8 << (code % 8);
    }

    impl SimVirtioInput {
        fn base() -> Self {
            Self {
                features_lo: 0,
                features_hi: 1, // VERSION_1, bit 32
                feat_sel: 0,
                drv_feat_sel: 0,
                drv_lo: 0,
                drv_hi: 0,
                status: 0,
                queue_sel: 0,
                queue_max: 64,
                queue_num: [0; 2],
                legacy: false,
                queue_align: [0; 2],
                queue_pfn: [0; 2],
                guest_page_shift: 0,
                legacy_queue_base: [0; 2],
                legacy_block: [0; 2],
                desc_addr: [0; 2],
                avail_addr: [0; 2],
                used_addr: [0; 2],
                next_ev_avail: 0,
                next_ev_used: 0,
                next_st_avail: 0,
                next_st_used: 0,
                name: "",
                key_bits: [0u8; CONFIG_PAYLOAD_LEN],
                key_len: 0,
                rel_bits: [0u8; CONFIG_PAYLOAD_LEN],
                rel_len: 0,
                abs_bits: [0u8; CONFIG_PAYLOAD_LEN],
                abs_len: 0,
                abs_x: None,
                abs_y: None,
                cfg_select: 0,
                cfg_subsel: 0,
                status_events: Vec::new(),
                never_complete_status: false,
                irq_status: 0,
            }
        }

        /// A legacy sim: version 1, no `VERSION_1` feature bit.
        fn new_legacy() -> Self {
            let mut sim = Self::base();
            sim.legacy = true;
            sim.features_hi = 0; // no VERSION_1 on a legacy device
            sim
        }

        /// A keyboard: every ordinary key code, no axes. (The
        /// name mirrors QEMU's `virtio-keyboard-device`.)
        fn keyboard() -> Self {
            let mut sim = Self::base();
            sim.name = "QEMU Virtio Keyboard";
            for code in 1..=248u16 {
                set_bit(&mut sim.key_bits, code);
            }
            sim.key_len = 32; // codes up to 248 live in bytes 0..32
            sim
        }

        /// A legacy keyboard: the keyboard bitmaps over a
        /// version-1 transport (no `VERSION_1` feature bit).
        fn keyboard_legacy() -> Self {
            let mut sim = Self::keyboard();
            sim.legacy = true;
            sim.features_hi = 0; // no VERSION_1 on a legacy device
            sim
        }

        /// A mouse: buttons plus relative X/Y/wheel. (The name
        /// mirrors QEMU's `virtio-mouse-device`.)
        fn mouse() -> Self {
            let mut sim = Self::base();
            sim.name = "QEMU Virtio Mouse";
            for code in [btn::LEFT, btn::RIGHT, btn::MIDDLE, btn::SIDE, btn::EXTRA] {
                set_bit(&mut sim.key_bits, code);
            }
            sim.key_len = 35; // 0x114 lives in byte 34
            for code in [rel::X, rel::Y, rel::WHEEL] {
                set_bit(&mut sim.rel_bits, code);
            }
            sim.rel_len = 2; // REL_WHEEL (8) lives in byte 1
            sim
        }

        /// A tablet: buttons plus absolute X/Y/pressure, with
        /// axis ranges. (The name mirrors QEMU's
        /// `virtio-tablet-device`.)
        fn tablet() -> Self {
            let mut sim = Self::base();
            sim.name = "QEMU Virtio Tablet";
            for code in [btn::LEFT, btn::RIGHT, btn::MIDDLE, btn::TOUCH] {
                set_bit(&mut sim.key_bits, code);
            }
            sim.key_len = 42; // BTN_TOUCH (0x14a) lives in byte 41
            for code in [abs::X, abs::Y, abs::PRESSURE] {
                set_bit(&mut sim.abs_bits, code);
            }
            sim.abs_len = 4; // ABS_PRESSURE (0x18) lives in byte 3
            let range = AbsInfo { min: 0, max: 32767, fuzz: 0, flat: 0, res: 0 };
            sim.abs_x = Some(range);
            sim.abs_y = Some(range);
            sim
        }

        /// A device that reports nothing: no name payload beyond
        /// the string, no bitmaps, no axes.
        fn empty() -> Self {
            let mut sim = Self::base();
            sim.name = "Empty Input";
            sim
        }

        /// Derive one queue's ring addresses from a legacy
        /// block base, the way QEMU does when the driver writes
        /// QueuePFN: descriptor table at the block, avail ring
        /// right after it, used ring at the first `queue_align`
        /// boundary after the avail ring (4096 as written by the
        /// driver; 4096 if the driver never wrote QueueAlign).
        fn derive_legacy_rings(&mut self, q: usize, block: u64) {
            let num = self.queue_num[q] as u64;
            let align = if self.queue_align[q] == 0 {
                4096
            } else {
                self.queue_align[q] as u64
            };
            let desc = block;
            let avail = desc + num * 16;
            let used = (avail + 4 + num * 2 + 2).div_ceil(align) * align;
            self.desc_addr[q] = desc;
            self.avail_addr[q] = avail;
            self.used_addr[q] = used;
        }

        /// Test seam: hand the sim the two queue blocks' true
        /// base addresses (see the `legacy_block` field) and
        /// derive each queue's ring addresses from its own
        /// block. Called after `VirtioInputDevice::new`, before
        /// any events are fed.
        fn set_legacy_blocks(&mut self, ev_base: u64, st_base: u64) {
            self.legacy_block[0] = ev_base;
            self.legacy_block[1] = st_base;
            self.derive_legacy_rings(0, ev_base);
            self.derive_legacy_rings(1, st_base);
        }

        /// True when the queue address the device uses for
        /// queue `q` — its PFN shifted by `guest_page_shift` —
        /// is the block the driver wrote that queue's rings
        /// into. QEMU computes the queue address on the QueuePFN
        /// write as `PFN << guest_page_shift` and reads the
        /// avail ring there; the rings the driver wrote live at
        /// `legacy_block[q]`. On the host the block sits above
        /// 2^44 so the 32-bit PFN truncates it, and the
        /// comparison is against the block as a PFN can name it
        /// (its low 32 PFN bits shifted back). With shift 0 —
        /// the driver never wrote `GuestPageSize` — the base is
        /// the raw PFN and the check fails: the device is
        /// looking at unmapped low memory, reads an empty avail
        /// ring there, and no keypress ever arrives (boot19's
        /// input slot was found, but typing did nothing).
        fn legacy_queue_placed(&self, q: usize) -> bool {
            self.legacy_queue_base[q] == ((self.legacy_block[q] >> 12) as u32 as u64) << 12
        }

        /// The current config image (136 bytes): select, subsel,
        /// size, reserved, then the payload for the selected
        /// item — the way QEMU's `get_config` fills it.
        fn config_image(&self) -> [u8; 136] {
            let mut img = [0u8; 136];
            img[0] = self.cfg_select;
            img[1] = self.cfg_subsel;
            match (self.cfg_select, self.cfg_subsel) {
                (cfg::ID_NAME, 0) => {
                    let name = self.name.as_bytes();
                    img[2] = name.len() as u8;
                    img[8..8 + name.len()].copy_from_slice(name);
                }
                (cfg::EV_BITS, t) => {
                    let (bits, len) = match t {
                        x if x == ev::KEY as u8 => (&self.key_bits, self.key_len),
                        x if x == ev::REL as u8 => (&self.rel_bits, self.rel_len),
                        x if x == ev::ABS as u8 => (&self.abs_bits, self.abs_len),
                        _ => (&[0u8; CONFIG_PAYLOAD_LEN], 0),
                    };
                    img[2] = len;
                    let len = len as usize;
                    img[8..8 + len].copy_from_slice(&bits[..len]);
                }
                (cfg::ABS_INFO, axis) => {
                    let info = match axis {
                        x if x == abs::X as u8 => self.abs_x,
                        x if x == abs::Y as u8 => self.abs_y,
                        _ => None,
                    };
                    if let Some(info) = info {
                        img[2] = 20;
                        img[8..12].copy_from_slice(&info.min.to_le_bytes());
                        img[12..16].copy_from_slice(&info.max.to_le_bytes());
                        img[16..20].copy_from_slice(&info.fuzz.to_le_bytes());
                        img[20..24].copy_from_slice(&info.flat.to_le_bytes());
                        img[24..28].copy_from_slice(&info.res.to_le_bytes());
                    }
                }
                _ => {}
            }
            img
        }

        /// Config dword at `offset` (relative to the config
        /// base), assembled from the current config image.
        fn config_u32(&self, offset: u32) -> u32 {
            let img = self.config_image();
            let off = offset as usize;
            if off >= img.len() {
                return 0;
            }
            let mut out = [0u8; 4];
            for i in 0..4 {
                out[i] = if off + i < img.len() { img[off + i] } else { 0 };
            }
            u32::from_le_bytes(out)
        }

        /// Read a u16 from guest memory (a host pointer in the
        /// test): the avail/used ring `idx` fields live at
        /// offset 2 and are only 2-byte aligned — a u32 read
        /// there would be misaligned.
        unsafe fn guest_u16(addr: u64) -> u16 {
            unsafe { core::ptr::read_volatile(addr as *const u16) }
        }

        unsafe fn set_guest_u16(addr: u64, v: u16) {
            unsafe { core::ptr::write_volatile(addr as *mut u16, v) }
        }

        /// Read a descriptor from guest memory.
        unsafe fn guest_desc(addr: u64, idx: usize) -> VirtqDesc {
            unsafe { core::ptr::read_volatile((addr as *const VirtqDesc).add(idx)) }
        }

        /// Write a used-ring entry into guest memory.
        unsafe fn guest_used(addr: u64, slot: usize, elem: UsedElem) {
            unsafe {
                core::ptr::write_volatile((addr as *mut UsedElem).add(slot), elem);
            }
        }

        /// Write bytes into guest memory.
        unsafe fn set_guest_bytes(addr: u64, bytes: &[u8]) {
            unsafe {
                core::ptr::copy_nonoverlapping(bytes.as_ptr(), addr as *mut u8, bytes.len());
            }
        }

        /// Read bytes from guest memory.
        unsafe fn guest_bytes(addr: u64, len: usize) -> Vec<u8> {
            let mut out = alloc::vec![0u8; len];
            unsafe {
                core::ptr::copy_nonoverlapping(addr as *const u8, out.as_mut_ptr(), len);
            }
            out
        }

        /// The head of the next posted eventq buffer, without
        /// consuming it (`None` when no buffer is posted).
        fn next_ev_head(&self) -> Option<u16> {
            // An eventq the device placed at the wrong address
            // (no GuestPageSize write) holds no buffers the
            // device can see: no keypress ever arrives, exactly
            // as on boot19. Modern queues are not gated — they
            // are programmed with full 64-bit addresses.
            if self.legacy && !self.legacy_queue_placed(0) {
                return None;
            }
            if self.avail_addr[0] == 0 {
                return None;
            }
            let avail_idx = unsafe { Self::guest_u16(self.avail_addr[0] + 2) };
            if self.next_ev_avail == avail_idx {
                return None;
            }
            let slot = (self.next_ev_avail as usize) % (EVENT_QUEUE_SIZE as usize);
            Some(unsafe { Self::guest_u16(self.avail_addr[0] + 4 + (slot * 2) as u64) })
        }

        /// Feed one event into the next posted eventq buffer:
        /// write its 8 bytes and publish the used entry.
        /// Returns false when no buffer is posted.
        fn feed_one(&mut self, ev: VirtioInputEvent) -> bool {
            let Some(head) = self.next_ev_head() else {
                return false;
            };
            self.next_ev_avail = self.next_ev_avail.wrapping_add(1);
            let desc = unsafe { Self::guest_desc(self.desc_addr[0], head as usize) };
            unsafe {
                Self::set_guest_bytes(desc.addr, &ev.to_bytes());
            }
            let used_slot = (self.next_ev_used as usize) % (EVENT_QUEUE_SIZE as usize);
            unsafe {
                Self::guest_used(
                    self.used_addr[0] + 4,
                    used_slot,
                    UsedElem { id: head as u32, len: EVENT_LEN as u32 },
                );
                let idx = Self::guest_u16(self.used_addr[0] + 2);
                Self::set_guest_u16(self.used_addr[0] + 2, idx.wrapping_add(1));
            }
            self.next_ev_used = self.next_ev_used.wrapping_add(1);
            true
        }

        /// Feed events until the posted buffers run out.
        /// Returns the number actually placed.
        fn feed(&mut self, events: &[VirtioInputEvent]) -> usize {
            let mut placed = 0;
            for ev in events {
                if !self.feed_one(*ev) {
                    break;
                }
                placed += 1;
            }
            placed
        }

        /// Complete the next posted eventq buffer with a crafted
        /// used entry (`id`/`len` as given, buffer untouched):
        /// a malformed completion, for the driver's drop path.
        /// Returns false when no buffer is posted.
        fn complete_raw(&mut self, id: u32, len: u32) -> bool {
            if self.next_ev_head().is_none() {
                return false;
            }
            self.next_ev_avail = self.next_ev_avail.wrapping_add(1);
            let used_slot = (self.next_ev_used as usize) % (EVENT_QUEUE_SIZE as usize);
            unsafe {
                Self::guest_used(self.used_addr[0] + 4, used_slot, UsedElem { id, len });
                let idx = Self::guest_u16(self.used_addr[0] + 2);
                Self::set_guest_u16(self.used_addr[0] + 2, idx.wrapping_add(1));
            }
            self.next_ev_used = self.next_ev_used.wrapping_add(1);
            true
        }

        /// Process every statusq entry the driver published
        /// since the last notification: record the event and
        /// complete the chain.
        fn process_status(&mut self) {
            if self.never_complete_status {
                return;
            }
            // A statusq the device placed at the wrong address
            // (no GuestPageSize write) never completes anything:
            // the driver times out. Modern queues are not gated.
            if self.legacy && !self.legacy_queue_placed(1) {
                return;
            }
            if self.avail_addr[1] == 0 || self.desc_addr[1] == 0 || self.used_addr[1] == 0 {
                return;
            }
            let avail_idx = unsafe { Self::guest_u16(self.avail_addr[1] + 2) };
            while self.next_st_avail != avail_idx {
                let slot = (self.next_st_avail as usize) % (STATUS_QUEUE_SIZE as usize);
                let head = unsafe { Self::guest_u16(self.avail_addr[1] + 4 + (slot * 2) as u64) };
                self.next_st_avail = self.next_st_avail.wrapping_add(1);
                let desc = unsafe { Self::guest_desc(self.desc_addr[1], head as usize) };
                let bytes = unsafe { Self::guest_bytes(desc.addr, EVENT_LEN) };
                let mut raw = [0u8; EVENT_LEN];
                raw.copy_from_slice(&bytes);
                self.status_events.push(VirtioInputEvent::from_bytes(&raw));
                // Complete the status chain (used len 8: the
                // device read the whole event).
                let used_slot = (self.next_st_used as usize) % (STATUS_QUEUE_SIZE as usize);
                unsafe {
                    Self::guest_used(
                        self.used_addr[1] + 4,
                        used_slot,
                        UsedElem { id: head as u32, len: EVENT_LEN as u32 },
                    );
                    let idx = Self::guest_u16(self.used_addr[1] + 2);
                    Self::set_guest_u16(self.used_addr[1] + 2, idx.wrapping_add(1));
                }
                self.next_st_used = self.next_st_used.wrapping_add(1);
            }
        }
    }

    impl Mmio for SimVirtioInput {
        fn read_u32(&mut self, offset: u32) -> u32 {
            match offset {
                reg::MAGIC => 0x7472_6976,
                reg::VERSION => {
                    if self.legacy {
                        1
                    } else {
                        2
                    }
                },
                reg::DEVICE_ID => VIRTIO_DEV_INPUT,
                reg::VENDOR_ID => 0x1AF4,
                reg::DEVICE_FEATURES => {
                    if self.feat_sel == 0 {
                        self.features_lo
                    } else {
                        self.features_hi
                    }
                }
                reg::QUEUE_NUM_MAX => self.queue_max,
                reg::STATUS => self.status as u32,
                reg::INTERRUPT_STATUS => self.irq_status,
                _ if offset >= reg::CONFIG => self.config_u32(offset - reg::CONFIG),
                _ => 0,
            }
        }

        fn write_u32(&mut self, offset: u32, value: u32) {
            match offset {
                reg::DEVICE_FEATURES_SEL => self.feat_sel = value,
                reg::DRIVER_FEATURES_SEL => self.drv_feat_sel = value,
                reg::DRIVER_FEATURES => {
                    if self.drv_feat_sel == 0 {
                        self.drv_lo = value;
                    } else {
                        self.drv_hi = value;
                    }
                }
                reg::QUEUE_SEL => self.queue_sel = value,
                reg::QUEUE_NUM => {
                    let q = self.queue_sel as usize;
                    self.queue_num[q] = value;
                }
                reg::QUEUE_ALIGN => {
                    let q = self.queue_sel as usize;
                    self.queue_align[q] = value;
                }
                reg::QUEUE_PFN => {
                    let q = self.queue_sel as usize;
                    self.queue_pfn[q] = value;
                    // The queue address QEMU places the rings
                    // at: PFN << guest_page_shift. With the
                    // driver's GuestPageSize write this is
                    // PFN << 12; without it, the raw PFN (see
                    // `legacy_queue_placed`).
                    self.legacy_queue_base[q] = (value as u64) << self.guest_page_shift;
                    // The PFN alone cannot name the block on the
                    // host (the heap sits above 2^44 — see
                    // `legacy_block`): the ring addresses are
                    // derived when the test hands over the true
                    // bases via `set_legacy_blocks`. If it
                    // already did, derive now.
                    if self.legacy_block[q] != 0 {
                        let block = self.legacy_block[q];
                        self.derive_legacy_rings(q, block);
                    }
                }
                reg::QUEUE_READY => {}
                reg::QUEUE_NOTIFY => {
                    if value == 1 {
                        self.process_status();
                    }
                }
                reg::INTERRUPT_ACK => self.irq_status &= !value,
                reg::STATUS => {
                    self.status = value as u8;
                    // A reset clears the guest page shift (QEMU's
                    // `virtio_mmio_reset`): a re-init must write
                    // GuestPageSize again before programming any
                    // queue, which `setup_queue_legacy` does.
                    if value == 0 {
                        self.guest_page_shift = 0;
                    }
                }
                reg::GUEST_PAGE_SIZE => {
                    // QEMU's `ctz32(value)`: 4096 -> shift 12.
                    self.guest_page_shift = value.trailing_zeros();
                }
                reg::QUEUE_DESC_LOW => {
                    let q = self.queue_sel as usize;
                    self.desc_addr[q] = (self.desc_addr[q] & 0xFFFF_FFFF_0000_0000) | value as u64;
                }
                reg::QUEUE_DESC_HIGH => {
                    let q = self.queue_sel as usize;
                    self.desc_addr[q] =
                        (self.desc_addr[q] & 0x0000_0000_FFFF_FFFF) | ((value as u64) << 32);
                }
                reg::QUEUE_DRIVER_LOW => {
                    let q = self.queue_sel as usize;
                    self.avail_addr[q] =
                        (self.avail_addr[q] & 0xFFFF_FFFF_0000_0000) | value as u64;
                }
                reg::QUEUE_DRIVER_HIGH => {
                    let q = self.queue_sel as usize;
                    self.avail_addr[q] =
                        (self.avail_addr[q] & 0x0000_0000_FFFF_FFFF) | ((value as u64) << 32);
                }
                reg::QUEUE_DEVICE_LOW => {
                    let q = self.queue_sel as usize;
                    self.used_addr[q] = (self.used_addr[q] & 0xFFFF_FFFF_0000_0000) | value as u64;
                }
                reg::QUEUE_DEVICE_HIGH => {
                    let q = self.queue_sel as usize;
                    self.used_addr[q] =
                        (self.used_addr[q] & 0x0000_0000_FFFF_FFFF) | ((value as u64) << 32);
                }
                // A config write records the selection: bytes 0-1
                // of the dword at config + 0 are select/subsel
                // (the driver never writes any other config
                // offset, and the neighbouring bytes come back
                // from its own read-modify-write).
                _ if offset == reg::CONFIG => {
                    self.cfg_select = value as u8;
                    self.cfg_subsel = (value >> 8) as u8;
                }
                _ => {}
            }
        }
    }

    fn ev_key(code: u16, value: i32) -> VirtioInputEvent {
        VirtioInputEvent::new(ev::KEY, code, value)
    }

    fn ev_rel(code: u16, value: i32) -> VirtioInputEvent {
        VirtioInputEvent::new(ev::REL, code, value)
    }

    fn ev_abs(code: u16, value: i32) -> VirtioInputEvent {
        VirtioInputEvent::new(ev::ABS, code, value)
    }

    fn syn_report() -> VirtioInputEvent {
        VirtioInputEvent::new(ev::SYN, syn::REPORT, 0)
    }

    fn bring_up(sim: SimVirtioInput) -> VirtioInputDevice<SimVirtioInput> {
        VirtioInputDevice::new(sim).unwrap()
    }

    /// A legacy keyboard (version 1 sim), with the sim handed
    /// the two queue blocks' true base addresses — see
    /// `set_legacy_blocks`. The event block is the queue
    /// memory's start; the status block is at +8192.
    fn sim_input_legacy() -> VirtioInputDevice<SimVirtioInput> {
        let mut dev = VirtioInputDevice::new(SimVirtioInput::keyboard_legacy())
            .expect("legacy sim device brings up");
        let base = dev.queue as *const InputQueueMemory as u64;
        dev.transport
            .mmio_mut()
            .set_legacy_blocks(base, base + 8192);
        dev
    }

    #[test]
    fn event_struct_layout_matches_linux_header() {
        // Linux virtio_input.h: type le16, code le16, value
        // le32 — 8 bytes, no padding.
        assert_eq!(core::mem::size_of::<VirtioInputEvent>(), 8);
        assert_eq!(core::mem::offset_of!(VirtioInputEvent, ev_type), 0);
        assert_eq!(core::mem::offset_of!(VirtioInputEvent, code), 2);
        assert_eq!(core::mem::offset_of!(VirtioInputEvent, value), 4);
        // Round-trip through the wire bytes, including a
        // negative relative value.
        let ev = VirtioInputEvent::new(ev::REL, rel::X, -5);
        assert_eq!(VirtioInputEvent::from_bytes(&ev.to_bytes()), ev);
        assert_eq!(ev.to_bytes(), [0x02, 0x00, 0x00, 0x00, 0xfb, 0xff, 0xff, 0xff]);
        assert!(syn_report().is_syn_report());
        assert!(!ev_key(key::A, 1).is_syn_report());
    }

    #[test]
    fn classify_from_bitmaps() {
        // Keys only -> keyboard.
        let mut keys = [0u8; 4];
        keys[3] = 1 << 6; // KEY_A (30) lives in byte 3, bit 6
        assert_eq!(classify_input(&keys, &[0u8; 2], &[0u8; 4]), InputKind::Keyboard);
        // Relative axes -> mouse, even with keys present.
        let mut rels = [0u8; 2];
        rels[0] = 1; // REL_X
        assert_eq!(classify_input(&keys, &rels, &[0u8; 4]), InputKind::Mouse);
        // Absolute axes -> mouse, even with no keys at all.
        let mut abss = [0u8; 4];
        abss[0] = 1; // ABS_X
        assert_eq!(classify_input(&[0u8; 4], &[0u8; 2], &abss), InputKind::Mouse);
        // Buttons alone are not keys and not axes -> unknown.
        let mut btns = [0u8; 64];
        btns[0x110 / 8] = 1; // BTN_LEFT lives in byte 34
        assert_eq!(classify_input(&btns, &[0u8; 2], &[0u8; 4]), InputKind::Unknown);
        // Nothing at all -> unknown.
        assert_eq!(
            classify_input(&[0u8; 4], &[0u8; 2], &[0u8; 4]),
            InputKind::Unknown
        );
    }

    #[test]
    fn bring_up_keyboard_probes_name_and_bitmaps() {
        let dev = bring_up(SimVirtioInput::keyboard());
        assert_eq!(dev.kind(), InputKind::Keyboard);
        assert_eq!(dev.name(), b"QEMU Virtio Keyboard");
        assert!(dev.has_key(key::A));
        assert!(dev.has_key(key::ESC));
        assert!(dev.has_key(key::F12));
        assert!(dev.has_key(key::LEFTMETA));
        assert!(!dev.has_key(key::RESERVED));
        assert!(!dev.has_key(btn::LEFT));
        assert!(!dev.has_rel(rel::X));
        assert!(!dev.has_abs(abs::X));
        assert_eq!(dev.abs_info(abs::X), None);
    }

    #[test]
    fn bring_up_mouse_probes_buttons_and_relative_axes() {
        let dev = bring_up(SimVirtioInput::mouse());
        assert_eq!(dev.kind(), InputKind::Mouse);
        assert_eq!(dev.name(), b"QEMU Virtio Mouse");
        assert!(dev.has_key(btn::LEFT));
        assert!(dev.has_key(btn::RIGHT));
        assert!(dev.has_key(btn::MIDDLE));
        assert!(!dev.has_key(key::A));
        assert!(dev.has_rel(rel::X));
        assert!(dev.has_rel(rel::Y));
        assert!(dev.has_rel(rel::WHEEL));
        assert!(!dev.has_rel(rel::Z));
        assert!(!dev.has_abs(abs::X));
    }

    #[test]
    fn bring_up_tablet_probes_absolute_axes_and_ranges() {
        let dev = bring_up(SimVirtioInput::tablet());
        assert_eq!(dev.kind(), InputKind::Mouse);
        assert_eq!(dev.name(), b"QEMU Virtio Tablet");
        assert!(dev.has_key(btn::LEFT));
        assert!(dev.has_key(btn::TOUCH));
        assert!(!dev.has_rel(rel::X));
        assert!(dev.has_abs(abs::X));
        assert!(dev.has_abs(abs::Y));
        assert!(dev.has_abs(abs::PRESSURE));
        assert!(!dev.has_abs(abs::Z));
        let range = AbsInfo { min: 0, max: 32767, fuzz: 0, flat: 0, res: 0 };
        assert_eq!(dev.abs_info(abs::X), Some(range));
        assert_eq!(dev.abs_info(abs::Y), Some(range));
        assert_eq!(dev.abs_info(abs::Z), None);
    }

    #[test]
    fn bring_up_empty_device_is_unknown() {
        let dev = bring_up(SimVirtioInput::empty());
        assert_eq!(dev.kind(), InputKind::Unknown);
        assert_eq!(dev.name(), b"Empty Input");
        assert!(!dev.has_key(key::A));
        assert!(!dev.has_rel(rel::X));
        assert!(!dev.has_abs(abs::X));
    }

    #[test]
    fn bring_up_rejects_wrong_device() {
        // A sim that answers as a network device: the probe
        // fails before any feature negotiation.
        struct WrongDevice;
        impl Mmio for WrongDevice {
            fn read_u32(&mut self, offset: u32) -> u32 {
                match offset {
                    reg::MAGIC => 0x7472_6976,
                    reg::VERSION => 2,
                    reg::DEVICE_ID => 1,
                    _ => 0,
                }
            }
            fn write_u32(&mut self, _offset: u32, _value: u32) {}
        }
        assert_eq!(
            VirtioInputDevice::new(WrongDevice).map(|_| ()),
            Err(VirtioError::WrongDevice(1))
        );
    }

    #[test]
    fn bring_up_rejects_missing_version_1() {
        let mut sim = SimVirtioInput::keyboard();
        sim.features_hi = 0;
        assert_eq!(
            VirtioInputDevice::new(sim).map(|_| ()),
            Err(VirtioError::NoVersion1)
        );
    }

    #[test]
    fn queue_memory_legacy_layout() {
        // The spec's sizes: descriptor 16 bytes, used element 8.
        assert_eq!(core::mem::size_of::<VirtqDesc>(), 16);
        assert_eq!(core::mem::size_of::<UsedElem>(), 8);
        // The queue struct is 4096-byte aligned (the legacy
        // blocks are handed to the device as page frame numbers).
        assert_eq!(core::mem::align_of::<InputQueueMemory>(), 4096);
        // And the rings sit at the legacy block offsets: the
        // event block at +0 (desc at +0, avail right after it,
        // used at the first 4096-byte boundary after the avail
        // ring) and the status block at +8192, same shape.
        assert_eq!(core::mem::offset_of!(InputQueueMemory, ev_descs), 0);
        assert_eq!(
            core::mem::offset_of!(InputQueueMemory, ev_avail),
            EVENT_QUEUE_SIZE as usize * 16
        );
        assert_eq!(
            core::mem::offset_of!(InputQueueMemory, ev_used),
            legacy_used_offset(EVENT_QUEUE_SIZE)
        );
        assert_eq!(core::mem::offset_of!(InputQueueMemory, st_descs), 8192);
        assert_eq!(
            core::mem::offset_of!(InputQueueMemory, st_avail),
            8192 + STATUS_QUEUE_SIZE as usize * 16
        );
        assert_eq!(
            core::mem::offset_of!(InputQueueMemory, st_used),
            8192 + legacy_used_offset(STATUS_QUEUE_SIZE)
        );
    }

    #[test]
    fn legacy_bring_up_succeeds_without_version_1() {
        // the reference QEMU setup reports transport version 1 on every slot:
        // the driver must bring the device up without VERSION_1
        // and program both queues the legacy way.
        let mut dev = sim_input_legacy();
        assert_eq!(dev.kind(), InputKind::Keyboard);
        assert_eq!(dev.name(), b"QEMU Virtio Keyboard");
        assert!(dev.has_key(key::A));
        assert!(dev.has_key(key::ESC));
        assert!(!dev.has_rel(rel::X));
        // DRIVER_OK in the status register, as in modern mode.
        assert_eq!(
            dev.transport.status()
                & (dev_status::ACKNOWLEDGE
                    | dev_status::DRIVER
                    | dev_status::FEATURES_OK
                    | dev_status::DRIVER_OK),
            dev_status::ACKNOWLEDGE
                | dev_status::DRIVER
                | dev_status::FEATURES_OK
                | dev_status::DRIVER_OK
        );
        let sim = dev.transport.mmio_mut();
        // No VERSION_1 was written (both driver-feature banks
        // are empty — this device defines no feature bits).
        assert_eq!(sim.drv_hi, 0);
        assert_eq!(sim.drv_lo, 0);
        // Both queues were programmed the legacy way: QueueNum,
        // QueueAlign 4096, and each block's PFN — and the sim
        // derived the ring addresses from the blocks: event
        // desc at the block, avail right after it, used at
        // +4096; status desc at its block, avail right after
        // it, used at +4096 within that block.
        let ev_block = dev.queue as *const InputQueueMemory as u64;
        let st_block = ev_block + 8192;
        assert_eq!(ev_block % 4096, 0);
        assert_eq!(st_block % 4096, 0);
        assert_eq!(sim.queue_num, [EVENT_QUEUE_SIZE as u32, STATUS_QUEUE_SIZE as u32]);
        assert_eq!(sim.queue_align, [4096, 4096]);
        assert_eq!(
            sim.queue_pfn,
            [(ev_block >> 12) as u32, (st_block >> 12) as u32]
        );
        // The driver wrote GuestPageSize 4096 before each
        // QueuePFN (shift 12), so the device placed both queues
        // at PFN << 12 — the blocks as PFNs can name them (the
        // host blocks sit above 2^44, so the 32-bit PFNs
        // truncate them; see `legacy_queue_placed`).
        assert_eq!(sim.guest_page_shift, 12);
        assert_eq!(
            sim.legacy_queue_base,
            [
                ((ev_block >> 12) as u32 as u64) << 12,
                ((st_block >> 12) as u32 as u64) << 12
            ]
        );
        assert!(sim.legacy_queue_placed(0));
        assert!(sim.legacy_queue_placed(1));
        assert_eq!(sim.desc_addr[0], ev_block);
        assert_eq!(sim.avail_addr[0], ev_block + EVENT_QUEUE_SIZE as u64 * 16);
        assert_eq!(
            sim.used_addr[0],
            ev_block + legacy_used_offset(EVENT_QUEUE_SIZE) as u64
        );
        assert_eq!(sim.desc_addr[1], st_block);
        assert_eq!(sim.avail_addr[1], st_block + STATUS_QUEUE_SIZE as u64 * 16);
        assert_eq!(
            sim.used_addr[1],
            st_block + legacy_used_offset(STATUS_QUEUE_SIZE) as u64
        );
    }

    #[test]
    fn legacy_key_press_release_and_syn_decode() {
        // The modern key test, over a legacy sim: a press, a
        // report boundary, a release, and another boundary all
        // flow through the legacy-programmed eventq.
        let mut dev = sim_input_legacy();
        dev.mmio_mut().feed(&[
            ev_key(key::A, 1),
            syn_report(),
            ev_key(key::A, 0),
            syn_report(),
        ]);
        let mut out = [VirtioInputEvent::default(); 4];
        assert_eq!(dev.drain_events(&mut out), 4);
        assert_eq!(out[0], ev_key(key::A, 1));
        assert_eq!(out[1], syn_report());
        assert_eq!(out[2], ev_key(key::A, 0));
        assert_eq!(out[3], syn_report());
        assert_eq!(dev.poll_event(), None);
    }

    #[test]
    fn legacy_queue_address_is_pfn_shifted_by_guest_page_size() {
        // The two blocks the rings live in, as PFNs can name
        // them: 4096-aligned addresses below 2^44 (on real
        // hardware the queue blocks are in low RAM; on the host
        // the seam hands the true blocks over separately).
        let ev_block = 0x80_0040_1000u64;
        let st_block = 0x80_0040_3000u64;
        let ev_pfn = (ev_block >> 12) as u32;
        let st_pfn = (st_block >> 12) as u32;

        // (a) Without a GuestPageSize write the device places
        // both queues at their raw PFNs (shift 0) — not at the
        // blocks — so neither queue is placed and no keypress
        // would ever arrive: boot19's input slot was found,
        // but typing did nothing.
        let mut sim = SimVirtioInput::keyboard_legacy();
        sim.write_u32(reg::QUEUE_SEL, 0);
        sim.write_u32(reg::QUEUE_NUM, EVENT_QUEUE_SIZE as u32);
        sim.write_u32(reg::QUEUE_ALIGN, 4096);
        sim.write_u32(reg::QUEUE_PFN, ev_pfn);
        sim.write_u32(reg::QUEUE_SEL, 1);
        sim.write_u32(reg::QUEUE_NUM, STATUS_QUEUE_SIZE as u32);
        sim.write_u32(reg::QUEUE_ALIGN, 4096);
        sim.write_u32(reg::QUEUE_PFN, st_pfn);
        sim.set_legacy_blocks(ev_block, st_block);
        assert_eq!(sim.guest_page_shift, 0);
        assert_eq!(sim.queue_pfn, [ev_pfn, st_pfn]);
        assert_eq!(sim.legacy_queue_base, [ev_pfn as u64, st_pfn as u64]);
        assert!(!sim.legacy_queue_placed(0));
        assert!(!sim.legacy_queue_placed(1));

        // (b) With the write (4096 -> shift 12) both queues
        // land at PFN << 12 — the blocks — and both are placed.
        // The shift is one per device: one write covers both
        // queues.
        let mut sim = SimVirtioInput::keyboard_legacy();
        sim.write_u32(reg::GUEST_PAGE_SIZE, 4096);
        assert_eq!(sim.guest_page_shift, 12);
        sim.write_u32(reg::QUEUE_SEL, 0);
        sim.write_u32(reg::QUEUE_NUM, EVENT_QUEUE_SIZE as u32);
        sim.write_u32(reg::QUEUE_ALIGN, 4096);
        sim.write_u32(reg::QUEUE_PFN, ev_pfn);
        sim.write_u32(reg::QUEUE_SEL, 1);
        sim.write_u32(reg::QUEUE_NUM, STATUS_QUEUE_SIZE as u32);
        sim.write_u32(reg::QUEUE_ALIGN, 4096);
        sim.write_u32(reg::QUEUE_PFN, st_pfn);
        sim.set_legacy_blocks(ev_block, st_block);
        assert_eq!(sim.legacy_queue_base, [ev_block, st_block]);
        assert!(sim.legacy_queue_placed(0));
        assert!(sim.legacy_queue_placed(1));

        // A device reset (Status = 0) clears the shift again.
        sim.write_u32(reg::STATUS, 0);
        assert_eq!(sim.guest_page_shift, 0);
    }

    #[test]
    fn legacy_no_keypress_arrives_without_guest_page_size() {
        // Boot19, in miniature: the driver runs its real init
        // path, but the device never sees the GuestPageSize
        // write (swallowed by `NoGuestPageSize`), so both
        // queues land at their raw PFNs and the device cannot
        // see the 64 posted event buffers — a fed keypress
        // lands nowhere and the driver polls nothing. The fixed
        // driver (the
        // `legacy_key_press_release_and_syn_decode` test) decodes
        // the same keypress.
        let mut dev = VirtioInputDevice::new(NoGuestPageSize::new(
            SimVirtioInput::keyboard_legacy(),
        ))
        .expect("legacy sim device brings up");
        let base = dev.queue as *const InputQueueMemory as u64;
        dev.transport
            .mmio_mut()
            .inner()
            .set_legacy_blocks(base, base + 8192);
        {
            let sim = dev.transport.mmio_mut().inner();
            // The device placed both queues at their raw PFNs
            // (shift 0), not at the blocks.
            assert_eq!(sim.guest_page_shift, 0);
            assert_eq!(
                sim.legacy_queue_base,
                [(base >> 12) as u32 as u64, ((base + 8192) >> 12) as u32 as u64]
            );
            assert!(!sim.legacy_queue_placed(0));
            assert!(!sim.legacy_queue_placed(1));
        }
        let placed = dev
            .transport
            .mmio_mut()
            .inner()
            .feed(&[ev_key(key::A, 1), syn_report()]);
        assert_eq!(placed, 0);
        assert_eq!(dev.poll_event(), None);
    }

    #[test]
    fn legacy_empty_device_bring_up() {
        // The bare legacy sim (no bitmaps, no name) also comes
        // up: an unknown device over a version-1 transport.
        let mut dev = VirtioInputDevice::new(SimVirtioInput::new_legacy())
            .expect("legacy sim device brings up");
        let base = dev.queue as *const InputQueueMemory as u64;
        dev.transport
            .mmio_mut()
            .set_legacy_blocks(base, base + 8192);
        assert_eq!(dev.kind(), InputKind::Unknown);
        assert_eq!(dev.name(), b"");
        let sim = dev.transport.mmio_mut();
        assert_eq!(sim.drv_hi, 0);
        assert_eq!(sim.drv_lo, 0);
        assert_eq!(sim.queue_align, [4096, 4096]);
    }

    #[test]
    fn bring_up_rejects_small_event_queue() {
        let mut sim = SimVirtioInput::keyboard();
        sim.queue_max = 32;
        assert_eq!(
            VirtioInputDevice::new(sim).map(|_| ()),
            Err(VirtioError::QueueTooSmall)
        );
    }

    #[test]
    fn key_press_release_and_syn_decode() {
        let mut dev = bring_up(SimVirtioInput::keyboard());
        dev.mmio_mut().feed(&[
            ev_key(key::A, 1),
            syn_report(),
            ev_key(key::A, 0),
            syn_report(),
        ]);
        let mut out = [VirtioInputEvent::default(); 4];
        assert_eq!(dev.drain_events(&mut out), 4);
        assert_eq!(out[0], ev_key(key::A, 1));
        assert_eq!(out[1], syn_report());
        assert_eq!(out[2], ev_key(key::A, 0));
        assert_eq!(out[3], syn_report());
        assert_eq!(dev.poll_event(), None);
    }

    #[test]
    fn relative_motion_keeps_negative_values() {
        let mut dev = bring_up(SimVirtioInput::mouse());
        dev.mmio_mut().feed(&[
            ev_rel(rel::X, -5),
            ev_rel(rel::Y, 3),
            ev_rel(rel::WHEEL, -1),
            syn_report(),
        ]);
        let mut out = [VirtioInputEvent::default(); 4];
        assert_eq!(dev.drain_events(&mut out), 4);
        assert_eq!(out[0], ev_rel(rel::X, -5));
        assert_eq!(out[1], ev_rel(rel::Y, 3));
        assert_eq!(out[2], ev_rel(rel::WHEEL, -1));
        assert_eq!(out[3], syn_report());
    }

    #[test]
    fn absolute_position_decodes() {
        let mut dev = bring_up(SimVirtioInput::tablet());
        dev.mmio_mut().feed(&[ev_abs(abs::X, 12345), ev_abs(abs::Y, 6789), syn_report()]);
        let mut out = [VirtioInputEvent::default(); 3];
        assert_eq!(dev.drain_events(&mut out), 3);
        assert_eq!(out[0], ev_abs(abs::X, 12345));
        assert_eq!(out[1], ev_abs(abs::Y, 6789));
        assert_eq!(out[2], syn_report());
    }

    #[test]
    fn drain_is_bounded_by_the_caller_slice() {
        let mut dev = bring_up(SimVirtioInput::keyboard());
        let events: Vec<VirtioInputEvent> =
            (0..10).map(|i| ev_key(key::A, i)).collect();
        assert_eq!(dev.mmio_mut().feed(&events), 10);
        // A 4-slot scratch drains 4 at a time, then 4, then 2,
        // then nothing — never more than the slice holds.
        let mut out = [VirtioInputEvent::default(); 4];
        assert_eq!(dev.drain_events(&mut out), 4);
        assert_eq!(out[3], ev_key(key::A, 3));
        assert_eq!(dev.drain_events(&mut out), 4);
        assert_eq!(out[3], ev_key(key::A, 7));
        assert_eq!(dev.drain_events(&mut out), 2);
        assert_eq!(out[1], ev_key(key::A, 9));
        assert_eq!(dev.drain_events(&mut out), 0);
    }

    #[test]
    fn feed_stops_when_the_ring_is_full_and_resumes_after_drain() {
        let mut dev = bring_up(SimVirtioInput::mouse());
        // 70 events, 64 buffers: only 64 fit.
        let events: Vec<VirtioInputEvent> =
            (0..70).map(|i| ev_rel(rel::X, i)).collect();
        assert_eq!(dev.mmio_mut().feed(&events), 64);
        let mut out = [VirtioInputEvent::default(); MAX_DRAIN];
        assert_eq!(dev.drain_events(&mut out), 64);
        assert_eq!(out[63], ev_rel(rel::X, 63));
        // The drained buffers are reposted, so the rest fit now.
        assert_eq!(dev.mmio_mut().feed(&events[64..]), 6);
        assert_eq!(dev.drain_events(&mut out), 6);
        assert_eq!(out[5], ev_rel(rel::X, 69));
        assert_eq!(dev.drain_events(&mut out), 0);
    }

    #[test]
    fn queue_wraps_around_many_times() {
        let mut dev = bring_up(SimVirtioInput::keyboard());
        // Five full rings through the 64-buffer queue: every
        // event arrives in order, so the ring slots and the
        // repost path wrap cleanly.
        let mut out = [VirtioInputEvent::default(); MAX_DRAIN];
        for round in 0..5 {
            let events: Vec<VirtioInputEvent> = (0..64)
                .map(|i| ev_key(key::A, round * 64 + i))
                .collect();
            assert_eq!(dev.mmio_mut().feed(&events), 64);
            assert_eq!(dev.drain_events(&mut out), 64);
            for (i, got) in out.iter().enumerate() {
                assert_eq!(*got, ev_key(key::A, round * 64 + i as i32));
            }
        }
    }

    #[test]
    fn indices_wrap_past_u16() {
        let mut dev = bring_up(SimVirtioInput::mouse());
        // 65537 single-event cycles: the 16-bit avail/used
        // indices wrap, and the driver keeps tracking them.
        for i in 0..65537i32 {
            assert!(dev.mmio_mut().feed_one(ev_rel(rel::X, i)));
            assert_eq!(dev.poll_event(), Some(ev_rel(rel::X, i)));
        }
        assert_eq!(dev.poll_event(), None);
    }

    #[test]
    fn status_queue_delivers_led_events_in_order() {
        let mut dev = bring_up(SimVirtioInput::keyboard());
        let caps_on = VirtioInputEvent::new(ev::LED, led::CAPSL, 1);
        let num_off = VirtioInputEvent::new(ev::LED, led::NUML, 0);
        dev.send_status(&caps_on).unwrap();
        dev.send_status(&num_off).unwrap();
        assert_eq!(dev.mmio_mut().status_events, alloc::vec![caps_on, num_off]);
    }

    #[test]
    fn status_send_times_out_when_the_device_never_completes() {
        let mut sim = SimVirtioInput::keyboard();
        sim.never_complete_status = true;
        let mut dev = VirtioInputDevice::new(sim).unwrap();
        let ev = VirtioInputEvent::new(ev::LED, led::CAPSL, 1);
        assert_eq!(dev.send_status(&ev).map(|_| ()), Err(VirtioError::Timeout));
    }

    #[test]
    fn malformed_completion_is_dropped_and_the_ring_survives() {
        let mut dev = bring_up(SimVirtioInput::keyboard());
        // A completion naming a head past the ring: dropped,
        // and the driver does not repost the bogus head.
        assert!(dev.mmio_mut().complete_raw(99, EVENT_LEN as u32));
        assert_eq!(dev.poll_event(), None);
        // A completion with a real head but a short length:
        // dropped, but its buffer is reposted.
        let head = dev.mmio_mut().next_ev_head().expect("a posted buffer");
        assert!(dev.mmio_mut().complete_raw(head as u32, 4));
        assert_eq!(dev.poll_event(), None);
        // The ring still works afterwards: a real event fed
        // into a reposted buffer arrives intact.
        assert!(dev.mmio_mut().feed_one(ev_key(key::A, 1)));
        assert_eq!(dev.poll_event(), Some(ev_key(key::A, 1)));
        assert_eq!(dev.poll_event(), None);
    }

    #[test]
    fn interrupt_status_and_ack() {
        let mut dev = bring_up(SimVirtioInput::keyboard());
        dev.mmio_mut().irq_status = 0x3;
        assert_eq!(dev.interrupt_status(), 0x3);
        dev.ack_interrupt(0x1);
        assert_eq!(dev.interrupt_status(), 0x2);
        dev.ack_interrupt(0x2);
        assert_eq!(dev.interrupt_status(), 0x0);
    }

    #[test]
    fn wire_constants_agree_with_the_other_drivers() {
        assert_eq!(VIRTIO_DEV_INPUT, 18);
        assert_eq!(FEAT_VERSION_1, 1 << 32);
        assert_eq!(DESC_F_NEXT, crate::virtio_blk::DESC_F_NEXT);
        assert_eq!(DESC_F_WRITE, crate::virtio_blk::DESC_F_WRITE);
        assert_eq!(core::mem::size_of::<VirtqDesc>(), 16);
        assert_eq!(core::mem::size_of::<UsedElem>(), 8);
        // The queue memory is one 4096-byte-aligned allocation
        // (the legacy blocks are handed to the device as page
        // frame numbers), like the block driver's.
        assert_eq!(core::mem::align_of::<InputQueueMemory>(), 4096);
        // The negotiated feature set is VERSION_1 alone: this
        // device type defines no other feature bit.
        let (accepted, missing) = negotiate(FEAT_VERSION_1, FEAT_VERSION_1);
        assert_eq!(accepted, FEAT_VERSION_1);
        assert_eq!(missing, 0);
    }
}
