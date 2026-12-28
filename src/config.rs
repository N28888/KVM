//! config.toml (written by pairing, editable by the user) and layouts.json (written by the app).
use crate::layout::LayoutSet;
use serde::Deserialize;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Deserialize, Clone)]
pub struct Config {
    #[serde(deserialize_with = "hex_key")]
    pub key: [u8; 32],
    pub mac_host: String,
    #[serde(default = "port")]
    pub port: u16,
    #[serde(default = "push")]
    pub push: f64,
    #[serde(default = "speed")]
    pub speed: f64,
    #[serde(default = "limit")]
    pub auto_file_mb: u64,
    #[serde(default = "shortcut_keys")]
    pub shortcut_keys: String,
    #[serde(default)]
    pub reverse_scroll: bool,
}

pub const PORT: u16 = 47800;

fn port() -> u16 {
    PORT
}
fn push() -> f64 {
    40.0
}
fn speed() -> f64 {
    1.0
}
/// Select all, copy, find, new, open, print, save, new tab, paste, close, cut, undo.
fn shortcut_keys() -> String {
    "ACFNOPSTVWXZ".into()
}
#[cfg(test)]
pub fn default_shortcuts() -> Vec<u16> {
    shortcut_keys().chars().filter_map(crate::keymap::letter).collect()
}
fn limit() -> u64 {
    2048
}

fn hex_key<'de, D: serde::Deserializer<'de>>(d: D) -> Result<[u8; 32], D::Error> {
    let s = String::deserialize(d)?;
    parse_key(&s).ok_or_else(|| serde::de::Error::custom("key 必须是 64 位十六进制"))
}

fn parse_key(s: &str) -> Option<[u8; 32]> {
    let mut k = [0; 32];
    if s.len() != 64 || !s.is_ascii() {
        return None;
    }
    for (i, b) in k.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(k)
}

fn env(name: &str) -> PathBuf {
    PathBuf::from(std::env::var_os(name).unwrap_or_else(|| panic!("{name} is not set")))
}

pub fn dir() -> PathBuf {
    if let Some(d) = std::env::var_os("KVM_DIR") {
        return d.into();
    }
    if cfg!(windows) { env("APPDATA").join("kvm") } else { env("HOME").join("Library/Application Support/kvm") }
}

pub fn cache_dir() -> PathBuf {
    if std::env::var_os("KVM_DIR").is_some() {
        return dir().join("clipboard");
    }
    if cfg!(windows) { env("LOCALAPPDATA").join("kvm").join("clipboard") } else { env("HOME").join("Library/Caches/kvm/clipboard") }
}

pub fn load() -> Result<Config, String> {
    let path = dir().join("config.toml");
    fs::create_dir_all(dir()).map_err(|e| e.to_string())?;
    if !path.exists() {
        create(&path)?;
    }
    let text = fs::read_to_string(&path).map_err(|e| e.to_string())?;
    let mut c: Config = toml::from_str(&text).map_err(|e| format!("{} 有错误：\n{e}", path.display()))?;
    if !(c.speed > 0.0 && c.speed <= 20.0 && c.push >= 0.0) {
        return Err("config.toml：speed 要大于 0 且不超过 20，push 不能是负数".into());
    }
    if c.shortcut_keys.chars().any(|k| crate::keymap::letter(k).is_none()) {
        return Err("config.toml：shortcut_keys 只能包含大写字母 A-Z".into());
    }
    // Up to 0.3.2 every file got this default written into it. Choosing exactly 200 is not possible.
    if c.auto_file_mb == 200 {
        c.auto_file_mb = limit();
        save(&c)?;
    }
    Ok(c)
}

#[cfg(windows)]
fn create(_: &Path) -> Result<(), String> {
    Err("还没有和 Mac 配对".into())
}

#[cfg(target_os = "macos")]
fn create(_: &Path) -> Result<(), String> {
    use std::io::Read;
    let make = || -> std::io::Result<Config> {
        let mut key = [0u8; 32];
        fs::File::open("/dev/urandom")?.read_exact(&mut key)?;
        let host = std::process::Command::new("/usr/sbin/scutil").args(["--get", "LocalHostName"]).output()?;
        let mac_host = format!("{}.local", String::from_utf8_lossy(&host.stdout).trim());
        Ok(Config { key, mac_host, port: port(), push: push(), speed: speed(), auto_file_mb: limit(), shortcut_keys: shortcut_keys(), reverse_scroll: false })
    };
    save(&make().map_err(|e| e.to_string())?)
}

