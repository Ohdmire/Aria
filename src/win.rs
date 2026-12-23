//! Win32 桌面附加 —— 逐行移植 Lively Wallpaper (rocksdanister/lively,
//! WinDesktopCore.cs)的实现,含现代 Win11 "raised desktop" 分支:
//!
//! 微软官方说明(Lively 内嵌引用):现代 Windows 的桌面背景为支持 HDR 等
//! 场景改为单一 Progman 顶层窗口(WS_EX_NOREDIRECTIONBITMAP,无 GDI 重定向
//! 位图),图标层 SHELLDLL_DefView 是其 WS_EX_LAYERED 子窗口;桌面"升起"
//! 时 shell 会创建一个排在 DefView 之下的子 WorkerW 渲染壁纸。应用要做
//! 的是:创建**自己的 WS_EX_LAYERED 子窗口(alpha=255)**,SetParent 到
//! Progman,并用 SetWindowPos 把 z 序精确放在 DefView 正下方 —— 这样
//! 图标、右键菜单、框选全部由 DefView 正常处理,壁纸在其下渲染。
//!
//! 旧布局(经典 WorkerW):壁纸层是顶层 WorkerW,SetParent 进去即可。
//!
//! Win11 26xxx 实测的两个坑(见 [`find_progman`] / [`attach`]):
//! - FindWindow 仅按类名可能找不到 Progman(类名+标题一起给才行),
//!   按父句柄枚举子级不受影响;
//! - shell 会偶发重建桌面窗口(Progman 句柄换新),旧句柄上的
//!   SetParent 无声失败(GetLastError=0)—— 附加必须带"重新发现 +
//!   重试"。0x052C 可能触发这次重组,所以发完立刻重新找 Progman,
//!   失败交给外层重试,不在旧句柄上继续挂。
//!
//! 0x052C 消息按 Lively 的参数发:wParam=0xD、lParam=0x1。raised
//! 桌面也要发一次,让 shell 生出画静态壁纸的子 WorkerW;自己的窗口
//! 夹在 DefView 和这个 WorkerW 之间,并把 WorkerW 压到 Progman 最底
//! ([`keep_workerw_under`],Lively `EnsureWorkerWZOrder`)。WorkerW
//! 浮上来会把画面整个盖住。

use anyhow::{Result, bail};
use windows::Win32::Foundation::{
    GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, RECT, SetLastError, WPARAM, WIN32_ERROR,
};
use windows::Win32::Graphics::Gdi::{
    DISPLAY_DEVICEW, EnumDisplayDevicesW, EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR,
    InvalidateRect, MONITORINFOEXW, MapWindowPoints,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow, EnumWindows,
    FindWindowExW,
    FindWindowW, GA_PARENT, GWLP_HWNDPARENT, GWL_EXSTYLE, GWL_STYLE, RegisterClassExW, WNDCLASSEXW,
    WINDOW_EX_STYLE, WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WS_VISIBLE,
    CallWindowProcW, GetAncestor,
    GetDesktopWindow, GetParent, GetWindowRect,
    GetClientRect, GetWindowLongPtrW, GetWindowThreadProcessId, GWLP_WNDPROC, HWND_BOTTOM, HWND_TOP, IsIconic,
    IsWindow,
    IsWindowVisible, LWA_ALPHA, MONITORINFOF_PRIMARY, SIZE_MINIMIZED, SMTO_NORMAL, SWP_FRAMECHANGED,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SW_HIDE, SW_MAXIMIZE, SW_RESTORE, SW_SHOW,
    SW_SHOWNOACTIVATE, SendMessageTimeoutW, WM_NCLBUTTONDOWN, WM_SHOWWINDOW, WM_SIZE,
    WM_SYSCOMMAND, HTCLOSE, SC_CLOSE,
    SetLayeredWindowAttributes, SetParent, SetWindowLongPtrW, SetWindowPos, ShowWindow,
    SPIF_UPDATEINIFILE, SPI_SETDESKWALLPAPER, SystemParametersInfoW, WS_CAPTION,
    WS_CHILD, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::BOOL;
use windows::core::{PCWSTR, w};

/// 一台显示器的描述(虚拟屏绝对坐标;device 如 `\\.\DISPLAY2`,跨会话
/// 稳定,持久化选择用)。
#[derive(Debug, Clone, serde::Serialize)]
pub struct Monitor {
    pub device: String,
    /// 显示器型号(EDID 里的名字,如 `DELL U2720Q`),给设置页的显示器列表用;
    /// 读不到就退回设备标识(`DISPLAY2`)。与 Wayland 侧同名字段同义。
    pub model: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub primary: bool,
}

/// 枚举当前桌面显示器(Lively DisplayManager 同款:EnumDisplayMonitors +
/// MONITORINFOEXW)。失败/空表时返回空。
pub fn list_monitors() -> Vec<Monitor> {
    list_monitors_impl(true)
}

/// 轻量枚举当前桌面显示器几何信息与主屏标记（跳过 `EnumDisplayDevicesW` EDID 查询）。
pub fn list_monitors_geometry() -> Vec<Monitor> {
    list_monitors_impl(false)
}

fn list_monitors_impl(with_model: bool) -> Vec<Monitor> {
    struct EnumCtx {
        out: Vec<Monitor>,
        with_model: bool,
    }
    unsafe {
        unsafe extern "system" fn mon_enum(
            hmon: HMONITOR,
            _hdc: HDC,
            _rect: *mut RECT,
            lparam: LPARAM,
        ) -> BOOL {
            let ctx = unsafe { &mut *(lparam.0 as *mut EnumCtx) };
            unsafe {
                let mut mi = MONITORINFOEXW::default();
                mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
                if GetMonitorInfoW(
                    hmon,
                    &mut mi as *mut MONITORINFOEXW
                        as *mut windows::Win32::Graphics::Gdi::MONITORINFO,
                )
                .as_bool()
                {
                    let device = String::from_utf16_lossy(
                        &mi.szDevice[..mi
                            .szDevice
                            .iter()
                            .position(|&c| c == 0)
                            .unwrap_or(mi.szDevice.len())],
                    );
                    let r = mi.monitorInfo.rcMonitor;
                    let model = if ctx.with_model {
                        monitor_model(&device)
                    } else {
                        String::new()
                    };
                    ctx.out.push(Monitor {
                        device,
                        model,
                        x: r.left,
                        y: r.top,
                        w: r.right - r.left,
                        h: r.bottom - r.top,
                        primary: (mi.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0,
                    });
                }
            }
            true.into()
        }
        let mut ctx = EnumCtx {
            out: Vec::new(),
            with_model,
        };
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(mon_enum),
            LPARAM(&mut ctx as *mut EnumCtx as isize),
        );
        ctx.out
    }
}

/// 显示器型号:`EnumDisplayDevicesW(<device>)` 报的 EDID 名字(如 `DELL U2720Q`)。
/// 驱动只给 "Generic PnP Monitor" 时退回设备标识段(`MONITOR\DELA1C3` → `DELA1C3`),
/// 再退回 `DISPLAY2` 这种设备名。
fn monitor_model(device: &str) -> String {
    let wide: Vec<u16> = device.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let mut dd = DISPLAY_DEVICEW {
            cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        if EnumDisplayDevicesW(PCWSTR(wide.as_ptr()), 0, &mut dd, 0).as_bool() {
            let name = wide_str(&dd.DeviceString);
            if !name.is_empty() && !name.eq_ignore_ascii_case("Generic PnP Monitor") {
                return name;
            }
            let id = wide_str(&dd.DeviceID);
            if let Some(code) = id.strip_prefix("MONITOR\\").and_then(|r| r.split('\\').next()) {
                if !code.is_empty() {
                    return code.to_string();
                }
            }
            if !name.is_empty() {
                return name;
            }
        }
    }
    device.trim_start_matches("\\\\.\\").to_string()
}

/// Win32 定长 UTF-16 字段 → String(截到第一个 NUL)。
fn wide_str(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len]).trim().to_string()
}

/// 结束并重新启动 explorer.exe,让 shell 重建 Progman / DefView / WorkerW。
/// 任务栏会闪一下;壁纸窗口挂在 Progman 下,会随 explorer 退出而销毁,
/// 由壁纸子进程自己重挂(见 `wall` 模块的"被外部销毁"重试)。
pub fn restart_explorer() -> Result<()> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let status = std::process::Command::new("taskkill")
        .args(["/F", "/IM", "explorer.exe"])
        .creation_flags(CREATE_NO_WINDOW)
        .status()?;
    if !status.success() {
        bail!("结束 explorer 失败,退出码 {}", status.code().unwrap_or(-1));
    }
    std::thread::sleep(std::time::Duration::from_millis(500));
    std::process::Command::new("explorer.exe")
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()?;
    Ok(())
}

/// 未公开的 Progman 消息:让 shell 整理桌面层(生成 WorkerW)。
const SPAWN_WORKER: u32 = 0x052C;
/// 未在 windows crate 常量里的扩展样式:无 GDI 重定向位图("raised desktop"标志)。
const WS_EX_NOREDIRECTIONBITMAP: isize = 0x0020_0000;
/// 未导出常量:GWL 索引读窗口属主/父窗口句柄。

/// 壁纸宿主信息。
#[derive(Clone, Copy)]
pub struct WallpaperHost {
    pub parent: HWND,
    pub child: HWND,
    pub width: u32,
    pub height: u32,
}

/// 平台无关别名(`wall` 模块按平台把 `win` 指到本模块或 `wayland`)。
pub type Host = WallpaperHost;

impl WallpaperHost {
    fn invalid() -> WallpaperHost {
        WallpaperHost {
            parent: HWND::default(),
            child: HWND::default(),
            width: 0,
            height: 0,
        }
    }
}

/// 诊断:打印 Progman 直接子级与顶层 shell 窗口(定位问题用)。
unsafe fn log_shell_layout(progman: HWND) {
    let mut lines = Vec::new();
    let mut after: Option<HWND> = None;
    for _ in 0..16 {
        let child = FindWindowExW(Some(progman), after, None, PCWSTR::null()).unwrap_or_default();
        if child.is_invalid() {
            break;
        }
        let class = class_name(child);
        let (w, h) = client_size(child);
        lines.push(format!("{class}({w}x{h})"));
        after = Some(child);
    }
    let ex = GetWindowLongPtrW(progman, GWL_EXSTYLE);
    log::info!(
        "shell layout: Progman(ex={ex:#x}) -> [{}]",
        lines.join(", ")
    );
}

