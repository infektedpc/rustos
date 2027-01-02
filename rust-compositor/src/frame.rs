//! The frame: what the compositor puts on the screen.
//!
//! A frame is a background color plus a list of solid rectangles,
//! in paint order (later rects paint over earlier ones). The first
//! frame is Pluto's palette: dark grey base `#2E2E2E`, a loading
//! blue `#3E88FF` top bar, a glow-trail `#A1C0EB` stripe under it,
//! and a text-highlight purple `#CF7DFF` square in the middle.
//!
//! Both backends render the same `Frame`: the real backend feeds
//! it to a wgpu shader, the mock backend rasterizes it on the CPU
//! ([`Frame::rasterize`]) so the pattern is testable without a GPU.

/// An opaque RGB color (alpha is always 255 on the wire).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Color {
    /// `0xRRGGBB` (e.g. `0x2E_2E_2E`).
    pub const fn rgb(hex: u32) -> Self {
        Self {
            r: ((hex >> 16) & 0xFF) as u8,
            g: ((hex >> 8) & 0xFF) as u8,
            b: (hex & 0xFF) as u8,
        }
    }

    /// As `[r, g, b, 255]` floats in 0.0..=1.0 (wgpu clear colors
    /// and the shader uniform use this form).
    pub fn as_f32(&self) -> [f32; 4] {
        [
            self.r as f32 / 255.0,
            self.g as f32 / 255.0,
            self.b as f32 / 255.0,
            1.0,
        ]
    }
}

/// Pluto's palette, per the project palette decision of 2026-11-30.
pub mod palette {
    use super::Color;

    /// Dark grey base.
    pub const BASE: Color = Color::rgb(0x2E_2E_2E);
    /// Accent + loading glow blue.
    pub const ACCENT: Color = Color::rgb(0x3E_88_FF);
    /// Glow trail light blue.
    pub const GLOW_TRAIL: Color = Color::rgb(0xA1_C0_EB);
    /// Text highlight purple.
    pub const HIGHLIGHT: Color = Color::rgb(0xCF_7D_FF);
}

/// A solid rectangle in frame pixels (origin top-left).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub color: Color,
}

/// A client window's pixels, pasted into the frame at (x, y).
/// `pixels` is RGBA, row-major, `w * h * 4` bytes — the content of
/// a Wayland shm buffer after format conversion (see `wayland`).
/// Images paint over rects (a window covers the desktop chrome
/// under it) and over earlier images (later windows stack on
/// top).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub pixels: Vec<u8>,
}

/// One frame: a background plus rectangles in paint order, plus
/// client window images pasted on top.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub background: Color,
    pub rects: Vec<Rect>,
    pub images: Vec<Image>,
}

impl Frame {
    /// Rasterize to RGBA bytes, row-major, `width * height * 4`
    /// bytes. Rects are clipped to the frame bounds; a rect
    /// entirely outside the frame paints nothing. Images paint
    /// after the rects, clipped the same way. The mock backend
    /// uses this; the real backend's shader computes the same
    /// background + rect pixels and [`Self::blit_images_into`]
    /// pastes the images into the readback buffer before scanout.
    pub fn rasterize(&self, width: u32, height: u32) -> Vec<u8> {
        let mut px = vec![0u8; (width as usize) * (height as usize) * 4];
        self.rasterize_into(&mut px, width, height);
        px
    }

    /// Rasterize into an existing RGBA buffer, row-major. The
    /// buffer must hold at least `width * height * 4` bytes; only
    /// that many are written. The software backend reuses one
    /// buffer across frames instead of allocating per present.
    pub fn rasterize_into(&self, px: &mut [u8], width: u32, height: u32) {
        let len = (width as usize) * (height as usize) * 4;
        assert!(px.len() >= len, "rasterize_into buffer too small");
        let px = &mut px[..len];
        for chunk in px.as_chunks_mut::<4>().0 {
            chunk[0] = self.background.r;
            chunk[1] = self.background.g;
            chunk[2] = self.background.b;
            chunk[3] = 255;
        }
        for rect in &self.rects {
            let x0 = rect.x.min(width);
            let y0 = rect.y.min(height);
            let x1 = rect.x.saturating_add(rect.w).min(width);
            let y1 = rect.y.saturating_add(rect.h).min(height);
            for y in y0..y1 {
                for x in x0..x1 {
                    let i = ((y as usize) * (width as usize) + (x as usize)) * 4;
                    px[i] = rect.color.r;
                    px[i + 1] = rect.color.g;
                    px[i + 2] = rect.color.b;
                    px[i + 3] = 255;
                }
            }
        }
        self.blit_images_into(px, width, height, (width as usize) * 4);
    }

