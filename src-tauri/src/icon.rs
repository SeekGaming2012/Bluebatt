//! Draws the 32x32 RGBA tray icon: a coloured square with the battery % in a 3x5 pixel font.

pub const SIZE: usize = 32;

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

/// Returns SIZE*SIZE*4 RGBA bytes. `None` draws a grey "?".
pub fn render(percent: Option<u8>) -> Vec<u8> {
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
    let scale = ((SIZE - 2) / (4 * n - 1)).min(6);
    let (w, h) = ((4 * n - 1) * scale, 5 * scale);
    let (x0, y0) = ((SIZE - w) / 2, (SIZE - h) / 2);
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
            assert_eq!(render(p).len(), SIZE * SIZE * 4);
        }
        assert_eq!(&render(Some(20))[..4], &[210, 40, 40, 255]);
        assert_eq!(&render(Some(21))[..4], &[230, 140, 20, 255]);
        assert_eq!(&render(Some(41))[..4], &[46, 160, 67, 255]);
    }
}