unsafe fn class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 64];
    let n = windows::Win32::UI::WindowsAndMessaging::GetClassNameW(hwnd, &mut buf);
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

/// 当前主显示器的刷新率(Hz,读不到按 60)。
pub fn monitor_refresh_hz() -> u32 {
    monitor_refresh_hz_for(None)
}

/// 特殊显示器模式标识(存入 settings.monitor / IPC monitor_device):
/// - `None` / 空串:默认(主屏)
/// - `MONITOR_SPAN`:跨屏(单画布铺满整个虚拟桌面)
/// - `MONITOR_DUPLICATE`:拷贝(所有显示器同时各自渲染完整画面)
pub const MONITOR_SPAN: &str = "span";
pub const MONITOR_DUPLICATE: &str = "duplicate";

pub fn is_span_mode(device: Option<&str>) -> bool {
    device.map(str::trim) == Some(MONITOR_SPAN)
}

pub fn is_duplicate_mode(device: Option<&str>) -> bool {
    device.map(str::trim) == Some(MONITOR_DUPLICATE)
}

/// 指定显示器(如 `\\.\DISPLAY2`;None = 主屏;跨屏/拷贝 = 所有在线显示器最高刷新率)
/// 的刷新率(Hz,读不到按 60)。
pub fn monitor_refresh_hz_for(device: Option<&str>) -> u32 {
    use windows::Win32::Graphics::Gdi::{DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW};
    let query = |dev: Option<&str>| -> Option<u32> {
        unsafe {
            let mut dm = DEVMODEW {
                dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                ..Default::default()
            };
            let ok = match dev {
                Some(d) if !d.is_empty() => {
                    let wide: Vec<u16> = d.encode_utf16().chain(std::iter::once(0)).collect();
                    EnumDisplaySettingsW(PCWSTR(wide.as_ptr()), ENUM_CURRENT_SETTINGS, &mut dm)
                        .as_bool()
                }
                _ => EnumDisplaySettingsW(None, ENUM_CURRENT_SETTINGS, &mut dm).as_bool(),
            };
            ok.then_some((dm.dmDisplayFrequency as u32).max(1))
        }
    };
    if is_span_mode(device) || is_duplicate_mode(device) {
        let max_hz = list_monitors_geometry()
            .into_iter()
            .filter_map(|m| query(Some(&m.device)))
            .max();
        return max_hz.or_else(|| query(None)).unwrap_or(60);
    }
    if let Some(dev) = device.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(hz) = query(Some(dev)) {
            return hz;
        }
    }
    query(None).unwrap_or(60)
}

// ---------- 桌面遮挡检测(遮挡时不渲染画面) ----------

/// 枚举回调上下文:各显示器工作区 + 是否已被某可见窗口完全覆盖。
struct CoverCtx {
    work_areas: Vec<RECT>,
    covered: Vec<bool>,
    /// 壁纸窗口自身(排除)。
    except: HWND,
}

unsafe extern "system" fn cover_enum(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = &mut *(lparam.0 as *mut CoverCtx);
    unsafe {
        if hwnd == ctx.except || !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return true.into();
        }
        let class = class_name(hwnd);
        if class == "Progman" || class == "WorkerW" || class == "SHELLDLL_DefView" {
            return true.into();
        }
        // DWM 挂起窗口(UWP 隐藏/cloaked)有残影矩形,必须排除
        if dwm_cloaked(hwnd) {
            return true.into();
        }
        let Some(rect) = window_bounds(hwnd) else {
            return true.into();
        };
        for (i, wa) in ctx.work_areas.iter().enumerate() {
            if !ctx.covered[i]
                && rect.left <= wa.left
                && rect.top <= wa.top
                && rect.right >= wa.right
                && rect.bottom >= wa.bottom
            {
                ctx.covered[i] = true;
            }
        }
    }
    true.into()
}

/// DWMWA_CLOAKED:窗口被 UWP 挂起/虚拟桌面隐藏等不可见。
unsafe fn dwm_cloaked(hwnd: HWND) -> bool {
    let mut cloaked: u32 = 0;
    let ok = unsafe {
        windows::Win32::Graphics::Dwm::DwmGetWindowAttribute(
            hwnd,
            windows::Win32::Graphics::Dwm::DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut core::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        )
    };
    ok.is_ok() && cloaked != 0
}

/// DWMWA_EXTENDED_FRAME_BOUNDS:窗口可见边界(不含阴影,DPI 物理坐标)。
unsafe fn window_bounds(hwnd: HWND) -> Option<RECT> {
    let mut rect = RECT::default();
    let ok = unsafe {
        windows::Win32::Graphics::Dwm::DwmGetWindowAttribute(
            hwnd,
            windows::Win32::Graphics::Dwm::DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut rect as *mut RECT as *mut core::ffi::c_void,
            std::mem::size_of::<RECT>() as u32,
        )
    };
    ok.is_ok().then_some(rect)
}

/// 桌面壁纸是否被完全遮挡:**每个**显示器的工作区都被某个可见窗口
/// 完全盖住 —— 其他应用全屏(盖整屏)或最大化(恰好盖工作区)时的
/// 姿势。此时壁纸不可见,渲染可暂停省电。`except` 为壁纸窗口自身。
pub fn desktop_covered(except: HWND) -> bool {
    use windows::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HMONITOR, MONITORINFO,
    };
    unsafe {
        unsafe extern "system" fn mon_enum(
            hmon: HMONITOR,
            _hdc: windows::Win32::Graphics::Gdi::HDC,
            _rect: *mut RECT,
            lparam: LPARAM,
        ) -> BOOL {
            let out = &mut *(lparam.0 as *mut Vec<RECT>);
            unsafe {
                let mut mi = MONITORINFO {
                    cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                if GetMonitorInfoW(hmon, &mut mi).as_bool() {
                    out.push(mi.rcWork);
                }
            }
            true.into()
        }
        let mut work_areas: Vec<RECT> = Vec::new();
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(mon_enum),
            LPARAM(&mut work_areas as *mut Vec<RECT> as isize),
        );
        if work_areas.is_empty() {
            return false; // 枚举失败(极罕见):按未遮挡处理,保渲染
        }
        let mut ctx = CoverCtx {
            covered: vec![false; work_areas.len()],
            work_areas,
            except,
        };
        let _ = EnumWindows(Some(cover_enum), LPARAM(&mut ctx as *mut CoverCtx as isize));
        ctx.covered.iter().all(|&c| c)
    }
}

pub fn client_size(hwnd: HWND) -> (u32, u32) {
    unsafe {
        let mut r = RECT::default();
        if GetClientRect(hwnd, &mut r).is_ok() {
            (
                (r.right - r.left).max(0) as u32,
                (r.bottom - r.top).max(0) as u32,
            )
        } else {
            (0, 0)
        }
    }
}

/// 窗口属主进程 pid(WorkerW 候选的 shell 属主校验用)。
fn pid_of(hwnd: HWND) -> u32 {
    unsafe { GetWindowThreadProcessId(hwnd, None) }
}

/// 取 winit 窗口的原生 HWND。
pub fn window_hwnd(window: &impl raw_window_handle::HasWindowHandle) -> Result<HWND> {
    let handle = window.window_handle().map_err(|e| anyhow::anyhow!("{e}"))?;
    match handle.as_raw() {
        raw_window_handle::RawWindowHandle::Win32(h) => {
            Ok(HWND(h.hwnd.get() as *mut core::ffi::c_void))
        }
        _ => bail!("非 Win32 窗口"),
    }
}

/// 重定父(lively WindowUtil.TrySetParent 同款):裸 SetParent,失败即
/// SetParent 返回的是"旧父句柄",存在 NULL 歧义(windows-rs 会把
/// 成功误包装成 Err),故成败只认事后的真实父子关系。失败时打出
/// 真实 GetLastError(5=权限拒绝,87=参数错误),供定位环境问题。
unsafe fn reparent(child: HWND, parent: HWND) -> bool {
    let already = GetAncestor(child, GA_PARENT) == parent
        || GetParent(child).unwrap_or_default() == parent;
    if already {
        return true;
    }
    SetLastError(WIN32_ERROR(0));
    let ret = SetParent(child, Some(parent));
    let err = GetLastError().0;
    let ancestor = GetAncestor(child, GA_PARENT);
    let via_parent = GetParent(child).unwrap_or_default();
    // 顶层窗口 SetParent 成功时,返回的旧父是 NULL,windows-rs 会包装成
    // Err(操作成功完成)。GetAncestor 有时仍是桌面,GetParent 才是新父。
    let mut ok = ancestor == parent || via_parent == parent;
    if !ok {
        // 26200 上 SetParent(Progman) 返回 NULL 且 GetLastError=0,父子关系
        // 却不变。GWLP_HWNDPARENT 是这台机器上还能挂进去的写法。
        SetWindowLongPtrW(child, GWLP_HWNDPARENT, parent.0 as isize);
        let ancestor2 = GetAncestor(child, GA_PARENT);
        let via2 = GetParent(child).unwrap_or_default();
        ok = ancestor2 == parent || via2 == parent;
        if ok {
            log::info!("[attach] SetParent 未生效,已用 GWLP_HWNDPARENT 挂到 {parent:?}");
        }
    }
    if !ok {
        let mut child_pid = 0u32;
        let mut parent_pid = 0u32;
        let child_tid = GetWindowThreadProcessId(child, Some(&mut child_pid));
        let parent_tid = GetWindowThreadProcessId(parent, Some(&mut parent_pid));
        let here = windows::Win32::System::Threading::GetCurrentThreadId();
        log::warn!(
            "[attach] SetParent 挂 {parent:?} 失败 ret={ret:?} GetLastError={err} IsWindow={} ancestor={:?} getparent={:?} style={:#x} ex={:#x} 调用线程={here} 窗口线程={child_tid} 目标线程={parent_tid}",
            IsWindow(Some(parent)).as_bool(),
            ancestor.0,
            via_parent.0,
            GetWindowLongPtrW(child, GWL_STYLE),
            GetWindowLongPtrW(child, GWL_EXSTYLE)
        );
    }
    ok
}

