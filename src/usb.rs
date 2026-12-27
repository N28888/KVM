//! The Mac on a USB cable, reached through the inbox WinUSB driver: Windows' own network driver
//! rejects the network card that Apple Silicon Macs show to a USB host.
use crate::cable::{self, Ev, Limits};
use crate::platform::{last_error, wide};
use std::io;
use std::mem::zeroed;
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Condvar, Mutex, mpsc};
use std::thread;
use std::time::Duration;
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::*;
use windows_sys::Win32::Devices::Usb::*;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Storage::FileSystem::*;

/// Setup class of the inbox winusb.inf ("Universal Serial Bus devices").
const USB_DEVICE_CLASS: &str = "{88bae032-5a81-49f0-bc3d-a4ff138216d6}";

/// Local address that leads to the Mac's KVM port, while the cable works.
static ADDR: Mutex<Option<SocketAddr>> = Mutex::new(None);
static UP: Condvar = Condvar::new();
static CABLE: Mutex<Option<mpsc::Sender<Ev>>> = Mutex::new(None);
static NEEDS_DRIVER: AtomicBool = AtomicBool::new(false);

pub fn addr() -> Option<SocketAddr> {
    *ADDR.lock().unwrap()
}

/// A Mac is plugged in, but Windows uses the wrong driver for it.
pub fn needs_driver() -> bool {
    NEEDS_DRIVER.load(SeqCst)
}

/// Watches for the cable. `link` runs whenever the Mac can be reached and returns when that ends.
pub fn start(port: u16, link: impl Fn(SocketAddr) + Send + 'static) {
    let l = match TcpListener::bind((Ipv4Addr::LOCALHOST, 0)) {
        Ok(l) => l,
        Err(e) => return crate::log!("usb: {e}"),
    };
    let Ok(here) = l.local_addr() else { return };
    thread::spawn(move || {
        // Anything that connects here still has to know the key.
        for s in l.incoming().flatten() {
            if let Some(c) = &*CABLE.lock().unwrap() {
                let _ = c.send(Ev::New(s));
            }
        }
    });
    thread::spawn(move || {
        loop {
            let to = UP.wait_while(ADDR.lock().unwrap(), |a| a.is_none()).unwrap().unwrap();
            link(to);
            thread::sleep(Duration::from_secs(1));
        }
    });
    thread::spawn(move || {
        loop {
            let path = find();
            let mut wrong = false;
            if let Some(p) = &path {
                match open(p).and_then(|u| u.start().map(|l| (u, l))) {
                    Ok((usb, limits)) => {
                        NEEDS_DRIVER.store(false, SeqCst);
                        crate::log!("usb: {:?}", carry(&usb, limits, port, here));
                    }
                    Err(e) => {
                        wrong = Device::find().is_some_and(|d| !d.prop(SPDRP_SERVICE).eq_ignore_ascii_case("winusb"));
                        crate::log!("usb: {e}");
                    }
                }
            }
            if NEEDS_DRIVER.swap(wrong, SeqCst) != wrong {
                crate::refresh();
            }
            thread::sleep(Duration::from_secs(2));
        }
    });
}

/// Runs the network stack until the cable is pulled.
fn carry(usb: &Usb, limits: Limits, port: u16, here: SocketAddr) -> io::Result<()> {
    let (ev, events) = mpsc::channel();
    *CABLE.lock().unwrap() = Some(ev.clone());
    let mut seq = 0;
    let r = thread::scope(|s| {
        let e = ev.clone();
        let reader = s.spawn(move || {
            while let Ok(b) = usb.read() {
                let _ = e.send(Ev::Block(b));
            }
            let _ = e.send(Ev::Lost);
        });
        let send = |f: &[Vec<u8>]| cable::pack(f, &mut seq, limits).iter().try_for_each(|b| usb.write(b));
        let r = cable::run(&events, &ev, port, send, |on| {
            *ADDR.lock().unwrap() = on.then_some(here);
            UP.notify_all();
        });
        // Ends the reader; again if it was just between two reads.
        while !reader.is_finished() {
            unsafe { WinUsb_AbortPipe(usb.data(), usb.input) };
            thread::sleep(Duration::from_millis(20));
        }
        r
    });
    *ADDR.lock().unwrap() = None;
    *CABLE.lock().unwrap() = None;
    r
}

