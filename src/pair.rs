//! First-time setup. The Mac shows a 6-digit code; Windows finds the Mac on the local network and
//! trades the code for the permanent key. SPAKE2 turns the code into a one-time strong key, so
//! eavesdroppers learn nothing and every guess costs a live attempt.
use crate::editor::show;
use crate::proto::{Channel, read_frame, secure, write_frame};
use eframe::egui::{self, Color32, FontId, RichText};
use serde::{Deserialize, Serialize};
use spake2::{Ed25519Group, Identity, Password, Spake2};
use std::io::{self, BufRead, ErrorKind, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub const VALID: Duration = Duration::from_secs(300);
const ATTEMPTS: u32 = 3;
/// Padded so the answer is never larger than the question.
const ASK: [u8; 128] = {
    let mut a = [0; 128];
    (a[0], a[1], a[2], a[3], a[4]) = (b'K', b'V', b'M', b'?', 1);
    a
};

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Info {
    pub key: [u8; 32],
    pub host: String,
    pub port: u16,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
struct Found {
    magic: [u8; 4],
    name: String,
    port: u16,
}

/// Pairing listens next to the main port, and only while a code is on screen.
fn pair_port(port: u16) -> u16 {
    port.wrapping_add(1)
}

fn exchange(s: &mut TcpStream, code: &str, mac: bool) -> io::Result<[u8; 32]> {
    s.set_read_timeout(Some(Duration::from_secs(3)))?;
    s.set_write_timeout(Some(Duration::from_secs(3)))?;
    let (a, b) = (Identity::new(b"kvm windows"), Identity::new(b"kvm mac"));
    let pw = Password::new(code);
    let (state, msg) = if mac { Spake2::<Ed25519Group>::start_b(&pw, &a, &b) } else { Spake2::<Ed25519Group>::start_a(&pw, &a, &b) };
    write_frame(s, &msg)?;
    let mut theirs = vec![];
    read_frame(s, &mut theirs)?;
    let key = state.finish(&theirs).map_err(|e| io::Error::new(ErrorKind::InvalidData, format!("{e:?}")))?;
    key.try_into().map_err(|_| ErrorKind::InvalidData.into())
}

/// Mac side of one attempt. The peer must prove the code before anything is sent.
fn give(mut s: TcpStream, code: &str, info: &Info) -> io::Result<()> {
    s.set_nonblocking(false)?;
    let once = exchange(&mut s, code, true)?;
    let (_, mut tx, mut rx) = secure(s, &once, None)?;
    // Proof that the peer holds the one-time key right now.
    rx.recv::<()>()?;
    tx.send(info)?;
    rx.recv::<()>()
}

#[derive(Debug, PartialEq)]
pub enum Fail {
    NotShowing,
    WrongCode,
}

/// Windows side: trades the code for the permanent key; `keep` must store it before the Mac is told.
pub fn redeem(addr: SocketAddr, code: &str, keep: impl FnOnce(&Info) -> Result<(), String>) -> Result<Info, Result<Fail, String>> {
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(3)).map_err(|_| Ok(Fail::NotShowing))?;
    let once = exchange(&mut s, code, false).map_err(|_| Ok(Fail::NotShowing))?;
    let (_, mut tx, mut rx) = secure(s, &once, Some(Channel::Input)).map_err(|_| Ok(Fail::WrongCode))?;
    let io = |e: io::Error| Err(e.to_string());
    tx.send(&()).map_err(io)?;
    let info: Info = rx.recv().map_err(io)?;
    keep(&info).map_err(Err)?;
    let _ = tx.send(&());
    Ok(info)
}

#[derive(Debug, PartialEq)]
enum End {
    Paired,
    TooMany,
    Expired,
    Closed,
}

fn serve(l: &TcpListener, code: &str, info: &Info, valid: Duration, open: impl Fn() -> bool, mut missed: impl FnMut(u32)) -> End {
    let until = Instant::now() + valid;
    let mut left = ATTEMPTS;
    let _ = l.set_nonblocking(true);
    while Instant::now() < until {
        if !open() {
            return End::Closed;
        }
        match l.accept() {
            Ok((s, _)) => match give(s, code, info) {
                Ok(()) => return End::Paired,
                Err(e) => {
                    crate::log!("pairing attempt failed: {e}");
                    left -= 1;
                    if left == 0 {
                        return End::TooMany;
                    }
                    missed(left);
                }
            },
            Err(_) => thread::sleep(Duration::from_millis(200)),
        }
    }
    End::Expired
}

#[cfg(target_os = "macos")]
fn new_code() -> io::Result<String> {
    use std::io::Read;
    let mut b = [0; 8];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut b)?;
    Ok(format!("{:06}", u64::from_le_bytes(b) % 1_000_000))
}

