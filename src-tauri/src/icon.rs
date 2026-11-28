//! Draws the 32x32 RGBA tray icon: a coloured square with the battery % in a 3x5 pixel font,
//! optionally under a small device pictogram.

use crate::battery::Kind;

pub const SIZE: usize = 32;

/// Pictograms drawn in the top half, one string per row ('#' = white). All are 5 rows tall.
/// With a pictogram the layout is a 16x16 logical grid drawn at 2x, so it also survives
/// being scaled down to 16x16.
fn glyph(kind: Kind) -> &'static [&'static str] {
    match kind {
        Kind::Keyboard => &[
            "#.#.#.#.#.#",
            "...........",
            ".#.#.#.#.#.",
            "...........",
            "..#######..",
        ],
        Kind::Mouse => &["##.##", "#...#", "#...#", "#...#", ".###."],
        Kind::Headset => &[".#####.", "#.....#", "#.....#", "##...##", "##...##"],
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

fn fill(px: &mut [u8], x: usize, y: usize, scale: usize) {
    for dy in 0..scale {
        for dx in 0..scale {
            let o = ((y + dy) * SIZE + x + dx) * 4;
            px[o..o + 4].copy_from_slice(&[255, 255, 255, 255]);
        }
    }
}

/// Returns SIZE*SIZE*4 RGBA bytes. `None` draws a grey "?". With a `kind` the top half holds
/// a pictogram and the bottom half the number; without one the number fills the square.
pub fn render(percent: Option<u8>, kind: Option<Kind>) -> Vec<u8> {
    let mut px: Vec<u8> = color(percent).repeat(SIZE * SIZE);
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
    // With a pictogram, 1 logical px of the 16x16 grid = `u` real px: pictogram on rows 2..7,
    // number on rows 9..14, so a 2x downscale keeps whole pixels.
    let u = SIZE / 16;
    let scale = if kind.is_some() {
        u
    } else {
        ((SIZE - 2) / (4 * n - 1)).min(6)
    };
    let (w, h) = ((4 * n - 1) * scale, 5 * scale);
    // Centre on whole logical pixels (round the margin down) so a 2x downscale stays sharp.
    let x0 = if kind.is_some() {
        (16 - (4 * n - 1)) / 2 * u
    } else {
        ((SIZE - w) / 2) & !1
    };
    let y0 = if kind.is_some() {
        9 * u
    } else {
        ((SIZE - h) / 2) & !1
    };
    if let Some(k) = kind {
        let rows = glyph(k);
        let gx = (16 - rows[0].len()) / 2 * u;
        for (r, row) in rows.iter().enumerate() {
            for (c, ch) in row.bytes().enumerate() {
                if ch == b'#' {
                    fill(&mut px, gx + c * u, (2 + r) * u, u);
                }
            }
        }
    }
    for (i, &g) in glyphs.iter().enumerate() {
        for (row, bits) in FONT[g].iter().enumerate() {
            for col in 0..3 {
                if bits >> (2 - col) & 1 == 1 {
                    fill(&mut px, x0 + (i * 4 + col) * scale, y0 + row * scale, scale);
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
