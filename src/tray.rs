//! Menu bar / tray icon. Main thread only.
use crate::clipboard::{self, Status, human};
use crate::layout::Os;
use crate::{app, logo, platform};
use std::cell::RefCell;
use std::sync::Arc;
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

#[derive(PartialEq)]
struct View {
    status: String,
    layouts: Vec<String>,
    active: usize,
    clip: Status,
    autostart: bool,
    reverse: bool,
    service: bool,
    /// A USB cable is plugged in that could be used after a driver change.
    usb: bool,
    trusted: bool,
    /// The taskbar is light. macOS recolours the icon itself.
    light: bool,
}

thread_local!(static TRAY: RefCell<Option<(TrayIcon, Option<View>)>> = const { RefCell::new(None) });

fn icon(light: bool) -> Icon {
    let size = platform::tray_icon_size();
    Icon::from_rgba(logo::mono(size, if light { [0; 3] } else { [255; 3] }), size, size).unwrap()
}

pub fn create() {
    MenuEvent::set_event_handler(Some(Arc::new(|e: MenuEvent| {
        let id = e.id.0.as_str();
        match id {
            "arrange" => crate::open_editor(),
            "accept" => clipboard::accept(),
            "cancel" => clipboard::cancel(),
            "autostart" => {
                if let Err(e) = platform::set_autostart(!platform::autostart()) {
                    platform::alert(&format!("无法修改开机启动：{e}"));
                }
                crate::refresh();
            }
            #[cfg(target_os = "macos")]
            "pair" => crate::pair::show_code(),
            #[cfg(windows)]
            "pair" => crate::pair_again(),
            #[cfg(windows)]
            "service" => crate::toggle_service(),
            #[cfg(windows)]
            "usb" => crate::enable_usb(),
            "reverse" => {
                let on = {
                    let mut c = app().core.lock().unwrap();
                    c.reverse_scroll = !c.reverse_scroll;
                    c.reverse_scroll
                };
                if let Err(e) = crate::config::set_reverse_scroll(on) {
                    platform::alert(&format!("设置已生效，但没能保存：{e}"));
                }
                crate::refresh();
            }
            "folder" => platform::open_path(&crate::config::dir()),
            "trust" => platform::open_trust_settings(),
            "quit" => crate::quit(),
            _ => {
                if let Some(i) = id.strip_prefix("layout:").and_then(|i| i.parse::<usize>().ok()) {
                    crate::commit(|l| l.active = i.min(l.list.len() - 1));
                }
            }
        }
    })));
    let builder = TrayIconBuilder::new().with_tooltip("KVM");
    #[cfg(target_os = "macos")]
    let builder = builder.with_icon_templated(icon(true));
    #[cfg(windows)]
    let builder = builder.with_icon(icon(platform::light_taskbar()));
    let tray = builder.build();
    match tray {
        Ok(t) => TRAY.set(Some((t, None))),
        Err(e) => crate::log!("tray: {e}"),
    }
    update();
}

fn view() -> View {
    let c = app().core.lock().unwrap();
    let l = &c.layouts;
    let other = if Os::HERE == Os::Mac { Os::Win } else { Os::Mac }.label();
    let status = if !c.connected {
        format!("等待连接 {other}…")
    } else if !l.active().linked() {
        "两台电脑的屏幕没有相接，请重新排列".into()
    } else {
        format!("已连接 {other}{}", if crate::net::wired() == Some(true) { "（USB 线）" } else { "" })
    };
    let reverse = c.reverse_scroll;
    let (layouts, active) = (l.list.iter().map(|l| l.name.clone()).collect(), l.active);
    drop(c);
    #[cfg(windows)]
    let (service, usb) = (crate::service::enabled(), crate::usb::needs_driver());
    #[cfg(not(windows))]
    let (service, usb) = (false, false);
    View { reverse, service, usb, status, layouts, active, clip: clipboard::status(), autostart: platform::autostart(), trusted: platform::trusted(), light: platform::light_taskbar() }
}

pub fn update() {
    let v = view();
    TRAY.with_borrow_mut(|t| {
        let Some((tray, last)) = t else { return };
        if last.as_ref() == Some(&v) {
            return;
        }
        if last.as_ref().is_some_and(|l| l.light != v.light) {
            let _ = tray.set_icon(Some(icon(v.light)));
        }
        let m = Menu::new();
        let item = |id: &str, text: &str| m.append(&MenuItem::with_id(id, text, true, None));
        let label = |text: &str| m.append(&MenuItem::new(text, false, None));
        let line = || m.append(&PredefinedMenuItem::separator());
        let build = || -> tray_icon::menu::Result<()> {
            label(&v.status)?;
            if !v.trusted {
                item("trust", "需要辅助功能权限，点此授权…")?;
            }
            if v.usb {
                item("usb", "检测到 USB 线，点此启用有线连接…")?;
            }
            line()?;
            for (i, name) in v.layouts.iter().enumerate() {
                m.append(&CheckMenuItem::with_id(format!("layout:{i}"), name, true, i == v.active, None))?;
            }
            item("arrange", "排列屏幕…")?;
            line()?;
            match &v.clip {
                Status::Idle => {}
                Status::Waiting { size } => item("accept", &format!("接收文件（{}）", human(*size)))?,
                Status::Receiving { done, size } => {
                    label(&format!("正在接收 {} / {}", human(*done), human(*size)))?;
                    item("cancel", "取消接收")?;
                }
                Status::Failed(e) => label(&format!("剪贴板同步失败：{e}"))?,
            }
            m.append(&CheckMenuItem::with_id("reverse", "控制对方时反向滚动", true, v.reverse, None))?;
            m.append(&CheckMenuItem::with_id("autostart", "开机启动", true, v.autostart, None))?;
            if cfg!(windows) {
                m.append(&CheckMenuItem::with_id("service", "允许控制管理员窗口和锁屏", true, v.service, None))?;
            }
            item("pair", if cfg!(windows) { "重新配对…" } else { "显示配对码…" })?;
            item("folder", "打开配置文件夹")?;
            line()?;
            item("quit", "退出")
        };
        if let Err(e) = build() {
            crate::log!("menu: {e}");
        }
        let _ = tray.set_tooltip(Some(format!("KVM：{}", v.status)));
        tray.set_menu(Some(Box::new(m)));
        *last = Some(v);
    });
}