/// Mac: opens the code window and accepts pairing until it is used, closed or expired.
#[cfg(target_os = "macos")]
pub fn show_code() {
    static OPEN: AtomicBool = AtomicBool::new(false);
    if OPEN.swap(true, SeqCst) {
        return;
    }
    thread::spawn(|| {
        let run = || -> io::Result<()> {
            let cfg = &crate::app().cfg;
            let l = TcpListener::bind(("::", pair_port(cfg.port)))?;
            let code = new_code()?;
            let mut child = Command::new(std::env::current_exe()?).arg("--code").stdin(Stdio::piped()).spawn()?;
            let mut pipe = child.stdin.take().unwrap();
            writeln!(pipe, "{code}")?;
            let child: Mutex<Child> = Mutex::new(child);
            let info = Info { key: cfg.key, host: cfg.mac_host.clone(), port: cfg.port };
            let end = serve(&l, &code, &info, VALID, || matches!(child.lock().unwrap().try_wait(), Ok(None)), |left| {
                let _ = writeln!(pipe, "!配对码不对，还可以试 {left} 次");
            });
            crate::log!("pairing: {end:?}");
            let _ = match end {
                End::Paired => writeln!(pipe, "+配对成功"),
                End::TooMany => writeln!(pipe, "-输错次数过多，配对码已作废"),
                End::Expired => writeln!(pipe, "-配对码已过期"),
                End::Closed => Ok(()),
            };
            drop(l);
            child.into_inner().unwrap().wait().map(|_| ())
        };
        if let Err(e) = run() {
            crate::log!("pairing: {e}");
            crate::platform::alert(&format!("无法开始配对：{e}"));
        }
        OPEN.store(false, SeqCst);
    });
}

/// Mac: answers "is there a KVM here?" with the computer's name. Reveals nothing secret.
pub fn answer_discovery(host: String, port: u16) {
    thread::spawn(move || {
        let s = match UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)) {
            Ok(s) => s,
            Err(e) => return crate::log!("discovery: {e}"),
        };
        let name = host.trim_end_matches(".local").chars().take(60).collect();
        let reply = postcard::to_stdvec(&Found { magic: *b"KVM!", name, port }).unwrap();
        let mut buf = [0; 256];
        loop {
            match s.recv_from(&mut buf) {
                Ok((n, from)) if buf[..n] == ASK => {
                    let _ = s.send_to(&reply[..reply.len().min(ASK.len())], from);
                }
                Ok(_) => {}
                Err(_) => thread::sleep(Duration::from_secs(1)),
            }
        }
    });
}

fn probe(from: IpAddr, to: SocketAddr, wait: Duration) -> io::Result<Vec<(String, SocketAddr)>> {
    let s = UdpSocket::bind((from, 0))?;
    s.set_broadcast(true)?;
    s.send_to(&ASK, to)?;
    let until = Instant::now() + wait;
    let (mut out, mut buf) = (vec![], [0; 256]);
    while let Some(left) = until.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()) {
        s.set_read_timeout(Some(left))?;
        match s.recv_from(&mut buf) {
            Ok((n, a)) => {
                if let Some(f) = postcard::from_bytes::<Found>(&buf[..n]).ok().filter(|f| f.magic == *b"KVM!") {
                    out.push((f.name, SocketAddr::new(a.ip(), f.port)));
                }
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => break,
            // Windows reports ICMP errors of earlier sends here.
            Err(_) => {}
        }
    }
    Ok(out)
}

