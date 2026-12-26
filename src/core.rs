//! Who controls what. Pure logic: events in, effects out. Callers run the effects after
//! releasing the lock, because injecting input re-enters the hooks on Windows.
use crate::keymap::{KEY_K, KEY_L, is_mod};
use crate::layout::{Display, Edge, LayoutSet, Os};
use crate::proto::Msg;
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

/// Pointer travel (logical units, without a pause) that counts as using it, so a palm brushing
/// the trackpad does not take the keyboards.
const USE_TRAVEL: f64 = 25.0;
const USE_PAUSE: Duration = Duration::from_millis(300);

#[derive(Debug, PartialEq, Clone)]
pub enum Fx {
    Send(Msg),
    /// Start swallowing local input: hide and lock the cursor.
    Capture,
    /// Give local input back, optionally placing the cursor.
    Release(Option<(f64, f64)>),
    /// Hide or show the idle cursor without touching local input. Mac only.
    Hide(bool),
    /// Inject on this computer. `button` is the one being dragged.
    MoveTo { x: f64, y: f64, dx: f64, dy: f64, button: Option<u8> },
    Button { button: u8, down: bool },
    Scroll { dx: f32, dy: f32 },
    Key { hid: u16, down: bool, repeat: bool },
    CycleLayout,
}

pub struct Core {
    pub os: Os,
    pub displays: Vec<Display>,
    pub peer_displays: Vec<Display>,
    pub layouts: LayoutSet,
    pub connected: bool,
    /// Local input goes to the peer.
    pub remote: bool,
    /// The peer's input comes here.
    pub controlled: bool,
    /// This keyboard types on the peer. Follows whichever pointer was used last, so it can be
    /// true while the pointer here is local.
    pub away: bool,
    /// The peer's keyboard types here, as far as we know.
    pub peer_away: bool,
    travel: (f64, Option<Instant>),
    /// The peer's pointer left from here, so the idle cursor is hidden.
    parked: bool,
    pub push_limit: f64,
    pub speed: f64,
    /// Keys whose Cmd (Mac) or Ctrl (Windows) shortcut becomes the peer's equivalent.
    pub shortcuts: Vec<u16>,
    /// Flip this computer's vertical scrolling while it controls the peer.
    pub reverse_scroll: bool,
    /// What the held shortcut modifier is currently pressed as on the peer.
    chord: Option<u16>,
    /// The shortcut modifier went down and nothing has used it yet.
    tap: bool,
    pos: (f64, f64),
    push: f64,
    held: BTreeSet<u16>,
    buttons: BTreeSet<u8>,
    inj_keys: BTreeSet<u16>,
    inj_buttons: BTreeSet<u8>,
}

impl Core {
    pub fn new(os: Os, layouts: LayoutSet, push_limit: f64, speed: f64) -> Core {
        Core {
            os, layouts, push_limit, speed,
            displays: vec![], peer_displays: vec![],
            connected: false, remote: false, controlled: false,
            away: false, peer_away: false, travel: (0.0, None), parked: false,
            shortcuts: vec![], reverse_scroll: false, chord: None, tap: false,
            pos: (0.0, 0.0), push: 0.0,
            held: BTreeSet::new(), buttons: BTreeSet::new(),
            inj_keys: BTreeSet::new(), inj_buttons: BTreeSet::new(),
        }
    }

    fn display_at(&self, (x, y): (f64, f64)) -> Option<&Display> {
        let gap = |d: &Display| {
            let r = d.native;
            (x - x.clamp(r.x, r.right() - 1.0)).hypot(y - y.clamp(r.y, r.bottom() - 1.0))
        };
        self.displays.iter().min_by(|a, b| gap(a).total_cmp(&gap(b)))
    }

    /// Clamps a point to the screen the cursor was on, unless it lands on another local screen.
    pub fn clamp(&self, from: (f64, f64), to: (f64, f64)) -> (f64, f64) {
        if self.displays.iter().any(|d| d.native.contains(to.0, to.1)) {
            return to;
        }
        let Some(d) = self.display_at(from) else { return to };
        let r = d.native;
        (to.0.clamp(r.x, r.right() - 1.0), to.1.clamp(r.y, r.bottom() - 1.0))
    }

