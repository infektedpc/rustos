//! Frames: RGBA intake, PPM decode (today's runtime writes PPM
//! frame files), cursor compositing, RGBA -> XRGB copy honoring
//! pitch (same shape as rust-compositor's software backend).

/// One composited shell frame from the runtime.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrameBuffer {
    pub width: u32,
    pub height: u32,
    pub seq: u64,
    pub cursor_name: String,
    pub cursor_x: i32,
    pub cursor_y: i32,
    /// RGBA8, row-major, `width * height * 4` bytes.
    pub rgba: Vec<u8>,
}

impl FrameBuffer {
    pub fn new(
        width: u32,
        height: u32,
        seq: u64,
        cursor_name: impl Into<String>,
        cursor_x: i32,
        cursor_y: i32,
        rgba: Vec<u8>,
    ) -> Result<Self, String> {
        if !(16..=1920).contains(&width) || !(16..=1200).contains(&height) {
            return Err(format!("frame {width}x{height} outside supported caps"));
        }
        let expected = width as usize * height as usize * 4;
        if rgba.len() != expected {
            return Err(format!(
                "frame payload is {} bytes, expected {expected} for {width}x{height} RGBA",
                rgba.len()
            ));
        }
        Ok(Self {
            width,
            height,
            seq,
            cursor_name: cursor_name.into(),
            cursor_x,
            cursor_y,
            rgba,
        })
    }

    pub fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        let i = (y as usize * self.width as usize + x as usize) * 4;
        [
            self.rgba[i],
            self.rgba[i + 1],
            self.rgba[i + 2],
            self.rgba[i + 3],
        ]
    }

    /// Decode a binary PPM (P6, maxval 255) — the format today's
    /// tok-ui runtime writes per frame (`PREFIX.frameN.ppm`).
    pub fn from_ppm(
        data: &[u8],
        seq: u64,
        cursor_name: impl Into<String>,
        cursor_x: i32,
        cursor_y: i32,
    ) -> Result<Self, String> {
        let mut pos = 0usize;
        let mut fields: Vec<String> = Vec::new();
        while fields.len() < 4 {
            // Skip whitespace and comments.
            while pos < data.len() {
                if data[pos].is_ascii_whitespace() {
                    pos += 1;
                } else if data[pos] == b'#' {
                    while pos < data.len() && data[pos] != b'\n' {
                        pos += 1;
                    }
                } else {
                    break;
                }
            }
            let start = pos;
            while pos < data.len() && !data[pos].is_ascii_whitespace() {
                pos += 1;
            }
            if start == pos {
                return Err("truncated PPM header".to_string());
            }
            fields.push(String::from_utf8_lossy(&data[start..pos]).into_owned());
        }
        if fields[0] != "P6" {
            return Err(format!("expected P6 PPM, got {:?}", fields[0]));
        }
        let width: u32 = fields[1].parse().map_err(|_| "bad PPM width")?;
        let height: u32 = fields[2].parse().map_err(|_| "bad PPM height")?;
        let maxval: u32 = fields[3].parse().map_err(|_| "bad PPM maxval")?;
        if maxval != 255 {
            return Err(format!("unsupported PPM maxval {maxval}"));
        }
        // Exactly one whitespace byte separates header and pixels.
        if pos >= data.len() || !data[pos].is_ascii_whitespace() {
            return Err("PPM header not followed by pixel data".to_string());
        }
        pos += 1;
        let pixels = width as usize * height as usize;
        if data.len() - pos < pixels * 3 {
            return Err(format!(
                "PPM pixel data truncated: {} bytes for {width}x{height}",
                data.len() - pos
            ));
        }
        let mut rgba = Vec::with_capacity(pixels * 4);
        for i in 0..pixels {
            let src = pos + i * 3;
            rgba.extend_from_slice(&[data[src], data[src + 1], data[src + 2], 255]);
        }
        Self::new(width, height, seq, cursor_name, cursor_x, cursor_y, rgba)
    }

    pub fn to_ppm(&self) -> Vec<u8> {
        let mut out = format!("P6\n{} {}\n255\n", self.width, self.height).into_bytes();
        for px in self.rgba.as_chunks::<4>().0 {
            out.extend_from_slice(&px[..3]);
        }
        out
    }

    /// Composite the named cursor sprite over the frame at the
    /// cursor position (hotspot-aware, clipped, alpha-blended).
    pub fn composite_cursor(&mut self) {
        let sprite = cursor_sprite(&self.cursor_name);
        for sy in 0..sprite.height as i32 {
            for sx in 0..sprite.width as i32 {
                let dx = self.cursor_x + sx - sprite.hotspot_x;
                let dy = self.cursor_y + sy - sprite.hotspot_y;
                if dx < 0 || dy < 0 || dx >= self.width as i32 || dy >= self.height as i32 {
                    continue;
                }
                let src = sprite.pixel(sx as u32, sy as u32);
                if src[3] == 0 {
                    continue;
                }
                let i = (dy as usize * self.width as usize + dx as usize) * 4;
                let dst = [
                    self.rgba[i],
                    self.rgba[i + 1],
                    self.rgba[i + 2],
                    self.rgba[i + 3],
                ];
                let blended = blend_over(src, dst);
                self.rgba[i..i + 4].copy_from_slice(&blended);
            }
        }
    }
}

