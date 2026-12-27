//! Connections: the Mac listens, Windows connects. One session at a time. It can run over several
//! links at once (Wi-Fi and a USB cable): one carries the input, the others stand by. A bulk
//! connection for the clipboard lives and dies with the session.
use crate::layout::Os;
use crate::proto::{Bulk, Channel, Frame, Msg, Receiver, Sender, close, secure};
use crate::{app, clipboard, run_fx};
use std::collections::VecDeque;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::io;
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const ACTIVE: Duration = Duration::from_secs(1);
const IDLE: Duration = Duration::from_secs(5);
/// At most 250 motion packets a second, whatever the mouse polling rate.
const MOVE_GAP: Duration = Duration::from_millis(4);
const MAX_LINKS: usize = 4;

/// Numbered messages the peer has not confirmed yet. After a link change they are sent again and
/// the peer skips what it already has, so nothing is lost or doubled.
struct Outbox {
    queue: VecDeque<Msg>,
    /// Number of the first message in the queue.
    first: u64,
    /// How many were sent on the current link, and on any link.
    sent: usize,
    ever: usize,
}

impl Outbox {
    /// Merges neighbouring motion and scrolling that never left; everything else keeps its place.
    fn push(&mut self, m: Msg) {
        if self.queue.len() > self.ever {
            match (self.queue.back_mut(), &m) {
                (Some(Msg::Move { dx, dy }), Msg::Move { dx: x, dy: y }) | (Some(Msg::Scroll { dx, dy }), Msg::Scroll { dx: x, dy: y }) => {
                    *dx += x;
                    *dy += y;
                    return;
                }
                _ => {}
            }
        }
        self.queue.push_back(m);
    }

    /// The peer has everything up to `ack`.
    fn acked(&mut self, ack: u64) {
        let n = ((ack + 1).saturating_sub(self.first) as usize).min(self.ever);
        self.queue.drain(..n);
        self.first += n as u64;
        self.sent = self.sent.saturating_sub(n);
        self.ever -= n;
    }

    fn take(&mut self) -> Vec<(u64, Msg)> {
        let from = self.sent;
        self.sent = self.queue.len();
        self.ever = self.sent;
        (self.first + from as u64..).zip(self.queue.range(from..).cloned()).collect()
    }
}

struct Link {
    id: u64,
    wired: bool,
    stream: TcpStream,
    wake: Arc<Condvar>,
    /// Tell the peer to use this link as well.
    announce: bool,
}

struct Session {
    id: u64,
    links: Vec<Link>,
    active: u64,
    out: Outbox,
    /// Number of the last message taken from the peer.
    got: u64,
}

impl Session {
    fn activate(&mut self, link: u64, announce: bool) {
        if self.active == link {
            return;
        }
        self.active = link;
        self.out.sent = 0;
        if let Some(l) = self.links.iter_mut().find(|l| l.id == link) {
            l.announce = announce;
            l.wake.notify_all();
        }
    }
}

struct Hub {
    /// Windows chooses the link; the Mac follows.
    leads: bool,
    session: Mutex<Option<Session>>,
    /// Held while a message takes effect, so that links cannot overtake each other.
    turn: Mutex<()>,
    /// This computer is asleep, or awake with its lid shut to check mail and the like.
    paused: AtomicBool,
}

static HUB: Hub = Hub { leads: cfg!(windows), session: Mutex::new(None), turn: Mutex::new(()), paused: AtomicBool::new(false) };
/// The address that worked last.
static LAST: Mutex<Option<SocketAddr>> = Mutex::new(None);
static NEXT: AtomicU64 = AtomicU64::new(1);

pub fn send(m: Msg) {
    HUB.send(m);
}

/// Lets go of the peer before this computer sleeps and refuses it until it wakes.
pub fn pause(on: bool) {
    crate::log!("{}", if on { "going to sleep" } else { "awake" });
    if HUB.pause(on) {
        dropped();
    }
    crate::refresh();
}

/// Closes the links of a session that is over. Returns whether there was one.
fn end(old: Option<Session>) -> bool {
    for l in old.iter().flat_map(|o| &o.links) {
        close(&l.stream);
        l.wake.notify_all();
    }
    old.is_some()
}

