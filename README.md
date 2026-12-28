<p align="center">
  <img src="assets/logo.png" width="128" alt="KVM logo">
</p>

<h1 align="center">KVM</h1>

<p align="center">
  一套键盘和鼠标，同时控制 Mac 和 Windows。
</p>

光标越过屏幕边缘，键鼠就切到另一台。两台电脑的键鼠（包括 Mac 的触控板）都能控制对方，还会同步文本、图片和文件剪贴板。

## 安装

两台电脑要在同一个局域网，Windows 需要 64 位 Windows 10 或更新版本。

1. **Mac**：打开 `dist/KVM.dmg`（用 `scripts/dmg.sh` 生成），把 KVM 拖到 Applications 后打开。按提示在“系统设置 → 隐私与安全性 → 辅助功能”里允许 KVM。如果系统询问本地网络或防火墙，选择允许。
2. **Windows**：把 `dist/kvm.exe` 放到固定位置后运行。程序没有代码签名，SmartScreen 可能提示，点“更多信息 → 仍要运行”。
3. **配对**：Mac 第一次打开会显示 6 位配对码，在 Windows 的窗口里输入它。以后自动连接。
4. 图标菜单显示“已连接”后，点“排列屏幕…”，拖成实际的摆放位置并保存。

配对码 5 分钟内有效，输错 3 次作废。需要新的配对码时，在 Mac 菜单里点“显示配对码…”；Windows 要换一台 Mac 时，点“重新配对…”。

经常换摆法时，用“另存为新布局”各存一份，之后在菜单里切换。

## 快捷键

| 按键 | 作用 |
|---|---|
| `Ctrl + Alt/Option + Shift + K` | 立即让两边的键鼠都回到本机 |
| `Ctrl + Alt/Option + Shift + L` | 切换到下一个布局 |

**键盘跟着鼠标走**：在哪台电脑上移动鼠标或触控板，两台的键盘就都在哪台打字，光标不用跨过去。轻微移动不算，免得打字时手掌蹭到触控板；点一下会立即切换。

光标从 Mac 移到 Windows 后，Mac 上的光标会隐藏，直到它移回 Mac，或你动了 Mac 的触控板或鼠标。

控制对方时，修饰键对应关系是 Command = Windows 键、Option = Alt、Ctrl = Ctrl。单按 Command 会打开开始菜单，`Command+E`、`Command+Tab` 等同于 `Win+E`、`Win+Tab`。

例外是下面这些常用快捷键，会自动换成对方系统的写法：

| 用途 | Mac 键盘 → Windows | Windows 键盘 → Mac |
|---|---|---|
| 全选、复制、粘贴、剪切、撤销 | `Command+A/C/V/X/Z` → `Ctrl+…` | `Ctrl+A/C/V/X/Z` → `Command+…` |
| 查找、新建、打开、打印、保存 | `Command+F/N/O/P/S` → `Ctrl+…` | `Ctrl+F/N/O/P/S` → `Command+…` |
| 新标签页、关闭 | `Command+T/W` → `Ctrl+…` | `Ctrl+T/W` → `Command+…` |
| 多选 | `Command+点击` → `Ctrl+点击` | `Ctrl+点击` → `Command+点击` |

字母由本机 `config.toml` 的 `shortcut_keys` 决定，改完重启生效。没有这一行就自己加，例如 `shortcut_keys = "ACFNOPSTVWXZ"`。去掉 `S` 后，`Command+Shift+S` 就是 Windows 的截图快捷键。

滚动方向反了，就在**你正在用的那台电脑**（提供触控板或鼠标的那台）的菜单里勾选“控制对方时反向滚动”。它只影响控制对方时的上下滚动，不影响本机。

任一台电脑休眠（包括合盖）时会自动断开，键鼠立即回到另一台，唤醒后几秒内自动重连。合盖但没有休眠时（例如 Mac 接着外接显示器）照常使用。