    /// Paste the frame's images into an existing RGBA buffer of
    /// `width` x `height` with `stride` bytes per row (the stride
    /// may exceed `width * 4` — the real backend's readback buffer
    /// is padded to the wgpu copy alignment). Images are clipped
    /// to the buffer bounds; a short or missing pixel row is
    /// skipped, never read past the end. This is the same paint
    /// [`Self::rasterize`] does, split out so the real backend can
    /// paste window content over the shader's output.
    pub fn blit_images_into(&self, px: &mut [u8], width: u32, height: u32, stride: usize) {
        for image in &self.images {
            let x0 = image.x.min(width);
            let y0 = image.y.min(height);
            let x1 = image.x.saturating_add(image.w).min(width);
            let y1 = image.y.saturating_add(image.h).min(height);
            for y in y0..y1 {
                for x in x0..x1 {
                    let sx = (x - image.x) as usize;
                    let sy = (y - image.y) as usize;
                    let src = (sy * image.w as usize + sx) * 4;
                    if src + 4 > image.pixels.len() {
                        continue;
                    }
                    let dst = (y as usize) * stride + (x as usize) * 4;
                    if dst + 4 > px.len() {
                        continue;
                    }
                    px[dst..dst + 4].copy_from_slice(&image.pixels[src..src + 4]);
                }
            }
        }
    }
}

