//! Windows: low-level hooks, injection, displays, clipboard probes, login item.
use crate::core::Fx;
use crate::keymap;
use crate::layout::{Display, Rect};
use crate::proto::ClipKind;
use crate::{app, clipboard, displays_changed, log, run_fx};
use std::ffi::c_void;
use std::net::TcpListener;
use std::path::Path;
use std::process::Command;
use std::ptr::{null, null_mut};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering::SeqCst};
use std::thread;
use std::time::Duration;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows_sys::Win32::System::DataExchange::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Power::RegisterSuspendResumeNotification;
use windows_sys::Win32::System::Registry::*;
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::HiDpi::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

type Job = Box<dyn FnOnce() + Send>;

/// Hidden top-level window of the main thread: receives broadcasts and queued closures.
static MAIN: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
/// Tiny, all but transparent window the hidden cursor rests on. Owned by the hook thread.
static PARK: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static CAPTURED: AtomicBool = AtomicBool::new(false);
/// Where the cursor is parked, and where it was before.
static SPOT: Mutex<((i32, i32), (i32, i32))> = Mutex::new(((0, 0), (0, 0)));
const PARK_SIZE: i32 = 24;

pub fn wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    s.as_ref().encode_wide().chain([0]).collect()
}

fn unwide(s: &[u16]) -> String {
    String::from_utf16_lossy(s.split(|c| *c == 0).next().unwrap())
}

pub fn last_error() -> String {
    std::io::Error::last_os_error().to_string()
}

unsafe fn window(class: &str, proc: WNDPROC, style: u32, ex: u32) -> HWND {
    unsafe {
        let name = wide(class);
        let inst = GetModuleHandleW(null());
        let mut c: WNDCLASSW = std::mem::zeroed();
        (c.lpfnWndProc, c.hInstance, c.lpszClassName) = (proc, inst, name.as_ptr());
        RegisterClassW(&c);
        CreateWindowExW(ex, name.as_ptr(), name.as_ptr(), style, 0, 0, 0, 0, null_mut(), null_mut(), inst, null())
    }
}

fn cursor() -> (i32, i32) {
    let mut p = POINT { x: 0, y: 0 };
    unsafe { GetCursorPos(&mut p) };
    (p.x, p.y)
}

unsafe extern "system" fn on_mouse(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        let e = &*(l as *const MSLLHOOKSTRUCT);
        // Skip everything synthetic, ours included.
        if code != HC_ACTION as i32 || e.flags & LLMHF_INJECTED != 0 {
            return CallNextHookEx(null_mut(), code, w, l);
        }
        let core = || app().core.lock().unwrap();
        let high = (e.mouseData >> 16) as u16;
        let (swallow, fx) = match w as u32 {
            WM_MOUSEMOVE => {
                // e.pt is where the cursor would go, not yet limited to the screens.
                let (cx, cy) = cursor();
                let (from, to) = ((cx as f64, cy as f64), (e.pt.x as f64, e.pt.y as f64));
                let mut c = core();
                let loc = c.clamp(from, to);
                c.local_move(loc, to.0 - from.0, to.1 - from.1)
            }
            m @ (WM_LBUTTONDOWN | WM_LBUTTONUP) => core().local_button(0, m == WM_LBUTTONDOWN),
            m @ (WM_RBUTTONDOWN | WM_RBUTTONUP) => core().local_button(1, m == WM_RBUTTONDOWN),
            m @ (WM_MBUTTONDOWN | WM_MBUTTONUP) => core().local_button(2, m == WM_MBUTTONDOWN),
            m @ (WM_XBUTTONDOWN | WM_XBUTTONUP) => core().local_button(2 + high as u8, m == WM_XBUTTONDOWN),
            WM_MOUSEWHEEL => core().local_scroll(0.0, high as i16 as f32),
            WM_MOUSEHWHEEL => core().local_scroll(high as i16 as f32, 0.0),
            _ => (false, vec![]),
        };
        run_fx(fx);
        if swallow { 1 } else { CallNextHookEx(null_mut(), code, w, l) }
    }
}

