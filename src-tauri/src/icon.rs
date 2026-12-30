//! Draws the 32x32 RGBA tray icon on a transparent background as a copy of Windows 11's own
//! battery icon: a rounded outline with a nub on the right and, inside it after a small gap, a
//! rounded bar filled up to the percentage. Green above 60%, yellow
//! at 15-60%, red below 15%. Above it a top
//! row with a keyboard, mouse, headset or gamepad pictogram (when the type is known) on the left and the
//! percentage on the right, so several icons can be told apart. Outline, pictogram and number are
//! white, or black on a light taskbar.

use crate::battery::Kind;

pub const SIZE: usize = 32;

const WHITE: [u8; 3] = [255, 255, 255];
const BLACK: [u8; 3] = [0, 0, 0];
const GREEN: [u8; 3] = [76, 194, 80];
const YELLOW: [u8; 3] = [255, 196, 0];
const RED: [u8; 3] = [232, 52, 52];
/// Below this the fill turns red; main.rs also uses it for the low-battery notification.
pub const LOW: u8 = 15;

type Rect = (f32, f32, f32, f32);

/// Shapes for the plain (vertically centred) layout; with a pictogram they move down `SHIFT` px.
/// Body outline: outer box (inclusive pixel bounds), corner radius and stroke width.
const BODY: Rect = (2.0, 9.0, 27.0, 22.0);
const BODY_R: f32 = 4.0;
const STROKE: f32 = 2.0;
/// Nub on the right, separated from the body by one pixel.
const NUB: Rect = (29.0, 13.0, 30.0, 18.0);
/// Fill area at 100%: stroke + 2 px gap inside the body.
const FILL: Rect = (6.0, 13.0, 23.0, 18.0);
const SHIFT: f32 = 7.0;

/// Pictograms, one string per row ('#' = one 2x2 block). All are 5x5 so "100" still fits
/// next to them on the 16-block-wide top row.
fn glyph(kind: Kind) -> &'static [&'static str] {
    match kind {
        Kind::Keyboard => &["#.#.#", ".....", ".#.#.", ".....", "#####"],
        Kind::Mouse => &["##.##", "#...#", "#...#", "#...#", ".###."],
        Kind::Headset => &[".###.", "#...#", "#...#", "##.##", "##.##"],
        Kind::Gamepad => &[".....", "#####", "#.#.#", "#####", "#...#"],
    }
}

/// 3x5 digits ("1" is 2 wide so "100" fits in 10 blocks).
fn digit(d: u8) -> &'static [&'static str] {
    match d {
        0 => &["###", "#.#", "#.#", "#.#", "###"],
        1 => &[".#", "##", ".#", ".#", ".#"],
        2 => &["###", "..#", "###", "#..", "###"],
        3 => &["###", "..#", "###", "..#", "###"],
        4 => &["#.#", "#.#", "###", "..#", "..#"],
        5 => &["###", "#..", "###", "..#", "###"],
        6 => &["###", "#..", "###", "#.#", "###"],
        7 => &["###", "..#", "..#", "..#", "..#"],
        8 => &["###", "#.#", "###", "#.#", "###"],
        _ => &["###", "#.#", "###", "..#", "###"],
    }
}

/// Draws a block pattern with its top-left block at (bx, by), in 2x2-pixel blocks.
fn blit(px: &mut [u8], rows: &[&str], bx: usize, by: usize, [r, g, b]: [u8; 3]) {
    for (line, row) in rows.iter().enumerate() {
        for (c, _) in row.bytes().enumerate().filter(|&(_, ch)| ch == b'#') {
            for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let (x, y) = ((bx + c) * 2 + dx, (by + line) * 2 + dy);
                let o = (y * SIZE + x) * 4;
                px[o..o + 4].copy_from_slice(&[r, g, b, 255]);
            }
        }
    }
}

fn down((x0, y0, x1, y1): Rect, dy: f32) -> Rect {
    (x0, y0 + dy, x1, y1 + dy)
}

/// Is the point inside the rounded rectangle covering pixels x0..=x1, y0..=y1?
fn in_rrect(px: f32, py: f32, (x0, y0, x1, y1): Rect, r: f32) -> bool {
    let (x1, y1) = (x1 + 1.0, y1 + 1.0);
    if px < x0 || px > x1 || py < y0 || py > y1 {
        return false;
    }
    let dx = (x0 + r - px).max(px - (x1 - r)).max(0.0);
    let dy = (y0 + r - py).max(py - (y1 - r)).max(0.0);
    dx * dx + dy * dy <= r * r
}

/// Fill colour for a battery level.
pub fn color(percent: u8) -> [u8; 3] {
    match percent {
        p if p > 60 => GREEN,
        p if p >= LOW => YELLOW,
        _ => RED,
    }
}

