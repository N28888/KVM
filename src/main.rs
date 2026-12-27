#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
//! Two computers, one keyboard and mouse. See README.md.
#[cfg(any(windows, test))]
mod cable;
mod clipboard;
mod config;
mod core;
mod editor;
mod keymap;
mod layout;
mod logo;
#[cfg_attr(target_os = "macos", path = "mac.rs")]
#[cfg_attr(windows, path = "win.rs")]
mod platform;
mod net;
// Each side uses its half; tests need both.
#[cfg_attr(windows, allow(dead_code, unused_imports))]
mod pair;
mod proto;
#[cfg(windows)]
mod service;
mod tray;
#[cfg(windows)]
mod usb;

use crate::core::{Core, Fx};
use layout::{Display, LayoutSet, Os, Rect};
use proto::Msg;
use std::io::{BufRead, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

pub struct App {
    pub cfg: config::Config,
    pub core: Mutex<Core>,
}

static APP: OnceLock<App> = OnceLock::new();

pub fn app() -> &'static App {
    APP.get().unwrap()
}

/// Appends to kvm.log, skipping immediate repeats such as reconnect failures. Never logs input.
pub fn write_log(line: String) {
    static LOG: Mutex<Option<(std::fs::File, Instant, String)>> = Mutex::new(None);
    if cfg!(test) {
        return;
    }
    let mut g = LOG.lock().unwrap();
    if g.is_none() {
        *g = std::fs::File::create(config::dir().join("kvm.log")).ok().map(|f| (f, Instant::now(), String::new()));
    }
    if let Some((f, start, last)) = g.as_mut().filter(|l| l.2 != line) {
        let _ = writeln!(f, "[{:.1}s] {line}", start.elapsed().as_secs_f32());
        *last = line;
    }
}

#[macro_export]
macro_rules! log {
    ($($a:tt)*) => { $crate::write_log(format!($($a)*)) };
}

/// Must be called without holding the core lock.
pub fn run_fx(fx: Vec<Fx>) {
    for f in fx {
        match f {
            Fx::Send(m) => net::send(m),
            Fx::CycleLayout => {
                // Off the input thread: this writes a file.
                thread::spawn(|| {
                    commit(|l| l.active = (l.active + 1) % l.list.len());
                });
            }
            f => platform::inject(f),
        }
    }
}

pub fn refresh() {
    static QUEUED: AtomicBool = AtomicBool::new(false);
    if !cfg!(test) && !QUEUED.swap(true, SeqCst) {
        platform::run_on_main(|| {
            QUEUED.store(false, SeqCst);
            tray::update();
        });
    }
}

fn publish(l: LayoutSet) {
    config::save_layouts(&l);
    net::send(Msg::Layouts(l));
    refresh();
}

/// Edits the layouts, tells everyone, and makes the OS arrangement follow.
pub fn commit(edit: impl FnOnce(&mut LayoutSet)) {
    let l = {
        let mut c = app().core.lock().unwrap();
        edit(&mut c.layouts);
        c.layouts.rev += 1;
        c.layouts.clone()
    };
    publish(l);
    platform::run_on_main(apply_native);
}

/// Makes our part of the layout match the OS.
fn adopt() {
    let l = {
        let mut c = app().core.lock().unwrap();
        let d = c.displays.clone();
        if !c.layouts.active_mut().adopt_native(Os::HERE, &d) {
            return;
        }
        c.layouts.rev += 1;
        c.layouts.clone()
    };
    publish(l);
}

/// Makes the OS match our part of the layout; falls back to the OS arrangement if it refuses.
fn apply_native() {
    let (d, l) = {
        let c = app().core.lock().unwrap();
        (c.displays.clone(), c.layouts.active().clone())
    };
    if l.matches_native(Os::HERE, &d) {
        return;
    }
    if l.same_screens(Os::HERE, &d) {
        let r = l.to_native(Os::HERE, &d).ok_or("同一台电脑的屏幕必须相连".to_string());
        let r = r.and_then(|r| platform::arrange(&d.iter().zip(r).map(|(d, r)| (d.id.clone(), r)).collect::<Vec<(String, Rect)>>()));
        match r {
            Ok(()) => return displays_changed(),
            Err(e) => {
                log!("arrange: {e}");
                platform::alert(&format!("系统没有接受新的屏幕排列，已恢复原来的位置。\n{e}"));
            }
        }
    }
    adopt();
}

