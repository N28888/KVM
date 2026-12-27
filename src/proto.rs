//! Wire messages and the encrypted, length-framed stream they travel on.
use crate::layout::{Display, LayoutSet, Os};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use snow::{Builder, StatelessTransportState};
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::Arc;
use std::time::Duration;

const PATTERN: &str = "Noise_NNpsk0_25519_ChaChaPoly_BLAKE2s";
const VERSION: u8 = 3;
const TAG: usize = 16;
pub const MAX_PLAIN: usize = 65535 - TAG;

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub enum Msg {
    /// `new` starts `session`; otherwise this is one more link for it.
    Hello { os: Os, displays: Vec<Display>, layouts: LayoutSet, session: u64, new: bool, wired: bool },
    Displays(Vec<Display>),
    Layouts(LayoutSet),
    Identify,
    Enter { id: String, x: f32, y: f32 },
    Leave { id: String, x: f32, y: f32 },
    Reset,
    /// The sender's own pointer is in use: both keyboards should type there.
    Focus,
    Move { dx: f32, dy: f32 },
    Button { button: u8, down: bool },
    /// 120 = one wheel notch; positive = up / right.
    Scroll { dx: f32, dy: f32 },
    Key { hid: u16, down: bool, repeat: bool },
    Ping,
    /// Input goes over this link from now on.
    Use,
}

/// Input channel: message number (0 = none), last number received, message.
pub type Frame = (u64, u64, Msg);

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum ClipKind {
    Text,
    Image,
    Files,
}

/// Clipboard traffic, on its own connection so transfers never delay input.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub enum Bulk {
    Hi,
    Offer { id: u64, kind: ClipKind, size: u64 },
    Pull { id: u64 },
    Cancel { id: u64 },
    Dir { id: u64, path: Vec<String> },
    File { id: u64, path: Vec<String>, size: u64 },
    Data { id: u64, bytes: Vec<u8> },
    End { id: u64, ok: bool },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Channel {
    Input = 0,
    Bulk = 1,
}

fn bad(e: impl ToString) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e.to_string())
}

pub fn read_frame(s: &mut impl Read, buf: &mut Vec<u8>) -> io::Result<()> {
    let mut len = [0; 2];
    s.read_exact(&mut len)?;
    buf.resize(u16::from_le_bytes(len) as usize, 0);
    s.read_exact(buf)
}

pub fn write_frame(s: &mut impl Write, data: &[u8]) -> io::Result<()> {
    let len = u16::try_from(data.len()).map_err(bad)?;
    s.write_all(&[&len.to_le_bytes(), data].concat())
}

pub struct Sender {
    pub stream: TcpStream,
    noise: Arc<StatelessTransportState>,
    nonce: u64,
    out: Vec<u8>,
}

pub struct Receiver {
    pub stream: TcpStream,
    noise: Arc<StatelessTransportState>,
    nonce: u64,
    frame: Vec<u8>,
    plain: Vec<u8>,
}

impl Sender {
    /// Encrypts into the output buffer; `flush` writes everything in one go.
    pub fn queue<T: Serialize>(&mut self, m: &T) -> io::Result<()> {
        let plain = postcard::to_stdvec(m).map_err(bad)?;
        if plain.len() > MAX_PLAIN {
            return Err(bad("message too large"));
        }
        let at = self.out.len();
        self.out.resize(at + 2 + plain.len() + TAG, 0);
        let n = self.noise.write_message(self.nonce, &plain, &mut self.out[at + 2..]).map_err(bad)?;
        self.out[at..at + 2].copy_from_slice(&(n as u16).to_le_bytes());
        self.nonce += 1;
        Ok(())
    }
    pub fn flush(&mut self) -> io::Result<()> {
        let r = self.stream.write_all(&self.out);
        self.out.clear();
        r
    }
    pub fn send<T: Serialize>(&mut self, m: &T) -> io::Result<()> {
        self.queue(m)?;
        self.flush()
    }
}