/// Returns SIZE*SIZE*4 RGBA bytes. A `None` percent draws an empty battery.
/// Top row: pictogram on the left, percentage on the right; battery underneath.
/// `light`: for a light taskbar.
pub fn render(percent: Option<u8>, kind: Option<Kind>, light: bool) -> Vec<u8> {
    let ink = if light { BLACK } else { WHITE };
    let top_row = kind.is_some() || percent.is_some();
    let dy = if top_row { SHIFT } else { 0.0 };
    let (body, nub) = (down(BODY, dy), down(NUB, dy));
    let inner = (
        body.0 + STROKE,
        body.1 + STROKE,
        body.2 - STROKE,
        body.3 - STROKE,
    );
    let fill_w = percent.map_or(0.0, |p| {
        ((FILL.2 - FILL.0 + 1.0) * p.min(100) as f32 / 100.0).round()
    });
    let fill = down((FILL.0, FILL.1, FILL.0 + fill_w - 1.0, FILL.3), dy);
    let fill_r = (fill_w / 2.0).min(1.5);
    let fill_color = color(percent.unwrap_or(0));

    // 4x4 supersampling per pixel for smooth corners.
    const SS: usize = 4;
    let mut px = vec![0u8; SIZE * SIZE * 4];
    for y in 0..SIZE {
        for x in 0..SIZE {
            let (mut outline, mut filled) = (0, 0);
            for sy in 0..SS {
                for sx in 0..SS {
                    let fx = x as f32 + (sx as f32 + 0.5) / SS as f32;
                    let fy = y as f32 + (sy as f32 + 0.5) / SS as f32;
                    let ring =
                        in_rrect(fx, fy, body, BODY_R) && !in_rrect(fx, fy, inner, BODY_R - STROKE);
                    if ring || in_rrect(fx, fy, nub, 1.0) {
                        outline += 1;
                    } else if fill_w > 0.0 && in_rrect(fx, fy, fill, fill_r) {
                        filled += 1;
                    }
                }
            }
            let n = outline + filled;
            if n > 0 {
                let c = if filled > outline { fill_color } else { ink };
                let o = (y * SIZE + x) * 4;
                px[o..o + 3].copy_from_slice(&c);
                px[o + 3] = (n * 255 / (SS * SS)) as u8;
            }
        }
    }

    if let Some(k) = kind {
        blit(&mut px, glyph(k), 0, 1, ink);
    }
    if let Some(p) = percent {
        let digits: Vec<&[&str]> = p
            .min(100)
            .to_string()
            .bytes()
            .map(|b| digit(b - b'0'))
            .collect();
        let width = digits.iter().map(|d| d[0].len() + 1).sum::<usize>() - 1;
        // Right-aligned with a pictogram, centred without one.
        let mut x = if kind.is_some() {
            16 - width
        } else {
            (16 - width) / 2
        };
        for d in digits {
            blit(&mut px, d, x, 1, ink);
            x += d[0].len() + 1;
        }
    }
    px
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: [u8; 4] = [255, 255, 255, 255];
    const CLEAR: [u8; 4] = [0, 0, 0, 0];

    fn pixel(px: &[u8], x: usize, y: usize) -> &[u8] {
        &px[(y * SIZE + x) * 4..][..4]
    }

    #[test]
    fn fills_to_the_percentage_in_the_right_colour() {
        for p in [
            None,
            Some(0),
            Some(7),
            Some(20),
            Some(21),
            Some(99),
            Some(100),
        ] {
            assert_eq!(render(p, None, false).len(), SIZE * SIZE * 4);
        }
        // With a number the battery sits SHIFT (7) px lower: fill rows 20..=25.
        let at = |p| render(Some(p), None, false);
        assert_eq!(pixel(&at(50), 0, 31), &CLEAR);
        assert_eq!(pixel(&at(50), 2, 22), &W); // outline
        assert_eq!(pixel(&at(50), 4, 22), &CLEAR); // gap
                                                   // Fill starts at x = 6 and ends after 18 * p% columns.
        assert_eq!(pixel(&at(50), 10, 22), &[255, 196, 0, 255]);
        assert_eq!(pixel(&at(50), 20, 22), &CLEAR);
        assert_eq!(pixel(&at(100), 20, 22), &[76, 194, 80, 255]);
        assert_eq!(pixel(&at(61), 7, 22), &[76, 194, 80, 255]);
        assert_eq!(pixel(&at(60), 7, 22), &[255, 196, 0, 255]);
        assert_eq!(pixel(&at(15), 7, 22), &[255, 196, 0, 255]);
        assert_eq!(pixel(&at(14), 7, 22), &[232, 52, 52, 255]);
        assert_eq!(pixel(&at(0), 7, 22), &CLEAR);
        // No value: empty battery, centred, no number.
        let none = render(None, None, false);
        assert_eq!(pixel(&none, 7, 15), &CLEAR);
        assert_eq!(pixel(&none, 29, 15), &W); // nub
        assert!(none[..8 * SIZE * 4].iter().all(|&b| b == 0));
    }

    /// White on a light taskbar cannot be read.
    #[test]
    fn light_taskbar_turns_white_into_black() {
        let (dark, light) = (
            render(Some(50), Some(Kind::Mouse), false),
            render(Some(50), Some(Kind::Mouse), true),
        );
        for (d, l) in dark.chunks(4).zip(light.chunks(4)) {
            let want = if d[..3] == WHITE { &BLACK } else { &d[..3] };
            assert_eq!((&l[..3], l[3]), (want, d[3]));
        }
    }

    #[test]
    fn number_sits_next_to_the_pictogram() {
        for k in [Kind::Keyboard, Kind::Mouse, Kind::Headset, Kind::Gamepad] {
            for p in [5, 30, 90, 100] {
                let px = render(Some(p), Some(k), false);
                // Pictogram in blocks 0..5, gap column at block 5 stays empty in the top row.
                assert!((2..12).all(|y| pixel(&px, 10, y) == CLEAR && pixel(&px, 11, y) == CLEAR));
                // Last digit ends at the right edge (every digit's right column has a block).
                assert!((2..12).any(|y| pixel(&px, 31, y) == W));
            }
        }
        // "100" starts right after the gap: the "1" occupies block 7 (x = 14).
        let px = render(Some(100), Some(Kind::Mouse), false);
        assert!((2..12).any(|y| pixel(&px, 14, y) == W));
    }
}
