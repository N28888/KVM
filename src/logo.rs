//! The logo: two overlapping screens, the front one with a pointer cut out. Drawn in code so the
//! menu bar, taskbar and app icons share one definition at any size.

type P = (f32, f32);

/// Signed distance to a rounded rectangle given by its corners.
fn round_rect(p: P, a: P, b: P, r: f32) -> f32 {
    let q = ((p.0 - (a.0 + b.0) / 2.0).abs() - (b.0 - a.0) / 2.0 + r, (p.1 - (a.1 + b.1) / 2.0).abs() - (b.1 - a.1) / 2.0 + r);
    q.0.max(0.0).hypot(q.1.max(0.0)) + q.0.max(q.1).min(0.0) - r
}

fn pointer(p: P) -> bool {
    const V: [P; 4] = [(12.6, 11.4), (12.6, 18.9), (14.6, 17.0), (17.9, 16.7)];
    let mut inside = false;
    for i in 0..4 {
        let (a, b) = (V[i], V[(i + 1) % 4]);
        if (a.1 > p.1) != (b.1 > p.1) && p.0 < (b.0 - a.0) * (p.1 - a.1) / (b.1 - a.1) + a.0 {
            inside = !inside;
        }
    }
    inside
}

/// Whether a point of the 24 x 24 grid is inked.
fn glyph(p: P) -> bool {
    let back = round_rect(p, (1.0, 3.0), (16.5, 15.0), 2.6);
    let front = round_rect(p, (7.5, 8.5), (23.0, 21.0), 2.6);
    (front <= 0.0 && !pointer(p)) || (front > 1.4 && back <= 0.0 && back >= -2.0)
}

/// Share of each pixel covered by `ink`, evaluated on the 24 x 24 grid.
fn coverage(size: u32, ink: impl Fn(P) -> bool) -> Vec<f32> {
    const S: u32 = 6;
    let at = |i: u32, s: u32| (i as f32 + (s as f32 + 0.5) / S as f32) * 24.0 / size as f32;
    let pixel = |i: u32| {
        let hits = (0..S * S).filter(|s| ink((at(i % size, s % S), at(i / size, s / S)))).count();
        hits as f32 / (S * S) as f32
    };
    (0..size * size).map(pixel).collect()
}

/// The bare logo in one colour on transparent, RGBA.
pub fn mono(size: u32, [r, g, b]: [u8; 3]) -> Vec<u8> {
    coverage(size, glyph).into_iter().flat_map(|a| [r, g, b, (a * 255.0).round() as u8]).collect()
}

/// White logo on a dark rounded tile, RGBA. `margin` is the empty border in grid units.
pub fn tile(size: u32, margin: f32) -> Vec<u8> {
    let side = 24.0 - 2.0 * margin;
    let shape = coverage(size, |p| round_rect(p, (margin, margin), (24.0 - margin, 24.0 - margin), side * 0.225) <= 0.0);
    let ink = coverage(size, |p| {
        let to = |v: f32| (v - 12.0) / (side * 0.62 / 24.0) + 12.0;
        glyph((to(p.0), to(p.1)))
    });
    shape.into_iter().zip(ink).flat_map(|(s, i)| { let c = (28.0 + i * 227.0).round() as u8; [c, c, c, (s * 255.0).round() as u8] }).collect()
}
