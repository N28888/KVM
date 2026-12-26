//! Connections: the Mac listens, Windows connects. One input session at a time, plus a bulk
//! connection that lives and dies with it.
use crate::layout::Os;
use crate::proto::{Bulk, Channel, Msg, Receiver, Sender, close, secure};
use crate::{app, clipboard, run_fx};
use std::io;
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const ACTIVE: Duration = Duration::from_secs(1);
const IDLE: Duration = Duration::from_secs(5);
/// At most 250 motion packets a second, whatever the mouse polling rate.
const MOVE_GAP: Duration = Duration::from_millis(4);

struct Session {
    id: u64,
    tx: mpsc::Sender<Msg>,
    stream: TcpStream,
}

static SESSION: Mutex<Option<Session>> = Mutex::new(None);
/// The address that worked last.
static LAST: Mutex<Option<SocketAddr>> = Mutex::new(None);
static NEXT: AtomicU64 = AtomicU64::new(1);

pub fn send(m: Msg) {
    if let Some(s) = &*SESSION.lock().unwrap() {
        let _ = s.tx.send(m);
    }
}

fn current() -> u64 {
    SESSION.lock().unwrap().as_ref().map_or(0, |s| s.id)
}

fn install(stream: &TcpStream) -> io::Result<(u64, mpsc::Receiver<Msg>)> {
    let (tx, rx) = mpsc::channel();
    let id = NEXT.fetch_add(1, SeqCst);
    let old = SESSION.lock().unwrap().replace(Session { id, tx, stream: stream.try_clone()? });
    if let Some(old) = old {
        close(&old.stream);
        clipboard::detach();
        let fx = app().core.lock().unwrap().disconnect();
        run_fx(fx);
    }
    Ok((id, rx))
}

fn ended(id: u64) {
    {
        let mut s = SESSION.lock().unwrap();
        if s.as_ref().is_none_or(|s| s.id != id) {
            return;
        }
        close(&s.take().unwrap().stream);
    }
    clipboard::detach();
    let fx = app().core.lock().unwrap().disconnect();
    run_fx(fx);
    crate::refresh();
}

fn hello() -> Msg {
    let c = app().core.lock().unwrap();
    Msg::Hello { os: c.os, displays: c.displays.clone(), layouts: c.layouts.clone() }
}

/// Merges neighbouring motion and scrolling; everything else keeps its place.
fn coalesce(batch: &mut Vec<Msg>, m: Msg) {
    match (batch.last_mut(), &m) {
        (Some(Msg::Move { dx, dy }), Msg::Move { dx: x, dy: y }) | (Some(Msg::Scroll { dx, dy }), Msg::Scroll { dx: x, dy: y }) => {
            *dx += x;
            *dy += y;
        }
        _ => batch.push(m),
    }
}