/// The Mac as a whole USB device: its interfaces and iPhones have other paths.
fn is_mac(path: &str) -> bool {
    let p = path.to_lowercase();
    ["1902", "1903", "1905"].iter().any(|id| p.contains(&format!("vid_05ac&pid_{id}#")))
}

fn find() -> Option<String> {
    unsafe {
        let mut len = 0;
        if CM_Get_Device_Interface_List_SizeW(&mut len, &GUID_DEVINTERFACE_USB_DEVICE, null(), CM_GET_DEVICE_INTERFACE_LIST_PRESENT) != CR_SUCCESS {
            return None;
        }
        let mut buf = vec![0u16; len as usize];
        if CM_Get_Device_Interface_ListW(&GUID_DEVINTERFACE_USB_DEVICE, null(), buf.as_mut_ptr(), len, CM_GET_DEVICE_INTERFACE_LIST_PRESENT) != CR_SUCCESS {
            return None;
        }
        buf.split(|c| *c == 0).map(String::from_utf16_lossy).find(|p| is_mac(p))
    }
}

fn check(ok: i32, what: &str) -> io::Result<()> {
    if ok != 0 { Ok(()) } else { Err(io::Error::other(format!("{what}: {}", io::Error::last_os_error()))) }
}

// ---- Device ----

struct Usb {
    file: HANDLE,
    /// Interface number and handle. The first one owns the others.
    all: Vec<(u8, WINUSB_INTERFACE_HANDLE)>,
    /// Position of the network card's data interface.
    at: usize,
    input: u8,
    output: u8,
}

// WinUSB handles may be used from several threads.
unsafe impl Sync for Usb {}

impl Drop for Usb {
    fn drop(&mut self) {
        unsafe {
            for (_, h) in self.all.iter().rev() {
                WinUsb_Free(*h);
            }
            CloseHandle(self.file);
        }
    }
}

fn settings(h: WINUSB_INTERFACE_HANDLE, alt: u8) -> Option<USB_INTERFACE_DESCRIPTOR> {
    unsafe {
        let mut d = zeroed();
        (WinUsb_QueryInterfaceSettings(h, alt, &mut d) != 0).then_some(d)
    }
}

fn open(path: &str) -> io::Result<Usb> {
    unsafe {
        let share = FILE_SHARE_READ | FILE_SHARE_WRITE;
        let file = CreateFileW(wide(path).as_ptr(), GENERIC_READ | GENERIC_WRITE, share, null(), OPEN_EXISTING, FILE_FLAG_OVERLAPPED, null_mut());
        check((file != INVALID_HANDLE_VALUE) as i32, "open")?;
        let mut usb = Usb { file, all: vec![], at: 0, input: 0, output: 0 };
        let mut h = zeroed();
        check(WinUsb_Initialize(file, &mut h), "WinUSB")?;
        usb.all.push((settings(h, 0).map_or(0, |d| d.bInterfaceNumber), h));
        let first = h;
        for i in 0..8 {
            if WinUsb_GetAssociatedInterface(first, i, &mut h) == 0 {
                break;
            }
            usb.all.push((settings(h, 0).map_or(0xFF, |d| d.bInterfaceNumber), h));
        }
        // Control interface 02/0d, followed by the data interface whose second setting has the pipes.
        let pair = usb.all.iter().find_map(|&(n, ctl)| {
            let c = settings(ctl, 0)?;
            let at = usb.all.iter().position(|(m, _)| *m == n.wrapping_add(1))?;
            ((c.bInterfaceClass, c.bInterfaceSubClass) == (2, 0x0D)).then_some(at)
        });
        usb.at = pair.ok_or(io::Error::other("no network card on this device"))?;
        for i in 0..settings(usb.data(), 1).map_or(0, |d| d.bNumEndpoints) {
            let mut pipe: WINUSB_PIPE_INFORMATION = zeroed();
            check(WinUsb_QueryPipe(usb.data(), 1, i, &mut pipe), "pipe")?;
            if pipe.PipeType == UsbdPipeTypeBulk {
                if pipe.PipeId & 0x80 != 0 { usb.input = pipe.PipeId } else { usb.output = pipe.PipeId }
            }
        }
        check((usb.input != 0 && usb.output != 0) as i32, "pipes")?;
        Ok(usb)
    }
}

