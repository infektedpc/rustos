//! PIT (8253/8254) programmable interval timer, channel 0.
//! Input clock 1_193_182 Hz. Channel 0 port 0x40, command port 0x43.
//! Mode 3 (square wave) is command byte 0x36.

use crate::ports::PortIo;

pub const PIT_FREQUENCY_HZ: u32 = 1_193_182;
pub const PIT_CHANNEL0_PORT: u16 = 0x40;
pub const PIT_COMMAND_PORT: u16 = 0x43;
pub const PIT_MODE_SQUARE_WAVE: u8 = 0x36;

/// Divisor for a target interrupt frequency. Clamped to 1..=65535
/// (a divisor of 0 in hardware means 65536).
pub const fn divisor_for_hz(hz: u32) -> u16 {
    if hz == 0 { return 0xFFFF; }
    let d = PIT_FREQUENCY_HZ / hz;
    if d == 0 { 1 } else if d > 0xFFFF { 0xFFFF } else { d as u16 }
}

/// Actual frequency produced by a divisor (0 means 65536).
pub const fn frequency_for_divisor(divisor: u16) -> u32 {
    let d = if divisor == 0 { 65536u32 } else { divisor as u32 };
    PIT_FREQUENCY_HZ / d
}

/// Program channel 0 to `hz`. Writes 0x36 then divisor low/high.
pub fn init<P: PortIo>(ports: &mut P, hz: u32) {
    let divisor = divisor_for_hz(hz);
    ports.write_u8(PIT_COMMAND_PORT, PIT_MODE_SQUARE_WAVE);
    ports.write_u8(PIT_CHANNEL0_PORT, (divisor & 0xFF) as u8);
    ports.write_u8(PIT_CHANNEL0_PORT, (divisor >> 8) as u8);
}

/// PIT ticks in `ms` milliseconds at `hz`.
pub const fn ms_to_ticks(ms: u32, hz: u32) -> u32 { ms * hz / 1000 }
/// Milliseconds in `ticks` ticks at `hz`.
pub const fn ticks_to_ms(ticks: u32, hz: u32) -> u32 {
    if hz == 0 { 0 } else { ticks * 1000 / hz }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::MockPorts;
    #[test]
    fn divisor_and_frequency() {
        assert_eq!(divisor_for_hz(100), 11931);
        assert_eq!(divisor_for_hz(1000), 1193);
        assert_eq!(divisor_for_hz(1), 0xFFFF); // clamped: 1193182 > 65535
        assert_eq!(divisor_for_hz(0), 0xFFFF);
        assert_eq!(divisor_for_hz(2_000_000), 1);
        // Round-trip is approximate (integer division).
        let f = frequency_for_divisor(divisor_for_hz(100));
        assert!((99..=101).contains(&f), "freq for 100 Hz divisor: {f}");
        assert_eq!(frequency_for_divisor(0), 18); // 1193182 / 65536
    }
    #[test]
    fn init_writes_command_and_divisor() {
        let mut ports = MockPorts::new();
        init(&mut ports, 100);
        assert!(ports.wrote(PIT_COMMAND_PORT, PIT_MODE_SQUARE_WAVE));
        assert_eq!(ports.get(PIT_CHANNEL0_PORT), (11931u16 >> 8) as u8); // high byte last
        assert!(ports.wrote(PIT_CHANNEL0_PORT, (11931u16 & 0xFF) as u8));
    }
    #[test]
    fn tick_conversions() {
        assert_eq!(ms_to_ticks(1000, 100), 100);
        assert_eq!(ticks_to_ms(100, 100), 1000);
        assert_eq!(ticks_to_ms(50, 0), 0);
    }
}