/// Keeps what pairing delivered, along with this computer's own settings if there are any.
pub fn store(i: &crate::pair::Info) -> Result<(), String> {
    let old = if dir().join("config.toml").exists() { load().ok() } else { None };
    let own = old.map_or((push(), speed(), limit(), shortcut_keys(), false), |c| (c.push, c.speed, c.auto_file_mb, c.shortcut_keys, c.reverse_scroll));
    save(&Config { key: i.key, mac_host: i.host.clone(), port: i.port, push: own.0, speed: own.1, auto_file_mb: own.2, shortcut_keys: own.3, reverse_scroll: own.4 })
}

/// Rereads the file first, so edits made since the start survive.
pub fn set_reverse_scroll(on: bool) -> Result<(), String> {
    save(&Config { reverse_scroll: on, ..load()? })
}

fn save(c: &Config) -> Result<(), String> {
    use std::io::Write;
    let key: String = c.key.iter().map(|b| format!("{b:02x}")).collect();
    let text = format!(
        r#"# 配对时自动生成。key 相当于密码：拿到它的人可以控制这两台电脑，不要外传。
key = "{key}"
# Windows 用它找到 Mac；一般不用改，也可以填 Mac 的 IP 地址
mac_host = {:?}
port = {}

# 以下几项只影响本机，改完重启生效
# 从屏幕上下边缘穿越要多推的距离，越大越不容易误触
push = {:?}
# 对方控制本机时的光标速度
speed = {:?}
# 复制的文件总量不超过这个大小（MB）时自动传到本机
auto_file_mb = {}
# 用本机键盘控制对方时，这些字母的 Command（Mac）或 Ctrl（Windows）快捷键
# 会换成对方系统的写法，例如 Command+C 变成 Ctrl+C
shortcut_keys = {:?}
# 用本机控制对方时反转上下滚动方向，也可以在菜单里切换
reverse_scroll = {}
"#,
        c.mac_host, c.port, c.push, c.speed, c.auto_file_mb, c.shortcut_keys, c.reverse_scroll
    );
    let (tmp, path) = (dir().join("config.toml.tmp"), dir().join("config.toml"));
    let run = || -> std::io::Result<()> {
        fs::create_dir_all(dir())?;
        let _ = fs::remove_file(&tmp);
        let mut o = fs::OpenOptions::new();
        o.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
        o.open(&tmp)?.write_all(text.as_bytes())?;
        fs::rename(&tmp, &path)
    };
    run().map_err(|e| format!("无法写入 {}：{e}", path.display()))
}

pub fn load_layouts() -> LayoutSet {
    let set = fs::read(dir().join("layouts.json")).ok().and_then(|b| serde_json::from_slice::<LayoutSet>(&b).ok());
    set.filter(LayoutSet::valid).unwrap_or_default()
}

pub fn save_layouts(l: &LayoutSet) {
    let (tmp, path) = (dir().join("layouts.json.tmp"), dir().join("layouts.json"));
    let r = fs::write(&tmp, serde_json::to_vec_pretty(l).unwrap()).and_then(|_| fs::rename(&tmp, &path));
    if let Err(e) = r {
        crate::log!("cannot save layouts: {e}");
    }
}

#[test]
fn key_parsing() {
    assert_eq!(parse_key(&"0f".repeat(32)), Some([15; 32]));
    assert_eq!(parse_key("0f"), None);
    assert_eq!(parse_key(&"zz".repeat(32)), None);
}

#[test]
fn toggling_keeps_everything_else() {
    let d = std::env::temp_dir().join(format!("kvm-test-{}-config", std::process::id()));
    fs::create_dir_all(&d).unwrap();
    // The only test that touches KVM_DIR.
    unsafe { std::env::set_var("KVM_DIR", &d) };
    // An older file, without the newer settings.
    let old = format!("key = \"{}\"\nmac_host = \"a-b.local\"\nport = 5000\npush = 12.5\nspeed = 2.0\nauto_file_mb = 7\n", "0f".repeat(32));
    fs::write(d.join("config.toml"), old).unwrap();
    assert!(!load().unwrap().reverse_scroll);
    set_reverse_scroll(true).unwrap();
    let c = load().unwrap();
    assert!(c.reverse_scroll && c.key == [15; 32] && c.mac_host == "a-b.local" && c.port == 5000);
    assert!(c.push == 12.5 && c.speed == 2.0 && c.auto_file_mb == 7 && c.shortcut_keys == shortcut_keys());
    // The old default moves up, in the file too.
    save(&Config { auto_file_mb: 200, ..c }).unwrap();
    assert_eq!(load().unwrap().auto_file_mb, limit());
    assert!(fs::read_to_string(d.join("config.toml")).unwrap().contains("auto_file_mb = 2048"));
    let _ = fs::remove_dir_all(d);
}