impl Receiver {
    pub fn recv<T: DeserializeOwned>(&mut self) -> io::Result<T> {
        read_frame(&mut self.stream, &mut self.frame)?;
        self.plain.resize(self.frame.len(), 0);
        let n = self.noise.read_message(self.nonce, &self.frame, &mut self.plain).map_err(bad)?;
        self.nonce += 1;
        postcard::from_bytes(&self.plain[..n]).map_err(bad)
    }
}

/// Runs the handshake. The connecting side names the channel; the listening side passes None.
/// The listener must still wait for a first message: only that proves the peer is live and not
/// replaying an old handshake.
pub fn secure(mut stream: TcpStream, key: &[u8; 32], open: Option<Channel>) -> io::Result<(Channel, Sender, Receiver)> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.set_write_timeout(Some(Duration::from_secs(3)))?;
    let builder = Builder::new(PATTERN.parse().map_err(bad)?).psk(0, key).map_err(bad)?;
    let (mut buf, mut frame) = ([0; 256], vec![]);
    let (channel, hs) = if let Some(ch) = open {
        let mut hs = builder.build_initiator().map_err(bad)?;
        let n = hs.write_message(&[VERSION, ch as u8], &mut buf).map_err(bad)?;
        write_frame(&mut stream, &buf[..n])?;
        read_frame(&mut stream, &mut frame)?;
        hs.read_message(&frame, &mut vec![0; frame.len()]).map_err(bad)?;
        (ch, hs)
    } else {
        let mut hs = builder.build_responder().map_err(bad)?;
        read_frame(&mut stream, &mut frame)?;
        let mut hello = vec![0; frame.len()];
        let n = hs.read_message(&frame, &mut hello).map_err(bad)?;
        let ch = match hello[..n] {
            [VERSION, 0] => Channel::Input,
            [VERSION, 1] => Channel::Bulk,
            _ => return Err(bad("the two computers run different versions")),
        };
        let n = hs.write_message(&[], &mut buf).map_err(bad)?;
        write_frame(&mut stream, &buf[..n])?;
        (ch, hs)
    };
    let noise = Arc::new(hs.into_stateless_transport_mode().map_err(bad)?);
    let tx = Sender { stream: stream.try_clone()?, noise: noise.clone(), nonce: 0, out: vec![] };
    Ok((channel, tx, Receiver { stream, noise, nonce: 0, frame: vec![], plain: vec![] }))
}

pub fn close(s: &TcpStream) {
    let _ = s.shutdown(Shutdown::Both);
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::net::TcpListener;

    pub fn link(a: [u8; 32], b: [u8; 32], ch: Channel) -> (io::Result<(Channel, Sender, Receiver)>, io::Result<(Channel, Sender, Receiver)>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let t = std::thread::spawn(move || secure(TcpStream::connect(addr).unwrap(), &b, Some(ch)));
        let server = secure(l.accept().unwrap().0, &a, None);
        (server, t.join().unwrap())
    }

    #[test]
    fn encrypted_round_trip_both_ways() {
        let (s, c) = link([7; 32], [7; 32], Channel::Bulk);
        let ((ch, mut stx, mut srx), (_, mut ctx, mut crx)) = (s.unwrap(), c.unwrap());
        assert_eq!(ch, Channel::Bulk);
        for i in 0..3 {
            let m = Bulk::Data { id: i, bytes: vec![i as u8; 50_000] };
            ctx.send(&m).unwrap();
            assert_eq!(srx.recv::<Bulk>().unwrap(), m);
            stx.send(&m).unwrap();
            assert_eq!(crx.recv::<Bulk>().unwrap(), m);
        }
        assert!(ctx.send(&Bulk::Data { id: 0, bytes: vec![0; 70_000] }).is_err());
    }

    #[test]
    fn wrong_key_and_tampering_are_rejected() {
        let (s, c) = link([7; 32], [8; 32], Channel::Input);
        assert!(s.is_err() && c.is_err());
        let (s, c) = link([7; 32], [7; 32], Channel::Input);
        let ((_, _, mut srx), (_, mut ctx, _)) = (s.unwrap(), c.unwrap());
        ctx.queue(&Msg::Ping).unwrap();
        *ctx.out.last_mut().unwrap() ^= 1;
        ctx.flush().unwrap();
        assert!(srx.recv::<Msg>().is_err());
    }
}
