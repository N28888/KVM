//! Optional Windows service that lets KVM reach administrator windows, UAC prompts and the lock
//! screen, which refuse input from ordinary programs.
//!
//! `--service` runs as SYSTEM and keeps one `--helper` alive in the session on screen. The helper
//! only replays keyboard and mouse events that the normal KVM process writes to a pipe. Network,
//! clipboard and windows stay in the unprivileged process.
use crate::platform::{last_error, wide};
use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicPtr, Ordering::SeqCst};
use std::sync::{LazyLock, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Security::Authorization::*;
use windows_sys::Win32::Security::*;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::JobObjects::*;
use windows_sys::Win32::System::Pipes::*;
use windows_sys::Win32::System::RemoteDesktop::*;
use windows_sys::Win32::System::Services::*;
use windows_sys::Win32::System::StationsAndDesktops::*;
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

const NAME: &str = "kvm-switch";
/// FILE_WRITE_DATA, plus what opening a file always asks for and reading its owner. Leaves out
/// the right to create further instances of the pipe.
const PIPE_ACCESS: u32 = 0x12_0082;

/// Where the service runs from. Only administrators can write there, so nobody else can swap
/// the program that gets SYSTEM rights.
fn home() -> PathBuf {
    static HOME: LazyLock<PathBuf> = LazyLock::new(|| unsafe {
        use std::os::windows::ffi::OsStringExt;
        let mut p = null_mut();
        // Not %ProgramFiles%: the user can change their environment.
        if SHGetKnownFolderPath(&FOLDERID_ProgramFiles, 0, null_mut(), &mut p) != 0 {
            return "C:\\Program Files\\KVM".into();
        }
        let n = (0..).take_while(|&i| *p.add(i) != 0).count();
        let s = std::ffi::OsString::from_wide(std::slice::from_raw_parts(p, n));
        CoTaskMemFree(p as *const c_void);
        PathBuf::from(s).join("KVM")
    });
    HOME.clone()
}

pub fn installed_exe() -> PathBuf {
    home().join("kvm.exe")
}

fn same(a: &Path, b: &Path) -> bool {
    a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy())
}

/// This process is the installed copy, the only one the helper listens to.
fn is_installed_copy() -> bool {
    static IS: LazyLock<bool> = LazyLock::new(|| std::env::current_exe().is_ok_and(|e| same(&e, &installed_exe())));
    *IS
}

/// Closes a service handle when dropped.
struct Sc(SC_HANDLE);
impl Drop for Sc {
    fn drop(&mut self) {
        unsafe { CloseServiceHandle(self.0) };
    }
}

fn open(manager: u32, service: u32) -> Result<(Sc, Option<Sc>), String> {
    unsafe {
        let m = OpenSCManagerW(null(), null(), manager);
        if m.is_null() {
            return Err(last_error());
        }
        let m = Sc(m);
        let s = OpenServiceW(m.0, wide(NAME).as_ptr(), service);
        if s.is_null() && GetLastError() != ERROR_SERVICE_DOES_NOT_EXIST {
            return Err(last_error());
        }
        Ok((m, (!s.is_null()).then_some(Sc(s))))
    }
}

/// Installed, and usable by this copy of the program.
pub fn enabled() -> bool {
    is_installed_copy() && matches!(open(SC_MANAGER_CONNECT, SERVICE_QUERY_STATUS), Ok((_, Some(_))))
}

// ---- Installing: runs elevated, started by the menu ----

/// Asks for administrator rights and installs or removes the service. Err(None) if the user declined.
pub fn set_enabled(on: bool) -> Result<(), Option<String>> {
    elevated(if on { "--install-service" } else { "--remove-service" })
}

/// Runs this program as administrator. Err(None) if the user declined or has seen the error.
pub fn elevated(arg: &str) -> Result<(), Option<String>> {
    let exe = std::env::current_exe().map_err(|e| Some(e.to_string()))?;
    let (verb, file, arg) = (wide("runas"), wide(exe), wide(arg));
    unsafe {
        let mut i: SHELLEXECUTEINFOW = std::mem::zeroed();
        i.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
        i.fMask = SEE_MASK_NOCLOSEPROCESS;
        (i.lpVerb, i.lpFile, i.lpParameters, i.nShow) = (verb.as_ptr(), file.as_ptr(), arg.as_ptr(), SW_SHOWNORMAL);
        if ShellExecuteExW(&mut i) == 0 {
            return Err(if GetLastError() == ERROR_CANCELLED { None } else { Some(last_error()) });
        }
        WaitForSingleObject(i.hProcess, INFINITE);
        let mut code = 1;
        GetExitCodeProcess(i.hProcess, &mut code);
        CloseHandle(i.hProcess);
        // The elevated process has already explained what went wrong.
        if code == 0 { Ok(()) } else { Err(None) }
    }
}

