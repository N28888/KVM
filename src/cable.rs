//! TCP over the USB cable. The Mac's end is a network card (CDC-NCM); this end is a small network
//! stack inside KVM that carries connections made to a local port over to the Mac.
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp;
use smoltcp::time::Instant as Tick;
use smoltcp::wire::{EthernetAddress, IpCidr, Ipv6Address};
use std::collections::{BTreeMap, VecDeque};
use std::hash::{BuildHasher, Hasher, RandomState};
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::mpsc::{self, SyncSender};
use std::thread;
use std::time::{Duration, Instant};

const HW: [u8; 6] = [0x02, 0x4B, 0x56, 0x4D, 0x00, 0x01];
const IP: Ipv6Address = Ipv6Address::new(0xFE80, 0, 0, 0, 0x4B, 0x56FF, 0xFE4D, 1);
const CHUNK: usize = 32 << 10;
const BUFFER: usize = 256 << 10;

// ---- NCM transfer blocks (16-bit format) ----

/// What the Mac accepts: block size, frames per block (0 = any), and payload offset % div == rem.
#[derive(Clone, Copy)]
pub struct Limits {
    pub size: usize,
    pub frames: usize,
    pub div: usize,
    pub rem: usize,
}

pub fn pack(frames: &[Vec<u8>], seq: &mut u16, l: Limits) -> Vec<Vec<u8>> {
    let align = |n: usize| (n..).find(|n| n % l.div.max(1) == l.rem % l.div.max(1)).unwrap();
    let most = if l.frames == 0 { 32 } else { l.frames.min(32) };
    let mut blocks = vec![];
    let mut rest = frames;
    while !rest.is_empty() {
        // Header, then the table with an empty entry at its end, then the frames.
        let (mut n, mut places) = (0, vec![]);
        while n < rest.len().min(most) {
            let mut end = 12 + 8 + 4 * (n + 2);
            let new: Vec<usize> = rest[..=n].iter().map(|f| { let at = align(end); end = at + f.len(); at }).collect();
            if n > 0 && end >= l.size.min(65536) {
                break;
            }
            (n, places) = (n + 1, new);
        }
        let end = places[n - 1] + rest[n - 1].len();
        let mut b = b"NCMH".to_vec();
        let table = (8 + 4 * (n + 1)) as u16;
        b.extend([12, *seq, end as u16, 12].iter().flat_map(|v| v.to_le_bytes()));
        b.extend(b"NCM0");
        b.extend([table, 0].iter().flat_map(|v| v.to_le_bytes()));
        for (at, f) in places.iter().zip(rest) {
            b.extend([*at as u16, f.len() as u16].iter().flat_map(|v| v.to_le_bytes()));
        }
        b.extend([0; 4]);
        for (at, f) in places.iter().zip(rest) {
            b.resize(*at, 0);
            b.extend(f);
        }
        *seq = seq.wrapping_add(1);
        blocks.push(b);
        rest = &rest[n..];
    }
    blocks
}

/// Frames in a block; anything malformed ends the walk.
pub fn unpack(b: &[u8]) -> Vec<&[u8]> {
    let u16le = |at: usize| Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?) as usize);
    let mut out = vec![];
    let mut table = if b.starts_with(b"NCMH") { u16le(10).unwrap_or(0) } else { 0 };
    for _ in 0..16 {
        if table == 0 || b.get(table..table + 4) != Some(b"NCM0") {
            break;
        }
        let end = table + u16le(table + 4).unwrap_or(0);
        for p in (table + 8..end).step_by(4) {
            let (Some(at @ 1..), Some(len @ 1..)) = (u16le(p), u16le(p + 2)) else { break };
            out.extend(b.get(at..at + len));
        }
        table = u16le(table + 6).unwrap_or(0);
    }
    out
}

// ---- Finding the Mac ----

