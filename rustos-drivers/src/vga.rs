//! VGA text-mode driver (80x25, memory-mapped at 0xB8000).
//! Each cell is a u16: low byte ASCII, high byte colour attribute
//! (background << 4 | foreground).

use crate::ports::PortIo;

pub const VGA_WIDTH: usize = 80;
pub const VGA_HEIGHT: usize = 25;
pub const VGA_BUFFER_ADDR: usize = 0xB8000;
pub const VGA_CTRL_PORT: u16 = 0x3D4;
pub const VGA_DATA_PORT: u16 = 0x3D5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Colour {
    Black = 0, Blue = 1, Green = 2, Cyan = 3, Red = 4, Magenta = 5,
    Brown = 6, LightGray = 7, DarkGray = 8, LightBlue = 9, LightGreen = 10,
    LightCyan = 11, LightRed = 12, Pink = 13, Yellow = 14, White = 15,
}

pub const fn colour_code(fg: Colour, bg: Colour) -> u8 {
    ((bg as u8) << 4) | (fg as u8)
}

pub struct VgaText<'a> {
    buffer: &'a mut [u16],
    pub col: usize,
    pub row: usize,
    colour: u8,
}

impl<'a> VgaText<'a> {
    pub fn new(buffer: &'a mut [u16], fg: Colour, bg: Colour) -> Self {
        assert!(buffer.len() >= VGA_WIDTH * VGA_HEIGHT);
        let mut v = Self { buffer, col: 0, row: 0, colour: colour_code(fg, bg) };
        v.clear();
        v
    }

    /// Real hardware buffer at 0xB8000.
    /// # Safety: caller must be running on VGA text-mode hardware.
    pub unsafe fn at_b8000(fg: Colour, bg: Colour) -> VgaText<'static> {
        let buf = unsafe {
            core::slice::from_raw_parts_mut(VGA_BUFFER_ADDR as *mut u16, VGA_WIDTH * VGA_HEIGHT)
        };
        VgaText::new(buf, fg, bg)
    }

    pub fn colour(&self) -> u8 { self.colour }
    pub fn set_colour(&mut self, fg: Colour, bg: Colour) { self.colour = colour_code(fg, bg); }
    pub fn set_position(&mut self, row: usize, col: usize) {
        self.row = row.min(VGA_HEIGHT - 1);
        self.col = col.min(VGA_WIDTH - 1);
    }

    pub fn clear(&mut self) {
        let blank = (self.colour as u16) << 8 | b' ' as u16;
        for cell in self.buffer.iter_mut() { *cell = blank; }
        self.col = 0;
        self.row = 0;
    }

    pub fn cell(&self, row: usize, col: usize) -> u16 {
        self.buffer[row * VGA_WIDTH + col]
    }

    pub fn write_byte(&mut self, byte: u8) {
        match byte {
            b'\n' => { self.newline(); }
            b'\r' => { self.col = 0; }
            0x08 => { // backspace
                if self.col > 0 { self.col -= 1; }
                self.buffer[self.row * VGA_WIDTH + self.col] = (self.colour as u16) << 8 | b' ' as u16;
            }
            _ => {
                if self.col >= VGA_WIDTH { self.newline(); }
                let idx = self.row * VGA_WIDTH + self.col;
                self.buffer[idx] = (self.colour as u16) << 8 | byte as u16;
                self.col += 1;
            }
        }
    }

    pub fn write_str(&mut self, s: &str) {
        for b in s.bytes() { self.write_byte(b); }
    }

    fn newline(&mut self) {
        self.col = 0;
        if self.row + 1 >= VGA_HEIGHT {
            self.scroll();
        } else {
            self.row += 1;
        }
    }

    /// Scroll the screen up by one line; the bottom line is blanked.
    pub fn scroll(&mut self) {
        self.buffer.copy_within(VGA_WIDTH.., 0);
        let blank = (self.colour as u16) << 8 | b' ' as u16;
        let start = (VGA_HEIGHT - 1) * VGA_WIDTH;
        for cell in &mut self.buffer[start..] { *cell = blank; }
        self.row = VGA_HEIGHT - 1;
        self.col = 0;
    }

    /// Program the hardware cursor via VGA ports 0x3D4/0x3D5.
    pub fn set_cursor_hw<P: PortIo>(&self, ports: &mut P) {
        let pos = (self.row * VGA_WIDTH + self.col) as u16;
        ports.write_u8(VGA_CTRL_PORT, 0x0F);
        ports.write_u8(VGA_DATA_PORT, (pos & 0xFF) as u8);
        ports.write_u8(VGA_CTRL_PORT, 0x0E);
        ports.write_u8(VGA_DATA_PORT, (pos >> 8) as u8);
    }
}

impl<'a> core::fmt::Write for VgaText<'a> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        self.write_str(s);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::MockPorts;
    fn buf() -> [u16; VGA_WIDTH * VGA_HEIGHT] { [0; VGA_WIDTH * VGA_HEIGHT] }
    #[test]
    fn writes_text_and_colour() {
        let mut b = buf();
        let mut v = VgaText::new(&mut b, Colour::White, Colour::Black);
        v.write_str("Hi");
        assert_eq!((v.cell(0, 0) & 0xFF) as u8, b'H');
        assert_eq!((v.cell(0, 1) & 0xFF) as u8, b'i');
        assert_eq!((v.cell(0, 0) >> 8) as u8, colour_code(Colour::White, Colour::Black));
        assert_eq!(v.col, 2);
    }
    #[test]
    fn newline_and_clear() {
        let mut b = buf();
        let mut v = VgaText::new(&mut b, Colour::Green, Colour::Black);
        v.write_str("a\nb");
        assert_eq!((v.cell(1, 0) & 0xFF) as u8, b'b');
        v.clear();
        assert_eq!((v.cell(0, 0) & 0xFF) as u8, b' ');
        assert_eq!(v.row, 0);
    }
    #[test]
    fn scrolling_shifts_lines() {
        let mut b = buf();
        let mut v = VgaText::new(&mut b, Colour::White, Colour::Black);
        for row in 0..VGA_HEIGHT {
            v.set_position(row, 0);
            v.write_byte(b'A' + row as u8);
        }
        v.set_position(VGA_HEIGHT - 1, VGA_WIDTH - 1);
        v.write_byte(b'Z'); // fills last cell, next newline scrolls
        v.write_byte(b'\n');
        // Former row 1 ('B') is now row 0.
        assert_eq!((v.cell(0, 0) & 0xFF) as u8, b'B');
        // Bottom row is blank.
        assert_eq!((v.cell(VGA_HEIGHT - 1, 0) & 0xFF) as u8, b' ');
    }
    #[test]
    fn cursor_hw_writes_ports() {
        let mut b = buf();
        let mut v = VgaText::new(&mut b, Colour::White, Colour::Black);
        v.set_position(1, 2);
        let mut ports = MockPorts::new();
        v.set_cursor_hw(&mut ports);
        // pos = 82 = 0x52; low byte written after index 0x0F, high after 0x0E.
        assert!(ports.wrote(VGA_CTRL_PORT, 0x0F));
        assert!(ports.wrote(VGA_CTRL_PORT, 0x0E));
        assert_eq!(ports.get(VGA_DATA_PORT), 0x00); // high byte last
    }
    #[test]
    fn colour_code_values() {
        assert_eq!(colour_code(Colour::White, Colour::Black), 0x0F);
        assert_eq!(colour_code(Colour::Black, Colour::White), 0xF0);
    }
}
