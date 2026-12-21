//! The app icon. Run `cargo run -p vilicus-helper --example export_icons` after changing
//! the design to refresh the executable and web assets. Keep the SVG in sync as well.

/// Scalable version for desktop entries, browser tabs and the offline pairing card.
pub const SVG: &str = include_str!("../../../assets/icons/vilicus.svg");

const ACCENT: [f32; 3] = [124.0, 108.0, 242.0];
const WHITE: [f32; 3] = [255.0, 255.0, 255.0];
/// The "V" through unit-square points, left arm then right arm.
const V: [(f32, f32); 3] = [(0.30, 0.30), (0.50, 0.70), (0.70, 0.30)];
/// The badge's disc: `#E5484D`.
const BADGE: [u8; 3] = [0xE5, 0x48, 0x4D];
/// The badge's diameter, of the icon's size.
const BADGE_DIAMETER: f32 = 0.55;
/// The badge's glyphs, 3×5 pixels, rows top-down, the leftmost pixel the highest bit: `1`–`9`,
/// then `+` for more than 9.
const GLYPHS: [[u8; 5]; 10] = [
    [0b010, 0b110, 0b010, 0b010, 0b111], // 1
    [0b111, 0b001, 0b111, 0b100, 0b111], // 2
    [0b111, 0b001, 0b111, 0b001, 0b111], // 3
    [0b101, 0b101, 0b111, 0b001, 0b001], // 4
    [0b111, 0b100, 0b111, 0b001, 0b111], // 5
    [0b111, 0b100, 0b111, 0b101, 0b111], // 6
    [0b111, 0b001, 0b001, 0b001, 0b001], // 7
    [0b111, 0b101, 0b111, 0b101, 0b111], // 8
    [0b111, 0b101, 0b111, 0b001, 0b111], // 9
    [0b000, 0b010, 0b111, 0b010, 0b000], // +
];

/// The icon with what waits for the user: the plain icon for 0, else a red disc in the
/// top-right corner (0.55 of the size across) with the count in white, `1`–`9`, or `+` for
/// more. The digits are a 3×5 pixel font, scaled up by a whole number and set on the pixel grid.
pub fn rgba_badged(size: u32, count: usize) -> Vec<u8> {
    let mut out = rgba(size);
    if count == 0 {
        return out;
    }
    let (cx, cy, r) = disc(size);
    let glyph = &GLYPHS[count.min(10) - 1];
    let (x0, y0, w, h) = glyph_box(size);
    let scale = w / 3;
    for y in 0..size {
        for x in 0..size {
            let d = (x as f32 + 0.5 - cx).hypot(y as f32 + 0.5 - cy) - r;
            let cover = coverage(d);
            if cover == 0.0 {
                continue;
            }
            let lit = (x0..x0 + w).contains(&x)
                && (y0..y0 + h).contains(&y)
                && glyph[((y - y0) / scale) as usize] & (0b100 >> ((x - x0) / scale)) != 0;
            let color = if lit { [255; 3] } else { BADGE };
            let i = ((y * size + x) * 4) as usize;
            // The disc over the icon (straight alpha).
            let below = f32::from(out[i + 3]) / 255.0;
            let alpha = cover + below * (1.0 - cover);
            for c in 0..3 {
                let over =
                    f32::from(color[c]) * cover + f32::from(out[i + c]) * below * (1.0 - cover);
                out[i + c] = (over / alpha).round() as u8;
            }
            out[i + 3] = (alpha * 255.0).round() as u8;
        }
    }
    out
}

/// The badge's disc on an icon of `size`: its centre and radius, touching the top and right
/// edges.
fn disc(size: u32) -> (f32, f32, f32) {
    let r = BADGE_DIAMETER * size as f32 / 2.0;
    (size as f32 - r, r, r)
}

/// Where the badge's glyph goes on an icon of `size`, as (left, top, width, height) in pixels:
/// 3×5 scaled so the glyph is about 0.55 of the disc high, centred in the disc, on the grid.
fn glyph_box(size: u32) -> (u32, u32, u32, u32) {
    let (cx, cy, r) = disc(size);
    let scale = ((2.0 * r / 9.0).round() as u32).max(1);
    let (w, h) = (3 * scale, 5 * scale);
    let x0 = (cx - w as f32 / 2.0).round().max(0.0) as u32;
    let y0 = (cy - h as f32 / 2.0).round().max(0.0) as u32;
    (x0, y0, w, h)
}