/// Ping to everyone on the cable; any answer or question carries the Mac's link-local address.
fn ping_all() -> Vec<u8> {
    let to = Ipv6Address::new(0xFF02, 0, 0, 0, 0, 0, 0, 1).octets();
    let mut body = [128u8, 0, 0, 0, 0x4B, 0x56, 0, 1];
    let words = [&IP.octets()[..], &to, &[0, 0, 0, 8, 0, 0, 0, 58], &body].concat();
    let sum: u32 = words.chunks(2).map(|c| u16::from_be_bytes([c[0], c[1]]) as u32).sum();
    let sum = (sum & 0xFFFF) + (sum >> 16);
    body[2..4].copy_from_slice(&(!((sum + (sum >> 16)) as u16)).to_be_bytes());
    [&[0x33, 0x33, 0, 0, 0, 1][..], &HW, &[0x86, 0xDD, 0x60, 0, 0, 0, 0, 8, 58, 255], &IP.octets(), &to, &body].concat()
}

fn sender(f: &[u8]) -> Option<Ipv6Address> {
    let ip: [u8; 16] = f.get(22..38)?.try_into().ok()?;
    (f[12..14] == [0x86, 0xDD] && ip[..2] == [0xFE, 0x80]).then(|| ip.into())
}

// ---- Network card ----

#[derive(Default)]
struct Nic {
    rx: VecDeque<Vec<u8>>,
    tx: Vec<Vec<u8>>,
}

struct Rx(Vec<u8>);
struct Tx<'a>(&'a mut Vec<Vec<u8>>);

impl RxToken for Rx {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

impl TxToken for Tx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut b = vec![0; len];
        let r = f(&mut b);
        self.0.push(b);
        r
    }
}

impl Device for Nic {
    type RxToken<'a> = Rx;
    type TxToken<'a> = Tx<'a>;
    fn receive(&mut self, _: Tick) -> Option<(Rx, Tx<'_>)> {
        self.rx.pop_front().map(|f| (Rx(f), Tx(&mut self.tx)))
    }
    fn transmit(&mut self, _: Tick) -> Option<Tx<'_>> {
        // Leaves the rest for the next round, so incoming frames are not kept waiting.
        (self.tx.len() < 64).then_some(Tx(&mut self.tx))
    }
    fn capabilities(&self) -> DeviceCapabilities {
        let mut c = DeviceCapabilities::default();
        c.medium = Medium::Ethernet;
        c.max_transmission_unit = 1514;
        c
    }
}

fn interface(nic: &mut Nic, hw: [u8; 6], ip: Ipv6Address) -> Interface {
    let mut c = Config::new(EthernetAddress(hw).into());
    c.random_seed = RandomState::new().build_hasher().finish();
    let mut i = Interface::new(c, nic, Tick::now());
    i.update_ip_addrs(|a| a.push(IpCidr::new(ip.into(), 64)).unwrap());
    i
}

fn socket() -> tcp::Socket<'static> {
    let mut s = tcp::Socket::new(tcp::SocketBuffer::new(vec![0; BUFFER]), tcp::SocketBuffer::new(vec![0; BUFFER]));
    s.set_nagle_enabled(false);
    s.set_timeout(Some(smoltcp::time::Duration::from_secs(5)));
    // Without this the timeout also ends connections that merely have nothing to say.
    s.set_keep_alive(Some(smoltcp::time::Duration::from_secs(2)));
    s
}

// ---- Bridge ----

pub enum Ev {
    /// A transfer block from the Mac.
    Block(Vec<u8>),
    /// A connection to carry over.
    New(TcpStream),
    Data(u64, Vec<u8>),
    /// The local side took the last chunk.
    Room(u64),
    End(u64),
    /// The cable is gone.
    Lost,
}

/// One carried connection. Each direction has one chunk in flight, so a slow end slows the other
/// end instead of filling memory or holding up other connections.
struct Conn {
    handle: SocketHandle,
    local: TcpStream,
    /// Lets the local reader fetch the next chunk.
    more: SyncSender<()>,
    out: SyncSender<Vec<u8>>,
    pending: Vec<u8>,
    writing: bool,
    ended: bool,
    was_up: bool,
}

