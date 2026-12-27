//! macOS: event tap, injection, displays, clipboard probes, login item.
use crate::core::Fx;
use crate::keymap::{self, CAPS};
use crate::layout::{Display, Rect};
use crate::proto::ClipKind;
use crate::{app, clipboard, displays_changed, log, run_fx};
use objc2::rc::autoreleasepool;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::*;
use objc2_foundation::*;
use std::ffi::{CString, c_char, c_void};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicPtr, Ordering::SeqCst};
use std::thread;
use std::time::{Duration, Instant};

type Ref = *mut c_void;
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct CGPoint {
    x: f64,
    y: f64,
}
#[repr(C)]
struct CGRect {
    origin: CGPoint,
    size: CGPoint,
}
type TapCallback = extern "C" fn(Ref, u32, Ref, Ref) -> Ref;

#[link(name = "ApplicationServices", kind = "framework")]
#[link(name = "ColorSync", kind = "framework")]
unsafe extern "C" {
    fn CGEventTapCreate(tap: u32, place: u32, options: u32, mask: u64, cb: TapCallback, info: Ref) -> Ref;
    fn CGEventTapEnable(tap: Ref, on: bool);
    fn CGEventGetLocation(e: Ref) -> CGPoint;
    fn CGEventGetFlags(e: Ref) -> u64;
    fn CGEventSetFlags(e: Ref, f: u64);
    fn CGEventSetType(e: Ref, t: u32);
    fn CGEventGetIntegerValueField(e: Ref, f: u32) -> i64;
    fn CGEventSetIntegerValueField(e: Ref, f: u32, v: i64);
    fn CGEventGetDoubleValueField(e: Ref, f: u32) -> f64;
    fn CGEventSourceCreate(state: i32) -> Ref;
    fn CGEventSourceSetUserData(s: Ref, v: i64);
    fn CGEventSourceSetLocalEventsSuppressionInterval(s: Ref, v: f64);
    fn CGEventCreateMouseEvent(s: Ref, t: u32, p: CGPoint, button: u32) -> Ref;
    fn CGEventCreateKeyboardEvent(s: Ref, key: u16, down: bool) -> Ref;
    fn CGEventCreateScrollWheelEvent2(s: Ref, unit: u32, n: u32, a: i32, b: i32, c: i32) -> Ref;
    fn CGEventPost(tap: u32, e: Ref);
    fn CGAssociateMouseAndMouseCursorPosition(on: i32) -> i32;
    fn CGWarpMouseCursorPosition(p: CGPoint) -> i32;
    fn CGDisplayHideCursor(d: u32) -> i32;
    fn CGDisplayShowCursor(d: u32) -> i32;
    fn CGMainDisplayID() -> u32;
    fn CGGetActiveDisplayList(max: u32, list: *mut u32, n: *mut u32) -> i32;
    fn CGDisplayBounds(d: u32) -> CGRect;
    fn CGDisplayCreateUUIDFromDisplayID(d: u32) -> Ref;
    fn CGDisplayRegisterReconfigurationCallback(cb: extern "C" fn(u32, u32, Ref), info: Ref) -> i32;
    fn CGBeginDisplayConfiguration(c: *mut Ref) -> i32;
    fn CGConfigureDisplayOrigin(c: Ref, d: u32, x: i32, y: i32) -> i32;
    fn CGCompleteDisplayConfiguration(c: Ref, option: u32) -> i32;
    fn CGCancelDisplayConfiguration(c: Ref) -> i32;
    fn AXIsProcessTrustedWithOptions(o: Ref) -> bool;
    // Private but long-lived: lets a background app hide the cursor.
    fn _CGSDefaultConnection() -> i32;
    fn CGSSetConnectionProperty(c: i32, target: i32, key: Ref, v: Ref) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFRunLoopCommonModes: Ref;
    static kCFBooleanTrue: Ref;
    fn CFMachPortCreateRunLoopSource(a: Ref, port: Ref, order: isize) -> Ref;
    fn CFRunLoopGetCurrent() -> Ref;
    fn CFRunLoopAddSource(l: Ref, s: Ref, mode: Ref);
    fn CFRunLoopRun();
    fn CFRelease(r: Ref);
    fn CFUUIDCreateString(a: Ref, u: Ref) -> Ref;
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOServiceMatching(name: *const c_char) -> Ref;
    fn IOServiceGetMatchingService(port: u32, m: Ref) -> u32;
    fn IOServiceOpen(s: u32, task: u32, kind: u32, c: *mut u32) -> i32;
    fn IOServiceClose(c: u32) -> i32;
    fn IOObjectRelease(o: u32) -> i32;
    fn IOHIDGetModifierLockState(c: u32, which: i32, on: *mut bool) -> i32;
    fn IOHIDSetModifierLockState(c: u32, which: i32, on: bool) -> i32;
    static mach_task_self_: u32;
}