/// 在 Progman 的**直接子级**里找 shell 属主的 WorkerW。24H2+ 新布局里
/// 系统壁纸 WorkerW 从顶层窗口变成了 Progman 的子窗口(微软:raised
/// desktop "we create a child WorkerW window that is z-ordered under the
/// DefView that will render the wallpaper"),它就是现成的壁纸层 ——
/// SetParent 到 Progman 本体被拒的新构建上,实测可挂这里(仍处于
/// DefView 之下,图标交互不受影响)。找不到返回无效句柄。
unsafe fn shell_workerw_child(progman: HWND) -> HWND {
    let shell_pid = pid_of(progman);
    let mut after: Option<HWND> = None;
    for _ in 0..16 {
        let cand =
            FindWindowExW(Some(progman), after, w!("WorkerW"), PCWSTR::null()).unwrap_or_default();
        if cand.is_invalid() {
            break;
        }
        if pid_of(cand) == shell_pid {
            return cand;
        }
        after = Some(cand);
    }
    HWND::default()
}

/// 让 shell 生成壁纸 WorkerW(Lively 参数 wParam=0xD, lParam=0x1)。
/// 已存在时 shell 通常无操作;个别构建会趁机换掉 Progman 句柄。
unsafe fn spawn_workerw(progman: HWND) {
    let mut result = 0usize;
    let _ = SendMessageTimeoutW(
        progman,
        SPAWN_WORKER,
        WPARAM(0xD),
        LPARAM(0x1),
        SMTO_NORMAL,
        1000,
        Some(&mut result),
    );
}

/// 5 秒内只发一次。挂接和每秒保活都会走到这里,连发会把 Progman 句柄换掉。
unsafe fn spawn_workerw_throttled(progman: HWND) -> bool {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let prev = LAST_WORKERW_SPAWN.load(std::sync::atomic::Ordering::Relaxed);
    if now.saturating_sub(prev) < 5_000 {
        return false;
    }
    LAST_WORKERW_SPAWN.store(now, std::sync::atomic::Ordering::Relaxed);
    spawn_workerw(progman);
    true
}

/// Progman 的直接子窗口,按 z 序从顶到底。
unsafe fn direct_children(parent: HWND) -> Vec<HWND> {
    let mut out = Vec::new();
    let mut after: Option<HWND> = None;
    for _ in 0..64 {
        let child = FindWindowExW(Some(parent), after, None, PCWSTR::null()).unwrap_or_default();
        if child.is_invalid() {
            break;
        }
        out.push(child);
        after = Some(child);
    }
    out
}

static WE_COMPAT_MODE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static ZORDER_COOLDOWN_UNTIL_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static ZORDER_REPAIRS: std::sync::Mutex<Vec<u64>> = std::sync::Mutex::new(Vec::new());

/// 开启/关闭 Wallpaper Engine 共存兼容模式:
/// - 经典布局挂进 `WorkerW` 时使用 `HWND_TOP`(压过 WE 占位页,仍位于 `DefView` 之下);
/// - 挂载期尽量复用已有桌面层,避免无谓发送 `0x052C` 触发 Shell 重组;
/// - `keep_workerw_under` 仅归位自身窗口(不碰 WE 窗口句柄),并带争夺频率防抖;
pub fn set_we_compat_mode(on: bool) {
    WE_COMPAT_MODE.store(on, std::sync::atomic::Ordering::Release);
    if !on {
        ZORDER_COOLDOWN_UNTIL_MS.store(0, std::sync::atomic::Ordering::Release);
        if let Ok(mut v) = ZORDER_REPAIRS.lock() {
            v.clear();
        }
    }
}

fn we_compat_mode() -> bool {
    WE_COMPAT_MODE.load(std::sync::atomic::Ordering::Acquire)
}

fn now_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// WE 兼容模式下检查并记录一次自身 Z-order 归位:5 秒内超过 6 次则冷却 10 秒防闪烁。
fn allow_zorder_repair() -> bool {
    let now = now_epoch_ms();
    let cool = ZORDER_COOLDOWN_UNTIL_MS.load(std::sync::atomic::Ordering::Acquire);
    if now < cool {
        return false;
    }
    if let Ok(mut hist) = ZORDER_REPAIRS.lock() {
        hist.retain(|&t| now.saturating_sub(t) <= 5_000);
        if hist.len() >= 6 {
            ZORDER_COOLDOWN_UNTIL_MS.store(now + 10_000, std::sync::atomic::Ordering::Release);
            hist.clear();
            log::warn!("[attach] 检测到 5s 内频繁 Z-order 争夺,暂停自动归位 10s 以防闪烁");
            return false;
        }
        hist.push(now);
    }
    true
}