impl Drop for Conn {
    fn drop(&mut self) {
        let _ = self.local.shutdown(Shutdown::Both);
    }
}

impl Conn {
    fn new(id: u64, handle: SocketHandle, local: TcpStream, ev: &mpsc::Sender<Ev>) -> io::Result<Conn> {
        local.set_nodelay(true)?;
        let (mut from, mut to) = (local.try_clone()?, local.try_clone()?);
        let (more, next) = mpsc::sync_channel(1);
        let (out, chunks) = mpsc::sync_channel::<Vec<u8>>(1);
        let e = ev.clone();
        thread::spawn(move || {
            let mut buf = vec![0; CHUNK];
            while let Ok(n @ 1..) = from.read(&mut buf) {
                if e.send(Ev::Data(id, buf[..n].to_vec())).is_err() || next.recv().is_err() {
                    return;
                }
            }
            let _ = e.send(Ev::End(id));
        });
        let e = ev.clone();
        thread::spawn(move || {
            for c in chunks {
                let ok = to.write_all(&c).is_ok();
                if e.send(if ok { Ev::Room(id) } else { Ev::End(id) }).is_err() || !ok {
                    return;
                }
            }
        });
        Ok(Conn { handle, local, more, out, pending: vec![], writing: false, ended: false, was_up: false })
    }

    /// Moves what can be moved. Returns whether the connection is finished.
    fn pump(&mut self, s: &mut tcp::Socket) -> bool {
        self.was_up |= s.may_send();
        if !self.pending.is_empty() && s.can_send() {
            let n = s.send_slice(&self.pending).unwrap_or(0);
            self.pending.drain(..n);
            if self.pending.is_empty() {
                let _ = self.more.try_send(());
            }
        }
        if !self.writing && s.can_recv() {
            let data = s.recv(|b| { let n = b.len().min(CHUNK); (n, b[..n].to_vec()) }).unwrap_or_default();
            self.writing = self.out.try_send(data).is_ok();
        }
        !s.is_open()
            || (self.was_up && !s.may_recv() && !s.can_recv() && !self.writing)
            || (self.ended && self.pending.is_empty() && s.send_queue() == 0)
    }
}