/// Tags our own injected events.
const MAGIC: i64 = 0x4B_56_4D_31;
const F_CLICKS: u32 = 1;
const F_BUTTON: u32 = 3;
const F_DX: u32 = 4;
const F_DY: u32 = 5;
const F_REPEAT: u32 = 8;
const F_KEY: u32 = 9;
const F_USER: u32 = 42;
const F_CONTINUOUS: u32 = 88;
const F_LINES_Y: u32 = 93;
const F_LINES_X: u32 = 94;
const F_PIXELS_Y: u32 = 96;
const F_PIXELS_X: u32 = 97;
const MODS: u64 = 0x1E_0000;
/// Trackpad pixels to wheel units: 40 px per 120-unit notch.
const NOTCH: f64 = 3.0;

/// Modifier HID code to (generic flag | device-specific flag).
fn mod_flag(hid: u16) -> u64 {
    match hid {
        0xE0 => 0x4_0001,
        0xE1 => 0x2_0002,
        0xE2 => 0x8_0020,
        0xE3 => 0x10_0008,
        0xE4 => 0x4_2000,
        0xE5 => 0x2_0004,
        0xE6 => 0x8_0040,
        0xE7 => 0x10_0010,
        _ => 0,
    }
}

static TAP: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

extern "C" fn on_event(_: Ref, kind: u32, e: Ref, _: Ref) -> Ref {
    unsafe {
        if kind >= 0xFFFF_FFFE {
            CGEventTapEnable(TAP.load(SeqCst), true);
            return e;
        }
        if CGEventGetIntegerValueField(e, F_USER) == MAGIC {
            return e;
        }
        let int = |f| CGEventGetIntegerValueField(e, f);
        let dbl = |f| CGEventGetDoubleValueField(e, f);
        let core = || app().core.lock().unwrap();
        let (swallow, fx) = match kind {
            5 | 6 | 7 | 27 => {
                let p = CGEventGetLocation(e);
                core().local_move((p.x, p.y), dbl(F_DX), dbl(F_DY))
            }
            1 | 2 => core().local_button(0, kind == 1),
            3 | 4 => core().local_button(1, kind == 3),
            25 | 26 => core().local_button(int(F_BUTTON).clamp(2, 255) as u8, kind == 25),
            22 => {
                let k = if int(F_CONTINUOUS) != 0 { NOTCH } else { 120.0 };
                let (y, x) = if int(F_CONTINUOUS) != 0 { (F_PIXELS_Y, F_PIXELS_X) } else { (F_LINES_Y, F_LINES_X) };
                core().local_scroll((-dbl(x) * k) as f32, (dbl(y) * k) as f32)
            }
            10 | 11 => match keymap::to_hid(int(F_KEY) as u16) {
                Some(hid) => core().local_key(hid, kind == 10, int(F_REPEAT) != 0),
                None => (core().away, vec![]),
            },
            12 => match keymap::to_hid(int(F_KEY) as u16) {
                // Caps Lock only reports toggles.
                Some(CAPS) => {
                    let mut c = core();
                    let (s, mut fx) = c.local_key(CAPS, true, false);
                    fx.extend(c.local_key(CAPS, false, false).1);
                    (s, fx)
                }
                Some(hid) => core().local_key(hid, CGEventGetFlags(e) & mod_flag(hid) & 0xFFFF != 0, false),
                None => (core().away, vec![]),
            },
            _ => (false, vec![]),
        };
        run_fx(fx);
        if swallow { std::ptr::null_mut() } else { e }
    }
}