fn update_displays() {
    let d = platform::displays();
    {
        let mut c = app().core.lock().unwrap();
        if d.is_empty() || c.displays == d {
            return;
        }
        c.displays = d.clone();
    }
    log!("displays: {d:?}");
    net::send(Msg::Displays(d));
    adopt();
}

/// Called on any display event; waits for the burst to settle.
pub fn displays_changed() {
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, SeqCst) + 1;
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(600));
        if N.load(SeqCst) == n {
            platform::run_on_main(update_displays);
        }
    });
}

fn take_if_newer(l: LayoutSet) -> bool {
    let mut c = app().core.lock().unwrap();
    // Equal revisions: the Mac's version wins on both sides.
    let newer = l.valid() && (l.rev > c.layouts.rev || (l.rev == c.layouts.rev && Os::HERE == Os::Win));
    if newer {
        c.layouts = l;
        config::save_layouts(&c.layouts);
    }
    newer
}

pub fn peer_joined(displays: Vec<Display>, l: LayoutSet) {
    take_if_newer(l);
    {
        let mut c = app().core.lock().unwrap();
        c.peer_displays = displays;
        c.connected = true;
    }
    log!("connected");
    adopt();
    refresh();
}

pub fn peer_layouts(l: LayoutSet) {
    if take_if_newer(l) {
        platform::run_on_main(apply_native);
        refresh();
    }
}

pub fn open_editor() {
    static OPEN: AtomicBool = AtomicBool::new(false);
    if OPEN.swap(true, SeqCst) {
        return;
    }
    let input = {
        let c = app().core.lock().unwrap();
        let (mine, peer) = (c.displays.clone(), c.peer_displays.clone());
        let (mac, win) = if c.os == Os::Mac { (mine, peer) } else { (peer, mine) };
        editor::Input { mac, win, layouts: c.layouts.clone() }
    };
    thread::spawn(move || {
        let run = || -> std::io::Result<()> {
            let mut child = Command::new(std::env::current_exe()?).arg("--editor").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
            serde_json::to_writer(child.stdin.take().unwrap(), &input)?;
            for line in std::io::BufReader::new(child.stdout.take().unwrap()).lines() {
                match serde_json::from_str(&line?) {
                    Ok(editor::Output::Identify) => {
                        net::send(Msg::Identify);
                        platform::identify();
                    }
                    Ok(editor::Output::Save(new)) if new.valid() => commit(|l| (l.active, l.list) = (new.active, new.list)),
                    _ => {}
                }
            }
            child.wait().map(|_| ())
        };
        if let Err(e) = run() {
            log!("editor: {e}");
        }
        OPEN.store(false, SeqCst);
    });
}

/// Windows: pairs again, then restarts with the new key.
#[cfg(windows)]
pub fn pair_again() {
    static OPEN: AtomicBool = AtomicBool::new(false);
    if OPEN.swap(true, SeqCst) {
        return;
    }
    thread::spawn(|| {
        if pair::join() {
            match std::env::current_exe() {
                Ok(e) => restart(&e),
                Err(e) => log!("restart: {e}"),
            }
        }
        OPEN.store(false, SeqCst);
    });
}

/// Only returns if the new copy did not start.
#[cfg(windows)]
fn restart(exe: &std::path::Path) {
    match Command::new(exe).arg("--restart").spawn() {
        Ok(_) => quit(),
        Err(e) => log!("restart: {e}"),
    }
}