/// Straight-alpha RGBA (`size * size * 4` bytes): an accent rounded square with a white "V".
/// Edges are anti-aliased from a signed distance with a one-pixel ramp.
pub fn rgba(size: u32) -> Vec<u8> {
    let s = size as f32;
    let radius = 0.22 * s;
    let half_stroke = 0.13 * s / 2.0;
    let pts = V.map(|(x, y)| (x * s, y * s));
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let p = (x as f32 + 0.5, y as f32 + 0.5);
            let shape = coverage(rounded_square_distance(p, s, radius));
            let d_v = segment_distance(p, pts[0], pts[1]).min(segment_distance(p, pts[1], pts[2]));
            let v = coverage(d_v - half_stroke);
            for c in 0..3 {
                out.push((ACCENT[c] + (WHITE[c] - ACCENT[c]) * v).round() as u8);
            }
            out.push((shape * 255.0).round() as u8);
        }
    }
    out
}

/// Pixel coverage for a signed distance (negative inside): 1 inside, 0 outside, linear over 1 px.
fn coverage(distance: f32) -> f32 {
    (0.5 - distance).clamp(0.0, 1.0)
}

fn rounded_square_distance(p: (f32, f32), size: f32, radius: f32) -> f32 {
    let half = size / 2.0;
    let qx = (p.0 - half).abs() - (half - radius);
    let qy = (p.1 - half).abs() - (half - radius);
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - radius
}

fn segment_distance(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let (abx, aby) = (b.0 - a.0, b.1 - a.1);
    let t = (((p.0 - a.0) * abx + (p.1 - a.1) * aby) / (abx * abx + aby * aby)).clamp(0.0, 1.0);
    (p.0 - (a.0 + abx * t)).hypot(p.1 - (a.1 + aby * t))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn px(buf: &[u8], size: u32, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * size + x) * 4) as usize;
        [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
    }

    #[test]
    fn a_badge_shows_the_count() {
        // Nothing waiting: the plain icon.
        assert_eq!(rgba_badged(32, 0), rgba(32));
        let three = rgba_badged(32, 3);
        assert_eq!(three.len(), 4096);
        // In the red disc of the top-right corner, beside the glyph.
        assert_eq!(px(&three, 32, 26, 5), [0xE5, 0x48, 0x4D, 255]);
        let (x0, y0, w, h) = glyph_box(32);
        assert!(!(x0..x0 + w).contains(&26) || !(y0..y0 + h).contains(&5));
        // The count in white, inside the disc: the top-left of the "3".
        assert_eq!(px(&three, 32, x0, y0), [255, 255, 255, 255]);
        let (cx, cy, r) = disc(32);
        let inside = (x0 as f32 + 0.5 - cx).hypot(y0 as f32 + 0.5 - cy);
        assert!(inside < r - 1.0, "the glyph leaves the disc");
        // The rest of the icon is as it was: the bottom-left corner, the "V".
        let plain = rgba(32);
        for (x, y) in [(0, 31), (16, 22), (4, 16), (10, 28)] {
            assert_eq!(px(&three, 32, x, y), px(&plain, 32, x, y), "({x}, {y})");
        }
        // Over 9: a "+", which differs from the "9" only in the glyph.
        let (nine, twelve) = (rgba_badged(32, 9), rgba_badged(32, 12));
        assert_ne!(nine, twelve);
        for y in 0..32 {
            for x in 0..32 {
                let in_glyph = (x0..x0 + w).contains(&x) && (y0..y0 + h).contains(&y);
                if !in_glyph {
                    assert_eq!(px(&nine, 32, x, y), px(&twelve, 32, x, y), "({x}, {y})");
                }
            }
        }
        assert_eq!(rgba_badged(32, 10), twelve);
        assert_eq!(rgba_badged(32, 250), twelve);
        // Each count its own glyph.
        let glyphs: Vec<Vec<u8>> = (1..=10).map(|n| rgba_badged(32, n)).collect();
        for (i, a) in glyphs.iter().enumerate() {
            for b in &glyphs[i + 1..] {
                assert_ne!(a, b);
            }
        }
        // Other sizes: the same layout, scaled.
        assert_eq!(rgba_badged(16, 1).len(), 16 * 16 * 4);
        assert_eq!(rgba_badged(64, 1).len(), 64 * 64 * 4);
    }

    #[test]
    fn icon_has_size_and_shape() {
        let buf = rgba(32);
        assert_eq!(buf.len(), 4096);
        assert_eq!(px(&buf, 32, 0, 0)[3], 0);
        assert_eq!(px(&buf, 32, 16, 6), [124, 108, 242, 255]);
        let tip = px(&buf, 32, 16, 22);
        assert!(tip[0] > 200 && tip[1] > 200 && tip[2] > 200, "{tip:?}");
    }
}