/// Source-over alpha blend, integer, exact at alpha 0 and 255.
pub fn blend_over(src: [u8; 4], dst: [u8; 4]) -> [u8; 4] {
    let a = src[3] as u32;
    if a == 0 {
        return dst;
    }
    if a == 255 {
        return src;
    }
    let mut out = [0u8; 4];
    for c in 0..3 {
        out[c] = ((src[c] as u32 * a + dst[c] as u32 * (255 - a) + 127) / 255) as u8;
    }
    out[3] = (a + dst[3] as u32 * (255 - a) / 255) as u8;
    out
}

/// Copy RGBA into XRGB (B,G,R,0 per pixel), row by row honoring
/// both pitches — the dumb-buffer present copy, identical in
/// shape to rust-compositor `backend_software::copy_rgba_to_xrgb`.
pub fn copy_rgba_to_xrgb(
    src: &[u8],
    width: u32,
    height: u32,
    src_stride: usize,
    dst: &mut [u8],
    dst_stride: usize,
) {
    for y in 0..height as usize {
        let src_row = &src[y * src_stride..];
        let dst_row = &mut dst[y * dst_stride..];
        for x in 0..width as usize {
            dst_row[x * 4] = src_row[x * 4 + 2];
            dst_row[x * 4 + 1] = src_row[x * 4 + 1];
            dst_row[x * 4 + 2] = src_row[x * 4];
            dst_row[x * 4 + 3] = 0;
        }
    }
}

/// A named cursor bitmap. Shapes are drawn programmatically
/// (lines/rects) so every named cursor the runtime can report
/// has a distinct sprite without binary assets.
pub struct CursorSprite {
    pub width: u32,
    pub height: u32,
    pub hotspot_x: i32,
    pub hotspot_y: i32,
    pub rgba: Vec<u8>,
}

impl CursorSprite {
    fn blank(width: u32, height: u32, hotspot_x: i32, hotspot_y: i32) -> Self {
        Self {
            width,
            height,
            hotspot_x,
            hotspot_y,
            rgba: vec![0; width as usize * height as usize * 4],
        }
    }
    fn set(&mut self, x: i32, y: i32, color: [u8; 4]) {
        if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 {
            return;
        }
        let i = (y as usize * self.width as usize + x as usize) * 4;
        self.rgba[i..i + 4].copy_from_slice(&color);
    }
    fn rect(&mut self, x: i32, y: i32, w: i32, h: i32, color: [u8; 4]) {
        for dy in 0..h {
            for dx in 0..w {
                self.set(x + dx, y + dy, color);
            }
        }
    }
    fn line(&mut self, mut x0: i32, mut y0: i32, x1: i32, y1: i32, color: [u8; 4]) {
        let dx = (x1 - x0).abs();
        let sx = if x0 < x1 { 1 } else { -1 };
        let dy = -(y1 - y0).abs();
        let sy = if y0 < y1 { 1 } else { -1 };
        let mut err = dx + dy;
        loop {
            self.set(x0, y0, color);
            self.set(x0 + 1, y0, color);
            if x0 == x1 && y0 == y1 {
                break;
            }
            let e2 = 2 * err;
            if e2 >= dy {
                err += dy;
                x0 += sx;
            }
            if e2 <= dx {
                err += dx;
                y0 += sy;
            }
        }
    }
    pub fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        let i = (y as usize * self.width as usize + x as usize) * 4;
        [
            self.rgba[i],
            self.rgba[i + 1],
            self.rgba[i + 2],
            self.rgba[i + 3],
        ]
    }
}

