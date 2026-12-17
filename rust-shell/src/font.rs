//! A built-in 5x7 bitmap font for the launcher.
//!
//! Deliberately small and dependency-free: no font files to ship
//! in the initramfs, no text-shaping stack, and every glyph is
//! pixel-testable. Each glyph is 7 rows of 5 bits (bit 4 is the
//! leftmost column). Lowercase letters are real glyphs, not
//! folded to uppercase: they sit on the x-height (rows 2-5),
//! ascenders (`b d f h k l t`) reach row 0, and descenders
//! (`g j p q y`) reach row 6, so "seat-manager" renders as
//! "seat-manager" and "hello" as "hello". A real font
//! (cosmic-text is cached in this workspace) is still a later
//! piece if the launcher ever needs non-ASCII text.
//!
//! Covered: `A-Z`, `a-z`, `0-9`, space, and `- _ . : / ( ) + = , ' " ! ?
//! * # < > & % @`. Anything else renders blank (5 columns of
//! background), never a crash and never a tofu box.

/// One glyph: 7 rows, 5 bits each (bit 4 = leftmost column).
pub type Glyph = [u8; 7];

/// The glyph for `c`, or all-blank when the character is not in
/// the font. Lowercase letters have their own x-height glyphs
/// (see the module docs); they are never folded to uppercase.
pub fn glyph(c: char) -> Glyph {
    match c {
        // Lowercase: x-height rows 2-5, ascenders to row 0,
        // descenders to row 6.
        'a' => [
            0b00000, 0b00000, 0b01110, 0b00001, 0b01111, 0b10001, 0b01111,
        ],
        'b' => [
            0b10000, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b11110,
        ],
        'c' => [
            0b00000, 0b00000, 0b01110, 0b10000, 0b10000, 0b10001, 0b01110,
        ],
        'd' => [
            0b00001, 0b00001, 0b01111, 0b10001, 0b10001, 0b10001, 0b01111,
        ],
        'e' => [
            0b00000, 0b00000, 0b01110, 0b10001, 0b11111, 0b10000, 0b01110,
        ],
        'f' => [
            0b00110, 0b01000, 0b01110, 0b01000, 0b01000, 0b01000, 0b01000,
        ],
        'g' => [
            0b00000, 0b00000, 0b01110, 0b10001, 0b10001, 0b01111, 0b00001,
        ],
        'h' => [
            0b10000, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b10001,
        ],
        'i' => [
            0b00100, 0b00000, 0b01100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        'j' => [
            0b00010, 0b00000, 0b00010, 0b00010, 0b00010, 0b10010, 0b01100,
        ],
        'k' => [
            0b10000, 0b10000, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010,
        ],
        'l' => [
            0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        'm' => [
            0b00000, 0b00000, 0b11010, 0b10101, 0b10101, 0b10101, 0b10101,
        ],
        'n' => [
            0b00000, 0b00000, 0b11110, 0b10001, 0b10001, 0b10001, 0b10001,
        ],
        'o' => [
            0b00000, 0b00000, 0b01110, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        'p' => [
            0b00000, 0b00000, 0b11110, 0b10001, 0b10001, 0b11110, 0b10000,
        ],
        'q' => [
            0b00000, 0b00000, 0b01111, 0b10001, 0b10001, 0b01111, 0b00001,
        ],
        'r' => [
            0b00000, 0b00000, 0b10110, 0b11001, 0b10000, 0b10000, 0b10000,
        ],
        's' => [
            0b00000, 0b00000, 0b01111, 0b10000, 0b01110, 0b00001, 0b11110,
        ],
        't' => [
            0b00100, 0b00100, 0b01110, 0b00100, 0b00100, 0b00100, 0b01100,
        ],
        'u' => [
            0b00000, 0b00000, 0b10001, 0b10001, 0b10001, 0b10011, 0b01110,
        ],
        'v' => [
            0b00000, 0b00000, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100,
        ],
        'w' => [
            0b00000, 0b00000, 0b10001, 0b10001, 0b10101, 0b10101, 0b01010,
        ],
        'x' => [
            0b00000, 0b00000, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001,
        ],
        'y' => [
            0b00000, 0b00000, 0b10001, 0b10001, 0b01111, 0b00001, 0b01110,
        ],
        'z' => [
            0b00000, 0b00000, 0b11111, 0b00010, 0b00100, 0b01000, 0b11111,
        ],
        'A' => [
            0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b01110,
        ],
        'B' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110,
        ],
        'C' => [
            0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110,
        ],
        'D' => [
            0b11110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b11110,
        ],
        'E' => [
            0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111,
        ],
        'F' => [
            0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000,
        ],
        'G' => [
            0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01111,
        ],
        'H' => [
            0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
        ],
        'I' => [
            0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        'J' => [
            0b00111, 0b00010, 0b00010, 0b00010, 0b00010, 0b10010, 0b01100,
        ],
        'K' => [
            0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001,
        ],
        'L' => [
            0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111,
        ],
        'M' => [
            0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001,
        ],
        'N' => [
            0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001,
        ],
        'O' => [
            0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        'P' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000,
        ],
        'Q' => [
            0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101,
        ],
        'R' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001,
        ],
        'S' => [
            0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        'T' => [
            0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100,
        ],
        'U' => [
            0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        'V' => [
            0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100,
        ],
        'W' => [
            0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001,
        ],
        'X' => [
            0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001,
        ],
        'Y' => [
            0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100,
        ],
        'Z' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111,
        ],
        '0' => [
            0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110,
        ],
        '1' => [
            0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        '2' => [
            0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111,
        ],
        '3' => [
            0b11111, 0b00010, 0b00100, 0b00010, 0b00001, 0b10001, 0b01110,
        ],
        '4' => [
            0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010,
        ],
        '5' => [
            0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110,
        ],
        '6' => [
            0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110,
        ],
        '7' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000,
        ],
        '8' => [
            0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110,
        ],
        '9' => [
            0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100,
        ],
        ' ' => [0; 7],
        '-' => [0, 0, 0, 0b01110, 0, 0, 0],
        '_' => [0, 0, 0, 0, 0, 0, 0b11111],
        '.' => [0, 0, 0, 0, 0, 0b01100, 0b01100],
        ':' => [0, 0b01100, 0b01100, 0, 0b01100, 0b01100, 0],
        '/' => [
            0b00001, 0b00010, 0b00010, 0b00100, 0b01000, 0b01000, 0b10000,
        ],
        '(' => [
            0b00010, 0b00100, 0b01000, 0b01000, 0b01000, 0b00100, 0b00010,
        ],
        ')' => [
            0b01000, 0b00100, 0b00010, 0b00010, 0b00010, 0b00100, 0b01000,
        ],
        '+' => [0, 0b00100, 0b00100, 0b11111, 0b00100, 0b00100, 0],
        '=' => [0, 0, 0b11111, 0, 0b11111, 0, 0],
        ',' => [0, 0, 0, 0, 0b01100, 0b00100, 0b01000],
        '\'' => [0b00100, 0b00100, 0b01000, 0, 0, 0, 0],
        '"' => [0b01010, 0b01010, 0, 0, 0, 0, 0],
        '!' => [0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0, 0b00100],
        '?' => [0b01110, 0b10001, 0b00001, 0b00110, 0b00100, 0, 0b00100],
        '*' => [0, 0b10101, 0b01110, 0b11111, 0b01110, 0b10101, 0],
        '#' => [
            0b01010, 0b01010, 0b11111, 0b01010, 0b11111, 0b01010, 0b01010,
        ],
        '<' => [
            0b00010, 0b00100, 0b01000, 0b10000, 0b01000, 0b00100, 0b00010,
        ],
        '>' => [
            0b01000, 0b00100, 0b00010, 0b00001, 0b00010, 0b00100, 0b01000,
        ],
        '&' => [
            0b01100, 0b10010, 0b10100, 0b01000, 0b10101, 0b10010, 0b01101,
        ],
        '%' => [
            0b11001, 0b11010, 0b00010, 0b00100, 0b01000, 0b01011, 0b10011,
        ],
        '@' => [
            0b01110, 0b10001, 0b10111, 0b10101, 0b10110, 0b10000, 0b01110,
        ],
        _ => [0; 7],
    }
}

/// Pixel width of one character at scale 1 (5 px glyph + 1 px
/// spacing).
pub const CHAR_WIDTH: i32 = 6;

/// Pixel height of one character at scale 1.
pub const CHAR_HEIGHT: i32 = 7;

/// Width in pixels of `text` at the given scale.
pub fn text_width(text: &str, scale: i32) -> i32 {
    let n = text.chars().count() as i32;
    if n == 0 {
        0
    } else {
        (n * CHAR_WIDTH - 1) * scale
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glyph_a_has_the_expected_rows() {
        // 'A': 01110 / 10001 / 10001 / 11111 / 10001 / 10001 / 01110
        let g = glyph('A');
        assert_eq!(g[0], 0b01110);
        assert_eq!(g[3], 0b11111);
        assert_eq!(g[6], 0b01110);
        // Lowercase 'a' is its own x-height glyph, not a fold
        // to uppercase: rows 0-1 blank, row 2 is 01110.
        let lower = glyph('a');
        assert_ne!(lower, g);
        assert_eq!(lower[0], 0);
        assert_eq!(lower[1], 0);
        assert_eq!(lower[2], 0b01110);
        assert_eq!(lower[4], 0b01111);
    }

    #[test]
    fn lowercase_glyphs_are_x_height_with_ascenders_and_descenders() {
        // x-height letters: rows 0-1 blank, row 2 set.
        for c in "acemnorsuvwxyz".chars() {
            let g = glyph(c);
            assert_eq!(g[0], 0, "lowercase '{c}' row 0 should be blank");
            assert_eq!(g[1], 0, "lowercase '{c}' row 1 should be blank");
            assert!(g[2] != 0, "lowercase '{c}' row 2 should be set");
            assert_ne!(
                g,
                glyph(c.to_ascii_uppercase()),
                "lowercase '{c}' must differ from uppercase"
            );
        }
        // Ascenders reach row 0.
        for c in "bdfhklt".chars() {
            assert_ne!(glyph(c)[0], 0, "ascender '{c}' row 0 should be set");
        }
        // Descenders reach row 6 (and sit below the x-height).
        for c in "gpqy".chars() {
            let g = glyph(c);
            assert_ne!(g[6], 0, "descender '{c}' row 6 should be set");
            assert_eq!(g[0], 0, "descender '{c}' row 0 should be blank");
        }
        // 'j' is a descender too, but its dot is on row 0.
        assert_ne!(glyph('j')[6], 0, "descender 'j' row 6 should be set");
        // 'i' and 'j' have a dot on row 0.
        assert_eq!(glyph('i')[0], 0b00100);
        assert_eq!(glyph('j')[0], 0b00010);
        // 'g'/'q' differ from 'a'/'o' only by their descender tail.
        assert_ne!(glyph('g'), glyph('a'));
        assert_ne!(glyph('q'), glyph('o'));
    }

    #[test]
    fn every_covered_char_is_nonblank_except_space() {
        for c in
            "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_./()+=\", '! ?*#<> &%@"
                .chars()
        {
            if c == ' ' {
                assert_eq!(glyph(c), [0; 7]);
            } else {
                assert!(glyph(c).iter().any(|row| *row != 0), "glyph '{c}' is blank");
            }
        }
        // Unknown characters render blank, never a tofu box.
        assert_eq!(glyph('é'), [0; 7]);
        assert_eq!(glyph('~'), [0; 7]);
    }

    #[test]
    fn text_width_counts_spacing() {
        assert_eq!(text_width("", 2), 0);
        assert_eq!(text_width("A", 1), 5);
        assert_eq!(text_width("AB", 1), 11);
        assert_eq!(text_width("AB", 2), 22);
    }
}