从屏幕上下边缘穿越要多推一小段，避免误触菜单栏和任务栏。距离由 `config.toml` 的 `push` 控制，光标速度由 `speed` 控制，改完重启生效。

## 剪贴板

- 文件总量不超过 2 GB 自动传输，更大的在菜单里点“接收文件”。上限由接收那台电脑 `config.toml` 的 `auto_file_mb` 控制，改完重启生效。
- 另一台复制了新内容，本机原来的剪贴板就会清空，传完才能粘贴。所以暂时粘贴不出东西时，请看菜单里的进度。传输失败或取消后，原来的内容不会恢复。
- 收到的文件粘贴前保存在缓存目录，只保留最近两次，重启后清空。
- 单段文本最大 1 MB，图片最大 4000 万像素。
- 不传符号链接，因此 `.app` 这类包复制过去可能不完整。
- 密码管理器标记为敏感的内容不会同步。

## USB 有线连接

用一根能传数据的 USB 线连接 Apple 芯片的 Mac 和 Windows（USB-A 转 USB-C 也可以），键鼠和剪贴板就会走有线。拔线后自动换回无线，控制不中断，按键不会丢失或重复。菜单里显示“（USB 线）”时就是有线。

- **首次启用**：插上线，在 Windows 的 KVM 菜单里点“检测到 USB 线，点此启用有线连接…”，并确认一次 UAC。之后如果没有变成有线，拔下线等 5 秒再插回去。换一个 USB 口后可能要再启用一次。
- **驱动**：KVM 只把“这台 Mac”这个 USB 设备换成 Windows 自带的 WinUSB 驱动，不安装证书或第三方驱动。要还原，在设备管理器里卸载“WinUsb Device”，再重新插线。
- **传到一半拔线**：文件会在无线上从头重传。
- **无线要保持连接**：只插线也能用，但没有无线时，拔线就会断开。首次配对仍要在同一局域网里完成。
- 两台电脑必须使用相同版本的 KVM。

## 控制管理员窗口、UAC 和锁屏

在 Windows 的 KVM 菜单里勾选“允许控制管理员窗口和锁屏”，并确认一次 UAC。默认关闭，再点一次就会卸载服务。

- 开启后，KVM 会复制到 `C:\Program Files\KVM` 并从那里运行，另外安装一个系统服务。服务只重放键鼠事件，联网、剪贴板和界面仍用普通权限。
- **风险**：能控制你 Mac 的人，或拿到配对密钥的人，也就能在 Windows 上通过管理员确认。不信任所在网络时请关闭。
- **升级**：退出 KVM，运行新的 `kvm.exe`，再勾选一次。
- **仍做不到**：远程按 `Ctrl+Alt+Del`；重启后第一次登录前控制；Windows 自己的鼠标停在管理员窗口上时，可能无法移到 Mac。
- 关闭后 `C:\Program Files\KVM` 会保留，不用 KVM 时可以手动删除。出问题时看里面的 `service.log`，它不记录按键内容。

## 限制

- 默认情况下，Windows 的 UAC 提示、锁屏和管理员窗口（如任务管理器）无法控制，见上一节。
- 触控板的三指、四指手势不会转发。
- `Win+L`、`Ctrl+Alt+Del` 无法拦截。
- Mac 上有密码框获得焦点时，Mac 键盘可能无法控制 Windows。

## 排查

日志是配置文件夹里的 `kvm.log`，不记录按键内容。配对时找不到 Mac，可以点“手动输入 IP 地址”。查找用 UDP 47800 端口，连接用 TCP 47800，配对用 TCP 47801，防火墙要放行 Mac 上的这几个端口。

## 开发

```bash
cargo test
```

在 Mac 上构建 Windows 版（需要 `brew install mingw-w64` 和 `rustup target add x86_64-pc-windows-gnu`）：

```bash
cargo build --release --target x86_64-pc-windows-gnu
```

logo 由 `src/logo.rs` 绘制。修改后重新生成 `assets/` 里的图标：

```bash
cargo run --example icons
```