    /// Does pushing by (dx, dy) at `loc` leave towards the peer?
    fn try_cross(&mut self, loc: (f64, f64), dx: f64, dy: f64) -> Option<(String, f32, f32)> {
        let d = self.display_at(loc)?;
        let (r, scale, id) = (d.native, d.scale, d.id.clone());
        let edges = [
            (Edge::Left, loc.0 < r.x + 1.0 && dx < 0.0, (r.x - 1.0, loc.1)),
            (Edge::Right, loc.0 >= r.right() - 1.01 && dx > 0.0, (r.right() + 1.0, loc.1)),
            (Edge::Top, loc.1 < r.y + 1.0 && dy < 0.0, (loc.0, r.y - 1.0)),
            (Edge::Bottom, loc.1 >= r.bottom() - 1.01 && dy > 0.0, (loc.0, r.bottom() + 1.0)),
        ];
        let mut pushing = false;
        for (edge, hit, out) in edges {
            if !hit || self.displays.iter().any(|d| d.native.contains(out.0, out.1)) {
                continue;
            }
            let side = matches!(edge, Edge::Left | Edge::Right);
            let along = if side { (loc.1 - r.y) / r.h } else { (loc.0 - r.x) / r.w };
            let Some((id, x, y)) = self.layouts.active().cross(self.os, &id, edge, along) else { continue };
            if !side {
                // Menu bar and taskbar live here: ask for a deliberate push.
                pushing = true;
                if dy.abs() >= dx.abs() {
                    self.push += dy.abs() / scale;
                }
                if self.push < self.push_limit {
                    continue;
                }
            }
            self.push = 0.0;
            return Some((id, x as f32, y as f32));
        }
        if !pushing {
            self.push = 0.0;
        }
        None
    }

    fn release_injected(&mut self, fx: &mut Vec<Fx>) {
        fx.extend(std::mem::take(&mut self.inj_buttons).into_iter().map(|button| Fx::Button { button, down: false }));
        fx.extend(std::mem::take(&mut self.inj_keys).into_iter().map(|hid| Fx::Key { hid, down: false, repeat: false }));
    }

    /// From now on this keyboard types on the peer.
    fn keys_away(&mut self, fx: &mut Vec<Fx>) {
        self.release_injected(fx);
        if !self.away {
            fx.extend(self.held.iter().map(|&hid| Fx::Key { hid, down: false, repeat: false }));
        }
        (self.away, self.peer_away) = (true, false);
        (self.chord, self.tap) = (None, false);
    }

    /// Tells the peer which modifiers are already down; must follow the message that gives it the keys.
    fn send_mods(&self, fx: &mut Vec<Fx>) {
        let mods = self.held.iter().filter(|k| is_mod(**k) && !self.is_chord(**k));
        fx.extend(mods.map(|&hid| Fx::Send(Msg::Key { hid, down: true, repeat: false })));
    }

    /// From now on both keyboards type here.
    fn keys_home(&mut self, fx: &mut Vec<Fx>) {
        if self.away {
            fx.extend(self.held.iter().filter(|k| is_mod(**k)).map(|&hid| Fx::Key { hid, down: true, repeat: false }));
        }
        (self.away, self.peer_away) = (false, true);
        (self.chord, self.tap) = (None, false);
    }

    fn unpark(&mut self, fx: &mut Vec<Fx>) {
        if std::mem::take(&mut self.parked) {
            fx.push(Fx::Hide(false));
        }
    }

    /// The local pointer is being used here: pull both keyboards over.
    fn used_here(&mut self, travel: f64, fx: &mut Vec<Fx>) {
        if !self.connected || self.remote || (!self.away && self.peer_away) {
            return;
        }
        let now = Instant::now();
        let going = self.travel.1.is_some_and(|t| now - t < USE_PAUSE);
        self.travel = (if going { self.travel.0 } else { 0.0 } + travel, Some(now));
        if self.travel.0 >= USE_TRAVEL {
            self.travel = (0.0, None);
            fx.push(Fx::Send(Msg::Focus));
            self.keys_home(fx);
        }
    }