/// `--install-service` and `--remove-service`. Returns the exit code.
pub fn change(on: bool) -> i32 {
    let r = stop_and_delete().and_then(|_| if on { install() } else { Ok(()) });
    match r {
        Ok(()) => 0,
        Err(e) => {
            crate::platform::alert_blocking(&format!("{}系统服务失败：{e}", if on { "安装" } else { "卸载" }));
            1
        }
    }
}

fn stop_and_delete() -> Result<(), String> {
    let (_m, Some(s)) = open(SC_MANAGER_CONNECT, SERVICE_STOP | SERVICE_QUERY_STATUS | DELETE)? else { return Ok(()) };
    unsafe {
        let mut st: SERVICE_STATUS = std::mem::zeroed();
        ControlService(s.0, SERVICE_CONTROL_STOP, &mut st);
        for _ in 0..100 {
            if QueryServiceStatus(s.0, &mut st) == 0 || st.dwCurrentState == SERVICE_STOPPED {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        if DeleteService(s.0) == 0 && GetLastError() != ERROR_SERVICE_MARKED_FOR_DELETE {
            return Err(last_error());
        }
    }
    Ok(())
}

fn install() -> Result<(), String> {
    let (from, to) = (std::env::current_exe().map_err(|e| e.to_string())?, installed_exe());
    if !same(&from, &to) {
        let copy = || {
            std::fs::create_dir_all(home())?;
            std::fs::write(&to, std::fs::read(&from)?)
        };
        // An older helper may need a moment to let go of the file.
        let mut r = copy();
        for _ in 0..30 {
            if r.is_ok() {
                break;
            }
            thread::sleep(Duration::from_millis(100));
            r = copy();
        }
        r.map_err(|e| format!("无法写入 {}：{e}", to.display()))?;
    }
    let command = wide(format!("\"{}\" --service", to.display()));
    let (m, _) = open(SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE, SERVICE_QUERY_STATUS)?;
    unsafe {
        let mut s = null_mut();
        // The old entry lingers until the last program looking at it closes its handle.
        for _ in 0..30 {
            s = CreateServiceW(m.0, wide(NAME).as_ptr(), wide("KVM 输入服务").as_ptr(), SERVICE_START, SERVICE_WIN32_OWN_PROCESS, SERVICE_AUTO_START, SERVICE_ERROR_NORMAL, command.as_ptr(), null(), null_mut(), null(), null(), null());
            if !s.is_null() || GetLastError() != ERROR_SERVICE_MARKED_FOR_DELETE {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        if s.is_null() {
            return Err(last_error());
        }
        let s = Sc(s);
        if StartServiceW(s.0, 0, null()) == 0 { Err(last_error()) } else { Ok(()) }
    }
}

// ---- The service: SYSTEM, no desktop ----

/// Next to the program, because SYSTEM has no profile worth looking into. Never logs input.
fn note(line: String) {
    if let Ok(mut f) = OpenOptions::new().append(true).create(true).open(home().join("service.log")) {
        let _ = writeln!(f, "[{}] {line}", std::process::id());
    }
}

static STATUS: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static STOP: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
/// Another session came to the screen.
static WAKE: AtomicPtr<c_void> = AtomicPtr::new(null_mut());

fn report(state: u32) {
    let mut s: SERVICE_STATUS = unsafe { std::mem::zeroed() };
    (s.dwServiceType, s.dwCurrentState) = (SERVICE_WIN32_OWN_PROCESS, state);
    if state == SERVICE_RUNNING {
        s.dwControlsAccepted = SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE;
    }
    unsafe { SetServiceStatus(STATUS.load(SeqCst), &s) };
}

unsafe extern "system" fn control(code: u32, _: u32, _: *mut c_void, _: *mut c_void) -> u32 {
    match code {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => unsafe { SetEvent(STOP.load(SeqCst)) },
        SERVICE_CONTROL_SESSIONCHANGE => unsafe { SetEvent(WAKE.load(SeqCst)) },
        SERVICE_CONTROL_INTERROGATE => 1,
        _ => return ERROR_CALL_NOT_IMPLEMENTED,
    };
    NO_ERROR
}

pub fn run_service() {
    unsafe {
        let mut name = wide(NAME);
        let table = [SERVICE_TABLE_ENTRYW { lpServiceName: name.as_mut_ptr(), lpServiceProc: Some(service_main) }, std::mem::zeroed()];
        StartServiceCtrlDispatcherW(table.as_ptr());
    }
}

unsafe extern "system" fn service_main(_: u32, _: *mut windows_sys::core::PWSTR) {
    unsafe {
        STOP.store(CreateEventW(null(), 1, 0, null()), SeqCst);
        WAKE.store(CreateEventW(null(), 0, 0, null()), SeqCst);
        STATUS.store(RegisterServiceCtrlHandlerExW(wide(NAME).as_ptr(), Some(control), null()), SeqCst);
        let _ = std::fs::remove_file(home().join("service.log"));
        report(SERVICE_RUNNING);
        // Takes the helper down with the service, however it ends.
        let job = CreateJobObjectW(null(), null());
        let mut limit: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        limit.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        SetInformationJobObject(job, JobObjectExtendedLimitInformation, &limit as *const _ as *const c_void, size_of_val(&limit) as u32);
        let (stop, wake) = (STOP.load(SeqCst), WAKE.load(SeqCst));
        loop {
            let session = WTSGetActiveConsoleSessionId();
            let helper = if session == u32::MAX { Ok(null_mut()) } else { spawn_helper(session, job) };
            match &helper {
                Ok(_) => note(format!("session {session}: helper started")),
                Err(e) => note(format!("session {session}: helper: {e}")),
            }
            let helper = helper.unwrap_or(null_mut());
            let on = [stop, wake, helper];
            let mut woke;
            loop {
                woke = WaitForMultipleObjects(if helper.is_null() { 2 } else { 3 }, on.as_ptr(), 0, INFINITE);
                // Locking and unlocking also count as session changes.
                if woke != WAIT_OBJECT_0 + 1 || WTSGetActiveConsoleSessionId() != session || helper.is_null() {
                    break;
                }
            }
            if !helper.is_null() {
                TerminateProcess(helper, 0);
                WaitForSingleObject(helper, 2000);
                CloseHandle(helper);
            }
            if woke == WAIT_OBJECT_0 {
                break;
            }
            // Do not spin if it keeps failing.
            if WaitForSingleObject(stop, 1000) == WAIT_OBJECT_0 {
                break;
            }
        }
        note("stopped".into());
        report(SERVICE_STOPPED);
    }
}

/// Starts the helper as SYSTEM, but inside the user's session.
unsafe fn spawn_helper(session: u32, job: HANDLE) -> Result<HANDLE, String> {
    unsafe {
        let (mut own, mut token) = (null_mut(), null_mut());
        if OpenProcessToken(GetCurrentProcess(), TOKEN_DUPLICATE | TOKEN_QUERY, &mut own) == 0 {
            return Err(last_error());
        }
        let ok = DuplicateTokenEx(own, TOKEN_ALL_ACCESS, null(), SecurityIdentification, TokenPrimary, &mut token);
        let e = last_error();
        CloseHandle(own);
        if ok == 0 {
            return Err(e);
        }
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let mut line = wide(format!("\"{}\" --helper", exe.display()));
        let mut desktop = wide("winsta0\\default");
        let mut s: STARTUPINFOW = std::mem::zeroed();
        (s.cb, s.lpDesktop) = (size_of::<STARTUPINFOW>() as u32, desktop.as_mut_ptr());
        let mut p: PROCESS_INFORMATION = std::mem::zeroed();
        let ok = SetTokenInformation(token, TokenSessionId, &session as *const u32 as *const c_void, 4) != 0
            && CreateProcessAsUserW(token, wide(&exe).as_ptr(), line.as_mut_ptr(), null(), null(), 0, CREATE_SUSPENDED, null(), null(), &s, &mut p) != 0;
        let e = last_error();
        CloseHandle(token);
        if !ok {
            return Err(e);
        }
        AssignProcessToJobObject(job, p.hProcess);
        ResumeThread(p.hThread);
        CloseHandle(p.hThread);
        Ok(p.hProcess)
    }
}

// ---- The helper: SYSTEM, in the user's session ----

fn pipe_name() -> String {
    let mut session = 0;
    unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) };
    format!("\\\\.\\pipe\\kvm-input-{session}")
}

pub fn run_helper() {
    let e = unsafe { listen() };
    note(format!("helper: {e}"));
}

unsafe fn listen() -> String {
    unsafe {
        // SYSTEM owns it, which the other side checks. People at this computer may only write.
        let sddl = wide(format!("O:SYD:P(A;;GA;;;SY)(A;;0x{PIPE_ACCESS:x};;;IU)"));
        let mut sd = null_mut();
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1, &mut sd, null_mut()) == 0 {
            return last_error();
        }
        let sa = SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: sd, bInheritHandle: 0 };
        let mode = PIPE_TYPE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;
        let h = CreateNamedPipeW(wide(pipe_name()).as_ptr(), PIPE_ACCESS_INBOUND | FILE_FLAG_FIRST_PIPE_INSTANCE, mode, 1, 0, 65536, 0, &sa);
        if h == INVALID_HANDLE_VALUE {
            return last_error();
        }
        let mut pipe = File::from_raw_handle(h);
        let mut out = Output::default();
        loop {
            if ConnectNamedPipe(h, null_mut()) == 0 && GetLastError() != ERROR_PIPE_CONNECTED {
                return last_error();
            }
            match client(h) {
                Some(p) if same(&p, &installed_exe()) => {
                    note("client connected".into());
                    let mut buf = [0; size_of::<INPUT>()];
                    while pipe.read_exact(&mut buf).is_ok() {
                        out.play(std::ptr::read_unaligned(buf.as_ptr().cast()));
                    }
                    note("client left".into());
                }
                p => note(format!("refused {p:?}")),
            }
            DisconnectNamedPipe(h);
        }
    }
}