/// raised desktop 保活(Lively `EnsureWorkerWZOrder` + WorkerW 销毁后重排):
/// 静态壁纸 WorkerW 必须留在 Progman 最底,自己的窗口留在 DefView 正下方。
/// WorkerW 不见了就再请求 shell 生一次(5s 节流,避免每秒重组桌面)。
/// 只在 z 序真的错了时才 SetWindowPos。
/// WE 兼容模式下只调整自身窗口紧贴 DefView 正下方,并带争夺频率保护。
pub fn keep_workerw_under(child: HWND) {
    unsafe {
        if child.is_invalid() || !IsWindow(Some(child)).as_bool() {
            return;
        }
        let mut progman = find_progman();
        if progman.is_invalid() || !IsWindow(Some(progman)).as_bool() {
            return;
        }
        if (GetWindowLongPtrW(progman, GWL_EXSTYLE) & WS_EX_NOREDIRECTIONBITMAP) == 0 {
            return;
        }
        if we_compat_mode() {
            if GetAncestor(child, GA_PARENT) != progman {
                return;
            }
            let defview = FindWindowExW(Some(progman), None, w!("SHELLDLL_DefView"), PCWSTR::null())
                .unwrap_or_default();
            if defview.is_invalid() {
                return;
            }
            let kids = direct_children(progman);
            let above = |h: HWND| kids.iter().position(|c| *c == h);
            // 目标:自身窗口紧贴 DefView 正下方(压在 WE 占位页之上,图标之下)
            let need_fix = match (above(defview), above(child)) {
                (Some(d), Some(c)) => c != d + 1,
                _ => false,
            };
            if need_fix && allow_zorder_repair() {
                let _ = SetWindowPos(
                    child,
                    Some(defview),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
                log::info!("[attach] WE 共存模式:壁纸窗口重新归位到 DefView {:?} 正下方", defview.0);
            }
            return;
        }
        let mut workerw = shell_workerw_child(progman);
        if workerw.is_invalid() && spawn_workerw_throttled(progman) {
            log::info!("[attach] 壁纸 WorkerW 缺失,已请求 shell 重建");
            progman = find_progman();
            if progman.is_invalid() {
                return;
            }
            workerw = shell_workerw_child(progman);
        }
        if workerw.is_invalid() || !IsWindow(Some(workerw)).as_bool() {
            return;
        }
        let kids = direct_children(progman);
        if kids.last().copied() != Some(workerw) {
            let _ = SetWindowPos(
                workerw,
                Some(HWND_BOTTOM),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
            log::info!("[attach] WorkerW {:?} 压回 Progman 最底", workerw.0);
        }
        if GetAncestor(child, GA_PARENT) != progman {
            return;
        }
        let defview = FindWindowExW(Some(progman), None, w!("SHELLDLL_DefView"), PCWSTR::null())
            .unwrap_or_default();
        if defview.is_invalid() {
            return;
        }
        let kids = direct_children(progman);
        let above = |h: HWND| kids.iter().position(|c| *c == h);
        // 索引越小越靠上。目标:DefView 在上,自己居中,WorkerW 在下。
        let buried = match (above(defview), above(child), above(workerw)) {
            (Some(d), Some(c), Some(w)) => !(d < c && c < w),
            _ => false,
        };
        if buried {
            let _ = SetWindowPos(
                child,
                Some(defview),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
            log::info!("[attach] 壁纸窗口重新压到 DefView {:?} 之下", defview.0);
        }
    }
}

static LAST_WORKERW_SPAWN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 目标显示器 bounds(虚拟屏绝对坐标 x/y/w/h):
/// - `Some((x, y, w, h))`:贴合该显示器的矩形(含默认主屏);
/// - `None`:铺满整个宿主客户区(跨屏 / 拷贝模式)。
pub type MonitorBounds = (i32, i32, u32, u32);

/// 从显示器列表中按设备名或兜底矩形解析目标显示器物理 bounds:
/// - `span` / `duplicate` → 返回 `None`(让窗口铺满整个虚拟桌面);
/// - 指定 `device` 且在线 → 返回该显示器的实时 bounds;
/// - 指定 `device` 但已拔出 → 回落主屏(或首屏);
/// - 未指定 `device` 且有显式 `fallback` → 使用 `fallback`(兼容仅传 bounds 的调用方);
/// - 两者皆空(`"默认"`) → 返回主屏(或首屏)。
pub fn pick_monitor_bounds(
    monitors: &[Monitor],
    device: Option<&str>,
    fallback: Option<MonitorBounds>,
) -> Option<MonitorBounds> {
    if is_span_mode(device) || is_duplicate_mode(device) {
        return None;
    }
    let to_bounds = |m: &Monitor| -> Option<MonitorBounds> {
        (m.w > 0 && m.h > 0).then_some((m.x, m.y, m.w as u32, m.h as u32))
    };
    let dev = device.map(str::trim).filter(|s| !s.is_empty());
    if let Some(dev) = dev {
        if let Some(b) = monitors.iter().find(|m| m.device == dev).and_then(to_bounds) {
            return Some(b);
        }
        return monitors
            .iter()
            .find(|m| m.primary)
            .or_else(|| monitors.first())
            .and_then(to_bounds)
            .or(fallback);
    }
    if let Some(b) = fallback {
        return Some(b);
    }
    monitors
        .iter()
        .find(|m| m.primary)
        .or_else(|| monitors.first())
        .and_then(to_bounds)
}

/// 实时解析目标显示器物理 bounds(与当前进程 Per-Monitor V2 坐标系一致)。
/// 跨屏 / 拷贝模式返回 `None`(由 `target_rect_in_parent` 铺满父客户区)。
pub fn resolve_monitor_bounds(
    device: Option<&str>,
    fallback: Option<MonitorBounds>,
) -> Option<MonitorBounds> {
    if is_span_mode(device) || is_duplicate_mode(device) {
        return None;
    }
    let mons = list_monitors();
    pick_monitor_bounds(&mons, device, fallback)
}

/// 将目标 bounds 换算为父窗口(`Progman` / `WorkerW`)客户区相对坐标
/// `(px, py, w, h)`。`bounds = None` 表示铺满父客户区(跨屏 / 拷贝)。
pub fn target_rect_in_parent(parent: HWND, bounds: Option<MonitorBounds>) -> (i32, i32, u32, u32) {
    unsafe {
        match bounds {
            Some((x, y, w, h)) if w > 0 && h > 0 => {
                let mut pt = [windows::Win32::Foundation::POINT { x, y }];
                MapWindowPoints(None, Some(parent), &mut pt);
                (pt[0].x, pt[0].y, w, h)
            }
            _ => {
                let (w, h) = client_size(parent);
                (0, 0, w, h)
            }
        }
    }
}

/// 枚举所有在线显示器在父窗口(`Progman` / `WorkerW`)客户区坐标系中的矩形
/// `[(px, py, w, h), ...]`(拷贝模式多屏同时渲染用)。
pub fn monitor_rects_in_parent(parent: HWND) -> Vec<(i32, i32, u32, u32)> {
    let mons = list_monitors();
    unsafe {
        let mut out = Vec::with_capacity(mons.len());
        for m in mons {
            if m.w <= 0 || m.h <= 0 {
                continue;
            }
            let mut pt = [windows::Win32::Foundation::POINT { x: m.x, y: m.y }];
            MapWindowPoints(None, Some(parent), &mut pt);
            out.push((pt[0].x, pt[0].y, m.w as u32, m.h as u32));
        }
        if out.is_empty() {
            let (w, h) = client_size(parent);
            if w > 0 && h > 0 {
                out.push((0, 0, w, h));
            }
        }
        out
    }
}

/// 虚拟桌面(Progman 客户区)物理尺寸,用于跨屏/拷贝模式建窗初始尺寸。
pub fn virtual_desktop_size() -> Option<(u32, u32)> {
    unsafe {
        let progman = find_progman();
        if progman.is_invalid() {
            return None;
        }
        let (w, h) = client_size(progman);
        (w > 0 && h > 0).then_some((w, h))
    }
}

/// 读取子窗口当前在父窗口客户区坐标系中的位置与尺寸 `(px, py, w, h)`。
pub fn child_rect_in_parent(child: HWND, parent: HWND) -> Option<(i32, i32, u32, u32)> {
    unsafe {
        let mut rc = RECT::default();
        GetWindowRect(child, &mut rc).ok()?;
        let mut pt = [windows::Win32::Foundation::POINT {
            x: rc.left,
            y: rc.top,
        }];
        MapWindowPoints(None, Some(parent), &mut pt);
        Some((
            pt[0].x,
            pt[0].y,
            (rc.right - rc.left).max(0) as u32,
            (rc.bottom - rc.top).max(0) as u32,
        ))
    }
}

/// 找 Progman。Win11 26xxx 实测仅按**类名** FindWindowW 可能被新加的
/// 匹配限制挡掉(类名+标题一起给才行),故先带标题找,再 EnumWindows
/// 按类名兜底(取可见的那个)。按父句柄枚举子级不受该限制影响。
unsafe fn find_progman() -> HWND {
    let h = FindWindowW(w!("Progman"), w!("Program Manager")).unwrap_or_default();
    if !h.is_invalid() {
        return h;
    }
    struct Ctx {
        progman: HWND,
    }
    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam.0 as *mut Ctx);
        unsafe {
            if ctx.progman.is_invalid() && class_name(hwnd) == "Progman" {
                // 只认可见的(历史崩溃可留下不可见的残留桌面窗口)
                if IsWindowVisible(hwnd).as_bool() {
                    ctx.progman = hwnd;
                }
            }
        }
        true.into()
    }
    let mut ctx = Ctx {
        progman: HWND::default(),
    };
    let _ = EnumWindows(Some(cb), LPARAM(&mut ctx as *mut Ctx as isize));
    ctx.progman
}

/// 把已创建(仍隐藏)的窗口附加为壁纸(Lively TryAttachToDesktop 移植)。
/// `bounds` 指定只占某一显示器(Lively TrySetWallpaperPerScreen 两步坐标
/// 法:重定父前按屏幕绝对坐标定位,挂靠后 MapWindowPoints 换算父客户区
/// 坐标再落位)。显示交给调用方。
///
/// 带重试:shell 可能在附加瞬间重建桌面(实测 26200:Progman 句柄被换新,
/// 旧句柄上的 SetParent 无声失败,GetLastError=0)—— 每轮重新发现全部
/// 句柄再试,总计 3 轮。
struct ClassicLayer {
    defview: HWND,
    owner: HWND,
    worker: HWND,
}

/// Lively 的枚举:顶层窗口里谁直接挂着 SHELLDLL_DefView,它后面第一个
/// shell 属主的 WorkerW 就是壁纸层。`skip` 是我们自己的窗口。
unsafe fn locate_classic_layer(skip: HWND, shell_pid: u32) -> ClassicLayer {
    struct Ctx {
        skip: HWND,
        shell_pid: u32,
        defview: HWND,
        owner: HWND,
        worker: HWND,
    }
    unsafe extern "system" fn cb(hwnd: HWND, lp: LPARAM) -> BOOL {
        let ctx = &mut *(lp.0 as *mut Ctx);
        if hwnd == ctx.skip {
            return BOOL(1);
        }
        let dv = FindWindowExW(Some(hwnd), None, w!("SHELLDLL_DefView"), PCWSTR::null())
            .unwrap_or_default();
        if dv.is_invalid() {
            return BOOL(1);
        }
        ctx.defview = dv;
        ctx.owner = hwnd;
        let mut next =
            FindWindowExW(None, Some(hwnd), w!("WorkerW"), PCWSTR::null()).unwrap_or_default();
        while !next.is_invalid() {
            if next != ctx.skip && pid_of(next) == ctx.shell_pid {
                ctx.worker = next;
                break;
            }
            next =
                FindWindowExW(None, Some(next), w!("WorkerW"), PCWSTR::null()).unwrap_or_default();
        }
        BOOL(1)
    }
    let mut ctx = Ctx {
        skip,
        shell_pid,
        defview: HWND::default(),
        owner: HWND::default(),
        worker: HWND::default(),
    };
    let _ = EnumWindows(Some(cb), LPARAM(&mut ctx as *mut Ctx as isize));
    // Progman 的子 WorkerW(部分 Win10 把壁纸层挂在这里,而不是顶层兄弟)
    if ctx.worker.is_invalid() {
        let progman = find_progman();
        let child_w = shell_workerw_child(progman);
        if !child_w.is_invalid() && child_w != skip {
            ctx.worker = child_w;
        }
    }
    ClassicLayer {
        defview: ctx.defview,
        owner: ctx.owner,
        worker: ctx.worker,
    }
}

unsafe fn log_classic_candidates(skip: HWND, shell_pid: u32) {
    let mut after: Option<HWND> = None;
    let mut n = 0u32;
    for _ in 0..32 {
        let w = FindWindowExW(None, after, w!("WorkerW"), PCWSTR::null()).unwrap_or_default();
        if w.is_invalid() {
            break;
        }
        n += 1;
        let dv = FindWindowExW(Some(w), None, w!("SHELLDLL_DefView"), PCWSTR::null())
            .unwrap_or_default();
        log::info!(
            "[attach] 顶层 WorkerW #{n} {:?} pid={} shell={} 自己={} 含DefView={}",
            w.0,
            pid_of(w),
            pid_of(w) == shell_pid,
            w == skip,
            !dv.is_invalid()
        );
        after = Some(w);
    }
    if n == 0 {
        log::info!("[attach] 没有顶层 WorkerW");
    }
}

/// 与探测程序相同:进窗口前声明 Per-Monitor V2,客户区按物理像素计算。
/// 建窗口时就交给 `Progman` 当父窗口。26200 上事后 `SetParent` 会返回成功
/// 但父子关系不变,`CreateWindowEx` 的 hwndParent 仍然有效。
unsafe extern "system" fn wallpaper_wndproc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> LRESULT {
    DefWindowProcW(hwnd, msg, wp, lp)
}

fn module_instance() -> HINSTANCE {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleW(module: *const u16) -> *mut core::ffi::c_void;
    }
    HINSTANCE(unsafe { GetModuleHandleW(std::ptr::null()) })
}