impl Usb {
    fn data(&self) -> WINUSB_INTERFACE_HANDLE {
        self.all[self.at].1
    }

    /// Switches the network card on.
    fn start(&self) -> io::Result<Limits> {
        let number = self.all[self.at].0 - 1;
        let ctl = self.all.iter().find(|(n, _)| *n == number).unwrap().1;
        let ask = |kind, request, data: &mut [u8]| unsafe {
            let s = WINUSB_SETUP_PACKET { RequestType: kind, Request: request, Value: 0, Index: number as u16, Length: data.len() as u16 };
            let mut n = 0;
            check(WinUsb_ControlTransfer(ctl, s, data.as_mut_ptr(), data.len() as u32, &mut n, null()), "control").map(|_| n)
        };
        // NTB parameters; then the largest block we want, which the 16-bit format limits.
        let mut p = [0u8; 28];
        check((ask(0xA1, 0x80, &mut p)? == 28) as i32, "NTB parameters")?;
        let half = |at: usize| u16::from_le_bytes([p[at], p[at + 1]]) as usize;
        let full = |at: usize| u32::from_le_bytes(p[at..at + 4].try_into().unwrap());
        ask(0x21, 0x86, &mut full(4).clamp(2048, READ as u32).to_le_bytes())?;
        let (wait, on) = (1000u32, 1u8);
        unsafe {
            check(WinUsb_SetCurrentAlternateSetting(self.data(), 1), "start")?;
            // A cancelled read could lose a block, so only writing has a time limit.
            check(WinUsb_SetPipePolicy(self.data(), self.output, PIPE_TRANSFER_TIMEOUT, 4, (&raw const wait).cast()), "policy")?;
            check(WinUsb_SetPipePolicy(self.data(), self.output, SHORT_PACKET_TERMINATE, 1, (&raw const on).cast()), "policy")?;
        }
        Ok(Limits { size: (full(16) as usize).max(2048), div: half(20), rem: half(22), frames: half(26) })
    }

    fn read(&self) -> io::Result<Vec<u8>> {
        let (mut b, mut n) = (vec![0; READ], 0);
        check(unsafe { WinUsb_ReadPipe(self.data(), self.input, b.as_mut_ptr(), READ as u32, &mut n, null()) }, "read")?;
        b.truncate(n as usize);
        Ok(b)
    }

    fn write(&self, b: &[u8]) -> io::Result<()> {
        let mut n = 0;
        check(unsafe { WinUsb_WritePipe(self.data(), self.output, b.as_ptr(), b.len() as u32, &mut n, null()) }, "write")
    }
}

/// A multiple of every USB packet size.
const READ: usize = 32768;

// ---- Driver: runs elevated, started by the menu ----

struct Device {
    set: HDEVINFO,
    dev: SP_DEVINFO_DATA,
}

impl Drop for Device {
    fn drop(&mut self) {
        unsafe { SetupDiDestroyDeviceInfoList(self.set) };
    }
}

impl Device {
    fn find() -> Option<Device> {
        unsafe {
            let set = SetupDiGetClassDevsW(&GUID_DEVINTERFACE_USB_DEVICE, null(), null_mut(), DIGCF_PRESENT | DIGCF_DEVICEINTERFACE);
            if set == INVALID_HANDLE_VALUE as HDEVINFO {
                return None;
            }
            let mut d = Device { set, dev: SP_DEVINFO_DATA { cbSize: size_of::<SP_DEVINFO_DATA>() as u32, ..zeroed() } };
            for i in 0.. {
                if SetupDiEnumDeviceInfo(set, i, &mut d.dev) == 0 {
                    break;
                }
                let mut id = [0u16; 256];
                SetupDiGetDeviceInstanceIdW(set, &d.dev, id.as_mut_ptr(), 256, null_mut());
                // USB\VID_…&PID_…\serial, the same as in the path except for the separators.
                if is_mac(&String::from_utf16_lossy(&id).replace('\\', "#")) {
                    return Some(d);
                }
            }
            None
        }
    }