/// Windows: Macs running KVM on any local network. Asks through every adapter, because a single
/// broadcast may leave through a virtual one.
pub fn discover(port: u16) -> Vec<(String, SocketAddr)> {
    let me = std::env::var("COMPUTERNAME").unwrap_or_default();
    let mut from: Vec<IpAddr> = (me.as_str(), 0).to_socket_addrs().map(|a| a.map(|a| a.ip()).filter(|a| a.is_ipv4()).collect()).unwrap_or_default();
    from.push(Ipv4Addr::UNSPECIFIED.into());
    let to = SocketAddr::from((Ipv4Addr::BROADCAST, port));
    let asks: Vec<_> = from.into_iter().map(|f| thread::spawn(move || probe(f, to, Duration::from_millis(1200)).unwrap_or_default())).collect();
    let mut all: Vec<_> = asks.into_iter().flat_map(|t| t.join().unwrap_or_default()).collect();
    all.sort();
    all.dedup();
    all
}

// ---- Windows (UI below runs as its own process, like the arrangement window) ----

#[derive(Default)]
struct Join {
    port: u16,
    found: Arc<Mutex<Option<Vec<(String, SocketAddr)>>>>,
    pick: usize,
    manual: bool,
    ip: String,
    code: String,
    busy: Arc<AtomicBool>,
    result: Arc<Mutex<Option<Result<(), String>>>>,
    focused: bool,
}

impl Join {
    fn target(&self) -> Option<SocketAddr> {
        if self.manual {
            return self.ip.trim().parse::<IpAddr>().ok().map(|ip| SocketAddr::new(ip, self.port));
        }
        self.found.lock().unwrap().as_ref()?.get(self.pick).map(|f| f.1)
    }

    fn start(&mut self, ctx: &egui::Context) {
        let Some(addr) = self.target() else { return };
        self.busy.store(true, SeqCst);
        *self.result.lock().unwrap() = None;
        let (code, busy, result, ctx) = (self.code.clone(), self.busy.clone(), self.result.clone(), ctx.clone());
        thread::spawn(move || {
            let at = SocketAddr::new(addr.ip(), pair_port(addr.port()));
            let r = redeem(at, &code, crate::config::store).map(|_| ()).map_err(|e| match e {
                Ok(Fail::WrongCode) => "配对码不对，请看 Mac 上显示的数字".into(),
                Ok(Fail::NotShowing) => "连不上。请在 Mac 菜单栏的 KVM 图标里点“显示配对码…”".into(),
                Err(e) => format!("配对失败：{e}"),
            });
            *result.lock().unwrap() = Some(r);
            busy.store(false, SeqCst);
            ctx.request_repaint();
        });
    }
}