/// The program at the other end of the pipe.
unsafe fn client(pipe: HANDLE) -> Option<PathBuf> {
    unsafe {
        let mut pid = 0;
        if GetNamedPipeClientProcessId(pipe, &mut pid) == 0 {
            return None;
        }
        let p = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if p.is_null() {
            return None;
        }
        let (mut buf, mut n) = ([0u16; 1024], 1024);
        let ok = QueryFullProcessImageNameW(p, 0, buf.as_mut_ptr(), &mut n);
        CloseHandle(p);
        (ok != 0).then(|| String::from_utf16_lossy(&buf[..n as usize]).into())
    }
}

#[derive(Default)]
struct Output {
    /// The desktop this thread types on: "Default", or "Winlogon" for UAC and the lock screen.
    desktop: String,
    handle: usize,
    checked: Option<Instant>,
    failing: bool,
}

impl Output {
    fn play(&mut self, i: INPUT) {
        // The only thing this process does for others.
        if i.r#type != INPUT_MOUSE && i.r#type != INPUT_KEYBOARD {
            return;
        }
        let send = || unsafe { SendInput(1, &i, size_of::<INPUT>() as i32) } != 0;
        if self.checked.is_none_or(|t| t.elapsed() > Duration::from_millis(50)) {
            self.follow();
        }
        let ok = send() || {
            self.follow();
            send()
        };
        if self.failing == ok {
            self.failing = !ok;
            note(if ok { "input works again".into() } else { format!("input refused on {}: {}", self.desktop, last_error()) });
        }
    }

    /// Moves this thread to whichever desktop is on screen.
    fn follow(&mut self) {
        self.checked = Some(Instant::now());
        unsafe {
            let d = OpenInputDesktop(0, 0, GENERIC_ALL);
            if d.is_null() {
                return;
            }
            let mut name = [0u16; 64];
            GetUserObjectInformationW(d, UOI_NAME, name.as_mut_ptr().cast(), size_of_val(&name) as u32, null_mut());
            let name = String::from_utf16_lossy(name.split(|c| *c == 0).next().unwrap());
            if name == self.desktop || SetThreadDesktop(d) == 0 {
                CloseDesktop(d);
                return;
            }
            note(format!("desktop {name}"));
            self.desktop = name;
            let old = std::mem::replace(&mut self.handle, d as usize);
            if old != 0 {
                CloseDesktop(old as HDESK);
            }
        }
    }
}