/// The first frame: Pluto's palette, sized for the mode. The bar
/// and stripe scale with the height; the square is a quarter of
/// the height, centered.
pub fn first_frame(width: u32, height: u32) -> Frame {
    let bar_h = (height / 16).max(8);
    let stripe_h = (height / 64).max(2);
    let sq = (height / 4).max(16);
    Frame {
        background: palette::BASE,
        rects: vec![
            Rect {
                x: 0,
                y: 0,
                w: width,
                h: bar_h,
                color: palette::ACCENT,
            },
            Rect {
                x: 0,
                y: bar_h,
                w: width,
                h: stripe_h,
                color: palette::GLOW_TRAIL,
            },
            Rect {
                x: width.saturating_sub(sq) / 2,
                y: height.saturating_sub(sq) / 2,
                w: sq,
                h: sq,
                color: palette::HIGHLIGHT,
            },
        ],
        images: vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn px_at(px: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
        let i = ((y as usize) * (width as usize) + (x as usize)) * 4;
        [px[i], px[i + 1], px[i + 2], px[i + 3]]
    }

    #[test]
    fn rasterize_solid_background() {
        let f = Frame {
            background: Color::rgb(0x2E_2E_2E),
            rects: vec![],
            images: vec![],
        };
        let px = f.rasterize(4, 2);
        assert_eq!(px.len(), 4 * 2 * 4);
        assert_eq!(px_at(&px, 4, 0, 0), [0x2E, 0x2E, 0x2E, 255]);
        assert_eq!(px_at(&px, 4, 3, 1), [0x2E, 0x2E, 0x2E, 255]);
    }

    #[test]
    fn rasterize_rect_over_background_and_clipped() {
        let f = Frame {
            background: Color::rgb(0x00_00_00),
            rects: vec![
                Rect {
                    x: 1,
                    y: 0,
                    w: 2,
                    h: 2,
                    color: Color::rgb(0x3E_88_FF),
                },
                // Entirely outside: paints nothing, never panics.
                Rect {
                    x: 10,
                    y: 10,
                    w: 5,
                    h: 5,
                    color: Color::rgb(0xFF_00_00),
                },
            ],
            images: vec![],
        };
        let px = f.rasterize(4, 2);
        assert_eq!(px_at(&px, 4, 0, 0), [0x00, 0x00, 0x00, 255]);
        assert_eq!(px_at(&px, 4, 1, 0), [0x3E, 0x88, 0xFF, 255]);
        assert_eq!(px_at(&px, 4, 2, 1), [0x3E, 0x88, 0xFF, 255]);
        assert_eq!(px_at(&px, 4, 3, 1), [0x00, 0x00, 0x00, 255]);
    }

    #[test]
    fn rasterize_image_over_rect_and_clipped() {
        // A 2x2 red image at (1, 0) over a black frame with a blue
        // rect at (0, 0, 2x2): the image wins where they overlap,
        // the rect shows where it doesn't, and the part of the
        // image outside the frame never paints.
        let red = [0xFF, 0x00, 0x00, 0xFF];
        let mut pixels = Vec::new();
        for _ in 0..4 {
            pixels.extend_from_slice(&red);
        }
        let f = Frame {
            background: Color::rgb(0x00_00_00),
            rects: vec![Rect {
                x: 0,
                y: 0,
                w: 2,
                h: 2,
                color: Color::rgb(0x3E_88_FF),
            }],
            images: vec![
                Image {
                    x: 1,
                    y: 0,
                    w: 2,
                    h: 2,
                    pixels,
                },
                // Entirely outside: paints nothing, never panics.
                Image {
                    x: 10,
                    y: 10,
                    w: 2,
                    h: 2,
                    pixels: vec![0xFF; 16],
                },
            ],
        };
        let px = f.rasterize(4, 2);
        assert_eq!(px_at(&px, 4, 0, 0), [0x3E, 0x88, 0xFF, 255]);
        assert_eq!(px_at(&px, 4, 1, 0), [0xFF, 0x00, 0x00, 255]);
        assert_eq!(px_at(&px, 4, 2, 1), [0xFF, 0x00, 0x00, 255]);
        assert_eq!(px_at(&px, 4, 3, 1), [0x00, 0x00, 0x00, 255]);
    }

    #[test]
    fn rasterize_into_matches_rasterize_and_repaints() {
        let f = Frame {
            background: Color::rgb(0x00_00_00),
            rects: vec![Rect {
                x: 1,
                y: 0,
                w: 2,
                h: 2,
                color: Color::rgb(0x3E_88_FF),
            }],
            images: vec![],
        };
        let want = f.rasterize(4, 2);
        // Same pixels into a reused buffer.
        let mut buf = vec![0u8; 4 * 2 * 4];
        f.rasterize_into(&mut buf, 4, 2);
        assert_eq!(buf, want);
        // Repaint over garbage: no stale pixels survive.
        buf.fill(0xAA);
        f.rasterize_into(&mut buf, 4, 2);
        assert_eq!(buf, want);
    }

    #[test]
    fn blit_images_into_strided_buffer() {
        // The real backend's readback rows are padded to the wgpu
        // copy alignment; the blit must honor the stride instead
        // of assuming width * 4.
        let green = [0x00, 0xFF, 0x00, 0xFF];
        let mut pixels = Vec::new();
        for _ in 0..4 {
            pixels.extend_from_slice(&green);
        }
        let f = Frame {
            background: Color::rgb(0x00_00_00),
            rects: vec![],
            images: vec![Image {
                x: 1,
                y: 1,
                w: 2,
                h: 2,
                pixels,
            }],
        };
        let stride = 4 * 4; // 2 pixels of content, 2 of padding
        let mut px = vec![0u8; stride * 2];
        f.blit_images_into(&mut px, 2, 2, stride);
        // Row 0 untouched; row 1 has the green pixels at x=1.
        assert_eq!(&px[0..4], &[0, 0, 0, 0]);
        assert_eq!(&px[stride..stride + 4], &[0, 0, 0, 0]);
        assert_eq!(&px[stride + 4..stride + 8], green);
        assert_eq!(&px[stride + 8..stride + 12], &[0, 0, 0, 0]);
    }

    #[test]
    fn first_frame_uses_pluto_colors() {
        let f = first_frame(1024, 768);
        assert_eq!(f.background, palette::BASE);
        assert_eq!(f.rects[0].color, palette::ACCENT);
        assert_eq!(f.rects[1].color, palette::GLOW_TRAIL);
        assert_eq!(f.rects[2].color, palette::HIGHLIGHT);
        // The bar spans the full width, the square is centered.
        assert_eq!((f.rects[0].x, f.rects[0].w), (0, 1024));
        let sq = f.rects[2];
        assert_eq!(sq.x + sq.w / 2, 512);
        assert_eq!(sq.y + sq.h / 2, 384);
        let px = f.rasterize(1024, 768);
        assert_eq!(px_at(&px, 1024, 0, 0), [0x3E, 0x88, 0xFF, 255]);
        assert_eq!(px_at(&px, 1024, 512, 384), [0xCF, 0x7D, 0xFF, 255]);
        assert_eq!(px_at(&px, 1024, 1023, 767), [0x2E, 0x2E, 0x2E, 255]);
    }
}