/// 直接 CreateWindowEx 成 Progman 的子窗口,扩展样式在创建时就带
/// WS_EX_LAYERED。事后 SetWindowLong 加这个位,这台 26200 会丢掉。
pub fn create_layered_wallpaper_window(width: i32, height: i32) -> Result<HWND> {
    unsafe {
        let class_name: Vec<u16> = "AriaWallpaperHost\0".encode_utf16().collect();
        SetLastError(WIN32_ERROR(0));
        let atom = RegisterClassExW(&WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wallpaper_wndproc),
            hInstance: module_instance(),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        });
        log::info!(
            "[attach] RegisterClass atom={atom} err={}",
            GetLastError().0
        );
        let progman = find_progman();
        if progman.is_invalid() {
            bail!("未找到 Progman");
        }
        let (w, h) = client_size(progman);
        let (w, h) = if w > 0 && h > 0 {
            (w as i32, h as i32)
        } else {
            (width.max(1), height.max(1))
        };
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            PCWSTR(class_name.as_ptr()),
            w!("aria wallpaper"),
            WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS | WS_CLIPCHILDREN,
            0,
            0,
            w,
            h,
            Some(progman),
            None,
            Some(module_instance()),
            None,
        )
        .map_err(|e| anyhow::anyhow!("CreateWindowEx: {e}"))?;
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        log::info!(
            "[attach] 自建子窗口 {:?} 父={:?} 创建时 ex={:#x}",
            hwnd.0,
            GetAncestor(hwnd, GA_PARENT).0,
            ex
        );
        SetLayeredWindowAttributes(hwnd, Default::default(), 255, LWA_ALPHA).log_unwrap();
        let defview = FindWindowExW(Some(progman), None, w!("SHELLDLL_DefView"), PCWSTR::null())
            .unwrap_or_default();
        if !defview.is_invalid() {
            let _ = SetWindowPos(hwnd, Some(defview), 0, 0, w, h, SWP_NOACTIVATE | SWP_FRAMECHANGED);
        }
        log::info!(
            "[attach] 自建子窗口定位后 ex={:#x} 父={:?}",
            GetWindowLongPtrW(hwnd, GWL_EXSTYLE),
            GetAncestor(hwnd, GA_PARENT).0
        );
        Ok(hwnd)
    }
}

/// Wallpaper Engine 共存双层宿主容器（对齐 `WPEDesktopCEFWindow` -> `CefBrowserWindow` 结构）。
/// - `container` 挂在 `shell_parent`（`Progman -> WorkerW` 或经典 `WorkerW`）下 `[0]` 号位，
///   带 `WS_EX_LAYERED | WS_EX_NOREDIRECTIONBITMAP` 且**不调** `SetLayeredWindowAttributes`；
/// - winit DX12 子窗口挂在 `container` 下，只带 `WS_EX_NOREDIRECTIONBITMAP`。
#[derive(Clone, Copy)]
pub struct WeHostContainer {
    pub shell_parent: HWND,
    pub container: HWND,
    pub width: u32,
    pub height: u32,
}

static WE_HOST_CLASS_REGISTERED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// 创建并定位 Wallpaper Engine 共存双层宿主容器。
pub fn create_we_host_container(bounds: Option<MonitorBounds>) -> Result<WeHostContainer> {
    unsafe {
        let progman = find_progman();
        if progman.is_invalid() || !IsWindow(Some(progman)).as_bool() {
            bail!("未找到 Progman");
        }
        let raised = (GetWindowLongPtrW(progman, GWL_EXSTYLE) & WS_EX_NOREDIRECTIONBITMAP) != 0;
        let shell_parent = if raised {
            // Win11 24H2+/26200: WE 的 WPEDesktopCEFWindow 位于 Progman 的子 WorkerW 内。
            let ww = shell_workerw_child(progman);
            if !ww.is_invalid() && IsWindow(Some(ww)).as_bool() {
                ww
            } else {
                progman
            }
        } else {
            let layer = locate_classic_layer(HWND::default(), pid_of(progman));
            if layer.worker.is_invalid() || !IsWindow(Some(layer.worker)).as_bool() {
                bail!("经典布局未找到 WorkerW");
            }
            layer.worker
        };

        let class_name: Vec<u16> = "AriaWeHost\0".encode_utf16().collect();
        if !WE_HOST_CLASS_REGISTERED.swap(true, std::sync::atomic::Ordering::SeqCst) {
            SetLastError(WIN32_ERROR(0));
            let atom = RegisterClassExW(&WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(wallpaper_wndproc),
                hInstance: module_instance(),
                lpszClassName: PCWSTR(class_name.as_ptr()),
                ..Default::default()
            });
            if atom == 0 {
                let err = GetLastError().0;
                // 1410 = ERROR_CLASS_ALREADY_EXISTS（无害）
                if err != 1410 {
                    WE_HOST_CLASS_REGISTERED.store(false, std::sync::atomic::Ordering::SeqCst);
                    bail!("RegisterClassExW(AriaWeHost) 失败: err={err}");
                }
            }
        }

        let (px, py, w, h) = target_rect_in_parent(shell_parent, bounds);
        let w = w.max(1);
        let h = h.max(1);
        let ex_style = WS_EX_NOACTIVATE
            | WS_EX_TOOLWINDOW
            | WS_EX_TRANSPARENT
            | WS_EX_LAYERED
            | WINDOW_EX_STYLE(WS_EX_NOREDIRECTIONBITMAP as u32);
        let container = CreateWindowExW(
            ex_style,
            PCWSTR(class_name.as_ptr()),
            w!("Aria WE Host"),
            WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS | WS_CLIPCHILDREN,
            px,
            py,
            w as i32,
            h as i32,
            Some(shell_parent),
            None,
            Some(module_instance()),
            None,
        )
        .map_err(|e| {
            if is_low_integrity() {
                anyhow::anyhow!(
                    "CreateWindowExW(AriaWeHost) 失败: {e}（当前进程处于低完整性级别 Low Integrity，Windows 禁止附加到桌面层，请将 aria.exe 移出受限目录后运行）"
                )
            } else {
                anyhow::anyhow!("CreateWindowExW(AriaWeHost): {e}")
            }
        })?;

        // 与 WPEDesktopCEFWindow 保持一致，交由 DWM 直接合成容器内子窗口的 DX12 SwapChain
        if shell_parent == progman {
            let defview =
                FindWindowExW(Some(progman), None, w!("SHELLDLL_DefView"), PCWSTR::null())
                    .unwrap_or_default();
            if !defview.is_invalid() {
                let _ = SetWindowPos(
                    container,
                    Some(defview),
                    px,
                    py,
                    w as i32,
                    h as i32,
                    SWP_NOACTIVATE,
                );
            }
        } else {
            // WorkerW 内置顶到 [0] 号位，直接压过 WE 的 [1] WPEDesktopCEFWindow。
            let _ = SetWindowPos(
                container,
                Some(HWND_TOP),
                px,
                py,
                w as i32,
                h as i32,
                SWP_NOACTIVATE,
            );
        }

        log::info!(
            "[attach] WE 双层容器就绪: shell_parent={:?} ({}) container={:?} rect=({px},{py},{w}×{h}) ex={:#x}",
            shell_parent.0,
            class_name_safe(shell_parent),
            container.0,
            GetWindowLongPtrW(container, GWL_EXSTYLE)
        );
        Ok(WeHostContainer {
            shell_parent,
            container,
            width: w,
            height: h,
        })
    }
}

unsafe fn class_name_safe(hwnd: HWND) -> String {
    unsafe { class_name(hwnd) }
}

/// 整理 WE 双层容器内的 winit DX12 子窗口样式（对齐 `CefBrowserWindow`：
/// 保留 `WS_EX_NOREDIRECTIONBITMAP`，不加 `WS_EX_LAYERED`，不调 `SetLayeredWindowAttributes`）。
pub fn seal_we_child(child: HWND, container: HWND, width: u32, height: u32) {
    unsafe {
        let mut style = GetWindowLongPtrW(child, GWL_STYLE);
        style &= !(WS_POPUP.0 as isize | WS_CAPTION.0 as isize);
        style |= (WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS | WS_CLIPCHILDREN).0 as isize;
        SetWindowLongPtrW(child, GWL_STYLE, style);

        let mut ex = GetWindowLongPtrW(child, GWL_EXSTYLE);
        ex &= !(WS_EX_LAYERED.0 as isize);
        ex |= WS_EX_NOACTIVATE.0 as isize
            | WS_EX_TOOLWINDOW.0 as isize
            | WS_EX_NOREDIRECTIONBITMAP;
        SetWindowLongPtrW(child, GWL_EXSTYLE, ex);

        let _ = SetParent(child, Some(container));
        let _ = SetWindowPos(
            child,
            None,
            0,
            0,
            width.max(1) as i32,
            height.max(1) as i32,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );
        let _ = ShowWindow(child, SW_SHOWNOACTIVATE);
        log::info!(
            "[attach] WE 子窗口已封印: child={:?} parent={:?} {}×{} ex={:#x}",
            child.0,
            GetAncestor(child, GA_PARENT).0,
            width,
            height,
            GetWindowLongPtrW(child, GWL_EXSTYLE)
        );
    }
}