unsafe extern "system" fn on_key(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        let e = &*(l as *const KBDLLHOOKSTRUCT);
        if code != HC_ACTION as i32 || e.flags & LLKHF_INJECTED != 0 {
            return CallNextHookEx(null_mut(), code, w, l);
        }
        let mut sc = e.scanCode as u16;
        // Right Shift is flagged as extended although its scancode is not.
        if e.flags & LLKHF_EXTENDED != 0 && sc != 0x36 {
            sc |= 0xE000;
        }
        let (swallow, fx) = {
            let mut c = app().core.lock().unwrap();
            match keymap::to_hid(sc) {
                Some(hid) => c.local_key(hid, e.flags & LLKHF_UP == 0, false),
                None => (c.away, vec![]),
            }
        };
        run_fx(fx);
        if swallow { 1 } else { CallNextHookEx(null_mut(), code, w, l) }
    }
}

unsafe extern "system" fn park_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        match m {
            WM_APP if CAPTURED.load(SeqCst) => {
                let (x, y) = SPOT.lock().unwrap().0;
                SetWindowPos(h, HWND_TOPMOST, x - PARK_SIZE / 2, y - PARK_SIZE / 2, PARK_SIZE, PARK_SIZE, SWP_NOACTIVATE | SWP_SHOWWINDOW);
                // Nudge, so the window is asked for its (empty) cursor.
                SetCursorPos(x + 1, y);
                SetCursorPos(x, y);
                0
            }
            WM_APP => {
                ShowWindow(h, SW_HIDE);
                0
            }
            WM_SETCURSOR => {
                SetCursor(null_mut());
                1
            }
            _ => DefWindowProcW(h, m, w, l),
        }
    }
}

pub fn start_input() {
    thread::spawn(|| unsafe {
        let park = window("kvm-park", Some(park_proc), WS_POPUP, WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE);
        SetLayeredWindowAttributes(park, 0, 1, LWA_ALPHA);
        PARK.store(park, SeqCst);
        let inst = GetModuleHandleW(null());
        let mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(on_mouse), inst, 0);
        let key = SetWindowsHookExW(WH_KEYBOARD_LL, Some(on_key), inst, 0);
        if mouse.is_null() || key.is_null() {
            log!("hooks: {}", last_error());
            alert("无法监听键盘和鼠标，请查看配置文件夹里的 kvm.log");
            return;
        }
        log!("input ready");
        pump();
    });
}

fn pump() {
    unsafe {
        let mut m: MSG = std::mem::zeroed();
        while GetMessageW(&mut m, null_mut(), 0, 0) > 0 {
            TranslateMessage(&m);
            DispatchMessageW(&m);
        }
    }
}

fn mouse_input(flags: u32, dx: i32, dy: i32, data: i32) {
    let mi = MOUSEINPUT { dx, dy, mouseData: data as u32, dwFlags: flags, time: 0, dwExtraInfo: 0 };
    send_input(INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi } });
}

fn send_input(i: INPUT) {
    if crate::service::send(&i) {
        return;
    }
    if unsafe { SendInput(1, &i, size_of::<INPUT>() as i32) } == 0 {
        log!("Windows refused injected input (administrator window or lock screen?)");
    }
}

