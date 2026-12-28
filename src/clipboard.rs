//! Clipboard sync. A copy only announces itself; the other side pulls the content. Received files
//! land in a cache folder and go on the clipboard once complete.
use crate::config::cache_dir;
use crate::platform;
use crate::proto::{Bulk, ClipKind, Receiver, Sender, close};
use arboard::{Clipboard, ImageData};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const MAX_TEXT: usize = 1 << 20;
const MAX_PNG: usize = 50 << 20;
const MAX_PIXELS: usize = 40_000_000;
const MAX_ENTRIES: usize = 50_000;
const CHUNK: usize = 48 << 10;
const SPARE: u64 = 500 << 20;

enum Out {
    Msg(Bulk),
    Bytes(u64, Vec<u8>),
    Files(u64, Vec<PathBuf>),
}

enum Job {
    Changed,
    Clear(u64),
    Serve(u64),
    Set(u64, Payload),
}

enum Payload {
    Text(String),
    Png(Vec<u8>),
    Files(Vec<PathBuf>),
}

#[derive(Clone, PartialEq, Debug)]
pub enum Status {
    Idle,
    Waiting { size: u64 },
    Receiving { done: u64, size: u64 },
    Failed(String),
}

static LINK: Mutex<Option<(mpsc::Sender<Out>, TcpStream)>> = Mutex::new(None);
static WORKER: Mutex<Option<mpsc::Sender<Job>>> = Mutex::new(None);
static STATUS: Mutex<Status> = Mutex::new(Status::Idle);
/// The latest thing copied here; streams for any other id stop.
static OFFERED: AtomicU64 = AtomicU64::new(0);
/// The peer offer we still want, 0 for none.
static WANTED: AtomicU64 = AtomicU64::new(0);
/// The peer's latest offer. As long as it is WANTED, a new connection fetches it again.
static OFFER: Mutex<Option<(u64, ClipKind, u64)>> = Mutex::new(None);
/// Our latest offer until the peer asks for it. A new connection repeats it.
static UNHEARD: Mutex<Option<(u64, ClipKind, u64)>> = Mutex::new(None);
static SENDING: AtomicBool = AtomicBool::new(false);
/// Received file sets still on disk; only the last two are kept.
static KEPT: Mutex<Vec<PathBuf>> = Mutex::new(vec![]);
/// Names the cache folders of one run.
static FOLDER: AtomicU64 = AtomicU64::new(0);

pub fn status() -> Status {
    STATUS.lock().unwrap().clone()
}

fn set_status(s: Status) {
    *STATUS.lock().unwrap() = s;
    crate::refresh();
}

fn send(m: Out) {
    if let Some((tx, _)) = &*LINK.lock().unwrap() {
        let _ = tx.send(m);
    }
}

fn offer(o: (u64, ClipKind, u64)) {
    // Held while sending, so that an older offer cannot follow a newer one.
    let mut u = UNHEARD.lock().unwrap();
    *u = Some(o);
    send(Out::Msg(Bulk::Offer { id: o.0, kind: o.1, size: o.2 }));
}

/// Switches to a new connection of the same session.
fn attach(out: mpsc::Sender<Out>, stream: TcpStream) {
    if let Some((_, old)) = LINK.lock().unwrap().replace((out, stream)) {
        close(&old);
    }
    let u = UNHEARD.lock().unwrap();
    if let Some((id, kind, size)) = *u {
        send(Out::Msg(Bulk::Offer { id, kind, size }));
    }
}

fn job(j: Job) {
    if let Some(w) = &*WORKER.lock().unwrap() {
        let _ = w.send(j);
    }
}

/// Called by the platform when the system clipboard changes.
pub fn changed() {
    job(Job::Changed);
}

/// The session is over; so is any transfer.
pub fn detach() {
    if let Some((_, s)) = LINK.lock().unwrap().take() {
        close(&s);
    }
    WANTED.store(0, SeqCst);
    // The peer may restart and count from 1 again.
    *OFFER.lock().unwrap() = None;
    *UNHEARD.lock().unwrap() = None;
    if status() != Status::Idle {
        set_status(Status::Idle);
    }
}