impl eframe::App for Join {
    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        if matches!(*self.result.lock().unwrap(), Some(Ok(()))) {
            std::process::exit(0);
        }
        panel(ui, |ui| {
            ui.label(RichText::new("和 Mac 配对").size(22.0).strong());
            ui.add_space(4.0);
            ui.label("在 Mac 上打开 KVM，输入它显示的 6 位配对码。");
            ui.add_space(14.0);
            let found = self.found.lock().unwrap().clone();
            if self.manual {
                ui.horizontal(|ui| {
                    let l = ui.label("Mac 的 IP 地址");
                    ui.add(egui::TextEdit::singleline(&mut self.ip).hint_text("192.168.1.20").desired_width(160.0)).labelled_by(l.id);
                });
            } else {
                match found.as_deref() {
                    None => drop(ui.horizontal(|ui| { ui.spinner(); ui.label("正在查找 Mac…") })),
                    Some([]) => drop(ui.horizontal(|ui| { ui.spinner(); ui.label("还没找到，请确认 Mac 上已打开 KVM，并在同一网络") })),
                    Some(list) => {
                        self.pick = self.pick.min(list.len() - 1);
                        for (i, (name, a)) in list.iter().enumerate() {
                            ui.radio_value(&mut self.pick, i, format!("{name}（{}）", a.ip()));
                        }
                    }
                }
            }
            if ui.link(if self.manual { "自动查找" } else { "手动输入 IP 地址" }).clicked() {
                self.manual = !self.manual;
            }
            ui.add_space(14.0);
            let l = ui.label("配对码");
            let code = ui.add(egui::TextEdit::singleline(&mut self.code).font(FontId::monospace(30.0)).desired_width(170.0)).labelled_by(l.id);
            if !std::mem::replace(&mut self.focused, true) {
                code.request_focus();
            }
            self.code.retain(|c| c.is_ascii_digit());
            self.code.truncate(6);
            ui.add_space(10.0);
            let busy = self.busy.load(SeqCst);
            let ready = !busy && self.code.len() == 6 && self.target().is_some();
            let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
            if ui.add_enabled(ready, egui::Button::new(if busy { "正在配对…" } else { "配对" }).min_size([96.0, 30.0].into())).clicked() || (ready && enter) {
                self.start(ui.ctx());
            }
            if let Some(Err(e)) = &*self.result.lock().unwrap() {
                ui.add_space(6.0);
                ui.colored_label(ui.visuals().error_fg_color, e);
            }
        });
    }
}

/// `kvm --pair`: exits with 0 once config.toml holds the new key, 1 if the user gave up.
pub fn run_join() {
    let j = Join { port: crate::config::PORT, ..Default::default() };
    let (found, port) = (j.found.clone(), j.port);
    show("KVM 配对", [430.0, 330.0], move |ctx| {
        let ctx = ctx.clone();
        thread::spawn(move || {
            loop {
                let f = discover(port);
                *found.lock().unwrap() = Some(f);
                ctx.request_repaint();
                thread::sleep(Duration::from_secs(1));
            }
        });
        Box::new(j)
    });
    std::process::exit(1);
}

/// Windows: runs the pairing window and waits. Returns whether pairing succeeded.
#[cfg(windows)]
pub fn join() -> bool {
    let run = || Command::new(std::env::current_exe()?).arg("--pair").status();
    run().is_ok_and(|s: std::process::ExitStatus| s.success())
}

// ---- Mac code window ----

struct Code {
    code: String,
    until: Instant,
    /// Latest line from the main process: '!' keeps going, '+' and '-' are final.
    line: Arc<Mutex<String>>,
}

impl eframe::App for Code {
    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        let line = self.line.lock().unwrap().clone();
        let (kind, text) = line.split_at_checked(1).unwrap_or_default();
        panel(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.label(RichText::new("在 Windows 上打开 KVM，输入配对码").size(16.0));
                ui.add_space(14.0);
                let (a, b) = self.code.split_at(3);
                let dead = kind == "+" || kind == "-";
                let color = if dead { ui.visuals().weak_text_color() } else { ui.visuals().strong_text_color() };
                ui.label(RichText::new(format!("{a} {b}")).font(FontId::monospace(52.0)).color(color));
                ui.add_space(10.0);
                match kind {
                    "+" => drop(ui.colored_label(Color32::from_rgb(47, 125, 90), text)),
                    "-" => drop(ui.colored_label(ui.visuals().error_fg_color, format!("{text}，请关闭后重新打开"))),
                    _ => {
                        let s = self.until.saturating_duration_since(Instant::now()).as_secs();
                        ui.label(format!("{}:{:02} 后失效，请不要告诉别人", s / 60, s % 60));
                        ui.colored_label(ui.visuals().warn_fg_color, text);
                        ui.ctx().request_repaint_after(Duration::from_secs(1));
                    }
                }
            });
        });
    }
}