pub fn inject(f: Fx) {
    static SCROLL: Mutex<(f32, f32)> = Mutex::new((0.0, 0.0));
    unsafe {
        match f {
            // Only sent on the Mac.
            Fx::Hide(_) => {}
            Fx::Capture => {
                let at = cursor();
                let mon = MonitorFromPoint(POINT { x: at.0, y: at.1 }, MONITOR_DEFAULTTONEAREST);
                let mut i: MONITORINFO = std::mem::zeroed();
                i.cbSize = size_of::<MONITORINFO>() as u32;
                GetMonitorInfoW(mon, &mut i);
                let spot = ((i.rcMonitor.left + i.rcMonitor.right) / 2, (i.rcMonitor.top + i.rcMonitor.bottom) / 2);
                *SPOT.lock().unwrap() = (spot, at);
                CAPTURED.store(true, SeqCst);
                SetCursorPos(spot.0, spot.1);
                PostMessageW(PARK.load(SeqCst), WM_APP, 0, 0);
            }
            Fx::Release(p) => {
                if CAPTURED.swap(false, SeqCst) {
                    let (x, y) = p.map_or(SPOT.lock().unwrap().1, |(x, y)| (x as i32, y as i32));
                    PostMessageW(PARK.load(SeqCst), WM_APP, 0, 0);
                    SetCursorPos(x, y);
                }
            }
            Fx::MoveTo { x, y, .. } => {
                // Absolute coordinates, so Windows does not accelerate an already accelerated motion.
                let m = |i| GetSystemMetrics(i);
                let norm = |v: f64, origin: i32, size: i32| ((v.floor() as i64 - origin as i64) * 65536 + size as i64 - 1).div_euclid(size.max(1) as i64) as i32;
                let nx = norm(x, m(SM_XVIRTUALSCREEN), m(SM_CXVIRTUALSCREEN));
                let ny = norm(y, m(SM_YVIRTUALSCREEN), m(SM_CYVIRTUALSCREEN));
                mouse_input(MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK, nx, ny, 0);
            }
            Fx::Button { button, down } => {
                let (d, u, data) = match button {
                    0 => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, 0),
                    1 => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, 0),
                    2 => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, 0),
                    n => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, n as i32 - 2),
                };
                // "Swap left and right buttons" would also apply to injected clicks.
                let swapped = button < 2 && GetSystemMetrics(SM_SWAPBUTTON) != 0;
                let (d, u) = match (swapped, button) {
                    (true, 0) => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
                    (true, _) => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
                    _ => (d, u),
                };
                mouse_input(if down { d } else { u }, 0, 0, data);
            }
            Fx::Scroll { dx, dy } => {
                let (x, y) = {
                    let mut s = SCROLL.lock().unwrap();
                    *s = (s.0 + dx, s.1 + dy);
                    let whole = (s.0.trunc(), s.1.trunc());
                    *s = (s.0 - whole.0, s.1 - whole.1);
                    (whole.0 as i32, whole.1 as i32)
                };
                if y != 0 {
                    mouse_input(MOUSEEVENTF_WHEEL, 0, 0, y);
                }
                if x != 0 {
                    mouse_input(MOUSEEVENTF_HWHEEL, 0, 0, x);
                }
            }
            Fx::Key { hid, down, .. } => {
                let Some(sc) = keymap::from_hid(hid) else { return };
                let flags = KEYEVENTF_SCANCODE | if sc & 0xE000 != 0 { KEYEVENTF_EXTENDEDKEY } else { 0 } | if down { 0 } else { KEYEVENTF_KEYUP };
                let ki = KEYBDINPUT { wVk: 0, wScan: sc & 0xFF, dwFlags: flags, time: 0, dwExtraInfo: 0 };
                send_input(INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki } });
            }
            Fx::Send(_) | Fx::CycleLayout => unreachable!(),
        }
    }
}

/// Every monitor with its GDI device name, in a stable order.
fn monitors() -> Vec<(Vec<u16>, Display)> {
    unsafe extern "system" fn add(m: HMONITOR, _: HDC, _: *mut RECT, out: LPARAM) -> i32 {
        unsafe {
            let out = &mut *(out as *mut Vec<(Vec<u16>, Display)>);
            let mut i: MONITORINFOEXW = std::mem::zeroed();
            i.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
            if GetMonitorInfoW(m, &mut i as *mut _ as *mut MONITORINFO) == 0 {
                return 1;
            }
            let mut d: DISPLAY_DEVICEW = std::mem::zeroed();
            d.cb = size_of::<DISPLAY_DEVICEW>() as u32;
            // 1 = EDD_GET_DEVICE_INTERFACE_NAME: an id that survives re-plugging.
            let named = EnumDisplayDevicesW(i.szDevice.as_ptr(), 0, &mut d, 1) != 0;
            let device = unwide(&i.szDevice);
            let (id, name) = if named { (unwide(&d.DeviceID), unwide(&d.DeviceString)) } else { (device.clone(), device) };
            let (mut dpi, mut dpi_y) = (96, 96);
            GetDpiForMonitor(m, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y);
            let r = i.monitorInfo.rcMonitor;
            let native = Rect { x: r.left as f64, y: r.top as f64, w: (r.right - r.left) as f64, h: (r.bottom - r.top) as f64 };
            let primary = i.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0;
            out.push((i.szDevice.to_vec(), Display { id, name, native, scale: dpi as f64 / 96.0, primary }));
            1
        }
    }
    let mut out = vec![];
    unsafe { EnumDisplayMonitors(null_mut(), null(), Some(add), &mut out as *mut _ as LPARAM) };
    out.sort_by(|a: &(Vec<u16>, Display), b| a.0.cmp(&b.0));
    out
}

pub fn displays() -> Vec<Display> {
    monitors().into_iter().map(|m| m.1).collect()
}

