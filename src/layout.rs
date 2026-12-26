//! Screen geometry. "Native" is the OS coordinate space (points on macOS, physical pixels on
//! Windows); "plane" is the shared logical space the user arranges screens in.
use serde::{Deserialize, Serialize};

const TOUCH: f64 = 1.5;
const SAME: f64 = 3.0;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Os {
    Mac,
    Win,
}

impl Os {
    pub const HERE: Os = if cfg!(windows) { Os::Win } else { Os::Mac };
    pub fn label(self) -> &'static str {
        match self {
            Os::Mac => "Mac",
            Os::Win => "Windows",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Debug)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    pub fn right(&self) -> f64 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f64 {
        self.y + self.h
    }
    pub fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }
    pub fn overlaps(&self, o: &Rect) -> bool {
        self.x + TOUCH < o.right() && o.x + TOUCH < self.right() && self.y + TOUCH < o.bottom() && o.y + TOUCH < self.bottom()
    }
    /// The edge of `self` that `o` touches along a segment, not just at a corner.
    pub fn touching(&self, o: &Rect) -> Option<Edge> {
        let near = |a: f64, b: f64| (a - b).abs() <= TOUCH;
        let v = self.bottom().min(o.bottom()) - self.y.max(o.y) > TOUCH;
        let h = self.right().min(o.right()) - self.x.max(o.x) > TOUCH;
        if v && near(self.x, o.right()) {
            Some(Edge::Left)
        } else if v && near(self.right(), o.x) {
            Some(Edge::Right)
        } else if h && near(self.y, o.bottom()) {
            Some(Edge::Top)
        } else if h && near(self.bottom(), o.y) {
            Some(Edge::Bottom)
        } else {
            None
        }
    }
    fn shifted(&self, dx: f64, dy: f64) -> Rect {
        Rect { x: self.x + dx, y: self.y + dy, ..*self }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Display {
    pub id: String,
    pub name: String,
    pub native: Rect,
    /// Native units per logical unit.
    pub scale: f64,
    pub primary: bool,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Placement {
    pub os: Os,
    pub id: String,
    pub rect: Rect,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Layout {
    pub name: String,
    pub screens: Vec<Placement>,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct LayoutSet {
    pub rev: u64,
    pub active: usize,
    pub list: Vec<Layout>,
}

impl Default for LayoutSet {
    fn default() -> Self {
        LayoutSet { rev: 0, active: 0, list: vec![Layout { name: "布局 1".into(), screens: vec![] }] }
    }
}

impl LayoutSet {
    pub fn active(&self) -> &Layout {
        &self.list[self.active]
    }
    pub fn active_mut(&mut self) -> &mut Layout {
        &mut self.list[self.active]
    }
    /// Peer or disk data: the index must be in range and every number finite.
    pub fn valid(&self) -> bool {
        self.active < self.list.len()
            && self.list.iter().flat_map(|l| &l.screens).all(|p| {
                let r = p.rect;
                [r.x, r.y, r.w, r.h].iter().all(|v| v.is_finite()) && r.w > 0.0 && r.h > 0.0
            })
    }
}

/// Lays rectangles out by walking neighbours, converting sizes and offsets on the way, so screens
/// that touch before still touch after, whatever their scales are.
fn walk(from: &[Rect], size: &[(f64, f64)], factor: &[f64]) -> Option<Vec<Rect>> {
    let mut out: Vec<Option<Rect>> = vec![None; from.len()];
    let first = out.first_mut()?;
    *first = Some(Rect { x: 0.0, y: 0.0, w: size[0].0, h: size[0].1 });
    let mut queue = vec![0];
    while let Some(i) = queue.pop() {
        let (a, placed) = (from[i], out[i].unwrap());
        for j in 0..from.len() {
            if out[j].is_some() {
                continue;
            }
            let Some(edge) = a.touching(&from[j]) else { continue };
            let along = |d: f64| d * if d >= 0.0 { factor[i] } else { factor[j] };
            let (dx, dy) = (along(from[j].x - a.x), along(from[j].y - a.y));
            let (w, h) = size[j];
            let (x, y) = match edge {
                Edge::Left => (placed.x - w, placed.y + dy),
                Edge::Right => (placed.right(), placed.y + dy),
                Edge::Top => (placed.x + dx, placed.y - h),
                Edge::Bottom => (placed.x + dx, placed.bottom()),
            };
            out[j] = Some(Rect { x, y, w, h });
            queue.push(j);
        }
    }
    out.into_iter().collect()
}

/// The OS arrangement in plane units, first display at the origin.
pub fn from_native(displays: &[Display]) -> Vec<Rect> {
    let native: Vec<Rect> = displays.iter().map(|d| d.native).collect();
    let size: Vec<_> = displays.iter().map(|d| (d.native.w / d.scale, d.native.h / d.scale)).collect();
    let factor: Vec<_> = displays.iter().map(|d| 1.0 / d.scale).collect();
    walk(&native, &size, &factor).unwrap_or_else(|| {
        // The OS reported a gap; fall back to a plain row.
        let mut x = 0.0;
        size.iter()
            .map(|&(w, h)| {
                let r = Rect { x, y: 0.0, w, h };
                x += w;
                r
            })
            .collect()
    })
}

impl Layout {
    pub fn rect(&self, os: Os, id: &str) -> Option<Rect> {
        self.screens.iter().find(|p| p.os == os && p.id == id).map(|p| p.rect)
    }

    fn group(&self, os: Os, displays: &[Display]) -> Option<Vec<Rect>> {
        if self.screens.iter().filter(|p| p.os == os).count() != displays.len() {
            return None;
        }
        displays.iter().map(|d| self.rect(os, &d.id)).collect()
    }

    /// Same screens with the same sizes as `displays`, wherever they are placed.
    pub fn same_screens(&self, os: Os, displays: &[Display]) -> bool {
        self.group(os, displays).is_some_and(|g| {
            g.iter().zip(displays).all(|(r, d)| {
                (r.w - d.native.w / d.scale).abs() < SAME && (r.h - d.native.h / d.scale).abs() < SAME
            })
        })
    }

    pub fn matches_native(&self, os: Os, displays: &[Display]) -> bool {
        if displays.is_empty() || !self.same_screens(os, displays) {
            return displays.is_empty();
        }
        let g = self.group(os, displays).unwrap();
        from_native(displays).iter().zip(&g).all(|(n, r)| {
            (n.x - (r.x - g[0].x)).abs() < SAME && (n.y - (r.y - g[0].y)).abs() < SAME
        })
    }

    /// Takes the OS arrangement as the truth for `os`, keeping the group where it was.
    /// Returns whether anything changed.
    pub fn adopt_native(&mut self, os: Os, displays: &[Display]) -> bool {
        if self.matches_native(os, displays) {
            return false;
        }
        let mut rects = from_native(displays);
        let anchor = displays.iter().zip(&rects).find_map(|(d, r)| self.rect(os, &d.id).map(|old| (old.x - r.x, old.y - r.y)));
        self.screens.retain(|p| p.os != os);
        let others: Vec<Rect> = self.screens.iter().map(|p| p.rect).collect();
        let (dx, dy) = anchor.unwrap_or((0.0, 0.0));
        rects.iter_mut().for_each(|r| *r = r.shifted(dx, dy));
        let clash = rects.iter().any(|r| others.iter().any(|o| r.overlaps(o)));
        if (anchor.is_none() || clash) && !others.is_empty() {
            // Default: Mac to the left of Windows, bottoms aligned.
            let bounds = |v: &[Rect]| {
                v.iter().fold((f64::MAX, f64::MIN, f64::MIN), |b, r| (b.0.min(r.x), b.1.max(r.right()), b.2.max(r.bottom())))
            };
            let (ol, or, ob) = bounds(&others);
            let (l, r, b) = bounds(&rects);
            let dx = if os == Os::Mac { ol - r } else { or - l };
            rects.iter_mut().for_each(|r| *r = r.shifted(dx, ob - b));
        }
        self.screens.extend(displays.iter().zip(rects).map(|(d, rect)| Placement { os, id: d.id.clone(), rect }));
        true
    }

    /// Native positions that reproduce this layout, primary at the origin. None if the screens of
    /// `os` do not all touch, which no OS accepts.
    pub fn to_native(&self, os: Os, displays: &[Display]) -> Option<Vec<Rect>> {
        let g = self.group(os, displays)?;
        let size: Vec<_> = displays.iter().map(|d| (d.native.w, d.native.h)).collect();
        let factor: Vec<_> = displays.iter().map(|d| d.scale).collect();
        let out = walk(&g, &size, &factor)?;
        let p = out[displays.iter().position(|d| d.primary).unwrap_or(0)];
        Some(out.iter().map(|r| r.shifted(-p.x, -p.y)).map(|r| Rect { x: r.x.round(), y: r.y.round(), ..r }).collect())
    }

    pub fn connected(&self, os: Os) -> bool {
        let g: Vec<Rect> = self.screens.iter().filter(|p| p.os == os).map(|p| p.rect).collect();
        g.is_empty() || walk(&g, &vec![(1.0, 1.0); g.len()], &vec![1.0; g.len()]).is_some()
    }

    pub fn has_overlap(&self) -> bool {
        self.screens.iter().enumerate().any(|(i, a)| self.screens[i + 1..].iter().any(|b| a.rect.overlaps(&b.rect)))
    }

    /// Whether any Mac screen touches any Windows screen.
    pub fn linked(&self) -> bool {
        self.screens.iter().any(|a| self.screens.iter().any(|b| a.os != b.os && a.rect.touching(&b.rect).is_some()))
    }

    /// Leaving `id` through `edge` at `along` (0..1): the other computer's screen there and the
    /// entry point as fractions of that screen.
    pub fn cross(&self, os: Os, id: &str, edge: Edge, along: f64) -> Option<(String, f64, f64)> {
        let r = self.rect(os, id)?;
        let vertical = matches!(edge, Edge::Left | Edge::Right);
        let at = if vertical { r.y + along * r.h } else { r.x + along * r.w };
        self.screens.iter().filter(|p| p.os != os && r.touching(&p.rect) == Some(edge)).find_map(|p| {
            let o = p.rect;
            let f = if vertical { (at - o.y) / o.h } else { (at - o.x) / o.w };
            (0.0..=1.0).contains(&f).then(|| {
                let (x, y) = match edge {
                    Edge::Left => (1.0, f),
                    Edge::Right => (0.0, f),
                    Edge::Top => (f, 1.0),
                    Edge::Bottom => (f, 0.0),
                };
                (p.id.clone(), x, y)
            })
        })
    }
}

/// The smallest shift that makes `moving` touch `fixed` without overlapping it.
pub fn snap(moving: &[Rect], fixed: &[Rect]) -> Option<(f64, f64)> {
    let mut best: Option<(f64, f64)> = None;
    for m in moving {
        for f in fixed {
            // Slide along the edge freely, but keep a usable shared segment and align near-equal ends.
            let slide = |p: f64, len: f64, q: f64, qlen: f64| {
                let keep = 0.15 * len.min(qlen);
                let v = p.clamp(q - len + keep, q + qlen - keep);
                [q, q + qlen - len, q + (qlen - len) / 2.0].into_iter().find(|t| (t - v).abs() < 40.0).unwrap_or(v)
            };
            let (sx, sy) = (slide(m.x, m.w, f.x, f.w), slide(m.y, m.h, f.y, f.h));
            for (x, y) in [(f.x - m.w, sy), (f.right(), sy), (sx, f.y - m.h), (sx, f.bottom())] {
                let d = (x - m.x, y - m.y);
                let clear = moving.iter().all(|r| fixed.iter().all(|o| !r.shifted(d.0, d.1).overlaps(o)));
                if clear && best.is_none_or(|b| d.0.hypot(d.1) < b.0.hypot(b.1)) {
                    best = Some(d);
                }
            }
        }
    }
    best
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn disp(id: &str, x: f64, y: f64, w: f64, h: f64, scale: f64) -> Display {
        Display { id: id.into(), name: id.into(), native: Rect { x, y, w, h }, scale, primary: x == 0.0 && y == 0.0 }
    }
    pub fn mac() -> Vec<Display> {
        vec![disp("m", 0.0, 0.0, 1512.0, 982.0, 1.0)]
    }
    /// A 4K front screen at 150% and a 1080p screen to its right at 100%.
    pub fn win() -> Vec<Display> {
        vec![disp("front", 0.0, 0.0, 3840.0, 2160.0, 1.5), disp("right", 3840.0, 540.0, 1920.0, 1080.0, 1.0)]
    }
    pub fn placed(mx: f64, my: f64) -> Layout {
        let mut l = Layout { name: "t".into(), screens: vec![] };
        l.adopt_native(Os::Win, &win());
        l.screens.push(Placement { os: Os::Mac, id: "m".into(), rect: Rect { x: mx, y: my, w: 1512.0, h: 982.0 } });
        l
    }

    #[test]
    fn mixed_scale_round_trip() {
        let l = placed(-1512.0, 0.0);
        assert_eq!(l.rect(Os::Win, "right").unwrap(), Rect { x: 2560.0, y: 360.0, w: 1920.0, h: 1080.0 });
        let n = l.to_native(Os::Win, &win()).unwrap();
        assert_eq!(n, win().iter().map(|d| d.native).collect::<Vec<_>>());
        assert!(l.matches_native(Os::Win, &win()));
    }

    #[test]
    fn crosses_all_four_sides_and_back() {
        for (mx, my, edge, back) in [
            (-1512.0, 200.0, Edge::Left, Edge::Right),
            (500.0, 1440.0, Edge::Bottom, Edge::Top),
            (500.0, -982.0, Edge::Top, Edge::Bottom),
        ] {
            let l = placed(mx, my);
            let (id, x, y) = l.cross(Os::Win, "front", edge, 0.4).unwrap();
            assert_eq!(id, "m");
            let along = if matches!(edge, Edge::Left | Edge::Right) { y } else { x };
            let (id, x, y) = l.cross(Os::Mac, "m", back, along).unwrap();
            assert_eq!(id, "front");
            let along = if matches!(edge, Edge::Left | Edge::Right) { y } else { x };
            assert!((along - 0.4).abs() < 1e-9);
        }
        let l = placed(4480.0, 400.0);
        assert_eq!(l.cross(Os::Win, "right", Edge::Right, 0.5).unwrap().0, "m");
    }

    #[test]
    fn partial_contact_only_opens_the_shared_segment() {
        let l = placed(-1512.0, 1000.0); // touches front's left edge from y=1000 to 1440
        assert!(l.cross(Os::Win, "front", Edge::Left, 0.2).is_none());
        assert!(l.cross(Os::Win, "front", Edge::Left, 0.9).is_some());
        let apart = placed(-1600.0, 0.0);
        assert!(!apart.linked());
        assert!(apart.cross(Os::Win, "front", Edge::Left, 0.5).is_none());
    }

    #[test]
    fn display_changes_keep_the_group_in_place() {
        let mut l = placed(-1512.0, 0.0);
        let one = vec![win().remove(0)];
        assert!(l.adopt_native(Os::Win, &one));
        assert!(l.rect(Os::Win, "right").is_none() && l.linked());
        assert!(l.adopt_native(Os::Win, &win()));
        assert_eq!(l, { let mut e = placed(-1512.0, 0.0); e.screens.rotate_right(1); e });
        assert!(!l.adopt_native(Os::Win, &win()));
        let mut fresh = Layout { name: "n".into(), screens: vec![] };
        fresh.adopt_native(Os::Win, &win());
        fresh.adopt_native(Os::Mac, &mac());
        assert!(fresh.linked() && !fresh.has_overlap());
    }

    #[test]
    fn separated_screens_of_one_computer_are_rejected() {
        let mut l = placed(-1512.0, 0.0);
        l.screens.iter_mut().find(|p| p.id == "right").unwrap().rect.x += 500.0;
        assert!(!l.connected(Os::Win));
        assert!(l.to_native(Os::Win, &win()).is_none());
    }

    #[test]
    fn snap_touches_without_overlap() {
        let f = [Rect { x: 0.0, y: 0.0, w: 2560.0, h: 1440.0 }];
        for (x, y) in [(-1400.0, 100.0), (600.0, 1300.0), (5000.0, -3000.0), (500.0, 300.0)] {
            let m = Rect { x, y, w: 1512.0, h: 982.0 };
            let (dx, dy) = snap(&[m], &f).unwrap();
            let r = m.shifted(dx, dy);
            assert!(!r.overlaps(&f[0]) && r.touching(&f[0]).is_some(), "{r:?}");
        }
    }

    #[test]
    fn bad_layout_sets_are_invalid() {
        assert!(LayoutSet::default().valid());
        assert!(!LayoutSet { active: 3, ..Default::default() }.valid());
        let mut s = LayoutSet::default();
        s.list[0].screens.push(Placement { os: Os::Mac, id: "m".into(), rect: Rect { x: f64::NAN, y: 0.0, w: 1.0, h: 1.0 } });
        assert!(!s.valid());
    }
}