const WHITE: [u8; 4] = [255, 255, 255, 255];
const BLACK: [u8; 4] = [0, 0, 0, 255];
const ACCENT: [u8; 4] = [0x3E, 0x88, 0xFF, 255];

/// Sprite for a runtime cursor name. Unknown names fall back to
/// the default arrow (never invisible, never a crash).
pub fn cursor_sprite(name: &str) -> CursorSprite {
    match name {
        "pointer" => {
            // Pointing hand, simplified: finger + palm block.
            let mut s = CursorSprite::blank(18, 24, 6, 0);
            s.rect(5, 0, 4, 12, WHITE);
            s.rect(4, 10, 11, 11, WHITE);
            s.rect(5, 0, 2, 12, BLACK);
            s.rect(5, 19, 9, 2, BLACK);
            s.set(6, 1, ACCENT);
            s
        }
        "text" => {
            // I-beam.
            let mut s = CursorSprite::blank(16, 24, 8, 12);
            s.rect(2, 1, 12, 3, WHITE);
            s.rect(2, 20, 12, 3, WHITE);
            s.rect(7, 1, 2, 22, WHITE);
            s.rect(7, 1, 1, 22, BLACK);
            s
        }
        "move" => {
            let mut s = CursorSprite::blank(24, 24, 12, 12);
            s.line(12, 1, 12, 22, WHITE);
            s.line(1, 12, 22, 12, WHITE);
            for (x, y) in [(12, 1), (12, 22), (1, 12), (22, 12)] {
                s.rect(x - 2, y - 2, 5, 5, ACCENT);
            }
            s.rect(10, 10, 4, 4, BLACK);
            s
        }
        "ew-resize" => double_arrow(true, false),
        "ns-resize" => double_arrow(false, true),
        "nwse-resize" => double_arrow_diag(true),
        "nesw-resize" => double_arrow_diag(false),
        _ => {
            // Default arrow, hotspot at the tip.
            let mut s = CursorSprite::blank(18, 24, 0, 0);
            for row in 0..18 {
                let w = (row * 2 / 3).min(11);
                for x in 0..=w {
                    s.set(x, row, WHITE);
                }
                s.set(0, row, BLACK);
                s.set(w, row, BLACK);
            }
            s.line(7, 14, 12, 22, WHITE);
            s.line(8, 14, 13, 22, BLACK);
            s
        }
    }
}

fn double_arrow(horizontal: bool, vertical: bool) -> CursorSprite {
    let mut s = CursorSprite::blank(24, 24, 12, 12);
    if horizontal {
        s.line(2, 12, 21, 12, WHITE);
        s.line(2, 12, 7, 7, ACCENT);
        s.line(2, 12, 7, 17, ACCENT);
        s.line(21, 12, 16, 7, ACCENT);
        s.line(21, 12, 16, 17, ACCENT);
    }
    if vertical {
        s.line(12, 2, 12, 21, WHITE);
        s.line(12, 2, 7, 7, ACCENT);
        s.line(12, 2, 17, 7, ACCENT);
        s.line(12, 21, 7, 16, ACCENT);
        s.line(12, 21, 17, 16, ACCENT);
    }
    s.rect(11, 11, 2, 2, BLACK);
    s
}