/// Does the input travel over the cable? None when not connected.
pub fn wired() -> Option<bool> {
    let g = HUB.session.lock().unwrap();
    let s = g.as_ref()?;
    Some(s.links.iter().any(|l| l.id == s.active && l.wired))
}

impl Hub {
    fn send(&self, m: Msg) {
        if let Some(s) = &mut *self.session.lock().unwrap() {
            s.out.push(m);
            if let Some(l) = s.links.iter().find(|l| l.id == s.active) {
                l.wake.notify_all();
            }
        }
    }

    /// Returns whether this ended a session.
    fn pause(&self, on: bool) -> bool {
        self.paused.store(on, SeqCst);
        let _turn = self.turn.lock().unwrap();
        on && end(self.session.lock().unwrap().take())
    }

    fn check_awake(&self) -> io::Result<()> {
        if self.paused.load(SeqCst) { Err(io::Error::other("asleep")) } else { Ok(()) }
    }

    fn current(&self) -> u64 {
        self.session.lock().unwrap().as_ref().map_or(0, |s| s.id)
    }

    /// Adds a link to session `id`, or starts that session with it. Returns the link and whether
    /// an older session had to go.
    fn add(&self, id: u64, new: bool, wired: bool, stream: &TcpStream) -> io::Result<(u64, bool)> {
        let link = Link { id: NEXT.fetch_add(1, SeqCst), wired, stream: stream.try_clone()?, wake: Arc::default(), announce: false };
        let lid = link.id;
        let mut g = self.session.lock().unwrap();
        self.check_awake()?;
        if new {
            let out = Outbox { queue: VecDeque::new(), first: 1, sent: 0, ever: 0 };
            return Ok((lid, end(g.replace(Session { id, links: vec![link], active: lid, out, got: 0 }))));
        }
        let Some(s) = g.as_mut().filter(|s| s.id == id && s.links.len() < MAX_LINKS) else {
            return Err(io::Error::other("the session is gone"));
        };
        s.links.push(link);
        if self.leads && wired {
            s.activate(lid, true);
        }
        Ok((lid, false))
    }

    /// Returns whether that was the last link, which ends the session.
    fn remove(&self, id: u64, link: u64) -> bool {
        let mut g = self.session.lock().unwrap();
        let Some(s) = g.as_mut().filter(|s| s.id == id) else { return false };
        s.links.retain(|l| {
            if l.id == link {
                close(&l.stream);
            }
            l.id != link
        });
        let Some(next) = s.links.iter().max_by_key(|l| l.wired).map(|l| l.id) else {
            *g = None;
            return true;
        };
        if s.active == link {
            s.activate(next, self.leads);
        }
        false
    }