// ---- The normal KVM process ----

/// Plays one event through the helper. False if there is none, so the caller does it itself.
pub fn send(i: &INPUT) -> bool {
    static PIPE: Mutex<(Option<File>, Option<Instant>)> = Mutex::new((None, None));
    if !is_installed_copy() {
        return false;
    }
    let mut p = PIPE.lock().unwrap();
    if p.0.is_none() && p.1.is_none_or(|t| t.elapsed() > Duration::from_secs(1)) {
        *p = (connect().ok(), Some(Instant::now()));
    }
    let Some(f) = &mut p.0 else { return false };
    let bytes = unsafe { std::slice::from_raw_parts(i as *const INPUT as *const u8, size_of::<INPUT>()) };
    let ok = f.write_all(bytes).is_ok();
    if !ok {
        p.0 = None;
    }
    ok
}

fn connect() -> io::Result<File> {
    let f = OpenOptions::new().access_mode(PIPE_ACCESS).security_qos_flags(SECURITY_IDENTIFICATION).open(pipe_name())?;
    // Anyone could have created a pipe with this name; it will carry passwords.
    unsafe {
        let (mut owner, mut sd) = (null_mut(), null_mut());
        let r = GetSecurityInfo(f.as_raw_handle(), SE_KERNEL_OBJECT, OWNER_SECURITY_INFORMATION, &mut owner, null_mut(), null_mut(), null_mut(), &mut sd);
        let ok = r == ERROR_SUCCESS && IsWellKnownSid(owner, WinLocalSystemSid) != 0;
        LocalFree(sd);
        if !ok {
            return Err(io::Error::other("the input helper is not the system's"));
        }
    }
    Ok(f)
}