fn double_arrow_diag(nwse: bool) -> CursorSprite {
    let mut s = CursorSprite::blank(24, 24, 12, 12);
    if nwse {
        s.line(3, 3, 20, 20, WHITE);
        s.line(3, 3, 10, 3, ACCENT);
        s.line(3, 3, 3, 10, ACCENT);
        s.line(20, 20, 13, 20, ACCENT);
        s.line(20, 20, 20, 13, ACCENT);
    } else {
        s.line(20, 3, 3, 20, WHITE);
        s.line(20, 3, 13, 3, ACCENT);
        s.line(20, 3, 20, 10, ACCENT);
        s.line(3, 20, 10, 20, ACCENT);
        s.line(3, 20, 3, 13, ACCENT);
    }
    s.rect(11, 11, 2, 2, BLACK);
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ppm_round_trip_and_rejects() {
        let mut rgba = vec![0u8; 16 * 16 * 4];
        for (i, px) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            px.copy_from_slice(&[i as u8, 20, 30, 255]);
        }
        let frame = FrameBuffer::new(16, 16, 7, "default", 1, 2, rgba).unwrap();
        let back = FrameBuffer::from_ppm(&frame.to_ppm(), 7, "default", 1, 2).unwrap();
        assert_eq!(frame.rgba, back.rgba);
        assert!(FrameBuffer::from_ppm(b"P3\n16 16\n255\n", 0, "default", 0, 0).is_err());
        assert!(FrameBuffer::from_ppm(b"P6\n16 16\n255\nshort", 0, "default", 0, 0).is_err());
        // Comment in header is legal PPM.
        let mut ppm = b"P6\n# hi\n16 16\n255\n".to_vec();
        ppm.extend(std::iter::repeat_n(9u8, 16 * 16 * 3));
        assert!(FrameBuffer::from_ppm(&ppm, 0, "default", 0, 0).is_ok());
    }

    #[test]
    fn cursor_composites_and_clips() {
        let rgba = [46, 46, 46, 255].repeat(64 * 64);
        let mut frame = FrameBuffer::new(64, 64, 1, "default", 10, 10, rgba).unwrap();
        frame.composite_cursor();
        // Arrow interior is white, far corner untouched.
        assert_eq!(frame.pixel(11, 15), WHITE);
        assert_eq!(frame.pixel(63, 63), [46, 46, 46, 255]);

        // Every named cursor paints something distinct; unknown
        // falls back to default; edge positions clip, not panic.
        for name in [
            "default",
            "pointer",
            "text",
            "move",
            "ew-resize",
            "ns-resize",
            "nwse-resize",
            "nesw-resize",
            "bogus",
        ] {
            let sprite = cursor_sprite(name);
            assert!(
                sprite.rgba.as_chunks::<4>().0.iter().any(|px| px[3] == 255),
                "{name} sprite is empty"
            );
            let rgba = [0, 0, 0, 255].repeat(32 * 32);
            let mut frame = FrameBuffer::new(32, 32, 1, name, 0, 0, rgba).unwrap();
            frame.composite_cursor();
            let rgba = [0, 0, 0, 255].repeat(32 * 32);
            let mut frame = FrameBuffer::new(32, 32, 1, name, 31, 31, rgba).unwrap();
            frame.composite_cursor();
        }
        assert_eq!(cursor_sprite("bogus").rgba, cursor_sprite("default").rgba);
    }

    #[test]
    fn rgba_to_xrgb_honors_pitch() {
        let src = [10, 20, 30, 255, 40, 50, 60, 255, 0, 0, 0, 0];
        let mut dst = [0xFFu8; 24];
        copy_rgba_to_xrgb(&src, 2, 1, 8, &mut dst, 12);
        assert_eq!(&dst[0..4], &[30, 20, 10, 0]);
        assert_eq!(&dst[4..8], &[60, 50, 40, 0]);
        assert_eq!(&dst[8..12], &[0xFF; 4]);
    }
}