pub fn arrange(to: &[(String, Rect)]) -> Result<(), String> {
    let now = monitors();
    // Stage every position in the registry, then switch once.
    let stage = |device: &[u16], x: f64, y: f64| unsafe {
        let mut m: DEVMODEW = std::mem::zeroed();
        m.dmSize = size_of::<DEVMODEW>() as u16;
        m.dmFields = DM_POSITION;
        m.Anonymous1.Anonymous2.dmPosition = POINTL { x: x as i32, y: y as i32 };
        ChangeDisplaySettingsExW(device.as_ptr(), &m, null_mut(), CDS_UPDATEREGISTRY | CDS_NORESET, null())
    };
    let mut r = Ok(());
    for (device, d) in &now {
        let Some((_, p)) = to.iter().find(|t| t.0 == d.id) else {
            r = Err("屏幕已变化".to_string());
            break;
        };
        let code = stage(device, p.x, p.y);
        if code != DISP_CHANGE_SUCCESSFUL {
            r = Err(format!("错误 {code}"));
            break;
        }
    }
    if r.is_ok() {
        let code = unsafe { ChangeDisplaySettingsExW(null(), null(), null_mut(), 0, null()) };
        if code == DISP_CHANGE_SUCCESSFUL {
            return Ok(());
        }
        r = Err(format!("错误 {code}"));
    }
    for (device, d) in &now {
        stage(device, d.native.x, d.native.y);
    }
    unsafe { ChangeDisplaySettingsExW(null(), null(), null_mut(), 0, null()) };
    r
}

pub fn identify() {
    run_on_main(|| unsafe {
        let font = CreateFontW(-150, 0, 0, 0, FW_BOLD as i32, 0, 0, 0, DEFAULT_CHARSET as u32, 0, 0, 0, 0, wide("Segoe UI").as_ptr());
        let windows: Vec<usize> = displays()
            .iter()
            .enumerate()
            .map(|(i, d)| {
                let (w, h) = (900, 260);
                let r = d.native;
                let (x, y) = ((r.x + r.w / 2.0) as i32 - w / 2, (r.y + r.h / 2.0) as i32 - h / 2);
                let text = wide(format!("Windows {}", i + 1));
                // 1 = SS_CENTER, 0x200 = SS_CENTERIMAGE
                let style = WS_POPUP | WS_VISIBLE | WS_BORDER | 1 | 0x200;
                let hwnd = CreateWindowExW(WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, wide("STATIC").as_ptr(), text.as_ptr(), style, x, y, w, h, null_mut(), null_mut(), null_mut(), null());
                SendMessageW(hwnd, WM_SETFONT, font as usize, 1);
                hwnd as usize
            })
            .collect();
        let font = font as usize;
        thread::spawn(move || {
            thread::sleep(Duration::from_secs(2));
            run_on_main(move || {
                for w in windows {
                    DestroyWindow(w as HWND);
                }
                DeleteObject(font as HGDIOBJ);
            });
        });
    });
}

pub fn clip_seq() -> i64 {
    unsafe { GetClipboardSequenceNumber() as i64 }
}

pub fn clip_kind() -> Option<ClipKind> {
    let has = |f: u32| unsafe { IsClipboardFormatAvailable(f) != 0 };
    let named = |n: &str| has(unsafe { RegisterClipboardFormatW(wide(n).as_ptr()) });
    if named("ExcludeClipboardContentFromMonitorProcessing") || named("Clipboard Viewer Ignore") {
        return None;
    }
    // CF_HDROP, CF_UNICODETEXT, CF_DIB, CF_DIBV5
    [(15, ClipKind::Files), (13, ClipKind::Text), (8, ClipKind::Image), (17, ClipKind::Image)].into_iter().find(|f| has(f.0)).map(|f| f.1)
}

pub fn watch_clipboard() {
    if unsafe { AddClipboardFormatListener(MAIN.load(SeqCst)) } == 0 {
        log!("clipboard listener: {}", last_error());
    }
}

pub fn free_space(p: &Path) -> u64 {
    // The folder may not exist yet: ask its nearest existing parent.
    let Some(p) = p.ancestors().find(|p| p.exists()) else { return u64::MAX };
    let mut free = 0;
    if unsafe { GetDiskFreeSpaceExW(wide(p).as_ptr(), &mut free, null_mut(), null_mut()) } == 0 { u64::MAX } else { free }
}

const RUN: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";

pub fn autostart() -> bool {
    unsafe { RegGetValueW(HKEY_CURRENT_USER, wide(RUN).as_ptr(), wide("KVM").as_ptr(), RRF_RT_REG_SZ, null_mut(), null_mut(), null_mut()) == 0 }
}