pub fn trusted() -> bool {
    unsafe { AXIsProcessTrustedWithOptions(std::ptr::null_mut()) }
}

fn ask_trust() {
    let opts = NSDictionary::from_slices(&[ns_string!("AXTrustedCheckOptionPrompt")], &[&*NSNumber::new_bool(true)]);
    unsafe { AXIsProcessTrustedWithOptions(&*opts as *const _ as Ref) };
}

/// macOS shows its own prompt only once per app, so the menu item goes straight to the settings.
/// Asking first makes sure the app is in the list there.
pub fn open_trust_settings() {
    ask_trust();
    open_path(Path::new("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"));
}

/// 18 points at 2x.
pub fn tray_icon_size() -> u32 {
    36
}

pub fn light_taskbar() -> bool {
    true
}

pub fn start_input() {
    if !trusted() {
        ask_trust();
    }
    thread::spawn(|| unsafe {
        let mask = [1, 2, 3, 4, 5, 6, 7, 10, 11, 12, 22, 25, 26, 27].iter().fold(0u64, |m, t| m | 1 << t);
        let tap = loop {
            let t = if trusted() { CGEventTapCreate(1, 0, 0, mask, on_event, std::ptr::null_mut()) } else { std::ptr::null_mut() };
            if !t.is_null() {
                break t;
            }
            thread::sleep(Duration::from_secs(2));
        };
        TAP.store(tap, SeqCst);
        CFRunLoopAddSource(CFRunLoopGetCurrent(), CFMachPortCreateRunLoopSource(std::ptr::null_mut(), tap, 0), kCFRunLoopCommonModes);
        log!("input ready");
        crate::refresh();
        CFRunLoopRun();
    });
}

struct Injector {
    source: Ref,
    pos: CGPoint,
    mods: u64,
    scroll: (f64, f64),
    click: Option<(Instant, u8, CGPoint, i64)>,
    hidden: bool,
}
unsafe impl Send for Injector {}

impl Injector {
    /// The system counts these calls, so they must stay balanced.
    fn hide(&mut self, on: bool) {
        if std::mem::replace(&mut self.hidden, on) != on {
            unsafe {
                if on { CGDisplayHideCursor(CGMainDisplayID()) } else { CGDisplayShowCursor(CGMainDisplayID()) };
            }
        }
    }
}

static INJECTOR: Mutex<Injector> = Mutex::new(Injector {
    source: std::ptr::null_mut(),
    pos: CGPoint { x: 0.0, y: 0.0 },
    mods: 0,
    scroll: (0.0, 0.0),
    click: None,
    hidden: false,
});