    fn point(&self, id: &str, x: f32, y: f32) -> Option<(f64, f64)> {
        let r = self.displays.iter().find(|d| d.id == id).or(self.displays.first())?.native;
        let f = |v: f32| if v.is_finite() { v.clamp(0.0, 1.0) as f64 } else { 0.5 };
        Some(((r.x + f(x) * r.w).clamp(r.x + 1.0, r.right() - 2.0), (r.y + f(y) * r.h).clamp(r.y + 1.0, r.bottom() - 2.0)))
    }

    /// Physical motion. `loc` is where the cursor ends up on this computer. Returns whether to swallow.
    pub fn local_move(&mut self, loc: (f64, f64), dx: f64, dy: f64) -> (bool, Vec<Fx>) {
        if self.remote {
            let s = self.display_at(self.pos).map_or(1.0, |d| d.scale);
            return (true, vec![Fx::Send(Msg::Move { dx: (dx / s) as f32, dy: (dy / s) as f32 })]);
        }
        self.pos = loc;
        if !self.connected {
            return (false, vec![]);
        }
        let mut fx = vec![];
        if dx != 0.0 || dy != 0.0 {
            self.unpark(&mut fx);
        }
        let cross = if self.buttons.is_empty() { self.try_cross(loc, dx, dy) } else { None };
        let Some((id, x, y)) = cross else {
            let scale = self.display_at(loc).map_or(1.0, |d| d.scale);
            self.used_here(dx.hypot(dy) / scale, &mut fx);
            return (false, fx);
        };
        self.keys_away(&mut fx);
        self.controlled = false;
        self.remote = true;
        fx.push(Fx::Send(Msg::Enter { id, x, y }));
        self.send_mods(&mut fx);
        fx.push(Fx::Capture);
        (true, fx)
    }

    pub fn local_button(&mut self, button: u8, down: bool) -> (bool, Vec<Fx>) {
        if down { self.buttons.insert(button) } else { self.buttons.remove(&button) };
        let mut fx = vec![];
        if !self.remote {
            self.unpark(&mut fx);
            if down {
                self.used_here(USE_TRAVEL, &mut fx);
            }
            return (false, fx);
        }
        if down && self.chord_held() {
            // Cmd+click selects like Ctrl+click.
            self.press_chord(self.chord_keys().1, &mut fx);
        }
        fx.push(Fx::Send(Msg::Button { button, down }));
        (true, fx)
    }

    pub fn local_scroll(&mut self, dx: f32, dy: f32) -> (bool, Vec<Fx>) {
        let dy = if self.reverse_scroll { -dy } else { dy };
        if self.remote { (true, vec![Fx::Send(Msg::Scroll { dx, dy })]) } else { (false, vec![]) }
    }

    pub fn local_key(&mut self, hid: u16, down: bool, repeat: bool) -> (bool, Vec<Fx>) {
        let repeat = repeat || (down && self.held.contains(&hid));
        if down { self.held.insert(hid) } else { self.held.remove(&hid) };
        let has = |l: u16| self.held.contains(&l) || self.held.contains(&(l + 4));
        if down && matches!(hid, KEY_K | KEY_L) && has(0xE0) && has(0xE1) && has(0xE2) {
            let fx = match (repeat, hid) {
                (true, _) => vec![],
                (_, KEY_K) => self.take_back(),
                _ => vec![Fx::CycleLayout],
            };
            return (true, fx);
        }
        if self.away { (true, self.forward_key(hid, down, repeat)) } else { (false, vec![]) }
    }

    /// This keyboard's shortcut modifier (Cmd or Ctrl), and the one the peer uses instead.
    fn chord_keys(&self) -> (u16, u16) {
        if self.os == Os::Mac { (0xE3, 0xE0) } else { (0xE0, 0xE3) }
    }

    fn is_chord(&self, hid: u16) -> bool {
        hid == self.chord_keys().0 || hid == self.chord_keys().0 + 4
    }