/// 保活 WE 双层容器 Z-order（带争夺频率防抖）。
pub fn keep_we_container_on_top(container: HWND, shell_parent: HWND) {
    unsafe {
        if container.is_invalid()
            || shell_parent.is_invalid()
            || !IsWindow(Some(container)).as_bool()
            || !IsWindow(Some(shell_parent)).as_bool()
        {
            return;
        }
        let parent_cls = class_name(shell_parent);
        if parent_cls == "Progman" {
            let defview =
                FindWindowExW(Some(shell_parent), None, w!("SHELLDLL_DefView"), PCWSTR::null())
                    .unwrap_or_default();
            if defview.is_invalid() {
                return;
            }
            let kids = direct_children(shell_parent);
            let above = |h: HWND| kids.iter().position(|c| *c == h);
            let need_fix = match (above(defview), above(container)) {
                (Some(d), Some(c)) => c != d + 1,
                _ => false,
            };
            if need_fix && allow_zorder_repair() {
                let _ = SetWindowPos(
                    container,
                    Some(defview),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
                log::info!(
                    "[attach] WE 容器重新归位到 DefView {:?} 正下方",
                    defview.0
                );
            }
        } else {
            let kids = direct_children(shell_parent);
            if kids.first().copied() != Some(container) && allow_zorder_repair() {
                let _ = SetWindowPos(
                    container,
                    Some(HWND_TOP),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
                log::info!(
                    "[attach] WE 容器在 WorkerW {:?} 内重新置顶",
                    shell_parent.0
                );
            }
        }
    }
}

/// 调整 WE 双层容器及其内部 DX12 子窗口至目标显示器区域。
pub fn fill_we_container(
    container: HWND,
    child: HWND,
    shell_parent: HWND,
    bounds: Option<MonitorBounds>,
) -> (u32, u32) {
    unsafe {
        let (px, py, w, h) = target_rect_in_parent(shell_parent, bounds);
        let w = w.max(1);
        let h = h.max(1);
        let _ = SetWindowPos(
            container,
            None,
            px,
            py,
            w as i32,
            h as i32,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
        if !child.is_invalid() && IsWindow(Some(child)).as_bool() {
            let _ = SetWindowPos(
                child,
                None,
                0,
                0,
                w as i32,
                h as i32,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        keep_we_container_on_top(container, shell_parent);
        let _ = InvalidateRect(Some(shell_parent), None, false);
        (w, h)
    }
}

/// 销毁 WE 双层宿主容器并通知父窗口轻量重绘
pub fn destroy_we_container(container: HWND, shell_parent: HWND) {
    unsafe {
        if !container.is_invalid() && IsWindow(Some(container)).as_bool() {
            let _ = DestroyWindow(container);
        }
        if !shell_parent.is_invalid() && IsWindow(Some(shell_parent)).as_bool() {
            let _ = InvalidateRect(Some(shell_parent), None, false);
        }
    }
}

pub fn hwnd_raw(hwnd: HWND) -> Option<raw_window_handle::RawWindowHandle> {
    let nz = std::num::NonZeroIsize::new(hwnd.0 as isize)?;
    Some(raw_window_handle::RawWindowHandle::Win32(
        raw_window_handle::Win32WindowHandle::new(nz),
    ))
}

pub fn progman_raw_parent() -> Option<raw_window_handle::RawWindowHandle> {
    let hwnd = unsafe { find_progman() };
    let nz = std::num::NonZeroIsize::new(hwnd.0 as isize)?;
    if hwnd.is_invalid() {
        return None;
    }
    Some(raw_window_handle::RawWindowHandle::Win32(
        raw_window_handle::Win32WindowHandle::new(nz),
    ))
}

/// 挂接和 SetWindowPos 都做完之后再写分层样式。FrameChanged 会让 winit
/// 按自己的 flags 把 EXSTYLE 写回 `0x10`,分层位留不住。
pub fn ex_style(child: HWND) -> isize {
    unsafe { GetWindowLongPtrW(child, GWL_EXSTYLE) }
}

pub fn ensure_layered(child: HWND) {
    unsafe {
        let mut ex = GetWindowLongPtrW(child, GWL_EXSTYLE);
        ex |= WS_EX_LAYERED.0 as isize
            | WS_EX_NOACTIVATE.0 as isize
            | WS_EX_TOOLWINDOW.0 as isize;
        SetWindowLongPtrW(child, GWL_EXSTYLE, ex);
        SetLayeredWindowAttributes(child, Default::default(), 255, LWA_ALPHA).log_unwrap();
        log::info!(
            "[attach] ensure_layered ex={:#x}",
            GetWindowLongPtrW(child, GWL_EXSTYLE)
        );
    }
}

/// Windows 高精度定时器守卫（`timeBeginPeriod` / `timeEndPeriod` 配对调用）。
pub struct HighResTimer {
    period_ms: u32,
}

impl HighResTimer {
    pub fn new(period_ms: u32) -> Option<Self> {
        #[link(name = "winmm")]
        unsafe extern "system" {
            fn timeBeginPeriod(u_period: u32) -> u32;
        }
        let rc = unsafe { timeBeginPeriod(period_ms) };
        if rc == 0 {
            log::info!("[timer] 已启用 {period_ms}ms 系统定时器精度");
            Some(Self { period_ms })
        } else {
            log::warn!("[timer] timeBeginPeriod({period_ms}) 失败: rc={rc}");
            None
        }
    }
}

impl Drop for HighResTimer {
    fn drop(&mut self) {
        #[link(name = "winmm")]
        unsafe extern "system" {
            fn timeEndPeriod(u_period: u32) -> u32;
        }
        unsafe {
            let _ = timeEndPeriod(self.period_ms);
        }
    }
}

/// 分离控制台窗口（避免 debug 构建下 WE 应用壁纸进程弹出控制台干扰 HWND 捕获）。
pub fn detach_console() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn FreeConsole() -> i32;
    }
    unsafe {
        let _ = FreeConsole();
    }
}

/// 将窗口类背景刷设为纯黑（防止 WE 应用壁纸窗口在首帧提交前闪白屏）。
pub fn set_window_black_bg(hwnd: HWND) {
    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn GetStockObject(i: i32) -> isize;
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn SetClassLongPtrW(hwnd: HWND, index: i32, new_long: isize) -> isize;
    }
    const BLACK_BRUSH: i32 = 4;
    const GCLP_HBRBACKGROUND: i32 = -10;
    unsafe {
        let brush = GetStockObject(BLACK_BRUSH);
        if brush != 0 {
            let _ = SetClassLongPtrW(hwnd, GCLP_HBRBACKGROUND, brush);
        }
        let _ = InvalidateRect(Some(hwnd), None, true);
    }
}

/// 检测当前进程是否运行在低于 Medium (`0x2000`) 的完整性级别（如受 Low Mandatory Level
/// NTFS 标签影响的目录）。低完整性进程无法在 `explorer.exe`（Medium）的 `Progman`/`WorkerW`
/// 下创建子窗口，也无法写入 `%APPDATA%` 下的设置文件。
pub fn is_low_integrity() -> bool {
    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_INTEGRITY_LEVEL: u32 = 25;
    const SECURITY_MANDATORY_MEDIUM_RID: u32 = 0x2000;

    #[repr(C)]
    struct SidAndAttributes {
        sid: *mut core::ffi::c_void,
        attributes: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut core::ffi::c_void;
        fn CloseHandle(handle: *mut core::ffi::c_void) -> i32;
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn OpenProcessToken(
            process_handle: *mut core::ffi::c_void,
            desired_access: u32,
            token_handle: *mut *mut core::ffi::c_void,
        ) -> i32;
        fn GetTokenInformation(
            token_handle: *mut core::ffi::c_void,
            token_information_class: u32,
            token_information: *mut core::ffi::c_void,
            token_information_length: u32,
            return_length: *mut u32,
        ) -> i32;
        fn GetSidSubAuthorityCount(sid: *mut core::ffi::c_void) -> *mut u8;
        fn GetSidSubAuthority(sid: *mut core::ffi::c_void, sub_authority: u32) -> *mut u32;
    }

    unsafe {
        let mut token: *mut core::ffi::c_void = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 || token.is_null() {
            return false;
        }
        let mut len: u32 = 0;
        let _ = GetTokenInformation(token, TOKEN_INTEGRITY_LEVEL, std::ptr::null_mut(), 0, &mut len);
        if len < std::mem::size_of::<SidAndAttributes>() as u32 {
            let _ = CloseHandle(token);
            return false;
        }
        let mut buf = vec![0u64; (len as usize).div_ceil(8)];
        let ok = GetTokenInformation(
            token,
            TOKEN_INTEGRITY_LEVEL,
            buf.as_mut_ptr() as *mut core::ffi::c_void,
            len,
            &mut len,
        );
        let _ = CloseHandle(token);
        if ok == 0 {
            return false;
        }
        let tml = &*(buf.as_ptr() as *const SidAndAttributes);
        if tml.sid.is_null() {
            return false;
        }
        let count_ptr = GetSidSubAuthorityCount(tml.sid);
        if count_ptr.is_null() || *count_ptr == 0 {
            return false;
        }
        let rid_ptr = GetSidSubAuthority(tml.sid, (*count_ptr - 1) as u32);
        if rid_ptr.is_null() {
            return false;
        }
        *rid_ptr < SECURITY_MANDATORY_MEDIUM_RID
    }
}

pub fn enable_per_monitor_dpi() {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn SetProcessDpiAwarenessContext(value: *mut core::ffi::c_void) -> i32;
    }
    unsafe {
        let _ = SetProcessDpiAwarenessContext(-4isize as *mut core::ffi::c_void);
    }
}

pub fn attach(child: HWND, bounds: Option<MonitorBounds>) -> WallpaperHost {
    attach_impl(child, bounds, true)
}

/// [`attach`] 之后 winit `set_visible` 会按自己的 WindowFlags 整页重写
/// `GWL_STYLE` / `GWL_EXSTYLE`，把 `WS_CHILD` 和 `WS_EX_LAYERED` 清掉。
/// raised desktop 上 Progman 没有 GDI 重定向位图，只合成带 LAYERED 的
/// 子窗口 —— 样式被清掉后挂接日志仍是成功，桌面上看不到画面。
/// 显示之后再走一遍挂接把样式和 z 序盖回去。此时窗口多半已经是
/// 桌面子窗口，不能再按屏幕坐标预定位。
pub fn reattach(child: HWND, bounds: Option<MonitorBounds>) -> WallpaperHost {
    attach_impl(child, bounds, false)
}

/// 不激活地显示。`set_visible` 改完样式后再调一次，避免样式回写把
/// 可见位一起弄丢。
pub fn show_no_activate(hwnd: HWND) {
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    }
}