/// Makes the next connection choose its way again, unless a transfer is running.
#[cfg(windows)]
pub fn relink() -> bool {
    let idle = !SENDING.load(SeqCst) && !matches!(status(), Status::Receiving { .. });
    if let Some((_, s)) = LINK.lock().unwrap().as_ref().filter(|_| idle) {
        close(s);
    }
    idle
}

pub fn accept() {
    if let Status::Waiting { size } = status() {
        set_status(Status::Receiving { done: 0, size });
        send(Out::Msg(Bulk::Pull { id: WANTED.load(SeqCst) }));
    }
}

pub fn cancel() {
    let id = WANTED.swap(0, SeqCst);
    if id != 0 {
        send(Out::Msg(Bulk::Cancel { id }));
    }
    if status() != Status::Idle {
        set_status(Status::Idle);
    }
}

/// Owns all clipboard access, so our own writes are never mistaken for the user's.
pub fn start() {
    let _ = fs::remove_dir_all(cache_dir());
    let (tx, rx) = mpsc::channel();
    *WORKER.lock().unwrap() = Some(tx);
    thread::spawn(move || {
        let mut seen = platform::clip_seq();
        for j in rx {
            if let Err(e) = work(j, &mut seen) {
                crate::log!("clipboard: {e}");
            }
        }
    });
}