    fn chord_held(&self) -> bool {
        self.held.iter().any(|k| self.is_chord(*k))
    }

    fn press_chord(&mut self, want: u16, fx: &mut Vec<Fx>) {
        self.tap = false;
        if self.chord == Some(want) {
            return;
        }
        if let Some(old) = self.chord.replace(want) {
            fx.push(Fx::Send(Msg::Key { hid: old, down: false, repeat: false }));
        }
        fx.push(Fx::Send(Msg::Key { hid: want, down: true, repeat: false }));
    }

    /// Modifiers keep their meaning (Cmd = Win), except that shortcuts like Cmd+C become the
    /// peer's Ctrl+C. So the shortcut modifier is held back until the next key tells which it is;
    /// sending Win too early would open the Start menu.
    fn forward_key(&mut self, hid: u16, down: bool, repeat: bool) -> Vec<Fx> {
        let mut fx = vec![];
        let (own, other) = self.chord_keys();
        if self.is_chord(hid) {
            if down {
                self.tap |= !repeat && self.chord.is_none();
            } else if !self.chord_held() {
                if std::mem::take(&mut self.tap) {
                    self.press_chord(own, &mut fx);
                }
                if let Some(hid) = self.chord.take() {
                    fx.push(Fx::Send(Msg::Key { hid, down: false, repeat: false }));
                }
            }
            return fx;
        }
        if down && !is_mod(hid) && self.chord_held() {
            let both = self.held.contains(&other) || self.held.contains(&(other + 4));
            let want = if self.shortcuts.contains(&hid) && !both { other } else { own };
            self.press_chord(want, &mut fx);
        }
        fx.push(Fx::Send(Msg::Key { hid, down, repeat }));
        fx
    }

    /// Emergency hotkey: both computers go back to their own input.
    fn take_back(&mut self) -> Vec<Fx> {
        let mut fx = vec![Fx::Send(Msg::Reset)];
        fx.extend(self.reset());
        fx
    }

    fn reset(&mut self) -> Vec<Fx> {
        let mut fx = vec![];
        self.release_injected(&mut fx);
        self.unpark(&mut fx);
        self.controlled = false;
        (self.away, self.peer_away) = (false, false);
        (self.chord, self.tap) = (None, false);
        if std::mem::take(&mut self.remote) {
            fx.push(Fx::Release(None));
        }
        fx
    }

    pub fn disconnect(&mut self) -> Vec<Fx> {
        self.connected = false;
        self.reset()
    }