    fn prop(&self, p: SETUP_DI_REGISTRY_PROPERTY) -> String {
        let mut b = [0u16; 256];
        unsafe { SetupDiGetDeviceRegistryPropertyW(self.set, &self.dev, p, null_mut(), b.as_mut_ptr().cast(), 510, null_mut()) };
        String::from_utf16_lossy(b.split(|c| *c == 0).next().unwrap())
    }

    fn set_class(&mut self, guid: &str) -> i32 {
        let g = wide(guid);
        unsafe { SetupDiSetDeviceRegistryPropertyW(self.set, &mut self.dev, SPDRP_CLASSGUID, g.as_ptr().cast(), g.len() as u32 * 2) }
    }

    /// The first driver that winusb.inf offers for the device's class.
    fn driver(&mut self) -> Option<SP_DRVINFO_DATA_V2_W> {
        unsafe {
            let mut d = SP_DRVINFO_DATA_V2_W { cbSize: size_of::<SP_DRVINFO_DATA_V2_W>() as u32, ..zeroed() };
            let ok = SetupDiBuildDriverInfoList(self.set, &mut self.dev, SPDIT_CLASSDRIVER) != 0
                && SetupDiEnumDriverInfoW(self.set, &self.dev, SPDIT_CLASSDRIVER, 0, &mut d) != 0;
            if !ok {
                SetupDiDestroyDriverInfoList(self.set, &self.dev, SPDIT_CLASSDRIVER);
            }
            ok.then_some(d)
        }
    }

    /// Same as choosing "WinUsb Device" by hand in Device Manager. Returns whether to reboot.
    fn use_winusb(&mut self) -> Result<bool, String> {
        let done = |ok: i32| if ok != 0 { Ok(()) } else { Err(last_error()) };
        unsafe {
            let mut p = SP_DEVINSTALL_PARAMS_W { cbSize: size_of::<SP_DEVINSTALL_PARAMS_W>() as u32, ..zeroed() };
            done(SetupDiGetDeviceInstallParamsW(self.set, &self.dev, &mut p))?;
            p.Flags |= DI_ENUMSINGLEINF;
            p.FlagsEx |= DI_FLAGSEX_ALLOWEXCLUDEDDRVS;
            let inf = wide(format!("{}\\INF\\winusb.inf", std::env::var("SystemRoot").unwrap_or("C:\\Windows".into())));
            p.DriverPath[..inf.len()].copy_from_slice(&inf);
            done(SetupDiSetDeviceInstallParamsW(self.set, &self.dev, &p))?;
            // The list only holds drivers of the device's own class.
            let class = self.prop(SPDRP_CLASSGUID);
            let mut driver = self.driver();
            if driver.is_none() {
                done(self.set_class(USB_DEVICE_CLASS))?;
                driver = self.driver();
            }
            let mut reboot = 0;
            let r = driver.ok_or("winusb.inf 里没有可用的驱动".into()).and_then(|d| done(DiInstallDevice(null_mut(), self.set, &self.dev, &d, 0, &mut reboot)));
            if r.is_err() {
                self.set_class(&class);
            }
            r.map(|_| reboot != 0)
        }
    }
}

/// `--usb-driver`. Returns the exit code.
pub fn install_driver() -> i32 {
    let r = Device::find().ok_or("没有找到用 USB 线连接的 Mac".to_string()).and_then(|mut d| d.use_winusb());
    match r {
        Ok(false) => return 0,
        Ok(true) => crate::platform::alert_blocking("驱动已安装，重启 Windows 后生效。"),
        Err(e) => crate::platform::alert_blocking(&format!("安装 USB 驱动失败：{e}")),
    }
    1
}