/// Other programs look at a new copy at the same moment and hold the clipboard meanwhile.
fn clip<T>(mut f: impl FnMut(&mut Clipboard) -> Result<T, arboard::Error>) -> Result<T, String> {
    let mut c = Clipboard::new().map_err(|e| e.to_string())?;
    let mut tries = 0;
    loop {
        match f(&mut c) {
            Err(arboard::Error::ClipboardOccupied) if tries < 20 => tries += 1,
            r => return r.map_err(|e| e.to_string()),
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn work(j: Job, seen: &mut i64) -> Result<(), String> {
    match j {
        Job::Changed => {
            let seq = platform::clip_seq();
            if seq == *seen || LINK.lock().unwrap().is_none() {
                *seen = seq;
                return Ok(());
            }
            *seen = seq;
            cancel();
            // Newer content here makes older streams pointless, even if this copy is not shared.
            let id = OFFERED.fetch_add(1, SeqCst) + 1;
            *UNHEARD.lock().unwrap() = None;
            let Some(kind) = platform::clip_kind() else { return Ok(()) };
            let size = match kind {
                ClipKind::Files => {
                    let files = clip(|c| c.get().file_list())?;
                    manifest(&files).map_err(|e| e.to_string())?.iter().map(|e| e.size).sum()
                }
                _ => 0,
            };
            offer((id, kind, size));
        }
        Job::Clear(id) => {
            // Pasting nothing beats pasting the older copy by mistake. A copy made here since then
            // stays, and so does one that the peer has not asked for: both were made at once.
            if platform::clip_seq() == *seen && WANTED.load(SeqCst) == id && UNHEARD.lock().unwrap().is_none() {
                let r = clip(|c| c.clear());
                *seen = platform::clip_seq();
                r?;
            }
        }
        Job::Serve(id) => {
            UNHEARD.lock().unwrap().take_if(|o| o.0 == id);
            let end = Out::Msg(Bulk::End { id, ok: false });
            if id != OFFERED.load(SeqCst) || platform::clip_seq() != *seen {
                send(end);
                return Ok(());
            }
            let out = match platform::clip_kind() {
                Some(ClipKind::Files) => clip(|c| c.get().file_list()).map(|f| Out::Files(id, f)),
                Some(ClipKind::Text) => clip(|c| c.get_text()).and_then(|t| {
                    if t.len() > MAX_TEXT { Err("text too long".into()) } else { Ok(Out::Bytes(id, t.into_bytes())) }
                }),
                Some(ClipKind::Image) => clip(|c| c.get_image()).and_then(|i| encode(&i)).map(|p| Out::Bytes(id, p)),
                None => Err("nothing to share".into()),
            };
            match out {
                Ok(o) => send(o),
                Err(e) => {
                    send(end);
                    return Err(e);
                }
            }
        }
        Job::Set(id, p) => {
            // The user copied something else here while this was arriving.
            if platform::clip_seq() != *seen || WANTED.compare_exchange(id, 0, SeqCst, SeqCst).is_err() {
                return Ok(());
            }
            // The older copy here is about to go.
            *UNHEARD.lock().unwrap() = None;
            let r = match p {
                Payload::Text(t) => {
                    let t = if cfg!(windows) { t.replace("\r\n", "\n").replace('\n', "\r\n") } else { t.replace("\r\n", "\n") };
                    clip(|c| c.set_text(&t))
                }
                Payload::Png(b) => decode(&b).and_then(|i| clip(|c| c.set_image(ImageData { width: i.width, height: i.height, bytes: (&*i.bytes).into() }))),
                Payload::Files(f) => clip(|c| c.set().file_list(&f)),
            };
            *seen = platform::clip_seq();
            set_status(r.clone().map_or_else(Status::Failed, |_| Status::Idle));
            r?;
        }
    }
    Ok(())
}

fn encode(i: &ImageData) -> Result<Vec<u8>, String> {
    if i.width * i.height > MAX_PIXELS {
        return Err("image too large".into());
    }
    let mut out = vec![];
    let mut e = png::Encoder::new(&mut out, i.width as u32, i.height as u32);
    e.set_color(png::ColorType::Rgba);
    e.set_depth(png::BitDepth::Eight);
    e.set_compression(png::Compression::Fast);
    e.write_header().and_then(|mut w| w.write_image_data(&i.bytes)).map_err(|e| e.to_string())?;
    if out.len() > MAX_PNG { Err("image too large".into()) } else { Ok(out) }
}

/// Only accepts what `encode` produces: 8-bit RGBA of bounded size.
fn decode(b: &[u8]) -> Result<ImageData<'static>, String> {
    let mut r = png::Decoder::new(io::Cursor::new(b)).read_info().map_err(|e| e.to_string())?;
    let (w, h) = (r.info().width as usize, r.info().height as usize);
    if w.saturating_mul(h) > MAX_PIXELS || r.output_color_type() != (png::ColorType::Rgba, png::BitDepth::Eight) {
        return Err("unsupported image".into());
    }
    let mut bytes = vec![0; w * h * 4];
    r.next_frame(&mut bytes).map_err(|e| e.to_string())?;
    Ok(ImageData { width: w, height: h, bytes: bytes.into() })
}

struct Entry {
    src: PathBuf,
    path: Vec<String>,
    dir: bool,
    size: u64,
}

/// Everything under `roots`, parents before children. Symlinks are skipped, never followed.
fn manifest(roots: &[PathBuf]) -> io::Result<Vec<Entry>> {
    fn add(src: PathBuf, parent: &[String], out: &mut Vec<Entry>) -> io::Result<()> {
        let meta = fs::symlink_metadata(&src)?;
        if out.len() >= MAX_ENTRIES {
            return Err(io::Error::other("too many files"));
        }
        let name = src.file_name().ok_or(io::ErrorKind::InvalidInput)?.to_string_lossy().into_owned();
        let path = [parent, &[name]].concat();
        if meta.is_dir() {
            out.push(Entry { src: src.clone(), path: path.clone(), dir: true, size: 0 });
            for e in fs::read_dir(&src)? {
                add(e?.path(), &path, out)?;
            }
        } else if meta.is_file() {
            out.push(Entry { src, path, dir: false, size: meta.len() });
        }
        Ok(())
    }
    let mut out = vec![];
    for r in roots {
        add(r.clone(), &[], &mut out)?;
    }
    Ok(out)
}

/// A file name that is one plain component on both systems. None for names that would escape.
fn safe_name(n: &str) -> Option<String> {
    if n.is_empty() || n == "." || n == ".." || n.len() > 255 {
        return None;
    }
    let mut s: String = n.chars().map(|c| if c.is_control() || r#"<>:"/\|?*"#.contains(c) { '_' } else { c }).collect();
    if s.ends_with(['.', ' ']) {
        s.pop();
        s.push('_');
    }
    let stem = s.split('.').next().unwrap().trim_end().to_ascii_uppercase();
    let port = stem.len() == 4 && (stem.starts_with("COM") || stem.starts_with("LPT")) && stem.ends_with(|c: char| c.is_ascii_digit());
    if port || ["CON", "PRN", "AUX", "NUL"].contains(&stem.as_str()) {
        s.insert(0, '_');
    }
    Some(s)
}

fn writer(rx: mpsc::Receiver<Out>, mut tx: Sender, live: impl Fn(u64) -> bool) -> io::Result<()> {
    let mut later = std::collections::VecDeque::new();
    loop {
        SENDING.store(false, SeqCst);
        let Some(o) = later.pop_front().or_else(|| rx.recv().ok()) else { return Ok(()) };
        SENDING.store(!matches!(o, Out::Msg(_)), SeqCst);
        let mut stopped = false;
        // Control messages overtake a running stream; a cancelled stream ends between chunks.
        let mut go_on = |tx: &mut Sender, id: u64, later: &mut std::collections::VecDeque<Out>| -> io::Result<bool> {
            while let Ok(o) = rx.try_recv() {
                match o {
                    Out::Msg(m) => tx.send(&m)?,
                    o => later.push_back(o),
                }
            }
            stopped |= !live(id);
            Ok(!stopped)
        };
        match o {
            Out::Msg(m) => tx.send(&m)?,
            Out::Bytes(id, b) => {
                let mut ok = true;
                for c in b.chunks(CHUNK) {
                    ok = go_on(&mut tx, id, &mut later)?;
                    if !ok {
                        break;
                    }
                    tx.send(&Bulk::Data { id, bytes: c.to_vec() })?;
                }
                tx.send(&Bulk::End { id, ok })?;
            }
            Out::Files(id, roots) => {
                let mut stream = || -> io::Result<bool> {
                    for e in manifest(&roots).unwrap_or_default() {
                        if !go_on(&mut tx, id, &mut later)? {
                            return Ok(false);
                        }
                        if e.dir {
                            tx.send(&Bulk::Dir { id, path: e.path })?;
                            continue;
                        }
                        let Ok(mut f) = File::open(&e.src) else { return Ok(false) };
                        tx.send(&Bulk::File { id, path: e.path, size: e.size })?;
                        let (mut left, mut buf) = (e.size, vec![0; CHUNK]);
                        while left > 0 {
                            let want = left.min(CHUNK as u64) as usize;
                            let n = f.read(&mut buf[..want]).unwrap_or(0);
                            if n == 0 || !go_on(&mut tx, id, &mut later)? {
                                return Ok(false);
                            }
                            left -= n as u64;
                            tx.send(&Bulk::Data { id, bytes: buf[..n].to_vec() })?;
                        }
                    }
                    Ok(true)
                };
                let ok = stream()?;
                tx.send(&Bulk::End { id, ok })?;
            }
        }
    }
}

/// One offer being received. Dropping it unfinished removes what was written.
struct Incoming {
    id: u64,
    kind: ClipKind,
    size: u64,
    done: u64,
    bytes: Vec<u8>,
    dir: PathBuf,
    tops: Vec<PathBuf>,
    file: Option<(File, u64)>,
    entries: usize,
    finished: bool,
}

impl Drop for Incoming {
    fn drop(&mut self) {
        self.file = None;
        if !self.finished && self.kind == ClipKind::Files {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

impl Incoming {
    fn new(id: u64, kind: ClipKind, size: u64, dir: PathBuf) -> Self {
        Incoming { id, kind, size, done: 0, bytes: vec![], dir, tops: vec![], file: None, entries: 0, finished: false }
    }

    fn place(&mut self, path: &[String]) -> io::Result<PathBuf> {
        let bad = || io::Error::new(io::ErrorKind::InvalidData, "文件名无效");
        self.entries += 1;
        if self.kind != ClipKind::Files || path.is_empty() || path.len() > 64 || self.entries > MAX_ENTRIES || self.unfinished_file() {
            return Err(bad());
        }
        let mut p = self.dir.clone();
        for n in path {
            p.push(safe_name(n).ok_or_else(bad)?);
        }
        if path.len() == 1 {
            fs::create_dir_all(&self.dir)?;
            self.tops.push(p.clone());
        }
        Ok(p)
    }

    fn unfinished_file(&self) -> bool {
        self.file.as_ref().is_some_and(|f| f.1 > 0)
    }

    fn take(&mut self, m: Bulk) -> io::Result<()> {
        match m {
            Bulk::Dir { path, .. } => fs::create_dir(self.place(&path)?),
            Bulk::File { path, size, .. } => {
                self.file = Some((File::create_new(self.place(&path)?)?, size));
                Ok(())
            }
            Bulk::Data { bytes, .. } => {
                let n = bytes.len() as u64;
                self.done += n;
                let over = || io::Error::new(io::ErrorKind::InvalidData, "内容超过声明的大小");
                match (self.kind, &mut self.file) {
                    (ClipKind::Files, Some((f, left))) if n <= *left && self.done <= self.size => {
                        *left -= n;
                        f.write_all(&bytes)
                    }
                    (ClipKind::Files, _) => Err(over()),
                    (k, _) if self.done as usize > if k == ClipKind::Text { MAX_TEXT } else { MAX_PNG } => Err(over()),
                    _ => {
                        self.bytes.extend(bytes);
                        Ok(())
                    }
                }
            }
            _ => Ok(()),
        }
    }

    fn finish(&mut self) -> Result<Payload, String> {
        if self.unfinished_file() {
            return Err("文件不完整".into());
        }
        self.file = None;
        let p = match self.kind {
            ClipKind::Text => Payload::Text(String::from_utf8(std::mem::take(&mut self.bytes)).map_err(|e| e.to_string())?),
            ClipKind::Image => Payload::Png(std::mem::take(&mut self.bytes)),
            ClipKind::Files if self.tops.is_empty() => return Err("没有可传输的文件".into()),
            ClipKind::Files => Payload::Files(self.tops.clone()),
        };
        self.finished = true;
        Ok(p)
    }
}

pub fn session(tx: Sender, mut rx: Receiver) -> io::Result<()> {
    let (out, queue) = mpsc::channel();
    let stream = rx.stream.try_clone()?;
    attach(out, stream);
    let peer = tx.stream.try_clone()?;
    thread::spawn(move || {
        if let Err(e) = writer(queue, tx, |id| id == OFFERED.load(SeqCst)) {
            crate::log!("bulk writer: {e}");
        }
        close(&peer);
    });
    receive(&mut rx)
}

fn receive(rx: &mut Receiver) -> io::Result<()> {
    let limit = crate::app().cfg.auto_file_mb << 20;
    let fresh = |id, kind, size| Incoming::new(id, kind, size, cache_dir().join(FOLDER.fetch_add(1, SeqCst).to_string()));
    // Cut off in the middle by a link change: start that transfer over.
    let mut incoming = OFFER.lock().unwrap().filter(|o| o.0 == WANTED.load(SeqCst)).map(|(id, kind, size)| fresh(id, kind, size));
    if let Some(i) = incoming.as_ref().filter(|_| !matches!(status(), Status::Waiting { .. })) {
        send(Out::Msg(Bulk::Pull { id: i.id }));
    }
    let mut shown = Instant::now();
    loop {
        match rx.recv::<Bulk>()? {
            Bulk::Hi => {}
            // Repeated after a reconnect. If it is still wanted, it was asked for again above.
            Bulk::Offer { id, .. } if OFFER.lock().unwrap().is_some_and(|o| o.0 == id) => {}
            Bulk::Offer { id, kind, size } => {
                incoming = Some(fresh(id, kind, size));
                *OFFER.lock().unwrap() = Some((id, kind, size));
                WANTED.store(id, SeqCst);
                job(Job::Clear(id));
                if kind == ClipKind::Files && platform::free_space(&cache_dir()) < size.saturating_add(SPARE) {
                    WANTED.store(0, SeqCst);
                    set_status(Status::Failed("磁盘空间不足，无法接收文件".into()));
                } else if kind == ClipKind::Files && size > limit {
                    set_status(Status::Waiting { size });
                } else {
                    set_status(if kind == ClipKind::Files { Status::Receiving { done: 0, size } } else { Status::Idle });
                    send(Out::Msg(Bulk::Pull { id }));
                }
            }
            Bulk::Pull { id } => job(Job::Serve(id)),
            Bulk::Cancel { id } => {
                UNHEARD.lock().unwrap().take_if(|o| o.0 == id);
                let _ = OFFERED.compare_exchange(id, id + 1, SeqCst, SeqCst);
            }
            Bulk::End { id, ok } => {
                let Some(mut i) = incoming.take_if(|i| i.id == id) else { continue };
                if WANTED.load(SeqCst) != id {
                    continue;
                }
                match if ok { i.finish() } else { Err("对方中止了传输".into()) } {
                    Ok(p) => {
                        if let Payload::Files(_) = p {
                            let mut kept = KEPT.lock().unwrap();
                            kept.push(i.dir.clone());
                            if kept.len() > 2 {
                                let _ = fs::remove_dir_all(kept.remove(0));
                            }
                        }
                        job(Job::Set(id, p));
                    }
                    Err(e) => {
                        WANTED.store(0, SeqCst);
                        set_status(Status::Failed(e));
                    }
                }
            }
            m @ (Bulk::Dir { id, .. } | Bulk::File { id, .. } | Bulk::Data { id, .. }) => {
                if WANTED.load(SeqCst) != id {
                    incoming.take_if(|i| i.id == id);
                    continue;
                }
                let Some(i) = incoming.as_mut().filter(|i| i.id == id) else { continue };
                if let Err(e) = i.take(m) {
                    incoming = None;
                    cancel();
                    set_status(Status::Failed(e.to_string()));
                } else if i.kind == ClipKind::Files && shown.elapsed().as_millis() > 500 {
                    shown = Instant::now();
                    set_status(Status::Receiving { done: i.done, size: i.size });
                }
            }
        }
    }
}

pub fn human(n: u64) -> String {
    match n {
        0..1_000_000 => format!("{} KB", n.div_ceil(1000)),
        1_000_000..1_000_000_000 => format!("{:.1} MB", n as f64 / 1e6),
        _ => format!("{:.2} GB", n as f64 / 1e9),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::Channel;
    use crate::proto::tests::link;

    fn tmp(n: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("kvm-test-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// Streams `roots` through a real encrypted link into `into`.
    fn transfer(roots: Vec<PathBuf>, size: u64, into: PathBuf, live: fn(u64) -> bool) -> (Incoming, bool) {
        let (s, c) = link([3; 32], [3; 32], Channel::Bulk);
        let ((_, tx, _a), (_, _b, mut rx)) = (s.unwrap(), c.unwrap());
        let (q, r) = mpsc::channel();
        q.send(Out::Files(1, roots)).unwrap();
        drop(q);
        let t = thread::spawn(move || writer(r, tx, live).unwrap());
        let mut i = Incoming::new(1, ClipKind::Files, size, into);
        let ok = loop {
            match rx.recv::<Bulk>().unwrap() {
                Bulk::End { ok, .. } => break ok,
                m => i.take(m).unwrap(),
            }
        };
        t.join().unwrap();
        (i, ok)
    }

    #[test]
    fn folder_arrives_identical() {
        let (a, b) = (tmp("src"), tmp("dst").join("in"));
        let root = a.join("资料 文件夹");
        fs::create_dir_all(root.join("空目录")).unwrap();
        fs::write(root.join("中文.txt"), "你好").unwrap();
        fs::write(root.join("empty"), "").unwrap();
        let big: Vec<u8> = (0..300_000u32).map(|i| (i * 7 % 251) as u8).collect();
        fs::write(root.join("空目录/big.bin"), &big).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("/etc/passwd", root.join("link")).unwrap();
        let size = manifest(&[root.clone()]).unwrap().iter().map(|e| e.size).sum();
        let (mut i, ok) = transfer(vec![root], size, b.clone(), |_| true);
        assert!(ok);
        let Ok(Payload::Files(tops)) = i.finish() else { panic!() };
        drop(i);
        assert_eq!(tops, vec![b.join("资料 文件夹")]);
        assert_eq!(fs::read(tops[0].join("中文.txt")).unwrap(), "你好".as_bytes());
        assert_eq!(fs::read(tops[0].join("空目录/big.bin")).unwrap(), big);
        assert!(tops[0].join("empty").exists() && !tops[0].join("link").exists());
    }

    /// The only test that touches the shared state.
    #[test]
    fn a_copy_made_while_reconnecting_is_offered_again() {
        let connect = || {
            let (s, _) = link([4; 32], [4; 32], Channel::Bulk);
            let (q, r) = mpsc::channel();
            attach(q, s.unwrap().2.stream);
            r
        };
        let offers = |r: &mpsc::Receiver<Out>| r.try_iter().map(|o| if let Out::Msg(Bulk::Offer { id, .. }) = o { id } else { 0 }).collect::<Vec<_>>();
        drop(connect());
        offer((7, ClipKind::Text, 0));
        offer((8, ClipKind::Text, 0));
        let r = connect();
        assert_eq!(offers(&r), [8]);
        // The peer asked for it: nothing left to repeat. (The answer is that it is outdated.)
        work(Job::Serve(8), &mut 0).unwrap();
        assert_eq!(offers(&r), [0]);
        assert!(offers(&connect()).is_empty());
        // Never carried over into another session.
        offer((9, ClipKind::Text, 0));
        detach();
        assert!(offers(&connect()).is_empty());
        detach();
    }

    /// Uses the real clipboard and the shared state, so it runs alone:
    /// cargo test old_copy_goes -- --ignored
    #[test]
    #[ignore]
    fn old_copy_goes_as_soon_as_a_new_one_is_announced() {
        let text = || clip(|c| c.get_text()).ok();
        let copy = |t: &str| clip(|c| c.set_text(t)).unwrap();
        copy("old");
        let mut seen = platform::clip_seq();
        WANTED.store(5, SeqCst);
        work(Job::Clear(4), &mut seen).unwrap();
        assert_eq!(text().as_deref(), Some("old"), "an outdated offer");
        offer((1, ClipKind::Text, 0));
        work(Job::Clear(5), &mut seen).unwrap();
        assert_eq!(text().as_deref(), Some("old"), "both copied at once");
        UNHEARD.lock().unwrap().take();
        work(Job::Clear(5), &mut seen).unwrap();
        assert_eq!(text(), None);
        work(Job::Set(5, Payload::Text("new".into())), &mut seen).unwrap();
        assert_eq!(text().as_deref(), Some("new"));
        WANTED.store(6, SeqCst);
        copy("newer, made here");
        work(Job::Clear(6), &mut seen).unwrap();
        assert_eq!(text().as_deref(), Some("newer, made here"));
    }

    #[test]
    fn cancelled_transfer_leaves_nothing() {
        let (a, b) = (tmp("csrc"), tmp("cdst").join("in"));
        fs::write(a.join("x"), vec![1; 500_000]).unwrap();
        static CALLS: AtomicU64 = AtomicU64::new(0);
        let (i, ok) = transfer(vec![a.join("x")], 500_000, b.clone(), |_| CALLS.fetch_add(1, SeqCst) < 4);
        assert!(!ok && b.exists());
        drop(i);
        assert!(!b.exists());
    }

    #[test]
    fn hostile_paths_and_sizes_are_rejected() {
        let d = tmp("evil").join("in");
        let mut i = Incoming::new(1, ClipKind::Files, 10, d.clone());
        let file = |p: &[&str], size| Bulk::File { id: 1, path: p.iter().map(|s| s.to_string()).collect(), size };
        assert!(i.take(file(&["..", "x"], 1)).is_err());
        assert!(i.take(file(&[], 1)).is_err());
        i.take(file(&["../../x"], 4)).unwrap();
        assert!(d.join(".._.._x").exists());
        assert!(i.take(file(&["y"], 1)).is_err()); // previous file incomplete
        assert!(i.take(Bulk::Data { id: 1, bytes: vec![0; 5] }).is_err());
        for (n, want) in [("CON", "_CON"), ("nul.txt", "_nul.txt"), ("a:b", "a_b"), ("x.", "x_"), ("C:\\w", "C__w"), ("ok.txt", "ok.txt")] {
            assert_eq!(safe_name(n).unwrap(), want);
        }
    }

    #[test]
    fn image_round_trip() {
        let bytes: Vec<u8> = (0..4 * 30 * 20).map(|i| i as u8).collect();
        let i = ImageData { width: 30, height: 20, bytes: bytes.clone().into() };
        let back = decode(&encode(&i).unwrap()).unwrap();
        assert_eq!((back.width, back.height, back.bytes.into_owned()), (30, 20, bytes));
        assert!(decode(b"not a png").is_err());
    }
}