pub fn inject(f: Fx) {
    let mut i = INJECTOR.lock().unwrap();
    unsafe {
        if i.source.is_null() {
            i.source = CGEventSourceCreate(1);
            CGEventSourceSetUserData(i.source, MAGIC);
            CGEventSourceSetLocalEventsSuppressionInterval(i.source, 0.0);
            CGSSetConnectionProperty(_CGSDefaultConnection(), _CGSDefaultConnection(), ns_string!("SetsCursorInBackground") as *const _ as Ref, kCFBooleanTrue);
        }
        let post = |e: Ref, mods: u64| {
            if !e.is_null() {
                CGEventSetFlags(e, CGEventGetFlags(e) & !(MODS | 0xFFFF) | mods);
                CGEventPost(0, e);
                CFRelease(e);
            }
        };
        match f {
            Fx::Capture => {
                CGAssociateMouseAndMouseCursorPosition(0);
                i.hide(true);
            }
            Fx::Hide(on) => i.hide(on),
            Fx::Release(p) => {
                if let Some((x, y)) = p {
                    CGWarpMouseCursorPosition(CGPoint { x, y });
                }
                CGAssociateMouseAndMouseCursorPosition(1);
                i.hide(false);
            }
            Fx::MoveTo { x, y, dx, dy, button } => {
                i.pos = CGPoint { x, y };
                let kind = [5, 6, 7, 27][button.map_or(0, |b| b.min(2) as usize + 1)];
                let e = CGEventCreateMouseEvent(i.source, kind, i.pos, button.unwrap_or(0) as u32);
                CGEventSetIntegerValueField(e, F_DX, dx.round() as i64);
                CGEventSetIntegerValueField(e, F_DY, dy.round() as i64);
                if let Some((_, _, _, n)) = i.click.filter(|_| button.is_some()) {
                    CGEventSetIntegerValueField(e, F_CLICKS, n);
                }
                post(e, i.mods);
            }
            Fx::Button { button, down } => {
                if down {
                    let n = match i.click {
                        Some((t, b, p, n)) if b == button && t.elapsed().as_secs_f64() < NSEvent::doubleClickInterval() && (p.x - i.pos.x).hypot(p.y - i.pos.y) < 5.0 => n + 1,
                        _ => 1,
                    };
                    i.click = Some((Instant::now(), button, i.pos, n));
                }
                let kind = [(2, 1), (4, 3), (26, 25)][button.min(2) as usize];
                let e = CGEventCreateMouseEvent(i.source, if down { kind.1 } else { kind.0 }, i.pos, button as u32);
                CGEventSetIntegerValueField(e, F_CLICKS, i.click.map_or(1, |c| c.3));
                post(e, i.mods);
            }
            Fx::Scroll { dx, dy } => {
                i.scroll.0 -= dx as f64 / NOTCH;
                i.scroll.1 += dy as f64 / NOTCH;
                let (x, y) = (i.scroll.0.trunc(), i.scroll.1.trunc());
                i.scroll.0 -= x;
                i.scroll.1 -= y;
                if x != 0.0 || y != 0.0 {
                    post(CGEventCreateScrollWheelEvent2(i.source, 0, 2, y as i32, x as i32, 0), i.mods);
                }
            }
            Fx::Key { hid: CAPS, down, .. } => {
                if down {
                    toggle_caps();
                }
            }
            Fx::Key { hid, down, repeat } => {
                let Some(key) = keymap::from_hid(hid) else { return };
                let e = CGEventCreateKeyboardEvent(i.source, key, down);
                if mod_flag(hid) != 0 {
                    let held = |h: &u16| (mod_flag(*h) & 0xFFFF) & if *h == hid { 0 } else { i.mods } != 0;
                    let mut keys: Vec<u16> = (0xE0..=0xE7).filter(held).collect();
                    if down {
                        keys.push(hid);
                    }
                    i.mods = keys.into_iter().fold(0, |m, h| m | mod_flag(h));
                    CGEventSetType(e, 12);
                }
                if repeat {
                    CGEventSetIntegerValueField(e, F_REPEAT, 1);
                }
                post(e, i.mods);
            }
            Fx::Send(_) | Fx::CycleLayout => unreachable!(),
        }
    }
}

/// Synthetic Caps Lock key events do not change the lock state; this does.
fn toggle_caps() {
    unsafe {
        let s = IOServiceGetMatchingService(0, IOServiceMatching(c"IOHIDSystem".as_ptr()));
        let (mut c, mut on) = (0, false);
        if IOServiceOpen(s, mach_task_self_, 1, &mut c) == 0 {
            if IOHIDGetModifierLockState(c, 1, &mut on) == 0 {
                IOHIDSetModifierLockState(c, 1, !on);
            }
            IOServiceClose(c);
        }
        IOObjectRelease(s);
    }
}

fn display_ids() -> Vec<(u32, String)> {
    let (mut ids, mut n) = ([0u32; 16], 0);
    unsafe {
        CGGetActiveDisplayList(16, ids.as_mut_ptr(), &mut n);
        ids[..n as usize]
            .iter()
            .filter_map(|&d| {
                let u = CGDisplayCreateUUIDFromDisplayID(d);
                if u.is_null() {
                    return None;
                }
                let s = CFUUIDCreateString(std::ptr::null_mut(), u);
                let id = (*(s as *const NSString)).to_string();
                CFRelease(s);
                CFRelease(u);
                Some((d, id))
            })
            .collect()
    }
}

