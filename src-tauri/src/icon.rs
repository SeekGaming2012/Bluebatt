//! Draws the 32x32 RGBA tray icon: a coloured square with the battery % in a 3x5 pixel font.

use crate::battery::Kind;

pub const SIZE: usize = 32;

/// Small pictograms drawn above the number, one string per row ('#' = white).
fn glyph(kind: Kind) -> &'static [&'static str] {
    match kind {
        Kind::Keyboard => &[
            "##############",
            "#.#.#.#.#.#..#",
            "#............#",
            "#.#.#.#.#.#..#",
            "#............#",
            "#..########..#",
            "##############",
        ],
        Kind::Mouse => &[
            ".######.", "#..##..#", "#..##..#", "#......#", "#......#", "#......#", "#......#",
            ".######.",
        ],
        Kind::Headset => &[
            "..########..",
            ".#........#.",
            "#..........#",
            "#..........#",
            "###......###",
            "###......###",
            "###......###",
            ".##......##.",
        ],
    }
}

/// 3x5 glyphs, one row per entry, bit 2 = leftmost pixel. Index 10 is "?".
const FONT: [[u8; 5]; 11] = [
    [0b111, 0b101, 0b101, 0b101, 0b111], // 0
    [0b010, 0b110, 0b010, 0b010, 0b111], // 1
    [0b111, 0b001, 0b111, 0b100, 0b111], // 2
    [0b111, 0b001, 0b111, 0b001, 0b111], // 3
    [0b101, 0b101, 0b111, 0b001, 0b001], // 4
    [0b111, 0b100, 0b111, 0b001, 0b111], // 5
    [0b111, 0b100, 0b111, 0b101, 0b111], // 6
    [0b111, 0b001, 0b001, 0b001, 0b001], // 7
    [0b111, 0b101, 0b111, 0b101, 0b111], // 8
    [0b111, 0b101, 0b111, 0b001, 0b111], // 9
    [0b111, 0b001, 0b011, 0b000, 0b010], // ?
];

fn color(percent: Option<u8>) -> [u8; 4] {
    match percent {
        Some(p) if p > 40 => [46, 160, 67, 255],
        Some(p) if p > 20 => [230, 140, 20, 255],
        Some(_) => [210, 40, 40, 255],
        None => [128, 128, 128, 255],
    }
}

/// Returns SIZE*SIZE*4 RGBA bytes. `None` draws a grey "?". A `kind` shrinks the number
/// and puts a pictogram above it.
pub fn render(percent: Option<u8>, kind: Option<Kind>) -> Vec<u8> {
    let bg = color(percent);
    let mut px: Vec<u8> = bg.repeat(SIZE * SIZE);
    let glyphs: Vec<usize> = match percent {
        Some(p) => p
            .min(100)
            .to_string()
            .bytes()
            .map(|b| (b - b'0') as usize)
            .collect(),
        None => vec![10],
    };
    let n = glyphs.len();
    let scale = ((SIZE - 2) / (4 * n - 1)).min(if kind.is_some() { 3 } else { 6 });
    let (w, h) = ((4 * n - 1) * scale, 5 * scale);
    let x0 = (SIZE - w) / 2;
    let y0 = if kind.is_some() {
        SIZE - h - 2
    } else {
        (SIZE - h) / 2
    };
    if let Some(k) = kind {
        let rows = glyph(k);
        let gx = (SIZE - rows[0].len()) / 2;
        let gy = 2 + (y0 - 2 - rows.len()) / 2;
        for (r, row) in rows.iter().enumerate() {
            for (c, ch) in row.bytes().enumerate() {
                if ch == b'#' {
                    let o = ((gy + r) * SIZE + gx + c) * 4;
                    px[o..o + 4].copy_from_slice(&[255, 255, 255, 255]);
                }
            }
        }
    }
    for (i, &g) in glyphs.iter().enumerate() {
        for (row, bits) in FONT[g].iter().enumerate() {
            for col in 0..3 {
                if bits >> (2 - col) & 1 == 1 {
                    for dy in 0..scale {
                        for dx in 0..scale {
                            let x = x0 + (i * 4 + col) * scale + dx;
                            let y = y0 + row * scale + dy;
                            let o = (y * SIZE + x) * 4;
                            px[o..o + 4].copy_from_slice(&[255, 255, 255, 255]);
                        }
                    }
                }
            }
        }
    }
    px
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_all_widths_in_bounds() {
        for p in [
            None,
            Some(0),
            Some(7),
            Some(20),
            Some(21),
            Some(40),
            Some(41),
            Some(99),
            Some(100),
        ] {
            assert_eq!(render(p, None).len(), SIZE * SIZE * 4);
        }
        assert_eq!(&render(Some(20), None)[..4], &[210, 40, 40, 255]);
        assert_eq!(&render(Some(21), None)[..4], &[230, 140, 20, 255]);
        assert_eq!(&render(Some(41), None)[..4], &[46, 160, 67, 255]);
    }

    #[test]
    fn pictograms_fit_above_the_number() {
        for k in [Kind::Keyboard, Kind::Mouse, Kind::Headset] {
            for p in [None, Some(5), Some(90), Some(100)] {
                let (plain, with) = (render(p, None), render(p, Some(k)));
                assert_eq!(with.len(), SIZE * SIZE * 4);
                assert_ne!(plain, with);
            }
        }
    }
}