pub fn set_autostart(on: bool) -> Result<(), String> {
    set_autostart_to(on, &std::env::current_exe().map_err(|e| e.to_string())?)
}

pub fn set_autostart_to(on: bool, exe: &Path) -> Result<(), String> {
    let (key, name) = (wide(RUN), wide("KVM"));
    let code = if on {
        let v = wide(format!("\"{}\"", exe.display()));
        unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), REG_SZ, v.as_ptr().cast(), v.len() as u32 * 2) }
    } else {
        unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr()) }
    };
    if code == 0 { Ok(()) } else { Err(std::io::Error::from_raw_os_error(code as i32).to_string()) }
}

pub fn trusted() -> bool {
    true
}

pub fn open_trust_settings() {}

pub fn tray_icon_size() -> u32 {
    unsafe { GetSystemMetrics(SM_CXSMICON) as u32 }
}

pub fn light_taskbar() -> bool {
    let key = wide("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize");
    let (mut v, mut n) = (0u32, 4u32);
    let r = unsafe { RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), wide("SystemUsesLightTheme").as_ptr(), RRF_RT_REG_DWORD, null_mut(), &mut v as *mut u32 as *mut c_void, &mut n) };
    r == 0 && v == 1
}

/// Takes the single-instance lock and prepares the main thread's window.
pub fn claim(_: u16) -> Result<Option<TcpListener>, String> {
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let name = wide("Local\\kvm-switch");
        let taken = || {
            let m = CreateMutexW(null(), 0, name.as_ptr());
            let taken = GetLastError() == ERROR_ALREADY_EXISTS;
            if taken {
                CloseHandle(m);
            }
            taken
        };
        // After pairing again, the old process may need a moment to go.
        let tries = if std::env::args().any(|a| a == "--restart") { 30 } else { 1 };
        if (0..tries).all(|i| {
            if i > 0 {
                thread::sleep(Duration::from_millis(100));
            }
            taken()
        }) {
            return Err("KVM 已经在运行，请看任务栏右下角的图标。".into());
        }
        let h = window("kvm-main", Some(main_proc), WS_POPUP, WS_EX_TOOLWINDOW);
        if h.is_null() {
            return Err(last_error());
        }
        MAIN.store(h, SeqCst);
        // Laptops with Modern Standby only tell those who ask.
        RegisterSuspendResumeNotification(h, DEVICE_NOTIFY_WINDOW_HANDLE);
    }
    Ok(None)
}

unsafe extern "system" fn main_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        match m {
            WM_APP => {
                let job: Box<Job> = Box::from_raw(l as *mut Job);
                job();
                0
            }
            WM_CLIPBOARDUPDATE => {
                clipboard::changed();
                0
            }
            WM_DISPLAYCHANGE | WM_DPICHANGED | WM_SETTINGCHANGE => {
                displays_changed();
                // The taskbar may have switched between light and dark.
                crate::refresh();
                DefWindowProcW(h, m, w, l)
            }
            WM_POWERBROADCAST => {
                match w as u32 {
                    PBT_APMSUSPEND => crate::net::pause(true),
                    PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND => crate::net::pause(false),
                    _ => {}
                }
                1
            }
            _ => DefWindowProcW(h, m, w, l),
        }
    }
}

pub fn alert_blocking(text: &str) {
    unsafe { MessageBoxW(null_mut(), wide(text).as_ptr(), wide("KVM").as_ptr(), MB_OK | MB_ICONINFORMATION | MB_SETFOREGROUND) };
}

pub fn ask(text: &str) -> bool {
    unsafe { MessageBoxW(null_mut(), wide(text).as_ptr(), wide("KVM").as_ptr(), MB_YESNO | MB_ICONWARNING | MB_SETFOREGROUND) == IDYES }
}

pub fn alert(text: &str) {
    let text = text.to_string();
    thread::spawn(move || alert_blocking(&text));
}

pub fn open_path(p: &Path) {
    let _ = Command::new("explorer").arg(p).spawn();
}

pub fn run_on_main(f: impl FnOnce() + Send + 'static) {
    let job: Box<Job> = Box::new(Box::new(f));
    unsafe { PostMessageW(MAIN.load(SeqCst), WM_APP, 0, Box::into_raw(job) as LPARAM) };
}

pub fn run(ready: impl FnOnce() + Send + 'static) {
    ready();
    pump();
}