fn screen_number(s: &NSScreen) -> u32 {
    let n = s.deviceDescription().objectForKey(ns_string!("NSScreenNumber"));
    n.and_then(|n| n.downcast::<NSNumber>().ok()).map_or(0, |n| n.as_u32())
}

/// Main thread only, for the screen names.
pub fn displays() -> Vec<Display> {
    let screens = NSScreen::screens(MainThreadMarker::new().expect("main thread"));
    let main = unsafe { CGMainDisplayID() };
    display_ids()
        .into_iter()
        .map(|(d, id)| {
            let r = unsafe { CGDisplayBounds(d) };
            let name = screens.iter().find(|s| screen_number(s) == d).map_or("Mac".into(), |s| s.localizedName().to_string());
            Display { id, name, native: Rect { x: r.origin.x, y: r.origin.y, w: r.size.x, h: r.size.y }, scale: 1.0, primary: d == main }
        })
        .collect()
}

pub fn arrange(to: &[(String, Rect)]) -> Result<(), String> {
    let ids = display_ids();
    unsafe {
        let mut c = std::ptr::null_mut();
        if CGBeginDisplayConfiguration(&mut c) != 0 {
            return Err("无法修改显示设置".into());
        }
        for (id, r) in to {
            let ok = ids.iter().find(|d| d.1 == *id).is_some_and(|d| CGConfigureDisplayOrigin(c, d.0, r.x as i32, r.y as i32) == 0);
            if !ok {
                CGCancelDisplayConfiguration(c);
                return Err("找不到屏幕".into());
            }
        }
        match CGCompleteDisplayConfiguration(c, 2) {
            0 => Ok(()),
            e => Err(format!("错误 {e}")),
        }
    }
}

extern "C" fn on_reconfigure(_: u32, flags: u32, _: Ref) {
    if flags & 1 == 0 {
        displays_changed();
    }
}

pub fn identify() {
    run_on_main(|| {
        let mtm = MainThreadMarker::new().unwrap();
        let ids = display_ids();
        let screens = NSScreen::screens(mtm);
        let windows: Vec<_> = ids
            .iter()
            .enumerate()
            .filter_map(|(i, (d, _))| {
                let s = screens.iter().find(|s| screen_number(s) == *d)?;
                let f = s.frame();
                let size = NSSize::new(360.0, 180.0);
                let at = NSPoint::new(f.origin.x + (f.size.width - size.width) / 2.0, f.origin.y + (f.size.height - size.height) / 2.0);
                let text = NSTextField::labelWithString(&NSString::from_str(&format!("Mac {}", i + 1)), mtm);
                text.setFont(Some(&NSFont::boldSystemFontOfSize(110.0)));
                text.setAlignment(NSTextAlignment::Center);
                let w = unsafe {
                    NSWindow::initWithContentRect_styleMask_backing_defer(NSWindow::alloc(mtm), NSRect::new(at, size), NSWindowStyleMask::Borderless, NSBackingStoreType::Buffered, false)
                };
                unsafe { w.setReleasedWhenClosed(false) };
                w.setLevel(NSScreenSaverWindowLevel);
                w.setContentView(Some(&text));
                w.orderFrontRegardless();
                Some(w)
            })
            .collect();
        let after = dispatch2::DispatchTime::try_from(Duration::from_secs(2)).unwrap();
        // The windows stay on the main thread: they are only parked here until the timer fires.
        IDENTIFY.set(windows);
        let _ = dispatch2::DispatchQueue::main().after(after, || IDENTIFY.take().iter().for_each(|w| w.close()));
    });
}
thread_local!(static IDENTIFY: std::cell::RefCell<Vec<objc2::rc::Retained<NSWindow>>> = const { std::cell::RefCell::new(vec![]) });

pub fn clip_seq() -> i64 {
    autoreleasepool(|_| NSPasteboard::generalPasteboard().changeCount() as i64)
}