/// `kvm --code`: the code comes as the first line on stdin, status lines follow.
pub fn run_code() {
    let mut input = io::BufReader::new(io::stdin());
    let mut code = String::new();
    let _ = input.read_line(&mut code);
    let code = code.trim().to_string();
    if code.len() != 6 {
        return;
    }
    let line = Arc::new(Mutex::new(String::new()));
    show("KVM 配对码", [400.0, 210.0], move |ctx| {
        let (l, ctx) = (line.clone(), ctx.clone());
        thread::spawn(move || {
            for s in input.lines().map_while(Result::ok) {
                let done = s.starts_with('+');
                *l.lock().unwrap() = s;
                ctx.request_repaint();
                if done {
                    thread::sleep(Duration::from_secs(2));
                    std::process::exit(0);
                }
            }
            // The pipe also closes after a final '-' line; keep that one readable.
            if !l.lock().unwrap().starts_with('-') {
                std::process::exit(0);
            }
        });
        Box::new(Code { code, until: Instant::now() + VALID, line })
    });
}

fn panel(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    ui.painter().rect_filled(ui.max_rect(), 0.0, ui.visuals().panel_fill);
    egui::Frame::new().inner_margin(22.0).show(ui, add);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info() -> Info {
        Info { key: [9; 32], host: "mac.local".into(), port: 47800 }
    }
    /// Runs the Mac side with code 123456 on a free port.
    fn mac(valid: Duration) -> (SocketAddr, thread::JoinHandle<(End, Vec<u32>)>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        (addr, thread::spawn(move || {
            let mut m = vec![];
            (serve(&l, "123456", &info(), valid, || true, |n| m.push(n)), m)
        }))
    }

    #[test]
    fn right_code_delivers_the_key_after_a_typo() {
        let (a, t) = mac(Duration::from_secs(20));
        assert_eq!(redeem(a, "123457", |_| panic!("stored")).unwrap_err(), Ok(Fail::WrongCode));
        let mut kept = None;
        assert_eq!(redeem(a, "123456", |i| { kept = Some(i.clone()); Ok(()) }).unwrap(), info());
        assert_eq!(kept, Some(info()));
        assert_eq!(t.join().unwrap(), (End::Paired, vec![2]));
    }

    #[test]
    fn three_misses_void_the_code() {
        let (a, t) = mac(Duration::from_secs(20));
        for c in ["000000", "000001", "000002"] {
            assert_eq!(redeem(a, c, |_| Ok(())).unwrap_err(), Ok(Fail::WrongCode));
        }
        assert_eq!(t.join().unwrap(), (End::TooMany, vec![2, 1]));
        assert_eq!(redeem(a, "123456", |_| Ok(())).unwrap_err(), Ok(Fail::NotShowing));
    }

    #[test]
    fn code_expires() {
        let (a, t) = mac(Duration::from_millis(300));
        assert_eq!(t.join().unwrap().0, End::Expired);
        assert_eq!(redeem(a, "123456", |_| Ok(())).unwrap_err(), Ok(Fail::NotShowing));
    }

    #[test]
    fn discovery_answers_only_real_questions() {
        answer_discovery("My-Mac.local".into(), 47913);
        thread::sleep(Duration::from_millis(100));
        let me = IpAddr::from(Ipv4Addr::LOCALHOST);
        let at = SocketAddr::new(me, 47913);
        let s = UdpSocket::bind((me, 0)).unwrap();
        s.send_to(b"KVM?", at).unwrap();
        s.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
        assert!(s.recv_from(&mut [0; 64]).is_err());
        assert_eq!(probe(me, at, Duration::from_millis(300)).unwrap(), vec![("My-Mac".to_string(), at)]);
    }
}