    /// Sends on one link until it fails or is dropped. A link that stands by only sends pings.
    fn write(&self, id: u64, link: u64, tx: &mut Sender, heard: &Mutex<Instant>, busy: impl Fn() -> bool) -> io::Result<()> {
        let mut busy_since = None;
        let mut last_flush = Instant::now();
        let mut rested = false;
        loop {
            let busy = busy();
            let mut g = self.session.lock().unwrap();
            let Some(s) = g.as_mut().filter(|s| s.id == id) else { return Ok(()) };
            let (active, got) = (s.active == link, s.got);
            let Some(l) = s.links.iter_mut().find(|l| l.id == link) else { return Ok(()) };
            let interval = if busy && active {
                busy_since.get_or_insert_with(Instant::now);
                ACTIVE
            } else {
                busy_since = None;
                IDLE
            };
            let last = *heard.lock().unwrap();
            if busy_since.map_or(last, |b| b.max(last)).elapsed() > interval * 3 {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let mut batch: Vec<Frame> = vec![];
            if std::mem::take(&mut l.announce) {
                batch.push((0, got, Msg::Use));
            }
            if active && s.out.queue.len() > s.out.sent {
                let gap = MOVE_GAP.saturating_sub(last_flush.elapsed());
                if batch.is_empty() && !rested && !gap.is_zero() && matches!(s.out.queue[s.out.sent], Msg::Move { .. }) {
                    drop(g);
                    thread::sleep(gap);
                    rested = true;
                    continue;
                }
                batch.extend(s.out.take().into_iter().map(|(n, m)| (n, got, m)));
            }
            if batch.is_empty() {
                let left = interval.saturating_sub(last_flush.elapsed());
                if !left.is_zero() {
                    let wake = l.wake.clone();
                    drop(wake.wait_timeout(g, left).unwrap());
                    continue;
                }
                batch.push((0, got, Msg::Ping));
            }
            drop(g);
            for f in &batch {
                tx.queue(f)?;
            }
            tx.flush()?;
            last_flush = Instant::now();
            rested = false;
        }
    }

    /// Runs one link until it fails.
    fn run(&'static self, (id, link): (u64, u64), mut tx: Sender, mut rx: Receiver, busy: impl Fn() -> bool + Send + 'static, take: impl Fn(Msg)) -> io::Error {
        let heard = Arc::new(Mutex::new(Instant::now()));
        let h = heard.clone();
        thread::spawn(move || {
            if let Err(e) = self.write(id, link, &mut tx, &h, busy) {
                crate::log!("writer: {e}");
            }
            close(&tx.stream);
        });
        loop {
            let (n, ack, m) = match rx.recv::<Frame>() {
                Ok(f) => f,
                Err(e) => return e,
            };
            *heard.lock().unwrap() = Instant::now();
            let _turn = self.turn.lock().unwrap();
            {
                let mut g = self.session.lock().unwrap();
                let Some(s) = g.as_mut().filter(|s| s.id == id) else { return io::Error::other("replaced") };
                s.out.acked(ack);
                if m == Msg::Use {
                    s.activate(link, false);
                    drop(g);
                    crate::refresh();
                    continue;
                }
                // 0 = not numbered; anything else out of line came over another link already.
                if n != s.got + 1 {
                    continue;
                }
                s.got = n;
            }
            take(m);
        }
    }
}

fn dropped() {
    clipboard::detach();
    let fx = app().core.lock().unwrap().disconnect();
    run_fx(fx);
}

fn hello(session: u64, new: bool, wired: bool) -> Msg {
    let c = app().core.lock().unwrap();
    Msg::Hello { os: c.os, displays: c.displays.clone(), layouts: c.layouts.clone(), session, new, wired }
}

fn input_link(mut tx: Sender, mut rx: Receiver, over_usb: bool) -> io::Result<()> {
    /// One at a time, so that two links cannot both start a session.
    static JOIN: Mutex<()> = Mutex::new(());
    let joining = JOIN.lock().unwrap();
    // Before any hello, or the peer would take us for connected.
    HUB.check_awake()?;
    let mut ask = (0, false, over_usb);
    if Os::HERE == Os::Win {
        let now = HUB.current();
        // Any unpredictable number; it only has to differ from earlier sessions.
        ask = if now == 0 { (RandomState::new().build_hasher().finish() | 1, true, over_usb) } else { (now, false, over_usb) };
        tx.send(&(0u64, 0u64, hello(ask.0, ask.1, ask.2)))?;
    }
    // For the listener this first message also proves the peer is not a replay.
    let (_, _, Msg::Hello { os, displays, layouts, session, new, wired }) = rx.recv::<Frame>()? else { return Err(io::ErrorKind::InvalidData.into()) };
    if os == Os::HERE || !layouts.valid() {
        return Err(io::Error::other("the peer is not the other computer"));
    }
    if Os::HERE == Os::Mac {
        ask = (session, new, wired);
        if !new && HUB.current() != session {
            return Err(io::Error::other("the session is gone"));
        }
        tx.send(&(0u64, 0u64, hello(session, new, wired)))?;
    }
    rx.stream.set_read_timeout(None)?;
    let (id, new, wired) = ask;
    let (link, replaced) = HUB.add(id, new, wired, &rx.stream)?;
    if replaced {
        dropped();
    }
    if new {
        crate::peer_joined(displays, layouts);
        // Fell asleep in between.
        if HUB.current() != id {
            dropped();
        }
    }
    drop(joining);
    crate::log!("link up, {}", if wired { "USB" } else { "network" });
    crate::refresh();
    if new && Os::HERE == Os::Win {
        thread::spawn(move || {
            while HUB.current() == id {
                let r = connect(Channel::Bulk).and_then(|(tx, rx)| bulk_session(tx, rx));
                crate::log!("bulk: {r:?}");
                thread::sleep(Duration::from_millis(500));
            }
        });
    }
    #[cfg(windows)]
    if wired {
        // Transfers move to the cable too, but not in the middle of one.
        thread::spawn(move || {
            while HUB.current() == id && crate::usb::addr().is_some() && !clipboard::relink() {
                thread::sleep(Duration::from_secs(1));
            }
        });
    }
    let busy = || {
        let c = app().core.lock().unwrap();
        c.remote || c.controlled || c.away || c.peer_away
    };
    let e = HUB.run((id, link), tx, rx, busy, |m| match m {
        Msg::Ping => {}
        Msg::Displays(d) => {
            app().core.lock().unwrap().peer_displays = d;
            crate::refresh();
        }
        Msg::Layouts(l) => crate::peer_layouts(l),
        Msg::Identify => crate::platform::identify(),
        m => {
            let fx = app().core.lock().unwrap().receive(m);
            run_fx(fx);
        }
    });
    if HUB.remove(id, link) {
        dropped();
    }
    crate::refresh();
    Err(e)
}

fn bulk_session(mut tx: Sender, mut rx: Receiver) -> io::Result<()> {
    if Os::HERE == Os::Win {
        tx.send(&Bulk::Hi)?;
    } else if rx.recv::<Bulk>()? != Bulk::Hi || HUB.current() == 0 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    rx.stream.set_read_timeout(None)?;
    // A sleeping disk on the other side may stall a transfer for a while.
    tx.stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    clipboard::session(tx, rx)
}

fn dial(addr: &SocketAddr, ch: Channel) -> io::Result<(Sender, Receiver)> {
    TcpStream::connect_timeout(addr, Duration::from_secs(3)).and_then(|s| secure(s, &app().cfg.key, Some(ch))).map(|(_, tx, rx)| (tx, rx))
}

fn connect(ch: Channel) -> io::Result<(Sender, Receiver)> {
    let cfg = &app().cfg;
    #[cfg(windows)]
    if let Some(r) = crate::usb::addr().filter(|_| ch == Channel::Bulk).map(|a| dial(&a, ch)).filter(io::Result::is_ok) {
        return r;
    }
    let mut last = io::Error::from(io::ErrorKind::NotFound);
    let named = || (cfg.mac_host.as_str(), cfg.port).to_socket_addrs().into_iter().flatten().collect::<Vec<_>>();
    // The name may not resolve on every network; ask around then. The key still decides who we trust.
    let asked = || if ch == Channel::Input { crate::pair::discover(cfg.port).into_iter().map(|f| f.1).collect() } else { vec![] };
    let known: Vec<SocketAddr> = LAST.lock().unwrap().into_iter().collect();
    for addr in known.into_iter().chain(std::iter::once_with(named).flatten()).chain(std::iter::once_with(asked).flatten()) {
        match dial(&addr, ch) {
            Ok(l) => {
                *LAST.lock().unwrap() = Some(addr);
                return Ok(l);
            }
            Err(e) => {
                last = e;
                LAST.lock().unwrap().take_if(|a| *a == addr);
            }
        }
    }
    Err(last)
}

pub fn start(listener: Option<TcpListener>) {
    #[cfg(windows)]
    crate::usb::start(app().cfg.port, |addr| {
        if let Err(e) = dial(&addr, Channel::Input).and_then(|(tx, rx)| input_link(tx, rx, true)) {
            crate::log!("usb link: {e}");
        }
    });
    thread::spawn(move || match listener {
        Some(l) => {
            // Handshakes run one at a time with short timeouts, so strangers cannot pile up threads.
            for s in l.incoming() {
                match s.and_then(|s| secure(s, &app().cfg.key, None)) {
                    Ok((ch, tx, rx)) => {
                        thread::spawn(move || {
                            let r = if ch == Channel::Input { input_link(tx, rx, false) } else { bulk_session(tx, rx) };
                            crate::log!("{ch:?} session ended: {r:?}");
                        });
                    }
                    Err(e) => {
                        crate::log!("rejected: {e}");
                        thread::sleep(Duration::from_millis(100));
                    }
                }
            }
        }
        None => loop {
            if let Err(e) = connect(Channel::Input).and_then(|(tx, rx)| input_link(tx, rx, false)) {
                crate::log!("connection: {e}");
            }
            thread::sleep(Duration::from_secs(2));
        },
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::tests::link;
    use std::io::{Read, Write};

    #[test]
    fn motion_merges_but_order_survives() {
        let mv = |d| Msg::Move { dx: d, dy: 0.0 };
        let click = Msg::Button { button: 0, down: true };
        let mut o = Outbox { queue: VecDeque::new(), first: 1, sent: 0, ever: 0 };
        for m in [mv(1.0), mv(2.0), click.clone(), mv(4.0)] {
            o.push(m);
        }
        assert_eq!(o.take(), vec![(1, mv(3.0)), (2, click.clone()), (3, mv(4.0))]);
        // What has left keeps its content, even if it must be sent again.
        o.acked(1);
        o.sent = 0;
        o.push(mv(8.0));
        assert_eq!(o.take(), vec![(2, click), (3, mv(4.0)), (4, mv(8.0))]);
        o.acked(99);
        assert!(o.queue.is_empty() && o.first == 5);
    }

    fn hub(leads: bool) -> &'static Hub {
        Box::leak(Box::new(Hub { leads, session: Mutex::new(None), turn: Mutex::new(()), paused: AtomicBool::new(false) }))
    }

    #[test]
    fn silent_peer_times_out_and_pings_flow() {
        let (s, c) = link([1; 32], [1; 32], Channel::Input);
        let ((_, mut stx, srx), (_, _ctx, mut crx)) = (s.unwrap(), c.unwrap());
        let h = hub(false);
        let (l, _) = h.add(1, true, false, &srx.stream).unwrap();
        let t = Instant::now();
        let w = thread::spawn(move || h.write(1, l, &mut stx, &Mutex::new(Instant::now()), || true));
        assert_eq!(crx.recv::<Frame>().unwrap(), (0, 0, Msg::Ping));
        assert!(w.join().unwrap().is_err());
        assert!((3..6).contains(&t.elapsed().as_secs()), "{:?}", t.elapsed());
    }

    #[test]
    fn sleep_drops_the_peer_at_once_and_keeps_it_out() {
        let ((_, _tx, mut there), here) = {
            let (s, c) = link([1; 32], [1; 32], Channel::Input);
            (s.unwrap(), c.unwrap().2)
        };
        let h = hub(false);
        h.add(1, true, false, &here.stream).unwrap();
        let t = Instant::now();
        assert!(h.pause(true));
        assert!(there.recv::<Frame>().is_err() && t.elapsed() < Duration::from_secs(1));
        assert!(h.current() == 0 && h.check_awake().is_err());
        assert!(h.add(2, true, false, &here.stream).is_err());
        assert!(!h.pause(true) && !h.pause(false));
        h.add(3, true, false, &here.stream).unwrap();
        assert_eq!(h.current(), 3);
    }

    /// A link that swallows everything after `limit` bytes from the client, then closes: like a
    /// cable that is pulled with data still on its way.
    fn cable(limit: usize) -> (TcpStream, TcpStream) {
        let pair = || {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            let c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
            (c, l.accept().unwrap().0)
        };
        let ((win, mut a), (mut b, mac)) = (pair(), pair());
        let (mut a2, mut b2) = (a.try_clone().unwrap(), b.try_clone().unwrap());
        thread::spawn(move || {
            let (mut buf, mut seen) = ([0; 512], 0);
            while let Ok(n @ 1..) = a.read(&mut buf) {
                seen += n;
                if seen <= limit {
                    b.write_all(&buf[..n]).unwrap();
                } else if seen > limit + 2000 {
                    break;
                }
            }
            close(&a);
            close(&b);
        });
        thread::spawn(move || std::io::copy(&mut b2, &mut a2));
        (win, mac)
    }

    #[test]
    fn pulling_the_cable_loses_and_doubles_nothing() {
        let (win, mac) = (hub(true), hub(false));
        let (tx, got) = std::sync::mpsc::channel();
        let ends = Arc::new(AtomicU64::new(0));
        let join = |limit: usize, new: bool, wired: bool| {
            let (w, m) = cable(limit);
            let t = thread::spawn(move || secure(m, &[1; 32], None).unwrap());
            let (_, wtx, wrx) = secure(w, &[1; 32], Some(Channel::Input)).unwrap();
            let (_, mtx, mrx) = t.join().unwrap();
            for (h, ltx, lrx, side) in [(mac, mtx, mrx, 1u8), (win, wtx, wrx, 0)] {
                let (id, _) = h.add(7, new, wired, &lrx.stream).unwrap();
                let (tx, ends) = (tx.clone(), ends.clone());
                thread::spawn(move || {
                    h.run((7, id), ltx, lrx, || true, |m| tx.send((side, m)).unwrap());
                    ends.fetch_add(h.remove(7, id) as u64, SeqCst);
                });
            }
        };
        let key = |i: u32| Msg::Key { hid: i as u16, down: i % 2 == 0, repeat: false };
        join(usize::MAX, true, false);
        let feed = thread::spawn(move || {
            for i in 0..6000 {
                win.send(key(i));
                mac.send(key(i));
                if i % 8 == 0 {
                    thread::sleep(Duration::from_millis(1));
                }
            }
        });
        // Plugged in and pulled out again and again while both sides type.
        for i in 0..8 {
            join(3000 + i * 1777, false, true);
            let t = Instant::now();
            while win.session.lock().unwrap().as_ref().unwrap().links.len() > 1 {
                assert!(t.elapsed() < Duration::from_secs(10));
                thread::sleep(Duration::from_millis(1));
            }
        }
        feed.join().unwrap();
        let mut next = [0, 0];
        while next != [6000, 6000] {
            let (side, m) = got.recv_timeout(Duration::from_secs(5)).unwrap();
            let n = &mut next[side as usize];
            assert_eq!(m, key(*n));
            *n += 1;
        }
        assert!(got.recv_timeout(Duration::from_millis(100)).is_err());
        assert_eq!(ends.load(SeqCst), 0, "the session must survive");
        // The last link ends it.
        close(&win.session.lock().unwrap().as_ref().unwrap().links[0].stream);
        thread::sleep(Duration::from_millis(300));
        assert_eq!(ends.load(SeqCst), 2);
    }
}

/// Plays the Windows side against a running Mac app, for resource measurements:
/// KVM_DIR=<its folder> LIVE=idle|move|file cargo test --release live_peer -- --ignored
#[cfg(all(test, target_os = "macos"))]
#[test]
#[ignore]
fn live_peer() {
    use crate::layout::{LayoutSet, tests::win};
    use crate::proto::ClipKind;
    let cfg = crate::config::load().unwrap();
    let dial = |ch| secure(TcpStream::connect(("127.0.0.1", cfg.port)).unwrap(), &cfg.key, Some(ch)).unwrap();
    let (_, mut tx, mut rx) = dial(Channel::Input);
    let mut n = 0;
    let mut say = |m: Msg| {
        n += !matches!(m, Msg::Ping | Msg::Hello { .. }) as u64;
        tx.send(&(if m == Msg::Ping { 0 } else { n }, 0u64, m)).unwrap();
    };
    say(Msg::Hello { os: Os::Win, displays: win(), layouts: LayoutSet::default(), session: 1, new: true, wired: false });
    let (_, _, Msg::Hello { displays, layouts, .. }) = rx.recv::<Frame>().unwrap() else { panic!() };
    println!("mac: {displays:?}\n{layouts:?}");
    let until = Instant::now() + Duration::from_secs(12);
    match std::env::var("LIVE").as_deref() {
        Ok("move") => {
            say(Msg::Enter { id: displays[0].id.clone(), x: 0.5, y: 0.5 });
            for i in 0.. {
                let d = if i % 2 == 0 { 1.0 } else { -1.0 };
                say(Msg::Move { dx: d, dy: 0.0 });
                thread::sleep(MOVE_GAP);
                if Instant::now() > until {
                    break;
                }
            }
            say(Msg::Reset);
        }
        Ok("file") => {
            let (_, mut tx, mut rx) = dial(Channel::Bulk);
            tx.send(&Bulk::Hi).unwrap();
            let size = 1u64 << 30;
            tx.send(&Bulk::Offer { id: 1, kind: ClipKind::Files, size }).unwrap();
            while rx.recv::<Bulk>().unwrap() != (Bulk::Pull { id: 1 }) {}
            let t = Instant::now();
            tx.send(&Bulk::File { id: 1, path: vec!["big".into()], size }).unwrap();
            for _ in 0..size / 32768 {
                tx.send(&Bulk::Data { id: 1, bytes: vec![7; 32768] }).unwrap();
            }
            println!("1 GiB in {:?}", t.elapsed());
            // Not ok on purpose: the user's clipboard must stay untouched.
            tx.send(&Bulk::End { id: 1, ok: false }).unwrap();
            thread::sleep(Duration::from_secs(2));
        }
        _ => {
            while Instant::now() < until {
                say(Msg::Ping);
                thread::sleep(IDLE);
            }
        }
    }
}

/// The Mac's real entry point with two links and a cut transfer. On its own, because it needs the
/// whole app: KVM_DIR=<empty folder> cargo test two_links -- --ignored
#[cfg(all(test, target_os = "macos"))]
#[test]
#[ignore]
fn two_links() {
    use crate::layout::{LayoutSet, tests::win};
    use crate::proto::ClipKind;
    assert!(std::env::var_os("KVM_DIR").is_some(), "would touch the real settings");
    let cfg = crate::config::load().unwrap();
    let key = cfg.key;
    let core = crate::core::Core::new(Os::Mac, LayoutSet::default(), cfg.push, cfg.speed);
    assert!(crate::APP.set(crate::App { cfg, core: Mutex::new(core) }).is_ok());
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let to = l.local_addr().unwrap();
    start(Some(l));
    let dial = |ch| secure(TcpStream::connect(to).unwrap(), &key, Some(ch)).unwrap();
    let join = |session, new, wired| -> io::Result<(Sender, Receiver)> {
        let (_, mut tx, mut rx) = dial(Channel::Input);
        tx.send(&(0u64, 0u64, Msg::Hello { os: Os::Win, displays: win(), layouts: LayoutSet::default(), session, new, wired }))?;
        rx.recv::<Frame>().map(|_| (tx, rx))
    };
    let until = |what: &str, ok: &dyn Fn() -> bool| {
        let t = Instant::now();
        while !ok() {
            assert!(t.elapsed() < Duration::from_secs(3), "{what}");
            thread::sleep(Duration::from_millis(5));
        }
    };
    let screens = || app().core.lock().unwrap().peer_displays.len();
    let connected = || app().core.lock().unwrap().connected;
    let show = |n: usize| Msg::Displays(win().into_iter().cycle().take(n).collect());

    let (mut a, _ra) = join(5, true, false).unwrap();
    until("connected", &|| connected() && wired() == Some(false));
    a.send(&(1u64, 0u64, show(5))).unwrap();
    until("first link works", &|| screens() == 5);

    let bulk = || {
        let (_, mut tx, rx) = dial(Channel::Bulk);
        tx.send(&Bulk::Hi).unwrap();
        (tx, rx)
    };
    let (mut tx, mut rx) = bulk();
    tx.send(&Bulk::Offer { id: 3, kind: ClipKind::Image, size: 0 }).unwrap();
    assert_eq!(rx.recv::<Bulk>().unwrap(), Bulk::Pull { id: 3 });
    tx.send(&Bulk::Data { id: 3, bytes: vec![1; 9] }).unwrap();
    close(&tx.stream);
    let (_tx, mut rx) = bulk();
    assert_eq!(rx.recv::<Bulk>().unwrap(), Bulk::Pull { id: 3 }, "a cut transfer starts over");

    assert!(join(6, false, true).is_err(), "no such session");
    let (mut b, _rb) = join(5, false, true).unwrap();
    b.send(&(0u64, 0u64, Msg::Use)).unwrap();
    until("cable in use", &|| wired() == Some(true));
    b.send(&(1u64, 0u64, show(9))).unwrap(); // already seen
    b.send(&(2u64, 0u64, show(6))).unwrap();
    until("second link works", &|| screens() == 6);
    close(&b.stream);
    until("back to the network", &|| wired() == Some(false));
    a.send(&(3u64, 0u64, show(7))).unwrap();
    until("still the same session", &|| screens() == 7 && connected());
    close(&a.stream);
    until("over", &|| !connected() && wired().is_none());
}