pub fn clip_kind() -> Option<ClipKind> {
    autoreleasepool(|_| {
        let types = NSPasteboard::generalPasteboard().types()?;
        let has = |t: &str| types.iter().any(|x| x.to_string() == t);
        if has("org.nspasteboard.ConcealedType") || has("org.nspasteboard.TransientType") {
            None
        } else if has("public.file-url") {
            Some(ClipKind::Files)
        } else if has("public.utf8-plain-text") {
            Some(ClipKind::Text)
        } else if has("public.png") || has("public.tiff") {
            Some(ClipKind::Image)
        } else {
            None
        }
    })
}

/// macOS has no clipboard notification; comparing a counter twice a second is as cheap as it gets.
pub fn watch_clipboard() {
    thread::spawn(|| {
        let mut last = clip_seq();
        loop {
            thread::sleep(Duration::from_millis(500));
            let now = clip_seq();
            if now != last {
                last = now;
                clipboard::changed();
            }
        }
    });
}

pub fn free_space(p: &Path) -> u64 {
    // The folder may not exist yet: ask its nearest existing parent.
    let p = p.ancestors().find(|p| p.exists()).unwrap_or(Path::new("/"));
    let c = CString::new(p.as_os_str().as_encoded_bytes()).unwrap();
    unsafe {
        let mut s: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(c.as_ptr(), &mut s) == 0 { s.f_bavail as u64 * s.f_frsize as u64 } else { u64::MAX }
    }
}

fn agent() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap()).join("Library/LaunchAgents/local.kvm.switch.plist")
}

pub fn autostart() -> bool {
    agent().exists()
}

pub fn set_autostart(on: bool) -> Result<(), String> {
    let err = |e: std::io::Error| e.to_string();
    if !on {
        return std::fs::remove_file(agent()).map_err(err);
    }
    let exe = std::env::current_exe().map_err(err)?;
    let app = exe.ancestors().find(|p| p.extension().is_some_and(|e| e == "app")).ok_or("请从 KVM.app 启动")?;
    let path = app.to_str().ok_or("路径无效")?.replace('&', "&amp;").replace('<', "&lt;");
    std::fs::create_dir_all(agent().parent().unwrap()).map_err(err)?;
    std::fs::write(
        agent(),
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>local.kvm.switch</string>
<key>ProgramArguments</key><array><string>/usr/bin/open</string><string>{path}</string></array>
<key>RunAtLoad</key><true/>
</dict></plist>
"#
        ),
    )
    .map_err(err)
}

pub fn claim(port: u16) -> Result<Option<TcpListener>, String> {
    TcpListener::bind(("::", port)).map(Some).map_err(|e| format!("KVM 可能已经在运行（端口 {port}：{e}）"))
}

pub fn alert_blocking(text: &str) {
    let script = "on run a\ndisplay alert \"KVM\" message (item 1 of a)\nend run";
    let _ = Command::new("/usr/bin/osascript").args(["-e", script, text]).output();
}

pub fn alert(text: &str) {
    let text = text.to_string();
    thread::spawn(move || alert_blocking(&text));
}

pub fn open_path(p: &Path) {
    let _ = Command::new("/usr/bin/open").arg(p).status();
}

pub fn run_on_main(f: impl FnOnce() + Send + 'static) {
    dispatch2::DispatchQueue::main().exec_async(f);
}

pub fn run(ready: impl FnOnce() + Send + 'static) {
    let app = NSApplication::sharedApplication(MainThreadMarker::new().unwrap());
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    unsafe { CGDisplayRegisterReconfigurationCallback(on_reconfigure, std::ptr::null_mut()) };
    // The system waits for the first one to return. The second one stays away while the lid is shut.
    let center = NSWorkspace::sharedWorkspace().notificationCenter();
    for (name, on) in unsafe { [(NSWorkspaceWillSleepNotification, true), (NSWorkspaceDidWakeNotification, false)] } {
        let f = block2::RcBlock::new(move |_: std::ptr::NonNull<NSNotification>| crate::net::pause(on));
        // Observed until the process ends.
        std::mem::forget(unsafe { center.addObserverForName_object_queue_usingBlock(Some(name), None, None, &f) });
    }
    run_on_main(ready);
    app.run();
}