fn writer(rx: mpsc::Receiver<Msg>, mut tx: Sender, last_rx: Arc<Mutex<Instant>>, busy: impl Fn() -> bool) {
    let mut busy_since = None;
    let mut last_flush = Instant::now();
    let mut run = || -> io::Result<()> {
        let mut batch = vec![];
        loop {
            let interval = if busy() {
                busy_since.get_or_insert_with(Instant::now);
                ACTIVE
            } else {
                busy_since = None;
                IDLE
            };
            let heard = *last_rx.lock().unwrap();
            if busy_since.map_or(heard, |b| b.max(heard)).elapsed() > interval * 3 {
                return Err(io::ErrorKind::TimedOut.into());
            }
            match rx.recv_timeout(interval) {
                Ok(m) => {
                    if matches!(m, Msg::Move { .. }) {
                        thread::sleep(MOVE_GAP.saturating_sub(last_flush.elapsed()));
                    }
                    batch.push(m);
                    while let Ok(m) = rx.try_recv() {
                        coalesce(&mut batch, m);
                    }
                }
                Err(RecvTimeoutError::Timeout) => batch.push(Msg::Ping),
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
            for m in batch.drain(..) {
                tx.queue(&m)?;
            }
            tx.flush()?;
            last_flush = Instant::now();
        }
    };
    if let Err(e) = run() {
        crate::log!("writer: {e}");
    }
    close(&tx.stream);
}

fn input_session(mut tx: Sender, mut rx: Receiver) -> io::Result<()> {
    if Os::HERE == Os::Win {
        tx.send(&hello())?;
    }
    // For the listener this first message also proves the peer is not a replay.
    let Msg::Hello { os, displays, layouts } = rx.recv()? else { return Err(io::ErrorKind::InvalidData.into()) };
    if os == Os::HERE || !layouts.valid() {
        return Err(io::Error::other("the peer is not the other computer"));
    }
    if Os::HERE == Os::Mac {
        tx.send(&hello())?;
    }
    rx.stream.set_read_timeout(None)?;
    let (id, queue) = install(&rx.stream)?;
    let heard = Arc::new(Mutex::new(Instant::now()));
    let h = heard.clone();
    thread::spawn(move || {
        writer(queue, tx, h, || {
            let c = app().core.lock().unwrap();
            c.remote || c.controlled || c.away || c.peer_away
        })
    });
    crate::peer_joined(displays, layouts);
    if Os::HERE == Os::Win {
        thread::spawn(move || {
            while current() == id {
                if let Err(e) = connect(Channel::Bulk).and_then(|(tx, rx)| bulk_session(tx, rx)) {
                    crate::log!("bulk: {e}");
                }
                thread::sleep(Duration::from_secs(2));
            }
        });
    }
    let r = loop {
        match rx.recv::<Msg>() {
            Ok(m) => {
                *heard.lock().unwrap() = Instant::now();
                match m {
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
                }
            }
            Err(e) => break Err(e),
        }
    };
    ended(id);
    r
}

fn bulk_session(mut tx: Sender, mut rx: Receiver) -> io::Result<()> {
    if Os::HERE == Os::Win {
        tx.send(&Bulk::Hi)?;
    } else if rx.recv::<Bulk>()? != Bulk::Hi || current() == 0 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    rx.stream.set_read_timeout(None)?;
    // A sleeping disk on the other side may stall a transfer for a while.
    tx.stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    clipboard::session(tx, rx)
}

fn connect(ch: Channel) -> io::Result<(Sender, Receiver)> {
    let cfg = &app().cfg;
    let mut last = io::Error::from(io::ErrorKind::NotFound);
    let named = || (cfg.mac_host.as_str(), cfg.port).to_socket_addrs().into_iter().flatten().collect::<Vec<_>>();
    // The name may not resolve on every network; ask around then. The key still decides who we trust.
    let asked = || if ch == Channel::Input { crate::pair::discover(cfg.port).into_iter().map(|f| f.1).collect() } else { vec![] };
    let known: Vec<SocketAddr> = LAST.lock().unwrap().into_iter().collect();
    for addr in known.into_iter().chain(std::iter::once_with(named).flatten()).chain(std::iter::once_with(asked).flatten()) {
        match TcpStream::connect_timeout(&addr, Duration::from_secs(3)).and_then(|s| secure(s, &cfg.key, Some(ch))) {
            Ok((_, tx, rx)) => {
                *LAST.lock().unwrap() = Some(addr);
                return Ok((tx, rx));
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
    thread::spawn(move || match listener {
        Some(l) => {
            // Handshakes run one at a time with short timeouts, so strangers cannot pile up threads.
            for s in l.incoming() {
                match s.and_then(|s| secure(s, &app().cfg.key, None)) {
                    Ok((ch, tx, rx)) => {
                        thread::spawn(move || {
                            let r = if ch == Channel::Input { input_session(tx, rx) } else { bulk_session(tx, rx) };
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
            if let Err(e) = connect(Channel::Input).and_then(|(tx, rx)| input_session(tx, rx)) {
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

    #[test]
    fn motion_merges_but_order_survives() {
        let mut b = vec![];
        let mv = |d| Msg::Move { dx: d, dy: 0.0 };
        let click = Msg::Button { button: 0, down: true };
        for m in [mv(1.0), mv(2.0), click.clone(), mv(4.0)] {
            coalesce(&mut b, m);
        }
        assert_eq!(b, vec![mv(3.0), click, mv(4.0)]);
    }

    #[test]
    fn silent_peer_times_out_and_pings_flow() {
        let (s, c) = link([1; 32], [1; 32], Channel::Input);
        let ((_, stx, _srx), (_, _ctx, mut crx)) = (s.unwrap(), c.unwrap());
        let (_keep, q) = mpsc::channel();
        let t = Instant::now();
        let w = thread::spawn(move || writer(q, stx, Arc::new(Mutex::new(Instant::now())), || true));
        assert_eq!(crx.recv::<Msg>().unwrap(), Msg::Ping);
        w.join().unwrap();
        assert!((3..6).contains(&t.elapsed().as_secs()), "{:?}", t.elapsed());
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
    tx.send(&Msg::Hello { os: Os::Win, displays: win(), layouts: LayoutSet::default() }).unwrap();
    let Msg::Hello { displays, layouts, .. } = rx.recv().unwrap() else { panic!() };
    println!("mac: {displays:?}\n{layouts:?}");
    let until = Instant::now() + Duration::from_secs(12);
    match std::env::var("LIVE").as_deref() {
        Ok("move") => {
            tx.send(&Msg::Enter { id: displays[0].id.clone(), x: 0.5, y: 0.5 }).unwrap();
            for i in 0.. {
                let d = if i % 2 == 0 { 1.0 } else { -1.0 };
                tx.send(&Msg::Move { dx: d, dy: 0.0 }).unwrap();
                thread::sleep(MOVE_GAP);
                if Instant::now() > until {
                    break;
                }
            }
            tx.send(&Msg::Reset).unwrap();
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
                tx.send(&Msg::Ping).unwrap();
                thread::sleep(IDLE);
            }
        }
    }
}