/// Carries connections until the cable is gone. `up` tells whether the Mac can be reached.
pub fn run(events: &mpsc::Receiver<Ev>, ev: &mpsc::Sender<Ev>, port: u16, mut send: impl FnMut(&[Vec<u8>]) -> io::Result<()>, up: impl Fn(bool)) -> io::Result<()> {
    let mut nic = Nic::default();
    let mut iface = interface(&mut nic, HW, IP);
    let mut sockets = SocketSet::new(vec![]);
    let mut conns: BTreeMap<u64, Conn> = BTreeMap::new();
    let (mut mac, mut next_ping, mut next_id) = (None, Instant::now(), 0u64);
    // The Mac may still remember ports from before the cable was pulled.
    let ports = RandomState::new().build_hasher().finish() % 10_000;
    loop {
        if mac.is_none() && Instant::now() >= next_ping {
            nic.tx.push(ping_all());
            next_ping = Instant::now() + Duration::from_secs(1);
        }
        iface.poll(Tick::now(), &mut nic, &mut sockets);
        let mut done = vec![];
        for (id, c) in &mut conns {
            let s = sockets.get_mut::<tcp::Socket>(c.handle);
            if c.pump(s) {
                s.abort();
                done.push(*id);
            }
        }
        iface.poll(Tick::now(), &mut nic, &mut sockets);
        for id in done {
            let c = conns.remove(&id).unwrap();
            sockets.remove(c.handle);
            if !c.was_up && mac.take().is_some() {
                // Its address may have changed: look again.
                up(false);
            }
        }
        if !nic.tx.is_empty() {
            send(&nic.tx)?;
            nic.tx.clear();
        }
        let mut wait = iface.poll_delay(Tick::now(), &sockets).map_or(Duration::from_secs(3600), Into::into);
        if mac.is_none() {
            wait = wait.min(next_ping.saturating_duration_since(Instant::now()));
        }
        let mut first = events.recv_timeout(wait).ok();
        while let Some(e) = first.take().or_else(|| events.try_recv().ok()) {
            match e {
                Ev::Lost => return Ok(()),
                Ev::Block(b) => {
                    for f in unpack(&b) {
                        if mac.is_none() {
                            mac = sender(f);
                            if mac.is_some() {
                                up(true);
                            }
                        }
                        nic.rx.push_back(f.to_vec());
                    }
                }
                Ev::New(local) => {
                    let Some(to) = mac else { continue };
                    next_id += 1;
                    let mut s = socket();
                    let from = 49152 + ((ports + next_id) % 16_000) as u16;
                    if s.connect(iface.context(), (to, port), from).is_err() {
                        continue;
                    }
                    let handle = sockets.add(s);
                    match Conn::new(next_id, handle, local, ev) {
                        Ok(c) => drop(conns.insert(next_id, c)),
                        Err(_) => drop(sockets.remove(handle)),
                    }
                }
                Ev::Data(id, d) => {
                    if let Some(c) = conns.get_mut(&id) {
                        c.pending = d;
                    }
                }
                Ev::Room(id) => {
                    if let Some(c) = conns.get_mut(&id) {
                        c.writing = false;
                    }
                }
                Ev::End(id) => {
                    if let Some(c) = conns.get_mut(&id) {
                        c.ended = true;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    const LIMITS: Limits = Limits { size: 32764, frames: 0, div: 4, rem: 0 };

    #[test]
    fn blocks_round_trip_and_survive_garbage() {
        let frames: Vec<Vec<u8>> = (0..90).map(|i| vec![i as u8; 14 + i * 37 % 1500]).collect();
        for l in [LIMITS, Limits { div: 32, rem: 14, ..LIMITS }, Limits { size: 2048, frames: 3, ..LIMITS }, Limits { div: 0, ..LIMITS }] {
            let mut seq = 65535;
            let blocks = pack(&frames, &mut seq, l);
            assert_eq!(blocks.iter().flat_map(|b| unpack(b)).collect::<Vec<_>>(), frames);
            assert!(blocks.iter().all(|b| b.len() < l.size && (l.frames == 0 || unpack(b).len() <= l.frames)));
            assert_eq!(seq as usize, blocks.len() - 1);
        }
        let mut b = pack(&frames[..1], &mut 0, LIMITS).remove(0);
        for cut in 0..b.len() {
            assert!(unpack(&b[..cut]).is_empty());
        }
        b[18] = 12; // the next table is this one again
        assert_eq!(unpack(&b).len(), 16);
    }

    #[test]
    fn ping_checksum_is_right() {
        let f = ping_all();
        assert_eq!((f.len(), sender(&f)), (62, Some(IP)));
        let sum: u32 = [&f[22..], &[0, 58, 0, 8]].concat().chunks(2).map(|c| u16::from_be_bytes([c[0], c[1]]) as u32).sum();
        assert_eq!(sum % 0xFFFF, 0);
    }

    /// Plays the Mac: a second stack that echoes on port 47800.
    fn mac(blocks: mpsc::Receiver<Vec<u8>>, to: mpsc::Sender<Ev>) {
        let mut nic = Nic::default();
        let mut i = interface(&mut nic, [2, 0, 0, 0, 0, 9], Ipv6Address::new(0xFE80, 0, 0, 0, 0, 0, 0, 9));
        let mut set = SocketSet::new(vec![]);
        let hs = [0; 2].map(|_| {
            let mut s = socket();
            // A real Mac neither gives up on a quiet connection nor keeps it busy.
            s.set_timeout(None);
            s.set_keep_alive(None);
            s.listen(47800).unwrap();
            set.add(s)
        });
        let mut seq = 0;
        // This stack does not answer pings; a real Mac does. Only the sender's address matters.
        let mut hello = ping_all();
        hello[22..38].copy_from_slice(&Ipv6Address::new(0xFE80, 0, 0, 0, 0, 0, 0, 9).octets());
        nic.tx.push(hello);
        loop {
            match blocks.recv_timeout(Duration::from_millis(2)) {
                Ok(b) => nic.rx.extend(unpack(&b).into_iter().map(<[u8]>::to_vec)),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(_) => return,
            }
            i.poll(Tick::now(), &mut nic, &mut set);
            for h in hs {
                let s = set.get_mut::<tcp::Socket>(h);
                let room = s.send_capacity() - s.send_queue();
                if s.can_recv() && s.can_send() {
                    let d = s.recv(|b| { let n = b.len().min(room); (n, b[..n].to_vec()) }).unwrap();
                    assert_eq!(s.send_slice(&d).unwrap(), d.len());
                }
            }
            i.poll(Tick::now(), &mut nic, &mut set);
            // Real links lose nothing, but the stack must cope if they do.
            for b in pack(&std::mem::take(&mut nic.tx), &mut seq, LIMITS).into_iter().filter(|_| seq % 50 != 7) {
                if to.send(Ev::Block(b)).is_err() {
                    return;
                }
            }
        }
    }

    /// A bridge to that Mac, and a way to open connections over it.
    fn bridge() -> (mpsc::Sender<Ev>, thread::JoinHandle<io::Result<()>>, impl Fn() -> TcpStream) {
        let (ev, events) = mpsc::channel();
        let (wire, blocks) = mpsc::channel();
        let (reach, reached) = mpsc::channel();
        let e = ev.clone();
        thread::spawn(move || mac(blocks, e));
        let e = ev.clone();
        let bridge = thread::spawn(move || {
            let mut seq = 0;
            let send = |f: &[Vec<u8>]| {
                pack(f, &mut seq, LIMITS).into_iter().for_each(|b| wire.send(b).unwrap());
                Ok(())
            };
            run(&events, &e, 47800, send, move |on| reach.send(on).unwrap())
        });
        assert!(reached.recv_timeout(Duration::from_secs(5)).unwrap());
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let e = ev.clone();
        let open = move || {
            let c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
            c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            e.send(Ev::New(l.accept().unwrap().0)).unwrap();
            c
        };
        (ev, bridge, open)
    }

    #[test]
    fn a_quiet_connection_stays_up() {
        let (_ev, _bridge, open) = bridge();
        let (mut c, mut back) = (open(), [0; 2]);
        for wait in [0, 7] {
            thread::sleep(Duration::from_secs(wait));
            c.write_all(b"hi").unwrap();
            c.read_exact(&mut back).unwrap();
        }
    }

    #[test]
    fn carries_connections_and_drops_them_with_the_cable() {
        let (ev, bridge, open) = bridge();
        // The second connection never reads its echo; the first must not care.
        let (mut a, mut b) = (open(), open());
        let mut stuck = b.try_clone().unwrap();
        thread::spawn(move || stuck.write_all(&vec![1; 8 << 20]));
        let data: Vec<u8> = (0..3u32 << 20).map(|i| (i * 7 >> 3) as u8).collect();
        let (mut w, d) = (a.try_clone().unwrap(), data.clone());
        thread::spawn(move || w.write_all(&d).unwrap());
        let mut back = vec![0; data.len()];
        a.read_exact(&mut back).unwrap();
        assert!(back == data);
        ev.send(Ev::Lost).unwrap();
        bridge.join().unwrap().unwrap();
        assert!(matches!(a.read(&mut back), Ok(0) | Err(_)));
        let _ = b.read_to_end(&mut back);
    }
}