    /// Input-related messages from the peer.
    pub fn receive(&mut self, m: Msg) -> Vec<Fx> {
        let mut fx = vec![];
        match m {
            Msg::Enter { id, x, y } => {
                self.unpark(&mut fx);
                self.release_injected(&mut fx);
                if std::mem::take(&mut self.remote) {
                    fx.push(Fx::Release(None));
                }
                self.keys_home(&mut fx);
                self.controlled = true;
                self.push = 0.0;
                if let Some(p) = self.point(&id, x, y) {
                    self.pos = p;
                    fx.push(Fx::MoveTo { x: p.0, y: p.1, dx: 0.0, dy: 0.0, button: None });
                }
                // Wakes the writer so it switches to the fast heartbeat.
                fx.push(Fx::Send(Msg::Ping));
            }
            Msg::Leave { id, x, y } if self.remote => {
                self.remote = false;
                let p = self.point(&id, x, y);
                self.pos = p.unwrap_or(self.pos);
                fx.push(Fx::Release(p));
                self.keys_home(&mut fx);
            }
            // shortcut: pointers used on both computers within one network delay can swap the
            // keyboards until either moves again; add a tie-break if that ever shows up.
            Msg::Focus => {
                self.keys_away(&mut fx);
                self.send_mods(&mut fx);
                // Wakes the writer, so a lost connection is noticed at the active pace.
                fx.push(Fx::Send(Msg::Ping));
            }
            Msg::Reset => fx = self.reset(),
            Msg::Move { dx, dy } if self.controlled && dx.is_finite() && dy.is_finite() => {
                let s = self.display_at(self.pos).map_or(1.0, |d| d.scale) * self.speed;
                let (dx, dy) = (dx as f64 * s, dy as f64 * s);
                let to = (self.pos.0 + dx, self.pos.1 + dy);
                let loc = self.clamp(self.pos, to);
                self.pos = loc;
                if self.inj_buttons.is_empty() && self.buttons.is_empty() {
                    if let Some((id, x, y)) = self.try_cross(loc, dx, dy) {
                        self.keys_away(&mut fx);
                        self.controlled = false;
                        fx.push(Fx::Send(Msg::Leave { id, x, y }));
                        self.send_mods(&mut fx);
                        if self.os == Os::Mac {
                            self.parked = true;
                            fx.push(Fx::Hide(true));
                        }
                        return fx;
                    }
                }
                fx.push(Fx::MoveTo { x: loc.0, y: loc.1, dx, dy, button: self.inj_buttons.first().copied() });
            }
            Msg::Button { button, down } if self.controlled && button < 5 => {
                let changed = if down { self.inj_buttons.insert(button) } else { self.inj_buttons.remove(&button) };
                if changed {
                    fx.push(Fx::Button { button, down });
                }
            }
            Msg::Scroll { dx, dy } if self.controlled && dx.is_finite() && dy.is_finite() => fx.push(Fx::Scroll { dx, dy }),
            // Not while away: a late key-down would never see its key-up.
            Msg::Key { hid, down, repeat } if self.connected && !self.away => {
                let known = if down { !self.inj_keys.insert(hid) } else { self.inj_keys.remove(&hid) };
                if down || known {
                    fx.push(Fx::Key { hid, down, repeat: repeat && known });
                }
            }
            _ => {}
        }
        fx
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::tests::{mac, placed, win};

    fn pair(mx: f64, my: f64) -> (Core, Core) {
        let set = LayoutSet { rev: 1, active: 0, list: vec![placed(mx, my)] };
        let mut w = Core::new(Os::Win, set.clone(), 30.0, 1.0);
        let mut m = Core::new(Os::Mac, set, 30.0, 1.0);
        (w.displays, m.displays) = (win(), mac());
        (w.connected, m.connected) = (true, true);
        w.shortcuts = crate::config::default_shortcuts();
        m.shortcuts = w.shortcuts.clone();
        (w, m)
    }
    /// Delivers everything sent; returns the non-network effects of the receiver.
    fn deliver(fx: &[Fx], to: &mut Core) -> Vec<Fx> {
        fx.iter().filter_map(|f| if let Fx::Send(m) = f { Some(m.clone()) } else { None }).flat_map(|m| to.receive(m)).collect()
    }

    #[test]
    fn mouse_goes_left_to_mac_and_back() {
        let (mut w, mut m) = pair(-1512.0, 200.0);
        assert_eq!(w.local_move((500.0, 900.0), -5.0, 0.0), (false, vec![]));
        let (swallow, fx) = w.local_move((0.0, 900.0), -5.0, 0.0);
        assert!(swallow && w.remote && fx.contains(&Fx::Capture));
        let got = deliver(&fx, &mut m);
        assert!(m.controlled && matches!(got[0], Fx::MoveTo { x, y, .. } if x > 1500.0 && (y - 400.0).abs() < 1.0), "{got:?}");
        // 150% scaling: 150 px are 100 points.
        assert!(matches!(deliver(&w.local_move((0.0, 0.0), -150.0, 0.0).1, &mut m)[0], Fx::MoveTo { dx, .. } if dx == -100.0));
        let back = deliver(&w.local_move((0.0, 0.0), 900.0, 0.0).1, &mut m);
        assert!(!m.controlled);
        let got = deliver(&back, &mut w);
        assert!(!w.remote && matches!(got[0], Fx::Release(Some((x, y))) if x < 2.0 && (y - 900.0).abs() < 2.0), "{got:?}");
    }

    #[test]
    fn trackpad_pushes_up_through_the_menu_bar() {
        let (mut w, mut m) = pair(500.0, 1440.0);
        assert!(!m.local_move((700.0, 0.0), 0.0, -20.0).0);
        assert!(!m.local_move((700.0, 50.0), 0.0, 20.0).0); // moved away: push starts over
        assert!(!m.local_move((700.0, 0.0), 0.0, -20.0).0);
        assert!(!m.local_move((720.0, 0.0), 20.0, -15.0).0); // sliding along the menu bar
        let (swallow, fx) = m.local_move((720.0, 0.0), 0.0, -20.0);
        assert!(swallow && m.remote);
        let got = deliver(&fx, &mut w);
        assert!(matches!(got[0], Fx::MoveTo { x, y, .. } if x == 1830.0 && y == 2158.0), "{got:?}");
    }

    #[test]
    fn inner_edges_and_drags_do_not_cross() {
        let (mut w, _) = pair(-1512.0, 0.0);
        assert!(!w.local_move((3839.0, 1000.0), 9.0, 0.0).0); // towards the second local screen
        w.local_button(0, true);
        assert!(!w.local_move((0.0, 900.0), -9.0, 0.0).0);
        w.local_button(0, false);
        assert!(w.local_move((0.0, 900.0), -9.0, 0.0).0);
    }

    #[test]
    fn held_modifiers_travel_and_are_released() {
        let (mut w, mut m) = pair(-1512.0, 0.0);
        w.local_key(0xE1, true, false);
        let (_, fx) = w.local_move((0.0, 900.0), -9.0, 0.0);
        assert_eq!(fx[0], Fx::Key { hid: 0xE1, down: false, repeat: false });
        assert!(deliver(&fx, &mut m).contains(&Fx::Key { hid: 0xE1, down: true, repeat: false }));
        deliver(&w.local_button(0, true).1, &mut m);
        let fx = m.disconnect();
        assert!(fx.contains(&Fx::Button { button: 0, down: false }) && fx.contains(&Fx::Key { hid: 0xE1, down: false, repeat: false }));
        assert_eq!(w.disconnect(), vec![Fx::Release(None)]);
        assert!(!w.remote && !m.controlled);
    }

    #[test]
    fn simultaneous_crossing_ends_local_on_both() {
        let (mut w, mut m) = pair(-1512.0, 0.0);
        let a = w.local_move((0.0, 900.0), -9.0, 0.0).1;
        let b = m.local_move((1511.5, 500.0), 9.0, 0.0).1;
        deliver(&a, &mut m);
        deliver(&b, &mut w);
        assert!(!w.remote && !m.remote);
    }

    #[test]
    fn own_trackpad_takes_over_while_controlled() {
        let (mut w, mut m) = pair(-1512.0, 0.0);
        deliver(&w.local_move((0.0, 900.0), -9.0, 0.0).1, &mut m);
        let fx = m.local_move((1511.5, 500.0), 9.0, 0.0).1;
        deliver(&fx, &mut w);
        assert!(m.remote && !m.controlled && !w.remote && w.controlled);
    }

    /// Types on `from` (already controlling the peer) and returns the keys sent, negative = up.
    fn typed(from: &mut Core, keys: &[i32]) -> Vec<i32> {
        let fx = keys.iter().flat_map(|k| {
            let (swallow, fx) = from.local_key(k.unsigned_abs() as u16, *k > 0, false);
            assert!(swallow);
            fx
        });
        fx.map(|f| match f {
            Fx::Send(Msg::Key { hid, down, .. }) => if down { hid as i32 } else { -(hid as i32) },
            f => panic!("{f:?}"),
        })
        .collect()
    }

    #[test]
    fn cmd_is_win_except_for_shortcuts() {
        const CMD: i32 = 0xE3;
        const CTRL: i32 = 0xE0;
        const SHIFT: i32 = 0xE1;
        let [c, e, z, tab] = [0x06, 0x08, 0x1D, 0x2B];
        let (_, mut m) = pair(-1512.0, 0.0);
        assert!(m.local_move((1511.5, 500.0), 9.0, 0.0).0 && m.remote);
        // Alone: the Start menu. With an ordinary key: Win+E.
        assert_eq!(typed(&mut m, &[CMD, -CMD]), [CMD, -CMD]);
        assert_eq!(typed(&mut m, &[CMD, e, -e, -CMD]), [CMD, e, -e, -CMD]);
        // Cmd+C is Ctrl+C and never touches Win, so no Start menu.
        assert_eq!(typed(&mut m, &[CMD, c, -c, -CMD]), [CTRL, c, -c, -CTRL]);
        assert_eq!(typed(&mut m, &[CMD, c, -CMD, -c]), [CTRL, c, -CTRL, -c]);
        assert_eq!(typed(&mut m, &[SHIFT, CMD, z, -z, -CMD, -SHIFT]), [SHIFT, CTRL, z, -z, -CTRL, -SHIFT]);
        // Changing over while Cmd stays down.
        assert_eq!(typed(&mut m, &[CMD, c, -c, tab, -tab, c, -c, -CMD]), [CTRL, c, -c, -CTRL, CMD, tab, -tab, -CMD, CTRL, c, -c, -CTRL]);
        // Ctrl stays Ctrl.
        assert_eq!(typed(&mut m, &[CTRL, c, -c, -CTRL]), [CTRL, c, -c, -CTRL]);
        // Cmd+click.
        assert!(typed(&mut m, &[CMD]).is_empty());
        let fx = m.local_button(0, true).1;
        assert_eq!(fx[0], Fx::Send(Msg::Key { hid: 0xE0, down: true, repeat: false }));
        m.local_button(0, false);
        assert_eq!(typed(&mut m, &[-CMD]), [-CTRL]);
        // Coming back in the middle leaves nothing behind for the next visit.
        typed(&mut m, &[CMD, c]);
        m.disconnect();
        assert!(m.chord.is_none() && !m.tap);
    }

    #[test]
    fn keyboards_follow_the_pointer_in_use() {
        let (mut w, mut m) = pair(-1512.0, 0.0);
        let a = 0x04;
        assert!(!m.local_key(a, true, false).0 && !m.local_key(a, false, false).0);
        // The Windows mouse moves on Windows: the Mac keyboard types there, its pointer stays free.
        let (swallow, fx) = w.local_move((900.0, 900.0), 60.0, 0.0);
        assert!(!swallow && fx.contains(&Fx::Send(Msg::Focus)));
        deliver(&fx, &mut m);
        assert!(m.away && !m.remote && !w.away);
        let (swallow, fx) = m.local_key(a, true, false);
        assert!(swallow);
        assert_eq!(deliver(&fx, &mut w), [Fx::Key { hid: a, down: true, repeat: false }]);
        // Announced once, not on every motion.
        assert!(w.local_move((960.0, 900.0), 60.0, 0.0).1.is_empty());
        // A palm on the trackpad changes nothing; using it brings both keyboards back.
        assert!(m.local_move((500.0, 500.0), 6.0, 0.0).1.is_empty() && m.away);
        let fx = m.local_move((500.0, 500.0), 30.0, 0.0).1;
        assert!(!m.away);
        assert!(deliver(&fx, &mut w).contains(&Fx::Key { hid: a, down: false, repeat: false }));
        assert!(w.away && !m.local_key(a, false, false).0);
        assert_eq!(deliver(&w.local_key(a, true, false).1, &mut m), [Fx::Key { hid: a, down: true, repeat: false }]);
        // A click counts at once.
        deliver(&w.local_button(0, true).1, &mut m);
        assert!(!w.away && m.away);
        // The emergency hotkey returns each keyboard to its own computer.
        let fx = m.take_back();
        deliver(&fx, &mut w);
        assert!(!m.away && !w.away && !w.peer_away);
        deliver(&w.local_button(0, true).1, &mut m);
        assert!(m.away);
        // Losing the connection gives the keyboard back.
        m.disconnect();
        assert!(!m.local_key(a, true, false).0);
    }

    #[test]
    fn idle_mac_cursor_hides_until_it_is_needed() {
        let (mut w, mut m) = pair(-1512.0, 0.0);
        let mut visit = |m: &mut Core| {
            let shown = deliver(&w.local_move((0.0, 900.0), -9.0, 0.0).1, m).contains(&Fx::Hide(false));
            let back = deliver(&w.local_move((0.0, 0.0), 900.0, 0.0).1, m);
            assert!(back.contains(&Fx::Hide(true)));
            assert!(!deliver(&back, &mut w).iter().any(|f| matches!(f, Fx::Hide(_))));
            shown
        };
        assert!(!visit(&mut m));
        // The Windows pointer comes back.
        assert!(visit(&mut m));
        // The slightest touch here, but only once.
        assert_eq!(m.local_move((500.0, 500.0), 0.0, 0.0).1, []);
        assert_eq!(m.local_move((500.0, 500.0), 1.0, 0.0).1, [Fx::Hide(false)]);
        assert_eq!(m.local_move((500.0, 500.0), 1.0, 0.0).1, []);
        // Losing the connection.
        visit(&mut m);
        assert!(m.disconnect().contains(&Fx::Hide(false)));
    }

    #[test]
    fn both_keyboards_follow_a_crossing_pointer() {
        let (mut w, mut m) = pair(-1512.0, 0.0);
        w.local_key(0xE1, true, false);
        let fx = w.local_move((0.0, 900.0), -9.0, 0.0).1;
        assert!(deliver(&fx, &mut m).contains(&Fx::Key { hid: 0xE1, down: true, repeat: false }));
        assert!(w.away && !m.away);
        // Back on Windows: now the Mac keyboard types there too.
        let back = deliver(&w.local_move((0.0, 0.0), 900.0, 0.0).1, &mut m);
        deliver(&back, &mut w);
        assert!(!w.away && m.away && !m.remote);
        // A key that was still on its way must not get stuck.
        assert!(m.receive(Msg::Key { hid: 0x04, down: true, repeat: false }).is_empty());
    }

    #[test]
    fn reverse_scroll_only_affects_the_peer_and_the_vertical_axis() {
        let (_, mut m) = pair(-1512.0, 0.0);
        m.reverse_scroll = true;
        assert_eq!(m.local_scroll(5.0, 30.0), (false, vec![]));
        m.local_move((1511.5, 500.0), 9.0, 0.0);
        assert_eq!(m.local_scroll(5.0, 30.0).1, [Fx::Send(Msg::Scroll { dx: 5.0, dy: -30.0 })]);
    }

    #[test]
    fn windows_keyboard_mirrors_the_rule() {
        let (mut w, _) = pair(-1512.0, 0.0);
        w.local_move((0.0, 900.0), -9.0, 0.0);
        assert_eq!(typed(&mut w, &[0xE0, 0x06, -0x06, -0xE0]), [0xE3, 0x06, -0x06, -0xE3]);
        assert_eq!(typed(&mut w, &[0xE3, 0x2B, -0x2B, -0xE3]), [0xE3, 0x2B, -0x2B, -0xE3]);
        assert_eq!(typed(&mut w, &[0xE0, 0x2B, -0x2B, -0xE0]), [0xE0, 0x2B, -0x2B, -0xE0]);
    }

    #[test]
    fn hotkeys() {
        let (mut w, mut m) = pair(-1512.0, 0.0);
        deliver(&w.local_move((0.0, 900.0), -9.0, 0.0).1, &mut m);
        for k in [0xE0, 0xE1, 0xE2] {
            deliver(&w.local_key(k, true, false).1, &mut m);
        }
        assert_eq!(w.local_key(KEY_L, true, false).1, vec![Fx::CycleLayout]);
        let (swallow, fx) = w.local_key(KEY_K, true, false);
        assert!(swallow && !w.remote);
        let got = deliver(&fx, &mut m);
        // Ctrl was held back, so only Shift and Alt had reached the peer.
        assert!(!m.controlled && got.iter().filter(|f| matches!(f, Fx::Key { down: false, .. })).count() == 2);
    }
}