/// 收到托盘:藏窗口,任务栏按钮一起消失。和最小化不是一回事。
pub fn hide_window(raw: isize) {
    let Some(hwnd) = hwnd_from(raw) else { return };
    unsafe {
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
}

/// 从托盘唤回。最小化过的先还原,只是藏起来的按原大小显示。
pub fn show_window(raw: isize) {
    let Some(hwnd) = hwnd_from(raw) else { return };
    unsafe {
        let cmd = if IsIconic(hwnd).as_bool() { SW_RESTORE } else { SW_SHOW };
        let _ = ShowWindow(hwnd, cmd);
    }
}

fn hwnd_from(raw: isize) -> Option<HWND> {
    if raw == 0 {
        None
    } else {
        Some(HWND(raw as *mut core::ffi::c_void))
    }
}

/// 关闭询问是否该显示。最小化/隐藏时清掉,重新显示不补弹。
static ASK_OPEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// 只有用户真正点了关闭(或 Alt+F4)才置位。显示窗口时系统补来的 WM_CLOSE 没有这一位。
static CLOSE_INTENT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn ask_open() -> bool {
    ASK_OPEN.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn set_ask_open(on: bool) {
    ASK_OPEN.store(on, std::sync::atomic::Ordering::Relaxed);
}

pub fn block_ask() {
    ASK_OPEN.store(false, std::sync::atomic::Ordering::Relaxed);
    CLOSE_INTENT.store(false, std::sync::atomic::Ordering::Relaxed);
}

pub fn arm_close() {
    CLOSE_INTENT.store(true, std::sync::atomic::Ordering::Relaxed);
}

pub fn take_close_intent() -> bool {
    CLOSE_INTENT.swap(false, std::sync::atomic::Ordering::Relaxed)
}

pub fn main_window_shown(raw: isize) -> bool {
    let Some(hwnd) = hwnd_from(raw) else { return false };
    unsafe { IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() }
}

static OLD_WNDPROC: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

/// 包一层窗口过程:最小化/隐藏时封锁询问,窗口里有真正的鼠标或键盘输入后再放开。
pub fn watch_ask(raw: isize) {
    let Some(hwnd) = hwnd_from(raw) else { return };
    unsafe {
        if OLD_WNDPROC.load(std::sync::atomic::Ordering::Relaxed) != 0 {
            return;
        }
        let old = SetWindowLongPtrW(hwnd, GWLP_WNDPROC, ask_wndproc as isize);
        if old != 0 {
            OLD_WNDPROC.store(old, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

unsafe extern "system" fn ask_wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let _ = hwnd;
    match msg {
        WM_SIZE if wparam.0 == SIZE_MINIMIZED as usize => block_ask(),
        WM_SHOWWINDOW if wparam.0 == 0 => block_ask(),
        WM_NCLBUTTONDOWN if wparam.0 == HTCLOSE as usize => arm_close(),
        // 低 4 位是按键/菜单来源,关掉再比。
        WM_SYSCOMMAND if wparam.0 & 0xFFF0 == SC_CLOSE as usize => arm_close(),
        _ => {}
    }
    let old = OLD_WNDPROC.load(std::sync::atomic::Ordering::Relaxed);
    unsafe {
        CallWindowProcW(
            std::mem::transmute(old),
            hwnd,
            msg,
            wparam,
            lparam,
        )
    }
}

fn attach_impl(child: HWND, bounds: Option<MonitorBounds>, screen_place: bool) -> WallpaperHost {
    unsafe {
        // raised 且还没有画静态壁纸的子 WorkerW:先让 shell 生出来。
        // 这一步可能把 Progman 句柄换新,所以放在重试循环之前,循环里
        // 每次都重新 find_progman。已有 WorkerW 就不再发,避免每次
        // 重新封样式都触发一次桌面重组。
        let progman = find_progman();
        if !we_compat_mode()
            && !progman.is_invalid()
            && (GetWindowLongPtrW(progman, GWL_EXSTYLE) & WS_EX_NOREDIRECTIONBITMAP) != 0
            && shell_workerw_child(progman).is_invalid()
            && spawn_workerw_throttled(progman)
        {
            log::info!("[attach] raised desktop 无壁纸 WorkerW,已请求 shell 生成");
        }
        // 重定父前先按屏幕绝对坐标就位(SetParent 保留视觉位置,挂靠后
        // 再按换算出的父相对坐标精确定位)。已经挂上(含创建时直接
        // with_parent_window(Progman))之后跳过:子窗口的 SetWindowPos
        // 坐标是父客户区坐标,屏幕坐标会把它挪飞。
        let already_child = !progman.is_invalid()
            && (GetAncestor(child, GA_PARENT) == progman
                || GetParent(child).unwrap_or_default() == progman);
        if screen_place && !already_child {
            if let Some((x, y, w, h)) = bounds {
                let _ = SetWindowPos(
                    child,
                    None,
                    x,
                    y,
                    w as i32,
                    h as i32,
                    SWP_NOACTIVATE | SWP_NOZORDER,
                );
            }
        }
        let mut host = WallpaperHost::invalid();
        for attempt in 0..3 {
            if attempt > 0 {
                log::info!("[attach] 第 {attempt} 次附加未成,重新发现桌面结构后重试");
                std::thread::sleep(std::time::Duration::from_millis(600));
            }
            host = attach_once(child, bounds);
            if host.width > 0 {
                return host;
            }
        }
        log::error!("附加失败:窗口无法挂到桌面(Progman/壁纸 WorkerW 均被拒)");
        host
    }
}

/// 单轮附加(发现 → 选分支 → 挂接)。失败返回 invalid(host.width=0),
/// 由 [`attach`] 决定是否重试。
unsafe fn attach_once(child: HWND, bounds: Option<MonitorBounds>) -> WallpaperHost {
    let progman = find_progman();
    if progman.is_invalid() || !IsWindow(Some(progman)).as_bool() {
        log::warn!("[attach] 未找到 Progman");
        return WallpaperHost::invalid();
    }

    // raised desktop:Progman 无 GDI 重定向位图。0x052C 在 attach_impl
    // 里、本轮发现之前发(仅当还没有子 WorkerW)。这里用的是发完之后
    // 重新找到的 Progman。
    let raised = (GetWindowLongPtrW(progman, GWL_EXSTYLE) & WS_EX_NOREDIRECTIONBITMAP) != 0;
    let defview = FindWindowExW(Some(progman), None, w!("SHELLDLL_DefView"), PCWSTR::null())
        .unwrap_or_default();
    log_shell_layout(progman);
    log::info!("raised desktop = {raised}, DefView = {:?}", defview.0);

    // 公共扩展样式:不抢焦点 / 不进 Alt-Tab
    let mut ex = GetWindowLongPtrW(child, GWL_EXSTYLE);
    ex |= WS_EX_NOACTIVATE.0 as isize | WS_EX_TOOLWINDOW.0 as isize;
    // 公共窗口样式:去弹窗/标题
    let mut style = GetWindowLongPtrW(child, GWL_STYLE);
    style &= !(WS_POPUP.0 as isize | WS_CAPTION.0 as isize);

    let mut host = WallpaperHost::invalid();
    // 调试开关:强制走经典布局分支(验证 WorkerW 选择/压底兜底),
    // 正常环境勿设。
    let force_classic = std::env::var_os("ARIA_FORCE_CLASSIC").is_some();
    if raised && !force_classic && !defview.is_invalid() {
        // ── 微软官方姿势(见文件头注释):WS_CHILD + WS_EX_LAYERED
        //    (alpha=255 保证 DX/swapchain 呈现不受损)挂 Progman,
        //    z 序压到 DefView 正下方 ──
        // 注意顺序:样式与 LAYERED 属性必须在 SetParent 之前生效;
        // 挂接失败则回滚 WS_CHILD —— 留下"有子样式无父窗口"的
        // 半附加状态会让窗口掉进不可控的桌面层。
        // 26200 上对已经存在的顶层窗口 SetParent(Progman) 不会改父窗口。
        // 创建时指定 hwndParent 才能挂上。若还不是子窗口,再试 SetParent。
        let born = GetAncestor(child, GA_PARENT) == progman
            || GetParent(child).unwrap_or_default() == progman;
        let mut parent = progman;
        if born {
            log::info!("[attach] 创建时已挂在 Progman 下,不再 SetParent");
        } else {
            ex |= WS_EX_LAYERED.0 as isize;
            SetWindowLongPtrW(child, GWL_EXSTYLE, ex);
            style |= WS_CHILD.0 as isize;
            SetWindowLongPtrW(child, GWL_STYLE, style);
            SetLayeredWindowAttributes(child, Default::default(), 255, LWA_ALPHA).log_unwrap();
        }
        if !born && !reparent(child, progman) {
            let ww = shell_workerw_child(progman);
            if ww.is_invalid() || !reparent(child, ww) {
                style &= !(WS_CHILD.0 as isize);
                SetWindowLongPtrW(child, GWL_STYLE, style);
                // 常见来路:桌面刚被 shell 重建,发现的句柄已死
                //(SetParent 无声失败)—— 外层重试会重新发现
                log::warn!("[attach] 本轮挂 Progman/壁纸 WorkerW 均被拒");
                return WallpaperHost::invalid();
            }
            parent = ww;
            log::warn!("[attach] Progman 拒绝挂载,已回退挂壁纸 WorkerW {ww:?}");
        }
        let (px, py, w, h) = target_rect_in_parent(parent, bounds);
        if w > 0 && h > 0 {
            // 挂 Progman 时:insertAfter = DefView,紧贴图标层之下;
            // 回退挂 WorkerW 时:DefView 不是兄弟窗口(它是 WorkerW
            // 的兄弟),置顶即可 —— WorkerW 自身已在 DefView 之下。
            let insert_after = if parent == progman {
                Some(defview)
            } else {
                None
            };
            let _ = SetWindowPos(
                child,
                insert_after,
                px,
                py,
                w as i32,
                h as i32,
                SWP_FRAMECHANGED | SWP_NOACTIVATE,
            );
        }
        if GetWindowLongPtrW(child, GWL_EXSTYLE) & WS_EX_LAYERED.0 as isize == 0
            && (GetAncestor(child, GA_PARENT) == parent || GetParent(child).unwrap_or_default() == parent)
        {
            // 只补扩展样式,不再 SetParent(NULL)。摘下来之后这台机器挂不回去。
            let mut sealed = GetWindowLongPtrW(child, GWL_EXSTYLE);
            sealed |= WS_EX_LAYERED.0 as isize
                | WS_EX_NOACTIVATE.0 as isize
                | WS_EX_TOOLWINDOW.0 as isize;
            SetWindowLongPtrW(child, GWL_EXSTYLE, sealed);
            let _ = SetWindowPos(
                child,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
            SetLayeredWindowAttributes(child, Default::default(), 255, LWA_ALPHA).log_unwrap();
            if GetAncestor(child, GA_PARENT) != parent && GetParent(child).unwrap_or_default() != parent
            {
                log::warn!("[attach] 补 WS_EX_LAYERED 后窗口脱离了父窗口");
            }
        }
        ensure_layered(child);
        let ex_final = GetWindowLongPtrW(child, GWL_EXSTYLE);
        host = WallpaperHost {
            parent,
            child,
            width: w.max(1),
            height: h.max(1),
        };
        log::info!(
            "raised desktop 附加: 父窗口 {:?} 客户区 {}×{},压在 DefView {:?} 之下, ex={:#x}",
            parent,
            host.width,
            host.height,
            defview.0,
            ex_final
        );
        if parent == progman {
            keep_workerw_under(child);
        }
        return host;
    }

    // ── 经典布局,与 Lively SetupDesktopLayer 相同:
    // 先 0x052C,再枚举顶层窗口,找到「直接子级是 SHELLDLL_DefView」的
    // 那个窗口,取它后面(z 序更低)、shell 属主的第一个 WorkerW。
    // 自己的 HWND 一律跳过:winit 的类名是 "Window Class",挂到 Progman
    // 之后会出现在子窗口列表里,不能把它当成壳层。
    // 找不到 WorkerW 就失败返回,不再挂 Progman 充数 —— 那一层没有
    // 图标 DefView,画面出不来,外层还会把这次当成成功。
    // 0x052C 走节流:reattach 只是补样式,不能再发,否则 shell 重排桌面。
    let shell_pid = pid_of(progman);
    let mut layer = locate_classic_layer(child, shell_pid);
    if layer.worker.is_invalid() && spawn_workerw_throttled(progman) {
        log::info!("[attach] 经典布局没有壁纸 WorkerW,已请求 shell 生成");
        std::thread::sleep(std::time::Duration::from_millis(300));
        layer = locate_classic_layer(child, shell_pid);
    }
    log_classic_candidates(child, shell_pid);
    if layer.worker.is_invalid() {
        log::warn!(
            "[attach] 未找到 shell 壁纸 WorkerW (DefView={:?} 宿主={:?} {}),不挂 Progman",
            layer.defview.0,
            layer.owner.0,
            if layer.owner.is_invalid() {
                String::new()
            } else {
                class_name(layer.owner)
            }
        );
        return WallpaperHost::invalid();
    }
    let parent = layer.worker;
    log::info!(
        "[attach] 经典布局 WorkerW {:?} (DefView {:?} 在 {:?} 之下)",
        parent.0,
        layer.defview.0,
        layer.owner.0
    );

    SetWindowLongPtrW(child, GWL_EXSTYLE, ex | WS_EX_TRANSPARENT.0 as isize);
    SetWindowLongPtrW(child, GWL_STYLE, style);
    if !reparent(child, parent) {
        log::warn!("[attach] 本轮挂 WorkerW/Progman 被拒,交由外层重试");
        return WallpaperHost::invalid();
    }
    let (px, py, w, h) = target_rect_in_parent(parent, bounds);
    if w > 0 && h > 0 {
        let insert_after = if we_compat_mode() {
            // WE 共存模式:在 WorkerW 内置顶以压过 WE 占位页(WorkerW 整体仍在图标层 DefView 之下)
            HWND_TOP
        } else {
            HWND_BOTTOM
        };
        let _ = SetWindowPos(
            child,
            Some(insert_after),
            px,
            py,
            w as i32,
            h as i32,
            SWP_FRAMECHANGED | SWP_NOACTIVATE,
        );
    }
    host = WallpaperHost {
        parent,
        child,
        width: w.max(1),
        height: h.max(1),
    };
    log::info!(
        "经典布局附加: parent={:?} ({}×{})",
        parent.0,
        host.width,
        host.height
    );
    host
}

/// 子窗口贴合指定显示器 bounds(缺省落到主屏),保持既有 z 序与分层样式
/// (运行期切换显示器 / 分辨率与拓扑轮询跟随用)。
/// 不传 `SWP_FRAMECHANGED`:避免 winit 收到框架变化后重写 EXSTYLE 清掉
/// `WS_EX_LAYERED` 导致 raised desktop 上画面隐身。
pub fn fill_parent(child: HWND, parent: HWND, bounds: Option<MonitorBounds>) -> (u32, u32) {
    unsafe {
        let (px, py, w, h) = target_rect_in_parent(parent, bounds);
        if w > 0 && h > 0 {
            let _ = SetWindowPos(
                child,
                None,
                px,
                py,
                w as i32,
                h as i32,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            let raised =
                (GetWindowLongPtrW(parent, GWL_EXSTYLE) & WS_EX_NOREDIRECTIONBITMAP) != 0;
            if raised {
                if (GetWindowLongPtrW(child, GWL_EXSTYLE) & WS_EX_LAYERED.0 as isize) == 0 {
                    ensure_layered(child);
                }
                keep_workerw_under(child);
            }
            let _ = InvalidateRect(Some(parent), None, true);
            log::info!(
                "[attach] 壁纸窗口定位: parent={:?} pos=({px},{py}) size={w}×{h} bounds={bounds:?}",
                parent.0
            );
        }
        (w, h)
    }
}

/// 通知父窗口(`Progman` / `WorkerW`)重绘暴露出的桌面区域(避免旧显示器残影)。
pub fn refresh_parent(parent: HWND) {
    unsafe {
        if !parent.is_invalid() && IsWindow(Some(parent)).as_bool() {
            let _ = InvalidateRect(Some(parent), None, true);
        }
    }
}

/// 还原并重绘 Windows 桌面静态壁纸(对应 Lively `RefreshDesktop`):
/// - raised desktop(`WS_EX_NOREDIRECTIONBITMAP`):仅重绘 `Progman` 与其子 `WorkerW`,
///   不发 `SPI_SETDESKWALLPAPER`,避免 shell 销毁子 `WorkerW`;
/// - 经典布局:调用 `SystemParametersInfoW(SPI_SETDESKWALLPAPER)` 通知 shell 重绘原壁纸。
pub fn refresh_desktop() {
    unsafe {
        let progman = find_progman();
        if !progman.is_invalid() && IsWindow(Some(progman)).as_bool() {
            let raised =
                (GetWindowLongPtrW(progman, GWL_EXSTYLE) & WS_EX_NOREDIRECTIONBITMAP) != 0;
            let _ = InvalidateRect(Some(progman), None, true);
            if raised || we_compat_mode() {
                let ww = shell_workerw_child(progman);
                if !ww.is_invalid() && IsWindow(Some(ww)).as_bool() {
                    let _ = InvalidateRect(Some(ww), None, true);
                }
                return;
            }
        }
        if we_compat_mode() {
            return;
        }
        let _ = SystemParametersInfoW(SPI_SETDESKWALLPAPER, 0, None, SPIF_UPDATEINIFILE);
    }
}

/// 修剪当前进程工作集(-1,-1 = 收缩到最小):把已释放内存的堆保留页
/// 还给 OS。加载完成(字体光栅/背景解码/皮肤解码等高水位瞬态已死)与
/// 渲染暂停(GPU 会话已拆)后调用,显示占用直降一两百 MB;代价是后续
/// 访问少量软缺页,恢复渲染时本就要重建会话,无感。
pub fn trim_working_set() {
    use windows::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};
    unsafe {
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

trait LogUnwrap {
    fn log_unwrap(self);
}
impl LogUnwrap for windows::core::Result<()> {
    fn log_unwrap(self) {
        if let Err(e) = self {
            log::warn!("SetLayeredWindowAttributes: {e}");
        }
    }
}

#[cfg(test)]
mod monitor_tests {
    use super::*;

    fn mon(device: &str, x: i32, y: i32, w: i32, h: i32, primary: bool) -> Monitor {
        Monitor {
            device: device.into(),
            model: device.into(),
            x,
            y,
            w,
            h,
            primary,
        }
    }

    #[test]
    fn default_none_picks_primary_monitor_not_virtual_span() {
        let mons = vec![
            mon(r"\\.\DISPLAY2", -1920, 0, 1920, 1080, false),
            mon(r"\\.\DISPLAY1", 0, 0, 2560, 1440, true),
        ];
        assert_eq!(
            pick_monitor_bounds(&mons, None, None),
            Some((0, 0, 2560, 1440)),
            "未指定显示器时必须落到主屏,不能返回 None 导致跨屏居中"
        );
    }

    #[test]
    fn device_name_picks_live_bounds_including_negative_origin() {
        let mons = vec![
            mon(r"\\.\DISPLAY2", -1920, 0, 1920, 1080, false),
            mon(r"\\.\DISPLAY1", 0, 0, 2560, 1440, true),
        ];
        assert_eq!(
            pick_monitor_bounds(&mons, Some(r"\\.\DISPLAY2"), Some((999, 999, 800, 600))),
            Some((-1920, 0, 1920, 1080)),
            "指定在线设备名时优先用实时 bounds"
        );
    }

    #[test]
    fn disconnected_device_falls_back_to_primary() {
        let mons = vec![
            mon(r"\\.\DISPLAY1", 0, 0, 2560, 1440, true),
        ];
        assert_eq!(
            pick_monitor_bounds(&mons, Some(r"\\.\DISPLAY3"), Some((2560, 0, 1920, 1080))),
            Some((0, 0, 2560, 1440)),
            "目标显示器已拔出时回落到主屏"
        );
    }

    #[test]
    fn explicit_fallback_without_device_is_respected() {
        let mons = vec![
            mon(r"\\.\DISPLAY2", 2560, 0, 1920, 1080, false),
            mon(r"\\.\DISPLAY1", 0, 0, 2560, 1440, true),
        ];
        assert_eq!(
            pick_monitor_bounds(&mons, None, Some((2560, 0, 1920, 1080))),
            Some((2560, 0, 1920, 1080)),
            "兼容只传 bounds 不传 device 的调用方"
        );
    }

    #[test]
    fn span_and_duplicate_modes_resolve_to_virtual_desktop() {
        let mons = vec![
            mon(r"\\.\DISPLAY2", -1920, 0, 1920, 1080, false),
            mon(r"\\.\DISPLAY1", 0, 0, 2560, 1440, true),
        ];
        assert_eq!(
            pick_monitor_bounds(&mons, Some(MONITOR_SPAN), Some((0, 0, 2560, 1440))),
            None,
            "跨屏模式必须返回 None 以铺满整个虚拟桌面"
        );
        assert_eq!(
            pick_monitor_bounds(&mons, Some(MONITOR_DUPLICATE), Some((0, 0, 2560, 1440))),
            None,
            "拷贝模式窗口必须铺满整个虚拟桌面"
        );
    }

    #[test]
    fn is_low_integrity_does_not_panic() {
        let _ = is_low_integrity();
    }
}