/// Windows: installs or removes the service that reaches administrator windows and the lock screen.
#[cfg(windows)]
pub fn toggle_service() {
    static BUSY: AtomicBool = AtomicBool::new(false);
    if BUSY.swap(true, SeqCst) {
        return;
    }
    thread::spawn(|| {
        let on = !service::enabled();
        let warning = "开启后，可以用 Mac 的键鼠操作管理员窗口、UAC 提示和锁屏。\n\n注意：能控制你 Mac 的人，也就能在这台电脑上通过管理员确认。\n\nKVM 会安装一个系统服务，并改从 Program Files 运行。要继续吗？";
        if !on || platform::ask(warning) {
            match service::set_enabled(on) {
                // The helper only listens to the installed copy, so continue as that one.
                Ok(()) if on => {
                    let exe = service::installed_exe();
                    if platform::autostart() {
                        if let Err(e) = platform::set_autostart_to(true, &exe) {
                            log!("autostart: {e}");
                        }
                    }
                    restart(&exe);
                }
                Err(Some(e)) => platform::alert(&format!("无法更改系统服务：{e}")),
                _ => {}
            }
        }
        refresh();
        BUSY.store(false, SeqCst);
    });
}

/// Windows: gives the Mac on the USB cable the driver that KVM can use.
#[cfg(windows)]
pub fn enable_usb() {
    static BUSY: AtomicBool = AtomicBool::new(false);
    if BUSY.swap(true, SeqCst) {
        return;
    }
    thread::spawn(|| {
        let about = "启用后，插着 USB 线时键鼠和剪贴板走有线，拔掉后自动换回无线。\n\nKVM 会把这个 USB 设备（你的 Mac）的驱动换成 Windows 自带的 WinUSB，不影响其他设备。要继续吗？";
        if platform::ask(about) {
            match service::elevated("--usb-driver") {
                Ok(()) => {
                    // The driver change resets the port, and some Macs only come back after replugging.
                    let begin = Instant::now();
                    while usb::addr().is_none() && begin.elapsed() < Duration::from_secs(15) {
                        thread::sleep(Duration::from_millis(500));
                    }
                    if usb::addr().is_none() {
                        platform::alert("驱动已装好。请拔下 USB 线，等 5 秒再插回去。");
                    }
                }
                Err(Some(e)) => platform::alert(&format!("无法安装 USB 驱动：{e}")),
                Err(None) => {}
            }
        }
        BUSY.store(false, SeqCst);
    });
}

pub fn quit() {
    let fx = app().core.lock().unwrap().disconnect();
    run_fx(fx);
    std::process::exit(0);
}

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("--editor") => return editor::run(),
        Some("--pair") => return pair::run_join(),
        Some("--code") => return pair::run_code(),
        #[cfg(windows)]
        Some("--service") => return service::run_service(),
        #[cfg(windows)]
        Some("--helper") => return service::run_helper(),
        #[cfg(windows)]
        Some(a @ ("--install-service" | "--remove-service")) => std::process::exit(service::change(a == "--install-service")),
        #[cfg(windows)]
        Some("--usb-driver") => std::process::exit(usb::install_driver()),
        _ => {}
    }
    #[cfg(windows)]
    if !config::dir().join("config.toml").exists() && !pair::join() {
        return;
    }
    let cfg = config::load().unwrap_or_else(|e| {
        platform::alert_blocking(&e);
        platform::open_path(&config::dir());
        std::process::exit(1);
    });
    // Also keeps a second copy from running.
    let listener = platform::claim(cfg.port).unwrap_or_else(|e| {
        platform::alert_blocking(&e);
        std::process::exit(1);
    });
    let mut core = Core::new(Os::HERE, config::load_layouts(), cfg.push, cfg.speed);
    core.reverse_scroll = cfg.reverse_scroll;
    core.shortcuts = cfg.shortcut_keys.chars().filter_map(keymap::letter).collect();
    core.displays = platform::displays();
    let _ = APP.set(App { cfg, core: Mutex::new(core) });
    log!("displays: {:?}", app().core.lock().unwrap().displays);
    adopt();
    clipboard::start();
    platform::run(|| {
        tray::create();
        platform::start_input();
        platform::watch_clipboard();
        net::start(listener);
        #[cfg(target_os = "macos")]
        {
            let (cfg, l) = (&app().cfg, app().core.lock().unwrap().layouts.clone());
            pair::answer_discovery(cfg.mac_host.clone(), cfg.port);
            // Never met a Windows computer yet: offer the code right away.
            if !l.list.iter().flat_map(|l| &l.screens).any(|s| s.os == Os::Win) {
                pair::show_code();
            }
        }
    });
}
