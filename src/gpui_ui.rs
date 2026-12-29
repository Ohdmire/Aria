//! Aria 的 GPUI 前端(替代原 Tauri/WebView 设置窗口)。
//!
//! 结构:
//! - 曲库页:搜索 / 星级下限 / 排序 / 收藏夹 / SB 筛选 / 刷新 / 源切换,
//!   列表带封面,点击播放,右键加入播放列表;
//! - 设置页:全部会话参数(开关/步进/枚举/路径文本),改动即持久化并下发;
//! - 右侧播放列表:点击切歌、多选、右键菜单(难度/上移下移/移除);
//! - 底部播放条:上一首/暂停/下一首、±10s、进度、时长、音量;
//! - 托盘:见 `tray` 模块(独立线程 + 平台消息循环)。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::StatefulInteractiveElement;
// 自绘控件(滚动条)的过渡动画
use gpui::AnimationExt;
use serde_json::json;
use gpui::{
    div, px, rgb, rgba, Context, FocusHandle, KeyDownEvent, MouseButton, Render, Window,
    WindowOptions,
};

/// 应用数据目录(Windows `%APPDATA%\com.ohdmire.aria`,Linux XDG,
/// 与旧 Tauri app_data_dir、[`crate::logging`] 同口径)。
#[cfg(windows)]
pub fn data_dir() -> PathBuf {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("com.ohdmire.aria")
}

/// 应用数据目录(Linux XDG,与旧 Tauri app_data_dir 同口径)。
#[cfg(not(windows))]
pub fn data_dir() -> PathBuf {
    if let Some(x) = std::env::var_os("XDG_DATA_HOME") {
        return PathBuf::from(x).join("com.ohdmire.aria");
    }
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
        .join(".local")
        .join("share")
        .join("com.ohdmire.aria")
}

/// 持有常驻主应用实体,使其生命周期与窗口解耦(Linux 隐藏到托盘关闭窗口时不销毁 App)。
struct MainApp(gpui::Entity<App>);

impl gpui::Global for MainApp {}

static WINDOW: Mutex<Option<gpui::WindowHandle<App>>> = Mutex::new(None);
#[cfg(not(windows))]
static HIDING_WINDOWS: Mutex<Option<HashSet<gpui::WindowId>>> = Mutex::new(None);
#[cfg(not(windows))]
static WINDOW_OPENING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(not(windows))]
fn mark_window_hiding(id: gpui::WindowId) {
    if let Ok(mut guard) = HIDING_WINDOWS.lock() {
        guard.get_or_insert_with(HashSet::new).insert(id);
    }
}

#[cfg(not(windows))]
fn consume_hiding_window(set: &mut HashSet<gpui::WindowId>, id: gpui::WindowId) -> bool {
    set.remove(&id)
}

#[cfg(not(windows))]
fn take_window_hiding(id: gpui::WindowId) -> bool {
    HIDING_WINDOWS
        .lock()
        .ok()
        .and_then(|mut guard| guard.as_mut().map(|set| consume_hiding_window(set, id)))
        .unwrap_or(false)
}

/// 主窗口的 Win32 句柄:给原生文件对话框当 owner。没有 owner 时 Windows 上
/// 对话框可能弹在主窗口后面,看起来像"点了没反应"。
#[cfg(windows)]
static MAIN_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

/// 把一个裸 HWND 包成 `HasWindowHandle`/`HasDisplayHandle`,交给 rfd 当 owner。
#[cfg(windows)]
struct RawParent(std::num::NonZeroIsize);

#[cfg(windows)]
impl raw_window_handle::HasWindowHandle for RawParent {
    fn window_handle(
        &self,
    ) -> Result<raw_window_handle::WindowHandle<'_>, raw_window_handle::HandleError> {
        let h = raw_window_handle::Win32WindowHandle::new(self.0);
        Ok(unsafe {
            raw_window_handle::WindowHandle::borrow_raw(raw_window_handle::RawWindowHandle::Win32(h))
        })
    }
}

#[cfg(windows)]
impl raw_window_handle::HasDisplayHandle for RawParent {
    fn display_handle(
        &self,
    ) -> Result<raw_window_handle::DisplayHandle<'_>, raw_window_handle::HandleError> {
        Ok(unsafe {
            raw_window_handle::DisplayHandle::borrow_raw(raw_window_handle::RawDisplayHandle::Windows(
                raw_window_handle::WindowsDisplayHandle::new(),
            ))
        })
    }
}

/// 关闭主窗口的行为(由 settings.close_action 同步)。
static CLOSE_TO_MIN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static CLOSE_TO_TRAY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static CLOSE_TO_EXIT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);


static PICKED: Mutex<Vec<(Field, PathBuf)>> = Mutex::new(Vec::new());
static SHOW_REQUESTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static REPLACE_REQUESTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 策略:询问 / 最小化 / 退出。
fn sync_close_mode(s: &crate::settings::Settings) {
    CLOSE_TO_MIN.store(s.close_action.as_deref() == Some("min"), std::sync::atomic::Ordering::Relaxed);
    CLOSE_TO_TRAY.store(s.close_action.as_deref() == Some("tray"), std::sync::atomic::Ordering::Relaxed);
    CLOSE_TO_EXIT.store(s.close_action.as_deref() == Some("exit"), std::sync::atomic::Ordering::Relaxed);
}

/// 关闭按钮。询问直接改界面状态,不丢给轮询。
/// 窗口最小化/隐藏,或刚从那种状态回来时,不弹询问。
fn on_should_close(window: &mut gpui::Window, cx: &mut gpui::App, view: &gpui::Entity<App>) -> bool {
    if CLOSE_TO_TRAY.load(std::sync::atomic::Ordering::Relaxed) {
        #[cfg(windows)]
        {
            crate::win::block_ask();
            crate::win::hide_window(MAIN_HWND.load(std::sync::atomic::Ordering::Relaxed));
            let _ = view.update(cx, |this, cx| {
                this.prepare_for_tray_hide();
                cx.notify();
            });
            return false;
        }
        #[cfg(not(windows))]
        {
            let wid = window.window_handle().window_id();
            mark_window_hiding(wid);
            if let Ok(mut slot) = WINDOW.lock() {
                if slot.as_ref().is_some_and(|h| h.window_id() == wid) {
                    *slot = None;
                }
            }
            let _ = view.update(cx, |this, _| {
                this.prepare_for_tray_hide();
                this.persist();
            });
            return true;
        }
    }
    if CLOSE_TO_MIN.load(std::sync::atomic::Ordering::Relaxed) {
        #[cfg(windows)]
        crate::win::block_ask();
        let _ = view.update(cx, |this, cx| {
            this.close_ask = false;
            cx.notify();
        });
        window.minimize_window();
        return false;
    }
    if CLOSE_TO_EXIT.load(std::sync::atomic::Ordering::Relaxed) {
        // 退出前把窗口尺寸等最后一次改动落盘
        let _ = view.update(cx, |this, _| this.persist());
        return true;
    }
    // 只有关闭按钮按下(或 Alt+F4)才弹。显示窗口时补来的 WM_CLOSE 没有这个状态。
    #[cfg(windows)]
    let open_ask = crate::win::take_close_intent()
        && crate::win::main_window_shown(MAIN_HWND.load(std::sync::atomic::Ordering::Relaxed));
    #[cfg(not(windows))]
    let open_ask = true;
    if !open_ask {
        #[cfg(windows)]
        crate::win::block_ask();
        let _ = view.update(cx, |this, cx| {
            this.close_ask = false;
            cx.notify();
        });
        return false;
    }
    #[cfg(windows)]
    crate::win::set_ask_open(true);
    let _ = view.update(cx, |this, cx| {
        this.close_ask = true;
        this.close_remember = false;
        cx.notify();
    });
    false
}

static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

const GOLD: u32 = 0xe0c060;

/// 播放列表行高:虚拟列表测量、拖动换算、滚动定位统一用这个值。
const QUEUE_ROW_H: f32 = 84.0;
/// 曲库谱面行高(与 `lib_row_el` `.h(px(LIB_ROW_H))` 一致)。
const LIB_ROW_H: f32 = 84.0;
/// 曲库展开难度块尚未被 GPUI 测量时的默认估算高度。
const LIB_CHIPS_FALLBACK_H: f32 = 56.0;
/// 列表缩略图缓存上限(张):64px BGRA 约 16KB/张,512 张仅 ~8MB,大幅减少反复拖拽丢缓存。
const THUMB_CACHE_CAP: usize = 512;
/// 后台解码 LIFO 栈上限:只保留最近可见行请求,快速拖过几千行时自动淘汰陈旧中间帧。
const THUMB_QUEUE_CAP: usize = 48;
/// 后台封面解码线程数。
const THUMB_WORKERS: usize = 3;

#[derive(Clone, Copy)]
struct Palette {
    bg: u32,
    panel: u32,
    line: u32,
    line2: u32,
    text: u32,
    dim: u32,
    accent: u32,
    ctl: u32,
    ctl_hover: u32,
    input: u32,
    tint_play: u32,
    tint_preview: u32,
    thumb: u32,
    row_hover: u32,
    ok_bg: u32,
    ok_fg: u32,
    mod_bg: u32,
    mod_fg: u32,
    warn: u32,
    /// 危险操作(退出/清空/恢复默认)的按钮底色与悬停色。
    danger: u32,
    danger_hover: u32,
    toast_bg: u32,
    toast_fg: u32,
}

static PALETTE: Mutex<Palette> = Mutex::new(Palette {
    bg: 0x141418,
    panel: 0x1b1b20,
    line: 0x26262d,
    line2: 0x222228,
    text: 0xe6e6ea,
    dim: 0x8a8a94,
    accent: 0x30507a,
    ctl: 0x26262d,
    ctl_hover: 0x3a3f4a,
    input: 0x222228,
    tint_play: 0x252b36,
    tint_preview: 0x1e2530,
    thumb: 0x4a4a55,
    row_hover: 0x262b34,
    ok_bg: 0x21402a,
    ok_fg: 0x7fd49a,
    mod_bg: 0x2a3a2a,
    mod_fg: 0x9ad09a,
    warn: 0xf0a040,
    danger: 0xa83232,
    danger_hover: 0xc04040,
    toast_bg: 0x3a2a12,
    toast_fg: 0xf0c080,
});

fn pal() -> Palette {
    *PALETTE.lock().unwrap()
}

fn parse_hex_color(s: &str) -> Option<u32> {
    let t = s.trim().trim_start_matches('#');
    if t.len() != 6 {
        return None;
    }
    u32::from_str_radix(t, 16).ok()
}

/// 线性混色(0 = 全 a,1 = 全 b)。
fn blend(a: u32, b: u32, t: f32) -> u32 {
    let ch = |sh: u32| {
        let x = ((a >> sh) & 0xff) as f32;
        let y = ((b >> sh) & 0xff) as f32;
        (x + (y - x) * t).round() as u32
    };
    (ch(16) << 16) | (ch(8) << 8) | ch(0)
}

fn accent_color(accent: &str) -> u32 {
    if let Some(v) = parse_hex_color(accent) {
        return v;
    }
    match accent {
        "purple" => 0x5b3a86,
        "green" => 0x2f6f52,
        "pink" => 0x8a3a63,
        "orange" => 0x8a5a2a,
        _ => 0x30507a,
    }
}

fn apply_palette(dark: bool, accent: &str) {
    let accent = accent_color(accent);
    let p = if dark {
        Palette {
            bg: 0x141418,
            panel: 0x1b1b20,
            line: 0x26262d,
            line2: 0x222228,
            text: 0xe6e6ea,
            dim: 0x8a8a94,
            accent,
            ctl: 0x26262d,
            ctl_hover: blend(accent, 0x3a3f4a, 0.55),
            input: 0x222228,
            tint_play: 0x252b36,
            tint_preview: 0x1e2530,
            thumb: 0x4a4a55,
            row_hover: blend(accent, 0x1b1b20, 0.80),
            ok_bg: 0xd7f0df,
            ok_fg: 0x1f7a45,
            mod_bg: 0xdcefdc,
            mod_fg: 0x2f6b35,
            warn: 0xb06a10,
            danger: 0xa83232,
            danger_hover: 0xc04040,
            toast_bg: 0xfff2d8,
            toast_fg: 0x7a4a00,
        }
    } else {
        Palette {
            bg: 0xf4f4f7,
            panel: 0xffffff,
            line: 0xd2d2da,
            line2: 0xdedee6,
            text: 0x1f1f26,
            dim: 0x5e5e6a,
            accent,
            ctl: 0xe2e2ea,
            ctl_hover: blend(accent, 0xffffff, 0.72),
            input: 0xffffff,
            tint_play: 0xdbe7f7,
            tint_preview: 0xe9f0fa,
            thumb: 0xb4b4c0,
            row_hover: blend(accent, 0xffffff, 0.88),
            ok_bg: 0xd7f0df,
            ok_fg: 0x1f7a45,
            mod_bg: 0xdcefdc,
            mod_fg: 0x2f6b35,
            warn: 0xb06a10,
            danger: 0xa83232,
            danger_hover: 0xc04040,
            toast_bg: 0xfff2d8,
            toast_fg: 0x7a4a00,
        }
    };
    *PALETTE.lock().unwrap() = p;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Field {
    Search,
    LazerDir,
    StableDir,
    Ffmpeg,
    Ffprobe,
    TorusDir,
    Skin,
    /// 全局快捷键的四条组合键文本(Windows `RegisterHotKey`;其它平台只保存不注册)。
    HotkeyPrev,
    HotkeyToggle,
    HotkeyNext,
    HotkeyQuickDelete,
    NumVolume,
    NumBgm,
    NumHits,
    NumSpeed,
    NumStar,
    NumOffset,
    NumBg,
    NumCursor,
    NumStarMin,
    /// 批量导入对话框里的自定义星级(只改对话框草稿,不动全局设置)。
    NumBatchStar,
    /// 默认快速加入选项里的crate::t!("diff.closest_policy")数值(与全局自定义星级共用)。
    NumQuickStar,
    /// 曲目个性设置里的数值项(草稿,保存后才写入)。
    OvOffset,
    OvBg,
    /// 曲目个性设置里的指定回放文件选择。
    OvReplay,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum View {
    Queue,
    Library,
    Settings,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SortKey {
    Added,
    Title,
    Star,
    Artist,
    Creator,
    Size,
    CollectionOrder,
}

#[derive(Clone)]
struct Row {
    set_id: String,
    sha2: String,
    /// 显示用标题/艺术家(按「以 Unicode 显示」开关由下面四个字段挑选,过滤时重算)
    title: String,
    artist: String,
    /// 原名与 unicode 名都留着:搜索两个都匹配,切换显示也不用重读曲库
    title_raw: String,
    title_u: String,
    artist_raw: String,
    artist_u: String,
    star: f64,
    star_lo: f64,
    diffs: usize,
    /// 星级过滤后该谱面集剩余的难度数。
    diffs_in_range: usize,
    has_sb: bool,
    has_replay: bool,
    added: i64,
    creator: String,
    size: i64,
    status: i32,
}

#[derive(Clone)]
struct QueueTrack {
    set_id: String,
    sha2: Option<String>,
    /// 两套名字都存(romaji / unicode),显示时按「以 Unicode 显示」现挑
    title: String,
    title_u: String,
    artist: String,
    artist_u: String,
    length_ms: f64,
    mods: u32,
}

#[derive(Default)]
struct PlayStatus {
    t: f64,
    playing: bool,
    duration: f64,
    /// 子进程回报的有效播放速率(含 DT/HT mod × 用户倍速;未上报时为 0)。
    speed: f64,
    ended: bool,
    /// 子进程每次 Load 完成(loaded 事件)自增,用来判断新曲是否真的就绪。
    load_seq: u64,
    /// `loaded` 事件回报的实际起播时刻(秒)。
    loaded_start: f64,
    /// 合并后的 Kiai 高潮时间段 `(start_secs, end_secs)` (由 `loaded` 事件上报)。
    kiai_ranges: Vec<(f64, f64)>,
    /// 当前正在播放的玩家回放玩家名（None = Autoplay）。
    replay_player: Option<String>,
    /// 当前回放是否启用了自动优化。
    replay_fixed: bool,
    /// 当前回放是否为 osu!stable (classic) 判定规则。
    replay_classic: bool,
    /// 当前回放生效的 Mod 位（来自 `loaded` 事件的 `mods`）。
    replay_mods: u32,
    /// 原始回放 Miss 数。
    replay_orig_miss: u32,
    /// 优化后回放 Miss 数。
    replay_fixed_miss: u32,
    /// 原始回放 SliderBreak 数。
    replay_orig_sb: u32,
    /// 优化后回放 SliderBreak 数。
    replay_fixed_sb: u32,
}

struct Editor {
    field: Field,
    buf: String,
    /// 光标字节偏移(始终落在 UTF-8 字符边界上)。
    cursor: usize,
    /// 选区锚点字节偏移(`anchor == cursor` 表示无选区)。
    anchor: usize,
    /// 鼠标左键拖拽选区中。
    dragging: bool,
}

impl Editor {
    fn new(field: Field, buf: String) -> Self {
        let len = buf.len();
        Self {
            field,
            buf,
            cursor: len,
            anchor: len,
            dragging: false,
        }
    }

    fn snap_boundary(&self, pos: usize) -> usize {
        let mut p = pos.min(self.buf.len());
        while p > 0 && !self.buf.is_char_boundary(p) {
            p -= 1;
        }
        p
    }

    fn selection(&self) -> std::ops::Range<usize> {
        let a = self.snap_boundary(self.anchor);
        let b = self.snap_boundary(self.cursor);
        a.min(b)..a.max(b)
    }

    fn has_selection(&self) -> bool {
        self.anchor != self.cursor
    }

    fn selected_text(&self) -> &str {
        &self.buf[self.selection()]
    }

    fn select_all(&mut self) {
        self.anchor = 0;
        self.cursor = self.buf.len();
    }

    fn move_to(&mut self, pos: usize, extend: bool) {
        let p = self.snap_boundary(pos);
        self.cursor = p;
        if !extend {
            self.anchor = p;
        }
    }

    fn prev_char(&self, pos: usize) -> usize {
        let p = self.snap_boundary(pos);
        self.buf[..p]
            .char_indices()
            .next_back()
            .map(|(i, _)| i)
            .unwrap_or(0)
    }

    fn next_char(&self, pos: usize) -> usize {
        let p = self.snap_boundary(pos);
        self.buf[p..]
            .chars()
            .next()
            .map(|c| p + c.len_utf8())
            .unwrap_or(self.buf.len())
    }

    fn prev_word(&self, pos: usize) -> usize {
        let p = self.snap_boundary(pos);
        let mut it = self.buf[..p].char_indices().rev().peekable();
        while let Some(&(_, c)) = it.peek() {
            if !is_word_char(c) {
                it.next();
            } else {
                break;
            }
        }
        let mut out = 0;
        while let Some((i, c)) = it.next() {
            if is_word_char(c) {
                out = i;
            } else {
                break;
            }
        }
        out
    }

    fn next_word(&self, pos: usize) -> usize {
        let p = self.snap_boundary(pos);
        let mut it = self.buf[p..].char_indices().peekable();
        while let Some(&(_, c)) = it.peek() {
            if is_word_char(c) {
                it.next();
            } else {
                break;
            }
        }
        while let Some(&(i, c)) = it.peek() {
            if !is_word_char(c) {
                it.next();
            } else {
                return p + i;
            }
        }
        self.buf.len()
    }

    fn select_word_at(&mut self, pos: usize) {
        if self.buf.is_empty() {
            self.anchor = 0;
            self.cursor = 0;
            return;
        }
        let p = self.snap_boundary(pos);
        let target_char = self.buf[p..]
            .chars()
            .next()
            .or_else(|| self.buf[..p].chars().next_back());
        let Some(ch) = target_char else { return };
        let cls = char_class(ch);
        let mut start = p;
        for (i, c) in self.buf[..p].char_indices().rev() {
            if char_class(c) == cls {
                start = i;
            } else {
                break;
            }
        }
        let mut end = p;
        for (i, c) in self.buf[p..].char_indices() {
            if char_class(c) == cls {
                end = p + i + c.len_utf8();
            } else {
                break;
            }
        }
        self.anchor = start;
        self.cursor = end;
    }

    fn delete_selection(&mut self) -> bool {
        if !self.has_selection() {
            return false;
        }
        let r = self.selection();
        self.buf.drain(r.clone());
        self.cursor = r.start;
        self.anchor = r.start;
        true
    }

    fn insert_str(&mut self, text: &str) {
        self.delete_selection();
        let pos = self.snap_boundary(self.cursor);
        self.buf.insert_str(pos, text);
        let next = pos + text.len();
        self.cursor = next;
        self.anchor = next;
    }

    fn backspace(&mut self, word: bool) -> bool {
        if self.delete_selection() {
            return true;
        }
        if self.cursor == 0 {
            return false;
        }
        let prev = if word {
            self.prev_word(self.cursor)
        } else {
            self.prev_char(self.cursor)
        };
        self.buf.drain(prev..self.cursor);
        self.cursor = prev;
        self.anchor = prev;
        true
    }

    fn delete_forward(&mut self, word: bool) -> bool {
        if self.delete_selection() {
            return true;
        }
        if self.cursor >= self.buf.len() {
            return false;
        }
        let next = if word {
            self.next_word(self.cursor)
        } else {
            self.next_char(self.cursor)
        };
        self.buf.drain(self.cursor..next);
        self.anchor = self.cursor;
        true
    }

    fn clear(&mut self) -> bool {
        if self.buf.is_empty() {
            return false;
        }
        self.buf.clear();
        self.cursor = 0;
        self.anchor = 0;
        true
    }
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn char_class(c: char) -> u8 {
    if c.is_whitespace() {
        0
    } else if is_word_char(c) {
        1
    } else {
        2
    }
}

/// 文本框最近一次绘制的布局与 shaped line,供鼠标点击/拖拽命中字符偏移。
#[derive(Clone)]
struct TextFieldLayout {
    bounds: gpui::Bounds<gpui::Pixels>,
    line: Option<gpui::ShapedLine>,
    scroll_x: f32,
}

/// 文本框右键菜单状态。
#[derive(Clone, Copy)]
struct EditCtxMenu {
    field: Field,
    pos: (f32, f32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DropKind {
    Collection,
    Source,
    Sort,
    PlayMode,
    Theme,
    Accent,
    CloseAction,
    Skin,
    Monitor,
    AudioDevice,
    Upscale,
    UpscaleQuality,
    VideoHwaccel,
    QuickMods,
    Fps,
    Diff,
    RenderMode,
    QueueDiff,
    Speed,
    // 曲目个性设置里的三态项(跟随全局/开/关)
    OvStoryboard,
    OvHitsound,
    OvBeatmapHitsounds,
    OvGameplayHidden,
    OvReplayAutoFix,
    OvReplay,
}

struct LibBarDrag;
struct ListBarDrag;
struct StarMinDrag;
struct StarMaxDrag;
struct SeekDrag;
struct VolumeDrag;
/// 设置页滑杆的拖动载荷;kind 用于区分是哪一条滑杆(所有滑杆共用
/// 一个载荷类型,监听器里用 kind 过滤,避免同时改多个值)。
struct SettingDrag(&'static str);
/// 通用 ScrollHandle 滚动条(按 id 区分同一帧里的多条)。
struct ScrollBarDrag(&'static str);

#[derive(Clone, Copy, PartialEq, Eq)]
enum SliderKind {
    Seek,
    Volume,
    StarMin,
    StarMax,
}

/// 队列拖动时跟随光标的浮动预览卡片。
struct DragPreview {
    title: String,
    artist: String,
    cover: Option<Arc<gpui::RenderImage>>,
    /// 源队列行号(1 起),方便拖动时随时对照原位置。
    origin_num: usize,
}

impl Render for DragPreview {
    fn render(&mut self, _w: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let p = pal();
        // 外层保持与行同高(QUEUE_ROW_H),让 GPUI 的 cursor_offset.y 与原行精确对齐;
        // 内层卡片略收窄、略矮(68px),四周留出呼吸间隙,起拖瞬间即可清楚看到下方高亮的原位/插入槽。
        // 最左侧对齐 16px 的 "⠿" 把手,光标横向紧贴把手不跳变。
        div()
            .h(px(QUEUE_ROW_H))
            .flex()
            .items_center()
            .child(
                div()
                    .w(px(340.0))
                    .h(px(68.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .pr_3()
                    .rounded_lg()
                    .bg(rgb(p.panel))
                    .border_2()
                    .border_color(rgb(p.accent))
                    .opacity(0.92)
                    .child(
                        div()
                            .w(px(16.0))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_sm()
                            .text_color(rgb(p.accent))
                            .child("⠿"),
                    )
                    .child(
                        div()
                            .w(px(44.0))
                            .h(px(44.0))
                            .flex_none()
                            .rounded_md()
                            .overflow_hidden()
                            .child(match &self.cover {
                                Some(img) => gpui::img(gpui::ImageSource::Render(img.clone()))
                                    .w_full()
                                    .h_full()
                                    .object_fit(gpui::ObjectFit::Cover)
                                    .into_any_element(),
                                None => div().size_full().bg(rgb(p.line2)).into_any_element(),
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w(px(0.0))
                            .overflow_hidden()
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(rgb(p.text))
                                    .overflow_hidden()
                                    .child(self.title.clone()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(p.dim))
                                    .overflow_hidden()
                                    .child(self.artist.clone()),
                            ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .px(px(6.0))
                            .py(px(2.0))
                            .rounded_md()
                            .bg(gpui::rgba((p.accent << 8) | 0x33))
                            .text_xs()
                            .text_color(rgb(p.text))
                            .child(format!("#{}", self.origin_num)),
                    ),
            )
    }
}

/// xorshift64*:洗牌用,不需要密码学质量。
fn xorshift(state: &mut u64) -> u64 {
    *state ^= *state >> 12;
    *state ^= *state << 25;
    *state ^= *state >> 27;
    state.wrapping_mul(0x2545_F491_4F6C_DD1D)
}

/// Fisher-Yates 洗出 `0..n` 的排列;`avoid` 避免首项是它(轮末重洗时
/// 不要紧接着重播上一轮最后一首)。
fn shuffled_indices(rng: &mut u64, n: usize, avoid: Option<usize>) -> Vec<usize> {
    let mut order: Vec<usize> = (0..n).collect();
    for i in (1..n).rev() {
        let j = (xorshift(rng) as usize) % (i + 1);
        order.swap(i, j);
    }
    if n > 1 {
        if let Some(a) = avoid {
            if order[0] == a {
                order.swap(0, 1);
            }
        }
    }
    order
}

/// 快速删除当前播放列表曲目后,计算应切到的下一首下标(基于删除后的新列表 `0..old_len - 1`)。
/// 列表为空时返回 `None`。
fn quick_delete_next_index(
    mode: crate::playlist::PlayMode,
    old_len: usize,
    removed_pos: usize,
    rand_order: &mut Vec<usize>,
    rand_pos: &mut usize,
    rand_state: &mut u64,
) -> Option<usize> {
    if old_len == 0 || removed_pos >= old_len {
        return None;
    }
    let new_len = old_len - 1;
    if new_len == 0 {
        rand_order.clear();
        *rand_pos = 0;
        return None;
    }
    match mode {
        crate::playlist::PlayMode::ListOrder | crate::playlist::PlayMode::SingleLoop => {
            Some(if removed_pos < new_len { removed_pos } else { 0 })
        }
        crate::playlist::PlayMode::Random => Some((xorshift(rand_state) as usize) % new_len),
        crate::playlist::PlayMode::Shuffle => {
            if rand_order.len() == old_len {
                let old_rpos = rand_order.iter().position(|&x| x == removed_pos);
                rand_order.retain(|&x| x != removed_pos);
                for x in rand_order.iter_mut() {
                    if *x > removed_pos {
                        *x -= 1;
                    }
                }
                if let Some(rp) = old_rpos.filter(|&rp| rp < new_len) {
                    *rand_pos = rp;
                    return Some(rand_order[rp]);
                }
            }
            *rand_order = shuffled_indices(rand_state, new_len, None);
            *rand_pos = 0;
            Some(rand_order[0])
        }
    }
}

/// 固定行高虚拟列表的精确滚动像素:直接由 `logical_scroll_top` 换算,
/// 避免 GPUI `scroll_px_offset_for_scrollbar()` 将未测量项高度记为 0 导致滚动后严重偏移。
fn list_scrolled_px(item_ix: usize, offset_in_item: f32) -> f32 {
    (item_ix as f32 * QUEUE_ROW_H + offset_in_item).max(0.0)
}

/// 虚拟列表 `O(1)` 几何映射:已知固定行高(加至多 1 个变高特殊项,如曲库展开的难度块),
/// 在不触发 GPUI 预测量全部行(`O(N)`)的前提下,把逻辑索引与像素偏移精确互转,
/// 避免 `ListState::max_offset_for_scrollbar` 把未测量项记为 `0px` 导致无法一次拉到底。
#[derive(Clone, Copy, Debug)]
struct VirtualListGeom {
    item_count: usize,
    row_h: f32,
    special: Option<(usize, f32)>,
}

impl VirtualListGeom {
    fn valid_special(&self) -> Option<(usize, f32)> {
        self.special
            .filter(|(six, _)| *six < self.item_count)
            .map(|(six, sh)| (six, sh.max(0.0)))
    }

    fn total_height(&self) -> f32 {
        if self.item_count == 0 {
            return 0.0;
        }
        if let Some((_, sh)) = self.valid_special() {
            (self.item_count - 1) as f32 * self.row_h + sh
        } else {
            self.item_count as f32 * self.row_h
        }
    }

    fn max_scroll(&self, view_h: f32) -> f32 {
        (self.total_height() - view_h.max(0.0)).max(0.0)
    }

    fn offset_to_px(&self, item_ix: usize, offset_in_item: f32) -> f32 {
        if self.item_count == 0 {
            return 0.0;
        }
        if item_ix >= self.item_count {
            return self.total_height();
        }
        let base = match self.valid_special() {
            Some((six, sh)) if item_ix > six => (item_ix - 1) as f32 * self.row_h + sh,
            _ => item_ix as f32 * self.row_h,
        };
        (base + offset_in_item).max(0.0)
    }

    fn px_to_offset(&self, target_px: f32) -> (usize, f32) {
        if self.item_count == 0 {
            return (0, 0.0);
        }
        let y = target_px.clamp(0.0, self.total_height());
        if let Some((six, sh)) = self.valid_special() {
            let special_top = six as f32 * self.row_h;
            let special_bottom = special_top + sh;
            if y < special_top {
                let ix = ((y / self.row_h).floor() as usize).min(six.saturating_sub(1));
                (ix, (y - ix as f32 * self.row_h).max(0.0))
            } else if y < special_bottom || six + 1 >= self.item_count {
                (six, (y - special_top).clamp(0.0, sh))
            } else {
                let after_y = y - special_bottom;
                let rel_ix = (after_y / self.row_h).floor() as usize;
                let ix = (six + 1 + rel_ix).min(self.item_count - 1);
                let item_top = special_bottom + (ix - (six + 1)) as f32 * self.row_h;
                (ix, (y - item_top).clamp(0.0, self.row_h))
            }
        } else {
            let ix = ((y / self.row_h).floor() as usize).min(self.item_count - 1);
            let item_top = ix as f32 * self.row_h;
            (ix, (y - item_top).clamp(0.0, self.row_h))
        }
    }
}

/// 拖动虚拟列表滚动条时的 `O(1)` 跳转:直接映射到目标 `(item_ix, offset_in_item)` 并调用 `scroll_to`,
/// 贴底(`f >= 0.9999`)直接定位到 `item_count` 交由 GPUI `layout_items` 从最后一项向上补满视口。
fn seek_virtual_list(
    state: &gpui::ListState,
    geom: VirtualListGeom,
    track_top: f32,
    track_h: f32,
    pointer_y: f32,
) {
    let view: f32 = state.viewport_bounds().size.height.into();
    let max = geom.max_scroll(view);
    if view <= 0.5 || max <= 0.5 || geom.item_count == 0 {
        return;
    }
    let r = (view / (view + max)).clamp(0.08, 1.0);
    let thumb_h = track_h * r;
    let rel = (pointer_y - track_top - thumb_h / 2.0).clamp(0.0, (track_h - thumb_h).max(0.0));
    let f = if track_h - thumb_h > 0.0 {
        rel / (track_h - thumb_h)
    } else {
        0.0
    };
    if f >= 0.9999 {
        state.scroll_to(gpui::ListOffset {
            item_ix: geom.item_count,
            offset_in_item: px(0.0),
        });
    } else {
        let (item_ix, offset_in_item) = geom.px_to_offset(f * max);
        state.scroll_to(gpui::ListOffset {
            item_ix,
            offset_in_item: px(offset_in_item),
        });
    }
}

/// 拖动落点换算:以浮动预览卡片的**垂直中心**定位目标槽位(0 起,夹到 `[0, count-1]`)。
/// `grab_y` 是起拖时光标相对行顶的偏移;用 `pointer_y - grab_y + QUEUE_ROW_H * 0.5`
/// 代替裸指针 Y,无论抓在行顶、行中还是行底,卡片中心跨过相邻行边界即换位,消除偏移感。
fn drag_slot(pointer_y: f32, grab_y: f32, list_top: f32, scrolled: f32, count: usize) -> usize {
    if count == 0 {
        return 0;
    }
    let card_center_y = pointer_y - grab_y + QUEUE_ROW_H * 0.5;
    let slot = ((card_center_y - list_top + scrolled) / QUEUE_ROW_H).floor();
    slot.clamp(0.0, (count - 1) as f32) as usize
}

/// 拖动排序时队列第 `i` 行的目标纵向让位偏移(px):
/// - 向下拖(`src < target`):`(src, target]` 区间内各行上移一行(`-QUEUE_ROW_H`)
/// - 向上拖(`src > target`):`[target, src)` 区间内各行下移一行(`+QUEUE_ROW_H`)
/// - 其余行与被拖行本身保持 `0.0`。
fn drag_row_target_y(i: usize, src: usize, target: usize) -> f32 {
    if src < target && i > src && i <= target {
        -QUEUE_ROW_H
    } else if src > target && i >= target && i < src {
        QUEUE_ROW_H
    } else {
        0.0
    }
}

/// 帧率无关指数阻尼步进:返回 `(新值, 是否仍在运动)`。
fn damp_step(cur: f32, target: f32, alpha: f32) -> (f32, bool) {
    let diff = target - cur;
    if diff.abs() < 0.35 || alpha >= 1.0 {
        (target, false)
    } else {
        (cur + diff * alpha, true)
    }
}

/// 拖动靠近列表上下边缘时的自动滚动增量(px)。
fn drag_edge_scroll_delta(pointer_y: f32, list_top: f32, view_h: f32, dt: f32) -> f32 {
    const EDGE_ZONE: f32 = 44.0;
    if view_h <= EDGE_ZONE * 2.0 || dt <= 0.0 {
        return 0.0;
    }
    let dist_top = pointer_y - list_top;
    if dist_top < EDGE_ZONE {
        let f = ((EDGE_ZONE - dist_top.max(0.0)) / EDGE_ZONE).clamp(0.0, 1.0);
        return -(90.0 + 420.0 * f * f) * dt;
    }
    let dist_bot = (list_top + view_h) - pointer_y;
    if dist_bot < EDGE_ZONE {
        let f = ((EDGE_ZONE - dist_bot.max(0.0)) / EDGE_ZONE).clamp(0.0, 1.0);
        return (90.0 + 420.0 * f * f) * dt;
    }
    0.0
}

const MOD_CHOICES: [(&str, u32); 10] = [
    ("HD", crate::settings::VisualMods::MOD_HD),
    ("TC", crate::settings::VisualMods::MOD_TC),
    ("HR", 16),
    ("EZ", 2),
    ("DT", 64),
    ("HT", 256),
    ("NC", 512),
    ("FL", crate::settings::VisualMods::MOD_FL),
    ("BL", crate::settings::VisualMods::MOD_BL),
    ("NS", crate::settings::VisualMods::MOD_NS),
];

/// mods 位切换:同组互斥(HR↔EZ;DT/HT/NC 三选一;HD↔TC;FL↔BL),再点同一位取消。
/// legacy 位值与 osu! 一致:HD=8, HR=16, EZ=2, DT=64, HT=256, NC=512, FL=1024;
/// lazer 纯视觉扩展位:TC=1<<25, BL=1<<26, NS=1<<27。
fn toggle_mod(bits: u32, bit: u32) -> u32 {
    use crate::settings::VisualMods;
    if bits & bit != 0 {
        return bits & !bit;
    }
    let exclusive: u32 = match bit {
        16 => 2,                                  // HR 关 EZ
        2 => 16,                                  // EZ 关 HR
        64 => 256 | 512,                          // DT 关 HT/NC
        256 => 64 | 512,                          // HT 关 DT/NC
        512 => 64 | 256,                          // NC 关 DT/HT
        VisualMods::MOD_HD => VisualMods::MOD_TC, // HD 关 TC
        VisualMods::MOD_TC => VisualMods::MOD_HD, // TC 关 HD
        VisualMods::MOD_FL => VisualMods::MOD_BL, // FL 关 BL
        VisualMods::MOD_BL => VisualMods::MOD_FL, // BL 关 FL
        _ => 0,
    };
    (bits & !exclusive) | bit
}

/// 拖动时 GPUI 要求一个预览实体;滑块不需要可见 ghost。
struct DragGhost;

impl Render for DragGhost {
    fn render(&mut self, _w: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div().size(px(1.0))
    }
}

/// 亲一个谱面难度的解析结果(参照旧版 pathcache):曲库未就绪/集合被删时
/// 仍能直接开播。
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct PathEntry {
    path: String,
    manifest: Option<Vec<crate::ipc::VFile>>,
}

fn pathcache_file() -> PathBuf {
    data_dir().join("pathcache.json")
}

fn load_path_cache() -> HashMap<String, PathEntry> {
    std::fs::read_to_string(pathcache_file())
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn save_path_cache(cache: &HashMap<String, PathEntry>) {
    if let Ok(json) = serde_json::to_string(cache) {
        let _ = std::fs::write(pathcache_file(), json);
    }
}

struct LibPayload {
    lib: Arc<crate::lazer::LazerLibrary>,
    all_rows: Vec<Row>,
    collections: Vec<String>,
    cover_paths: HashMap<String, PathBuf>,
    skins: Vec<(String, Option<String>)>,
    status_line: String,
}

/// 「全部加入」批量导入时统一使用的难度策略(每个谱面集各自挑一档)。
#[derive(Clone, Copy, PartialEq)]
enum BatchDiff {
    Hardest,
    Easiest,
    Custom(f64),
}

struct ModsDialog {
    set_id: String,
    sha2: Option<String>,
    mods: u32,
    /// Some(i) = 编辑已有队列条目;None = 新加入。
    queue_index: Option<usize>,
    /// 多选批量改 mods 的目标下标。
    bulk: Option<Vec<usize>>,
    /// Some(n) = 「全部加入」的批量确认框(当前过滤命中 n 个谱面集)。
    batch: Option<usize>,
    /// 批量导入的难度策略(非批量对话框忽略)。
    batch_diff: BatchDiff,
    /// 批量导入/多选编辑时是否优先选用有本地回放的难度。
    prefer_replay: bool,
}

struct OverrideEdit {
    set_id: String,
    sha2: Option<String>,
    diff_name: Option<String>,
    ov: crate::settings::SetOverride,
}

struct App {
    view: View,
    settings: crate::settings::Settings,
    lib: Option<Arc<crate::lazer::LazerLibrary>>,
    all_rows: Vec<Row>,
    rows: Vec<Row>,
    cover_paths: HashMap<String, PathBuf>,
    collections: Vec<String>,
    // 过滤/排序
    search: String,
    /// 搜索去抖序号:连续输入/删除时只有最后一次会触发过滤排序。
    search_seq: u64,
    star_min: f64,
    star_max: f64,
    sort: SortKey,
    desc: bool,
    sb_only: bool,
    replay_only: bool,
    // 队列
    queue: Vec<QueueTrack>,
    pos: usize,
    /// 不重复随机:队列下标的一次性洗牌排列(整轮播完前不重复)。
    rand_order: Vec<usize>,
    /// 当前曲目在 `rand_order` 中的位置。
    rand_pos: usize,
    /// xorshift 随机状态(壁纸不需要密码学质量)。
    rand_state: u64,
    playing: bool,
    selected: HashSet<usize>,
    select_mode: bool,
    ctx: Option<usize>,
    ctx_pos: (f32, f32),
    ctx_multi: bool,
    sel_anchor: Option<usize>,
    // 子进程 / 状态
    child: Option<crate::ctl::ChildCtl>,
    status: Arc<Mutex<PlayStatus>>,
    // 文本编辑
    edit: Option<Editor>,
    edit_ctx: Option<EditCtxMenu>,
    text_layouts: std::rc::Rc<std::cell::RefCell<HashMap<Field, TextFieldLayout>>>,
    focus: HashMap<Field, FocusHandle>,
    // 反馈
    toast: Option<(String, Instant)>,
    about: bool,
    overrides: Option<OverrideEdit>,
    mods_dialog: Option<ModsDialog>,
    clear_confirm: bool,
    /// 清空全部个性设置的确认框。
    ov_clear_confirm: bool,
    /// 恢复默认设置的确认框。
    reset_confirm: bool,
    /// 曲库中展开难度的谱面集。
    expanded: Option<String>,
    /// 正在拖动的队列下标(源)。
    dragging: Option<usize>,
    /// 拖动让位预览的目标下标(落点)。
    drag_over: Option<usize>,
    /// 起拖时光标相对行顶的纵向偏移(px),用于把落点锚在预览卡片中心。
    drag_grab_y: f32,
    /// 拖动中最近一次指针窗口 Y(供边缘自动滚动与滚轮时同步重算目标槽位)。
    drag_pointer_y: Option<f32>,
    /// 预览插入槽当前的内容纵向坐标(px),阻尼平滑追随 `drag_over * QUEUE_ROW_H`。
    drag_slot_y: f32,
    /// 队列各行当前平滑让位偏移(px);取消拖动时平滑回弹归零。
    drag_row_offsets: HashMap<usize, f32>,
    /// 上一帧拖动动画时间戳。
    drag_anim_at: Option<Instant>,
    last_size: (f32, f32),
    /// 「重置窗口大小」按下后留给下一帧处理(按钮回调里拿不到 Window)。
    reset_window_pending: bool,
    /// 窗口尺寸落盘去抖序号:连续拖拽时只有最后一次变化会写文件。
    window_size_seq: u64,
    settings_rev: u64,
    settings_rev_seen: std::cell::Cell<u64>,
    seek_guard: std::time::Instant,
    star_popup: bool,
    star_draft: (f64, f64),
    close_ask: bool,
    quick_opts: bool,
    edit_armed: bool,
    last_settings_off: f32,
    prog_ms: f64,
    prog_at: std::time::Instant,
    /// 刚下发 Load、还没收到新曲目状态:此间忽略旧曲目的进度回报。
    awaiting_start: bool,
    /// play() 下发 Load 时记下的 load_seq(子进程 loaded 事件后变化)。
    load_seq_seen: u64,
    close_remember: bool,

    menu_list: gpui::ListState,
    menu_scroll: gpui::ScrollHandle,
    queue_list: gpui::ListState,
    settings_list: gpui::ListState,
    settings_scroll: gpui::ScrollHandle,
    /// 关于页「感谢名单」的滚动位置(限高滚动区)。
    about_thanks_scroll: gpui::ScrollHandle,
    /// 曲库还没加载完时的待播请求 `(set_id, sha2, mods, from_queue)`。
    pending_play: Option<(String, Option<String>, u32, bool)>,
    /// 最近一次成功下发到壁纸子进程的曲目 `(set_id, sha2, mods)`(重启壁纸进程时恢复用)。
    playing_track: Option<(String, Option<String>, u32)>,
    /// 当前播放是否由播放列表发起(曲库双击/难度 chip 点播为 false)。
    playing_from_queue: bool,
    path_cache: HashMap<String, PathEntry>,
    status_line: String,
    monitors: Vec<(String, String)>,
    audio_devs: Vec<(String, String)>,
    skins: Vec<(String, Option<String>)>,
    /// 左上角 Aria logo(与旧 Web UI 的 ui/icon.png 为同一张 128×128 图)。
    logo: Arc<gpui::Image>,
    hero: HashMap<String, Option<Arc<gpui::Image>>>,
    hero_order: std::collections::VecDeque<String>,
    thumb_loader: ThumbLoader,
    lib_loading: Arc<Mutex<Option<LibPayload>>>,
    set_idx: HashMap<String, usize>,
    loading: bool,
    /// 右侧信息卡预览(单击行临时查看,不影响播放/队列)。
    preview: Option<(String, Option<String>)>,
    /// 上一次通知 UI 的播放状态(秒/播放中/时长),用于节流重绘。
    last_ui: (u64, bool, u64),
    /// 当前展开的下拉菜单。
    open_menu: Option<DropKind>,
    lib_scroll: gpui::UniformListScrollHandle,
    lib_list: gpui::ListState,
    queue_scroll: gpui::UniformListScrollHandle,
    /// 展开的谱面集在 `rows` 里的下标(虚拟列表用它把 ix 映射成"行/难度块"),
    /// 只在 rows 或 expanded 变化时更新,不逐帧算。
    expanded_row: Option<usize>,
    /// 最近一次测得的曲库展开难度块高度(px),供 `lib_list_geom` 做精确滚动条映射。
    lib_chips_h: std::cell::Cell<f32>,
    /// 当前鼠标悬停在哪条自绘滚动条上(同一时刻只可能有一条),驱动宽度/配色动画。
    sb_hover: std::cell::Cell<Option<&'static str>>,
    /// 拖动中指针滑出滚动条时先"粘住"高亮,松手后再清。
    sb_sticky: std::cell::Cell<Option<&'static str>>,
    /// 自动检测到的路径(注册表 / storage.ini / PATH),只在变化时重新采集。
    probe_lazer_root: Option<std::path::PathBuf>,
    probe_stable_root: Option<std::path::PathBuf>,
    probe_lazer_ok: bool,
    probe_stable_ok: bool,
    probe_realm: Option<std::path::PathBuf>,
    probe_ffmpeg: Option<std::path::PathBuf>,
    probe_ffprobe: Option<std::path::PathBuf>,
    #[cfg(target_os = "linux")]
    kde_restored_manually: bool,
    probe_torus_ok: bool,
    probe_torus_err: Option<String>,
}

/// 播放条上的传输图标:纯路径绘制,不依赖字体字形,也不是 emoji。
#[derive(Clone, Copy, PartialEq, Eq)]
enum TransportIcon {
    Prev,
    Play,
    Pause,
    Next,
}

/// 在给定方框里画出图标(16×16 栅格,按实际 bounds 缩放)。
fn transport_icon_path(
    kind: TransportIcon,
    b: gpui::Bounds<gpui::Pixels>,
) -> Option<gpui::Path> {
    let s = f32::from(b.size.width) / 16.0;
    let p = |x: f32, y: f32| {
        gpui::point(b.origin.x + gpui::px(x * s), b.origin.y + gpui::px(y * s))
    };
    let mut pb = gpui::PathBuilder::fill();
    match kind {
        TransportIcon::Play => {
            pb.add_polygon(&[p(4.5, 2.0), p(13.0, 8.0), p(4.5, 14.0)], true);
        }
        TransportIcon::Pause => {
            pb.add_polygon(&[p(4.0, 2.0), p(6.5, 2.0), p(6.5, 14.0), p(4.0, 14.0)], true);
            pb.add_polygon(&[p(9.5, 2.0), p(12.0, 2.0), p(12.0, 14.0), p(9.5, 14.0)], true);
        }
        TransportIcon::Prev => {
            // 竖条 + 左向三角
            pb.add_polygon(&[p(2.5, 2.0), p(4.5, 2.0), p(4.5, 14.0), p(2.5, 14.0)], true);
            pb.add_polygon(&[p(13.5, 2.0), p(5.5, 8.0), p(13.5, 14.0)], true);
        }
        TransportIcon::Next => {
            // 右向三角 + 竖条
            pb.add_polygon(&[p(2.5, 2.0), p(10.5, 8.0), p(2.5, 14.0)], true);
            pb.add_polygon(&[p(11.5, 2.0), p(13.5, 2.0), p(13.5, 14.0), p(11.5, 14.0)], true);
        }
    }
    pb.build().ok()
}

/// 把一次按键事件翻译成快捷键文本(`Ctrl+Alt+Right` / `F8` / `MediaNext`)。
///
/// 只按修饰键(Ctrl / Alt / Shift / Win)时返回 `None` —— 捕获模式要等主键。
/// 键名统一走 [`crate::hotkeys`] 解析器认识的写法,主键缺失时用字符本身兜底。
fn hotkey_chord_text(ks: &gpui::Keystroke) -> Option<String> {
    let key = ks.key.as_str();
    // 修饰键本身不构成组合
    if matches!(
        key,
        "control" | "ctrl" | "alt" | "shift" | "platform" | "function" | "fn" | "win" | "super" | "meta" | "cmd"
    ) {
        return None;
    }
    let named = match key {
        "up" => "Up",
        "down" => "Down",
        "left" => "Left",
        "right" => "Right",
        "space" => "Space",
        "enter" | "return" => "Enter",
        "tab" => "Tab",
        "escape" | "esc" => "Escape",
        "backspace" => "Backspace",
        "delete" | "del" => "Delete",
        "insert" | "ins" => "Insert",
        "home" => "Home",
        "end" => "End",
        "pageup" => "PageUp",
        "pagedown" => "PageDown",
        "pause" => "Pause",
        "printscreen" => "PrintScreen",
        "capslock" => "CapsLock",
        "numlock" => "NumLock",
        "scrolllock" => "ScrollLock",
        "mediaplaypause" | "playpause" => "MediaPlayPause",
        "medianext" | "nexttrack" => "MediaNext",
        "mediaprev" | "prevtrack" => "MediaPrev",
        "mediastop" | "stop" => "MediaStop",
        "minus" => "Minus",
        "equal" => "Plus",
        "comma" => "Comma",
        "period" => "Period",
        "slash" => "Slash",
        "backslash" => "Backslash",
        "semicolon" => "Semicolon",
        "quote" => "Quote",
        "backtick" | "backquote" => "Backquote",
        "leftbracket" => "BracketLeft",
        "rightbracket" => "BracketRight",
        // 字母 / 数字 / f1–f24 / numpad:键名本身就够解析器识别
        _ => {
            if let Some(c) = ks.key_char.as_deref().filter(|c| c.chars().count() == 1) {
                // 符号键用字符本身(解析器认 - = , . / \ ; ' ` [ ])
                return finish_chord(ks, &c.to_uppercase());
            }
            return finish_chord(ks, &key.to_uppercase());
        }
    };
    finish_chord(ks, named)
}

/// 拼上修饰键前缀。
fn finish_chord(ks: &gpui::Keystroke, base: &str) -> Option<String> {
    let mut text = String::new();
    if ks.modifiers.control {
        text.push_str("Ctrl+");
    }
    if ks.modifiers.alt {
        text.push_str("Alt+");
    }
    if ks.modifiers.shift {
        text.push_str("Shift+");
    }
    if ks.modifiers.platform {
        text.push_str("Win+");
    }
    text.push_str(base);
    Some(text)
}

/// 滚动偏移(gpui 里是**负值**:顶部 0、底部 -max)→ 滑块位置比例 0..1。
///
/// 单独拎出来是因为这个符号很容易搞反:直接拿 `offset` 当正值算,比例恒为 0,
/// 滑块就永远贴在顶端("滚动条不滚动"的元凶)。
fn scroll_frac(offset_y: f32, max: f32) -> f32 {
    if max <= 0.0 {
        0.0
    } else {
        ((-offset_y) / max).clamp(0.0, 1.0)
    }
}

/// 两个 `0xRRGGBB` 之间线性插值(自绘控件的过渡配色用)。
fn lerp_rgb(a: u32, b: u32, t: f32) -> u32 {
    let t = t.clamp(0.0, 1.0);
    let ch = |shift: u32| {
        let x = ((a >> shift) & 0xff) as f32;
        let y = ((b >> shift) & 0xff) as f32;
        ((x + (y - x) * t).round() as u32 & 0xff) << shift
    };
    ch(16) | ch(8) | ch(0)
}

fn monitor_choices() -> Vec<(String, String)> {
    crate::win::list_monitors()
        .into_iter()
        .map(|m| {
            let suffix = if m.primary {
                crate::t!("fmt.monitor_suffix")
            } else {
                ""
            };
            (
                crate::tf!("fmt.monitor", model = m.model, w = m.w, h = m.h, suffix = suffix),
                m.device,
            )
        })
        .collect()
}

impl App {
    fn new(cx: &mut Context<Self>) -> Self {
        let dir = data_dir();
        let s = crate::settings::load_from(&dir);
        crate::i18n::set_current(&s.language);
        apply_palette(s.theme_mode != "light", &s.accent);
        // 随机播放种子:时间纳秒 ^ 进程 id,避免每次启动洗牌序列相同
        let rand_seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9_7F4A_7C15)
            ^ (std::process::id() as u64).rotate_left(32);
        let sb_only = s.sb_only;
        let mut focus = HashMap::new();
        for f in [
            Field::Search,
            Field::LazerDir,
            Field::StableDir,
            Field::Ffmpeg,
            Field::Ffprobe,
            Field::TorusDir,
            Field::Skin,
            // 快捷键的四行也要有焦点句柄,否则点进去收不到按键(录不进去)
            Field::HotkeyPrev,
            Field::HotkeyToggle,
            Field::HotkeyNext,
            Field::HotkeyQuickDelete,
            Field::NumVolume,
            Field::NumBgm,
            Field::NumHits,
            Field::NumSpeed,
            Field::NumStar,
            Field::NumOffset,
            Field::NumBg,
            Field::NumCursor,
            Field::NumStarMin,
            Field::NumBatchStar,
            Field::NumQuickStar,
            Field::OvOffset,
            Field::OvBg,
        ] {
            focus.insert(f, cx.focus_handle());
        }

        let mut app = Self {
            view: View::Queue,
            star_min: s.star_min,
            star_max: s.star_max.unwrap_or(0.0),
            settings: s,
            lib: None,
            all_rows: Vec::new(),
            rows: Vec::new(),
            cover_paths: HashMap::new(),
            collections: Vec::new(),
            search: String::new(),
            search_seq: 0,
            sort: SortKey::Added,
            desc: true,
            sb_only,
            replay_only: false,
            queue: Vec::new(),
            pos: 0,
            rand_order: Vec::new(),
            rand_pos: 0,
            rand_state: rand_seed | 1,
            playing: false,
            selected: HashSet::new(),
            select_mode: false,
            ctx: None,
            ctx_pos: (0.0, 0.0),
            ctx_multi: false,
            sel_anchor: None,
            child: None,
            status: Arc::new(Mutex::new(PlayStatus::default())),
            edit: None,
            edit_ctx: None,
            text_layouts: std::rc::Rc::new(std::cell::RefCell::new(HashMap::new())),
            focus,
            toast: None,
            about: false,
            overrides: None,
            mods_dialog: None,
            clear_confirm: false,
            ov_clear_confirm: false,
            reset_confirm: false,
            expanded: None,
            dragging: None,
            drag_over: None,
            drag_grab_y: QUEUE_ROW_H * 0.5,
            drag_pointer_y: None,
            drag_slot_y: 0.0,
            drag_row_offsets: HashMap::new(),
            drag_anim_at: None,
            last_size: (0.0, 0.0),
            reset_window_pending: false,
            window_size_seq: 0,
            settings_rev: 0,
            settings_rev_seen: std::cell::Cell::new(0),
            seek_guard: std::time::Instant::now(),
            star_popup: false,
            star_draft: (0.0, 0.0),
            close_ask: false,
            quick_opts: false,
            edit_armed: false,
            last_settings_off: 0.0,
            prog_ms: 0.0,
            prog_at: std::time::Instant::now(),
            awaiting_start: false,
            load_seq_seen: 0,
            close_remember: false,
            #[cfg(target_os = "linux")]
            kde_restored_manually: false,

            menu_list: gpui::ListState::new(0, gpui::ListAlignment::Top, px(100.0)),
            menu_scroll: gpui::ScrollHandle::new(),
            queue_list: gpui::ListState::new(0, gpui::ListAlignment::Top, px(168.0)),
            settings_list: gpui::ListState::new(1, gpui::ListAlignment::Top, px(200.0)),
            settings_scroll: gpui::ScrollHandle::new(),
            about_thanks_scroll: gpui::ScrollHandle::new(),
            pending_play: None,
            playing_track: None,
            playing_from_queue: false,
            path_cache: load_path_cache(),
            status_line: String::new(),
            monitors: monitor_choices(),
            audio_devs: crate::audio::output_devices(),
            skins: vec![(crate::t!("settings.skin_argon").to_string(), None)],
            logo: Arc::new(gpui::Image::from_bytes(
                gpui::ImageFormat::Png,
                include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/icons/128x128.png")).to_vec(),
            )),
            hero: HashMap::new(),
            hero_order: std::collections::VecDeque::new(),
            thumb_loader: ThumbLoader::new(),
            lib_loading: Arc::new(Mutex::new(None)),
            set_idx: HashMap::new(),
            loading: false,
            preview: None,
            last_ui: (u64::MAX, false, u64::MAX),
            open_menu: None,
            lib_scroll: gpui::UniformListScrollHandle::default(),
            lib_list: gpui::ListState::new(0, gpui::ListAlignment::Top, px(168.0)),
            queue_scroll: gpui::UniformListScrollHandle::default(),
            expanded_row: None,
            lib_chips_h: std::cell::Cell::new(LIB_CHIPS_FALLBACK_H),
            sb_hover: std::cell::Cell::new(None),
            sb_sticky: std::cell::Cell::new(None),
            probe_lazer_root: None,
            probe_stable_root: None,
            probe_lazer_ok: false,
            probe_stable_ok: false,
            probe_realm: None,
            probe_ffmpeg: None,
            probe_ffprobe: None,
            probe_torus_ok: true,
            probe_torus_err: None,
        };
        app.refresh_probes();
        sync_close_mode(&app.settings);
        // 全局快捷键:按已保存的组合注册(默认关闭 = 空表;幂等)
        crate::hotkeys::start(&app.settings);
        app.spawn_library_load();
        app.load_queue();
        // 队列为空时默认落在曲库,避免一进来只看到空列表
        if app.queue.is_empty() {
            app.view = View::Library;
        } else if app.settings.play_on_start {
            let i = app.settings.playlist_pos.min(app.queue.len() - 1);
            app.play_index(i);
        }
        app.persist();

        app
    }

    fn load_queue(&mut self) {
        self.queue = self
            .settings
            .playlist
            .iter()
            .map(|t| QueueTrack {
                set_id: t.set_id.clone(),
                sha2: t.sha2.clone(),
                title: if t.title.is_empty() { t.set_id.clone() } else { t.title.clone() },
                title_u: t.title_u.clone(),
                artist: t.artist.clone(),
                artist_u: t.artist_u.clone(),
                length_ms: t.length_ms,
                mods: t.mods,
            })
            .collect();
        self.pos = self.settings.playlist_pos.min(self.queue.len().saturating_sub(1));
    }

    /// 后台解析曲库(不阻塞 UI):结果在 poll 里应用。
    fn spawn_library_load(&mut self) {
        // 曲库源/目录可能刚变过:顺手重新采集自动检测路径(不逐帧做)
        self.refresh_probes();
        self.loading = true;
        self.status_line = crate::t!("library.loading_ellipsis").to_string();
        let source = self.settings.source.clone();
        let lazer_dir = self.settings.lazer_dir.clone();
        let stable_dir = self.settings.stable_dir.clone();
        let unicode = self.settings.display_unicode;
        let slot = self.lib_loading.clone();
        std::thread::spawn(move || {
            let _ = crate::lazer::set_custom_data_dir(lazer_dir.as_deref().map(Path::new));
            let _ = crate::stable::set_custom_stable_dir(stable_dir.as_deref().map(Path::new));
            let lib = if source == "stable" {
                crate::stable::stable_root().map(|root| crate::stable::library(&root))
            } else {
                crate::lazer::realm_path().map(|p| crate::lazer::parse(&p))
            };
            let payload = match lib {
                Some(Ok(lib)) => {
                    let lib = Arc::new(lib);
                    let root = crate::lazer::data_root();
                    let mut all = Vec::with_capacity(lib.sets.len());
                    let mut cover_paths = HashMap::new();
                    for set in lib.sets.iter() {
                        let star =
                            set.beatmaps.iter().map(|b| b.star_rating).fold(0.0, f64::max);
                        let star_lo = set
                            .beatmaps
                            .iter()
                            .map(|b| b.star_rating)
                            .filter(|v| *v > 0.0)
                            .fold(f64::INFINITY, f64::min);
                        let sha2 = set
                            .beatmaps
                            .iter()
                            .max_by(|a, b| a.star_rating.total_cmp(&b.star_rating))
                            .map(|b| b.sha2.clone())
                            .unwrap_or_default();
                        if let Some(p) = cover_path(set, root.as_deref()) {
                            cover_paths.insert(set.id.clone(), p);
                        }
                        let has_replay = set.beatmaps.iter().any(|b| {
                            let key = if set.root.is_none() {
                                b.sha2.to_ascii_lowercase()
                            } else {
                                b.md5.to_ascii_lowercase()
                            };
                            lib.replays.contains_key(&key)
                        });
                        all.push(Row {
                            set_id: set.id.clone(),
                            sha2,
                            title: pick_text(&set.title, &set.title_unicode, unicode),
                            artist: pick_text(&set.artist, &set.artist_unicode, unicode),
                            title_raw: set.title.clone(),
                            title_u: set.title_unicode.clone(),
                            artist_raw: set.artist.clone(),
                            artist_u: set.artist_unicode.clone(),
                            star,
                            star_lo: if star_lo.is_finite() { star_lo } else { star },
                            diffs: set.beatmaps.len(),
                            diffs_in_range: set.beatmaps.len(),
                            has_sb: set.sb_video,
                            has_replay,
                            added: set.date_added_ms,
                            creator: set.creator.clone(),
                            size: set.files.iter().map(|f| f.size as i64).sum(),
                            status: set.status,
                        });
                    }
                    let collections =
                        lib.collections.iter().map(|c| c.name.clone()).collect::<Vec<_>>();
                    let mut skins = vec![(crate::t!("settings.skin_argon").to_string(), None)];
                    for sk in &lib.skins {
                        let label = if sk.creator.is_empty() {
                            sk.name.clone()
                        } else {
                            format!("{} ({})", sk.name, sk.creator)
                        };
                        skins.push((label, Some(format!("realm:skin:{}", sk.id))));
                    }
                    if let Some(root) = crate::stable::stable_root() {
                        if let Ok(rd) = std::fs::read_dir(root.join("Skins")) {
                            for e in rd.flatten() {
                                if e.path().is_dir() {
                                    let name = e.file_name().to_string_lossy().into_owned();
                                    skins.push((
                                        name,
                                        Some(e.path().to_string_lossy().into_owned()),
                                    ));
                                }
                            }
                        }
                    }
                    LibPayload {
                        status_line: crate::tf!("fmt.library_count", n = all.len()),
                        lib,
                        all_rows: all,
                        collections,
                        cover_paths,
                        skins,
                    }
                }
                Some(Err(e)) => LibPayload {
                    lib: Arc::new(crate::lazer::LazerLibrary::default()),
                    all_rows: Vec::new(),
                    collections: Vec::new(),
                    cover_paths: HashMap::new(),
                    skins: vec![(crate::t!("settings.skin_argon").to_string(), None)],
                    status_line: crate::tf!("fmt.library_failed", err = e),
                },
                None => LibPayload {
                    lib: Arc::new(crate::lazer::LazerLibrary::default()),
                    all_rows: Vec::new(),
                    collections: Vec::new(),
                    cover_paths: HashMap::new(),
                    skins: vec![(crate::t!("settings.skin_argon").to_string(), None)],
                    status_line: crate::t!("library.no_data").to_string(),
                },
            };
            *slot.lock().unwrap() = Some(payload);
        });
    }

    /// 缩略图异步按需生成(64px `RenderImage`),渲染线程仅 `O(1)` 查缓存或入栈,零卡顿。
    fn thumb_of(&self, set_id: &str) -> Option<Arc<gpui::RenderImage>> {
        self.thumb_loader
            .get_or_request(set_id, self.cover_paths.get(set_id).map(PathBuf::as_path))
            .0
    }

    /// 在具备 `Window` 的列表渲染回调中查缩略图:未命中并新入栈时主动请求下一帧以尽快显示。
    fn thumb_of_in(&self, window: &mut Window, set_id: &str) -> Option<Arc<gpui::RenderImage>> {
        let (img, queued) = self
            .thumb_loader
            .get_or_request(set_id, self.cover_paths.get(set_id).map(PathBuf::as_path));
        if queued {
            window.request_animation_frame();
        }
        img
    }

    fn apply_filter(&mut self) {
        // 任何直接触发的过滤都作废尚在等待的搜索去抖定时器
        self.search_seq = self.search_seq.wrapping_add(1);
        let q = self.search.to_lowercase();
        let coll_md5: Option<HashSet<String>> = self.settings.collection.as_ref().and_then(|name| {
            let lib = self.lib.as_ref()?;
            lib.collections.iter().find(|c| &c.name == name).map(|c| c.md5s.iter().cloned().collect())
        });
        let mut rows: Vec<Row> = self
            .all_rows
            .iter()
            .filter(|r| {
                // 搜索:原名和 unicode 名**都**参与匹配(不是只搜当前显示的那个)
                if !q.is_empty()
                    && !r.title_raw.to_lowercase().contains(&q)
                    && !r.title_u.to_lowercase().contains(&q)
                    && !r.artist_raw.to_lowercase().contains(&q)
                    && !r.artist_u.to_lowercase().contains(&q)
                {
                    return false;
                }
                if r.star < self.star_min {
                    return false;
                }
                if self.star_max > 0.0 && r.star > self.star_max {
                    return false;
                }
                if self.sb_only && !r.has_sb {
                    return false;
                }
                if self.replay_only && !r.has_replay {
                    return false;
                }
                if let Some(md5s) = &coll_md5 {
                    let Some(lib) = &self.lib else { return false };
                    let Some(set) = lib.sets.iter().find(|s| s.id == r.set_id) else {
                        return false;
                    };
                    if !set.beatmaps.iter().any(|b| md5s.contains(&b.md5)) {
                        return false;
                    }
                }
                true
            })
            .cloned()
            .collect();
        // 显示名按「以 Unicode 显示」开关现挑:切换开关只重算这一步,不用重读曲库
        let unicode = self.settings.display_unicode;
        for r in rows.iter_mut() {
            r.title = pick_text(&r.title_raw, &r.title_u, unicode);
            r.artist = pick_text(&r.artist_raw, &r.artist_u, unicode);
        }
        // 星级过滤后每个谱面集剩余多少难度
        if self.star_min > 0.0 || self.star_max > 0.0 {
            if let Some(lib) = &self.lib {
                for r in rows.iter_mut() {
                    if let Some(set) = self.set_idx.get(&r.set_id).and_then(|i| lib.sets.get(*i)) {
                        r.diffs_in_range = set
                            .beatmaps
                            .iter()
                            .filter(|b| {
                                b.star_rating >= self.star_min
                                    && (self.star_max <= 0.0 || b.star_rating <= self.star_max)
                            })
                            .count();
                    }
                }
            }
        }
        match self.sort {
            SortKey::Added => rows.sort_by_key(|r| r.added),
            SortKey::Title => rows.sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase())),
            SortKey::Star => rows.sort_by(|a, b| a.star.total_cmp(&b.star)),
            SortKey::Artist => rows.sort_by(|a, b| a.artist.to_lowercase().cmp(&b.artist.to_lowercase())),
            SortKey::Creator => rows.sort_by(|a, b| a.creator.to_lowercase().cmp(&b.creator.to_lowercase())),
            SortKey::Size => rows.sort_by_key(|r| r.size),
            SortKey::CollectionOrder => {
                let order: HashMap<String, usize> = self
                    .settings
                    .collection
                    .as_ref()
                    .and_then(|name| self.lib.as_ref()?.collections.iter().find(|c| &c.name == name))
                    .map(|c| {
                        let idx: HashMap<&str, usize> =
                            c.md5s.iter().enumerate().map(|(i, m)| (m.as_str(), i)).collect();
                        self.all_rows
                            .iter()
                            .filter_map(|r| {
                                let set = self.lib.as_ref()?.sets.iter().find(|s| s.id == r.set_id)?;
                                let best = set
                                    .beatmaps
                                    .iter()
                                    .filter_map(|b| idx.get(b.md5.as_str()).copied())
                                    .min()?;
                                Some((r.set_id.clone(), best))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                rows.sort_by_key(|r| order.get(&r.set_id).copied().unwrap_or(usize::MAX));
            }
        }
        if self.desc {
            rows.reverse();
        }
        self.rows = rows;
        // 行集合变了:同步"展开的谱面集在第几行"(虚拟列表用它做算术映射)
        self.expanded_row = self
            .expanded
            .as_ref()
            .and_then(|id| self.rows.iter().position(|r| &r.set_id == id));
    }

    // ---- 播放 ----

    fn spawn_if_needed(&mut self) {
        let dead = self.child.as_mut().map(|c| !c.alive()).unwrap_or(true);
        if dead {
            self.child = spawn_wallpaper(self.status.clone());
            // 新进程的默认渲染模式是 AutoPause,必须把保存的设置补上
            if self.child.is_some() {
                self.send_child_settings();
            }
        }
    }

    fn resolve_path(&self, set_id: &str, sha2: &str) -> Option<(String, Option<Vec<crate::ipc::VFile>>)> {
        let lib = self.lib.as_ref()?;
        let set = lib.sets.iter().find(|s| s.id == set_id)?;
        match &set.root {
            Some(root) => Some((format!("{root}/{sha2}"), None)),
            None => {
                let root = crate::lazer::data_root()?;
                let osu = crate::lazer::beatmap_blob(&root, sha2);
                let files = set
                    .files
                    .iter()
                    .map(|f| crate::ipc::VFile {
                        name: f.filename.clone(),
                        path: root
                            .join("files")
                            .join(crate::lazer::blob_relative_path(&f.hash))
                            .to_string_lossy()
                            .into_owned(),
                    })
                    .collect();
                Some((osu.to_string_lossy().into_owned(), Some(files)))
            }
        }
    }

    fn play(&mut self, set_id: &str, sha2: Option<&str>, mods: u32) {
        self.play_at(set_id, sha2, mods, 0.0, self.settings.start_from_preview, false);
    }

    fn play_at(
        &mut self,
        set_id: &str,
        sha2: Option<&str>,
        mods: u32,
        start_ms: f32,
        start_from_preview: bool,
        from_queue: bool,
    ) {
        let start_ms = start_ms.max(0.0);
        // 曲库还没解析完:若该难度已有路径缓存则直接开播,否则挂起等曲库
        let cached_explicit = sha2
            .filter(|s| !s.is_empty())
            .map(|s| format!("{set_id}/{s}"))
            .and_then(|k| self.path_cache.get(&k).cloned())
            .filter(|e| Path::new(&e.path).is_file());
        if self.lib.is_none() && cached_explicit.is_none() {
            self.pending_play = Some((
                set_id.to_string(),
                sha2.map(|s| s.to_string()),
                mods,
                from_queue,
            ));
            self.toast(crate::t!("library.then_play"));
            return;
        }
        // 难度策略:显式难度优先,否则按设置(最难 / 最容易 / 指定星级 + 优先回放 + mods 匹配)
        let chosen: String = match sha2 {
            Some(s) if !s.is_empty() => s.to_string(),
            _ => self.policy_pick_with_mods(set_id, mods).unwrap_or_default(),
        };
        let key = format!("{set_id}/{chosen}");
        let cached = self
            .path_cache
            .get(&key)
            .filter(|e| Path::new(&e.path).is_file())
            .cloned();
        let (path, manifest) = match cached {
            Some(e) => (e.path, e.manifest),
            None => {
                let Some((path, manifest)) = self.resolve_path(set_id, &chosen) else {
                    self.toast(crate::t!("toast.missing_file"));
                    return;
                };
                if !Path::new(&path).is_file() {
                    self.toast(crate::t!("toast.file_missing"));
                    return;
                }
                self.path_cache.insert(
                    key.clone(),
                    PathEntry { path: path.clone(), manifest: manifest.clone() },
                );
                save_path_cache(&self.path_cache);
                (path, manifest)
            }
        };
        // 谱面集个性设置覆盖全局
        let eff = self.settings.effective_for(set_id);
        self.spawn_if_needed();
        let Some(child) = &self.child else {
            self.toast(crate::t!("toast.wallpaper_failed"));
            return;
        };
        // 开始播放 = 退出预览:右侧信息卡要跟着新歌走,不能停在之前预览的那首
        self.preview = None;
        let skin = self.resolve_skin();
        let monitor = self.monitor_bounds();
        let replay_paths = self.pick_replay_paths(set_id, &chosen, mods);
        let cmd = serde_json::json!({
            "cmd": "load", "path": path,
            "speed": self.settings.speed,
            "start": start_ms,
            "start_from_preview": start_from_preview,
            "manifest": manifest,
            "storyboard": eff.storyboard,
            "video": eff.storyboard,
            "mods": mods,
            "skin": skin,
            "force_colours": self.settings.force_skin_colours,
            "hidden": self.settings.visual_mods.hidden,
            "traceable": self.settings.visual_mods.traceable,
            "flashlight": self.settings.visual_mods.flashlight,
            "blinds": self.settings.visual_mods.blinds,
            "no_scope": self.settings.visual_mods.no_scope,
            "fail": self.settings.fail,
            "loop_playback": self.settings.play_mode == crate::playlist::PlayMode::SingleLoop,
            "beatmap_hitsounds": eff.beatmap_hitsounds,
            "upscale": self.settings.upscale,
            "upscale_quality": self.settings.upscale_quality,
            "monitor": monitor,
            "monitor_device": self.settings.monitor,
            "replay_paths": replay_paths,
            "replay_auto_fix": eff.replay_auto_fix,
            "replay_follow_mods": self.settings.replay_follow_mods,
        });
        let sent = child.send_raw(&cmd.to_string()).is_ok();
        if sent {
            #[cfg(target_os = "linux")]
            if self.kde_restored_manually
                && crate::kde::wants_wallpaper(&self.settings.render_mode, self.settings.debug_window)
            {
                self.kde_restored_manually = false;
                crate::kde::sync_wallpaper_async(true);
            }
            self.playing = true;
            self.playing_from_queue = from_queue;
            self.playing_track = Some((
                set_id.to_string(),
                (!chosen.is_empty()).then_some(chosen.clone()),
                mods,
            ));
            // 同步本地进度锚点到起播点,避免切歌或重启子进程瞬间显示旧进度。
            let start_secs = start_ms as f64 / 1000.0;
            self.prog_ms = start_secs;
            self.prog_at = std::time::Instant::now();
            self.seek_guard = std::time::Instant::now();
            // 新曲状态到达前,忽略旧曲每秒回报的 t_ms,否则进度条会
            // 先跳回上一首的位置再归零。用子进程的 loaded 事件作为
            // "真的就绪"信号:Load 处理中它会先报 0,不能据此放行。
            self.awaiting_start = true;
            if let Ok(mut st) = self.status.lock() {
                self.load_seq_seen = st.load_seq;
                st.t = start_secs;
                st.loaded_start = start_secs;
                st.kiai_ranges.clear();
                st.replay_player = None;
                st.replay_fixed = false;
                st.replay_classic = false;
                st.replay_mods = 0;
                st.replay_orig_miss = 0;
                st.replay_fixed_miss = 0;
                st.replay_orig_sb = 0;
                st.replay_fixed_sb = 0;
            }
            self.current_title(set_id, Some(&chosen));
        }
        if sent {
            if let Some(child) = &self.child {
                for c in [
                    json!({"cmd": "set_bg_opacity", "v": eff.bg_opacity}),
                    json!({"cmd": "set_offset", "ms": eff.audio_offset_ms}),
                    json!({"cmd": "set_hits_volume", "v": eff.hits_volume}),
                    json!({"cmd": "set_gameplay_hidden", "on": eff.gameplay_hidden}),
                ] {
                    let _ = child.send_raw(&c.to_string());
                }
            }
        } else {
            self.toast(crate::t!("toast.load_failed"));
        }
    }

    /// 从本地曲库索引与个性设置中挑选回放候选列表：
    /// 指定回放（存在优先） -> 其他本地回放 -> 空列表（Autoplay）。
    fn pick_replay_paths(&self, set_id: &str, sha2: &str, requested_mods: u32) -> Vec<String> {
        let pinned = self
            .settings
            .set_overrides
            .get(set_id)
            .and_then(|ov| ov.replay_for(sha2));
        if pinned.is_none() && !self.settings.play_replay {
            return Vec::new();
        }
        let all_locals: Vec<crate::lazer::LocalReplay> = self
            .lib
            .as_ref()
            .and_then(|lib| {
                let set = self.set_idx.get(set_id).and_then(|i| lib.sets.get(*i))?;
                let bm = set.beatmaps.iter().find(|b| b.sha2 == sha2)?;
                let key = if set.root.is_none() {
                    bm.sha2.to_ascii_lowercase()
                } else {
                    bm.md5.to_ascii_lowercase()
                };
                lib.replays.get(&key).cloned()
            })
            .unwrap_or_default();
        let local_candidates = order_local_replay_paths(
            &all_locals,
            requested_mods,
            self.settings.replay_follow_mods,
        );
        crate::settings::resolve_replay_candidates(
            pinned,
            self.settings.play_replay,
            &local_candidates,
        )
    }

    /// 切换回放相关设置后，若当前有曲目在播/暂停，则在当前进度无缝重载。
    fn reload_current_track_inplace(&mut self) {
        let Some((set_id, sha2, mods)) = self.playing_track.clone() else {
            return;
        };
        let was_playing = self.playing;
        let was_from_queue = self.playing_from_queue;
        let (dur, eff_speed) = self.status_dur_and_speed();
        let cur_secs = interp_progress_secs(
            self.prog_ms,
            self.prog_at,
            std::time::Instant::now(),
            self.playing,
            self.awaiting_start,
            eff_speed,
            dur,
        );
        let start_ms = if dur > 0.0 && cur_secs >= dur - 0.5 {
            0.0
        } else {
            (cur_secs * 1000.0) as f32
        };
        self.play_at(
            &set_id,
            sha2.as_deref(),
            mods,
            start_ms,
            start_ms == 0.0 && self.settings.start_from_preview,
            was_from_queue,
        );
        if !was_playing {
            self.playing = false;
            self.send(json!({"cmd": "pause"}));
        }
    }

    /// 皮肤身份值 → 可下发的目录(realm 皮肤按需挂载到缓存目录)。
    fn resolve_skin(&self) -> Option<String> {
        let stored = self.settings.skin.as_deref()?;
        if let Some(id) = stored.strip_prefix("realm:skin:") {
            let root = crate::lazer::data_root()?;
            let lib = self.lib.as_ref()?;
            let skin = lib.skins.iter().find(|s| s.id == id)?;
            let cache = data_dir().join("skin-cache");
            return crate::lazer::mount_skin(&root, skin, &cache)
                .ok()
                .map(|p| p.to_string_lossy().into_owned());
        }
        Path::new(stored).is_dir().then(|| stored.to_string())
    }

    /// 目标显示器 bounds((x, y, w, h));跨屏/拷贝返回 None(由子进程铺满虚拟桌面);
    /// 未指定或设备已拔出时落到主屏。
    fn monitor_bounds(&self) -> Option<(i32, i32, u32, u32)> {
        let dev = self.settings.monitor.as_deref();
        if crate::win::is_span_mode(dev) || crate::win::is_duplicate_mode(dev) {
            return None;
        }
        let mons = crate::win::list_monitors();
        let chosen = dev
            .and_then(|d| mons.iter().find(|m| m.device == d))
            .or_else(|| mons.iter().find(|m| m.primary))
            .or_else(|| mons.first())?;
        (chosen.w > 0 && chosen.h > 0).then_some((chosen.x, chosen.y, chosen.w as u32, chosen.h as u32))
    }

    /// 实时下发目标显示器到渲染子进程(不中断当前播放)。
    fn send_monitor(&mut self) {
        let monitor = self.monitor_bounds();
        self.send(json!({
            "cmd": "set_monitor",
            "device": self.settings.monitor,
            "monitor": monitor,
        }));
    }

    /// 记住"实际在放的那首"(谱面集 + 难度),播放条据此显示,不受曲库预览影响。
    fn current_title(&mut self, set_id: &str, sha2: Option<&str>) {
        if self.all_rows.iter().any(|r| r.set_id == set_id) {
            self.settings.lazer_set = Some(set_id.to_string());
            if let Some(s) = sha2.filter(|s| !s.is_empty()) {
                // 顺手记下难度名:曲库还没加载完的那几秒,播放条不至于把 sha2 当名字
                let name = self
                    .lib
                    .as_ref()
                    .and_then(|l| self.set_idx.get(set_id).and_then(|i| l.sets.get(*i)))
                    .and_then(|set| set.beatmaps.iter().find(|b| b.sha2 == s))
                    .map(|b| b.name.clone());
                self.settings.lazer_sha2 = Some(s.to_string());
                if name.is_some() {
                    self.settings.lazer_diff = name;
                }
            }
            self.persist();
        }
    }

    fn play_index(&mut self, i: usize) {
        let Some(t) = self.queue.get(i).cloned() else { return };
        // 没锁定难度时按策略选一个并写回,保证"实际播什么就是什么"
        let sha = t.sha2.clone().or_else(|| self.policy_pick_with_mods(&t.set_id, t.mods));
        if let (Some(sha), Some(entry)) = (sha.clone(), self.queue.get_mut(i)) {
            entry.sha2 = Some(sha);
            self.save_queue();
        }
        self.pos = i;
        self.settings.playlist_pos = i;
        self.persist();
        self.play_at(&t.set_id, sha.as_deref(), t.mods, 0.0, self.settings.start_from_preview, true);
    }

    /// 判断某谱面难度是否有可用回放（本地索引回放，或已启用的个性设置里指定的有效回放文件）。
    fn beatmap_has_replay(
        &self,
        set: &crate::lazer::LazerSet,
        bm: &crate::lazer::LazerBeatmap,
    ) -> bool {
        if let Some(lib) = &self.lib {
            let key = if set.root.is_none() {
                bm.sha2.to_ascii_lowercase()
            } else {
                bm.md5.to_ascii_lowercase()
            };
            if lib.replays.get(&key).is_some_and(|list| !list.is_empty()) {
                return true;
            }
        }
        if let Some(ov) = self.settings.set_overrides.get(&set.id) {
            if ov.enabled {
                if let Some(p) = ov
                    .replay_by_diff
                    .get(&bm.sha2)
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                {
                    if Path::new(p).is_file() {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// 判断某谱面难度在当前 `requested_mods` 下的回放匹配梯队：
    /// - `3`：存在指定有效回放文件，或本地存在匹配 `requested_mods` 玩法 Mod 的回放（或 `requested_mods` 无玩法 Mod 且有本地回放）；
    /// - `2`：曲目带变速 Mod（DT/NC/HT）时，存在原速（1×）且 HR/EZ 一致的回放；
    /// - `1`：存在其他本地回放，可通过去/加 Mod 合成目标玩法 Mod；
    /// - `0`：无可用回放。
    fn beatmap_replay_tier(
        &self,
        set: &crate::lazer::LazerSet,
        bm: &crate::lazer::LazerBeatmap,
        requested_mods: u32,
    ) -> u8 {
        if let Some(ov) = self.settings.set_overrides.get(&set.id) {
            if ov.enabled {
                if let Some(p) = ov
                    .replay_by_diff
                    .get(&bm.sha2)
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                {
                    if Path::new(p).is_file() {
                        return 3;
                    }
                }
            }
        }
        let Some(lib) = &self.lib else {
            return 0;
        };
        let key = if set.root.is_none() {
            bm.sha2.to_ascii_lowercase()
        } else {
            bm.md5.to_ascii_lowercase()
        };
        let Some(list) = lib.replays.get(&key) else {
            return 0;
        };
        if list.is_empty() {
            return 0;
        }
        let req = crate::settings::normalize_legacy_mods(requested_mods);
        let follow = self.settings.replay_follow_mods;
        if list
            .iter()
            .any(|r| replay_matches_gameplay_mods(r.mods, req, follow))
        {
            3
        } else if list
            .iter()
            .any(|r| replay_is_speed_fallback(r.mods, req))
        {
            2
        } else {
            1
        }
    }

    /// 按指定策略、优先回放开关与目标 Mods 从谱面集里挑一档难度。
    fn pick_with_policy_for_mods(
        &self,
        set_id: &str,
        policy: crate::playlist::PickPolicy,
        prefer_replay: bool,
        requested_mods: u32,
    ) -> Option<String> {
        let set = self
            .lib
            .as_ref()
            .and_then(|l| self.set_idx.get(set_id).and_then(|i| l.sets.get(*i)))?;
        if set.beatmaps.is_empty() {
            return None;
        }
        let picked = if prefer_replay {
            crate::playlist::pick_diff_by_tier(set, policy, |b| {
                self.beatmap_replay_tier(set, b, requested_mods)
            })
        } else {
            crate::playlist::pick_diff(set, policy)
        };
        Some(picked.sha2.clone())
    }

    /// 按指定策略与“优先有回放”开关从谱面集里挑一档难度。
    fn pick_with_policy_ex(
        &self,
        set_id: &str,
        policy: crate::playlist::PickPolicy,
        prefer_replay: bool,
    ) -> Option<String> {
        self.pick_with_policy_for_mods(set_id, policy, prefer_replay, 0)
    }

    /// 按指定策略从谱面集里挑一档难度(canonical: 全局策略见 `policy_pick`)。
    fn pick_with_policy(&self, set_id: &str, policy: crate::playlist::PickPolicy) -> Option<String> {
        self.pick_with_policy_ex(set_id, policy, self.settings.prefer_replay_diff)
    }

    /// 批量/多选弹窗的初始难度策略:沿用全局难度设置。
    fn default_batch_diff(&self) -> BatchDiff {
        match self.settings.target_star {
            None => BatchDiff::Hardest,
            Some(t) if t < 0.0 => BatchDiff::Easiest,
            Some(t) => BatchDiff::Custom(t.clamp(0.5, 12.0)),
        }
    }

    fn policy_pick_with_mods(&self, set_id: &str, requested_mods: u32) -> Option<String> {
        let policy = crate::playlist::policy_of(self.settings.target_star);
        self.pick_with_policy_for_mods(
            set_id,
            policy,
            self.settings.prefer_replay_diff,
            requested_mods,
        )
    }

    fn policy_pick(&self, set_id: &str) -> Option<String> {
        self.policy_pick_with_mods(set_id, 0)
    }

    fn toggle_pause(&mut self) {
        // 还没加载任何曲目:直接播放队列当前项(播放列表为空时提示)
        let loaded = {
            let st = self.status.lock().unwrap();
            st.duration > 0.0
        };
        if !loaded {
            if self.queue.is_empty() {
                self.toast(crate::t!("queue.empty_hint"));
                return;
            }
            let i = self.pos.min(self.queue.len() - 1);
            self.play_index(i);
            return;
        }
        if self.child.is_none() {
            self.spawn_if_needed();
        }
        let Some(child) = &self.child else { return };
        let cmd = if self.playing { "pause" } else { "resume" };
        if child.send_raw(&format!("{{\"cmd\":\"{cmd}\"}}")).is_ok() {
            let now = std::time::Instant::now();
            if self.playing {
                // 暂停瞬间把已插值的显示位置固化下来,避免进度条回退到上次状态上报点
                let (dur, eff_speed) = self.status_dur_and_speed();
                self.prog_ms = interp_progress_secs(
                    self.prog_ms,
                    self.prog_at,
                    now,
                    true,
                    self.awaiting_start,
                    eff_speed,
                    dur,
                );
                self.prog_at = now;
                self.playing = false;
            } else {
                // 恢复瞬间重置插值起点:否则 `prog_at.elapsed()` 会把整段暂停耗时
                // 一次性加到进度条上,等下次子进程回报状态时再弹回来
                self.prog_at = now;
                self.playing = true;
            }
            // 同步覆盖共享状态中的 playing,避免在子进程回推新 status 前被旧值拍回
            if let Ok(mut st) = self.status.lock() {
                st.playing = self.playing;
            }
        }
    }

    fn status_dur_and_speed(&self) -> (f64, f64) {
        let st = self.status.lock().unwrap();
        let dur = if st.duration > 0.0 {
            st.duration
        } else {
            self.queue.get(self.pos).map(|q| q.length_ms / 1000.0).unwrap_or(0.0)
        };
        let eff_speed = if st.speed > 0.0 {
            st.speed
        } else {
            f64::from(self.settings.speed).max(0.25)
        };
        (dur, eff_speed)
    }

    fn step(&mut self, delta: isize) {
        if self.queue.is_empty() {
            return;
        }
        match self.settings.play_mode {
            crate::playlist::PlayMode::Random => {
                self.step_pure_random();
                return;
            }
            crate::playlist::PlayMode::Shuffle => {
                self.step_shuffle(delta);
                return;
            }
            _ => {}
        }
        let n = self.queue.len() as isize;
        let next = (self.pos as isize + delta).rem_euclid(n) as usize;
        self.play_index(next);
    }

    /// 用当前 RNG 状态洗出 `0..n` 的排列;`avoid` 避免首项是它 ——
    /// 一轮播完重洗时不要紧接着重播上一轮最后一首。
    fn shuffled_indices(&mut self, n: usize, avoid: Option<usize>) -> Vec<usize> {
        shuffled_indices(&mut self.rand_state, n, avoid)
    }

    /// 纯随机:每次随机挑一首,只避开正在播的那首(可能短期重复)。
    fn step_pure_random(&mut self) {
        let n = self.queue.len();
        if n == 0 {
            return;
        }
        if n == 1 {
            self.play_index(0);
            return;
        }
        let cur = self.pos.min(n - 1);
        // 在其余 n-1 首里均匀挑一首,天然避开当前曲
        let mut idx = (xorshift(&mut self.rand_state) as usize) % (n - 1);
        if idx >= cur {
            idx += 1;
        }
        self.play_index(idx);
    }

    /// 不重复随机的前进/后退:沿一次性洗好的排列走,整轮播完前不重复;
    /// 走完一轮重洗(首项避开刚播完的那首)。队列增删或手动点播后会按
    /// 当前曲目重新定位游标,不会因为换了歌就从头开始。
    fn step_shuffle(&mut self, delta: isize) {
        let n = self.queue.len();
        if n == 0 {
            return;
        }
        if self.pos >= n {
            self.pos = n - 1;
        }
        // 队列长度变了 = 旧排列失效,重洗
        if self.rand_order.len() != n {
            self.rand_order = self.shuffled_indices(n, None);
            self.rand_pos = 0;
        }
        // 游标跟着当前曲目(可能刚被手动点播/删除)
        self.rand_pos = self
            .rand_order
            .iter()
            .position(|&x| x == self.pos)
            .unwrap_or(0);
        if delta >= 0 {
            self.rand_pos += 1;
            if self.rand_pos >= n {
                self.rand_order = self.shuffled_indices(n, Some(self.pos));
                self.rand_pos = 0;
            }
        } else {
            self.rand_pos = if self.rand_pos == 0 { n - 1 } else { self.rand_pos - 1 };
        }
        let idx = self.rand_order[self.rand_pos];
        self.play_index(idx);
    }

    /// 按比例(0..=1)跳转:先把本地进度锚点挪到目标(点击/拖动立即生效,
    /// 不等子进程下一次状态上报),再把 seek 发给壁纸进程。返回是否真的
    /// 发出了跳转(时长未知时为 false)。
    fn seek_to_frac(&mut self, frac: f32) -> bool {
        let dur = {
            let st = self.status.lock().unwrap();
            if st.duration > 0.0 {
                st.duration
            } else {
                self.queue.get(self.pos).map(|q| q.length_ms / 1000.0).unwrap_or(0.0)
            }
        };
        if dur <= 0.0 {
            return false;
        }
        let target = dur * f64::from(frac.clamp(0.0, 1.0));
        self.prog_ms = target;
        self.prog_at = std::time::Instant::now();
        self.seek_guard = std::time::Instant::now();
        self.awaiting_start = false;
        self.send(json!({"cmd": "seek", "ms": (target * 1000.0) as f32}));
        true
    }

    fn seek_rel(&mut self, secs: f64) {
        let t = {
            let st = self.status.lock().unwrap();
            (st.t + secs).max(0.0)
        };
        self.send(json!({"cmd": "seek", "ms": (t * 1000.0) as f32}));
    }

    // ---- 队列操作 ----

    fn persist(&mut self) {
        self.settings_rev = self.settings_rev.wrapping_add(1);
        crate::settings::save_to(&data_dir(), &self.settings);
        apply_palette(self.settings.theme_mode != "light", &self.settings.accent);
        sync_close_mode(&self.settings);
    }

    /// 切换界面语言:立刻重画文案,并重做依赖语言的显示器名 / 状态行 / 托盘菜单。
    fn apply_language(&mut self, code: &str, cx: &mut Context<Self>) {
        self.settings.language = code.to_string();
        crate::i18n::set_current(code);
        self.monitors = monitor_choices();
        if let Some(first) = self.skins.first_mut() {
            if first.1.is_none() {
                first.0 = crate::t!("settings.skin_argon").to_string();
            }
        }
        if self.loading {
            self.status_line = crate::t!("library.loading_ellipsis").to_string();
        } else if self.lib.is_some() {
            self.status_line = crate::tf!("fmt.library_count", n = self.all_rows.len());
        }
        self.persist();
        crate::tray::refresh(cx);
    }

    /// 窗口尺寸变化后延迟落盘:拖拽缩放时每帧都在变,别每一帧都写文件。
    /// 序号自增,只有"最后一次变化"的定时器会真正保存。
    fn queue_window_size_save(&mut self, cx: &mut Context<Self>) {
        self.window_size_seq = self.window_size_seq.wrapping_add(1);
        let seq = self.window_size_seq;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(600))
                .await;
            let _ = this.update(cx, |this, _| {
                if this.window_size_seq == seq {
                    this.persist();
                }
            });
        })
        .detach();
    }

    /// 恢复默认设置:保留播放列表 / 个性设置 / 上次播放记录等用户数据,
    /// 其余回到默认值,并把能实时生效的播放参数重新下发给壁纸进程。
    fn reset_settings(&mut self) {
        let old = std::mem::take(&mut self.settings);
        let mut fresh = crate::settings::Settings::default();
        fresh.playlist = old.playlist;
        fresh.playlist_pos = old.playlist_pos;
        fresh.set_overrides = old.set_overrides;
        fresh.lazer_set = old.lazer_set;
        fresh.lazer_sha2 = old.lazer_sha2;
        fresh.lazer_diff = old.lazer_diff;
        // 语言是安装时选定、之后在界面里改的偏好,恢复默认不动它。
        fresh.language = old.language;
        self.settings = fresh;

        apply_palette(self.settings.theme_mode != "light", &self.settings.accent);
        sync_close_mode(&self.settings);
        // 运行时派生状态(星级过滤 / SB 筛选 / 下拉菜单)
        self.star_min = self.settings.star_min;
        self.star_max = self.settings.star_max.unwrap_or(0.0);
        self.star_draft = (0.0, 0.0);
        self.sb_only = self.settings.sb_only;
        self.refresh_torus_probe();
        self.open_menu = None;
        self.close_remember = false;
        self.reset_confirm = false;
        // 自启 / 日志 / 快捷键的外部状态也回到默认
        let _ = crate::settings::set_autostart(false);
        crate::logging::set_enabled(false);
        self.apply_hotkeys();
        self.persist();
        // 曲库源 / 路径 / Unicode 显示已恢复默认,重新解析曲库
        self.spawn_library_load();
        self.apply_filter();
        // 能热更新的参数立刻生效
        self.send_live_settings();
        #[cfg(target_os = "linux")]
        self.sync_kde_wallpaper();
        self.toast(crate::t!("toast.defaults_restored"));
    }

    #[cfg(target_os = "linux")]
    fn sync_kde_wallpaper(&mut self) {
        let want = crate::kde::wants_wallpaper(&self.settings.render_mode, self.settings.debug_window);
        self.kde_restored_manually = !want;
        crate::kde::sync_wallpaper_async(want);
    }

    /// 子进程刚(重)启动时,把保存的会话参数一次性下发。
    ///
    /// 子进程里的 `RenderMode` 默认是 `AutoPause`:不下发的话,设置页选「始终渲染」
    /// 也不会生效 —— 全屏遮挡时画面照样被拆掉(和 Tauri 版 `ctl::spawn_child`
    /// 起播前的那一批 `Set*` 命令完全对应)。
    fn send_child_settings(&mut self) {
        let (
            volume,
            hits_volume,
            hud,
            pp,
            bpm,
            judgement_counter,
            song_progress,
            strain_graph,
            break_overlay,
            key_flow,
            hit_anim,
            kiai_flash,
            brk_lighten,
            cursor_on,
            cursor_sz,
            snaking_in,
            snaking_out,
            cursor_trail,
            cursor_ripples,
            render_mode,
            debug_win,
            bg_opacity,
            master,
            offset,
            ghidden,
            fade,
            ffmpeg,
            ffprobe,
            torus_dir,
            video_hwaccel,
            log_on,
            fps,
            start_from_preview,
        ) = {
            let s = &self.settings;
            (
                s.volume,
                if s.hitsound { s.hits_volume } else { 0.0 },
                s.hud,
                s.pp,
                s.bpm,
                s.judgement_counter,
                s.song_progress,
                s.strain_graph,
                s.break_overlay,
                s.key_flow,
                !s.reduce_anim,
                s.kiai_flash,
                s.break_lighten,
                s.cursor,
                s.cursor_size,
                s.snaking_in,
                s.snaking_out,
                s.cursor_trail,
                s.cursor_ripples,
                s.render_mode.clone(),
                s.debug_window,
                s.bg_opacity,
                s.master_volume,
                s.audio_offset_ms,
                // 单曲覆盖在 Load 里下发,这里只补全局值
                s.gameplay_hidden,
                s.fade_audio,
                s.ffmpeg.clone(),
                s.ffprobe.clone(),
                s.torus_dir.clone(),
                s.video_hwaccel.clone(),
                s.log_enabled,
                s.fps,
                s.start_from_preview,
            )
        };
        let cmds = [
            json!({
                "cmd": "set_visual_mods",
                "hidden": self.settings.visual_mods.hidden,
                "traceable": self.settings.visual_mods.traceable,
                "flashlight": self.settings.visual_mods.flashlight,
                "blinds": self.settings.visual_mods.blinds,
                "no_scope": self.settings.visual_mods.no_scope,
            }),
            json!({"cmd": "set_volume", "v": volume}),
            json!({"cmd": "set_hits_volume", "v": hits_volume}),
            json!({"cmd": "set_hud", "on": hud}),
            json!({"cmd": "set_pp", "on": pp}),
            json!({"cmd": "set_bpm", "on": bpm}),
            json!({"cmd": "set_judgement_counter", "on": judgement_counter}),
            json!({"cmd": "set_song_progress", "on": song_progress}),
            json!({"cmd": "set_strain_graph", "on": strain_graph}),
            json!({"cmd": "set_break_overlay", "on": break_overlay}),
            json!({"cmd": "set_key_flow", "on": key_flow}),
            json!({"cmd": "set_hit_animations", "on": hit_anim}),
            json!({"cmd": "set_kiai_flash", "on": kiai_flash}),
            json!({"cmd": "set_start_from_preview", "on": start_from_preview}),
            json!({"cmd": "set_break_lighten", "on": brk_lighten}),
            json!({"cmd": "set_cursor", "on": cursor_on}),
            json!({"cmd": "set_cursor_size", "x": cursor_sz}),
            json!({"cmd": "set_snaking_in", "on": snaking_in}),
            json!({"cmd": "set_snaking_out", "on": snaking_out}),
            json!({"cmd": "set_cursor_trail", "on": cursor_trail}),
            json!({"cmd": "set_cursor_ripples", "on": cursor_ripples}),
            json!({"cmd": "set_render_mode", "mode": render_mode}),
            json!({"cmd": "set_debug_window", "on": debug_win}),
            json!({"cmd": "set_bg_opacity", "v": bg_opacity}),
            json!({"cmd": "set_master", "v": master}),
            json!({"cmd": "set_offset", "ms": offset}),
            json!({"cmd": "set_gameplay_hidden", "on": ghidden}),
            json!({"cmd": "set_fade", "on": fade}),
            json!({"cmd": "set_ffmpeg_bins", "ffmpeg": ffmpeg, "ffprobe": ffprobe}),
            json!({"cmd": "set_torus_dir", "dir": torus_dir}),
            json!({"cmd": "set_video_hwaccel", "mode": video_hwaccel}),
            json!({"cmd": "set_log", "on": log_on}),
            // 帧率必须在起播前下发:子进程默认 0(跟随刷新率)
            json!({"cmd": "set_fps", "fps": fps}),
        ];
        for c in cmds {
            self.send(c);
        }
        self.send_monitor();
    }

    /// 把设置里可热更新的项重新下发(恢复默认后用)。
    fn send_live_settings(&mut self) {
        let s = &self.settings;
        let cmds = vec![
            json!({"cmd": "set_master", "v": s.master_volume}),
            json!({"cmd": "set_volume", "v": s.volume}),
            json!({"cmd": "set_hits_volume", "v": if s.hitsound { s.hits_volume } else { 0.0 }}),
            json!({"cmd": "set_speed", "x": s.speed}),
            json!({"cmd": "set_offset", "ms": s.audio_offset_ms}),
            json!({"cmd": "set_bg_opacity", "v": s.bg_opacity}),
            json!({"cmd": "set_snaking_in", "on": s.snaking_in}),
            json!({"cmd": "set_snaking_out", "on": s.snaking_out}),
            json!({
                "cmd": "set_visual_mods",
                "hidden": s.visual_mods.hidden,
                "traceable": s.visual_mods.traceable,
                "flashlight": s.visual_mods.flashlight,
                "blinds": s.visual_mods.blinds,
                "no_scope": s.visual_mods.no_scope,
            }),
            json!({"cmd": "set_hud", "on": s.hud}),
            json!({"cmd": "set_pp", "on": s.pp}),
            json!({"cmd": "set_bpm", "on": s.bpm}),
            json!({"cmd": "set_judgement_counter", "on": s.judgement_counter}),
            json!({"cmd": "set_song_progress", "on": s.song_progress}),
            json!({"cmd": "set_strain_graph", "on": s.strain_graph}),
            json!({"cmd": "set_break_overlay", "on": s.break_overlay}),
            json!({"cmd": "set_key_flow", "on": s.key_flow}),
            json!({"cmd": "set_break_lighten", "on": s.break_lighten}),
            json!({"cmd": "set_hit_animations", "on": !s.reduce_anim}),
            json!({"cmd": "set_kiai_flash", "on": s.kiai_flash}),
            json!({"cmd": "set_start_from_preview", "on": s.start_from_preview}),
            json!({"cmd": "set_gameplay_hidden", "on": s.gameplay_hidden}),
            json!({"cmd": "set_fade", "on": s.fade_audio}),
            json!({"cmd": "set_cursor", "on": s.cursor}),
            json!({"cmd": "set_cursor_trail", "on": s.cursor_trail}),
            json!({"cmd": "set_cursor_ripples", "on": s.cursor_ripples}),
            json!({"cmd": "set_cursor_size", "x": s.cursor_size}),
            json!({"cmd": "set_video", "on": s.storyboard}),
            json!({"cmd": "set_video_hwaccel", "mode": s.video_hwaccel}),
            json!({"cmd": "set_torus_dir", "dir": s.torus_dir}),
            json!({"cmd": "set_beatmap_hitsounds", "on": s.beatmap_hitsounds}),
            json!({"cmd": "set_fail", "on": s.fail}),
            json!({"cmd": "set_upscale", "mode": s.upscale, "quality": s.upscale_quality}),
            json!({"cmd": "set_fps", "fps": s.fps}),
            json!({"cmd": "set_render_mode", "mode": s.render_mode}),
            json!({"cmd": "set_loop", "on": matches!(s.play_mode, crate::playlist::PlayMode::SingleLoop)}),
            json!({"cmd": "set_skin", "skin": serde_json::Value::Null, "force_colours": s.force_skin_colours}),
            json!({"cmd": "set_audio_device", "id": serde_json::Value::Null}),
            json!({"cmd": "set_ffmpeg_bins", "ffmpeg": serde_json::Value::Null, "ffprobe": serde_json::Value::Null}),
            json!({"cmd": "set_log", "on": false}),
        ];
        for c in cmds {
            self.send(c);
        }
        self.send_monitor();
    }

    fn send_visual_mods(&mut self) {
        let v = self.settings.visual_mods;
        self.send(json!({
            "cmd": "set_visual_mods",
            "hidden": v.hidden,
            "traceable": v.traceable,
            "flashlight": v.flashlight,
            "blinds": v.blinds,
            "no_scope": v.no_scope,
        }));
    }

    fn toggle_visual_mod(&mut self, kind: crate::settings::VisualModKind) {
        self.settings.visual_mods = self.settings.visual_mods.toggle(kind);
        self.send_visual_mods();
        self.persist();
    }

    fn save_queue(&mut self) {
        self.settings.playlist = self
            .queue
            .iter()
            .map(|t| crate::settings::SavedTrack {
                set_id: t.set_id.clone(),
                sha2: t.sha2.clone(),
                mods: t.mods,
                title: t.title.clone(),
                title_u: t.title_u.clone(),
                artist: t.artist.clone(),
                artist_u: t.artist_u.clone(),
                length_ms: t.length_ms,
            })
            .collect();
        self.settings.playlist_pos = self.pos.min(self.queue.len().saturating_sub(1));
        self.persist();
    }

    /// 谱面集时长(指定难度优先,否则最长难度)。
    fn set_length_ms(&self, set_id: &str, sha2: Option<&str>) -> f64 {
        let Some(set) = self
            .lib
            .as_ref()
            .and_then(|l| self.set_idx.get(set_id).and_then(|i| l.sets.get(*i)))
        else {
            return 0.0;
        };
        let bm = sha2
            .and_then(|s| set.beatmaps.iter().find(|b| b.sha2 == s))
            .or_else(|| set.beatmaps.iter().max_by(|a, b| a.length_ms.total_cmp(&b.length_ms)));
        bm.map(|b| b.length_ms).unwrap_or(0.0)
    }

    fn add_to_queue_with(&mut self, set_id: &str, sha2: Option<String>, mods: u32) {
        let Some(r) = self.all_rows.iter().find(|r| r.set_id == set_id) else { return };
        let len = self.set_length_ms(set_id, sha2.as_deref());
        // 已在列表里 = 用这次的难度/mods 原位更新(位置不变),
        // 与旧版 Tauri 的"重复导入 = 替换现有条目参数"一致。
        if let Some(t) = self.queue.iter_mut().find(|t| t.set_id == set_id) {
            t.sha2 = sha2;
            t.mods = mods;
            t.title = r.title_raw.clone();
            t.title_u = r.title_u.clone();
            t.artist = r.artist_raw.clone();
            t.artist_u = r.artist_u.clone();
            t.length_ms = len;
            self.save_queue();
            self.toast(crate::t!("toast.updated_entry"));
            return;
        }
        self.queue.push(QueueTrack {
            set_id: r.set_id.clone(),
            sha2,
            title: r.title_raw.clone(),
            title_u: r.title_u.clone(),
            artist: r.artist_raw.clone(),
            artist_u: r.artist_u.clone(),
            length_ms: len,
            mods,
        });
        self.save_queue();
        self.toast(crate::t!("toast.added_playlist"));
    }

    fn add_to_queue(&mut self, set_id: &str) {
        let Some(r) = self.all_rows.iter().find(|r| r.set_id == set_id) else { return };
        // 快速加入按全局难度设置(含优先回放附加项 + quick_mods 匹配)
        let mods = self.settings.quick_mods;
        let sha2 = self.policy_pick_with_mods(set_id, mods);
        let len = self.set_length_ms(set_id, sha2.as_deref());
        if let Some(t) = self.queue.iter_mut().find(|t| t.set_id == set_id) {
            t.sha2 = sha2;
            t.mods = mods;
            t.title = r.title_raw.clone();
            t.title_u = r.title_u.clone();
            t.artist = r.artist_raw.clone();
            t.artist_u = r.artist_u.clone();
            t.length_ms = len;
            self.save_queue();
            self.toast(crate::t!("toast.updated_entry"));
            return;
        }
        self.queue.push(QueueTrack {
            set_id: r.set_id.clone(),
            sha2,
            title: r.title_raw.clone(),
            title_u: r.title_u.clone(),
            artist: r.artist_raw.clone(),
            artist_u: r.artist_u.clone(),
            length_ms: len,
            mods,
        });
        self.save_queue();
        self.toast(crate::t!("toast.added_playlist"));
    }

    /// 把当前筛选结果全部加入播放列表:新条目追加,已存在条目原位更新,
    /// 使用确认框里选的 mods 与难度策略(每个谱面集按该策略各挑一档)。
    fn add_filtered_with_mods(&mut self, mods: u32, diff: BatchDiff, prefer_replay: bool) {
        let policy = match diff {
            BatchDiff::Hardest => crate::playlist::PickPolicy::Hardest,
            BatchDiff::Easiest => crate::playlist::PickPolicy::Easiest,
            BatchDiff::Custom(t) => crate::playlist::PickPolicy::Custom(t),
        };
        let ids: Vec<String> = self.rows.iter().map(|r| r.set_id.clone()).collect();
        let mut added = 0usize;
        let mut updated = 0usize;
        for id in ids {
            let Some(r) = self.all_rows.iter().find(|r| r.set_id == id) else { continue };
            let sha2 = self.pick_with_policy_for_mods(&id, policy, prefer_replay, mods);
            let len = self.set_length_ms(&id, sha2.as_deref());
            // 已存在的条目原位更新(位置不变),不跳过 —— 后加入的导入
            // 可以刷新已有条目的难度/mods,统计里区分新增与更新。
            if let Some(t) = self.queue.iter_mut().find(|t| t.set_id == id) {
                t.sha2 = sha2;
                t.mods = mods;
                t.title = r.title_raw.clone();
                t.title_u = r.title_u.clone();
                t.artist = r.artist_raw.clone();
                t.artist_u = r.artist_u.clone();
                t.length_ms = len;
                updated += 1;
                continue;
            }
            self.queue.push(QueueTrack {
                set_id: r.set_id.clone(),
                sha2,
                title: r.title_raw.clone(),
                title_u: r.title_u.clone(),
                artist: r.artist_raw.clone(),
                artist_u: r.artist_u.clone(),
                length_ms: len,
                mods,
            });
            added += 1;
        }
        self.save_queue();
        self.toast(crate::tf!("fmt.toast_added", added = added, updated = updated));
    }

    fn unload(&mut self) {
        self.send(json!({"cmd": "unload"}));
        self.playing = false;
        self.playing_track = None;
        self.playing_from_queue = false;
        self.awaiting_start = false;
        self.prog_ms = 0.0;
        self.prog_at = std::time::Instant::now();
        if let Ok(mut st) = self.status.lock() {
            st.t = 0.0;
            st.duration = 0.0;
            st.playing = false;
            st.ended = false;
        }
    }

    /// 全局快捷键「快速删除」:删除正在播放的播放列表曲目并切歌;
    /// 若当前播放并非来自播放列表(如双击曲库播放),静默忽略。
    fn quick_delete(&mut self) {
        if !self.playing_from_queue {
            return;
        }
        let Some((playing_set_id, _, _)) = self.playing_track.as_ref() else {
            return;
        };
        let Some(cur) = self.queue.get(self.pos) else {
            return;
        };
        if &cur.set_id != playing_set_id {
            return;
        }
        let removed_pos = self.pos;
        let old_len = self.queue.len();
        let next = quick_delete_next_index(
            self.settings.play_mode,
            old_len,
            removed_pos,
            &mut self.rand_order,
            &mut self.rand_pos,
            &mut self.rand_state,
        );
        self.queue.remove(removed_pos);
        self.selected.clear();
        self.ctx = None;
        if let Some(next_idx) = next {
            self.pos = next_idx;
            self.save_queue();
            self.play_index(next_idx);
        } else {
            self.pos = 0;
            self.save_queue();
            self.unload();
        }
    }

    fn remove_at(&mut self, i: usize) {
        if i >= self.queue.len() {
            return;
        }
        if i == self.pos {
            self.playing_from_queue = false;
        }
        self.queue.remove(i);
        self.selected.clear();
        if self.queue.is_empty() {
            self.playing_from_queue = false;
        }
        if self.pos > 0 && i <= self.pos {
            self.pos -= 1;
        }
        self.save_queue();
    }

    /// 把第 from 条拖到第 to 条位置。
    fn move_to(&mut self, from: usize, to: usize) {
        if from == to || from >= self.queue.len() || to >= self.queue.len() {
            return;
        }
        let t = self.queue.remove(from);
        self.queue.insert(to, t);
        if self.pos == from {
            self.pos = to;
        } else if from < self.pos && to >= self.pos {
            self.pos -= 1;
        } else if from > self.pos && to <= self.pos {
            self.pos += 1;
        }
        self.save_queue();
    }

    /// 播放列表当前的精确滚动像素(基于 `logical_scroll_top`,不受未测量项高度为 0 影响)。
    fn queue_scrolled_px(&self) -> f32 {
        let top = self.queue_list.logical_scroll_top();
        list_scrolled_px(top.item_ix, f32::from(top.offset_in_item))
    }

    /// 播放列表可视区在窗口坐标系下的 `(top_y, height)`。
    fn queue_viewport_y(&self, fallback_top: f32) -> (f32, f32) {
        let vp = self.queue_list.viewport_bounds();
        let h: f32 = vp.size.height.into();
        if h > 0.0 {
            (vp.origin.y.into(), h)
        } else {
            (fallback_top, 0.0)
        }
    }

    fn start_queue_drag(&mut self, idx: usize, grab_y: f32) {
        self.dragging = Some(idx);
        self.drag_over = Some(idx);
        self.drag_grab_y = grab_y.clamp(-QUEUE_ROW_H, QUEUE_ROW_H * 2.0);
        self.drag_pointer_y = None;
        self.drag_slot_y = idx as f32 * QUEUE_ROW_H;
        self.drag_row_offsets.clear();
        self.drag_anim_at = Some(Instant::now());
    }

    fn seed_drag_row_offsets(&mut self, src: usize, target: usize) {
        let lo = src.min(target);
        let hi = src.max(target);
        for k in lo..=hi {
            if k != src {
                self.drag_row_offsets.entry(k).or_insert(0.0);
            }
        }
    }

    /// 拖动落位提交后立即清空动画状态(此时各行已在目标视觉位置,与重排后数组 1:1 吻合,无闪烁)。
    fn finish_queue_drag(&mut self) {
        self.dragging = None;
        self.drag_over = None;
        self.drag_pointer_y = None;
        self.drag_row_offsets.clear();
        self.drag_anim_at = None;
    }

    /// 拖动在列表外取消:保留让位偏移并触发平滑回弹复位(减弱动画时直接归零)。
    fn cancel_queue_drag(&mut self) {
        self.dragging = None;
        self.drag_over = None;
        self.drag_pointer_y = None;
        if self.settings.reduce_anim || self.drag_row_offsets.is_empty() {
            self.drag_row_offsets.clear();
            self.drag_anim_at = None;
        } else {
            self.drag_anim_at = Some(Instant::now());
        }
    }

    /// 推进一帧拖动动画(边缘自动滚动 + 预览插入槽阻尼追随 + 各行平滑让位/回弹)。
    /// 返回 `true` 表示仍有动画/自动滚动在进行,需要请求下一动画帧。
    fn step_drag_anim(&mut self) -> bool {
        let now = Instant::now();
        let dt = self
            .drag_anim_at
            .replace(now)
            .map(|prev| now.duration_since(prev).as_secs_f32().clamp(0.0, 0.05))
            .unwrap_or(1.0 / 60.0);
        let alpha = if self.settings.reduce_anim {
            1.0
        } else {
            1.0 - (-dt * 22.0).exp()
        };
        let mut keep_running = false;

        if let (Some(src), Some(mut target)) = (self.dragging, self.drag_over) {
            let count = self.queue.len();
            if count == 0 || src >= count {
                self.finish_queue_drag();
                return false;
            }
            target = target.min(count - 1);

            // 靠近上下边缘时平滑自动滚动列表,并同步重算目标槽位
            if let Some(pointer_y) = self.drag_pointer_y {
                let (list_top, view_h) = self.queue_viewport_y(0.0);
                if view_h > 0.0 {
                    let scrolled = self.queue_scrolled_px();
                    let max_scroll = (count as f32 * QUEUE_ROW_H - view_h).max(0.0);
                    let delta = drag_edge_scroll_delta(pointer_y, list_top, view_h, dt);
                    let next_scroll = if delta.abs() > 0.0 && max_scroll > 0.5 {
                        let next = (scrolled + delta).clamp(0.0, max_scroll);
                        if (next - scrolled).abs() > 0.05 {
                            let item_ix = ((next / QUEUE_ROW_H).floor() as usize).min(count - 1);
                            let offset_in_item = (next - item_ix as f32 * QUEUE_ROW_H).max(0.0);
                            self.queue_list.scroll_to(gpui::ListOffset {
                                item_ix,
                                offset_in_item: px(offset_in_item),
                            });
                            keep_running = true;
                            next
                        } else {
                            scrolled
                        }
                    } else {
                        scrolled
                    };
                    // 滚轮或边缘自动滚动后,即使用户没动鼠标也要刷新落点
                    let recalculated =
                        drag_slot(pointer_y, self.drag_grab_y, list_top, next_scroll, count);
                    if recalculated != target {
                        target = recalculated;
                        self.drag_over = Some(target);
                    }
                }
            }

            let (next_slot_y, slot_moving) =
                damp_step(self.drag_slot_y, target as f32 * QUEUE_ROW_H, alpha);
            self.drag_slot_y = next_slot_y;
            if slot_moving {
                keep_running = true;
            }

            self.seed_drag_row_offsets(src, target);
            self.drag_row_offsets.retain(|&i, cur| {
                if i == src {
                    return false;
                }
                let goal = drag_row_target_y(i, src, target);
                let (next, moving) = damp_step(*cur, goal, alpha);
                *cur = next;
                if moving {
                    keep_running = true;
                }
                goal != 0.0 || next.abs() >= 0.35
            });

            if !keep_running {
                self.drag_anim_at = None;
            }
            return keep_running;
        }

        // 非拖动状态:若有取消拖动残留的让位偏移,平滑回弹归零
        if self.drag_row_offsets.is_empty() {
            self.drag_anim_at = None;
            return false;
        }
        self.drag_row_offsets.retain(|_, cur| {
            let (next, moving) = damp_step(*cur, 0.0, alpha);
            *cur = next;
            if moving {
                keep_running = true;
            }
            next.abs() >= 0.35
        });
        if !keep_running {
            self.drag_anim_at = None;
        }
        keep_running
    }

    fn move_at(&mut self, i: usize, up: bool) {
        if up && i > 0 {
            self.queue.swap(i, i - 1);
        } else if !up && i + 1 < self.queue.len() {
            self.queue.swap(i, i + 1);
        }
        self.save_queue();
    }

    /// 队列条目 mods 循环(无 → HD → HR → DT → NC → FL)。
    fn cycle_queue_mods(&mut self, i: usize) {
        const MODS: [u32; 6] = [0, 8, 16, 64, 512, 1024];
        let Some(t) = self.queue.get_mut(i) else { return };
        let cur = MODS.iter().position(|v| *v == t.mods).unwrap_or(0);
        t.mods = MODS[(cur + 1) % MODS.len()];
        self.save_queue();
        if i == self.pos {
            self.play_index(i);
        }
    }

    fn set_queue_diff(&mut self, i: usize, hardest: bool) {
        let Some(t) = self.queue.get_mut(i) else { return };
        let sha2 = {
            let Some(r) = self.all_rows.iter().find(|r| r.set_id == t.set_id) else { return };
            let Some(lib) = &self.lib else { return };
            let Some(set) = lib.sets.iter().find(|s| s.id == t.set_id) else { return };
            let pick = if hardest {
                set.beatmaps.iter().max_by(|a, b| a.star_rating.total_cmp(&b.star_rating))
            } else {
                set.beatmaps.iter().min_by(|a, b| a.star_rating.total_cmp(&b.star_rating))
            };
            let _ = r;
            pick.map(|b| b.sha2.clone())
        };
        t.sha2 = sha2;
        self.save_queue();
        if i == self.pos {
            self.play_index(i);
        }
    }

    // ---- 设置 ----

    fn send(&mut self, json: serde_json::Value) {
        if let Some(c) = &self.child {
            let _ = c.send_raw(&json.to_string());
        }
    }

    fn toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now()));
    }

    fn toggle(&mut self, which: &'static str) {
        match which {
            "hud" => {
                self.settings.hud = !self.settings.hud;
                self.send(json!({"cmd": "set_hud", "on": self.settings.hud}));
            }
            "pp" => {
                self.settings.pp = !self.settings.pp;
                self.send(json!({"cmd": "set_pp", "on": self.settings.pp}));
            }
            "bpm" => {
                self.settings.bpm = !self.settings.bpm;
                self.send(json!({"cmd": "set_bpm", "on": self.settings.bpm}));
            }
            "judgement_counter" => {
                self.settings.judgement_counter = !self.settings.judgement_counter;
                self.send(json!({"cmd": "set_judgement_counter", "on": self.settings.judgement_counter}));
            }
            "song_progress" => {
                self.settings.song_progress = !self.settings.song_progress;
                self.send(json!({"cmd": "set_song_progress", "on": self.settings.song_progress}));
            }
            "strain_graph" => {
                self.settings.strain_graph = !self.settings.strain_graph;
                self.send(json!({"cmd": "set_strain_graph", "on": self.settings.strain_graph}));
            }
            "break_overlay" => {
                self.settings.break_overlay = !self.settings.break_overlay;
                self.send(json!({"cmd": "set_break_overlay", "on": self.settings.break_overlay}));
            }
            "key_flow" => {
                self.settings.key_flow = !self.settings.key_flow;
                self.send(json!({"cmd": "set_key_flow", "on": self.settings.key_flow}));
            }
            "storyboard" => {
                self.settings.storyboard = !self.settings.storyboard;
                self.send(json!({"cmd": "set_video", "on": self.settings.storyboard}));
            }
            "beatmap_hitsounds" => {
                self.settings.beatmap_hitsounds = !self.settings.beatmap_hitsounds;
                self.send(json!({"cmd": "set_beatmap_hitsounds", "on": self.settings.beatmap_hitsounds}));
            }
            "hitsound" => {
                self.settings.hitsound = !self.settings.hitsound;
                let v = if self.settings.hitsound { self.settings.hits_volume } else { 0.0 };
                self.send(json!({"cmd": "set_hits_volume", "v": v}));
            }
            "cursor" => {
                self.settings.cursor = !self.settings.cursor;
                self.send(json!({"cmd": "set_cursor", "on": self.settings.cursor}));
            }
            "cursor_trail" => {
                self.settings.cursor_trail = !self.settings.cursor_trail;
                self.send(json!({"cmd": "set_cursor_trail", "on": self.settings.cursor_trail}));
            }
            "cursor_ripples" => {
                self.settings.cursor_ripples = !self.settings.cursor_ripples;
                self.send(json!({"cmd": "set_cursor_ripples", "on": self.settings.cursor_ripples}));
            }
            "snaking_in" => {
                self.settings.snaking_in = !self.settings.snaking_in;
                self.send(json!({"cmd": "set_snaking_in", "on": self.settings.snaking_in}));
            }
            "snaking_out" => {
                self.settings.snaking_out = !self.settings.snaking_out;
                self.send(json!({"cmd": "set_snaking_out", "on": self.settings.snaking_out}));
            }
            "gameplay_hidden" => {
                self.settings.gameplay_hidden = !self.settings.gameplay_hidden;
                self.send(json!({"cmd": "set_gameplay_hidden", "on": self.settings.gameplay_hidden}));
            }
            "break_lighten" => {
                self.settings.break_lighten = !self.settings.break_lighten;
                self.send(json!({"cmd": "set_break_lighten", "on": self.settings.break_lighten}));
            }
            "reduce_anim" => {
                self.settings.reduce_anim = !self.settings.reduce_anim;
                self.send(json!({"cmd": "set_hit_animations", "on": !self.settings.reduce_anim}));
            }
            "kiai_flash" => {
                self.settings.kiai_flash = !self.settings.kiai_flash;
                self.send(json!({"cmd": "set_kiai_flash", "on": self.settings.kiai_flash}));
            }
            "show_kiai_bar" => {
                self.settings.show_kiai_bar = !self.settings.show_kiai_bar;
            }
            "force_skin_colours" => {
                self.settings.force_skin_colours = !self.settings.force_skin_colours;
                self.send(json!({
                    "cmd": "set_skin",
                    "skin": self.resolve_skin(),
                    "force_colours": self.settings.force_skin_colours,
                }));
            }
            "display_unicode" => {
                self.settings.display_unicode = !self.settings.display_unicode;
                // 只是显示名切换:重新算一遍列表即可,不必重读整个曲库
                self.apply_filter();
            }
            "dblclick_add" => self.settings.dblclick_add = !self.settings.dblclick_add,
            "quick_add" => self.settings.quick_add = !self.settings.quick_add,
            "start_from_preview" => {
                self.settings.start_from_preview = !self.settings.start_from_preview;
                self.send(json!({"cmd": "set_start_from_preview", "on": self.settings.start_from_preview}));
            }
            "play_replay" => {
                self.settings.play_replay = !self.settings.play_replay;
                self.reload_current_track_inplace();
            }
            "replay_auto_fix" => {
                self.settings.replay_auto_fix = !self.settings.replay_auto_fix;
                self.reload_current_track_inplace();
            }
            "replay_follow_mods" => {
                self.settings.replay_follow_mods = !self.settings.replay_follow_mods;
                self.reload_current_track_inplace();
            }
            "loop_playback" => {
                self.settings.loop_playback = !self.settings.loop_playback;
                self.send(json!({"cmd": "set_loop", "on": self.settings.loop_playback}));
            }
            "play_on_start" => {
                self.settings.play_on_start = !self.settings.play_on_start;
            }
            "autostart" => {
                let on = !self.settings.autostart;
                match crate::settings::set_autostart(on) {
                    Ok(()) => self.settings.autostart = on,
                    Err(e) => self.toast(crate::tf!("fmt.autostart_failed", err = e)),
                }
            }
            "log" => {
                self.settings.log_enabled = !self.settings.log_enabled;
                crate::logging::set_enabled(self.settings.log_enabled);
                self.send(json!({"cmd": "set_log", "on": self.settings.log_enabled}));
            }
            "fail" => {
                self.settings.fail = !self.settings.fail;
                self.send(json!({"cmd": "set_fail", "on": self.settings.fail}));
            }
            "fade_audio" => {
                self.settings.fade_audio = !self.settings.fade_audio;
                self.send(json!({"cmd": "set_fade", "on": self.settings.fade_audio}));
            }
            "debug_window" => {
                self.settings.debug_window = !self.settings.debug_window;
                self.send(json!({"cmd": "set_debug_window", "on": self.settings.debug_window}));
                #[cfg(target_os = "linux")]
                self.sync_kde_wallpaper();
            }
            "hotkeys_enabled" => {
                self.settings.hotkeys_enabled = !self.settings.hotkeys_enabled;
                self.apply_hotkeys();
            }
            _ => {}
        }
        self.persist();
    }

    fn cycle(&mut self, which: &'static str) {
        match which {
            "fps" => {
                const STEPS: [u32; 6] = [0, 30, 60, 120, 240, 360];
                let i = STEPS.iter().position(|v| *v == self.settings.fps).unwrap_or(0);
                self.settings.fps = STEPS[(i + 1) % STEPS.len()];
                self.send(json!({"cmd": "set_fps", "fps": self.settings.fps}));
            }
            "diff" => {
                self.settings.target_star = match self.settings.target_star {
                    None => Some(-1.0),
                    Some(_) => None,
                };
            }
            "render_mode" => {
                // 与设置页下拉同序(Windows: 五项;非 Windows 仅 Always / Off)
                #[cfg(windows)]
                let order: &[&str] = &["always", "autopause", "fs_pause", "fs_sleep", "off"];
                #[cfg(not(windows))]
                let order: &[&str] = &["always", "off"];
                let i = order.iter().position(|v| *v == self.settings.render_mode).unwrap_or(0);
                self.settings.render_mode = order[(i + 1) % order.len()].to_string();
                self.send(json!({"cmd": "set_render_mode", "mode": self.settings.render_mode}));
            }
            "play_mode" => {
                self.settings.play_mode = match self.settings.play_mode {
                    crate::playlist::PlayMode::SingleLoop => crate::playlist::PlayMode::ListOrder,
                    crate::playlist::PlayMode::ListOrder => crate::playlist::PlayMode::Random,
                    crate::playlist::PlayMode::Random => crate::playlist::PlayMode::Shuffle,
                    crate::playlist::PlayMode::Shuffle => crate::playlist::PlayMode::SingleLoop,
                };
            }
            "source" => {
                self.settings.source = if self.settings.source == "stable" { "lazer".into() } else { "stable".into() };
                self.spawn_library_load();
            }
            "collection" => {
                let mut names: Vec<Option<String>> = vec![None];
                names.extend(self.collections.iter().cloned().map(Some));
                let cur = names.iter().position(|n| n == &self.settings.collection).unwrap_or(0);
                self.settings.collection = names[(cur + 1) % names.len()].clone();
                self.apply_filter();
            }
            "sort" => {
                self.sort = match self.sort {
                    SortKey::Added => SortKey::Title,
                    SortKey::Title => SortKey::Star,
                    SortKey::Star => SortKey::Artist,
                    SortKey::Artist => SortKey::Creator,
                    SortKey::Creator => SortKey::Size,
                    SortKey::Size => SortKey::CollectionOrder,
                    SortKey::CollectionOrder => SortKey::Added,
                };
                self.apply_filter();
            }
            "upscale" => {
                let order = ["off", "fsr", "anime4k"];
                let i = order.iter().position(|v| *v == self.settings.upscale).unwrap_or(0);
                self.settings.upscale = order[(i + 1) % order.len()].to_string();
                self.send(json!({"cmd": "set_upscale", "mode": self.settings.upscale, "quality": self.settings.upscale_quality}));
            }
            "upscale_quality" => {
                let order = ["s", "m", "l", "vl", "ul"];
                let i = order.iter().position(|v| *v == self.settings.upscale_quality).unwrap_or(1);
                self.settings.upscale_quality = order[(i + 1) % order.len()].to_string();
                self.send(json!({"cmd": "set_upscale", "mode": self.settings.upscale, "quality": self.settings.upscale_quality}));
            }
            "theme" => {
                self.settings.theme_mode =
                    if self.settings.theme_mode == "light" { "dark".into() } else { "light".into() };
                apply_palette(self.settings.theme_mode != "light", &self.settings.accent);
            }
            "accent" => {
                let order = ["blue", "purple", "green", "pink", "orange"];
                let i = order.iter().position(|v| *v == self.settings.accent).unwrap_or(0);
                self.settings.accent = order[(i + 1) % order.len()].to_string();
                apply_palette(self.settings.theme_mode != "light", &self.settings.accent);
            }
            "close_action" => {
                self.settings.close_action = match self.settings.close_action.as_deref() {
                    None => Some("min".into()),
                    Some("min") => Some("tray".into()),
                    Some("tray") => Some("exit".into()),
                    _ => None,
                };
            }
            "quick_mods" => {
                use crate::settings::VisualMods;
                const MODS: [u32; 11] = [
                    0,
                    VisualMods::MOD_HD,
                    VisualMods::MOD_TC,
                    16,
                    2,
                    64,
                    256,
                    512,
                    VisualMods::MOD_FL,
                    VisualMods::MOD_BL,
                    VisualMods::MOD_NS,
                ];
                let i = MODS.iter().position(|v| *v == self.settings.quick_mods).unwrap_or(0);
                self.settings.quick_mods = MODS[(i + 1) % MODS.len()];
            }
            "skin" => {
                let mut opts: Vec<Option<String>> = vec![None];
                opts.extend(self.skins.iter().map(|(_, v)| v.clone()));
                let cur = opts.iter().position(|v| v == &self.settings.skin).unwrap_or(0);
                self.settings.skin = opts[(cur + 1) % opts.len()].clone();
                self.send(json!({
                    "cmd": "set_skin",
                    "skin": self.resolve_skin(),
                    "force_colours": self.settings.force_skin_colours,
                }));
            }
            "monitor" => {
                self.monitors = monitor_choices();
                let mut opts: Vec<Option<String>> = vec![None];
                opts.extend(self.monitors.iter().map(|(_, d)| Some(d.clone())));
                opts.push(Some(crate::win::MONITOR_SPAN.to_string()));
                opts.push(Some(crate::win::MONITOR_DUPLICATE.to_string()));
                let cur = opts.iter().position(|v| v == &self.settings.monitor).unwrap_or(0);
                self.settings.monitor = opts[(cur + 1) % opts.len()].clone();
                self.send_monitor();
            }
            "audio_device" => {
                let mut opts: Vec<Option<String>> = vec![None];
                opts.extend(self.audio_devs.iter().map(|(id, _)| Some(id.clone())));
                let cur = opts.iter().position(|v| v == &self.settings.audio_device).unwrap_or(0);
                self.settings.audio_device = opts[(cur + 1) % opts.len()].clone();
                self.send(json!({"cmd": "set_audio_device", "id": self.settings.audio_device}));
            }
            _ => {}
        }
        self.persist();
    }

    fn bump(&mut self, which: &'static str, dir: f32) {
        match which {
            "volume" => {
                self.settings.master_volume = (self.settings.master_volume + 0.05 * dir).clamp(0.0, 1.0);
                self.send(json!({"cmd": "set_master", "v": self.settings.master_volume}));
            }
            "bgm" => {
                self.settings.volume = (self.settings.volume + 0.05 * dir).clamp(0.0, 1.0);
                self.send(json!({"cmd": "set_volume", "v": self.settings.volume}));
            }
            "hits" => {
                self.settings.hits_volume = (self.settings.hits_volume + 0.05 * dir).clamp(0.0, 1.0);
                let v = if self.settings.hitsound { self.settings.hits_volume } else { 0.0 };
                self.send(json!({"cmd": "set_hits_volume", "v": v}));
            }
            "speed" => {
                self.settings.speed = (self.settings.speed + 0.05 * dir).clamp(0.25, 2.0);
                self.send(json!({"cmd": "set_speed", "x": self.settings.speed}));
            }
            "target_star" => {
                let cur = self.settings.target_star.unwrap_or(5.0);
                self.settings.target_star = Some((cur + 0.1 * f64::from(dir)).clamp(0.5, 12.0));
            }
            "offset" => {
                self.settings.audio_offset_ms = (self.settings.audio_offset_ms + 5.0 * dir).clamp(-200.0, 200.0);
                let eff = self
                    .playing_track
                    .as_ref()
                    .map(|(id, _, _)| self.settings.effective_for(id).audio_offset_ms)
                    .unwrap_or(self.settings.audio_offset_ms);
                self.send(json!({"cmd": "set_offset", "ms": eff}));
            }
            "bg_opacity" => {
                self.settings.bg_opacity = (self.settings.bg_opacity + 0.05 * dir).clamp(0.0, 1.0);
                let eff = self
                    .playing_track
                    .as_ref()
                    .map(|(id, _, _)| self.settings.effective_for(id).bg_opacity)
                    .unwrap_or(self.settings.bg_opacity);
                self.send(json!({"cmd": "set_bg_opacity", "v": eff}));
            }
            "cursor_size" => {
                self.settings.cursor_size = (self.settings.cursor_size + 0.05 * dir).clamp(0.1, 2.0);
                self.send(json!({"cmd": "set_cursor_size", "x": self.settings.cursor_size}));
            }
            "star_min" => {
                self.settings.star_min = (self.settings.star_min + f64::from(dir)).clamp(0.0, 10.0);
                self.star_min = self.settings.star_min;
                self.apply_filter();
            }
            _ => {}
        }
        self.persist();
    }

    /// 数值的显示单位与缩放(显示值 = 实际值 / scale)。
    fn num_unit(kind: &str) -> (&'static str, f64) {
        match kind {
            "volume" | "bgm" | "hits" | "bg_opacity" => ("%", 0.01),
            "offset" => (" ms", 1.0),
            "speed" => ("x", 1.0),
            "target_star" => ("★", 1.0),
            "cursor_size" => ("x", 1.0),
            "star_min" => ("★", 1.0),
            "batch_star" => ("★", 1.0),
            "quick_star" => ("★", 1.0),
            "ov_offset" => (" ms", 1.0),
            "ov_bg" => ("%", 0.01),
            _ => ("", 1.0),
        }
    }

    fn num_field(kind: &str) -> Option<Field> {
        Some(match kind {
            "volume" => Field::NumVolume,
            "bgm" => Field::NumBgm,
            "hits" => Field::NumHits,
            "speed" => Field::NumSpeed,
            "target_star" => Field::NumStar,
            "offset" => Field::NumOffset,
            "bg_opacity" => Field::NumBg,
            "cursor_size" => Field::NumCursor,
            "star_min" => Field::NumStarMin,
            "batch_star" => Field::NumBatchStar,
            "quick_star" => Field::NumQuickStar,
            "ov_offset" => Field::OvOffset,
            "ov_bg" => Field::OvBg,
            _ => return None,
        })
    }

    /// `ListState::reset` 会把滚动位置清零。删行/展开行导致条数变化时,
    /// 用这个"重置但保住当前位置",避免列表跳回最顶上。
    fn reset_list_keep_scroll(state: &gpui::ListState, len: usize) {
        let keep = state.logical_scroll_top();
        state.reset(len);
        if len > 0 {
            state.scroll_to(gpui::ListOffset {
                item_ix: keep.item_ix.min(len - 1),
                offset_in_item: keep.offset_in_item,
            });
        }
    }

    /// 全局快捷键的四行(捕获模式:按键而不是打字)
    fn is_hotkey(field: Field) -> bool {
        matches!(
            field,
            Field::HotkeyPrev
                | Field::HotkeyToggle
                | Field::HotkeyNext
                | Field::HotkeyQuickDelete
        )
    }

    fn field_kind(field: Field) -> Option<&'static str> {
        Some(match field {
            Field::NumVolume => "volume",
            Field::NumBgm => "bgm",
            Field::NumHits => "hits",
            Field::NumSpeed => "speed",
            Field::NumStar => "target_star",
            Field::NumOffset => "offset",
            Field::NumBg => "bg_opacity",
            Field::NumCursor => "cursor_size",
            Field::NumStarMin => "star_min",
            Field::NumBatchStar => "batch_star",
            Field::NumQuickStar => "quick_star",
            Field::OvOffset => "ov_offset",
            Field::OvBg => "ov_bg",
            _ => return None,
        })
    }

    fn num_value(&self, kind: &str) -> f64 {
        match kind {
            "volume" => self.settings.master_volume as f64,
            "bgm" => self.settings.volume as f64,
            "hits" => self.settings.hits_volume as f64,
            "speed" => self.settings.speed as f64,
            "target_star" => self.settings.target_star.unwrap_or(5.0),
            "offset" => self.settings.audio_offset_ms as f64,
            "bg_opacity" => self.settings.bg_opacity as f64,
            "cursor_size" => self.settings.cursor_size as f64,
            "star_min" => self.settings.star_min,
            "batch_star" => match self.mods_dialog.as_ref().map(|d| d.batch_diff) {
                Some(BatchDiff::Custom(t)) => t,
                _ => 5.0,
            },
            "quick_star" => self.settings.custom_star_value(),
            "ov_offset" => self
                .overrides
                .as_ref()
                .and_then(|ed| ed.ov.audio_offset_ms)
                .unwrap_or(self.settings.audio_offset_ms) as f64,
            "ov_bg" => self
                .overrides
                .as_ref()
                .and_then(|ed| ed.ov.bg_opacity)
                .unwrap_or(self.settings.bg_opacity) as f64,
            _ => 0.0,
        }
    }

    /// 直接设定数值(与 bump 同一套范围)。
    fn set_num(&mut self, kind: &str, v: f64) {
        match kind {
            "volume" => {
                self.settings.master_volume = v.clamp(0.0, 1.0) as f32;
                self.send(json!({"cmd": "set_master", "v": self.settings.master_volume}));
            }
            "bgm" => {
                self.settings.volume = v.clamp(0.0, 1.0) as f32;
                self.send(json!({"cmd": "set_volume", "v": self.settings.volume}));
            }
            "hits" => {
                self.settings.hits_volume = v.clamp(0.0, 1.0) as f32;
                let v = if self.settings.hitsound { self.settings.hits_volume } else { 0.0 };
                self.send(json!({"cmd": "set_hits_volume", "v": v}));
            }
            "speed" => {
                self.settings.speed = v.clamp(0.25, 2.0) as f32;
                self.send(json!({"cmd": "set_speed", "x": self.settings.speed}));
            }
            "target_star" => {
                let v = v.clamp(0.5, 12.0);
                self.settings.target_star = Some(v);
                // 全局记住最近一次使用的自定义星级
                self.settings.custom_star = Some(v);
            }
            "offset" => {
                self.settings.audio_offset_ms = v.clamp(-200.0, 200.0) as f32;
                let eff = self
                    .playing_track
                    .as_ref()
                    .map(|(id, _, _)| self.settings.effective_for(id).audio_offset_ms)
                    .unwrap_or(self.settings.audio_offset_ms);
                self.send(json!({"cmd": "set_offset", "ms": eff}));
            }
            "bg_opacity" => {
                self.settings.bg_opacity = v.clamp(0.0, 1.0) as f32;
                let eff = self
                    .playing_track
                    .as_ref()
                    .map(|(id, _, _)| self.settings.effective_for(id).bg_opacity)
                    .unwrap_or(self.settings.bg_opacity);
                self.send(json!({"cmd": "set_bg_opacity", "v": eff}));
            }
            "cursor_size" => {
                self.settings.cursor_size = v.clamp(0.1, 2.0) as f32;
                self.send(json!({"cmd": "set_cursor_size", "x": self.settings.cursor_size}));
            }
            "star_min" => {
                self.settings.star_min = v.clamp(0.0, 10.0);
                self.star_min = self.settings.star_min;
                self.apply_filter();
            }
            // 曲目个性设置的数值草稿(保存时由 save_overrides 落盘)
            "ov_offset" => {
                if let Some(ed) = self.overrides.as_mut() {
                    ed.ov.audio_offset_ms = Some(v.clamp(-200.0, 200.0) as f32);
                }
            }
            "ov_bg" => {
                if let Some(ed) = self.overrides.as_mut() {
                    ed.ov.bg_opacity = Some(v.clamp(0.0, 1.0) as f32);
                }
            }
            // 默认快速加入选项里的星级:写回全局记住的自定义星级
            "quick_star" => {
                let v = v.clamp(0.5, 12.0);
                self.settings.custom_star = Some(v);
                if self.settings.target_star.is_some_and(|t| t > 0.0) {
                    self.settings.target_star = Some(v);
                }
            }
            // 批量导入对话框的自定义星级:只改草稿,不写全局设置
            "batch_star" => {
                let v = v.clamp(0.5, 12.0);
                // 全局记住;若当前全局难度就是「自定义星级」,一并跟随,
                // 保证设置页和批量导入用的是同一个值。
                self.settings.custom_star = Some(v);
                if self.settings.target_star.is_some_and(|t| t > 0.0) {
                    self.settings.target_star = Some(v);
                }
                if let Some(d) = self.mods_dialog.as_mut() {
                    d.batch_diff = BatchDiff::Custom(v);
                }
            }
            _ => {}
        }
        // 只改草稿的数值项不必立刻落盘(保存按钮才写入个性设置)
        if !matches!(kind, "batch_star" | "ov_offset" | "ov_bg") {
            self.persist();
        }
    }

    // ---- 文本编辑 ----

    fn begin_edit(&mut self, field: Field, window: &mut Window, cx: &mut Context<Self>) {
        // 进入快捷键捕获:先注销当前注册,否则按同一组合会被系统先吞掉,捕获不到
        if Self::is_hotkey(field) {
            let _ = crate::hotkeys::apply(false, None, None, None, None);
        }
        let value = match field {
            Field::Search => self.search.clone(),
            Field::LazerDir => self.settings.lazer_dir.clone().unwrap_or_default(),
            Field::StableDir => self.settings.stable_dir.clone().unwrap_or_default(),
            Field::Ffmpeg => self.settings.ffmpeg.clone().unwrap_or_default(),
            Field::Ffprobe => self.settings.ffprobe.clone().unwrap_or_default(),
            Field::TorusDir => self.settings.torus_dir.clone().unwrap_or_default(),
            Field::Skin => self.settings.skin.clone().unwrap_or_default(),
            Field::HotkeyPrev => self.settings.hotkey_prev.clone().unwrap_or_default(),
            Field::HotkeyToggle => self.settings.hotkey_toggle.clone().unwrap_or_default(),
            Field::HotkeyNext => self.settings.hotkey_next.clone().unwrap_or_default(),
            Field::HotkeyQuickDelete => self.settings.hotkey_quick_delete.clone().unwrap_or_default(),
            _ => {
                // 数值输入:点击后清空,直接输入新值;留空提交则保持原值
                String::new()
            }
        };
        // 切换编辑目标时,先把上一个数值输入落账
        if self.edit.is_some() && self.edit.as_ref().map(|e| e.field) != Some(field) {
            if let Some(prev) = self.edit.as_ref().map(|e| e.field) {
                if Self::field_kind(prev).is_some() {
                    self.commit_edit();
                }
            }
        }
        self.edit = Some(Editor::new(field, value));
        if let Some(h) = self.focus.get(&field) {
            window.focus(h, cx);
        }
    }

    /// 曲库搜索去抖:连续输入/删除时延迟 150ms 再过滤排序,避免每次按键全量扫曲库。
    /// 清空搜索框时立即还原列表,手感更跟手。
    fn schedule_search_filter(&mut self, cx: &mut Context<Self>) {
        if self.search.is_empty() {
            self.apply_filter();
            return;
        }
        self.search_seq = self.search_seq.wrapping_add(1);
        let seq = self.search_seq;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(150))
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.search_seq == seq {
                    this.apply_filter();
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn sync_search_after_edit(&mut self, field: Field, immediate: bool, cx: &mut Context<Self>) {
        if field != Field::Search {
            return;
        }
        if let Some(ed) = &self.edit {
            if ed.field == Field::Search {
                self.search = ed.buf.clone();
            }
        }
        if immediate {
            self.apply_filter();
        } else {
            self.schedule_search_filter(cx);
        }
    }

    fn hit_test_field(&self, field: Field, mouse_x: gpui::Pixels) -> usize {
        let layouts = self.text_layouts.borrow();
        if let Some(layout) = layouts.get(&field) {
            if let Some(line) = &layout.line {
                let rel_x = mouse_x - layout.bounds.origin.x + px(layout.scroll_x);
                return line.closest_index_for_x(rel_x.max(px(0.0)));
            }
        }
        self.edit
            .as_ref()
            .filter(|ed| ed.field == field)
            .map(|ed| ed.buf.len())
            .unwrap_or(0)
    }

    fn filter_paste_text(field: Field, raw: &str) -> String {
        if Self::field_kind(field).is_some() {
            raw.chars()
                .filter(|c| c.is_ascii_digit() || *c == '.' || *c == '-')
                .collect()
        } else {
            // 单行输入框:换行折叠为空格,剔除其它控制字符
            let mut out = String::with_capacity(raw.len());
            let mut prev_nl = false;
            for c in raw.chars() {
                if c == '\r' || c == '\n' {
                    if !prev_nl {
                        out.push(' ');
                        prev_nl = true;
                    }
                } else if !c.is_control() {
                    out.push(c);
                    prev_nl = false;
                }
            }
            out
        }
    }

    fn edit_copy(&self, field: Field, cx: &mut Context<Self>) -> bool {
        let Some(ed) = self.edit.as_ref().filter(|e| e.field == field) else {
            return false;
        };
        if !ed.has_selection() {
            return false;
        }
        write_clipboard(ed.selected_text().to_string(), cx);
        true
    }

    fn edit_cut(&mut self, field: Field, cx: &mut Context<Self>) -> bool {
        let copied = {
            let Some(ed) = self.edit.as_mut().filter(|e| e.field == field) else {
                return false;
            };
            if !ed.has_selection() {
                return false;
            }
            let text = ed.selected_text().to_string();
            ed.delete_selection();
            text
        };
        write_clipboard(copied, cx);
        self.sync_search_after_edit(field, false, cx);
        true
    }

    fn edit_paste(&mut self, field: Field, cx: &mut Context<Self>) -> bool {
        let Some(raw) = read_clipboard(cx) else {
            return false;
        };
        let clean = Self::filter_paste_text(field, &raw);
        if clean.is_empty() {
            return false;
        }
        let Some(ed) = self.edit.as_mut().filter(|e| e.field == field) else {
            return false;
        };
        ed.insert_str(&clean);
        self.sync_search_after_edit(field, false, cx);
        true
    }

    fn edit_select_all(&mut self, field: Field) -> bool {
        let Some(ed) = self.edit.as_mut().filter(|e| e.field == field) else {
            return false;
        };
        if ed.buf.is_empty() {
            return false;
        }
        ed.select_all();
        true
    }

    fn edit_clear(&mut self, field: Field, cx: &mut Context<Self>) -> bool {
        let changed = {
            let Some(ed) = self.edit.as_mut().filter(|e| e.field == field) else {
                return false;
            };
            ed.clear()
        };
        if changed {
            self.sync_search_after_edit(field, true, cx);
        }
        changed
    }

    /// 数值内联输入:任何按钮点击前先落账。
    fn commit_num_edit(&mut self) {
        if let Some(ed) = self.edit.as_ref() {
            if Self::field_kind(ed.field).is_some() {
                self.commit_edit();
            }
        }
    }

    fn commit_edit(&mut self) {
        let Some(ed) = self.edit.take() else { return };
        let text = ed.buf.trim().to_string();
        let opt = |t: String| if t.is_empty() { None } else { Some(t) };
        match ed.field {
            Field::Search => {
                self.search = ed.buf;
                self.apply_filter();
                return;
            }
            Field::LazerDir => {
                self.settings.lazer_dir = opt(text);
                self.spawn_library_load();
            }
            Field::StableDir => {
                self.settings.stable_dir = opt(text);
                self.spawn_library_load();
            }
            Field::Ffmpeg => {
                self.settings.ffmpeg = opt(text);
                self.send(json!({"cmd": "set_ffmpeg_bins", "ffmpeg": self.settings.ffmpeg, "ffprobe": self.settings.ffprobe}));
            }
            Field::Ffprobe => {
                self.settings.ffprobe = opt(text);
                self.send(json!({"cmd": "set_ffmpeg_bins", "ffmpeg": self.settings.ffmpeg, "ffprobe": self.settings.ffprobe}));
            }
            Field::TorusDir => {
                self.settings.torus_dir = opt(text);
                self.refresh_torus_probe();
                if let Some(err) = self.probe_torus_err.clone() {
                    self.toast(crate::tf!("fmt.torus_invalid", err = err));
                }
                self.send(json!({"cmd": "set_torus_dir", "dir": self.settings.torus_dir}));
            }
            Field::Skin => self.settings.skin = opt(text),
            // 快捷键:四条文本一起重新注册(空 = 不绑定);规范化后的文本写回
            Field::HotkeyPrev => {
                self.settings.hotkey_prev = opt(text);
                self.apply_hotkeys();
            }
            Field::HotkeyToggle => {
                self.settings.hotkey_toggle = opt(text);
                self.apply_hotkeys();
            }
            Field::HotkeyNext => {
                self.settings.hotkey_next = opt(text);
                self.apply_hotkeys();
            }
            Field::HotkeyQuickDelete => {
                self.settings.hotkey_quick_delete = opt(text);
                self.apply_hotkeys();
            }
            _ => {
                if let Some(kind) = Self::field_kind(ed.field) {
                    if text.is_empty() && matches!(ed.field, Field::OvOffset | Field::OvBg) {
                        if let Some(ov_ed) = self.overrides.as_mut() {
                            match ed.field {
                                Field::OvOffset => ov_ed.ov.audio_offset_ms = None,
                                Field::OvBg => ov_ed.ov.bg_opacity = None,
                                _ => {}
                            }
                        }
                        return;
                    }
                    if let Ok(v) = text.parse::<f64>() {
                        let (_, scale) = Self::num_unit(kind);
                        self.set_num(kind, v * scale);
                    }
                }
            }
        }
        self.persist();
    }

    /// 快捷键:把设置里的四条文本交给 `hotkeys` 线程重新注册(未启用 = 全部注销)。
    fn apply_hotkeys(&mut self) {
        match crate::hotkeys::apply(
            self.settings.hotkeys_enabled,
            self.settings.hotkey_prev.as_deref(),
            self.settings.hotkey_toggle.as_deref(),
            self.settings.hotkey_next.as_deref(),
            self.settings.hotkey_quick_delete.as_deref(),
        ) {
            Ok(t) => {
                self.settings.hotkey_prev = t.prev;
                self.settings.hotkey_toggle = t.toggle;
                self.settings.hotkey_next = t.next;
                self.settings.hotkey_quick_delete = t.quick_delete;
            }
            Err(e) => self.toast(crate::tf!("fmt.hotkey_failed", err = e)),
        }
    }

    fn on_key(&mut self, field: Field, ev: &KeyDownEvent, cx: &mut Context<Self>) {
        if self.edit.as_ref().map(|e| e.field) != Some(field) {
            return;
        }
        // 快捷键是"捕获"模式:点进输入框后按什么组合就填什么,不用手打文字。
        if Self::is_hotkey(field) {
            let key = ev.keystroke.key.as_str();
            if key == "escape" {
                // 放弃本次捕获,恢复原来的注册
                self.edit = None;
                self.apply_hotkeys();
                cx.notify();
                return;
            }
            let text = if matches!(key, "backspace" | "delete") {
                // 退格 / Delete = 清空这条绑定
                String::new()
            } else {
                match hotkey_chord_text(&ev.keystroke) {
                    Some(t) => t,
                    // 只按了修饰键:继续等主键
                    None => return,
                }
            };
            if let Some(ed) = self.edit.as_mut() {
                ed.buf = text;
            }
            // 捕获到完整组合后立即落账并重新注册
            self.commit_edit();
            cx.notify();
            return;
        }
        let mods = ev.keystroke.modifiers;
        let cmd = mods.control || mods.platform;
        let key = ev.keystroke.key.as_str();
        if self.edit_ctx.is_some() && key == "escape" {
            self.edit_ctx = None;
            cx.notify();
            return;
        }
        // 快捷键:Ctrl/Cmd + A / C / X / V
        if cmd && !mods.alt {
            match key {
                "a" | "A" => {
                    self.edit_select_all(field);
                    cx.notify();
                    return;
                }
                "c" | "C" => {
                    self.edit_copy(field, cx);
                    return;
                }
                "x" | "X" => {
                    if self.edit_cut(field, cx) {
                        cx.notify();
                    }
                    return;
                }
                "v" | "V" => {
                    if self.edit_paste(field, cx) {
                        cx.notify();
                    }
                    return;
                }
                _ => {}
            }
        }
        let Some(ed) = &mut self.edit else { return };
        if ed.field != field {
            return;
        }
        let mut commit = false;
        let mut text_changed = false;
        match key {
            "left" => {
                if !mods.shift && ed.has_selection() {
                    let start = ed.selection().start;
                    ed.move_to(start, false);
                } else {
                    let pos = if cmd {
                        ed.prev_word(ed.cursor)
                    } else {
                        ed.prev_char(ed.cursor)
                    };
                    ed.move_to(pos, mods.shift);
                }
            }
            "right" => {
                if !mods.shift && ed.has_selection() {
                    let end = ed.selection().end;
                    ed.move_to(end, false);
                } else {
                    let pos = if cmd {
                        ed.next_word(ed.cursor)
                    } else {
                        ed.next_char(ed.cursor)
                    };
                    ed.move_to(pos, mods.shift);
                }
            }
            "home" => {
                ed.move_to(0, mods.shift);
            }
            "end" => {
                let end = ed.buf.len();
                ed.move_to(end, mods.shift);
            }
            "backspace" => {
                text_changed = ed.backspace(cmd);
            }
            "delete" => {
                text_changed = ed.delete_forward(cmd);
            }
            "escape" => {
                self.edit = None;
                self.edit_ctx = None;
            }
            "enter" => commit = true,
            _ => {
                if !cmd && !mods.alt {
                    if let Some(ch) = &ev.keystroke.key_char {
                        let clean: String = if Self::field_kind(field).is_some() {
                            ch.chars()
                                .filter(|c| c.is_ascii_digit() || *c == '.' || *c == '-')
                                .collect()
                        } else {
                            ch.chars().filter(|c| !c.is_control()).collect()
                        };
                        if !clean.is_empty() {
                            ed.insert_str(&clean);
                            text_changed = true;
                        }
                    }
                }
            }
        }
        if commit {
            self.commit_edit();
        } else if text_changed {
            self.sync_search_after_edit(field, false, cx);
        }
        cx.notify();
    }

    fn minimize_window(&mut self, cx: &mut Context<Self>) {
        self.close_ask = false;
        #[cfg(windows)]
        crate::win::block_ask();
        let handle = WINDOW.lock().ok().and_then(|g| *g);
        if let Some(handle) = handle {
            cx.defer(move |cx: &mut gpui::App| {
                let _ = handle.update(cx, |_, window, _| window.minimize_window());
            });
        }
    }

    /// 清理仅属于当前窗口实例的临时 UI 状态与封面缓存。
    fn prepare_for_tray_hide(&mut self) {
        self.close_ask = false;
        self.close_remember = false;
        self.edit = None;
        self.edit_ctx = None;
        self.open_menu = None;
        self.ctx = None;
        self.ctx_multi = false;
        self.cancel_queue_drag();
        self.text_layouts.borrow_mut().clear();
        self.release_ui_caches();
    }

    fn quit_now(&mut self) {
        self.persist();
        #[cfg(target_os = "linux")]
        let _ = crate::kde::restore_wallpaper();
        std::process::exit(0);
    }

    /// 收到托盘:藏窗口,任务栏不再留按钮。标题栏最小化不走这里。
    /// Windows 先让下一帧把询问框画掉并交出去再藏;Linux 直接销毁窗口(常驻 App 不断播),
    /// 点托盘或再次启动时按需重建。
    fn hide_to_tray(&mut self, cx: &mut Context<Self>) {
        self.prepare_for_tray_hide();
        #[cfg(windows)]
        {
            crate::win::block_ask();
            let handle = WINDOW.lock().ok().and_then(|g| *g);
            if let Some(handle) = handle {
                cx.notify();
                cx.defer(move |cx: &mut gpui::App| {
                    let _ = handle.update(cx, |_, window, _| {
                        window.on_next_frame(|window, _| {
                            // 这一帧会先把询问框画掉并 present。藏窗口放到再下一帧开头。
                            window.on_next_frame(|_, _| {
                                crate::win::hide_window(
                                    MAIN_HWND.load(std::sync::atomic::Ordering::Relaxed),
                                );
                            });
                        });
                    });
                });
            } else {
                crate::win::hide_window(MAIN_HWND.load(std::sync::atomic::Ordering::Relaxed));
            }
        }
        #[cfg(not(windows))]
        {
            self.persist();
            let handle = WINDOW.lock().ok().and_then(|mut g| g.take());
            if let Some(handle) = handle {
                let wid = handle.window_id();
                mark_window_hiding(wid);
                cx.defer(move |cx: &mut gpui::App| {
                    if handle.update(cx, |_, window, _| window.remove_window()).is_err() {
                        take_window_hiding(wid);
                    }
                });
            }
        }
    }

    /// 放掉界面上的解码封面。曲库索引留下,否则托盘切歌和再打开窗口都要重读 realm。
    fn release_ui_caches(&mut self) {
        self.thumb_loader.clear();
        self.hero.clear();
        self.hero_order.clear();
        #[cfg(windows)]
        crate::win::trim_working_set();
    }

    /// 延后一帧激活窗口:不能在 update 内部再 update 同一个 App(会 panic)。
    fn activate_window(&mut self, cx: &mut Context<Self>) {
        #[cfg(windows)]
        {
            crate::win::show_window(MAIN_HWND.load(std::sync::atomic::Ordering::Relaxed));
            let handle = WINDOW.lock().ok().and_then(|g| *g);
            if let Some(handle) = handle {
                cx.defer(move |cx: &mut gpui::App| {
                    let _ = handle.update(cx, |_, window, _| window.activate_window());
                });
            }
        }
        #[cfg(not(windows))]
        {
            cx.defer(|cx: &mut gpui::App| {
                let existing = WINDOW.lock().ok().and_then(|g| *g);
                if let Some(handle) = existing {
                    if handle.update(cx, |_, window, _| window.activate_window()).is_ok() {
                        return;
                    }
                    if let Ok(mut slot) = WINDOW.lock() {
                        if slot.as_ref().is_some_and(|h| h.window_id() == handle.window_id()) {
                            *slot = None;
                        }
                    }
                }
                if let Some(app) = cx.try_global::<MainApp>().map(|g| g.0.clone()) {
                    open_main_window(cx, app, false);
                }
            });
        }
    }

    /// 刷新播放状态(定时器调用);返回是否需要重绘。
    fn poll(&mut self, cx: &mut Context<Self>) -> bool {
        let mut dirty = false;
        // 释放被淘汰/清空的 GPU 缩略图纹理,避免显存泄露
        for img in self.thumb_loader.take_evicted() {
            cx.drop_image(img, None);
        }
        // 后台刚解码完新缩略图:标记本帧重绘
        if self.thumb_loader.take_dirty() {
            dirty = true;
        }
        // 拖动结束后再清"拖动期间保留"的滚动条高亮(松手瞬间拖动可能还没结束)
        if self.sb_sticky.get().is_some() && !cx.has_active_drag() {
            self.sb_sticky.set(None);
            self.sb_hover.set(None);
            dirty = true;
        }
        // 曲终自动切歌:单曲循环重播本曲;其余模式都走 step():
        // 顺序 +1,随机每次随机挑,不重复随机沿洗好的整轮排列前进。
        let ended = {
            let mut st = self.status.lock().unwrap();
            std::mem::take(&mut st.ended)
        };
        if ended && !self.queue.is_empty() {
            match self.settings.play_mode {
                crate::playlist::PlayMode::SingleLoop => self.play_index(self.pos),
                _ => self.step(1),
            }
        }
        // 设置页滚动条跟随:偏移变化才重绘
        {
            let off: f32 = self.settings_scroll.offset().y.into();
            if (off - self.last_settings_off).abs() > 0.5 {
                self.last_settings_off = off;
                dirty = true;
            }
        }
        // 拖动排序在列表外松手不会触发 on_drop:没有活动拖动就平滑回弹复位,
        // 避免行停在半透明/错位状态。
        if self.dragging.is_some() && !cx.has_active_drag() {
            self.cancel_queue_drag();
            dirty = true;
        }
        if REPLACE_REQUESTED.swap(false, std::sync::atomic::Ordering::Relaxed) {
            #[cfg(target_os = "linux")]
            let _ = crate::kde::restore_wallpaper();
            std::process::exit(0);
        }
        if SHOW_REQUESTED.swap(false, std::sync::atomic::Ordering::Relaxed) {
            self.activate_window(cx);
        }
        // 曲库后台解析完成:应用结果
        let payload = self.lib_loading.lock().unwrap().take();
        if let Some(p) = payload {
            self.set_idx = p
                .lib
                .sets
                .iter()
                .enumerate()
                .map(|(i, s)| (s.id.clone(), i))
                .collect();
            self.lib = Some(p.lib);
            self.all_rows = p.all_rows;
            self.collections = p.collections;
            self.cover_paths = p.cover_paths;
            self.skins = p.skins;
            self.status_line = p.status_line;
            self.loading = false;
            self.thumb_loader.clear();
            self.hero.clear();
            self.apply_filter();
            if let Some((set_id, sha2, mods, from_queue)) = self.pending_play.take() {
                self.play_at(
                    &set_id,
                    sha2.as_deref(),
                    mods,
                    0.0,
                    self.settings.start_from_preview,
                    from_queue,
                );
            } else if self.settings.play_replay {
                // 启动自动播放在曲库扫描完成前就发过 Load（当时还没有回放索引）；
                // 曲库就绪后若当前曲目存在本地玩家回放，立即无缝升级为回放播放。
                if let Some((set_id, sha2, mods)) = self.playing_track.clone() {
                    let already_replay = self
                        .status
                        .lock()
                        .ok()
                        .is_some_and(|st| st.replay_player.is_some());
                    if !already_replay {
                        let sha = sha2
                            .as_deref()
                            .filter(|s| !s.is_empty())
                            .or_else(|| self.settings.lazer_sha2.as_deref())
                            .unwrap_or("");
                        if !sha.is_empty() && !self.pick_replay_paths(&set_id, sha, mods).is_empty()
                        {
                            self.reload_current_track_inplace();
                        }
                    }
                }
            }
            dirty = true;
        }
        let picked: Vec<(Field, PathBuf)> = PICKED.lock().unwrap().drain(..).collect();
        for (field, path) in picked {
            let text = path.to_string_lossy().into_owned();
            match field {
                Field::LazerDir => {
                    self.settings.lazer_dir = Some(text);
                    self.spawn_library_load();
                }
                Field::StableDir => {
                    self.settings.stable_dir = Some(text);
                    self.spawn_library_load();
                }
                Field::Ffmpeg => {
                    self.settings.ffmpeg = Some(text);
                    self.send(json!({"cmd": "set_ffmpeg_bins", "ffmpeg": self.settings.ffmpeg, "ffprobe": self.settings.ffprobe}));
                }
                Field::Ffprobe => {
                    self.settings.ffprobe = Some(text);
                    self.send(json!({"cmd": "set_ffmpeg_bins", "ffmpeg": self.settings.ffmpeg, "ffprobe": self.settings.ffprobe}));
                }
                Field::TorusDir => {
                    self.settings.torus_dir = Some(text);
                    self.refresh_torus_probe();
                    if let Some(err) = self.probe_torus_err.clone() {
                        self.toast(crate::tf!("fmt.torus_invalid", err = err));
                    }
                    self.send(json!({"cmd": "set_torus_dir", "dir": self.settings.torus_dir}));
                }
                Field::OvReplay => {
                    if let Some(ed) = self.overrides.as_mut() {
                        ed.ov.enabled = true;
                        ed.ov.set_replay_for(ed.sha2.as_deref(), Some(text));
                    }
                    dirty = true;
                    continue;
                }
                _ => {}
            }
            self.persist();
        }
        for action in crate::hotkeys::poll() {
            match action {
                crate::hotkeys::Action::Prev => self.step(-1),
                crate::hotkeys::Action::Toggle => self.toggle_pause(),
                crate::hotkeys::Action::Next => self.step(1),
                crate::hotkeys::Action::QuickDelete => self.quick_delete(),
            }
            dirty = true;
        }
        let (t, playing, dur) = {
            let st = self.status.lock().unwrap();
            (st.t, st.playing, st.duration)
        };
        if self.awaiting_start {
            // 载入新曲期间:子进程还在报上一首的状态(t_ms 是旧值),
            // 等 loaded 事件(load_seq 变化)再接受,期间进度条保持起播锚点。
            let (loaded, loaded_start) = self
                .status
                .lock()
                .map(|st| (st.load_seq != self.load_seq_seen, st.loaded_start))
                .unwrap_or((false, 0.0));
            // 兜底:加载失败/没有 loaded 事件时最多等 8 秒
            if loaded || self.prog_at.elapsed().as_secs() > 8 {
                self.awaiting_start = false;
                // 新曲从实际起播点开始(0 或预览点):不要用可能还是上一首的状态值
                self.playing = true;
                self.prog_ms = loaded_start;
                self.prog_at = std::time::Instant::now();
                dirty = true;
            }
        } else {
            let was_playing = self.playing;
            self.playing = playing;
            if !was_playing && playing {
                // 遮挡恢复/子进程侧恢复播放时同样要重置插值锚点,防止把暂停时长算进 elapsed
                self.prog_at = std::time::Instant::now();
                dirty = true;
            } else if was_playing && !playing {
                self.prog_ms = t;
                self.prog_at = std::time::Instant::now();
                dirty = true;
            }
            // seek 后 400ms 内忽略迟到的旧状态,避免进度条被拉回去
            if self.seek_guard.elapsed().as_millis() < 400 {
                // 只同步播放状态,不重锚
            } else if (t - self.prog_ms).abs() > 0.05 {
                self.prog_ms = t;
                self.prog_at = std::time::Instant::now();
                dirty = true;
            } else if !playing {
                // 暂停期间保持锚点紧贴当前时刻,彻底杜绝旧 Instant 残留
                self.prog_at = std::time::Instant::now();
            }
        }
        // 播放中正常刷新(250ms),进度条平滑
        if playing {
            dirty = true;
        }
        let _ = dur;
        if let Some((_, at)) = &self.toast {
            if at.elapsed() > Duration::from_secs(3) {
                self.toast = None;
                dirty = true;
            }
        }
        dirty
    }
}

/// osu! 星级渐变色带(lazer DifficultyColour 采样点,与旧 UI 一致)。
const STAR_SPECTRUM: &[(f64, [u8; 3])] = &[
    (0.1, [0xaa, 0xaa, 0xaa]),
    (0.1, [0x42, 0x90, 0xfb]),
    (1.25, [0x4f, 0xc0, 0xff]),
    (2.0, [0x4f, 0xff, 0xd5]),
    (2.5, [0x7c, 0xff, 0x4f]),
    (3.3, [0xf6, 0xf0, 0x5c]),
    (4.2, [0xff, 0x80, 0x68]),
    (4.9, [0xff, 0x4e, 0x6f]),
    (5.8, [0xc6, 0x45, 0xb8]),
    (6.7, [0x65, 0x63, 0xde]),
    (7.7, [0x18, 0x15, 0x8e]),
    (9.0, [0x00, 0x00, 0x00]),
    (10.0, [0x00, 0x00, 0x00]),
];

const STAR_TEXT_SPECTRUM: &[(f64, [u8; 3])] = &[
    (9.0, [0xf6, 0xf0, 0x5c]),
    (9.9, [0xff, 0x80, 0x68]),
    (10.6, [0xff, 0x4e, 0x6f]),
    (11.5, [0xc6, 0x45, 0xb8]),
    (12.4, [0x65, 0x63, 0xde]),
];

fn sample_gradient(spectrum: &[(f64, [u8; 3])], value: f64) -> [u8; 3] {
    if value <= spectrum[0].0 {
        return spectrum[0].1;
    }
    for i in 1..spectrum.len() {
        let (pos, colour) = spectrum[i];
        if value <= pos {
            let (prev_pos, prev) = spectrum[i - 1];
            let t = if pos == prev_pos { 0.0 } else { (value - prev_pos) / (pos - prev_pos) };
            let mut out = [0u8; 3];
            for k in 0..3 {
                out[k] = (prev[k] as f64 + (colour[k] as f64 - prev[k] as f64) * t).round() as u8;
            }
            return out;
        }
    }
    spectrum[spectrum.len() - 1].1
}

/// 谱面状态徽章,取值和配色跟 LazerExporter / osu-web list-view 一致。
///
/// `BeatmapOnlineStatus`:-4 本地修改 / -3 未知不显示;
/// -2 graveyard / -1 wip / 0 pending / 1 ranked / 2 approved /
/// 3 qualified / 4 loved。
fn status_badge(status: i32) -> impl IntoElement {
    let (label, bg, fg) = match status {
        1 => ("RANKED", 0xb3e680u32, 0x46393fu32),
        2 => ("APPROVED", 0xb3e680, 0x46393f),
        3 => ("QUALIFIED", 0x80c4e6, 0x46393f),
        4 => ("LOVED", 0xe680ad, 0x46393f),
        0 => ("PENDING", 0xe5cc80, 0x46393f),
        -1 => ("WIP", 0xe5a280, 0x46393f),
        -2 => ("GRAVEYARD", 0x000000, 0x705c65),
        _ => ("", 0, 0),
    };
    if label.is_empty() {
        return div().into_any_element();
    }
    div()
        .flex_none()
        .px(px(8.0))
        .py(px(2.0))
        .rounded_full()
        .bg(rgb(bg))
        .text_color(rgb(fg))
        .text_xs()
        .child(label)
        .into_any_element()
}

fn rgb_of(c: [u8; 3]) -> gpui::Rgba {
    rgb(((c[0] as u32) << 16) | ((c[1] as u32) << 8) | c[2] as u32)
}

/// 星级徽章底色(lazer 难度色)。
fn star_bg(v: f64) -> gpui::Rgba {
    rgb_of(sample_gradient(STAR_SPECTRUM, v))
}

/// 徽章文字/图标颜色(深底浅字,高星走文字色带)。
fn star_fg(v: f64) -> gpui::Rgba {
    let x = (v * 100.0).round() / 100.0;
    if x < 6.5 {
        rgba(0x000000bf)
    } else if x < 9.0 {
        rgb(0xffd966)
    } else {
        rgb_of(sample_gradient(STAR_TEXT_SPECTRUM, x))
    }
}


/// 曲库未就绪时用播放列表快照兜底右侧信息卡。
fn fallback_from_queue(
    app: &App,
    set_id: &Option<String>,
) -> (String, String, String, f64, Vec<(String, String)>, String, bool) {
    let empty = (
        String::new(),
        String::new(),
        String::new(),
        0.0,
        Vec::new(),
        String::new(),
        false,
    );
    let Some(id) = set_id else { return empty };
    let Some(t) = app.queue.iter().find(|t| &t.set_id == id) else {
        return empty;
    };
    (
        t.title.clone(),
        t.artist.clone(),
        String::new(),
        0.0,
        Vec::new(),
        String::new(),
        app.settings.set_overrides.contains_key(id),
    )
}

fn fmt_ms(ms: f64) -> String {
    if ms <= 0.0 {
        return String::new();
    }
    let secs = (ms / 1000.0).round() as u64;
    format!("{}:{:02}", secs / 60, secs % 60)
}

fn star_text(v: f64) -> String {
    if v > 0.0 { format!("★{v:.2}") } else { "★—".to_string() }
}

/// 五角星图标(canvas 直接画路径,避免依赖 SVG 资源)。
fn star_icon(size: f32, color: gpui::Rgba) -> impl IntoElement {
    gpui::canvas(
        move |_b, _w, _c| (),
        move |bounds, _state, window, _cx| {
            let cx = bounds.origin.x + bounds.size.width / 2.0;
            let cy = bounds.origin.y + bounds.size.height / 2.0;
            let r = bounds.size.width.min(bounds.size.height) * 0.46;
            let mut b = gpui::PathBuilder::default();
            for i in 0..10 {
                let ang = -std::f32::consts::FRAC_PI_2
                    + i as f32 * std::f32::consts::PI / 5.0;
                let rad = if i % 2 == 0 { r } else { r * 0.382 };
                let x = cx + rad * ang.cos();
                let y = cy + rad * ang.sin();
                if i == 0 {
                    b.move_to(gpui::point(x, y));
                } else {
                    b.line_to(gpui::point(x, y));
                }
            }
            b.close();
            if let Ok(path) = b.build() {
                window.paint_path(path, color);
            }
        },
    )
    .w(px(size))
    .h(px(size))
}

/// 库/队列/信息卡统一的星级徽章(彩色 pill + 星形 + 数值)。
fn star_badge(v: f64) -> impl IntoElement {
    if !(v > 0.0) {
        return div().px(px(2.0)).text_xs().text_color(rgb(pal().dim)).child(star_text(v));
    }
    let fg = star_fg(v);
    div()
        .w(px(72.0))
        .flex_none()
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap_1()
        .py(px(1.0))
        .rounded_full()
        .bg(star_bg(v))
        .child(star_icon(12.0, fg))
        .child(div().text_sm().text_color(fg).child(format!("{v:.2}")))
}

/// 三态下拉的存储值 ↔ 选项 key。
fn tri_key(v: Option<bool>) -> String {
    match v {
        None => "global".to_string(),
        Some(true) => "on".to_string(),
        Some(false) => "off".to_string(),
    }
}

fn tri_value(key: &str) -> Option<bool> {
    match key {
        "on" => Some(true),
        "off" => Some(false),
        _ => None,
    }
}

const GAMEPLAY_EZ: u32 = 1 << 1;
const GAMEPLAY_HR: u32 = 1 << 4;
const GAMEPLAY_DT: u32 = 1 << 6;
const GAMEPLAY_HT: u32 = 1 << 8;
const GAMEPLAY_NC: u32 = 1 << 9;
const GAMEPLAY_MOD_MASK: u32 = GAMEPLAY_HR | GAMEPLAY_EZ | GAMEPLAY_DT | GAMEPLAY_HT | GAMEPLAY_NC;

fn gameplay_rate_bucket(m: u32) -> u8 {
    if m & (GAMEPLAY_DT | GAMEPLAY_NC) != 0 {
        2
    } else if m & GAMEPLAY_HT != 0 {
        1
    } else {
        0
    }
}

fn replay_matches_gameplay_mods(
    replay_mods: u32,
    requested_mods: u32,
    follow_replay_mods: bool,
) -> bool {
    let req = crate::settings::normalize_legacy_mods(requested_mods);
    if follow_replay_mods && req & GAMEPLAY_MOD_MASK == 0 {
        return true;
    }
    (replay_mods & GAMEPLAY_HR == req & GAMEPLAY_HR)
        && (replay_mods & GAMEPLAY_EZ == req & GAMEPLAY_EZ)
        && gameplay_rate_bucket(replay_mods) == gameplay_rate_bucket(req)
}

/// 当曲目请求了变速 Mod（DT/NC/HT）时，原速（1×）且 HR/EZ 一致的回放可作为第二候选。
fn replay_is_speed_fallback(replay_mods: u32, requested_mods: u32) -> bool {
    let req = crate::settings::normalize_legacy_mods(requested_mods);
    gameplay_rate_bucket(req) != 0
        && gameplay_rate_bucket(replay_mods) == 0
        && (replay_mods & GAMEPLAY_HR == req & GAMEPLAY_HR)
        && (replay_mods & GAMEPLAY_EZ == req & GAMEPLAY_EZ)
}

/// 计算本地回放与目标玩法 Mod 之间的改写代价（越小越优先）：
/// - `follow_replay_mods == true` 且 `req` 无玩法 Mod 时一律返回 `0`（保持原始顺序，遵循回放自带 Mods）；
/// - `follow_replay_mods == false` 且 `req` 为 NM 时，原生 NM 为 `0`，其余回放按剥离代价排序；
/// - 速度差异：同档 `0`，1× 适配变速 `1`，其他变速互转 `2`；
/// - 几何/难度差异：HR/EZ 一致 `0`，仅 EZ 不同 `3`，仅 HR 不同（需垂直翻转轨迹）`4`，HR↔EZ `5`。
fn replay_gameplay_distance(
    replay_mods: u32,
    requested_mods: u32,
    follow_replay_mods: bool,
) -> u8 {
    let req = crate::settings::normalize_legacy_mods(requested_mods);
    if follow_replay_mods && req & GAMEPLAY_MOD_MASK == 0 {
        return 0;
    }
    let rb = gameplay_rate_bucket(replay_mods);
    let tb = gameplay_rate_bucket(req);
    let speed_pen = if rb == tb {
        0
    } else if rb == 0 && tb != 0 {
        1
    } else {
        2
    };
    let r_hr = replay_mods & GAMEPLAY_HR != 0;
    let r_ez = replay_mods & GAMEPLAY_EZ != 0;
    let t_hr = req & GAMEPLAY_HR != 0;
    let t_ez = req & GAMEPLAY_EZ != 0;
    let diff_pen = if (r_hr, r_ez) == (t_hr, t_ez) {
        0
    } else if r_hr == t_hr {
        3
    } else if r_ez == t_ez {
        4
    } else {
        5
    };
    speed_pen + diff_pen
}

/// 对本地回放按当前目标 Mods 稳定排序：
/// 原生匹配最前，其次为改写代价最小的回放（去/加 Mods 兜底），同分保持原始分数/时间顺序。
fn order_local_replay_paths(
    all_locals: &[crate::lazer::LocalReplay],
    requested_mods: u32,
    follow_replay_mods: bool,
) -> Vec<String> {
    let mut ranked: Vec<(u8, usize, &str)> = all_locals
        .iter()
        .enumerate()
        .map(|(i, r)| {
            (
                replay_gameplay_distance(r.mods, requested_mods, follow_replay_mods),
                i,
                r.path.as_str(),
            )
        })
        .collect();
    ranked.sort_by_key(|&(d, i, _)| (d, i));
    ranked.into_iter().map(|(_, _, p)| p.to_string()).collect()
}

fn mods_label(bits: u32) -> String {
    let on: Vec<&str> = MOD_CHOICES
        .iter()
        .filter(|(_, b)| bits & b != 0)
        .map(|(n, _)| *n)
        .collect();
    if on.is_empty() { crate::t!("label.none").to_string() } else { on.join("+") }
}

/// 顶栏回放标志用的 Mod 简称（无 Mod 返回 `None`；`PF` 覆盖 `SD`，`NC` 覆盖 `DT`）。
fn replay_mods_label(bits: u32) -> Option<String> {
    use crate::settings::VisualMods;
    const NF: u32 = 1 << 0;
    const EZ: u32 = 1 << 1;
    const HR: u32 = 1 << 4;
    const SD: u32 = 1 << 5;
    const DT: u32 = 1 << 6;
    const HT: u32 = 1 << 8;
    const NC: u32 = 1 << 9;
    const SO: u32 = 1 << 12;
    const PF: u32 = 1 << 14;
    let mut parts: Vec<&str> = Vec::new();
    if bits & EZ != 0 { parts.push("EZ"); }
    if bits & NF != 0 { parts.push("NF"); }
    if bits & HT != 0 { parts.push("HT"); }
    if bits & VisualMods::MOD_HD != 0 { parts.push("HD"); }
    if bits & VisualMods::MOD_TC != 0 { parts.push("TC"); }
    if bits & HR != 0 { parts.push("HR"); }
    if bits & PF != 0 {
        parts.push("PF");
    } else if bits & SD != 0 {
        parts.push("SD");
    }
    if bits & NC != 0 {
        parts.push("NC");
    } else if bits & DT != 0 {
        parts.push("DT");
    }
    if bits & VisualMods::MOD_FL != 0 { parts.push("FL"); }
    if bits & VisualMods::MOD_BL != 0 { parts.push("BL"); }
    if bits & VisualMods::MOD_NS != 0 { parts.push("NS"); }
    if bits & SO != 0 { parts.push("SO"); }
    (!parts.is_empty()).then(|| parts.join("+"))
}

fn pick_text(a: &str, b: &str, unicode: bool) -> String {
    // a = 罗马音/英文,b = 原名(Unicode);为空时互相兜底
    let (primary, other) = if unicode { (b, a) } else { (a, b) };
    if primary.trim().is_empty() {
        other.to_string()
    } else {
        primary.to_string()
    }
}

/// 点击复制:把传进来的这段文字写进剪贴板。显示什么就复制什么。
/// 用 arboard(跨平台系统剪贴板):Wayland 上它走 data-control 协议,
/// 不依赖输入 serial —— gpui 内置的 write_to_clipboard 用的是 KeyPress
/// serial,纯鼠标点击时会被合成器丢掉,表现就是"点了没复制"。arboard
/// 失败时再退回 gpui。
/// 写入系统剪贴板:优先走 arboard(Wayland 下不依赖 KeyPress serial),失败回退 GPUI。
fn write_clipboard(text: String, cx: &mut gpui::App) {
    let ok = arboard::Clipboard::new()
        .and_then(|mut clipboard| clipboard.set_text(text.clone()))
        .is_ok();
    if !ok {
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
    }
}

/// 读取系统剪贴板:优先 arboard,失败或空时回退 GPUI。
fn read_clipboard(cx: &gpui::App) -> Option<String> {
    if let Ok(text) = arboard::Clipboard::new().and_then(|mut clipboard| clipboard.get_text()) {
        if !text.is_empty() {
            return Some(text);
        }
    }
    cx.read_from_clipboard().and_then(|item| item.text())
}

fn copy_on_click(
    text: String,
    cx: &mut Context<App>,
) -> impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static {
    cx.listener(move |_this, _e, _w, cx| {
        write_clipboard(text.clone(), cx);
    })
}

fn cover_path(set: &crate::lazer::LazerSet, root: Option<&Path>) -> Option<PathBuf> {
    let file = crate::lazer::pick_cover_file(&set.files, None)?;
    if let Some(root) = set.root.as_deref() {
        let p = Path::new(root).join(&file.filename);
        return p.is_file().then_some(p);
    }
    let root = root?;
    Some(root.join("files").join(crate::lazer::blob_relative_path(&file.hash)))
}

/// 生成缩略图:GPUI 的 `img()` 会按原图解码成纹理,直接喂大图会
/// 把内存/显存打爆(OOM)。
fn thumb_at(path: &Path, size: u32) -> Option<Arc<gpui::Image>> {
    let data = std::fs::read(path).ok()?;
    let img = image::load_from_memory(&data).ok()?;
    let small = img.thumbnail(size, size);
    let mut out = std::io::Cursor::new(Vec::new());
    small.write_to(&mut out, image::ImageFormat::Png).ok()?;
    Some(Arc::new(gpui::Image::from_bytes(
        gpui::ImageFormat::Png,
        out.into_inner(),
    )))
}

/// 后台解码并缩放到 `size`,直接转为 GPUI `RenderImage`(BGRA 帧),
/// 省掉二次 PNG 编码+GPUI 再解码的 CPU 开销。
fn thumb_render_at(path: &Path, size: u32) -> Option<Arc<gpui::RenderImage>> {
    let data = std::fs::read(path).ok()?;
    let img = image::load_from_memory(&data).ok()?;
    let mut rgba = img.thumbnail(size, size).into_rgba8();
    for px in rgba.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    Some(Arc::new(gpui::RenderImage::new(vec![image::Frame::new(rgba)])))
}

struct ThumbCache {
    map: HashMap<String, Option<Arc<gpui::RenderImage>>>,
    order: std::collections::VecDeque<String>,
    evicted: Vec<Arc<gpui::RenderImage>>,
}

struct ThumbQueue {
    stack: std::collections::VecDeque<(String, PathBuf)>,
    pending: HashSet<String>,
    active: usize,
}

struct ThumbShared {
    cache: Mutex<ThumbCache>,
    queue: Mutex<ThumbQueue>,
    cv: std::sync::Condvar,
    dirty: std::sync::atomic::AtomicBool,
    generation: std::sync::atomic::AtomicU64,
}

/// 有界 LIFO 后台封面缩略图加载器:UI 渲染线程永远无阻塞(`O(1)` 查缓存或入栈)。
#[derive(Clone)]
struct ThumbLoader {
    shared: Arc<ThumbShared>,
}

impl ThumbLoader {
    fn new_inert() -> Self {
        Self {
            shared: Arc::new(ThumbShared {
                cache: Mutex::new(ThumbCache {
                    map: HashMap::new(),
                    order: std::collections::VecDeque::new(),
                    evicted: Vec::new(),
                }),
                queue: Mutex::new(ThumbQueue {
                    stack: std::collections::VecDeque::new(),
                    pending: HashSet::new(),
                    active: 0,
                }),
                cv: std::sync::Condvar::new(),
                dirty: std::sync::atomic::AtomicBool::new(false),
                generation: std::sync::atomic::AtomicU64::new(0),
            }),
        }
    }

    fn new() -> Self {
        let loader = Self::new_inert();
        for i in 0..THUMB_WORKERS {
            let shared = Arc::clone(&loader.shared);
            let _ = std::thread::Builder::new()
                .name(format!("aria-thumb-{i}"))
                .spawn(move || loop {
                    let (set_id, path, gen_id) = {
                        let mut q = shared.queue.lock().unwrap();
                        while q.stack.is_empty() {
                            q = shared.cv.wait(q).unwrap();
                        }
                        // LIFO:优先解码最新可见行
                        let (set_id, path) = q.stack.pop_back().unwrap();
                        q.active += 1;
                        let gen_id = shared.generation.load(std::sync::atomic::Ordering::Acquire);
                        (set_id, path, gen_id)
                    };
                    let img = thumb_render_at(&path, 64);
                    let gen_now = shared.generation.load(std::sync::atomic::Ordering::Acquire);
                    if gen_now == gen_id {
                        let mut c = shared.cache.lock().unwrap();
                        if !c.map.contains_key(&set_id) {
                            c.order.push_back(set_id.clone());
                        }
                        c.map.insert(set_id.clone(), img);
                        while c.map.len() > THUMB_CACHE_CAP {
                            let Some(old_id) = c.order.pop_front() else {
                                break;
                            };
                            if let Some(Some(old_img)) = c.map.remove(&old_id) {
                                c.evicted.push(old_img);
                            }
                        }
                        shared.dirty.store(true, std::sync::atomic::Ordering::Release);
                    }
                    let mut q = shared.queue.lock().unwrap();
                    q.active = q.active.saturating_sub(1);
                    if shared.generation.load(std::sync::atomic::Ordering::Acquire) == gen_id {
                        q.pending.remove(&set_id);
                    }
                });
        }
        loader
    }

    /// 命中缓存直接返回 `(cached, false)`;未命中且有封面路径则入栈返回 `(None, true)`。
    fn get_or_request(
        &self,
        set_id: &str,
        path: Option<&Path>,
    ) -> (Option<Arc<gpui::RenderImage>>, bool) {
        if let Some(v) = self.shared.cache.lock().unwrap().map.get(set_id) {
            return (v.clone(), false);
        }
        let Some(path) = path else {
            return (None, false);
        };
        let mut q = self.shared.queue.lock().unwrap();
        if !q.pending.contains(set_id) {
            if q.stack.len() >= THUMB_QUEUE_CAP {
                if let Some((old_id, _)) = q.stack.pop_front() {
                    q.pending.remove(&old_id);
                }
            }
            q.pending.insert(set_id.to_string());
            q.stack.push_back((set_id.to_string(), path.to_path_buf()));
            self.shared.cv.notify_one();
        }
        (None, true)
    }

    fn has_pending(&self) -> bool {
        if self.shared.dirty.load(std::sync::atomic::Ordering::Acquire) {
            return true;
        }
        let q = self.shared.queue.lock().unwrap();
        !q.stack.is_empty() || q.active > 0
    }

    fn take_dirty(&self) -> bool {
        self.shared
            .dirty
            .swap(false, std::sync::atomic::Ordering::AcqRel)
    }

    fn take_evicted(&self) -> Vec<Arc<gpui::RenderImage>> {
        let mut c = self.shared.cache.lock().unwrap();
        std::mem::take(&mut c.evicted)
    }

    fn clear(&self) {
        self.shared
            .generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        {
            let mut q = self.shared.queue.lock().unwrap();
            q.stack.clear();
            q.pending.clear();
        }
        {
            let mut guard = self.shared.cache.lock().unwrap();
            let c = &mut *guard;
            for (_, v) in c.map.drain() {
                if let Some(img) = v {
                    c.evicted.push(img);
                }
            }
            c.order.clear();
        }
        self.shared
            .dirty
            .store(false, std::sync::atomic::Ordering::Release);
    }
}

/// 拉起壁纸子进程。
fn spawn_wallpaper(status: Arc<Mutex<PlayStatus>>) -> Option<crate::ctl::ChildCtl> {
    let exe = std::env::current_exe().ok()?;
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("--wallpaper")
        .env("NO_MSAA", "1")
        .env("SB_CACHE_MB", "192")
        .env("SB_GPU_MB", "1024")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit());
    #[cfg(target_os = "linux")]
    cmd.env("ARIA_OUTPUT", "kde");
    let mut child = cmd.spawn().ok()?;
    let stdin = child.stdin.take()?;
    if let Some(out) = child.stdout.take() {
        use std::io::BufRead;
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(out).lines() {
                let Ok(line) = line else { break };
                let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else { continue };
                match v["event"].as_str() {
                    Some("status") => {
                        let t = v["tMs"].as_f64().or_else(|| v["t_ms"].as_f64()).unwrap_or(0.0);
                        let playing = v["playing"].as_bool().unwrap_or(false);
                        let speed = v["speed"].as_f64().unwrap_or(0.0);
                        if let Ok(mut st) = status.lock() {
                            st.t = t / 1000.0;
                            st.playing = playing;
                            if speed > 0.0 {
                                st.speed = speed;
                            }
                        }
                    }
                    Some("loaded") => {
                        let start_secs = v["startMs"].as_f64().unwrap_or(0.0) / 1000.0;
                        let kiai_ranges = v["kiaiRanges"]
                            .as_array()
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|item| {
                                        let pair = item.as_array()?;
                                        let s = pair.first()?.as_f64()? / 1000.0;
                                        let e = pair.get(1)?.as_f64()? / 1000.0;
                                        (e > s).then_some((s, e))
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        let replay_player = v["replayPlayer"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .map(|s| s.to_string());
                        let replay_fixed = v["replayFixed"].as_bool().unwrap_or(false);
                        let replay_classic = v["replayClassic"].as_bool().unwrap_or(false);
                        let replay_mods = v["mods"].as_u64().unwrap_or(0) as u32;
                        let replay_orig_miss = v["replayOrigMiss"].as_u64().unwrap_or(0) as u32;
                        let replay_fixed_miss = v["replayFixedMiss"].as_u64().unwrap_or(0) as u32;
                        let replay_orig_sb = v["replayOrigSb"].as_u64().unwrap_or(0) as u32;
                        let replay_fixed_sb = v["replayFixedSb"].as_u64().unwrap_or(0) as u32;
                        if let Ok(mut st) = status.lock() {
                            st.duration = v["durationMs"].as_f64().unwrap_or(0.0) / 1000.0;
                            st.loaded_start = start_secs;
                            st.t = start_secs;
                            st.kiai_ranges = kiai_ranges;
                            st.replay_player = replay_player;
                            st.replay_fixed = replay_fixed;
                            st.replay_classic = replay_classic;
                            st.replay_mods = replay_mods;
                            st.replay_orig_miss = replay_orig_miss;
                            st.replay_fixed_miss = replay_fixed_miss;
                            st.replay_orig_sb = replay_orig_sb;
                            st.replay_fixed_sb = replay_fixed_sb;
                            st.load_seq = st.load_seq.wrapping_add(1);
                        }
                    }
                    Some("ended") => {
                        if let Ok(mut st) = status.lock() {
                            st.ended = true;
                        }
                    }
                    Some("exited") => break,
                    _ => {}
                }
            }
        });
    }
    Some(crate::ctl::ChildCtl::from_child(child, stdin))
}

// ---- 视图 ----

/// Wayland 客户端装饰下窗口没有系统边框、也没有可拖的边角:这里在窗口最
/// 外侧垫一圈透明命中区,按下鼠标就交给合成器做交互式缩放
/// (xdg_toplevel.resize)。每条只有几像素宽,不铺背景,不影响正常点击;
/// 由 render 摆在 root 最后,盖在标题栏拖动区/播放条之上。
/// Windows 由窗口过程(WM_NCHITTEST)处理四边,不需要这一层。
#[cfg(not(windows))]
fn window_resize_grips() -> Vec<gpui::AnyElement> {
    use gpui::{CursorStyle, ResizeEdge};

    const EDGE: f32 = 5.0;
    const CORNER: f32 = 12.0;

    #[allow(clippy::too_many_arguments)]
    fn grip(
        id: &'static str,
        w: Option<f32>,
        h: Option<f32>,
        left: Option<f32>,
        right: Option<f32>,
        top: Option<f32>,
        bottom: Option<f32>,
        edge: ResizeEdge,
        cursor: CursorStyle,
    ) -> gpui::AnyElement {
        let mut el = div()
            .id(id)
            .absolute()
            .cursor(cursor)
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                // 这几条是叠在窗口内容/标题栏拖动区上面的:不拦住冒泡的话,
                // 同一个按下会先按到角区、又落到下面的边条(角区在边条里),
                // 后一次 start_window_resize 把对角改成单边 —— 鼠标图标显示
                // 对角、实际却只能上下/左右拉,就是这里来的。
                cx.stop_propagation();
                window.start_window_resize(edge);
            });
        if let Some(v) = w {
            el = el.w(px(v));
        }
        if let Some(v) = h {
            el = el.h(px(v));
        }
        if let Some(v) = left {
            el = el.left(px(v));
        }
        if let Some(v) = right {
            el = el.right(px(v));
        }
        if let Some(v) = top {
            el = el.top(px(v));
        }
        if let Some(v) = bottom {
            el = el.bottom(px(v));
        }
        el.into_any_element()
    }

    vec![
        // 四边:两端都让出角区宽度。**四边与四角互不重叠** —— 重叠时同一个
        // 按下会先命中角区、再命中边条,后一次 start_window_resize 把对角
        // 改成单边(鼠标图标是双向、按下去却只能单向,就是这个原因)。
        grip(
            "resize-left",
            Some(EDGE),
            None,
            Some(0.0),
            None,
            Some(CORNER),
            Some(CORNER),
            ResizeEdge::Left,
            CursorStyle::ResizeLeft,
        ),
        grip(
            "resize-right",
            Some(EDGE),
            None,
            None,
            Some(0.0),
            Some(CORNER),
            Some(CORNER),
            ResizeEdge::Right,
            CursorStyle::ResizeRight,
        ),
        grip(
            "resize-top",
            None,
            Some(EDGE),
            Some(CORNER),
            Some(CORNER),
            Some(0.0),
            None,
            ResizeEdge::Top,
            CursorStyle::ResizeUp,
        ),
        grip(
            "resize-bottom",
            None,
            Some(EDGE),
            Some(CORNER),
            Some(CORNER),
            None,
            Some(0.0),
            ResizeEdge::Bottom,
            CursorStyle::ResizeDown,
        ),
        // 四角(比边条晚画 → 命中优先,拿到对角缩放)
        grip(
            "resize-top-left",
            Some(CORNER),
            Some(CORNER),
            Some(0.0),
            None,
            Some(0.0),
            None,
            ResizeEdge::TopLeft,
            CursorStyle::ResizeUpLeftDownRight,
        ),
        grip(
            "resize-top-right",
            Some(CORNER),
            Some(CORNER),
            None,
            Some(0.0),
            Some(0.0),
            None,
            ResizeEdge::TopRight,
            CursorStyle::ResizeUpRightDownLeft,
        ),
        grip(
            "resize-bottom-left",
            Some(CORNER),
            Some(CORNER),
            Some(0.0),
            None,
            None,
            Some(0.0),
            ResizeEdge::BottomLeft,
            CursorStyle::ResizeUpRightDownLeft,
        ),
        grip(
            "resize-bottom-right",
            Some(CORNER),
            Some(CORNER),
            None,
            Some(0.0),
            None,
            Some(0.0),
            ResizeEdge::BottomRight,
            CursorStyle::ResizeUpLeftDownRight,
        ),
    ]
}

impl Render for App {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // 每帧都跑一次 poll:状态/进度/曲库结果当帧更新,不再靠 250ms 心跳
        // (以前那是 4Hz 的"人为帧率上限")。poll 自己只在真有变化时 notify。
        let _ = self.poll(cx);
        // 拖动排序平滑让位/预览槽位追随与边缘自动滚动:仅在动画进行中续帧,静止零开销。
        let drag_anim = self.step_drag_anim();
        // 只有在"正在播放"或拖动动画未收敛时才需要连续出帧。
        // 其余时间交给事件驱动:悬停动画由 AnimationElement 自己请求帧,
        // 不需要整页每帧重绘 —— 否则设置/关于页的悬停过渡会被挤掉帧。
        if (self.playing && !self.awaiting_start) || drag_anim || self.thumb_loader.has_pending() {
            window.request_animation_frame();
        }
        // 窗口尺寸变化(放大/缩小)时强制重新测量列表,否则虚拟列表沿用旧的测量结果,
        // 设置页等宽内容不会重排。
        // 「重置窗口大小」:按钮回调里拿不到 Window,统一在这里改。
        // 先退出最大化(否则合成器不认新的尺寸),再设回默认大小;
        // 实际尺寸由下面"记住窗口大小"那段落盘。
        let resetting = std::mem::take(&mut self.reset_window_pending);
        if resetting {
            let (w, h) = window_default_size(cx);
            if window.is_maximized() {
                window.zoom_window();
            }
            window.resize(gpui::size(px(w), px(h)));
            // 下一帧按窗口真实尺寸重新记,顺带让列表重新测量一遍。
            self.last_size = (0.0, 0.0);
            self.toast(crate::tf!(
                "fmt.window_reset",
                w = w.round() as u32,
                h = h.round() as u32
            ));
        }
        let vs = window.viewport_size();
        let size = (f32::from(vs.width), f32::from(vs.height));
        if size != self.last_size {
            self.last_size = size;
            // 重新测量要 reset,但 reset 会把 logical_scroll_top 清成 None
            // (= 滚回顶部),窗口一放大/缩小列表就跳回第一行。用
            // reset_list_keep_scroll 保住当前位置。
            let n = self.settings_list.item_count();
            Self::reset_list_keep_scroll(&self.settings_list, n);
            let l = self.lib_list.item_count();
            Self::reset_list_keep_scroll(&self.lib_list, l);
            let q = self.queue_list.item_count();
            Self::reset_list_keep_scroll(&self.queue_list, q);
            // 记住窗口大小:最大化时是屏幕尺寸、最小化时是 0,都不算用户
            // 选的大小。拖拽缩放会连续变很多次,去抖后再写文件。
            if !resetting && !window.is_maximized() && size.0 >= 320.0 && size.1 >= 240.0 {
                self.settings.window_w = Some(size.0);
                self.settings.window_h = Some(size.1);
                self.queue_window_size_save(cx);
            }
        }
        let titlebar = div()
            .id("custom-titlebar")
            .flex_none()
            .flex()
            .h(px(34.0))
            .items_center()
            .bg(rgb(pal().panel))
            .text_color(rgb(pal().text))
            .child({
                // Windows 把这块标成标题栏后,拖动和双击最大化由系统完成。
                // 自己在鼠标回调里发 WM_NCLBUTTONDOWN 会重入窗口过程并闪退。
                let drag = div()
                    .flex_1()
                    .h_full()
                    .flex()
                    .items_center()
                    .px_3()
                    .text_sm()
                    .window_control_area(gpui::WindowControlArea::Drag)
                    .child("Aria");
                #[cfg(not(windows))]
                let drag = drag.on_mouse_down(gpui::MouseButton::Left, |event, window, _cx| {
                    if event.click_count >= 2 {
                        window.zoom_window();
                    } else {
                        window.start_window_move();
                    }
                });
                drag
            })
            .child(
                div()
                    .flex_none()
                    .flex()
                    .h_full()
                    .items_center()
                    .child(
                        div()
                            .id("minimize-window")
                            .flex()
                            .w(px(46.0))
                            .h_full()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(|this| this.bg(rgb(pal().ctl)))
                            .child("-")
                            .on_click(|_, window, _| window.minimize_window()),
                    )
                    .child(
                        div()
                            .id("zoom-window")
                            .flex()
                            .w(px(46.0))
                            .h_full()
                            .items_center()
                            .justify_center()
                            .window_control_area(gpui::WindowControlArea::Max)
                            .cursor_pointer()
                            .hover(|this| this.bg(rgb(pal().ctl)))
                            .child(if window.is_maximized() { "❐" } else { "□" })
                            .when(cfg!(not(windows)), |this| {
                                this.on_click(|_, window, _| window.zoom_window())
                            }),
                    )
                    .child(
                        div()
                            .id("close-window")
                            .flex()
                            .w(px(46.0))
                            .h_full()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(|this| this.bg(rgb(0xc42b3c)).text_color(rgb(0xffffff)))
                            .child("×")
                            .on_click(cx.listener(|this, _event, window, cx| {
                                if CLOSE_TO_TRAY.load(std::sync::atomic::Ordering::Relaxed) {
                                    this.hide_to_tray(cx);
                                } else if CLOSE_TO_MIN.load(std::sync::atomic::Ordering::Relaxed) {
                                    window.minimize_window();
                                } else if CLOSE_TO_EXIT.load(std::sync::atomic::Ordering::Relaxed) {
                                    this.quit_now();
                                } else {
                                    this.close_ask = true;
                                    this.close_remember = false;
                                    #[cfg(windows)]
                                    crate::win::set_ask_open(true);
                                    cx.notify();
                                }
                            })),
                    ),
            );

        let header = div()
            .flex_none()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .px_3()
            .py_2()
            .bg(rgb(pal().panel))
            // 左上角 logo(旧 Web UI 头部的 icon.png,38×38)
            .child(
                div().w(px(38.0)).h(px(38.0)).flex_none().child(
                    gpui::img(gpui::ImageSource::Image(self.logo.clone()))
                        .w_full()
                        .h_full()
                        .object_fit(gpui::ObjectFit::Contain),
                ),
            )
            // 标题 + 副标题竖排(与旧 UI 的 .titles 一致)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .justify_center()
                    .child(div().text_lg().child("Aria"))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(pal().dim))
                            .child(crate::t!("subtitle")),
                    ),
            )
            .child(div().flex_1())
            .child(div().text_xs().text_color(rgb(pal().dim)).child(self.status_line.clone()))
            // 正在播放玩家回放时在顶栏显示常驻状态标志（区分 stable/lazer、优化/原始 与 Mods）
            .children({
                let info = self.status.lock().ok().and_then(|st| {
                    st.replay_player
                        .clone()
                        .map(|p| (p, st.replay_classic, st.replay_fixed, st.replay_mods))
                });
                info.map(|(player, classic, fixed, mods)| {
                    let mode = if classic { "stable" } else { "lazer" };
                    let mut text = if fixed {
                        crate::tf!("fmt.replay_status_fixed", player = player, mode = mode)
                    } else {
                        crate::tf!("fmt.replay_status_raw", player = player, mode = mode)
                    };
                    if let Some(m) = replay_mods_label(mods) {
                        text.push_str(" · ");
                        text.push_str(&m);
                    }
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .px_2()
                        .py_0p5()
                        .rounded_full()
                        .bg(rgb(pal().accent))
                        .text_xs()
                        .text_color(rgb(0xffffff))
                        .whitespace_nowrap()
                        .child(text)
                })
            })
            // 运行状态靠右,紧挨「关于」左边
            .child({
                let running = self.child.is_some();
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .py_0p5()
                    .rounded_full()
                    .bg(if running { rgb(pal().ok_bg) } else { rgb(pal().ctl) })
                    .text_xs()
                    .text_color(if running { rgb(pal().ok_fg) } else { rgb(pal().dim) })
                    .child(if running { crate::t!("status.running") } else { crate::t!("status.stopped") })
            })
            .child(self.small_btn(crate::t!("ui.about"), cx, |this, cx| {
                this.about = true;
                cx.notify();
            }));

        // 左上角 tab 切换:播放列表 / 曲库 / 设置(与旧 UI 一致)
        let tabs = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_1()
            .px_2()
            .py_1()
            .bg(rgb(pal().panel))
            .child(self.tab(crate::tf!("fmt.tab_playlist", n = self.queue.len()), View::Queue, cx))
            .child(self.tab(crate::t!("tab.library").to_string(), View::Library, cx))
            .child(self.tab(crate::t!("tab.settings").to_string(), View::Settings, cx));

        let content = match self.view {
            View::Queue => self.queue_panel(cx).into_any_element(),
            View::Library => self.library_panel(cx).into_any_element(),
            View::Settings => self.settings_panel(cx).into_any_element(),
        };

        let body = div()
            .flex_1()
            .flex()
            .flex_row()
            .min_h(px(0.0))
            .child(
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .min_w(px(0.0))
                    .child(tabs)
                    .child(div().flex_1().min_h(px(0.0)).child(content)),
            )
            .child(self.side_panel(cx));

        let bar = div().flex_none().child(self.play_bar(cx));
        let toast = self.toast.clone();
        let mut root = div()
            .id("app-root")
            .on_mouse_down(gpui::MouseButton::Left, cx.listener(|this, _e, _w, cx| {
                if this.edit_armed {
                    this.edit_armed = false;
                } else if this.edit.is_some() {
                    this.commit_num_edit();
                    if this.edit.as_ref().is_some_and(|e| e.field == Field::Search) {
                        this.commit_edit();
                    }
                    // 捕获中途点了别处:丢掉草稿并恢复原来的注册
                    if this.edit.as_ref().is_some_and(|e| Self::is_hotkey(e.field)) {
                        this.edit = None;
                        this.apply_hotkeys();
                    }
                    cx.notify();
                }
            }))
            .on_mouse_move(cx.listener(|this, e: &gpui::MouseMoveEvent, _w, cx| {
                let dragging_field = this
                    .edit
                    .as_ref()
                    .filter(|ed| ed.dragging)
                    .map(|ed| ed.field);
                let Some(field) = dragging_field else { return };
                if e.pressed_button != Some(MouseButton::Left) {
                    if let Some(ed) = this.edit.as_mut() {
                        ed.dragging = false;
                    }
                    return;
                }
                let idx = this.hit_test_field(field, e.position.x);
                if let Some(ed) = this.edit.as_mut() {
                    if ed.field == field && ed.cursor != idx {
                        ed.move_to(idx, true);
                        cx.notify();
                    }
                }
            }))
            .on_mouse_up(
                gpui::MouseButton::Left,
                cx.listener(|this, _e, _w, _cx| {
                    if let Some(ed) = this.edit.as_mut() {
                        ed.dragging = false;
                    }
                }),
            )
            .size_full()
            .overflow_hidden()
            .flex()
            .flex_col()
            .bg(rgb(pal().bg))
            .text_color(rgb(pal().text))
            .child(titlebar)
            .child(header)
            .child(body)
            .child(bar);
        if let Some((msg, _)) = toast {
            root = root.child(
                div().px_3().py_1().bg(rgb(pal().toast_bg)).text_sm().text_color(rgb(pal().toast_fg)).child(msg),
            );
        }
        // 下拉菜单打开时垫一层全屏遮罩:点菜单外只关菜单,不穿透到下层
        // 按钮(菜单本身是 deferred,画在遮罩之上)。
        if self.open_menu.is_some() {
            root = root.child(self.menu_closer(cx));
        }
        if self.about {
            root = root.child(self.about_modal(cx));
        }
        if self.mods_dialog.is_some() {
            root = root.child(self.mods_modal(cx));
        }
        if self.overrides.is_some() {
            root = root.child(self.override_modal(cx));
        }
        if self.clear_confirm {
            root = root.child(self.clear_modal(cx));
        }
        if self.ov_clear_confirm {
            root = root.child(self.ov_clear_modal(cx));
        }
        if self.reset_confirm {
            root = root.child(self.reset_modal(cx));
        }
        #[cfg(windows)]
        {
            // 最小化/隐藏时窗口过程会把询问清掉。这里跟那个状态,避免还原后再画一帧。
            self.close_ask = crate::win::ask_open();
        }
        if self.close_ask {
            root = root.child(self.close_ask_modal(cx));
        }
        if self.quick_opts {
            root = root.child(self.quick_opts_modal(cx));
        }
        if self.ctx_multi || self.ctx.is_some() {
            root = root.child(gpui::deferred(self.ctx_menu(cx)).with_priority(30));
        }
        if self.edit_ctx.is_some() {
            root = root.child(gpui::deferred(self.edit_ctx_menu(cx)).with_priority(31));
        }
        if self.star_popup {
            root = root.child(self.star_popup_modal(cx));
        }
        // 缩放边:放在最后(最上层) —— 菜单/弹窗都画在窗口内部,只有贴边的
        // 几像素让给"拉窗口大小"。最大化时合成器本来就不让拉,跳过。
        #[cfg(not(windows))]
        if !window.is_maximized() {
            for grip in window_resize_grips() {
                root = root.child(grip);
            }
        }
        root
    }
}

impl App {
    fn tab(&self, label: impl Into<String>, view: View, cx: &mut Context<Self>) -> impl IntoElement {
        let label = label.into();
        let active = self.view == view;
        let id = format!("tab{:?}", view);
        div()
            .id(gpui::ElementId::Name(id.into()))
            .px_4()
            .py_2()
            .rounded_md()
            .bg(if active { rgb(pal().accent) } else { rgb(pal().ctl) })
            .text_sm()
            .child(label.clone())
            .on_click(cx.listener(move |this, _e, _w, cx| {
                this.view = view;
                cx.notify();
            }))
    }

    /// 下拉选择:按钮 + 点开的浮层(anchored,自动避让窗口边缘)。
    fn dropdown(
        &self,
        kind: DropKind,
        current: String,
        options: Vec<(String, String)>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        self.dropdown_w(kind, current, options, None, cx)
    }

    /// 带固定宽度的下拉:按钮宽度不随内容伸缩(超长文本单行省略)。
    fn dropdown_w(
        &self,
        kind: DropKind,
        current: String,
        options: Vec<(String, String)>,
        width: Option<f32>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let open = self.open_menu == Some(kind);
        let current_text = options
            .iter()
            .find(|(v, _)| *v == current)
            .map(|(_, l)| l.clone())
            .unwrap_or_else(|| current.clone());
        // 菜单高度 = 内容高度(选项固定 34px),最多 420px 后内部滚动;
        // 不用虚拟列表,避免状态残留导致高度与内容不一致。
        let menu = if open {
            let mut items: Vec<gpui::AnyElement> = Vec::new();
            for (value, text) in options.clone() {
                let v = value.clone();
                let selected = value == current;
                items.push(
                    div()
                        .id(gpui::ElementId::Name(format!("opt{kind:?}{value}").into()))
                        .w_full()
                        .h(px(34.0))
                        .flex()
                        .flex_row()
                        .items_center()
                        .px_3()
                        .text_sm()
                        .cursor_pointer()
                        .hover(|st| st.bg(rgb(pal().ctl_hover)))
                        .bg(if selected { rgb(pal().accent) } else { rgb(pal().panel) })
                        .text_color(if selected { rgb(0xffffff) } else { rgb(pal().text) })
                        .child(text)
                        .on_click(cx.listener(move |this, _e, _w, cx| {
                            this.pick(kind, v.clone());
                            this.open_menu = None;
                            cx.notify();
                        }))
                        .into_any_element(),
                );
            }
            // 播放条里的下拉向上展开,避免被窗口底部截断
            let open_up = matches!(
                kind,
                DropKind::QueueDiff | DropKind::Speed | DropKind::PlayMode
            );
            Some(
                div()
                    .absolute()
                    .left(px(0.0))
                    .map(|d| if open_up { d.bottom(px(36.0)) } else { d.top(px(26.0)) })
                    .child(
                        div()
                            .relative()
                            .w(px(240.0))
                            .flex()
                            .flex_col()
                            .rounded_md()
                            .overflow_hidden()
                            .border_1()
                            .border_color(rgb(pal().line))
                            .bg(rgb(pal().panel))
                            // 菜单面板挡住下层:GPUI 默认把所有命中元素都算
                            // hover,不加 occlude 会同时触发菜单下面的按钮。
                            .occlude()
                            .child(
                                div()
                                    .id(gpui::ElementId::Name(format!("ddmenu{kind:?}").into()))
                                    .w_full()
                                    .max_h(px(420.0))
                                    .overflow_y_scroll()
                                    .track_scroll(&self.menu_scroll)
                                    .on_scroll(cx.listener(|_t, _e, _w, cx| cx.notify()))
                                    .flex()
                                    .flex_col()
                                    .children(items),
                            )
                            .child(self.tracked_scrollbar("menu", &self.menu_scroll, cx)),
                    ),
            )
        } else {
            None
        };
        div()
            .relative()
            .flex()
            .flex_col()
            .child(
                div()
                    .id(gpui::ElementId::Name(format!("dd{kind:?}").into()))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .flex_none()
                    .map(|d| match width {
                        Some(w) => d.w(px(w)),
                        None => d,
                    })
                    // 定宽时单行省略:长文本不换行、不把按钮撑高
                    .when(width.is_some(), |d| d.whitespace_nowrap().text_ellipsis())
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .bg(rgb(pal().ctl))
                    .text_sm()
                    .cursor_pointer()
                    .hover(|st| st.bg(rgb(pal().ctl_hover)))
                    .overflow_hidden()
                    .child(format!("{} ▾", current_text))
                    .on_click(cx.listener(move |this, _e, _w, cx| {
                        this.open_menu = if this.open_menu == Some(kind) {
                            None
                        } else {
                            if kind == DropKind::Monitor {
                                this.monitors = monitor_choices();
                            }
                            Some(kind)
                        };
                        cx.notify();
                    })),
            )
            .children(menu.map(|m| gpui::deferred(m).with_priority(10)))
    }

    /// 下拉菜单的全屏点击遮罩:挡住下层控件(否则点空白/点菜单都会把
    /// 事件同时发给下面的按钮),点击任意位置只关闭菜单;滚轮仍可滚动。
    fn menu_closer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("dd-closer")
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .block_mouse_except_scroll()
            .on_any_mouse_down(cx.listener(|this, _e, _w, cx| {
                if this.open_menu.take().is_some() {
                    cx.notify();
                }
            }))
    }

    /// 下拉选中后应用。
    fn pick(&mut self, kind: DropKind, value: String) {
        match kind {
            DropKind::Collection => {
                self.settings.collection = if value.is_empty() { None } else { Some(value) };
                self.apply_filter();
            }
            DropKind::Source => {
                self.settings.source = value;
                self.spawn_library_load();
            }
            DropKind::Sort => {
                self.sort = match value.as_str() {
                    "title" => SortKey::Title,
                    "star" => SortKey::Star,
                    "artist" => SortKey::Artist,
                    "creator" => SortKey::Creator,
                    "size" => SortKey::Size,
                    "collection" => SortKey::CollectionOrder,
                    _ => SortKey::Added,
                };
                self.apply_filter();
            }
            DropKind::PlayMode => {
                self.settings.play_mode = match value.as_str() {
                    "single" => crate::playlist::PlayMode::SingleLoop,
                    "random" => crate::playlist::PlayMode::Random,
                    "shuffle" => crate::playlist::PlayMode::Shuffle,
                    _ => crate::playlist::PlayMode::ListOrder,
                };
                self.send(json!({"cmd": "set_loop",
                    "on": self.settings.play_mode == crate::playlist::PlayMode::SingleLoop}));
            }
            DropKind::Theme => {
                self.settings.theme_mode = value;
                apply_palette(self.settings.theme_mode != "light", &self.settings.accent);
            }
            DropKind::Accent => {
                self.settings.accent = value;
                apply_palette(self.settings.theme_mode != "light", &self.settings.accent);
            }
            DropKind::CloseAction => {
                self.settings.close_action = if value.is_empty() { None } else { Some(value) };
            }
            DropKind::Skin => {
                self.settings.skin = if value.is_empty() { None } else { Some(value) };
                self.send(json!({
                    "cmd": "set_skin",
                    "skin": self.resolve_skin(),
                    "force_colours": self.settings.force_skin_colours,
                }));
            }
            DropKind::Monitor => {
                self.settings.monitor = if value.is_empty() { None } else { Some(value) };
                self.send_monitor();
            }
            DropKind::AudioDevice => {
                self.settings.audio_device = if value.is_empty() { None } else { Some(value) };
                self.send(json!({"cmd": "set_audio_device", "id": self.settings.audio_device}));
            }
            DropKind::Upscale => {
                self.settings.upscale = value;
                self.send(json!({"cmd": "set_upscale", "mode": self.settings.upscale, "quality": self.settings.upscale_quality}));
            }
            DropKind::UpscaleQuality => {
                self.settings.upscale_quality = value;
                self.send(json!({"cmd": "set_upscale", "mode": self.settings.upscale, "quality": self.settings.upscale_quality}));
            }
            DropKind::VideoHwaccel => {
                self.settings.video_hwaccel = value;
                self.send(json!({"cmd": "set_video_hwaccel", "mode": self.settings.video_hwaccel}));
            }
            DropKind::Fps => {
                self.settings.fps = value.parse().unwrap_or(0);
                self.send(json!({"cmd": "set_fps", "fps": self.settings.fps}));
            }
            DropKind::QuickMods => {
                self.settings.quick_mods = value.parse().unwrap_or(0);
            }
            DropKind::Diff => {
                match value.as_str() {
                    "hardest" => self.settings.target_star = None,
                    "easiest" => self.settings.target_star = Some(-1.0),
                    // 切到「自定义星级」:用全局记住的上次自定义值
                    "custom" => {
                        let v = self.settings.custom_star_value();
                        self.settings.custom_star = Some(v);
                        self.settings.target_star = Some(v);
                    }
                    other => {
                        self.settings.target_star =
                            other.parse::<f64>().ok().filter(|v| *v > 0.0)
                    }
                }
            }
            DropKind::RenderMode => {
                self.settings.render_mode = value;
                // 运行中切换也要立刻下发,否则子进程还按旧模式走(改了没反应)
                self.send(json!({"cmd": "set_render_mode", "mode": self.settings.render_mode}));
                #[cfg(target_os = "linux")]
                self.sync_kde_wallpaper();
            }
            DropKind::Speed => {
                self.settings.speed = value.parse().unwrap_or(1.0);
                self.send(json!({"cmd": "set_speed", "x": self.settings.speed}));
            }
            DropKind::QueueDiff => {
                // 目标 = 正在预览的那首,其次是实际在放的那首,最后才退回 queue[pos]
                let target_set = self
                    .preview
                    .as_ref()
                    .map(|(id, _)| id.clone())
                    .or_else(|| self.settings.lazer_set.clone())
                    .or_else(|| self.queue.get(self.pos).map(|q| q.set_id.clone()));
                let qi = target_set
                    .as_ref()
                    .and_then(|id| self.queue.iter().position(|q| &q.set_id == id));
                let sha = if value.is_empty() { None } else { Some(value.clone()) };
                match qi {
                    // 在播放列表里:改那一行的难度并重播
                    Some(i) => {
                        if let Some(t) = self.queue.get_mut(i) {
                            t.sha2 = sha;
                        }
                        self.save_queue();
                        self.play_index(i);
                    }
                    // 只是曲库预览、还没进播放列表:直接用它开播(预览态随之清掉)
                    None => {
                        if let Some(id) = target_set {
                            self.play(&id, sha.as_deref(), self.settings.quick_mods);
                        }
                    }
                }
            }
            DropKind::OvStoryboard | DropKind::OvHitsound
            | DropKind::OvBeatmapHitsounds | DropKind::OvGameplayHidden
            | DropKind::OvReplayAutoFix => {
                if let Some(ed) = self.overrides.as_mut() {
                    let v = tri_value(&value);
                    match kind {
                        DropKind::OvStoryboard => ed.ov.storyboard = v,
                        DropKind::OvHitsound => ed.ov.hitsound = v,
                        DropKind::OvBeatmapHitsounds => ed.ov.beatmap_hitsounds = v,
                        DropKind::OvGameplayHidden => ed.ov.gameplay_hidden = v,
                        DropKind::OvReplayAutoFix => ed.ov.replay_auto_fix = v,
                        _ => {}
                    }
                }
            }
            DropKind::OvReplay => {
                if let Some(ed) = self.overrides.as_mut() {
                    ed.ov.set_replay_for(
                        ed.sha2.as_deref(),
                        (!value.is_empty()).then_some(value),
                    );
                }
            }
        }
        self.persist();
    }

    /// 竖向滚动条(按 offset/max_offset 换算,relative 定位不依赖像素高度)。
    fn scrollbar(&self, handle: &gpui::UniformListScrollHandle) -> impl IntoElement {
        let (frac, ratio) = {
            let st = handle.0.borrow();
            let off = f32::from(st.base_handle.offset().y);
            let max = f32::from(st.base_handle.max_offset().y);
            let view = f32::from(st.base_handle.bounds().size.height);
            let ratio = if view + max > 0.0 { (view / (view + max)).clamp(0.05, 1.0) } else { 1.0 };
            let frac = if max > 0.0 { (off / max).clamp(0.0, 1.0) } else { 0.0 };
            (frac, ratio)
        };
        div()
            .absolute()
            .top_0()
            .bottom_0()
            .right(px(2.0))
            .w(px(4.0))
            .rounded_full()
            .bg(rgb(pal().line2))
            .child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .h(gpui::relative(ratio))
                    .top(gpui::relative(frac * (1.0 - ratio)))
                    .rounded_full()
                    .bg(rgb(pal().thumb)),
            )
    }

    /// 传输图标按钮:实心/描边方框 + 悬停底色 + 路径图标(不依赖字体/emoji)。
    fn icon_btn(
        &self,
        id: &'static str,
        icon: TransportIcon,
        filled: bool,
        cx: &mut Context<Self>,
        f: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> impl IntoElement {
        let (bg, fg, hover, w) = if filled {
            // 播放/暂停:主题色圆钮 + 白图标
            (pal().accent, 0xffffff, pal().accent, 46.0)
        } else {
            (pal().ctl, pal().text, pal().ctl_hover, 38.0)
        };
        div()
            .id(gpui::ElementId::Name(format!("ib{id}").into()))
            .w(px(w))
            .h(px(28.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded_full()
            .bg(rgb(bg))
            .cursor_pointer()
            .hover(move |st| st.bg(rgb(hover)))
            .on_click(cx.listener(move |this, _e, _w, cx| {
                f(this, cx);
                cx.notify();
            }))
            .child(
                gpui::canvas(
                    |_b, _w, _cx| {},
                    move |b, _, w, _cx| {
                        if let Some(path) = transport_icon_path(icon, b) {
                            w.paint_path(path, rgb(fg));
                        }
                    },
                )
                .w(px(16.0))
                .h(px(16.0)),
            )
    }

    #[track_caller]
    fn small_btn(
        &self,
        label: impl Into<String>,
        cx: &mut Context<Self>,
        f: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> impl IntoElement {
        self.small_btn_w(label, None, cx, f)
    }

    /// 固定宽度的工具按钮(工具栏对齐用)。
    #[track_caller]
    fn small_btn_w(
        &self,
        label: impl Into<String>,
        width: Option<f32>,
        cx: &mut Context<Self>,
        f: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> impl IntoElement {
        self.small_btn_full(label, width, None, cx, f)
    }

    /// 同一个函数里渲染多行同名按钮时用:`key` 拼进 id,各行才互不抢点击。
    /// (只用 标签 + 调用点 做 id 时,`path_row` 的四个「浏览…」会共用一个 id,
    /// 表现就是只有第一行能点。)
    #[track_caller]
    fn small_btn_keyed(
        &self,
        label: impl Into<String>,
        key: impl Into<String>,
        width: Option<f32>,
        cx: &mut Context<Self>,
        f: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> impl IntoElement {
        self.small_btn_full(label, width, Some(key.into()), cx, f)
    }

    #[track_caller]
    fn small_btn_full(
        &self,
        label: impl Into<String>,
        width: Option<f32>,
        key: Option<String>,
        cx: &mut Context<Self>,
        f: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> impl IntoElement {
        let label = label.into();
        // 稳定且唯一的 id:标签 + 调用点(file:line)[+ 调用方给的 key]。只按
        // 标签命名时,同一帧里两个同名按钮(例如队列头的「清空」与清空确认框
        // 的「清空」)会共用交互状态:背景按钮在 capture 阶段把 pending 清掉,
        // 前面那个按钮的点击就丢了(表现为"点了没反应")。id 每帧变化同样会丢点击。
        let loc = std::panic::Location::caller();
        let id = match key {
            Some(k) => format!("btn::{}@{}:{}#{}", label, loc.file(), loc.line(), k),
            None => format!("btn::{}@{}:{}", label, loc.file(), loc.line()),
        };
        let mut btn = div()
            .id(gpui::ElementId::Name(id.into()))
            .px_3()
            .py_2()
            .rounded_md()
            .bg(rgb(pal().ctl))
            .text_sm()
            .cursor_pointer()
            .hover(|st| st.bg(rgb(pal().ctl_hover)))
            .child(label.clone());
        if let Some(w) = width {
            btn = btn
                .w(px(w))
                .flex_none()
                .flex()
                .flex_row()
                .items_center()
                .justify_center()
                .overflow_hidden();
        }
        btn
            .on_click(cx.listener(move |this, _e, _w, cx| {
                this.commit_num_edit();
                f(this, cx);
                cx.notify();
            }))
    }

    /// 危险操作按钮(退出/清空/恢复默认/清除个性设置):红底白字。
    #[track_caller]
    fn danger_btn(
        &self,
        label: impl Into<String>,
        cx: &mut Context<Self>,
        f: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> impl IntoElement {
        let label = label.into();
        let loc = std::panic::Location::caller();
        let id = format!("danger::{}@{}:{}", label, loc.file(), loc.line());
        div()
            .id(gpui::ElementId::Name(id.into()))
            .px_3()
            .py_2()
            .rounded_md()
            .bg(rgb(pal().danger))
            .text_color(rgb(0xffffff))
            .text_sm()
            .cursor_pointer()
            .hover(|st| st.bg(rgb(pal().danger_hover)))
            .child(label)
            .on_click(cx.listener(move |this, _e, _w, cx| {
                this.commit_num_edit();
                f(this, cx);
                cx.notify();
            }))
    }

    fn text_field(&self, field: Field, value: &str, width: f32, cx: &mut Context<Self>) -> impl IntoElement {
        let active = self.edit.as_ref().is_some_and(|e| e.field == field);
        let is_hotkey = Self::is_hotkey(field);
        let shown = if active {
            self.edit.as_ref().map(|e| e.buf.clone()).unwrap_or_default()
        } else {
            value.to_string()
        };
        let handle = self.focus.get(&field).cloned();

        if is_hotkey {
            let mut el = div()
                .id(gpui::ElementId::Name(format!("tf{field:?}").into()))
                .w(px(width))
                .px_2()
                .py_1()
                .rounded_md()
                .bg(rgb(pal().line2))
                .border_1()
                .border_color(if active { rgb(pal().accent) } else { rgb(pal().line) })
                .text_sm()
                .child(if active {
                    if shown.is_empty() {
                        // 捕获中:提示"按键",不是让你打字
                        crate::t!("field.capture").to_string()
                    } else {
                        format!("{}▏", shown)
                    }
                } else if shown.is_empty() {
                    crate::t!("field.unset").to_string()
                } else {
                    shown
                })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _e, window, cx| {
                        this.begin_edit(field, window, cx);
                        this.edit_armed = true;
                        cx.notify();
                    }),
                )
                .on_key_down(cx.listener(move |this, ev, _w, cx| {
                    this.on_key(field, ev, cx);
                }));
            if let Some(h) = handle {
                el = el.track_focus(&h);
            }
            return el;
        }

        let sel_range = if active {
            self.edit.as_ref().map(|e| e.selection()).unwrap_or(0..0)
        } else {
            0..0
        };
        let cursor = if active {
            self.edit.as_ref().map(|e| e.cursor).unwrap_or(shown.len())
        } else {
            shown.len()
        };
        let placeholder = if !active && shown.is_empty() {
            match field {
                Field::Search => crate::t!("btn.search").to_string(),
                _ => "…".to_string(),
            }
        } else {
            String::new()
        };
        let is_placeholder = !active && shown.is_empty();
        let display_text = if is_placeholder { placeholder } else { shown };
        let text_color = if is_placeholder {
            gpui::Hsla::from(rgb(pal().dim))
        } else {
            gpui::Hsla::from(rgb(pal().text))
        };
        let accent = pal().accent;
        let sel_bg = rgba((accent << 8) | 0x55);
        let caret_color = rgb(accent);
        let layouts = self.text_layouts.clone();

        let text_canvas = gpui::canvas(
            move |bounds, window, _cx| {
                let style = window.text_style();
                let font_size = style.font_size.to_pixels(window.rem_size());
                let shaped = if display_text.is_empty() {
                    None
                } else {
                    let run = gpui::TextRun {
                        len: display_text.len(),
                        font: style.font(),
                        color: text_color,
                        background_color: None,
                        underline: None,
                        strikethrough: None,
                    };
                    Some(window.text_system().shape_line(
                        display_text.clone().into(),
                        font_size,
                        &[run],
                        None,
                    ))
                };
                let mut scroll_x = layouts
                    .borrow()
                    .get(&field)
                    .map(|l| l.scroll_x)
                    .unwrap_or(0.0);
                let view_w: f32 = bounds.size.width.into();
                if active {
                    if let Some(line) = &shaped {
                        let line_w: f32 = line.width.into();
                        let caret_x: f32 = line.x_for_index(cursor).into();
                        if line_w <= view_w {
                            scroll_x = 0.0;
                        } else {
                            let margin = 2.0_f32;
                            if caret_x - scroll_x > view_w - margin {
                                scroll_x = (caret_x - (view_w - margin)).max(0.0);
                            } else if caret_x < scroll_x {
                                scroll_x = caret_x.max(0.0);
                            }
                            let max_scroll = (line_w - view_w + margin).max(0.0);
                            scroll_x = scroll_x.clamp(0.0, max_scroll);
                        }
                    } else {
                        scroll_x = 0.0;
                    }
                } else {
                    scroll_x = 0.0;
                }
                layouts.borrow_mut().insert(
                    field,
                    TextFieldLayout {
                        bounds,
                        line: if is_placeholder { None } else { shaped.clone() },
                        scroll_x,
                    },
                );
                (shaped, scroll_x)
            },
            move |bounds, (shaped, scroll_x), window, cx| {
                let line_height = window.line_height();
                let text_y = bounds.origin.y + ((bounds.size.height - line_height) * 0.5).max(px(0.0));
                let origin = gpui::point(bounds.origin.x - px(scroll_x), text_y);
                window.with_content_mask(Some(gpui::ContentMask { bounds }), |window| {
                    if active && sel_range.start < sel_range.end {
                        if let Some(line) = &shaped {
                            let x0 = (bounds.origin.x + line.x_for_index(sel_range.start) - px(scroll_x))
                                .max(bounds.origin.x);
                            let x1 = (bounds.origin.x + line.x_for_index(sel_range.end) - px(scroll_x))
                                .min(bounds.origin.x + bounds.size.width);
                            if x1 > x0 {
                                window.paint_quad(gpui::fill(
                                    gpui::Bounds::from_corners(
                                        gpui::point(x0, bounds.origin.y + px(1.0)),
                                        gpui::point(x1, bounds.origin.y + bounds.size.height - px(1.0)),
                                    ),
                                    sel_bg,
                                ));
                            }
                        }
                    }
                    if let Some(line) = &shaped {
                        let _ = line.paint(origin, line_height, gpui::TextAlign::Left, None, window, cx);
                    }
                    if active {
                        let cx_off = shaped
                            .as_ref()
                            .map(|line| line.x_for_index(cursor))
                            .unwrap_or(px(0.0));
                        let caret_x = (bounds.origin.x + cx_off - px(scroll_x))
                            .clamp(bounds.origin.x, bounds.origin.x + bounds.size.width - px(1.5));
                        let caret_h = (bounds.size.height - px(4.0)).max(px(12.0));
                        let caret_y = bounds.origin.y + (bounds.size.height - caret_h) * 0.5;
                        window.paint_quad(gpui::fill(
                            gpui::Bounds::new(
                                gpui::point(caret_x, caret_y),
                                gpui::size(px(1.5), caret_h),
                            ),
                            caret_color,
                        ));
                    }
                });
            },
        )
        .w_full()
        .h(px(20.0));

        let mut el = div()
            .id(gpui::ElementId::Name(format!("tf{field:?}").into()))
            .w(px(width))
            .px_2()
            .py_1()
            .rounded_md()
            .bg(rgb(pal().line2))
            .border_1()
            .border_color(if active { rgb(pal().accent) } else { rgb(pal().line) })
            .text_sm()
            .overflow_hidden()
            .cursor(gpui::CursorStyle::IBeam)
            .child(text_canvas)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, e: &gpui::MouseDownEvent, window, cx| {
                    this.edit_ctx = None;
                    let was_active = this.edit.as_ref().is_some_and(|ed| ed.field == field);
                    if !was_active {
                        this.begin_edit(field, window, cx);
                    } else if let Some(h) = this.focus.get(&field) {
                        window.focus(h, cx);
                    }
                    let idx = this.hit_test_field(field, e.position.x);
                    if let Some(ed) = this.edit.as_mut() {
                        if ed.field == field {
                            if e.click_count >= 3 {
                                ed.select_all();
                                ed.dragging = false;
                            } else if e.click_count == 2 {
                                ed.select_word_at(idx);
                                ed.dragging = false;
                            } else {
                                ed.move_to(idx, e.modifiers.shift);
                                ed.dragging = true;
                            }
                        }
                    }
                    this.edit_armed = true;
                    cx.notify();
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, e: &gpui::MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.ctx = None;
                    this.ctx_multi = false;
                    let was_active = this.edit.as_ref().is_some_and(|ed| ed.field == field);
                    if !was_active {
                        this.begin_edit(field, window, cx);
                        let idx = this.hit_test_field(field, e.position.x);
                        if let Some(ed) = this.edit.as_mut() {
                            if ed.field == field {
                                ed.move_to(idx, false);
                            }
                        }
                    } else {
                        if let Some(h) = this.focus.get(&field) {
                            window.focus(h, cx);
                        }
                        let has_sel = this
                            .edit
                            .as_ref()
                            .is_some_and(|ed| ed.field == field && ed.has_selection());
                        if !has_sel {
                            let idx = this.hit_test_field(field, e.position.x);
                            if let Some(ed) = this.edit.as_mut() {
                                if ed.field == field {
                                    ed.move_to(idx, false);
                                }
                            }
                        }
                    }
                    this.edit_armed = true;
                    this.edit_ctx = Some(EditCtxMenu {
                        field,
                        pos: (e.position.x.into(), e.position.y.into()),
                    });
                    cx.notify();
                }),
            )
            .on_key_down(cx.listener(move |this, ev, _w, cx| {
                this.on_key(field, ev, cx);
            }));
        if let Some(h) = handle {
            el = el.track_focus(&h);
        }
        el
    }

    fn library_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let toolbar = div()
            .flex()
            .flex_col()
            .px_3()
            .py_2()
            .gap_1()
            .bg(rgb(pal().panel))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(self.text_field(Field::Search, &self.search.clone(), 240.0, cx))
                    .child(self.dropdown_w(
                        DropKind::Sort,
                        match self.sort {
                            SortKey::Added => "added",
                            SortKey::Title => "title",
                            SortKey::Star => "star",
                            SortKey::Artist => "artist",
                            SortKey::Creator => "creator",
                            SortKey::Size => "size",
                            SortKey::CollectionOrder => "collection",
                        }
                        .to_string(),
                        vec![
                            ("added".into(), crate::t!("sort.added").into()),
                            ("artist".into(), crate::t!("sort.artist").into()),
                            ("title".into(), crate::t!("sort.title").into()),
                            ("creator".into(), crate::t!("sort.creator").into()),
                            ("star".into(), crate::t!("sort.star").into()),
                            ("size".into(), crate::t!("sort.size").into()),
                            ("collection".into(), crate::t!("sort.collection").into()),
                        ],
                        None,
                        cx,
                    ))
                    .child(self.small_btn(if self.desc { crate::t!("sort.desc") } else { crate::t!("sort.asc") }, cx, |this, _| {
                        this.desc = !this.desc;
                        this.apply_filter();
                    }))
                    .child({
                        // 有过滤才高亮:默认(★0–∞)不高亮,和普通按钮一致
                        let filtering = self.star_min > 0.0 || self.star_max > 0.0;
                        let label = if self.star_max > 0.0 {
                            format!("★{:.1} – {:.1}", self.star_min, self.star_max)
                        } else {
                            format!("★{:.1} – ∞", self.star_min)
                        };
                        div()
                            .id("star-filter")
                            .w(px(120.0))
                            .flex_none()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_center()
                            .px_3()
                            .py_2()
                            .rounded_md()
                            .cursor_pointer()
                            .hover(|st| st.bg(rgb(pal().ctl_hover)))
                            .bg(if filtering { rgb(pal().accent) } else { rgb(pal().ctl) })
                            .text_color(if filtering { rgb(0xffffff) } else { rgb(pal().text) })
                            .text_sm()
                            .child(label)
                            .on_click(cx.listener(|this, _e, _w, cx| {
                                this.star_popup = !this.star_popup;
                                if this.star_popup {
                                    this.star_draft = (this.star_min, this.star_max);
                                }
                                cx.notify();
                            }))
                    })
                    .child(self.small_btn(crate::t!("btn.refresh"), cx, |this, _| this.spawn_library_load()))
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .id("sb-toggle")
                            .w(px(104.0))
                            .flex_none()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_center()
                            .px_3()
                            .py_2()
                            .rounded_md()
                            .cursor_pointer()
                            .hover(|st| st.bg(rgb(pal().ctl_hover)))
                            .bg(if self.sb_only { rgb(pal().accent) } else { rgb(pal().ctl) })
                            .text_color(if self.sb_only { rgb(0xffffff) } else { rgb(pal().text) })
                            .text_sm()
                            .child(crate::t!("library.sb_only"))
                            .on_click(cx.listener(|this, _e, _w, cx| {
                                this.sb_only = !this.sb_only;
                                this.settings.sb_only = this.sb_only;
                                this.apply_filter();
                                this.persist();
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("rp-toggle")
                            .w(px(104.0))
                            .flex_none()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_center()
                            .px_3()
                            .py_2()
                            .rounded_md()
                            .cursor_pointer()
                            .hover(|st| st.bg(rgb(pal().ctl_hover)))
                            .bg(if self.replay_only { rgb(pal().accent) } else { rgb(pal().ctl) })
                            .text_color(if self.replay_only { rgb(0xffffff) } else { rgb(pal().text) })
                            .text_sm()
                            .child(crate::t!("library.replay_only"))
                            .on_click(cx.listener(|this, _e, _w, cx| {
                                this.replay_only = !this.replay_only;
                                this.apply_filter();
                                cx.notify();
                            })),
                    )
                    .child(self.dropdown_w(DropKind::Collection, self.settings.collection.clone().unwrap_or_default(), {
                            let mut opts = vec![("".to_string(), crate::t!("library.all_maps").to_string())];
                            opts.extend(self.collections.iter().map(|c| (c.clone(), c.clone())));
                            opts
                        }, Some(152.0), cx))

                    .child(self.small_btn(crate::t!("btn.add_all"), cx, |this, _| {
                        // 与旧版一致:不直接入列,先弹确认框(数量 + mods)
                        let n = this.rows.len();
                        if n == 0 {
                            this.toast(crate::t!("library.no_match"));
                            return;
                        }
                        this.mods_dialog = Some(ModsDialog {
                            set_id: String::new(),
                            sha2: None,
                            mods: 0,
                            queue_index: None,
                            bulk: None,
                            batch: Some(n),
                            // 默认跟当前「难度」设置一致,可在弹窗里改;优先选用有回放默认勾选
                            batch_diff: match this.settings.target_star {
                                None => BatchDiff::Hardest,
                                Some(t) if t < 0.0 => BatchDiff::Easiest,
                                Some(t) => BatchDiff::Custom(t.clamp(0.5, 12.0)),
                            },
                            prefer_replay: true,
                        });
                    })),
            );

        // 虚拟列表:行 + 展开的难度块各占一项。
        // 这里用算术映射代替"每帧重建 Vec<item>":曲库几万首时,以前每帧都要
        // 分配并填充一遍 items,白白吃掉帧预算。
        let exp_row = self.expanded_row.filter(|i| *i < self.rows.len());
        let item_count = self.rows.len() + usize::from(exp_row.is_some());
        if self.lib_list.item_count() != item_count {
            // 展开/收起难度块会改变条数:保位置,别把曲库滚回开头
            Self::reset_list_keep_scroll(&self.lib_list, item_count);
        }
        let entity = cx.entity();
        let list = gpui::list(self.lib_list.clone(), move |ix, w, cx| {
            let app = entity.read(cx);
            let (ri, is_chips) = match exp_row {
                // 展开行的下一项是难度块
                Some(k) if ix == k + 1 => (k, true),
                // 它之后的项整体后移一位
                Some(k) if ix > k + 1 => (ix - 1, false),
                _ => (ix, false),
            };
            let Some(row) = app.rows.get(ri) else {
                return div().into_any_element();
            };
            if is_chips {
                Self::lib_chips_el(app, &entity, &row.set_id)
            } else {
                Self::lib_row_el(app, &entity, w, row)
            }
        })
        .w_full()
        .h_full()
        .min_h(px(0.0));
        let list = div()
            .relative()
            .flex_1()
            .min_h(px(0.0))
            .on_scroll(cx.listener(|_t, _e, _w, cx| cx.notify()))
            .child(list)
            .child(self.lib_scrollbar(cx));
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(toolbar)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .justify_between()
                    .px_3()
                    .py_1()
                    .text_sm()
                    .text_color(rgb(pal().dim))
                    .child(crate::tf!(
                        "fmt.library_shown",
                        source = if self.settings.source == "stable" { "osu!stable" } else { "osu!lazer" },
                        shown = self.rows.len(),
                        total = self.all_rows.len()
                    ))
                    .child(
                        self.settings
                            .lazer_dir
                            .clone()
                            .or_else(|| self.settings.stable_dir.clone())
                            .or_else(|| {
                                self.probe_lazer_root
                                    .as_ref()
                                    .map(|p| p.to_string_lossy().into_owned())
                            })
                            .unwrap_or_default(),
                    ),
            )
            .child(list)
    }

    /// 普通滚动容器的跟随型滚动条(轮滚时刷新)。
    /// 自绘滚动条(设置页 / 关于页 / 菜单列表共用),可拖拽、带悬停过渡。
    ///
    /// **gpui 的滚动偏移是负值**:顶部 = 0,越往下越接近 `-max_offset`。所以滑块
    /// 位置必须用 `-offset / max` 换算;以前直接拿 `offset` 当正值算,结果永远是
    /// 0,滑块一直贴在顶端 —— 拖动时内容在动、条不动,看起来就是"滚动条不滚动"。
    fn tracked_scrollbar(
        &self,
        id: &'static str,
        h: &gpui::ScrollHandle,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let max: f32 = h.max_offset().y.into();
        let view: f32 = h.bounds().size.height.into();
        // 不需要滚动(或还没量出高度):不画条,也不留 1px 缝隙
        if max <= 0.5 {
            return div()
                .id(gpui::ElementId::Name(format!("sb{id}hidden").into()))
                .into_any_element();
        }
        // 滑块高度占比;内容比视口短时退化成整条
        let ratio = (view / (view + max)).clamp(0.08, 1.0);
        // 顶部 0 → 底部 1(注意 gpui 的 offset 是负值)
        let frac = scroll_frac(f32::from(h.offset().y), max);

        let hot = self.sb_hover.get() == Some(id);
        let dur = Duration::from_millis(140);
        let (idle, accent) = (pal().thumb, pal().accent);

        // 像素 → 滚动偏移(负值,和 gpui 内部一致;句柄按值捕获,供 'static 回调使用)
        let h_seek = h.clone();
        let seek = move |track_top: f32, track_h: f32, pointer_y: f32| {
            let max: f32 = h_seek.max_offset().y.into();
            let view: f32 = h_seek.bounds().size.height.into();
            if max <= 0.0 {
                return;
            }
            let r = (view / (view + max)).clamp(0.08, 1.0);
            let thumb_h = track_h * r;
            let rel = (pointer_y - track_top - thumb_h / 2.0)
                .clamp(0.0, (track_h - thumb_h).max(0.0));
            let f = if track_h - thumb_h > 0.0 {
                rel / (track_h - thumb_h)
            } else {
                0.0
            };
            h_seek.set_offset(gpui::point(px(0.0), px(-f * max)));
        };

        let thumb = div()
            .id(gpui::ElementId::Name(format!("sbth{id}").into()))
            .absolute()
            .left(px(2.0))
            .right(px(2.0))
            .h(gpui::relative(ratio))
            // top 用比例定位:轨道高度随窗口变化也不用重新算像素
            .top(gpui::relative(frac * (1.0 - ratio)))
            .rounded_full()
            .bg(rgb(idle))
            // 悬停:提亮 + 加宽(动画只挂在滑块上,轨道 id 保持稳定,不打断拖拽)
            .with_animation(
                gpui::ElementId::Name(format!("sbth{id}-{hot}").into()),
                gpui::Animation::new(dur).with_easing(gpui::ease_in_out),
                move |el, t| {
                    let c = if hot {
                        lerp_rgb(idle, accent, t)
                    } else {
                        lerp_rgb(accent, idle, t)
                    };
                    let inset = if hot { 2.0 - t } else { 1.0 + t };
                    el.bg(rgb(c)).left(px(inset)).right(px(inset))
                },
            );

        div()
            .id(gpui::ElementId::Name(format!("sb{id}").into()))
            .absolute()
            .right(px(2.0))
            .top_0()
            .bottom_0()
            .w(px(10.0))
            .rounded_full()
            .bg(rgb(pal().line2))
            .cursor_pointer()
            // 盖在内容上:拖/点滚动条时不要误触下面的控件
            .occlude()
            .on_hover(cx.listener(move |this, hovered: &bool, _w, cx| {
                let next = if *hovered { Some(id) } else { None };
                if next.is_none() && cx.has_active_drag() {
                    // 拖动中指针滑出轨道:不要清高亮,松手后由 poll 收尾
                    this.sb_sticky.set(Some(id));
                    return;
                }
                this.sb_sticky.set(None);
                if this.sb_hover.get() != next && (next.is_some() || this.sb_hover.get() == Some(id)) {
                    this.sb_hover.set(next);
                    cx.notify();
                }
            }))
            // 按住拖动:整条轨道都是热区(点一下不拖不会有位移,和系统滚动条一致)
            .on_drag(ScrollBarDrag(id), |_, _, _, cx| cx.new(|_| DragGhost))
            .on_drag_move::<ScrollBarDrag>(cx.listener(move |this, e: &gpui::DragMoveEvent<ScrollBarDrag>, _w, cx| {
                if e.drag(cx).0 != id {
                    return;
                }
                let track_h: f32 = e.bounds.size.height.into();
                if track_h <= 0.0 {
                    return;
                }
                // 拖动期间保持高亮
                if this.sb_hover.get() != Some(id) {
                    this.sb_hover.set(Some(id));
                }
                // 不节流:每个移动事件都立即生效(界面刷新由逐帧渲染驱动)
                seek(
                    f32::from(e.bounds.origin.y),
                    track_h,
                    f32::from(e.event.position.y),
                );
                cx.notify();
            }))
            .child(thumb)
            .into_any_element()
    }

    /// 通用固定行高 `ListState` 滚动条(可拖拽,`O(1)` 逻辑坐标映射)。
    fn list_scrollbar(
        &self,
        state: &gpui::ListState,
        row_h: f32,
        id: &'static str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let geom = VirtualListGeom {
            item_count: state.item_count(),
            row_h,
            special: None,
        };
        let view: f32 = state.viewport_bounds().size.height.into();
        let max = geom.max_scroll(view);
        if view <= 0.5 || max <= 0.5 {
            return div()
                .id(gpui::ElementId::Name(format!("bar{id}hidden").into()))
                .into_any_element();
        }
        let ratio = (view / (view + max)).clamp(0.08, 1.0);
        let top = state.logical_scroll_top();
        let cur = geom.offset_to_px(top.item_ix, f32::from(top.offset_in_item));
        let frac = (cur / max).clamp(0.0, 1.0);
        let hot = self.sb_hover.get() == Some(id);
        let dur = Duration::from_millis(140);
        let (idle, accent) = (pal().thumb, pal().accent);

        // 指针 → 逻辑索引 `O(1)` 跳转,不触发全表预测量
        let st = state.clone();
        let seek = move |track_top: f32, track_h: f32, pointer_y: f32| {
            seek_virtual_list(
                &st,
                VirtualListGeom {
                    item_count: st.item_count(),
                    row_h,
                    special: None,
                },
                track_top,
                track_h,
                pointer_y,
            );
        };

        let thumb = div()
            .id(gpui::ElementId::Name(format!("th{id}").into()))
            .absolute()
            .left(px(2.0))
            .right(px(2.0))
            .h(gpui::relative(ratio))
            .top(gpui::relative(frac * (1.0 - ratio)))
            .rounded_full()
            .bg(rgb(idle))
            // 悬停:提亮 + 加宽(动画只挂在滑块上,轨道 id 保持稳定,不打断拖拽)
            .with_animation(
                gpui::ElementId::Name(format!("th{id}-{hot}").into()),
                gpui::Animation::new(dur).with_easing(gpui::ease_in_out),
                move |el, t| {
                    let c = if hot {
                        lerp_rgb(idle, accent, t)
                    } else {
                        lerp_rgb(accent, idle, t)
                    };
                    let inset = if hot { 2.0 - t } else { 1.0 + t };
                    el.bg(rgb(c)).left(px(inset)).right(px(inset))
                },
            );

        div()
            .id(gpui::ElementId::Name(format!("bar{id}").into()))
            .absolute()
            .right(px(2.0))
            .top_0()
            .bottom_0()
            .w(px(10.0))
            .rounded_full()
            .bg(rgb(pal().line2))
            .cursor_pointer()
            // 滚动条盖在行上:挡住点击,避免拖滚动条时误触下面的行
            .occlude()
            .on_hover(cx.listener(move |this, hovered: &bool, _w, cx| {
                let next = if *hovered { Some(id) } else { None };
                if next.is_none() && cx.has_active_drag() {
                    // 拖动中指针滑出轨道:保留高亮,松手后由 poll 收尾
                    this.sb_sticky.set(Some(id));
                    return;
                }
                this.sb_sticky.set(None);
                if this.sb_hover.get() != next && (next.is_some() || this.sb_hover.get() == Some(id)) {
                    this.sb_hover.set(next);
                    cx.notify();
                }
            }))
            // 整条轨道都能拖(不只滑块)
            .on_drag(ListBarDrag, |_, _, _, cx| cx.new(|_| DragGhost))
            .on_drag_move::<ListBarDrag>(cx.listener(move |this, e: &gpui::DragMoveEvent<ListBarDrag>, _w, cx| {
                let track_h: f32 = e.bounds.size.height.into();
                if track_h <= 0.0 {
                    return;
                }
                // 拖动期间保持高亮(指针可能已经滑出轨道)
                if this.sb_hover.get() != Some(id) {
                    this.sb_hover.set(Some(id));
                }
                seek(
                    f32::from(e.bounds.origin.y),
                    track_h,
                    f32::from(e.event.position.y),
                );
                cx.notify();
            }))
            .child(thumb)
            .into_any_element()
    }

    /// 曲库虚拟列表的 `O(1)` 几何参数:所有谱面行等高 `LIB_ROW_H`,最多 1 个展开难度块变高。
    fn lib_list_geom(&self) -> VirtualListGeom {
        let item_count = self.lib_list.item_count();
        let special = self
            .expanded_row
            .filter(|i| *i < self.rows.len())
            .and_then(|k| {
                let six = k + 1;
                if six >= item_count {
                    return None;
                }
                if let Some(b) = self.lib_list.bounds_for_item(six) {
                    let h: f32 = b.size.height.into();
                    if h > 0.5 {
                        self.lib_chips_h.set(h);
                    }
                }
                Some((six, self.lib_chips_h.get()))
            });
        VirtualListGeom {
            item_count,
            row_h: LIB_ROW_H,
            special,
        }
    }

    /// 曲库虚拟列表滚动条:可拖拽 + 悬停加宽提亮(`O(1)` 逻辑坐标映射,直接一步拉到底)。
    fn lib_scrollbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let geom = self.lib_list_geom();
        let view: f32 = self.lib_list.viewport_bounds().size.height.into();
        let max = geom.max_scroll(view);
        if view <= 0.5 || max <= 0.5 {
            return div()
                .id(gpui::ElementId::Name("libbarhidden".into()))
                .into_any_element();
        }
        let ratio = (view / (view + max)).clamp(0.08, 1.0);
        let top = self.lib_list.logical_scroll_top();
        let cur = geom.offset_to_px(top.item_ix, f32::from(top.offset_in_item));
        let frac = (cur / max).clamp(0.0, 1.0);
        let hot = self.sb_hover.get() == Some("lib");
        let dur = Duration::from_millis(140);
        let (idle, accent) = (pal().thumb, pal().accent);

        let thumb = div()
            .id("libthumb")
            .absolute()
            .left(px(2.0))
            .right(px(2.0))
            .h(gpui::relative(ratio))
            .top(gpui::relative(frac * (1.0 - ratio)))
            .rounded_full()
            .bg(rgb(idle))
            .with_animation(
                gpui::ElementId::Name(format!("libthumb-{hot}").into()),
                gpui::Animation::new(dur).with_easing(gpui::ease_in_out),
                move |el, t| {
                    let c = if hot {
                        lerp_rgb(idle, accent, t)
                    } else {
                        lerp_rgb(accent, idle, t)
                    };
                    let inset = if hot { 2.0 - t } else { 1.0 + t };
                    el.bg(rgb(c)).left(px(inset)).right(px(inset))
                },
            );

        div()
            .id("libbar")
            .absolute()
            .right(px(2.0))
            .top_0()
            .bottom_0()
            .w(px(10.0))
            .rounded_full()
            .bg(rgb(pal().line2))
            .cursor_pointer()
            .occlude()
            .on_hover(cx.listener(|this, hovered: &bool, _w, cx| {
                let next = if *hovered { Some("lib") } else { None };
                if next.is_none() && cx.has_active_drag() {
                    // 拖动中指针滑出轨道:保留高亮,松手后由 poll 收尾
                    this.sb_sticky.set(Some("lib"));
                    return;
                }
                this.sb_sticky.set(None);
                if this.sb_hover.get() != next
                    && (next.is_some() || this.sb_hover.get() == Some("lib"))
                {
                    this.sb_hover.set(next);
                    cx.notify();
                }
            }))
            // 整条轨道都能拖(不只滑块)
            .on_drag(LibBarDrag, |_, _, _, cx| cx.new(|_| DragGhost))
            .on_drag_move::<LibBarDrag>(cx.listener(move |this, e: &gpui::DragMoveEvent<LibBarDrag>, _w, cx| {
                let track_h: f32 = e.bounds.size.height.into();
                if track_h <= 0.0 {
                    return;
                }
                // 拖动期间保持高亮
                if this.sb_hover.get() != Some("lib") {
                    this.sb_hover.set(Some("lib"));
                }
                let g = this.lib_list_geom();
                seek_virtual_list(
                    &this.lib_list,
                    g,
                    f32::from(e.bounds.origin.y),
                    track_h,
                    f32::from(e.event.position.y),
                );
                cx.notify();
            }))
            .child(thumb)
            .into_any_element()
    }

    fn lib_row_el(
        app: &App,
        entity: &gpui::Entity<App>,
        window: &mut Window,
        r: &Row,
    ) -> gpui::AnyElement {
        let set_id = r.set_id.clone();
        let previewing = app.preview.as_ref().is_some_and(|(id, _)| id == &set_id);
        let expanded = app.expanded.as_deref() == Some(set_id.as_str());
        let cover = app.thumb_of_in(window, &set_id);
        let e1 = entity.clone();
        let e2 = entity.clone();
        let e3 = entity.clone();
        let e4 = entity.clone();
        let sid1 = set_id.clone();
        let sid2 = set_id.clone();
        let sid3 = set_id.clone();
        let sid4 = set_id.clone();
        div()
            .id(gpui::ElementId::Name(set_id.clone().into()))
            .relative()
            .w_full()
            .h(px(LIB_ROW_H))
            .overflow_hidden()
            .bg(if previewing { rgb(pal().tint_preview) } else { rgb(pal().bg) })
            .hover(|st| st.bg(rgb(pal().row_hover)))
            .border_b_1()
            .border_color(rgb(pal().line2))
            .on_mouse_down(gpui::MouseButton::Left, move |ev: &gpui::MouseDownEvent, _w, cx| {
                let _ = e1.update(cx, |this, cx| {
                    if ev.click_count >= 2 {
                        // 双击行的「其余部分」= 在右侧预览这首(不开播、不打断当前播放);
                        // 双击曲子 = 播放(或按设置加入播放列表);
                        // 展开箭头已 stop_propagation,双击它不会走到这里
                        this.preview = None;
                        if this.settings.dblclick_add {
                            this.add_to_queue(&sid1);
                        } else {
                            this.play(&sid1, None, this.settings.quick_mods);
                        }
                    } else {
                        this.preview_set(&sid1, None);
                    }
                    cx.notify();
                });
            })
            .on_mouse_down(gpui::MouseButton::Right, move |_e: &gpui::MouseDownEvent, _w, cx| {
                let _ = e2.update(cx, |this, cx| {
                    this.mods_dialog = Some(ModsDialog {
                        set_id: sid2.clone(),
                        sha2: None,
                        mods: this.settings.quick_mods,
                        queue_index: None,
                        bulk: None,
                        batch: None,
                        batch_diff: BatchDiff::Hardest,
                        prefer_replay: this.settings.prefer_replay_diff,
                    });
                    cx.notify();
                });
            })
            .flex()
            .flex_row()
            .items_center()
            .gap_3()
            .pl(px(14.0))
            .pr(px(8.0))
            .py_2()
            .child(
                div()
                    .id(gpui::ElementId::Name(format!("cv{}", r.set_id).into()))
                    .flex_none()
                    .w(px(56.0))
                    .h(px(56.0))
                    .overflow_hidden()
                    .rounded_md()
                    .on_mouse_down(gpui::MouseButton::Left, move |_e: &gpui::MouseDownEvent, _w, cx| {
                        let _ = e3.update(cx, |this, cx| {
                            if this.settings.quick_add {
                                this.add_to_queue(&sid3);
                            } else {
                                this.preview_set(&sid3, None);
                            }
                            cx.notify();
                        });
                    })
                    .child(match cover {
                        Some(img) => gpui::img(gpui::ImageSource::Render(img))
                            .w_full()
                            .h_full()
                            .object_fit(gpui::ObjectFit::Cover)
                            .rounded_md()
                            .into_any_element(),
                        None => div()
                            .w_full()
                            .h_full()
                            .rounded_md()
                            .bg(rgb(pal().line2))
                            .into_any_element(),
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .justify_center()
                    .flex_1()
                    .min_w(px(0.0))
                    .pr(px(40.0))
                    .overflow_hidden()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(status_badge(r.status))
                            .child(
                                div()
                                    .text_base()
                                    .overflow_hidden()
                                    .min_w(px(0.0))
                                    .child(r.title.clone()),
                            )
                            .children(if r.diffs > 1 {
                                Some(star_badge(r.star_lo))
                            } else {
                                None
                            })
                            .children(if r.diffs > 1 && r.star_lo < r.star {
                                Some(div().text_xs().text_color(rgb(pal().dim)).child("–"))
                            } else {
                                None
                            })
                            .child(star_badge(r.star))
                            .children(if r.has_replay {
                                Some(
                                    div()
                                        .flex_none()
                                        .px_1()
                                        .py(px(0.5))
                                        .rounded_sm()
                                        .bg(rgb(pal().accent))
                                        .text_xs()
                                        .text_color(rgb(0xffffff))
                                        .child("RP"),
                                )
                            } else {
                                None
                            }),
                    )
                    .child(
                        div()
                            .text_sm()
                            .overflow_hidden()
                            .text_color(rgb(pal().dim))
                            .child({
                                let filtered = app.star_min > 0.0 || app.star_max > 0.0;
                                let n = if filtered { r.diffs_in_range } else { r.diffs };
                                crate::tf!("fmt.row_meta", artist = r.artist, creator = r.creator, n = n)
                            }),
                    ),
            )
            .child(
                div()
                    .id(gpui::ElementId::Name(format!("chev{}", r.set_id).into()))
                    .absolute()
                    .right(px(2.0))
                    .top_0()
                    .bottom_0()
                    .w(px(34.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_sm()
                    .cursor_pointer()
                    .text_color(rgb(pal().dim))
                    .child(if expanded { "▾" } else { "▸" })
                    // 展开/收起和整行的单击/双击要分开:这里吃掉事件并停止冒泡,
                    // 否则双击展开会被整行当成"双击播放",单击也会顺手切预览。
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        move |_ev: &gpui::MouseDownEvent, _w, cx: &mut gpui::App| {
                            // 按下即生效(不等抬起、不做防抖);只 stop_propagation,
                            // 让整行的「单击预览/双击播放」收不到这次点击。
                            cx.stop_propagation();
                            let _ = e4.update(cx, |this, cx| {
                                this.expanded = if this.expanded.as_deref() == Some(sid4.as_str()) {
                                    None
                                } else {
                                    Some(sid4.clone())
                                };
                                this.expanded_row = this.expanded.as_ref().and_then(|id| {
                                    this.rows.iter().position(|r| &r.set_id == id)
                                });
                                cx.notify();
                            });
                        },
                    ),
            )
            .into_any_element()
    }

    fn lib_chips_el(app: &App, entity: &gpui::Entity<App>, set_id: &str) -> gpui::AnyElement {
        let Some(set) = app
            .lib
            .as_ref()
            .and_then(|l| app.set_idx.get(set_id).and_then(|i| l.sets.get(*i)))
        else {
            return div().into_any_element();
        };
        let sid_base = set_id.to_string();
        let mut maps: Vec<&crate::lazer::LazerBeatmap> = set.beatmaps.iter().collect();
        maps.sort_by(|a, b| a.star_rating.total_cmp(&b.star_rating));
        div()
            .id(gpui::ElementId::Name(format!("chips{sid_base}").into()))
            .w_full()
            .flex()
            .flex_row()
            .flex_wrap()
            .justify_start()
            .gap_2()
            .pl(px(94.0))
            .pr(px(40.0))
            .py_2()
            .bg(rgb(pal().input))
            .children(maps.into_iter().map(|b| {
                let e1 = entity.clone();
                let e2 = entity.clone();
                let sid = sid_base.clone();
                let sid2 = sid_base.clone();
                let sha = b.sha2.clone();
                let sha2 = b.sha2.clone();
                div()
                    .id(gpui::ElementId::Name(format!("chip{}{}", sid_base, b.sha2).into()))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .rounded_full()
                    .bg(rgb(pal().ctl))
                    .cursor_pointer()
                    .hover(|st| st.bg(rgb(pal().ctl_hover)))
                    .child(star_badge(b.star_rating))
                    .child(div().text_sm().child(b.name.clone()))
                    .on_click(move |e: &gpui::ClickEvent, _w, cx| {
                        // 连点只认第一次:否则快速双击会把同一首播两遍
                        if e.click_count() > 1 {
                            return;
                        }
                        let _ = e1.update(cx, |this, cx| {
                            // 点歌只开播,不收起点开的难度块(否则刚点完就缩回去)
                            this.play(&sid, Some(&sha), this.settings.quick_mods);
                            cx.notify();
                        });
                    })
                    .on_mouse_down(gpui::MouseButton::Right, move |_e: &gpui::MouseDownEvent, _w, cx| {
                        let _ = e2.update(cx, |this, cx| {
                            this.mods_dialog = Some(ModsDialog {
                                set_id: sid2.clone(),
                                sha2: Some(sha2.clone()),
                                mods: this.settings.quick_mods,
                                queue_index: None,
                                bulk: None,
                                batch: None,
                                batch_diff: BatchDiff::Hardest,
                                prefer_replay: this.settings.prefer_replay_diff,
                            });
                            cx.notify();
                        });
                    })
            }))
            .into_any_element()
    }

    /// 当前(或上次播放)谱面集 id。
    fn current_set_id(&self) -> Option<String> {
        if let Some((id, _)) = &self.preview {
            return Some(id.clone());
        }
        // 没在预览时以"真正在放的那首"为准:队列位置可能还停在别的歌上
        self.settings
            .lazer_set
            .clone()
            .or_else(|| self.queue.get(self.pos).map(|q| q.set_id.clone()))
    }

    /// 信息卡大封面(256px,按 set_id 缓存)。
    fn hero_image(&mut self, set_id: &str) -> Option<Arc<gpui::Image>> {
        if let Some(v) = self.hero.get(set_id) {
            return v.clone();
        }
        let img = self.cover_paths.get(set_id).and_then(|p| thumb_at(p, 256));
        // 曲库未就绪时不缓存空结果,否则信息卡永远「无封面」
        if img.is_some() {
            if self.hero.len() >= 16 {
                if let Some(old) = self.hero_order.pop_front() {
                    self.hero.remove(&old);
                }
            }
            self.hero.insert(set_id.to_string(), img.clone());
            self.hero_order.push_back(set_id.to_string());
        }
        img
    }

    fn info_card(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let set_id = self.current_set_id();
        let (title, artist, diff_name, diff_star, stats, tags, overridden) = if let Some(id) = &set_id {
            // 用 set_idx 直接定位:这是逐帧跑的,别在几万条谱面集里线性查找
            let set_by_id = self
                .lib
                .as_ref()
                .and_then(|l| self.set_idx.get(id.as_str()).and_then(|i| l.sets.get(*i)));
            if let Some(set) = set_by_id {
                // 优先用实际播放/预览的难度,其次最难
                let want = self
                    .preview
                    .as_ref()
                    .and_then(|(pid, sha)| (pid == id).then(|| sha.clone()).flatten())
                    // 正在放这首:用它真正加载的那个难度(队列位置可能不准)
                    .or_else(|| {
                        self.settings
                            .lazer_sha2
                            .clone()
                            .filter(|_| self.settings.lazer_set.as_deref() == Some(id.as_str()))
                    })
                    .or_else(|| {
                        self.queue
                            .iter()
                            .find(|t| &t.set_id == id)
                            .and_then(|t| t.sha2.clone())
                    })
                    .or_else(|| {
                        self.queue
                            .get(self.pos)
                            .filter(|t| &t.set_id == id)
                            .and_then(|_| self.policy_pick(id))
                    });
                let b = want
                    .and_then(|sha| set.beatmaps.iter().find(|b| b.sha2 == sha))
                    .or_else(|| {
                        set.beatmaps
                            .iter()
                            .max_by(|a, b| a.star_rating.total_cmp(&b.star_rating))
                    });
                (
                    pick_text(&set.title, &set.title_unicode, self.settings.display_unicode),
                    pick_text(&set.artist, &set.artist_unicode, self.settings.display_unicode),
                    b.map(|b| b.name.clone()).unwrap_or_default(),
                    b.map(|b| b.star_rating).unwrap_or(0.0),
                    vec![
                        (crate::t!("info.creator").to_string(), set.creator.clone()),
                        (crate::t!("info.diff_count").to_string(), set.beatmaps.len().to_string()),
                        (crate::t!("info.length").to_string(), format!("{:.0}s", b.map(|x| x.length_ms / 1000.0).unwrap_or(0.0))),
                        ("BPM".to_string(), format!("{:.0}", b.map(|x| x.bpm).unwrap_or(0.0))),
                        ("AR / OD".to_string(), format!("{:.1} / {:.1}", b.map(|x| x.ar).unwrap_or(0.0), b.map(|x| x.od).unwrap_or(0.0))),
                        ("CS / HP".to_string(), format!("{:.1} / {:.1}", b.map(|x| x.cs).unwrap_or(0.0), b.map(|x| x.hp).unwrap_or(0.0))),
                        (crate::t!("info.set_id").to_string(), if set.online_id > 0 { set.online_id.to_string() } else { "—".to_string() }),
                        ("Beatmap ID".to_string(), b.map(|x| if x.online_id > 0 { x.online_id.to_string() } else { "—".to_string() }).unwrap_or_else(|| "—".to_string())),
                        (
                            crate::t!("info.replay").to_string(),
                            b.and_then(|bm| {
                                let key = if set.root.is_none() {
                                    bm.sha2.to_ascii_lowercase()
                                } else {
                                    bm.md5.to_ascii_lowercase()
                                };
                                self.lib
                                    .as_ref()
                                    .and_then(|l| l.replays.get(&key))
                                    .filter(|list| !list.is_empty())
                                    .map(|list| {
                                        let best = &list[0];
                                        let player = if best.player.is_empty() {
                                            "?"
                                        } else {
                                            best.player.as_str()
                                        };
                                        crate::tf!(
                                            "fmt.replay_info",
                                            player = player,
                                            acc = format!("{:.2}", best.accuracy * 100.0),
                                            n = list.len()
                                        )
                                    })
                            })
                            .unwrap_or_else(|| crate::t!("label.none").to_string()),
                        ),
                    ],
                    set.tags.clone(),
                    self.settings.set_overrides.contains_key(id),
                )
            } else {
                fallback_from_queue(self, &set_id)
            }
        } else {
            fallback_from_queue(self, &set_id)
        };
        let cover = set_id.as_deref().and_then(|id| self.hero_image(id));
        // 点封面要打开的 osu! 网页:优先当前难度 /b/{bid},没有就谱面集 /s/{sid}
        let (beatmap_online_id, set_online_id) = {
            let mut bid = 0;
            let mut sid = 0;
            if let Some(id) = &set_id {
                if let Some(set) = self
                    .lib
                    .as_ref()
                    .and_then(|l| self.set_idx.get(id.as_str()).and_then(|i| l.sets.get(*i)))
                {
                    sid = set.online_id;
                    let want = self
                        .preview
                        .as_ref()
                        .and_then(|(pid, sha)| (pid == id).then(|| sha.clone()).flatten())
                        .or_else(|| {
                            self.settings.lazer_sha2.clone().filter(|_| {
                                self.settings.lazer_set.as_deref() == Some(id.as_str())
                            })
                        })
                        .or_else(|| {
                            self.queue
                                .iter()
                                .find(|t| &t.set_id == id)
                                .and_then(|t| t.sha2.clone())
                        })
                        .or_else(|| {
                            self.queue
                                .get(self.pos)
                                .filter(|t| &t.set_id == id)
                                .and_then(|_| self.policy_pick(id))
                        });
                    bid = want
                        .and_then(|sha| set.beatmaps.iter().find(|b| b.sha2 == sha))
                        .or_else(|| {
                            set.beatmaps
                                .iter()
                                .max_by(|a, b| a.star_rating.total_cmp(&b.star_rating))
                        })
                        .map(|b| b.online_id)
                        .unwrap_or(0);
                }
            }
            (bid, sid)
        };

        div()
            .id("info-card")
            .flex()
            .flex_col()
            .gap_1()
            .p_3()
            // 信息卡占满右栏并在内容超出时滚动:标签等有空间就整段展示,
            // 只有窗口/面板受限时才需要滚动。不显示滚动条(滚轮/拖动照常)。
            .flex_1()
            .min_h(px(0.0))
            .overflow_y_scroll()
            .bg(rgb(pal().panel))
            .border_b_1()
            .border_color(rgb(pal().line))
            .child(
                div()
                    .w_full()
                    .h(px(150.0))
                    .flex_none()
                    .overflow_hidden()
                    .rounded_md()
                    .bg(rgb(pal().line2))
                    .cursor_pointer()
                    .on_mouse_down(gpui::MouseButton::Left, cx.listener(move |this, ev: &gpui::MouseDownEvent, _w, cx| {
                        // 只认单击:双击封面不至于连开两个浏览器标签
                        if ev.click_count > 1 {
                            return;
                        }
                        // 点封面 = 用浏览器打开 osu! 网页(不是"加入/更新播放列表条目")
                        if beatmap_online_id > 0 {
                            cx.open_url(&format!("https://osu.ppy.sh/b/{beatmap_online_id}"));
                        } else if set_online_id > 0 {
                            cx.open_url(&format!("https://osu.ppy.sh/s/{set_online_id}"));
                        } else {
                            this.toast(crate::t!("toast.no_web"));
                        }
                        cx.notify();
                    }))
                    .child(match cover {
                        Some(img) => gpui::img(gpui::ImageSource::Image(img))
                            .w_full()
                            .h_full()
                            .object_fit(gpui::ObjectFit::Cover)
                            .into_any_element(),
                        None => div()
                            .size_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_xs()
                            .text_color(rgb(pal().dim))
                            .child(crate::t!("library.no_cover"))
                            .into_any_element(),
                    }),
            )
            .child({
                let c = if title.is_empty() { crate::t!("queue.not_playing").to_string() } else { title.clone() };
                div()
                    .id("info-title")
                    .flex_none()
                    .text_sm()
                    .cursor_pointer()
                    .child(c.clone())
                    .on_click(copy_on_click(c.clone(), cx))
            })
            .child({
                let c = artist.clone();
                div()
                    .id("info-artist")
                    .flex_none()
                    .text_xs()
                    .overflow_hidden()
                    .cursor_pointer()
                    .text_color(rgb(pal().dim))
                    .child(c.clone())
                    .on_click(copy_on_click(c.clone(), cx))
            })
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .child({
                        let c = diff_name.clone();
                        div()
                            .id("info-diff")
                            .text_xs()
                            .overflow_hidden()
                            .cursor_pointer()
                            .text_color(rgb(pal().dim))
                            .child(c.clone())
                            .on_click(copy_on_click(c.clone(), cx))
                    })
                    .child(star_badge(diff_star))
                    .child(div().flex_1())
                    .child(self.small_btn(crate::t!("menu.override"), cx, |this, _| this.open_overrides())),
            )
            .children(stats.into_iter().map(|(k, v)| {
                // 点击整行复制"值"本身,不带 "标签: " 前缀(复制谱面集 ID /
                // Beatmap ID 时只要那串数字)。
                let copy = v.clone();
                div()
                    .id(gpui::ElementId::Name(format!("info{k}").into()))
                    // 不许被压扁:卡片不够高时让内容溢出、卡片滚动(以前子元素
                    // 默认 flex_shrink=1,artist 行带 overflow_hidden,被压扁后
                    // 字直接裁没,看起来就是"右侧信息栏漏了 artist")
                    .flex_none()
                    .flex()
                    .flex_row()
                    .justify_between()
                    .py_0p5()
                    .text_xs()
                    .cursor_pointer()
                    .child(div().text_color(rgb(pal().dim)).child(k))
                    .child(div().child(v))
                    .on_click(copy_on_click(copy.clone(), cx))
            }))
            .children(if tags.is_empty() {
                None
            } else {
                Some(
                    // 标签栏不单独限高、不单独滚动:下方有空间就整段铺开;
                    // 空间不够时由外层信息卡统一滚动(滚动只用于受限大小)。
                    div()
                        .id("tags-box")
                        .flex_none()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap_1()
                        .children(
                            tags.split_whitespace()
                                .map(|tag| {
                                    let t = tag.to_string();
                                    let label = t.clone();
                                    div()
                                        .id(gpui::ElementId::Name(format!("tag{t}").into()))
                                        .px_1()
                                        .rounded_md()
                                        .bg(rgb(pal().ctl))
                                        .text_xs()
                                        .text_color(rgb(pal().dim))
                                        .cursor_pointer()
                                        .child(label)
                                        .on_click(copy_on_click(t.clone(), cx))
                                }),
                        ),
                )
            })
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .pt_1()
                    .children(if overridden {
                        Some(div().text_xs().text_color(rgb(pal().warn)).child(crate::t!("override.enabled")))
                    } else {
                        None
                    }),
            )
    }

    /// 右侧信息栏:大封面 + 歌曲信息 + 谱面信息(AR/OD/BPM/时长/标签)。
    fn side_panel(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .w(px(330.0))
            .flex()
            .flex_col()
            .border_l_1()
            .border_color(rgb(pal().line))
            .child(self.info_card(cx))
    }

    fn queue_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let header = div()
            .flex_none()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .px_3()
            .py_2()
            .bg(rgb(pal().panel))
            .text_sm()
            .child({
                let total: f64 = self
                    .queue
                    .iter()
                    .map(|t| {
                        if t.length_ms > 0.0 {
                            t.length_ms
                        } else {
                            self.set_length_ms(&t.set_id, t.sha2.as_deref())
                        }
                    })
                    .sum();
                let secs = (total / 1000.0).round() as u64;
                // 总时长只报估算值:1 小时以内按分钟,超过按“X 小时 Y 分钟”,
                // 不再显示 mm:ss(那是精确进度,不是估算)。
                if self.queue.is_empty() {
                    crate::t!("queue.idle").to_string()
                } else if total <= 0.0 {
                    crate::tf!("fmt.queue_unknown", n = self.queue.len())
                } else {
                    let total_mins = (secs + 30) / 60;
                    let est = if total_mins == 0 {
                        crate::t!("queue.under_min").to_string()
                    } else if total_mins < 60 {
                        crate::tf!("fmt.about_mins", n = total_mins)
                    } else {
                        let h = total_mins / 60;
                        let m = total_mins % 60;
                        if m == 0 {
                            crate::tf!("fmt.about_hours", h = h)
                        } else {
                            crate::tf!("fmt.about_hours_mins", h = h, m = m)
                        }
                    };
                    crate::tf!("fmt.queue_summary", n = self.queue.len(), est = est)
                }
            })
            // 多选模式时「完成」用主题色高亮,提示当前处于选择状态
            .child({
                let on = self.select_mode;
                let hover_bg = if on { pal().accent } else { pal().ctl_hover };
                div()
                    .id("sel-toggle")
                    .w(px(88.0))
                    .flex_none()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_center()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .text_sm()
                    .cursor_pointer()
                    .bg(if on { rgb(pal().accent) } else { rgb(pal().ctl) })
                    .text_color(if on { rgb(0xffffff) } else { rgb(pal().text) })
                    .hover(move |st| st.bg(rgb(hover_bg)))
                    .child(if on { crate::t!("btn.done") } else { crate::t!("label.multi") })
                    .on_click(cx.listener(|this, _e, _w, cx| {
                        this.commit_num_edit();
                        this.select_mode = !this.select_mode;
                        this.selected.clear();
                        cx.notify();
                    }))
            })
            .children(if self.select_mode {
                Some(self.small_btn(crate::t!("btn.select_all"), cx, |this, _| {
                    if this.selected.len() == this.queue.len() {
                        this.selected.clear();
                    } else {
                        this.selected = (0..this.queue.len()).collect();
                    }
                }))
            } else {
                None
            })
            .child(self.small_btn_w(crate::t!("btn.clear_queue"), Some(88.0), cx, |this, _| {
                this.clear_confirm = true;
            }));

        let entity = cx.entity();
        let count = self.queue.len();
        if self.queue_list.item_count() != count {
            // 保位置:删掉一行不该把列表弹回最顶端
            Self::reset_list_keep_scroll(&self.queue_list, count);
        }
        // 拖动排序采用「固定行序号 + 平滑纵向让位偏移」:
        // - 行号始终与 `self.queue` 保持 1:1,不再瞬间改写显示数组导致内容跳变;
        // - 被拖行留作透明占位,由 `list_box` 底层渲染平滑滑行的「预览插入槽」;
        // - 其余行通过 `drag_row_offsets` 做阻尼平滑滑移,且离开原位后在原位叠一层
        //   清晰的「原位标记」,确保起拖与移动全程都能一眼看清原位与目标位。
        let list = gpui::list(self.queue_list.clone(), move |i, w, cx| {
            let app = entity.read(cx);
            let Some(t) = app.queue.get(i) else {
                return div().into_any_element();
            };
            // 被拖行在列表中保留精确高度的透明空槽,避免遮挡滑过的相邻行,
            // 同时让底层平滑移动的预览插入槽自然透出。
            if app.dragging == Some(i) {
                return div()
                    .id(gpui::ElementId::Name(format!("q{i}").into()))
                    .w_full()
                    .h(px(QUEUE_ROW_H))
                    .into_any_element();
            }
            let set = app
                .lib
                .as_ref()
                .and_then(|l| app.set_idx.get(&t.set_id).and_then(|k| l.sets.get(*k)));
            // 标题/艺术家按「以 Unicode 显示」现挑:队列里存的是入队时的文本,
            // 直接用它的话切换开关不会生效。库里有这首就用库里的原名/unicode 名。
            let (row_title, row_artist) = match set {
                Some(st) => (
                    pick_text(&st.title, &st.title_unicode, app.settings.display_unicode),
                    pick_text(&st.artist, &st.artist_unicode, app.settings.display_unicode),
                ),
                None => (
                    pick_text(&t.title, &t.title_u, app.settings.display_unicode),
                    pick_text(&t.artist, &t.artist_u, app.settings.display_unicode),
                ),
            };
            let resolved = t
                .sha2
                .clone()
                .or_else(|| app.policy_pick(&t.set_id));
            let bm = set.and_then(|st| {
                resolved
                    .as_ref()
                    .and_then(|sha| st.beatmaps.iter().find(|b| &b.sha2 == sha))
            });
            // 未锁定难度时用该谱面集最高星级,避免显示成 ★—
            let star = bm.map(|b| b.star_rating).unwrap_or_else(|| {
                set.map(|st| {
                    st.beatmaps
                        .iter()
                        .map(|b| b.star_rating)
                        .fold(0.0, f64::max)
                })
                .unwrap_or(0.0)
            });
            let diff_name = bm.map(|b| b.name.clone()).unwrap_or_default();
            let dur_ms = bm
                .map(|b| b.length_ms)
                .filter(|v| *v > 0.0)
                .unwrap_or(t.length_ms);
            let cover = app.thumb_of_in(w, &t.set_id);
            let selected = app.selected.contains(&i);
            let playing = i == app.pos;
            let previewing = app.preview.as_ref().is_some_and(|(id, _)| id == &t.set_id);
            let e1 = entity.clone();
            let e2 = entity.clone();
            let mods = t.mods;
            let sid_prev = t.set_id.clone();
            let sha_prev = t.sha2.clone();
            let shift_y = app.drag_row_offsets.get(&i).copied().unwrap_or(0.0);
            let is_dragging = app.dragging.is_some();
            let mut row = div()
                .id(gpui::ElementId::Name(format!("q{i}").into()))
                .relative()
                .top(px(shift_y))
                .w_full()
                .h(px(QUEUE_ROW_H))
                .overflow_hidden()
                .bg(if playing {
                    rgb(pal().tint_play)
                } else if previewing {
                    rgb(pal().tint_preview)
                } else if selected {
                    rgb(pal().tint_preview)
                } else {
                    rgb(pal().bg)
                })
                .border_b_1()
                .border_color(rgb(pal().line2))
                .flex()
                .flex_row()
                .items_center()
                .gap_3();
            if !is_dragging {
                row = row.hover(|st| st.bg(rgb(pal().row_hover)));
            }
            let row = row
                .on_mouse_down(gpui::MouseButton::Left, move |ev: &gpui::MouseDownEvent, _w, cx| {
                    let _ = e1.update(cx, |this, cx| {
                        if this.select_mode {
                            if ev.modifiers.shift {
                                // Shift 连选:从上一个锚点选到当前
                                if let Some(a) = this.sel_anchor {
                                    let (lo, hi) = if a <= i { (a, i) } else { (i, a) };
                                    for k in lo..=hi {
                                        this.selected.insert(k);
                                    }
                                } else {
                                    this.selected.insert(i);
                                    this.sel_anchor = Some(i);
                                }
                            } else {
                                if !this.selected.remove(&i) {
                                    this.selected.insert(i);
                                }
                                this.sel_anchor = Some(i);
                            }
                        } else if ev.click_count >= 2 {
                            this.preview = None;
                            this.play_index(i);
                        } else {
                            this.preview_set(&sid_prev, sha_prev.clone());
                        }
                        cx.notify();
                    });
                })
                .on_mouse_down(gpui::MouseButton::Right, move |e: &gpui::MouseDownEvent, _w, cx| {
                    let x: f32 = e.position.x.into();
                    let y: f32 = e.position.y.into();
                    let _ = e2.update(cx, |this, cx| {
                        this.ctx_pos = (x, y);
                        if this.select_mode {
                            // 多选:右键未选中的行先加入选中(资源管理器语义)
                            if !this.selected.contains(&i) {
                                this.selected.insert(i);
                            }
                            this.ctx_multi = true;
                            this.ctx = None;
                        } else {
                            this.ctx_multi = false;
                            this.ctx = Some(i);
                        }
                        cx.notify();
                    });
                })
                .child(
                    div()
                        .w(px(22.0))
                        .flex_none()
                        .text_sm()
                        .text_color(rgb(pal().accent))
                        .child(if selected { "☑" } else { "" }),
                )
                .child({
                    // 多选模式下禁止拖动排序,否则会打乱已选中的条目;
                    // 随机模式下顺序无意义,也不给拖。
                    let can_drag = !app.select_mode
                        && !matches!(app.settings.play_mode, crate::playlist::PlayMode::Random | crate::playlist::PlayMode::Shuffle);
                    let mut handle = div()
                        .id(gpui::ElementId::Name(format!("drag{i}").into()))
                        .w(px(16.0))
                        .h(px(QUEUE_ROW_H))
                        .flex_none()
                        .flex()
                        .items_center()
                        .text_sm()
                        .text_color(rgb(pal().dim))
                        .child(if can_drag { "⠿" } else { " " });
                    if can_drag {
                        handle = handle.cursor_pointer();
                        handle.on_drag(i, {
                            let entity = entity.clone();
                            let title = row_title.clone();
                            let artist = row_artist.clone();
                            let cover = cover.clone();
                            move |idx, offset, _window, cx| {
                                let idx = *idx;
                                let grab_y: f32 = offset.y.into();
                                let _ = entity.update(cx, |this, cx| {
                                    this.start_queue_drag(idx, grab_y);
                                    cx.notify();
                                });
                                cx.new(|_| DragPreview {
                                    title: title.clone(),
                                    artist: artist.clone(),
                                    cover: cover.clone(),
                                    origin_num: idx + 1,
                                })
                            }
                        })
                    } else {
                        handle
                    }
                })
                .child(
                    div()
                        .flex_none()
                        .w(px(52.0))
                        .h(px(52.0))
                        .overflow_hidden()
                        .rounded_md()
                        .child(match cover {
                            Some(img) => gpui::img(gpui::ImageSource::Render(img))
                                .w_full()
                                .h_full()
                                .object_fit(gpui::ObjectFit::Cover)
                                .rounded_md()
                                .into_any_element(),
                            None => div()
                                .w_full()
                                .h_full()
                                .rounded_md()
                                .bg(rgb(pal().line2))
                                .into_any_element(),
                        }),
                )
                .child(
                    div()
                        .w(px(34.0))
                        .flex_none()
                        .text_sm()
                        .text_color(if playing { rgb(pal().accent) } else { rgb(pal().dim) })
                        // 正在播的那行用实心圆点标记(不用 emoji 三角)
                        .child(if playing { "●".to_string() } else { format!("{}", i + 1) }),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .justify_center()
                        .flex_1()
                        .min_w(px(0.0))
                        .overflow_hidden()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .text_base()
                                        .overflow_hidden()
                                        .min_w(px(0.0))
                                        .child(if row_title.is_empty() { "…".to_string() } else { row_title.clone() }),
                                )
                                .child(star_badge(star))
                                .children(if mods != 0 {
                                    Some(
                                        div()
                                            .px_1()
                                            .rounded_md()
                                            .bg(rgb(pal().mod_bg))
                                            .text_xs()
                                            .text_color(rgb(pal().mod_fg))
                                            .child(mods_label(mods)),
                                    )
                                } else {
                                    None
                                }),
                        )
                        .child(
                            div()
                                .text_sm()
                                .overflow_hidden()
                                .text_color(rgb(pal().dim))
                                .child({
                                    let mut sub = if row_artist.is_empty() {
                                        crate::t!("library.loading").to_string()
                                    } else {
                                        row_artist.clone()
                                    };
                                    if !diff_name.is_empty() {
                                        sub.push_str(" · ");
                                        sub.push_str(&diff_name);
                                    }
                                    sub
                                }),
                        ),
                )
                .child(
                    div()
                        .w(px(56.0))
                        .flex_none()
                        .text_xs()
                        .text_color(rgb(pal().dim))
                        .child(fmt_ms(dur_ms)),
                );
            // 外层槽位不裁切纵向溢出,让内层行卡可以平滑跨行滑移(视口裁切由 list 统一完成)。
            div()
                .relative()
                .w_full()
                .h(px(QUEUE_ROW_H))
                .child(row)
                .into_any_element()
        })
        .px_2()
        // 右侧给滚动条留位置(轨道 10px + 2px 边距),否则「✕」会被它盖住
        .pr(px(18.0))
        .w_full()
        .h_full()
        .min_h(px(0.0));

        // 拖动中的两层视觉提示(坐标与 `queue_list.logical_scroll_top` 精确同轴):
        // 1. 底层「预览插入槽」:随 `drag_slot_y` 阻尼平滑滑入相邻行让出的空档,显示淡化预览与 `#源 → #目标`;
        // 2. 顶层「原位标记」:拖离原位后留在 `src * QUEUE_ROW_H` 处(左侧高亮竖条 + 淡边框 + `#源` 徽标),
        //    随时看清歌曲原本在哪个位置,且不遮挡已滑入该位的行内容。
        let scrolled = self.queue_scrolled_px();
        let drag_slot_overlay = match (self.dragging, self.drag_over) {
            (Some(src), Some(target)) if src < count && target < count => {
                let t = &self.queue[src];
                let set = self
                    .lib
                    .as_ref()
                    .and_then(|l| self.set_idx.get(&t.set_id).and_then(|k| l.sets.get(*k)));
                let (ghost_title, ghost_artist) = match set {
                    Some(st) => (
                        pick_text(&st.title, &st.title_unicode, self.settings.display_unicode),
                        pick_text(&st.artist, &st.artist_unicode, self.settings.display_unicode),
                    ),
                    None => (
                        pick_text(&t.title, &t.title_u, self.settings.display_unicode),
                        pick_text(&t.artist, &t.artist_u, self.settings.display_unicode),
                    ),
                };
                let ghost_cover = self.thumb_of(&t.set_id);
                let p = pal();
                let slot_bg = lerp_rgb(p.bg, p.accent, 0.14);
                let badge = if src == target {
                    format!("#{}", src + 1)
                } else {
                    format!("#{} → #{}", src + 1, target + 1)
                };
                Some(
                    div()
                        .absolute()
                        .left(px(8.0))
                        .right(px(18.0))
                        .top(px(self.drag_slot_y - scrolled))
                        .h(px(QUEUE_ROW_H))
                        .py(px(4.0))
                        .child(
                            div()
                                .size_full()
                                .rounded_lg()
                                .bg(rgb(slot_bg))
                                .border_2()
                                .border_color(rgb(p.accent))
                                .px_3()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_3()
                                .child(
                                    div()
                                        .flex_none()
                                        .w(px(44.0))
                                        .h(px(44.0))
                                        .rounded_md()
                                        .overflow_hidden()
                                        .opacity(0.55)
                                        .child(match ghost_cover {
                                            Some(img) => gpui::img(gpui::ImageSource::Render(img))
                                                .w_full()
                                                .h_full()
                                                .object_fit(gpui::ObjectFit::Cover)
                                                .into_any_element(),
                                            None => div().size_full().bg(rgb(p.line2)).into_any_element(),
                                        }),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .overflow_hidden()
                                        .opacity(0.65)
                                        .child(
                                            div()
                                                .text_sm()
                                                .text_color(rgb(p.text))
                                                .overflow_hidden()
                                                .child(if ghost_title.is_empty() { "…".to_string() } else { ghost_title }),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(p.dim))
                                                .overflow_hidden()
                                                .child(ghost_artist),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex_none()
                                        .px_2()
                                        .py(px(3.0))
                                        .rounded_md()
                                        .bg(rgb(p.accent))
                                        .text_xs()
                                        .text_color(rgb(0xffffff))
                                        .child(badge),
                                ),
                        ),
                )
            }
            _ => None,
        };
        let drag_origin_marker = match (self.dragging, self.drag_over) {
            (Some(src), Some(target)) if src < count && target < count && src != target => {
                let p = pal();
                Some(
                    div()
                        .absolute()
                        .left(px(8.0))
                        .right(px(18.0))
                        .top(px(src as f32 * QUEUE_ROW_H - scrolled))
                        .h(px(QUEUE_ROW_H))
                        .py(px(3.0))
                        .child(
                            div()
                                .relative()
                                .size_full()
                                .rounded_md()
                                .border_1()
                                .border_color(gpui::rgba((p.accent << 8) | 0x66))
                                .child(
                                    div()
                                        .absolute()
                                        .left_0()
                                        .top(px(6.0))
                                        .bottom(px(6.0))
                                        .w(px(3.0))
                                        .rounded_full()
                                        .bg(rgb(p.accent)),
                                )
                                .child(
                                    div()
                                        .absolute()
                                        .top(px(4.0))
                                        .right(px(8.0))
                                        .px(px(6.0))
                                        .py(px(1.0))
                                        .rounded_md()
                                        .bg(gpui::rgba((p.panel << 8) | 0xdc))
                                        .border_1()
                                        .border_color(gpui::rgba((p.accent << 8) | 0x88))
                                        .text_xs()
                                        .text_color(rgb(p.text))
                                        .child(format!("#{}", src + 1)),
                                ),
                        ),
                )
            }
            _ => None,
        };

        let list_box = div()
            .id("queue-list-box")
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(0.0))
            .overflow_hidden()
            .on_scroll(cx.listener(|_t, _e, _w, cx| cx.notify()))
            .on_drag_move::<usize>(cx.listener(|this, e: &gpui::DragMoveEvent<usize>, _w, cx| {
                let src = *e.drag(cx);
                let n = this.queue.len();
                if n == 0 || src >= n {
                    return;
                }
                let fallback_top: f32 = e.bounds.origin.y.into();
                let (list_top, view_h) = this.queue_viewport_y(fallback_top);
                let pointer_y: f32 = e.event.position.y.into();
                let scrolled = this.queue_scrolled_px();
                if this.dragging != Some(src) {
                    this.start_queue_drag(src, QUEUE_ROW_H * 0.5);
                }
                this.drag_pointer_y = Some(pointer_y);
                let target = drag_slot(pointer_y, this.drag_grab_y, list_top, scrolled, n);
                let near_edge = drag_edge_scroll_delta(pointer_y, list_top, view_h, 1.0 / 60.0).abs() > 0.0;
                if this.drag_over != Some(target) {
                    this.drag_over = Some(target);
                    this.seed_drag_row_offsets(src, target);
                    this.drag_anim_at.get_or_insert_with(Instant::now);
                    cx.notify();
                } else if near_edge && this.drag_anim_at.is_none() {
                    this.drag_anim_at = Some(Instant::now());
                    cx.notify();
                }
            }))
            .on_drop::<usize>(cx.listener(|this, src: &usize, _w, cx| {
                // 挂在 list_box 上确保落在任意行、空档或边距都能可靠提交排序
                let from = this.dragging.unwrap_or(*src);
                let target = this.drag_over.unwrap_or(from);
                if !matches!(
                    this.settings.play_mode,
                    crate::playlist::PlayMode::Random | crate::playlist::PlayMode::Shuffle
                ) {
                    this.move_to(from, target);
                }
                this.finish_queue_drag();
                cx.notify();
            }))
            .children(drag_slot_overlay)
            .child(list)
            .children(drag_origin_marker)
            .child(self.list_scrollbar(&self.queue_list, QUEUE_ROW_H, "queue", cx))
            .children(if self.queue.is_empty() {
                Some(
                    div()
                        .id("queue-empty")
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full()
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .gap_2()
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _e, _w, cx| {
                            this.view = View::Library;
                            cx.notify();
                        }))
                        .child(div().text_sm().text_color(rgb(pal().dim)).child(crate::t!("queue.empty")))
                        .child(self.small_btn(crate::t!("library.go"), cx, |this, _| this.view = View::Library)),
                )
            } else {
                None
            });

        div()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(list_box)
    }

    fn settings_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let s = &self.settings;
        let mut collections = vec![("".to_string(), crate::t!("label.all").to_string())];
        collections.extend(self.collections.iter().map(|c| (c.clone(), c.clone())));
        let mut monitors = vec![("".to_string(), crate::t!("settings.monitor_primary").to_string())];
        monitors.extend(self.monitors.iter().map(|(l, d)| (d.clone(), l.clone())));
        monitors.push((
            crate::win::MONITOR_SPAN.to_string(),
            crate::t!("settings.monitor_span").to_string(),
        ));
        monitors.push((
            crate::win::MONITOR_DUPLICATE.to_string(),
            crate::t!("settings.monitor_duplicate").to_string(),
        ));
        let mut audio = vec![("".to_string(), crate::t!("settings.device_default").to_string())];
        audio.extend(self.audio_devs.iter().map(|(id, name)| (id.clone(), name.clone())));
        let mut skins = vec![("".to_string(), crate::t!("settings.skin_argon").to_string())];
        skins.extend(self.skins.iter().filter_map(|(label, v)| v.clone().map(|v| (v, label.clone()))));

        #[cfg(windows)]
        let restart_explorer = Some(
            self.small_btn(crate::t!("btn.restart_explorer"), cx, |this, _| {
                std::thread::spawn(|| {
                    if let Err(e) = crate::win::restart_explorer() {
                        log::warn!("[shell] 重启资源管理器失败: {e}");
                    }
                });
                this.toast(crate::t!("toast.restarting_explorer"));
            })
            .into_any_element(),
        );
        #[cfg(not(windows))]
        let restart_explorer: Option<gpui::AnyElement> = None;

        div()
            .relative()
            .size_full()
            .child(
        div()
            .id("settings")
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.settings_scroll)
            .on_scroll(cx.listener(|_t, _e, _w, cx| cx.notify()))
            .flex()
            .flex_col()
            .pl(px(12.0))
            .pr(px(26.0))
            .child(section(crate::t!("section.appearance")))
            .child({
                let cur = s.language.as_str();
                let btn = |label: &'static str, value: &'static str, cx: &mut Context<Self>| {
                    let on = cur == value;
                    div()
                        .id(gpui::ElementId::Name(format!("lang{value}").into()))
                        .px_4()
                        .py_2()
                        .rounded_md()
                        .cursor_pointer()
                        .hover(|st| st.bg(rgb(pal().ctl_hover)))
                        .bg(if on { rgb(pal().accent) } else { rgb(pal().ctl) })
                        .text_color(if on { rgb(0xffffff) } else { rgb(pal().text) })
                        .text_sm()
                        .child(label)
                        .on_click(cx.listener(move |this, _e, _w, cx| {
                            if this.settings.language != value {
                                this.apply_language(value, cx);
                            }
                            cx.notify();
                        }))
                };
                div()
                    .flex()
                    .flex_row()
                    .justify_between()
                    .items_center()
                    .px_2()
                    .py_2()
                    .border_b_1()
                    .border_color(rgb(pal().line2))
                    .text_sm()
                    .child(crate::t!("settings.language"))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap_2()
                            .child(btn("简体中文", crate::i18n::ZH_CN, cx))
                            .child(btn("English", crate::i18n::EN, cx)),
                    )
            })
            .child({
                let btn = |label: &'static str, value: &'static str, cur: &str, cx: &mut Context<Self>| {
                    let on = cur == value;
                    div()
                        .id(gpui::ElementId::Name(format!("th{value}").into()))
                        .px_4()
                        .py_2()
                        .rounded_md()
                        .cursor_pointer()
                        .hover(|st| st.bg(rgb(pal().ctl_hover)))
                        .bg(if on { rgb(pal().accent) } else { rgb(pal().ctl) })
                        .text_color(if on { rgb(0xffffff) } else { rgb(pal().text) })
                        .text_sm()
                        .child(label)
                        .on_click(cx.listener(move |this, _e, _w, cx| {
                            this.settings.theme_mode = value.to_string();
                            apply_palette(value != "light", &this.settings.accent);
                            this.persist();
                            cx.notify();
                        }))
                };
                div()
                    .flex()
                    .flex_row()
                    .justify_between()
                    .items_center()
                    .px_2()
                    .py_2()
                    .border_b_1()
                    .border_color(rgb(pal().line2))
                    .text_sm()
                    .child(crate::t!("settings.theme"))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap_2()
                            .child(btn(crate::t!("settings.theme_dark"), "dark", &s.theme_mode, cx))
                            .child(btn(crate::t!("settings.theme_light"), "light", &s.theme_mode, cx)),
                    )
            })
            .child({
                let swatch = |name: &'static str, color: u32, cur: &str, cx: &mut Context<Self>| {
                    let on = cur == name;
                    div()
                        .id(gpui::ElementId::Name(format!("ac{name}").into()))
                        .w(px(28.0))
                        .h(px(28.0))
                        .rounded_full()
                        .cursor_pointer()
                        .bg(rgb(color))
                        .border_2()
                        .border_color(if on { rgb(pal().text) } else { rgb(pal().line) })
                        .on_click(cx.listener(move |this, _e, _w, cx| {
                            this.settings.accent = name.to_string();
                            apply_palette(this.settings.theme_mode != "light", &this.settings.accent);
                            this.persist();
                            cx.notify();
                        }))
                };
                div()
                    .flex()
                    .flex_row()
                    .justify_between()
                    .items_center()
                    .px_2()
                    .py_2()
                    .border_b_1()
                    .border_color(rgb(pal().line2))
                    .text_sm()
                    .child(crate::t!("settings.accent"))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(swatch("blue", 0x30507a, &s.accent, cx))
                            .child(swatch("purple", 0x5b3a86, &s.accent, cx))
                            .child(swatch("green", 0x2f6f52, &s.accent, cx))
                            .child(swatch("pink", 0x8a3a63, &s.accent, cx))
                            .child(swatch("orange", 0x8a5a2a, &s.accent, cx))

                    )
            })
            // 曲库/播放条显示原曲名还是 unicode 名(默认开)
            .child(self.toggle_row(crate::t!("settings.unicode"), s.display_unicode, "display_unicode", cx))
            .child(self.toggle_row(crate::t!("settings.show_kiai_bar"), s.show_kiai_bar, "show_kiai_bar", cx))
            // 播放分组的题头:内容整体在画面上面,但保留分组标题
            .child(section(crate::t!("section.playback")))
            // 曲库源(从曲库读取哪一份数据)
            .child({
                // 用采集好的结果(不逐帧读注册表 / storage.ini)
                let laz_ok = self.probe_realm.is_some();
                let stb_ok = self.probe_stable_root.is_some();
                let btn = |name: &'static str, active: bool, available: bool, cx: &mut Context<Self>| {
                    let mut b = div()
                        .id(gpui::ElementId::Name(format!("src{name}").into()))
                        .px_4()
                        .py_2()
                        .rounded_md()
                        .text_sm()
                        .child(name);
                    if !available {
                        b = b
                            .bg(rgb(pal().line2))
                            .text_color(rgb(0x55555f))
                            .child(div().text_xs().text_color(rgb(0x44444c)).child(crate::t!("settings.not_detected")));
                    } else {
                        b = b
                            .cursor_pointer()
                            .hover(|st| st.bg(rgb(pal().ctl_hover)))
                            .bg(if active { rgb(pal().accent) } else { rgb(pal().ctl) })
                            .text_color(if active { rgb(0xffffff) } else { rgb(pal().text) })
                            .on_click(cx.listener(move |this, _e, _w, cx| {
                                if this.settings.source != name {
                                    this.pick(DropKind::Source, name.to_string());
                                }
                                cx.notify();
                            }));
                    }
                    b
                };
                div()
                    .flex()
                    .flex_row()
                    .justify_between()
                    .items_center()
                    .px_2()
                    .py_2()
                    .border_b_1()
                    .border_color(rgb(pal().line2))
                    .text_sm()
                    .child(crate::t!("settings.source"))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap_2()
                            .child(btn("lazer", s.source == "lazer", laz_ok, cx))
                            .child(btn("stable", s.source == "stable", stb_ok, cx)),
                    )
            })
            .child(self.toggle_row(crate::t!("settings.quick_add"), s.quick_add, "quick_add", cx))
            .child(self.toggle_row(crate::t!("settings.dblclick_add"), s.dblclick_add, "dblclick_add", cx))
            .child(self.toggle_row(crate::t!("settings.start_from_preview"), s.start_from_preview, "start_from_preview", cx))
            .child(self.toggle_row(crate::t!("settings.play_replay"), s.play_replay, "play_replay", cx))
            .child(self.toggle_row(crate::t!("settings.replay_auto_fix"), s.replay_auto_fix, "replay_auto_fix", cx))
            .child(self.toggle_row(crate::t!("settings.replay_follow_mods"), s.replay_follow_mods, "replay_follow_mods", cx))
            // 难度不再单独成行:统一在「默认快速加入选项」里设置
            .child(
                div()
                    .flex()
                    .flex_row()
                    .justify_between()
                    .items_center()
                    .px_2()
                    .py_2()
                    .border_b_1()
                    .border_color(rgb(pal().line2))
                    .text_sm()
                    .child(crate::t!("dialog.quick_title"))
                    .child(
                        div()
                            .id("quick-opts")
                            .px_3()
                            .py_2()
                            .rounded_md()
                            .bg(rgb(pal().ctl))
                            .cursor_pointer()
                            .hover(|st| st.bg(rgb(pal().ctl_hover)))
                            .child({
                                let mods = if s.quick_mods == 0 {
                                    crate::t!("label.none").to_string()
                                } else {
                                    mods_label(s.quick_mods)
                                };
                                let mut diff = match s.target_star {
                                    None => crate::t!("diff.hardest").to_string(),
                                    Some(t) if t < 0.0 => crate::t!("diff.easiest").to_string(),
                                    Some(t) => crate::tf!("fmt.closest", star = format!("{t:.1}")),
                                };
                                if s.prefer_replay_diff {
                                    diff.push_str(" · ");
                                    diff.push_str(crate::t!("diff.prefer_replay_short"));
                                }
                                crate::tf!("fmt.quick_mods", mods = mods, diff = diff)
                            })
                            .on_click(cx.listener(|this, _e, _w, cx| {
                                this.quick_opts = true;
                                cx.notify();
                            })),
                    ),
            )
            .child(section(crate::t!("section.display")))
            .child({
                let mut render_opts: Vec<(String, String)> = vec![
                    ("always".into(), crate::t!("settings.render_always").into()),
                ];
                #[cfg(windows)]
                {
                    // 全屏遮挡检测仅在 Windows 上可用
                    render_opts.push(("autopause".into(), crate::t!("settings.render_autopause").into()));
                    render_opts.push(("fs_pause".into(), crate::t!("settings.render_fs_pause").into()));
                    render_opts.push(("fs_sleep".into(), crate::t!("settings.render_fs_sleep").into()));
                }
                render_opts.push(("off".into(), crate::t!("settings.render_off").into()));
                self.dropdown_row(
                    crate::t!("settings.render_mode"),
                    DropKind::RenderMode,
                    s.render_mode.clone(),
                    render_opts,
                    cx,
                )
            })
            // 帧率属于画面渲染,放在画面组靠前位置
            .child(self.dropdown_row(
                crate::t!("settings.fps"),
                DropKind::Fps,
                s.fps.to_string(),
                vec![
                    ("0".into(), crate::t!("settings.fps_follow").into()),
                    ("30".into(), "30 fps".into()),
                    ("60".into(), "60 fps".into()),
                    ("120".into(), "120 fps".into()),
                    ("240".into(), "240 fps".into()),
                    ("360".into(), "360 fps".into()),
                ],
                cx,
            ))
            .child(self.dropdown_row(crate::t!("settings.monitor"), DropKind::Monitor, s.monitor.clone().unwrap_or_default(), monitors, cx))
            .child(self.dropdown_row(
                crate::t!("settings.upscale"),
                DropKind::Upscale,
                s.upscale.clone(),
                vec![
                    ("off".into(), crate::t!("btn.close").into()),
                    ("fsr".into(), "FSR".into()),
                    ("anime4k-a".into(), "Anime4K A".into()),
                    ("anime4k-aa".into(), "Anime4K A+A".into()),
                    ("anime4k-b".into(), "Anime4K B".into()),
                    ("anime4k-bb".into(), "Anime4K B+B".into()),
                    ("anime4k-c".into(), "Anime4K C".into()),
                    ("anime4k-ca".into(), "Anime4K C+A".into()),
                ],
                cx,
            ))
            .children(if s.upscale.starts_with("anime4k") {
                Some(self.dropdown_row(
                crate::t!("settings.upscale_quality"),
                DropKind::UpscaleQuality,
                s.upscale_quality.clone(),
                vec![
                    ("s".into(), "S".into()),
                    ("m".into(), "M".into()),
                    ("l".into(), "L".into()),
                    ("vl".into(), "VL".into()),
                    ("ul".into(), "UL".into()),
                ],
                cx,
                ))
            } else {
                None
            })
            .child(self.toggle_row(crate::t!("settings.storyboard"), s.storyboard, "storyboard", cx))
            .child({
                let mut hwaccel_opts: Vec<(String, String)> = vec![
                    ("auto".into(), crate::t!("settings.hwaccel_auto").into()),
                    ("off".into(), crate::t!("btn.close").into()),
                ];
                #[cfg(target_os = "linux")]
                {
                    hwaccel_opts.push(("vaapi".into(), "VAAPI".into()));
                    hwaccel_opts.push(("cuda".into(), "CUDA".into()));
                }
                #[cfg(windows)]
                {
                    hwaccel_opts.push(("d3d11va".into(), "D3D11VA".into()));
                    hwaccel_opts.push(("cuda".into(), "CUDA".into()));
                }
                #[cfg(target_os = "macos")]
                {
                    hwaccel_opts.push(("videotoolbox".into(), "VideoToolbox".into()));
                }
                if !hwaccel_opts.iter().any(|(k, _)| k == &s.video_hwaccel) {
                    let label = match s.video_hwaccel.as_str() {
                        "vaapi" => "VAAPI",
                        "d3d11va" => "D3D11VA",
                        "videotoolbox" => "VideoToolbox",
                        "cuda" => "CUDA",
                        other => other,
                    };
                    hwaccel_opts.push((s.video_hwaccel.clone(), label.into()));
                }
                self.dropdown_row(
                    crate::t!("settings.video_hwaccel"),
                    DropKind::VideoHwaccel,
                    s.video_hwaccel.clone(),
                    hwaccel_opts,
                    cx,
                )
            })
            .child({
                use crate::settings::VisualModKind;
                let vm = s.visual_mods;
                let chip = |label: &'static str, kind: VisualModKind, cx: &mut Context<Self>| {
                    let on = vm.is_on(kind);
                    div()
                        .id(gpui::ElementId::Name(format!("vm-{label}").into()))
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .text_xs()
                        .cursor_pointer()
                        .hover(|st| st.bg(rgb(pal().ctl_hover)))
                        .bg(if on { rgb(pal().accent) } else { rgb(pal().ctl) })
                        .text_color(if on { rgb(0xffffff) } else { rgb(pal().text) })
                        .child(label)
                        .on_click(cx.listener(move |this, _e, _w, cx| {
                            this.toggle_visual_mod(kind);
                            cx.notify();
                        }))
                };
                div()
                    .flex()
                    .flex_row()
                    .justify_between()
                    .items_center()
                    .gap_4()
                    .px_2()
                    .py_2()
                    .border_b_1()
                    .border_color(rgb(pal().line2))
                    .text_sm()
                    .child(crate::t!("settings.visual_mods"))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .justify_end()
                            .gap_2()
                            .child(chip("HD", VisualModKind::Hidden, cx))
                            .child(chip("TC", VisualModKind::Traceable, cx))
                            .child(chip("FL", VisualModKind::Flashlight, cx))
                            .child(chip("BL", VisualModKind::Blinds, cx))
                            .child(chip("NS", VisualModKind::NoScope, cx)),
                    )
            })
            .child(self.toggle_row(crate::t!("settings.hide_gameplay"), s.gameplay_hidden, "gameplay_hidden", cx))
            .child(self.toggle_row(crate::t!("settings.break_lighten"), s.break_lighten, "break_lighten", cx))
            .child(self.toggle_row(crate::t!("settings.reduce_anim"), s.reduce_anim, "reduce_anim", cx))
            .child(self.toggle_row(crate::t!("settings.kiai_flash"), s.kiai_flash, "kiai_flash", cx))
            .child(self.slider_row(crate::t!("settings.bg_opacity"), "bg_opacity", s.bg_opacity, format!("{:.0}%", s.bg_opacity * 100.0), cx))
            .child(self.toggle_row(crate::t!("settings.snaking_in"), s.snaking_in, "snaking_in", cx))
            .child(self.toggle_row(crate::t!("settings.snaking_out"), s.snaking_out, "snaking_out", cx))
            .child(section(crate::t!("section.hud")))
            .child(self.toggle_row(crate::t!("settings.hud"), s.hud, "hud", cx))
            .child(self.toggle_row(crate::t!("settings.bpm"), s.bpm, "bpm", cx))
            .child(self.toggle_row(crate::t!("settings.pp"), s.pp, "pp", cx))
            .child(self.toggle_row(crate::t!("settings.judgement_counter"), s.judgement_counter, "judgement_counter", cx))
            .child(self.toggle_row(crate::t!("settings.break_overlay"), s.break_overlay, "break_overlay", cx))
            .child(self.toggle_row(crate::t!("settings.song_progress"), s.song_progress, "song_progress", cx))
            .child(self.toggle_row(crate::t!("settings.strain_graph"), s.strain_graph, "strain_graph", cx))
            .child(self.toggle_row(crate::t!("settings.key_flow"), s.key_flow, "key_flow", cx))
            .child(section(crate::t!("section.audio")))
            .child(self.toggle_row(crate::t!("settings.hitsound"), s.hitsound, "hitsound", cx))
            .child(self.toggle_row(crate::t!("settings.beatmap_hitsounds"), s.beatmap_hitsounds, "beatmap_hitsounds", cx))
            .child(self.toggle_row(crate::t!("settings.fade"), s.fade_audio, "fade_audio", cx))
            .child(self.step_row(crate::t!("settings.offset"), format!("{:.0} ms", s.audio_offset_ms), "offset", cx))
            .child(self.slider_row(crate::t!("settings.bgm_volume"), "bgm", s.volume, format!("{:.0}%", s.volume * 100.0), cx))
            .child(self.slider_row(crate::t!("settings.hits_volume"), "hits", s.hits_volume, format!("{:.0}%", s.hits_volume * 100.0), cx))
            .child(self.step_row(crate::t!("settings.speed"), format!("{:.2}x", s.speed), "speed", cx))
            .child(self.slider_row(crate::t!("settings.master"), "volume", s.master_volume, format!("{:.0}%", s.master_volume * 100.0), cx))
            .child(self.dropdown_row(crate::t!("settings.audio_device"), DropKind::AudioDevice, s.audio_device.clone().unwrap_or_default(), audio, cx))
            .child(section(crate::t!("section.skin")))
            .child(self.dropdown_row(crate::t!("section.skin"), DropKind::Skin, s.skin.clone().unwrap_or_default(), skins, cx))
            .child(self.toggle_row(crate::t!("settings.force_colours"), s.force_skin_colours, "force_skin_colours", cx))
            .child(self.toggle_row(crate::t!("settings.cursor"), s.cursor, "cursor", cx))
            .child(self.toggle_row(crate::t!("settings.cursor_trail"), s.cursor_trail, "cursor_trail", cx))
            .child(self.toggle_row(crate::t!("settings.cursor_ripples"), s.cursor_ripples, "cursor_ripples", cx))
            .child(self.step_row(crate::t!("settings.cursor_size"), format!("{:.2}", s.cursor_size), "cursor_size", cx))
            .children({
                #[cfg(not(target_os = "linux"))]
                {
                    vec![
                        section(crate::t!("section.hotkeys")).into_any_element(),
                        self.toggle_row(crate::t!("settings.hotkeys_enable"), s.hotkeys_enabled, "hotkeys_enabled", cx)
                            .into_any_element(),
                        self.hotkey_row(crate::t!("action.prev"), Field::HotkeyPrev, s.hotkey_prev.clone(), cx)
                            .into_any_element(),
                        self.hotkey_row(crate::t!("action.toggle"), Field::HotkeyToggle, s.hotkey_toggle.clone(), cx)
                            .into_any_element(),
                        self.hotkey_row(crate::t!("action.next"), Field::HotkeyNext, s.hotkey_next.clone(), cx)
                            .into_any_element(),
                        self.hotkey_row(
                            crate::t!("action.quick_delete"),
                            Field::HotkeyQuickDelete,
                            s.hotkey_quick_delete.clone(),
                            cx,
                        )
                        .into_any_element(),
                    ]
                }
                #[cfg(target_os = "linux")]
                {
                    Vec::<gpui::AnyElement>::new()
                }
            })
            .child(section(crate::t!("section.system")))
            .child(self.toggle_row(crate::t!("settings.play_on_start"), s.play_on_start, "play_on_start", cx))
            .child(self.toggle_row(crate::t!("settings.autostart"), s.autostart, "autostart", cx))
            .child(self.toggle_row(crate::t!("settings.log"), s.log_enabled, "log", cx))
            .child(self.toggle_row(crate::t!("settings.debug_window"), s.debug_window, "debug_window", cx))
            .child(self.dropdown_row(
                crate::t!("settings.on_close"),
                DropKind::CloseAction,
                s.close_action.clone().unwrap_or_default(),
                vec![
                    ("".into(), crate::t!("settings.close_ask").into()),
                    ("min".into(), crate::t!("settings.close_min").into()),
                    ("tray".into(), crate::t!("settings.close_tray").into()),
                    ("exit".into(), crate::t!("action.quit").into()),
                ],
                cx,
            ))
            .child(section(crate::t!("section.paths")))
            .child(self.path_row(crate::t!("settings.lazer_dir"), Field::LazerDir, s.lazer_dir.clone(), cx))
            .child(self.path_row(crate::t!("settings.stable_dir"), Field::StableDir, s.stable_dir.clone(), cx))
            .child(self.path_row("ffmpeg", Field::Ffmpeg, s.ffmpeg.clone(), cx))
            .child(self.path_row("ffprobe", Field::Ffprobe, s.ffprobe.clone(), cx))
            // 安装包不再内置 ffmpeg:给一个直达下载页的按钮
            .child(
                div()
                    .flex()
                    .flex_row()
                    .justify_end()
                    .pb_2()
                    .child(self.small_btn(crate::t!("btn.download_ffmpeg"), cx, |_this, cx| {
                        cx.open_url("https://ffmpeg.org/download.html");
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap_2()
                    .py_3()
                    .child(self.small_btn(crate::t!("btn.export_log"), cx, |this, _| this.export_log()))
                    .child(self.small_btn(crate::t!("btn.restore_wallpaper"), cx, |this, _| this.restore_wallpaper()))
                    .child(self.small_btn(crate::t!("btn.restart_wallpaper"), cx, |this, _| this.restart_child()))
                    // Windows 特有:桌面层次乱了 / 壁纸挂不上去时,重启 shell 重建
                    // Progman / DefView / WorkerW(任务栏会闪一下;壁纸进程自己重挂)。
                    .children(restart_explorer)
                    .child(self.small_btn(crate::t!("btn.reset_window"), cx, |this, _| {
                        // 回调里没有 Window,标记一下交给下一帧 render 处理
                        this.reset_window_pending = true;
                    }))
                    .child(self.small_btn(
                        crate::tf!("fmt.clear_overrides_btn", n = self.settings.set_overrides.len()),
                        cx,
                        |this, _| {
                            if this.settings.set_overrides.is_empty() {
                                this.toast(crate::t!("toast.no_overrides"));
                            } else {
                                this.ov_clear_confirm = true;
                            }
                        },
                    ))
                    .child(self.small_btn(crate::t!("btn.restore_defaults"), cx, |this, _| {
                        this.reset_confirm = true;
                    }))
                    .child(self.danger_btn(crate::t!("action.quit_app"), cx, |this, _| {
                        this.quit_now();
                    })),

            )

            )
            .child(self.tracked_scrollbar("settings", &self.settings_scroll, cx))
    }

    /// 单击行:切换右侧信息卡预览(不播放、不加入队列)。
    fn preview_set(&mut self, set_id: &str, sha2: Option<String>) {
        let same = self
            .preview
            .as_ref()
            .is_some_and(|(id, s)| id == set_id && s == &sha2);
        self.preview = if same { None } else { Some((set_id.to_string(), sha2)) };
    }

    fn resolve_override_diff(&self, set_id: &str, explicit_sha: Option<&str>) -> (Option<String>, Option<String>) {
        let sha2 = explicit_sha
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .or_else(|| {
                self.preview
                    .as_ref()
                    .and_then(|(pid, s)| (pid == set_id).then(|| s.clone()).flatten())
            })
            .or_else(|| {
                self.playing_track
                    .as_ref()
                    .and_then(|(pid, s, _)| (pid == set_id).then(|| s.clone()).flatten())
            })
            .or_else(|| {
                self.settings
                    .lazer_sha2
                    .clone()
                    .filter(|_| self.settings.lazer_set.as_deref() == Some(set_id))
            })
            .or_else(|| {
                self.queue
                    .iter()
                    .find(|t| t.set_id == set_id)
                    .and_then(|t| t.sha2.clone())
            })
            .or_else(|| self.policy_pick(set_id));
        let diff_name = sha2.as_deref().and_then(|sha| {
            self.lib
                .as_ref()
                .and_then(|l| self.set_idx.get(set_id).and_then(|i| l.sets.get(*i)))
                .and_then(|set| set.beatmaps.iter().find(|b| b.sha2 == sha))
                .map(|b| b.name.clone())
        });
        (sha2, diff_name)
    }

    fn open_overrides(&mut self) {
        let set_id = self
            .current_set_id()
            .or_else(|| self.queue.first().map(|t| t.set_id.clone()));
        let Some(set_id) = set_id else {
            self.toast(crate::t!("library.pick_first"));
            return;
        };
        let (sha2, diff_name) = self.resolve_override_diff(&set_id, None);
        let ov = self.settings.set_overrides.get(&set_id).cloned().unwrap_or_default();
        self.overrides = Some(OverrideEdit { set_id, sha2, diff_name, ov });
    }

    fn save_overrides(&mut self) {
        self.commit_num_edit();
        let Some(ed) = self.overrides.take() else { return };
        if ed.ov.enabled {
            self.settings.set_overrides.insert(ed.set_id.clone(), ed.ov);
        } else {
            self.settings.set_overrides.remove(&ed.set_id);
        }
        self.persist();
        // 正在播这首就原地重播,让新覆盖(含指定回放)立即生效
        if self.playing_track.as_ref().is_some_and(|(id, _, _)| id == &ed.set_id) {
            self.reload_current_track_inplace();
        }
        self.toast(if self.settings.set_overrides.contains_key(&ed.set_id) {
            crate::t!("override.enabled_this")
        } else {
            crate::t!("override.saved")
        });
    }

    fn reset_overrides(&mut self) {
        let Some(ed) = self.overrides.take() else { return };
        self.settings.set_overrides.remove(&ed.set_id);
        self.persist();
        if self.playing_track.as_ref().is_some_and(|(id, _, _)| id == &ed.set_id) {
            self.reload_current_track_inplace();
        }
        self.toast(crate::t!("toast.global_restored"));
    }

    /// 原生文件/目录选择(Windows IFileDialog / Linux XDG portal;后台线程,
    /// 结果在 poll 里落账)。
    fn browse(&mut self, field: Field) {
        // 起始目录用当前值:手填过路径时直接打开到那儿,省得每次从头翻
        let start = match field {
            Field::LazerDir => self.settings.lazer_dir.clone(),
            Field::StableDir => self.settings.stable_dir.clone(),
            Field::TorusDir => self.settings.torus_dir.clone(),
            Field::OvReplay => self.overrides.as_ref().and_then(|ed| {
                let sha = ed.sha2.as_deref().unwrap_or("");
                ed.ov
                    .replay_for(sha)
                    .or_else(|| {
                        if !sha.is_empty() {
                            ed.ov.replay_by_diff.get(sha).map(String::as_str)
                        } else {
                            None
                        }
                    })
                    .or(ed.ov.replay_path.as_deref())
                    .and_then(|p| Path::new(p).parent())
                    .map(|p| p.to_string_lossy().into_owned())
            }),
            _ => None,
        }
        .map(PathBuf::from)
        .filter(|p| p.is_dir());
        #[cfg(windows)]
        let parent = MAIN_HWND.load(std::sync::atomic::Ordering::Relaxed);
        std::thread::spawn(move || {
            let mut dialog = rfd::FileDialog::new();
            if let Some(dir) = &start {
                dialog = dialog.set_directory(dir);
            }
            // 有 owner 才会前置/模态;主窗口还没建好时退化成无 owner
            #[cfg(windows)]
            {
                if let Some(h) = std::num::NonZeroIsize::new(parent) {
                    dialog = dialog.set_parent(&RawParent(h));
                }
            }
            let picked = match field {
                Field::Ffmpeg | Field::Ffprobe => dialog.pick_file(),
                Field::OvReplay => dialog.add_filter("osu! replay", &["osr"]).pick_file(),
                _ => dialog.pick_folder(),
            };
            if let Some(p) = picked {
                PICKED.lock().unwrap().push((field, p));
            }
        });
    }

    /// 在 PATH 里找可执行文件,返回第一个命中的完整路径。
    ///
    /// Windows 上要按 `PATHEXT` 补扩展名:命令行里写 `ffmpeg` 时系统会自己
    /// 找到 `ffmpeg.exe`,但 `dir.join("ffmpeg").is_file()` 找不到 —— 之前
    /// 设置页明明 PATH 里有 ffmpeg 却显示 ✗ 就是这个原因。
    fn which_in_path(name: &str) -> Option<PathBuf> {
        let paths = std::env::var_os("PATH")?;
        let mut exts: Vec<String> = vec![String::new()];
        if cfg!(windows) {
            let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
            exts.extend(
                pathext
                    .split(';')
                    .map(str::trim)
                    .filter(|e| !e.is_empty())
                    .map(str::to_ascii_lowercase),
            );
        }
        std::env::split_paths(&paths)
            .filter(|dir| !dir.as_os_str().is_empty())
            .find_map(|dir| {
                exts.iter()
                    .map(|ext| dir.join(format!("{name}{ext}")))
                    .find(|p| p.is_file())
            })
    }
    /// 采集"自动检测"的路径(注册表 / storage.ini / PATH 扫描)。
    ///
    /// 这些探测是真实 I/O,而 gpui 每帧都会重跑一遍 `render`;所以只在
    /// **可能变化时**采集(启动、改路径、换曲库源、刷新曲库、切到设置页),
    /// 而不是逐帧做,也不靠 TTL 过期。
    fn refresh_probes(&mut self) {
        let lazer_custom = self
            .settings
            .lazer_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let stable_custom = self
            .settings
            .stable_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let lazer_custom_ok = crate::lazer::set_custom_data_dir(lazer_custom.map(Path::new)).is_ok();
        let stable_custom_ok =
            crate::stable::set_custom_stable_dir(stable_custom.map(Path::new)).is_ok();
        self.probe_lazer_root = crate::lazer::data_root();
        self.probe_stable_root = crate::stable::stable_root();
        self.probe_realm = crate::lazer::realm_path();
        self.probe_lazer_ok = if lazer_custom.is_some() {
            lazer_custom_ok
        } else {
            self.probe_lazer_root.is_some()
        };
        self.probe_stable_ok = if stable_custom.is_some() {
            stable_custom_ok
        } else {
            self.probe_stable_root.is_some()
        };
        self.probe_ffmpeg = Self::which_in_path("ffmpeg");
        self.probe_ffprobe = Self::which_in_path("ffprobe");
        self.refresh_torus_probe();
    }

    fn refresh_torus_probe(&mut self) {
        match self
            .settings
            .torus_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            None => {
                self.probe_torus_ok = true;
                self.probe_torus_err = None;
            }
            Some(dir) => match osu_replay_render::FontOverrides::from_dir(Path::new(dir)) {
                Ok(_) => {
                    self.probe_torus_ok = true;
                    self.probe_torus_err = None;
                }
                Err(e) => {
                    self.probe_torus_ok = false;
                    self.probe_torus_err = Some(e);
                }
            },
        }
    }

    fn path_ok(&self, field: Field, v: &Option<String>) -> bool {
        match field {
            Field::LazerDir => self.probe_lazer_ok,
            Field::StableDir => self.probe_stable_ok,
            Field::Ffmpeg => v
                .as_deref()
                .map(|p| Path::new(p).is_file())
                .unwrap_or_else(|| self.probe_ffmpeg.is_some()),
            Field::Ffprobe => v
                .as_deref()
                .map(|p| Path::new(p).is_file())
                .unwrap_or_else(|| self.probe_ffprobe.is_some()),
            Field::TorusDir => self.probe_torus_ok,
            _ => true,
        }
    }

    fn export_log(&mut self) {
        let src = crate::logging::default_path();
        let Some(src) = src else { return };
        let dst = data_dir().join(format!(
            "aria-log-{}.txt",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0)
        ));
        match std::fs::copy(&src, &dst) {
            Ok(_) => self.toast(crate::tf!("fmt.log_exported", path = dst.display())),
            Err(e) => self.toast(crate::tf!("fmt.export_failed", err = e)),
        }
    }

    fn restore_wallpaper(&mut self) {
        self.unload();
        #[cfg(windows)]
        {
            crate::win::refresh_desktop();
            self.toast(crate::t!("toast.wallpaper_restored"));
        }
        #[cfg(target_os = "linux")]
        {
            self.kde_restored_manually = true;
            match crate::kde::restore_wallpaper() {
                Ok(()) => self.toast(crate::t!("toast.wallpaper_restored")),
                Err(e) => self.toast(crate::tf!("fmt.restore_failed", err = e)),
            }
        }
    }

    fn restart_child(&mut self) {
        let was_playing = self.playing;
        let was_from_queue = self.playing_from_queue;
        let (dur, eff_speed) = self.status_dur_and_speed();
        let resume_secs = interp_progress_secs(
            self.prog_ms,
            self.prog_at,
            std::time::Instant::now(),
            self.playing,
            self.awaiting_start,
            eff_speed,
            dur,
        );
        let resume_track = self.playing_track.clone().or_else(|| {
            let loaded = self.status.lock().map(|s| s.duration > 0.0).unwrap_or(false) || was_playing;
            if !loaded {
                return None;
            }
            self.settings
                .lazer_set
                .clone()
                .map(|id| (id, self.settings.lazer_sha2.clone(), 0))
                .or_else(|| {
                    self.queue
                        .get(self.pos)
                        .map(|t| (t.set_id.clone(), t.sha2.clone(), t.mods))
                })
        });
        if let Some(mut c) = self.child.take() {
            let _ = c.child.kill();
            let _ = c.child.wait();
        }
        if let Ok(mut st) = self.status.lock() {
            st.t = 0.0;
            st.playing = false;
            st.ended = false;
        }
        self.child = spawn_wallpaper(self.status.clone());
        // 重启出来的进程同样要补齐设置(渲染模式/帧率/显示器等),否则会退回默认;
        // 子进程按需在 Load 时建壁纸窗口,若之前在播放/暂停着曲目则原地重载恢复。
        if self.child.is_some() {
            self.send_child_settings();
            if let Some((set_id, sha, mods)) = resume_track {
                let start_ms = if dur > 0.0 && resume_secs >= dur - 0.5 {
                    0.0
                } else {
                    (resume_secs * 1000.0) as f32
                };
                self.play_at(
                    &set_id,
                    sha.as_deref(),
                    mods,
                    start_ms,
                    start_ms == 0.0 && self.settings.start_from_preview,
                    was_from_queue,
                );
                if !was_playing {
                    self.playing = false;
                    self.send(json!({"cmd": "pause"}));
                }
            }
            self.toast(crate::t!("toast.wallpaper_restarted"));
        } else {
            self.playing = false;
            self.toast(crate::t!("toast.wallpaper_failed"));
        }
    }

    fn dropdown_row(
        &self,
        label: &'static str,
        kind: DropKind,
        current: String,
        options: Vec<(String, String)>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .flex()
            .flex_row()
            .justify_between()
            .items_center()
            .px_2()
            .py_2()
            .border_b_1()
            .border_color(rgb(pal().line2))
            .text_sm()
            .child(label)
            .child(self.dropdown(kind, current, options, cx))
    }

    fn cycle_row(&self, label: &'static str, value: String, kind: &'static str, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_row()
            .justify_between()
            .items_center()
            .px_2()
            .py_2()
            .border_b_1()
            .border_color(rgb(pal().line2))
            .text_sm()
            .child(label)
            .child(
                div()
                    .id(gpui::ElementId::Name(format!("cy{kind}").into()))
                    .px_2()
                    .rounded_md()
                    .bg(rgb(pal().ctl))
                    .child(value)
                    .on_click(cx.listener(move |this, _e, _w, cx| {
                        this.cycle(kind);
                        cx.notify();
                    })),
            )
    }

    fn step_row(&self, label: &'static str, value: String, kind: &'static str, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_row()
            .justify_between()
            .items_center()
            .px_2()
            .py_2()
            .border_b_1()
            .border_color(rgb(pal().line2))
            .text_sm()
            .child(label)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap_1()
                    .items_center()
                    .child(
                        div()
                            .id(gpui::ElementId::Name(format!("mn{kind}").into()))
                            .px_2()
                            .rounded_md()
                            .bg(rgb(pal().ctl))
                            .child("−")
                            .on_click(cx.listener(move |this, _e, _w, cx| {
                                this.bump(kind, -1.0);
                                cx.notify();
                            })),
                    )
                    .child(match Self::num_field(kind) {
                        Some(field) => self
                            .text_field(field, &value, 84.0, cx)
                            .into_any_element(),
                        None => div()
                            .w(px(84.0))
                            .text_xs()
                            .text_color(rgb(pal().dim))
                            .child(value.clone())
                            .into_any_element(),
                    })
                    .child(
                        div()
                            .id(gpui::ElementId::Name(format!("pl{kind}").into()))
                            .px_2()
                            .rounded_md()
                            .bg(rgb(pal().ctl))
                            .child("+")
                            .on_click(cx.listener(move |this, _e, _w, cx| {
                                this.bump(kind, 1.0);
                                cx.notify();
                            })),
                    ),
            )
    }

    /// 0..1 的横向滑杆(设置页的音量/背景亮度):点击轨道即定位、按住
    /// 拖动自由调值(按 1% 量化);右侧仍有数值输入框可直接键入。
    fn fader(&self, kind: &'static str, frac: f32, width: f32, cx: &mut Context<Self>) -> impl IntoElement {
        let f = frac.clamp(0.0, 1.0);
        // MouseDownEvent 不带元素 bounds,点击定位要在 prepaint 时记下轨道
        // 的绝对位置和宽度(第一个子元素是铺满整条的背景轨)。
        let track_bounds: std::rc::Rc<std::cell::Cell<Option<(f32, f32)>>> =
            std::rc::Rc::new(std::cell::Cell::new(None));
        let bounds_sink = track_bounds.clone();
        let fader = div()
            .relative()
            .w(px(width))
            .h(px(20.0))
            .flex()
            .items_center()
            .on_children_prepainted(move |children, _w, _cx| {
                if let Some(bg) = children.first() {
                    let w: f32 = bg.size.width.into();
                    if w > 0.0 {
                        bounds_sink.set(Some((f32::from(bg.origin.x), w)));
                    }
                }
            })
            .id(gpui::ElementId::Name(format!("fader{kind}").into()));
        fader
            .cursor_pointer()
            .on_mouse_down(gpui::MouseButton::Left, {
                let track_bounds = track_bounds.clone();
                cx.listener(move |this, e: &gpui::MouseDownEvent, _w, cx| {
                    // 先落账正在编辑的数值,避免随后又被输入框里的旧值覆盖
                    this.commit_num_edit();
                    if let Some((x0, w)) = track_bounds.get() {
                        if w > 0.0 {
                            let r = (f32::from(e.position.x) - x0) / w;
                            if this.set_fader_ratio(kind, r) {
                                cx.notify();
                            }
                        }
                    }
                })
            })
            .on_drag(SettingDrag(kind), |_, _, _, cx| cx.new(|_| DragGhost))
            .on_drag_move::<SettingDrag>(cx.listener(move |this, e: &gpui::DragMoveEvent<SettingDrag>, _w, cx| {
                // 所有滑杆共用一个载荷类型:只处理自己那条
                if e.drag(cx).0 != kind {
                    return;
                }
                let w: f32 = e.bounds.size.width.into();
                if w <= 0.0 {
                    return;
                }
                let x: f32 = e.event.position.x.into();
                let r = (x - f32::from(e.bounds.origin.x)) / w;
                if this.set_fader_ratio(kind, r) {
                    cx.notify();
                }
            }))
            .child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .top(px(7.0))
                    .h(px(6.0))
                    .rounded_full()
                    .bg(rgb(pal().line)),
            )
            .child(
                div()
                    .absolute()
                    .left_0()
                    .top(px(7.0))
                    .h(px(6.0))
                    .w(gpui::relative(f))
                    .rounded_full()
                    .bg(rgb(pal().accent)),
            )
            .child(
                div()
                    .absolute()
                    .top(px(2.0))
                    .left(gpui::relative(f))
                    .ml(px(-8.0))
                    .size(px(16.0))
                    .rounded_full()
                    .bg(rgb(0xffffff))
                    .border_2()
                    .border_color(rgb(pal().accent)),
            )
    }

    /// 滑杆比例 → 1% 量化后的值并落账;返回值是否有变化(没变就不重绘)。
    fn set_fader_ratio(&mut self, kind: &'static str, r: f32) -> bool {
        let v = ((f64::from(r.clamp(0.0, 1.0)) * 100.0).round() / 100.0).clamp(0.0, 1.0);
        if (self.num_value(kind) - v).abs() > 0.004 {
            self.set_num(kind, v);
            true
        } else {
            false
        }
    }

    /// 滑杆 + 数值输入的行(替代 step_row 的 −/+,仍可直接键入数值)。
    fn slider_row(
        &self,
        label: &'static str,
        kind: &'static str,
        frac: f32,
        value: String,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let field = Self::num_field(kind);
        div()
            .flex()
            .flex_row()
            .justify_between()
            .items_center()
            .px_2()
            .py_2()
            .border_b_1()
            .border_color(rgb(pal().line2))
            .text_sm()
            .child(label)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(self.fader(kind, frac, 180.0, cx))
                    .child(match field {
                        Some(f) => self
                            .text_field(f, &value, 84.0, cx)
                            .into_any_element(),
                        None => div()
                            .w(px(84.0))
                            .text_xs()
                            .text_color(rgb(pal().dim))
                            .child(value.clone())
                            .into_any_element(),
                    }),
            )
    }

    fn toggle_row(&self, label: &'static str, on: bool, kind: &'static str, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_row()
            .justify_between()
            .items_center()
            .px_2()
            .py_2()
            .border_b_1()
            .border_color(rgb(pal().line2))
            .text_sm()
            .child(label)
            .child(
                div()
                    .id(gpui::ElementId::Name(format!("tg{kind}").into()))
                    .px_2()
                    .rounded_md()
                    .cursor_pointer()
                    .bg(if on { rgb(pal().accent) } else { rgb(pal().ctl) })
                    .child(if on { crate::t!("label.on") } else { crate::t!("label.off") })
                    .on_click(cx.listener(move |this, _e, _w, cx| {
                        this.toggle(kind);
                        cx.notify();
                    })),
            )
    }

    fn path_row(&self, label: &'static str, field: Field, value: Option<String>, cx: &mut Context<Self>) -> impl IntoElement {
        let ok = self.path_ok(field, &value);
        // 未手动指定时显示自动检测到的路径(探测结果带 5s 缓存,不逐帧读注册表/扫 PATH)
        // 未手动指定时显示自动检测到的路径(采集结果,不在这里现场探测)
        let effective = value.clone().or_else(|| match field {
            Field::LazerDir => self
                .probe_lazer_root
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            Field::StableDir => self
                .probe_stable_root
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            // PATH 自动检测:显示命中的完整路径(能看出用的是哪一个),找不到就是 None
            Field::Ffmpeg => self.probe_ffmpeg.as_ref().map(|p| p.display().to_string()),
            Field::Ffprobe => self.probe_ffprobe.as_ref().map(|p| p.display().to_string()),
            _ => None,
        });
        let is_default = value.is_none();
        let shown = effective.clone().unwrap_or_else(|| {
            if field == Field::TorusDir {
                crate::t!("settings.torus_builtin").to_string()
            } else {
                crate::t!("field.not_found").to_string()
            }
        });
        let sub_hint: Option<(&'static str, u32)> = if field == Field::TorusDir && !ok {
            Some((crate::t!("settings.torus_fallback"), 0xe06060))
        } else if is_default && field != Field::TorusDir {
            Some((crate::t!("field.auto_detect"), pal().dim))
        } else {
            None
        };
        div()
            .flex()
            .flex_row()
            .justify_between()
            .items_center()
            .gap_2()
            .px_2()
            .py_2()
            .border_b_1()
            .border_color(rgb(pal().line2))
            .text_sm()
            .child(div().flex().flex_row().gap_1().items_center().child(label).child(
                div()
                    .text_xs()
                    .text_color(if ok { rgb(0x60c080) } else { rgb(0xe06060) })
                    .child(if ok { "✓" } else { "✗" }),
            ))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w(px(0.0))
                    .overflow_hidden()
                    .child(
                        div()
                            .text_xs()
                            .text_color(if ok { rgb(pal().text) } else { rgb(0xe06060) })
                            .child(shown),
                    )
                    .children(sub_hint.map(|(txt, col)| div().text_xs().text_color(rgb(col)).child(txt))),
            )
            // 四行按钮同标签、同调用点:必须带 field 当 key,否则只有第一行能点
            .child(self.small_btn_keyed(crate::t!("btn.browse"), format!("{field:?}"), None, cx, move |this, _| this.browse(field)))
            .child(self.small_btn_keyed(crate::t!("btn.restore_default"), format!("{field:?}"), Some(96.0), cx, move |this, _| {
                match field {
                    Field::LazerDir => this.settings.lazer_dir = None,
                    Field::StableDir => this.settings.stable_dir = None,
                    Field::Ffmpeg => this.settings.ffmpeg = None,
                    Field::Ffprobe => this.settings.ffprobe = None,
                    Field::TorusDir => {
                        this.settings.torus_dir = None;
                        this.refresh_torus_probe();
                    }
                    _ => {}
                }
                match field {
                    Field::LazerDir | Field::StableDir => this.spawn_library_load(),
                    Field::TorusDir => {
                        this.send(json!({"cmd": "set_torus_dir", "dir": serde_json::Value::Null}));
                    }
                    _ => {
                        this.send(json!({"cmd": "set_ffmpeg_bins",
                            "ffmpeg": this.settings.ffmpeg,
                            "ffprobe": this.settings.ffprobe}));
                    }
                }
                this.persist();
            }))
    }

    /// 一行快捷键:说明 + 组合键文本框 + 清除。
    #[cfg(not(target_os = "linux"))]
    fn hotkey_row(
        &self,
        label: &'static str,
        field: Field,
        value: Option<String>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let shown = value.unwrap_or_default();
        div()
            .flex()
            .flex_row()
            .justify_between()
            .items_center()
            .gap_2()
            .px_2()
            .py_2()
            .border_b_1()
            .border_color(rgb(pal().line2))
            .text_sm()
            .child(label)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(self.text_field(field, &shown, 200.0, cx))
                    // id 按 field 区分:三行同标签按钮不能共用交互状态
                    .child(
                        div()
                            .id(gpui::ElementId::Name(format!("hkclear{field:?}").into()))
                            .px_3()
                            .py_2()
                            .rounded_md()
                            .bg(rgb(pal().ctl))
                            .text_sm()
                            .cursor_pointer()
                            .hover(|st| st.bg(rgb(pal().ctl_hover)))
                            .child(crate::t!("btn.clear"))
                            .on_click(cx.listener(move |this, _e, _w, cx| {
                                this.commit_num_edit();
                                match field {
                                    Field::HotkeyPrev => this.settings.hotkey_prev = None,
                                    Field::HotkeyToggle => this.settings.hotkey_toggle = None,
                                    Field::HotkeyNext => this.settings.hotkey_next = None,
                                    Field::HotkeyQuickDelete => this.settings.hotkey_quick_delete = None,
                                    _ => {}
                                }
                                this.apply_hotkeys();
                                this.persist();
                                cx.notify();
                            })),
                    ),
            )
    }

    /// 通用滑块:圆角轨道 + 高亮进度 + 圆形滑钮;拖动时按元素 bounds 换算比例。
    fn slider(
        &self,
        id: &'static str,
        frac: f32,
        width: Option<f32>,
        kind: SliderKind,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let f = frac.clamp(0.0, 1.0);
        // 进度条比音量条更高、更好点(轨道 8px,命中区 24px)
        let seek = kind == SliderKind::Seek;
        let hit_h = if seek { 24.0 } else { 18.0 };
        let bar_h = if seek { 8.0 } else { 4.0 };
        let bar_top = if seek { 8.0 } else { 7.0 };
        let thumb = if seek { 14.0 } else { 12.0 };
        // MouseDownEvent 不带元素 bounds(只有拖动事件带),点击换算比例要
        // 自己记:第一个子元素是铺满轨道的背景条(left_0/right_0),prepaint
        // 时把它的位置和宽度存下来,按下时就能立刻定位。
        let track_bounds: std::rc::Rc<std::cell::Cell<Option<(f32, f32)>>> =
            std::rc::Rc::new(std::cell::Cell::new(None));
        let track_bounds_sink = track_bounds.clone();
        let mut track = div()
            .relative()
            .h(px(hit_h))
            .flex()
            .items_center()
            .on_children_prepainted(move |children, _w, _cx| {
                if let Some(bg) = children.first() {
                    let w: f32 = bg.size.width.into();
                    if w > 0.0 {
                        track_bounds_sink.set(Some((f32::from(bg.origin.x), w)));
                    }
                }
            })
            .id(id);
        if let Some(w) = width {
            track = track.w(px(w));
        } else {
            track = track.flex_1();
        }
        let kiai_segments: Vec<(f32, f32)> = if seek && self.settings.show_kiai_bar {
            if let Ok(st) = self.status.lock() {
                if st.duration > 0.0 && !st.kiai_ranges.is_empty() {
                    st.kiai_ranges
                        .iter()
                        .filter_map(|&(s_sec, e_sec)| {
                            let l = (s_sec / st.duration).clamp(0.0, 1.0) as f32;
                            let r = (e_sec / st.duration).clamp(0.0, 1.0) as f32;
                            let w = r - l;
                            (w > 0.001).then_some((l, w))
                        })
                        .collect()
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };
        let track = track
            .child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .top(px(bar_top))
                    .h(px(bar_h))
                    .rounded_full()
                    .bg(rgb(pal().line)),
            )
            .child(
                div()
                    .absolute()
                    .left_0()
                    .top(px(bar_top))
                    .h(px(bar_h))
                    .w(gpui::relative(f))
                    .rounded_full()
                    .bg(rgb(pal().accent)),
            )
            .children(kiai_segments.into_iter().flat_map(move |(l, w)| {
                [
                    div()
                        .absolute()
                        .left(gpui::relative(l))
                        .top(px(bar_top))
                        .h(px(bar_h))
                        .w(gpui::relative(w))
                        .rounded_full()
                        .bg(rgba(0xf59e0b48)),
                    div()
                        .absolute()
                        .left(gpui::relative(l))
                        .top(px(bar_top - 4.0))
                        .h(px(2.5))
                        .w(gpui::relative(w))
                        .rounded_full()
                        .bg(rgb(0xf59e0b)),
                ]
            }))
            .child(
                div()
                    .absolute()
                    .top(px((hit_h - thumb) / 2.0))
                    .left(gpui::relative(f))
                    .ml(px(-thumb / 2.0))
                    .size(px(thumb))
                    .rounded_full()
                    .bg(rgb(0xffffff))
                    .border_2()
                    .border_color(rgb(pal().accent)),
            );
        // 两种滑块用不同拖动载荷类型,避免同时响应
        match kind {
            SliderKind::Seek => track
                // 单击即跳:GPUI 的 on_drag_move 要越过拖动阈值才触发,纯点击
                // 收不到任何回调,所以按下时直接用记录的轨道宽度换算。
                .on_mouse_down(gpui::MouseButton::Left, {
                    let track_bounds = track_bounds.clone();
                    cx.listener(move |this, e: &gpui::MouseDownEvent, _w, cx| {
                        if let Some((x0, w)) = track_bounds.get() {
                            let r = (f32::from(e.position.x) - x0) / w;
                            if this.seek_to_frac(r) {
                                cx.notify();
                            }
                        }
                    })
                })
                .on_drag(SeekDrag, |_, _, _, cx| cx.new(|_| DragGhost))
                .on_drag_move::<SeekDrag>(cx.listener(|this, e: &gpui::DragMoveEvent<SeekDrag>, _w, cx| {
                    let w: f32 = e.bounds.size.width.into();
                    if w <= 0.0 {
                        return;
                    }
                    let x: f32 = e.event.position.x.into();
                    let r = (x - f32::from(e.bounds.origin.x)) / w;
                    if this.seek_to_frac(r) {
                        cx.notify();
                    }
                })),
            SliderKind::StarMin => track
                .on_drag(StarMinDrag, |_, _, _, cx| cx.new(|_| DragGhost))
                .on_drag_move::<StarMinDrag>(cx.listener(|this, e: &gpui::DragMoveEvent<StarMinDrag>, _w, cx| {
                    let w: f32 = e.bounds.size.width.into();
                    if w <= 0.0 {
                        return;
                    }
                    let x: f32 = e.event.position.x.into();
                    let r = ((x - f32::from(e.bounds.origin.x)) / w).clamp(0.0, 1.0);
                    this.star_draft.0 = (r as f64 * 12.0 * 2.0).round() / 2.0;
                    if this.star_draft.1 > 0.0 && this.star_draft.0 > this.star_draft.1 {
                        this.star_draft.1 = this.star_draft.0;
                    }
                    cx.notify();
                })),
            SliderKind::StarMax => track
                .on_drag(StarMaxDrag, |_, _, _, cx| cx.new(|_| DragGhost))
                .on_drag_move::<StarMaxDrag>(cx.listener(|this, e: &gpui::DragMoveEvent<StarMaxDrag>, _w, cx| {
                    let w: f32 = e.bounds.size.width.into();
                    if w <= 0.0 {
                        return;
                    }
                    let x: f32 = e.event.position.x.into();
                    let r = ((x - f32::from(e.bounds.origin.x)) / w).clamp(0.0, 1.0);
                    let v = (r as f64 * 12.0 * 2.0).round() / 2.0;
                    this.star_draft.1 = if v >= 12.0 { 0.0 } else { v.max(this.star_draft.0) };
                    cx.notify();
                })),
            SliderKind::Volume => track
                .on_drag(VolumeDrag, |_, _, _, cx| cx.new(|_| DragGhost))
                .on_drag_move::<VolumeDrag>(cx.listener(|this, e: &gpui::DragMoveEvent<VolumeDrag>, _w, cx| {
                    let w: f32 = e.bounds.size.width.into();
                    if w <= 0.0 {
                        return;
                    }
                    let x: f32 = e.event.position.x.into();
                    let r = ((x - f32::from(e.bounds.origin.x)) / w).clamp(0.0, 1.0);
                    this.settings.master_volume = r;
                    this.send(json!({"cmd": "set_master", "v": r}));
                    this.persist();
                    cx.notify();
                })),
        }
    }

    /// 点击播放条封面:如果"正在放的那首"在播放列表里,就切到列表并定位到它;
    /// 不在列表里(曲库直接点播)则什么都不做 —— 不跳视图、不滚动、不清预览。
    fn focus_playing_in_queue(&mut self) {
        let Some(set_id) = self.settings.lazer_set.clone() else {
            return;
        };
        let sha = self.settings.lazer_sha2.clone();
        // 同一个谱面集可能在列表里出现多次(不同难度/mods):优先 set+难度 精确匹配
        let idx = sha
            .as_ref()
            .and_then(|s| {
                self.queue
                    .iter()
                    .position(|q| q.set_id == set_id && q.sha2.as_ref() == Some(s))
            })
            .or_else(|| self.queue.iter().position(|q| q.set_id == set_id));
        let Some(i) = idx else {
            return;
        };
        self.pos = i;
        self.settings.playlist_pos = i;
        self.preview = None;
        self.view = View::Queue;
        // 普通模式:只滚到当前曲目,不进入多选、也不自动勾选
        self.select_mode = false;
        self.selected.clear();
        self.sel_anchor = None;
        self.ctx = None;
        self.ctx_multi = false;
        self.persist();
        // 先用当前队列长度同步 item 数,否则下面设置的定位会被 reset 清掉
        let count = self.queue.len();
        if self.queue_list.item_count() != count {
            self.queue_list.reset(count);
        }
        self.queue_list.scroll_to(gpui::ListOffset {
            item_ix: i,
            offset_in_item: px(0.0),
        });
    }

    fn play_bar(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let (t, dur) = {
            let (dur, eff_speed) = self.status_dur_and_speed();
            // 子进程每秒才报一次状态,这里用本地时钟插值,避免进度条一格一格跳
            let t = interp_progress_secs(
                self.prog_ms,
                self.prog_at,
                std::time::Instant::now(),
                self.playing,
                self.awaiting_start,
                eff_speed,
                dur,
            );
            (t, dur)
        };
        let frac = if dur > 0.0 { (t / dur).clamp(0.0, 1.0) as f32 } else { 0.0 };
        // 播放条只反映"实际在放的那首":
        // 以真正下发 load 的目标为准(settings.lazer_set / lazer_sha2),
        // 队列只是它的一个来源 —— 从曲库直接点播时,队列位置可能还停在别的歌上。
        let playing_set = self
            .settings
            .lazer_set
            .clone()
            .or_else(|| self.queue.get(self.pos).map(|q| q.set_id.clone()));
        let playing_sha = self.settings.lazer_sha2.clone().or_else(|| {
            self.queue
                .iter()
                .find(|q| Some(&q.set_id) == playing_set.as_ref())
                .and_then(|q| q.sha2.clone())
        });
        // 难度显示名:优先查库,库还没加载完就用上次记下的名字(绝不显示 sha2)
        let playing_diff_name = playing_sha
            .as_ref()
            .and_then(|sha| {
                let set = self.lib.as_ref().and_then(|l| {
                    self.set_idx
                        .get(playing_set.as_deref()?)
                        .and_then(|i| l.sets.get(*i))
                })?;
                set.beatmaps.iter().find(|b| &b.sha2 == sha).map(|b| b.name.clone())
            })
            .or_else(|| self.settings.lazer_diff.clone());
        let now = {
            // 优先用库里的原名/unicode 名现挑(队列里存的是入队时的文本)
            let unicode = self.settings.display_unicode;
            let from_lib = playing_set.as_ref().and_then(|id| {
                self.all_rows.iter().find(|r| &r.set_id == id).map(|r| {
                    format!(
                        "{} - {}",
                        pick_text(&r.title_raw, &r.title_u, unicode),
                        pick_text(&r.artist_raw, &r.artist_u, unicode)
                    )
                })
            });
            from_lib
                .or_else(|| {
                    playing_set
                        .as_ref()
                        .and_then(|id| self.queue.iter().find(|q| &q.set_id == id))
                        .map(|q| {
                            format!(
                                "{} - {}",
                                pick_text(&q.title, &q.title_u, unicode),
                                pick_text(&q.artist, &q.artist_u, unicode)
                            )
                        })
                })
                .filter(|t| t != " - ")
                .unwrap_or_else(|| crate::t!("queue.not_playing").to_string())
        };

        div()
            .flex()
            .flex_col()
            .gap_1()
            .px_4()
            .py_2()
            .bg(rgb(pal().panel))
            .border_t_1()
            .border_color(rgb(pal().line))
            // 第一行:进度条(时间 + 滑块,整行拉伸)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .w(px(40.0))
                            .text_xs()
                            .text_color(rgb(pal().dim))
                            .child(format!("{}:{:02}", (t as u64) / 60, (t as u64) % 60)),
                    )
                    .child(self.slider("seek", frac, None, SliderKind::Seek, cx))
                    .child(
                        div()
                            .w(px(40.0))
                            .text_xs()
                            .text_color(rgb(pal().dim))
                            .child(format!("{}:{:02}", (dur as u64) / 60, (dur as u64) % 60)),
                    ),
            )
            // 第二行:播控 + 曲目 + 音量
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(self.icon_btn("prev", TransportIcon::Prev, false, cx, |this, _| this.step(-1)))
                    .child(self.icon_btn(
                        "toggle",
                        if self.playing { TransportIcon::Pause } else { TransportIcon::Play },
                        true,
                        cx,
                        |this, _| this.toggle_pause(),
                    ))
                    .child(self.icon_btn("next", TransportIcon::Next, false, cx, |this, _| this.step(1)))
                    .child({
                        // 难度框的"主体":预览优先(预览时就是想在播放条挑难度开播),
                        // 没有预览时才是正在放的那首。曲库预览的曲目还没进播放列表,
                        // 以前这里会因为没有队列行而一个难度都列不出来。
                        let ui_set = self
                            .preview
                            .as_ref()
                            .map(|(id, _)| id.clone())
                            .or_else(|| playing_set.clone());
                        let previewing = self.preview.is_some();
                        let ui_sha = if previewing {
                            self.preview.as_ref().and_then(|(_, s)| s.clone())
                        } else {
                            playing_sha.clone()
                        };
                        let cur_set = ui_set.as_ref().and_then(|id| {
                            self.lib
                                .as_ref()
                                .and_then(|l| self.set_idx.get(id.as_str()).and_then(|i| l.sets.get(*i)))
                        });
                        let (mut opts, cur) = match cur_set {
                            Some(set) => {
                                let mut bs: Vec<&crate::lazer::LazerBeatmap> =
                                    set.beatmaps.iter().collect();
                                bs.sort_by(|a, b| a.star_rating.total_cmp(&b.star_rating));
                                let opts: Vec<(String, String)> = bs
                                    .iter()
                                    .map(|b| {
                                        (b.sha2.clone(), format!("{} ★{:.2}", b.name, b.star_rating))
                                    })
                                    .collect();
                                let cur = ui_sha
                                    .clone()
                                    .or_else(|| {
                                        self.queue
                                            .iter()
                                            .find(|q| Some(&q.set_id) == ui_set.as_ref())
                                            .and_then(|q| q.sha2.clone())
                                    })
                                    .or_else(|| ui_set.as_ref().and_then(|id| self.policy_pick(id)))
                                    .unwrap_or_default();
                                (opts, cur)
                            }
                            None => (Vec::new(), ui_sha.clone().unwrap_or_default()),
                        };
                        opts.truncate(60);
                        // 库还没就绪(=这一档不在选项里)时,别把 sha2 当难度名显示
                        if !cur.is_empty() && !opts.iter().any(|(v, _)| v == &cur) {
                            // 预览时不能借用"正在播的那首"的难度名,会串台
                            let name = if previewing {
                                "…".to_string()
                            } else {
                                playing_diff_name.clone().unwrap_or_else(|| "…".to_string())
                            };
                            opts.insert(0, (cur.clone(), name));
                        }
                        // 播放条难度框固定长度(240px):不随难度名长短伸缩,
                        // 超长名字单行省略,避免把这一排其它控件挤走。
                        self.dropdown_w(DropKind::QueueDiff, cur, opts, Some(240.0), cx)
                    })
                    .child({
                        // 封面同样只跟"实际在放的那首",预览不参与
                        let cur = playing_set.clone();
                        let inner = match cur.and_then(|id| self.hero_image(&id)) {
                            Some(img) => gpui::img(gpui::ImageSource::Image(img))
                                .w_full()
                                .h_full()
                                .object_fit(gpui::ObjectFit::Cover)
                                .rounded_md()
                                .into_any_element(),
                            None => div()
                                .size_full()
                                .rounded_md()
                                .bg(rgb(pal().line2))
                                .into_any_element(),
                        };
                        div()
                            .id("pb-cover")
                            .w(px(34.0))
                            .h(px(34.0))
                            .flex_none()
                            .overflow_hidden()
                            .cursor_pointer()
                            // 点封面:只有"正在放的这首确实在播放列表里"才跳过去定位;
                            // 曲库直接点播(不在列表里)就什么都不做
                            .child(inner)
                            .on_click(cx.listener(|this, _e, _w, cx| {
                                this.focus_playing_in_queue();
                                cx.notify();
                            }))
                    })
                    // 题头:给一个最小宽度,窗口窄时也不会被难度框/音量挤没
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(140.0))
                            .overflow_hidden()
                            .text_sm()
                            .whitespace_nowrap()
                            .truncate()
                            .text_color(rgb(pal().text))
                            .child(now),
                    )
                    // 倍率跟在封面 + 题头后面(原先排在难度框和封面之间)
                    .child(self.dropdown_w(
                        DropKind::Speed,
                        // 用与选项一致的字符串,才能高亮当前档
                        match self.settings.speed {
                            v if (v - 0.5).abs() < 0.001 => "0.5".to_string(),
                            v if (v - 0.75).abs() < 0.001 => "0.75".to_string(),
                            v if (v - 1.0).abs() < 0.001 => "1".to_string(),
                            v if (v - 1.25).abs() < 0.001 => "1.25".to_string(),
                            v if (v - 1.5).abs() < 0.001 => "1.5".to_string(),
                            v if (v - 2.0).abs() < 0.001 => "2".to_string(),
                            v => format!("{}", v),
                        },
                        vec![
                            ("0.5".into(), "0.50x".into()),
                            ("0.75".into(), "0.75x".into()),
                            ("1".into(), "1.00x".into()),
                            ("1.25".into(), "1.25x".into()),
                            ("1.5".into(), "1.50x".into()),
                            ("2".into(), "2.00x".into()),
                        ],
                        Some(92.0),
                        cx,
                    ))
                    .child(div().text_xs().text_color(rgb(pal().dim)).child(crate::t!("info.volume")))
                    .child(self.slider(
                        "volume",
                        self.settings.master_volume,
                        Some(110.0),
                        SliderKind::Volume,
                        cx,
                    ))
                    .child(
                        div()
                            .w(px(38.0))
                            .text_xs()
                            .text_color(rgb(pal().dim))
                            .child(format!("{:.0}%", self.settings.master_volume * 100.0)),
                    )
                    .child(self.dropdown_w(
                        DropKind::PlayMode,
                        match self.settings.play_mode {
                            crate::playlist::PlayMode::SingleLoop => "single".to_string(),
                            crate::playlist::PlayMode::ListOrder => "list".to_string(),
                            crate::playlist::PlayMode::Random => "random".to_string(),
                            crate::playlist::PlayMode::Shuffle => "shuffle".to_string(),
                        },
                        vec![
                            ("list".into(), crate::t!("play.order").into()),
                            ("single".into(), crate::t!("play.single").into()),
                            ("random".into(), crate::t!("play.random").into()),
                            ("shuffle".into(), crate::t!("play.shuffle").into()),
                        ],
                        Some(120.0),
                        cx,
                    ))

            )
    }

    fn mods_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(dlg) = &self.mods_dialog else { return div() };
        let is_batch = dlg.batch.is_some();
        let is_bulk = dlg.bulk.is_some();
        // 批量导入 / 多选批量编辑:难度在弹窗里一起选
        let show_diff = is_batch || is_bulk;
        let title = self
            .all_rows
            .iter()
            .find(|r| r.set_id == dlg.set_id)
            .map(|r| r.title.clone())
            .unwrap_or_else(|| dlg.set_id.clone());
        let bits = dlg.mods;
        let chip = |label: &'static str, bit: u32, cx: &mut Context<Self>| {
            let on = bits & bit != 0;
            div()
                .id(gpui::ElementId::Name(format!("mp{label}").into()))
                .px_2()
                .py_1()
                .rounded_md()
                .text_xs()
                .cursor_pointer()
                .bg(if on { rgb(pal().accent) } else { rgb(pal().ctl) })
                .text_color(if on { rgb(0xffffff) } else { rgb(pal().text) })
                .child(label)
                .on_click(cx.listener(move |this, _e, _w, cx| {
                    if let Some(d) = this.mods_dialog.as_mut() {
                        // HR↔EZ、DT/HT/NC 互斥:同组再选会自动取消冲突项
                        d.mods = toggle_mod(d.mods, bit);
                    }
                    cx.notify();
                }))
        };
        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgba(0x000000aa))
            // 模态遮罩:挡住下层控件,避免点击穿透
            .occlude()
            .child(
                div()
                    .w(px(460.0))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_4()
                    .rounded_lg()
                    .bg(rgb(pal().panel))
                    .border_1()
                    .border_color(rgb(pal().line))
                    .child(div().text_lg().child(if is_batch {
                        crate::t!("dialog.add_playlist")
                    } else if is_bulk {
                        crate::t!("dialog.edit_selected")
                    } else if dlg.queue_index.is_some() {
                        crate::t!("dialog.edit_entry")
                    } else {
                        crate::t!("dialog.add_playlist")
                    }))
                    .child(div().text_sm().text_color(rgb(pal().dim)).child(if let Some(n) = dlg.batch {
                        crate::tf!("fmt.batch_add", n = n)
                    } else if let Some(sel) = &dlg.bulk {
                        crate::tf!("fmt.selected", n = sel.len())
                    } else {
                        title
                    }))
                    .children(if show_diff {
                        // 批量跨谱面集:没有单一难度可选(按策略为每首挑一档)
                        None
                    } else {
                        let beatmaps: Vec<(String, String, f64, bool)> = self
                            .lib
                            .as_ref()
                            .and_then(|l| self.set_idx.get(&dlg.set_id).and_then(|i| l.sets.get(*i)))
                            .map(|set| {
                                let mut bs: Vec<&crate::lazer::LazerBeatmap> =
                                    set.beatmaps.iter().collect();
                                bs.sort_by(|a, b| a.star_rating.total_cmp(&b.star_rating));
                                bs.into_iter()
                                    .map(|b| {
                                        (
                                            b.sha2.clone(),
                                            b.name.clone(),
                                            b.star_rating,
                                            self.beatmap_has_replay(set, b),
                                        )
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        if beatmaps.is_empty() {
                            None
                        } else {
                            let cur = dlg.sha2.clone();
                            Some(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(div().text_xs().text_color(rgb(pal().dim)).child(crate::t!("info.difficulty")))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .flex_wrap()
                                            .gap_1()
                                            .children(beatmaps.into_iter().map(|(sha, name, star, has_rp)| {
                                                let on = cur.as_deref() == Some(sha.as_str());
                                                let s2 = sha.clone();
                                                div()
                                                    .id(gpui::ElementId::Name(
                                                        format!("mdiff{sha}").into(),
                                                    ))
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap_1()
                                                    .px_2()
                                                    .py_1()
                                                    .rounded_full()
                                                    .cursor_pointer()
                                                    .hover(|st| st.bg(rgb(pal().ctl_hover)))
                                                    .bg(if on { rgb(pal().accent) } else { rgb(pal().ctl) })
                                                    .text_color(if on { rgb(0xffffff) } else { rgb(pal().text) })
                                                    .text_xs()
                                                    .child(format!("★{:.2}", star))
                                                    .child(name)
                                                    .children(if has_rp {
                                                        Some(
                                                            div()
                                                                .flex_none()
                                                                .px_1()
                                                                .py(px(0.5))
                                                                .rounded_sm()
                                                                .bg(if on {
                                                                    rgba(0xffffff33).into()
                                                                } else {
                                                                    gpui::Hsla::from(rgb(pal().accent))
                                                                })
                                                                .text_xs()
                                                                .text_color(rgb(0xffffff))
                                                                .child("RP"),
                                                        )
                                                    } else {
                                                        None
                                                    })
                                                    .on_click(cx.listener(move |this, _e, _w, cx| {
                                                        if let Some(d) = this.mods_dialog.as_mut() {
                                                            d.sha2 = Some(s2.clone());
                                                        }
                                                        cx.notify();
                                                    }))
                                            })),
                                    ),
                            )
                        }
                    })
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .gap_1()
                            .children(MOD_CHOICES.into_iter().map(|(l, b)| chip(l, b, cx))),
                    )
                    .children(if show_diff {
                        let diff = dlg.batch_diff;
                        let diff_btn = |label: &'static str, on: bool, val: BatchDiff, cx: &mut Context<Self>| {
                            div()
                                .id(gpui::ElementId::Name(format!("bd{label}").into()))
                                .px_2()
                                .py_1()
                                .rounded_md()
                                .text_xs()
                                .cursor_pointer()
                                .hover(|st| st.bg(rgb(pal().ctl_hover)))
                                .bg(if on { rgb(pal().accent) } else { rgb(pal().ctl) })
                                .text_color(if on { rgb(0xffffff) } else { rgb(pal().text) })
                                .child(label)
                                .on_click(cx.listener(move |this, _e, _w, cx| {
                                    if let Some(d) = this.mods_dialog.as_mut() {
                                        d.batch_diff = val;
                                    }
                                    cx.notify();
                                }))
                        };
                        let custom_star = match diff {
                            BatchDiff::Custom(t) => t,
                            _ => self.settings.custom_star_value(),
                        };
                        Some(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(div().text_xs().text_color(rgb(pal().dim)).child(crate::t!("info.difficulty")))
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_1()
                                        .child(diff_btn(crate::t!("diff.hardest"), diff == BatchDiff::Hardest, BatchDiff::Hardest, cx))
                                        .child(diff_btn(crate::t!("diff.easiest"), diff == BatchDiff::Easiest, BatchDiff::Easiest, cx))
                                        .child(diff_btn(
                                            crate::t!("diff.custom"),
                                            matches!(diff, BatchDiff::Custom(_)),
                                            BatchDiff::Custom(custom_star),
                                            cx,
                                        ))
                                        .children(if let BatchDiff::Custom(t) = diff {
                                            Some(
                                                self.text_field(
                                                    Field::NumBatchStar,
                                                    &format!("★{t:.1}"),
                                                    84.0,
                                                    cx,
                                                )
                                                .into_any_element(),
                                            )
                                        } else {
                                            None
                                        }),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap_1()
                                        .pt_1()
                                        .child(
                                            div()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .child(
                                                    div()
                                                        .id("bd-prefer-replay")
                                                        .px_2()
                                                        .py_1()
                                                        .rounded_md()
                                                        .text_xs()
                                                        .cursor_pointer()
                                                        .hover(|st| st.bg(rgb(pal().ctl_hover)))
                                                        .bg(if dlg.prefer_replay {
                                                            rgb(pal().accent)
                                                        } else {
                                                            rgb(pal().ctl)
                                                        })
                                                        .text_color(if dlg.prefer_replay {
                                                            rgb(0xffffff)
                                                        } else {
                                                            rgb(pal().text)
                                                        })
                                                        .child(crate::t!("diff.prefer_replay"))
                                                        .on_click(cx.listener(|this, _e, _w, cx| {
                                                            if let Some(d) = this.mods_dialog.as_mut() {
                                                                d.prefer_replay = !d.prefer_replay;
                                                            }
                                                            cx.notify();
                                                        })),
                                                ),
                                        ),
                                ),
                        )
                    } else {
                        None
                    })
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .justify_end()
                            .gap_2()
                            .pt_2()
                            .child(self.small_btn(crate::t!("btn.cancel"), cx, |this, _| this.mods_dialog = None))
                            .child(self.small_btn(if is_batch { crate::t!("btn.add") } else { crate::t!("btn.ok") }, cx, |this, _| {
                                if let Some(d) = this.mods_dialog.take() {
                                    if d.batch.is_some() {
                                        this.add_filtered_with_mods(d.mods, d.batch_diff, d.prefer_replay);
                                        return;
                                    }
                                    match d.queue_index {
                                        Some(i) => {
                                            if let Some(t) = this.queue.get_mut(i) {
                                                t.mods = d.mods;
                                                if let Some(sha) = &d.sha2 {
                                                    t.sha2 = Some(sha.clone());
                                                }
                                            }
                                            let playing = this.pos == i;
                                            this.save_queue();
                                            if playing {
                                                this.play_index(i);
                                            }
                                        }
                                        None => match d.bulk {
                                            Some(sel) => {
                                                // 多选:mods + 按所选难度策略为每首挑一档
                                                let policy = match d.batch_diff {
                                                    BatchDiff::Hardest => {
                                                        crate::playlist::PickPolicy::Hardest
                                                    }
                                                    BatchDiff::Easiest => {
                                                        crate::playlist::PickPolicy::Easiest
                                                    }
                                                    BatchDiff::Custom(t) => {
                                                        crate::playlist::PickPolicy::Custom(t)
                                                    }
                                                };
                                                for i in &sel {
                                                    let sha = this
                                                        .queue
                                                        .get(*i)
                                                        .map(|t| t.set_id.clone())
                                                        .and_then(|id| {
                                                            this.pick_with_policy_for_mods(
                                                                &id,
                                                                policy,
                                                                d.prefer_replay,
                                                                d.mods,
                                                            )
                                                        });
                                                    if let Some(t) = this.queue.get_mut(*i) {
                                                        t.mods = d.mods;
                                                        if let Some(sha) = sha {
                                                            t.sha2 = Some(sha);
                                                        }
                                                    }
                                                }
                                                let playing = sel.contains(&this.pos);
                                                this.save_queue();
                                                if playing {
                                                    this.play_index(this.pos);
                                                }
                                            }
                                            None => {
                                                this.add_to_queue_with(&d.set_id, d.sha2, d.mods)
                                            }
                                        },
                                    }
                                }
                            })),
                    ),
            )
    }

    /// 星级区间弹窗(手动滑动 + 实时结果数)。
    fn star_popup_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let (dmin, dmax) = self.star_draft;
        let max_frac = if dmax > 0.0 { (dmax / 12.0) as f32 } else { 1.0 };
        let min_frac = (dmin / 12.0) as f32;
        // 草稿范围下会剩多少谱面集(仅显示,不改列表)
        let matches = self
            .all_rows
            .iter()
            .filter(|r| r.star >= dmin && (dmax <= 0.0 || r.star <= dmax))
            .count();
        let row = |label: &'static str, is_min: bool, cx: &mut Context<Self>| {
            let kind = if is_min { SliderKind::StarMin } else { SliderKind::StarMax };
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(div().w(px(54.0)).text_sm().child(label))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .child(self.slider(
                            if is_min { "star-min" } else { "star-max" },
                            if is_min { min_frac } else { max_frac },
                            None,
                            kind,
                            cx,
                        )),
                )
                .child(
                    div()
                        .w(px(56.0))
                        .text_sm()
                        .text_color(rgb(pal().dim))
                        .child(if is_min {
                            format!("{:.1}", dmin)
                        } else if dmax > 0.0 {
                            format!("{:.1}", dmax)
                        } else {
                            "∞".to_string()
                        }),
                )
        };
        div()
            .id("star-backdrop")
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgba(0x000000aa))
            // 模态遮罩:挡住下层控件,避免点击穿透
            .occlude()
            .child(
                div()
                    .w(px(520.0))
                    .flex()
                    .flex_col()
                    .gap_3()
                    .p_4()
                    .rounded_lg()
                    .bg(rgb(pal().panel))
                    .border_1()
                    .border_color(rgb(pal().line))
                    .child(div().text_lg().child(crate::t!("dialog.star_filter")))
                    .child(row(crate::t!("dialog.star_min"), true, cx))
                    .child(row(crate::t!("dialog.star_max"), false, cx))
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(pal().dim))
                            .child(crate::tf!(
                                "fmt.filter_match",
                                n = matches,
                                total = self.all_rows.len()
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .justify_end()
                            .gap_2()
                            .child(self.small_btn(crate::t!("btn.reset"), cx, |this, _| {
                                this.star_draft = (0.0, 0.0);
                            }))
                            .child(self.small_btn(crate::t!("btn.cancel"), cx, |this, _| {
                                this.star_popup = false;
                            }))
                            .child(self.small_btn(crate::t!("btn.ok"), cx, |this, _| {
                                this.star_min = this.star_draft.0;
                                this.star_max = this.star_draft.1;
                                // 记住用户设置:写回 settings 并立即落盘。
                                // 旧实现只改内存,重启后星级过滤又回到旧值。
                                this.settings.star_min = this.star_min;
                                this.settings.star_max = Some(this.star_max);
                                this.star_popup = false;
                                this.apply_filter();
                                this.persist();
                            })),
                    ),
            )
    }

    /// 默认快速加入选项:mods + 默认难度(含自定义星级)。
    fn quick_opts_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let s = &self.settings;
        let mods = s.quick_mods;
        let star = s.custom_star_value();
        let chip = |label: &'static str, bit: u32, cx: &mut Context<Self>| {
            let on = mods & bit != 0;
            div()
                .id(gpui::ElementId::Name(format!("qo{label}").into()))
                .px_3()
                .py_2()
                .rounded_md()
                .cursor_pointer()
                .hover(|st| st.bg(rgb(pal().ctl_hover)))
                .bg(if on { rgb(pal().accent) } else { rgb(pal().ctl) })
                .text_color(if on { rgb(0xffffff) } else { rgb(pal().text) })
                .text_sm()
                .child(label)
                .on_click(cx.listener(move |this, _e, _w, cx| {
                    // 互斥规则与导入对话框一致
                    this.settings.quick_mods = toggle_mod(this.settings.quick_mods, bit);
                    this.persist();
                    cx.notify();
                }))
        };
        let policy = s.quick_policy.clone();
        let pbtn = |label: &'static str, value: &'static str, cx: &mut Context<Self>| {
            let on = policy == value;
            div()
                .id(gpui::ElementId::Name(format!("qp{value}").into()))
                .px_3()
                .py_2()
                .rounded_md()
                .cursor_pointer()
                .hover(|st| st.bg(rgb(pal().ctl_hover)))
                .bg(if on { rgb(pal().accent) } else { rgb(pal().ctl) })
                .text_color(if on { rgb(0xffffff) } else { rgb(pal().text) })
                .text_sm()
                .child(label)
                .on_click(cx.listener(move |this, _e, _w, cx| {
                    this.commit_num_edit();
                    this.settings.quick_policy = value.to_string();
                    // 「难度」只有一处:快速加入的默认难度就是全局难度
                    this.settings.target_star = match value {
                        "easiest" => Some(-1.0),
                        "custom" => Some(this.settings.custom_star_value()),
                        _ => None,
                    };
                    this.persist();
                    cx.notify();
                }))
        };
        div()
            .id("quick-opts-backdrop")
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgba(0x000000aa))
            // 模态遮罩:挡住下层控件,避免点击穿透
            .occlude()
            .child(
                div()
                    .w(px(560.0))
                    .flex()
                    .flex_col()
                    .gap_3()
                    .p_4()
                    .rounded_lg()
                    .bg(rgb(pal().panel))
                    .border_1()
                    .border_color(rgb(pal().line))
                    .child(div().text_lg().child(crate::t!("dialog.quick_title")))
                    .child(div().text_xs().text_color(rgb(pal().dim)).child(crate::t!("dialog.quick_hint")))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(div().text_xs().text_color(rgb(pal().dim)).child(crate::t!("dialog.mods")))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .flex_wrap()
                                    .gap_2()
                                    .children(MOD_CHOICES.into_iter().map(|(l, b)| chip(l, b, cx))),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(div().text_xs().text_color(rgb(pal().dim)).child(crate::t!("dialog.default_diff")))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(pbtn(crate::t!("diff.hardest"), "hardest", cx))
                                    .child(pbtn(crate::t!("diff.easiest"), "easiest", cx))
                                    .child(pbtn(crate::t!("diff.closest_policy"), "custom", cx))
                                    .child(if policy == "custom" {
                                        self.text_field(
                                            Field::NumStar,
                                            &format!("★{:.1}", star),
                                            84.0,
                                            cx,
                                        )
                                        .into_any_element()
                                    } else {
                                        div()
                                            .w(px(84.0))
                                            .text_sm()
                                            .text_color(rgb(pal().dim))
                                            .child(format!("★{:.1}", star))
                                            .into_any_element()
                                    }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .pt_1()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .child(
                                                div()
                                                    .id("qp-prefer-replay")
                                                    .px_3()
                                                    .py_1()
                                                    .rounded_md()
                                                    .text_sm()
                                                    .cursor_pointer()
                                                    .hover(|st| st.bg(rgb(pal().ctl_hover)))
                                                    .bg(if self.settings.prefer_replay_diff {
                                                        rgb(pal().accent)
                                                    } else {
                                                        rgb(pal().ctl)
                                                    })
                                                    .text_color(if self.settings.prefer_replay_diff {
                                                        rgb(0xffffff)
                                                    } else {
                                                        rgb(pal().text)
                                                    })
                                                    .child(crate::t!("diff.prefer_replay"))
                                                    .on_click(cx.listener(|this, _e, _w, cx| {
                                                        this.settings.prefer_replay_diff =
                                                            !this.settings.prefer_replay_diff;
                                                        this.persist();
                                                        cx.notify();
                                                    })),
                                            ),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .justify_end()
                            .child(self.small_btn(crate::t!("btn.close"), cx, |this, _| this.quick_opts = false)),
                    ),
            )
    }

    /// 关闭窗口确认(close_action = 询问 时弹出);可勾选记住选择。
    fn close_ask_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let remember = self.close_remember;
        div()
            .id("close-ask")
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgba(0x000000aa))
            // 模态遮罩:挡住下层控件,避免点击穿透
            .occlude()
            .child(
                div()
                    .w(px(460.0))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_4()
                    .rounded_lg()
                    .bg(rgb(pal().panel))
                    .border_1()
                    .border_color(rgb(pal().line))
                    .child(div().text_lg().child(crate::t!("dialog.close_title")))
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(pal().dim))
                            .child(crate::t!("dialog.close_body")),
                    )
                    .child(
                        div()
                            .id("close-remember")
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .cursor_pointer()
                            .child(
                                div()
                                    .w(px(18.0))
                                    .h(px(18.0))
                                    .rounded_sm()
                                    .border_1()
                                    .border_color(rgb(pal().line))
                                    .bg(if remember { rgb(pal().accent) } else { rgb(pal().ctl) })
                                    .child(if remember { "✓" } else { "" }),
                            )
                            .child(div().text_sm().child(crate::t!("dialog.remember")))
                            .on_click(cx.listener(|this, _e, _w, cx| {
                                this.close_remember = !this.close_remember;
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .justify_end()
                            .gap_2()
                            .pt_2()
                            .child(self.small_btn(crate::t!("btn.cancel"), cx, |this, _| {
                                this.close_ask = false;
                                #[cfg(windows)]
                                crate::win::set_ask_open(false);
                            }))
                            .child(self.small_btn(crate::t!("settings.close_tray"), cx, |this, cx| {
                                if this.close_remember {
                                    this.settings.close_action = Some("tray".to_string());
                                    sync_close_mode(&this.settings);
                                    this.persist();
                                }
                                this.close_ask = false;
                                this.hide_to_tray(cx);
                            }))
                            .child(self.danger_btn(crate::t!("action.quit"), cx, |this, _| {
                                if this.close_remember {
                                    this.settings.close_action = Some("exit".to_string());
                                    sync_close_mode(&this.settings);
                                }
                                this.quit_now();
                            })),
                    ),
            )
    }

    /// 关闭窗口确认(close_action = 询问 时弹出)。

    fn clear_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgba(0x000000aa))
            // 模态遮罩:挡住下层控件,避免点击穿透
            .occlude()
            .child(
                div()
                    .w(px(380.0))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_4()
                    .rounded_lg()
                    .bg(rgb(pal().panel))
                    .border_1()
                    .border_color(rgb(pal().line))
                    .child(div().text_lg().child(crate::t!("dialog.clear_title")))
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(pal().dim))
                            .child(crate::tf!("fmt.clear_queue_body", n = self.queue.len())),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .justify_end()
                            .gap_2()
                            .pt_2()
                            .child(self.small_btn(crate::t!("btn.cancel"), cx, |this, _| this.clear_confirm = false))
                            .child(self.danger_btn(crate::t!("btn.clear_queue"), cx, |this, _| {
                                this.queue.clear();
                                this.selected.clear();
                                this.pos = 0;
                                this.playing_from_queue = false;
                                this.rand_order.clear();
                                this.rand_pos = 0;
                                this.save_queue();
                                this.clear_confirm = false;
                            })),
                    ),
            )
    }

    /// 清除全部个性设置的确认框。
    fn ov_clear_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgba(0x000000aa))
            .occlude()
            .child(
                div()
                    .w(px(420.0))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_4()
                    .rounded_lg()
                    .bg(rgb(pal().panel))
                    .border_1()
                    .border_color(rgb(pal().line))
                    .child(div().text_lg().child(crate::t!("dialog.clear_overrides_title")))
                    .child(div().text_sm().text_color(rgb(pal().dim)).child(crate::tf!(
                        "fmt.clear_overrides_body",
                        n = self.settings.set_overrides.len()
                    )))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .justify_end()
                            .gap_2()
                            .pt_2()
                            .child(self.small_btn(crate::t!("btn.cancel"), cx, |this, _| this.ov_clear_confirm = false))
                            .child(self.danger_btn(crate::t!("btn.clear"), cx, |this, _| {
                                this.settings.set_overrides.clear();
                                this.ov_clear_confirm = false;
                                this.persist();
                                this.toast(crate::t!("toast.overrides_cleared"));
                            })),
                    ),
            )
    }

    /// 恢复默认设置的确认框。
    fn reset_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgba(0x000000aa))
            .occlude()
            .child(
                div()
                    .w(px(480.0))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_4()
                    .rounded_lg()
                    .bg(rgb(pal().panel))
                    .border_1()
                    .border_color(rgb(pal().line))
                    .child(div().text_lg().child(crate::t!("dialog.reset_title")))
                    .child(div().text_sm().text_color(rgb(pal().dim)).child(
                        crate::t!("dialog.reset_body"),
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .justify_end()
                            .gap_2()
                            .pt_2()
                            .child(self.small_btn(crate::t!("btn.cancel"), cx, |this, _| this.reset_confirm = false))
                            .child(self.danger_btn(crate::t!("btn.restore_default"), cx, |this, _| this.reset_settings())),
                    ),
            )
    }

    /// 文本框右键菜单(剪切/复制/粘贴/全选/清除)。
    fn edit_ctx_menu(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(menu) = self.edit_ctx else {
            return div().into_any_element();
        };
        let field = menu.field;
        let (mut x, mut y) = menu.pos;
        let (win_w, win_h) = self.last_size;
        let menu_w = 160.0_f32;
        let menu_h = 160.0_f32;
        if win_w > 0.0 && x + menu_w > win_w - 8.0 {
            x = (win_w - menu_w - 8.0).max(8.0);
        }
        if win_h > 0.0 && y + menu_h > win_h - 8.0 {
            y = (win_h - menu_h - 8.0).max(8.0);
        }

        let ed = self.edit.as_ref().filter(|e| e.field == field);
        let has_sel = ed.is_some_and(|e| e.has_selection());
        let has_text = ed.is_some_and(|e| !e.buf.is_empty());

        let items: Vec<gpui::AnyElement> = vec![
            self.edit_ctx_item(crate::t!("menu.cut"), "cut", field, has_sel, cx)
                .into_any_element(),
            self.edit_ctx_item(crate::t!("menu.copy"), "copy", field, has_sel, cx)
                .into_any_element(),
            self.edit_ctx_item(crate::t!("menu.paste"), "paste", field, true, cx)
                .into_any_element(),
            self.edit_ctx_item(crate::t!("btn.select_all"), "select_all", field, has_text, cx)
                .into_any_element(),
            self.edit_ctx_item(crate::t!("btn.clear"), "clear", field, has_text, cx)
                .into_any_element(),
        ];

        let menu_bounds: std::rc::Rc<std::cell::Cell<Option<(f32, f32, f32, f32)>>> =
            std::rc::Rc::new(std::cell::Cell::new(None));
        let bounds_sink = menu_bounds.clone();
        let mb_left = menu_bounds.clone();
        let mb_right = menu_bounds;

        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .block_mouse_except_scroll()
            .on_children_prepainted(move |children, _w, _cx| {
                if let Some(b) = children.first() {
                    let x0: f32 = b.origin.x.into();
                    let y0: f32 = b.origin.y.into();
                    bounds_sink.set(Some((
                        x0,
                        y0,
                        x0 + f32::from(b.size.width),
                        y0 + f32::from(b.size.height),
                    )));
                }
            })
            .id("edit-ctx-layer")
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(move |this, e: &gpui::MouseDownEvent, _w, cx| {
                    let inside = mb_left.get().is_some_and(|(x0, y0, x1, y1)| {
                        let px: f32 = e.position.x.into();
                        let py: f32 = e.position.y.into();
                        px >= x0 && px <= x1 && py >= y0 && py <= y1
                    });
                    if inside {
                        this.edit_armed = true;
                        return;
                    }
                    this.edit_ctx = None;
                    cx.notify();
                }),
            )
            .on_mouse_down(
                gpui::MouseButton::Right,
                cx.listener(move |this, e: &gpui::MouseDownEvent, _w, cx| {
                    let inside = mb_right.get().is_some_and(|(x0, y0, x1, y1)| {
                        let px: f32 = e.position.x.into();
                        let py: f32 = e.position.y.into();
                        px >= x0 && px <= x1 && py >= y0 && py <= y1
                    });
                    if inside {
                        this.edit_armed = true;
                        return;
                    }
                    this.edit_ctx = None;
                    cx.notify();
                }),
            )
            .child(
                div()
                    .id("edit-ctx-menu")
                    .absolute()
                    .left(px(x))
                    .top(px(y))
                    .w(px(menu_w))
                    .flex()
                    .flex_col()
                    .rounded_md()
                    .bg(rgb(pal().panel))
                    .border_1()
                    .border_color(rgb(pal().line))
                    .py_1()
                    .children(items),
            )
            .into_any_element()
    }

    fn edit_ctx_item(
        &self,
        label: &'static str,
        action: &'static str,
        field: Field,
        enabled: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mut el = div()
            .id(gpui::ElementId::Name(format!("edit-ctx-{action}").into()))
            .px_3()
            .py_1()
            .text_sm()
            .text_color(if enabled { rgb(pal().text) } else { rgb(pal().dim) })
            .child(label);
        if enabled {
            el = el
                .cursor_pointer()
                .hover(|s| s.bg(rgb(pal().line2)))
                .on_mouse_down(
                    gpui::MouseButton::Left,
                    cx.listener(move |this, _e, window, cx| {
                        cx.stop_propagation();
                        this.edit_armed = true;
                        match action {
                            "cut" => {
                                this.edit_cut(field, cx);
                            }
                            "copy" => {
                                this.edit_copy(field, cx);
                            }
                            "paste" => {
                                this.edit_paste(field, cx);
                            }
                            "select_all" => {
                                this.edit_select_all(field);
                            }
                            "clear" => {
                                this.edit_clear(field, cx);
                            }
                            _ => {}
                        }
                        this.edit_ctx = None;
                        if let Some(h) = this.focus.get(&field) {
                            window.focus(h, cx);
                        }
                        cx.notify();
                    }),
                );
        }
        el
    }

    /// 队列右键菜单(单选/多选)。
    fn ctx_menu(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let (x, y) = self.ctx_pos;
        let n_sel = self.selected.len();
        let mut items: Vec<gpui::AnyElement> = Vec::new();
        if self.ctx_multi {
            // 多选:mods 与难度放在同一个弹窗里选(与「全部加入」一致)
            items.push(self.ctx_item(crate::tf!("fmt.bulk_mods", n = n_sel), "bulk_mods", cx).into_any_element());
            items.push(self.ctx_item(crate::tf!("fmt.bulk_remove", n = n_sel), "bulk_remove", cx).into_any_element());
        } else {
            items.push(self.ctx_item(crate::t!("dialog.edit_menu").to_string(), "mods", cx).into_any_element());
            items.push(self.ctx_item(crate::t!("menu.override").to_string(), "override", cx).into_any_element());
            items.push(self.ctx_item(crate::t!("btn.remove").to_string(), "remove", cx).into_any_element());
        }
        // 记录菜单实际 bounds:只有点在菜单外才关闭。否则全屏遮罩会在
        // 鼠标按下时先关菜单,菜单项永远点不中。
        let menu_bounds: std::rc::Rc<std::cell::Cell<Option<(f32, f32, f32, f32)>>> =
            std::rc::Rc::new(std::cell::Cell::new(None));
        let bounds_sink = menu_bounds.clone();
        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            // 遮挡下层:右键菜单打开时点任何地方都不应触发下面的按钮
            .block_mouse_except_scroll()
            .on_children_prepainted(move |children, _w, _cx| {
                if let Some(b) = children.first() {
                    let x0: f32 = b.origin.x.into();
                    let y0: f32 = b.origin.y.into();
                    bounds_sink.set(Some((
                        x0,
                        y0,
                        x0 + f32::from(b.size.width),
                        y0 + f32::from(b.size.height),
                    )));
                }
            })
            .id("ctx-layer")
            .on_mouse_down(gpui::MouseButton::Left, {
                let menu_bounds = menu_bounds.clone();
                cx.listener(move |this, e: &gpui::MouseDownEvent, _w, cx| {
                    let inside = menu_bounds.get().is_some_and(|(x0, y0, x1, y1)| {
                        let px: f32 = e.position.x.into();
                        let py: f32 = e.position.y.into();
                        px >= x0 && px <= x1 && py >= y0 && py <= y1
                    });
                    if inside {
                        return;
                    }
                    this.ctx = None;
                    this.ctx_multi = false;
                    cx.notify();
                })
            })
            .child(
                div()
                    .id("ctx-menu")
                    .absolute()
                    .left(px(x))
                    .top(px(y))
                    .w(px(210.0))
                    .flex()
                    .flex_col()
                    .rounded_md()
                    .bg(rgb(pal().panel))
                    .border_1()
                    .border_color(rgb(pal().line))
                    .py_1()
                    .children(items),
            )
    }

    fn ctx_item(&self, label: String, action: &'static str, cx: &mut Context<Self>) -> impl IntoElement {
        let single = self.ctx.unwrap_or(0);
        let selected: Vec<usize> = self.selected.iter().copied().collect();
        div()
            .id(gpui::ElementId::Name(format!("ctx{action}").into()))
            .px_3()
            .py_2()
            .text_sm()
            // 移除类操作标红
            .text_color(if action == "remove" || action == "bulk_remove" {
                rgb(pal().danger_hover)
            } else {
                rgb(pal().text)
            })
            .cursor_pointer()
            .hover(|st| st.bg(rgb(pal().ctl_hover)))
            .child(label)
            .on_mouse_down(gpui::MouseButton::Left, cx.listener(move |this, _e, _w, cx| {
                cx.stop_propagation();
                this.ctx = None;
                this.ctx_multi = false;
                match action {
                    "mods" => {
                        if let Some(t) = this.queue.get(single).cloned() {
                            this.mods_dialog = Some(ModsDialog {
                                set_id: t.set_id,
                                sha2: t.sha2,
                                mods: t.mods,
                                queue_index: Some(single),
                                bulk: None,
                                batch: None,
                                batch_diff: BatchDiff::Hardest,
                                prefer_replay: this.settings.prefer_replay_diff,
                            });
                        }
                    }
                    "override" => {
                        if let Some(t) = this.queue.get(single).cloned() {
                            let ov = this
                                .settings
                                .set_overrides
                                .get(&t.set_id)
                                .cloned()
                                .unwrap_or_default();
                            let (sha2, diff_name) =
                                this.resolve_override_diff(&t.set_id, t.sha2.as_deref());
                            this.preview = Some((t.set_id.clone(), t.sha2.clone()));
                            this.overrides = Some(OverrideEdit {
                                set_id: t.set_id,
                                sha2,
                                diff_name,
                                ov,
                            });
                        }
                    }
                    "remove" => this.remove_at(single),
                    "bulk_mods" => {
                        if let Some(&first) = selected.first() {
                            if let Some(t) = this.queue.get(first).cloned() {
                                this.mods_dialog = Some(ModsDialog {
                                    set_id: t.set_id,
                                    sha2: t.sha2,
                                    mods: t.mods,
                                    queue_index: None,
                                    bulk: Some(selected.clone()),
                                    batch: None,
                                    batch_diff: this.default_batch_diff(),
                                    prefer_replay: this.settings.prefer_replay_diff,
                                });
                            }
                        }
                    }
                    "bulk_hardest" | "bulk_easiest" => {
                        let hardest = action == "bulk_hardest";
                        for i in &selected {
                            let (set_id, mods) = match this.queue.get(*i) {
                                Some(t) => (t.set_id.clone(), t.mods),
                                None => continue,
                            };
                            if let Some(sha) = this.policy_pick_for(&set_id, hardest, mods) {
                                if let Some(t) = this.queue.get_mut(*i) {
                                    t.sha2 = Some(sha);
                                }
                            }
                        }
                        this.save_queue();
                        if selected.contains(&this.pos) {
                            this.play_index(this.pos);
                        }
                    }
                    "bulk_remove" => {
                        let mut idx = selected.clone();
                        idx.sort_unstable_by(|a, b| b.cmp(a));
                        for i in idx {
                            this.remove_at(i);
                        }
                    }
                    _ => {}
                }
                cx.notify();
            }))
    }

    fn policy_pick_for(&self, set_id: &str, hardest: bool, requested_mods: u32) -> Option<String> {
        let policy = if hardest {
            crate::playlist::PickPolicy::Hardest
        } else {
            crate::playlist::PickPolicy::Easiest
        };
        self.pick_with_policy_for_mods(
            set_id,
            policy,
            self.settings.prefer_replay_diff,
            requested_mods,
        )
    }

    fn override_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(ed) = &self.overrides else { return div() };
        let enabled = ed.ov.enabled;
        let text_c = if enabled { rgb(pal().text) } else { rgb(pal().dim) };
        let tri_opts = vec![
            ("global".to_string(), crate::t!("override.follow").to_string()),
            ("on".to_string(), crate::t!("label.on").to_string()),
            ("off".to_string(), crate::t!("label.off").to_string()),
        ];
        let tri_label = |v: Option<bool>| match v {
            None => crate::t!("override.follow").to_string(),
            Some(true) => crate::t!("label.on").to_string(),
            Some(false) => crate::t!("label.off").to_string(),
        };
        // 三态项:开启时是下拉;关闭个性设置时整行置灰、不可点
        let tri_row = |label: &'static str, kind: DropKind, value: Option<bool>, cx: &mut Context<Self>| {
            let row = div()
                .flex()
                .flex_row()
                .justify_between()
                .items_center()
                .py_1()
                .text_sm()
                .text_color(text_c)
                .child(label);
            if enabled {
                row.child(self.dropdown(kind, tri_key(value), tri_opts.clone(), cx))
            } else {
                row.opacity(0.45)
                    .child(div().px_2().py_1().rounded_md().bg(rgb(pal().ctl)).child(tri_label(value)))
            }
        };
        let offset_follow = ed.ov.audio_offset_ms.is_none();
        let offset = ed.ov.audio_offset_ms.unwrap_or(self.settings.audio_offset_ms);
        let bg_follow = ed.ov.bg_opacity.is_none();
        let bg = ed.ov.bg_opacity.unwrap_or(self.settings.bg_opacity).clamp(0.0, 1.0);
        let follow_btn = |id: &'static str, active: bool, is_bg: bool, cx: &mut Context<Self>| {
            div()
                .id(id)
                .px_2()
                .py_1()
                .rounded_md()
                .text_xs()
                .cursor_pointer()
                .bg(if active { rgb(pal().accent) } else { rgb(pal().ctl) })
                .text_color(if active { rgb(0xffffff) } else { rgb(pal().text) })
                .when(!active, |d| d.hover(|st| st.bg(rgb(pal().ctl_hover))))
                .child(crate::t!("override.follow"))
                .on_click(cx.listener(move |this, _e, _w, cx| {
                    let g_offset = this.settings.audio_offset_ms;
                    let g_bg = this.settings.bg_opacity.clamp(0.0, 1.0);
                    let target_field = if is_bg { Field::OvBg } else { Field::OvOffset };
                    if this.edit.as_ref().is_some_and(|e| e.field == target_field) {
                        this.edit = None;
                    }
                    if let Some(ed) = this.overrides.as_mut() {
                        if is_bg {
                            ed.ov.bg_opacity = if ed.ov.bg_opacity.is_some() { None } else { Some(g_bg) };
                        } else {
                            ed.ov.audio_offset_ms =
                                if ed.ov.audio_offset_ms.is_some() { None } else { Some(g_offset) };
                        }
                    }
                    cx.notify();
                }))
        };
        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgba(0x000000aa))
            .occlude()
            .child(
                div()
                    .w(px(540.0))
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_4()
                    .rounded_lg()
                    .bg(rgb(pal().panel))
                    .border_1()
                    .border_color(rgb(pal().line))
                    .child(div().text_lg().child(crate::t!("override.title")))
                    .child(div().text_xs().text_color(rgb(pal().dim)).child(
                        match ed.diff_name.as_deref().filter(|s| !s.is_empty()) {
                            Some(d) => format!("{} · {d}", ed.set_id),
                            None => ed.set_id.clone(),
                        },
                    ))
                    // 启用开关:开 = 强调色,关 = 普通灰
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .justify_between()
                            .items_center()
                            .py_1()
                            .text_sm()
                            .child(crate::t!("override.enable"))
                            .child(
                                div()
                                    .id("ov-enable")
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .bg(if enabled { rgb(pal().accent) } else { rgb(pal().ctl) })
                                    .text_color(if enabled {
                                        rgb(0xffffff)
                                    } else {
                                        rgb(pal().dim)
                                    })
                                    .child(if enabled { crate::t!("label.on") } else { crate::t!("label.off") })
                                    .on_click(cx.listener(|this, _e, _w, cx| {
                                        if let Some(ed) = this.overrides.as_mut() {
                                            ed.ov.enabled = !ed.ov.enabled;
                                        }
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(tri_row(crate::t!("settings.storyboard"), DropKind::OvStoryboard, ed.ov.storyboard, cx))
                    .child(tri_row(crate::t!("settings.hitsound"), DropKind::OvHitsound, ed.ov.hitsound, cx))
                    .child(tri_row(crate::t!("settings.beatmap_hitsounds"), DropKind::OvBeatmapHitsounds, ed.ov.beatmap_hitsounds, cx))
                    .child(tri_row(crate::t!("settings.hide_gameplay"), DropKind::OvGameplayHidden, ed.ov.gameplay_hidden, cx))
                    // 指定回放：可选本难度本地回放或浏览外部 .osr（缺失时自动回退其他回放 -> Autoplay）
                    .child({
                        let sha_key = ed.sha2.as_deref().unwrap_or("");
                        let cur_pinned = if !sha_key.is_empty() {
                            ed.ov
                                .replay_by_diff
                                .get(sha_key)
                                .map(String::as_str)
                                .or(ed.ov.replay_path.as_deref())
                        } else {
                            ed.ov.replay_path.as_deref()
                        }
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("")
                        .to_string();
                        let mut replay_opts: Vec<(String, String)> = vec![(
                            String::new(),
                            crate::t!("override.replay_auto").to_string(),
                        )];
                        if let Some(lib) = self.lib.as_ref() {
                            if let Some(set) =
                                self.set_idx.get(&ed.set_id).and_then(|i| lib.sets.get(*i))
                            {
                                let bm = if !sha_key.is_empty() {
                                    set.beatmaps.iter().find(|b| b.sha2 == sha_key)
                                } else {
                                    None
                                };
                                if let Some(bm) = bm {
                                    let key = if set.root.is_none() {
                                        bm.sha2.to_ascii_lowercase()
                                    } else {
                                        bm.md5.to_ascii_lowercase()
                                    };
                                    if let Some(list) = lib.replays.get(&key) {
                                        for r in list {
                                            let player = if r.player.is_empty() {
                                                "?"
                                            } else {
                                                r.player.as_str()
                                            };
                                            let mode = if r.is_lazer { "lazer" } else { "stable" };
                                            let acc = format!("{:.2}%", r.accuracy * 100.0);
                                            let label = if r.mods != 0 {
                                                format!(
                                                    "{player} · {acc} · {} ({mode})",
                                                    mods_label(r.mods)
                                                )
                                            } else {
                                                format!("{player} · {acc} ({mode})")
                                            };
                                            replay_opts.push((r.path.clone(), label));
                                        }
                                    }
                                }
                            }
                        }
                        if !cur_pinned.is_empty()
                            && !replay_opts.iter().any(|(v, _)| v == &cur_pinned)
                        {
                            let base = Path::new(&cur_pinned)
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_else(|| cur_pinned.clone());
                            let label = if Path::new(&cur_pinned).is_file() {
                                base
                            } else {
                                crate::tf!("fmt.override_replay_missing", name = base)
                            };
                            replay_opts.insert(1, (cur_pinned.clone(), label));
                        }
                        let cur_label = replay_opts
                            .iter()
                            .find(|(v, _)| v == &cur_pinned)
                            .map(|(_, l)| l.clone())
                            .unwrap_or_else(|| crate::t!("override.replay_auto").to_string());
                        let row = div()
                            .flex()
                            .flex_row()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .py_1()
                            .text_sm()
                            .text_color(text_c)
                            .child(crate::t!("override.replay"));
                        if enabled {
                            row.child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(self.dropdown_w(
                                        DropKind::OvReplay,
                                        cur_pinned,
                                        replay_opts,
                                        Some(280.0),
                                        cx,
                                    ))
                                    .child(self.small_btn(
                                        crate::t!("btn.browse"),
                                        cx,
                                        |this, _| this.browse(Field::OvReplay),
                                    )),
                            )
                        } else {
                            row.opacity(0.45).child(
                                div()
                                    .max_w(px(320.0))
                                    .truncate()
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .bg(rgb(pal().ctl))
                                    .child(cur_label),
                            )
                        }
                    })
                    .child(tri_row(crate::t!("settings.replay_auto_fix"), DropKind::OvReplayAutoFix, ed.ov.replay_auto_fix, cx))
                    // 音效偏移:可跟随全局,也可输入自定义数值
                    .child({
                        let row = div()
                            .flex()
                            .flex_row()
                            .justify_between()
                            .items_center()
                            .py_1()
                            .text_sm()
                            .text_color(text_c)
                            .child(crate::t!("settings.offset"));
                        if enabled {
                            row.child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(follow_btn("ov-offset-follow", offset_follow, false, cx))
                                    .child(
                                        div()
                                            .when(offset_follow, |d| d.opacity(0.6))
                                            .child(self.text_field(
                                                Field::OvOffset,
                                                &format!("{:.0} ms", offset),
                                                96.0,
                                                cx,
                                            )),
                                    ),
                            )
                        } else {
                            row.opacity(0.45).child(
                                div()
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .bg(rgb(pal().ctl))
                                    .child(if offset_follow {
                                        crate::t!("override.follow").to_string()
                                    } else {
                                        format!("{:.0} ms", offset)
                                    }),
                            )
                        }
                    })
                    // 背景亮度:可跟随全局,也可滑杆 + 数值输入覆盖
                    .child({
                        let row = div()
                            .flex()
                            .flex_row()
                            .justify_between()
                            .items_center()
                            .py_1()
                            .text_sm()
                            .text_color(text_c)
                            .child(crate::t!("settings.bg_opacity"));
                        if enabled {
                            row.child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(follow_btn("ov-bg-follow", bg_follow, true, cx))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_2()
                                            .when(bg_follow, |d| d.opacity(0.6))
                                            .child(self.fader("ov_bg", bg, 150.0, cx))
                                            .child(self.text_field(
                                                Field::OvBg,
                                                &format!("{:.0}%", bg * 100.0),
                                                76.0,
                                                cx,
                                            )),
                                    ),
                            )
                        } else {
                            row.opacity(0.45).child(
                                div()
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .bg(rgb(pal().ctl))
                                    .child(if bg_follow {
                                        crate::t!("override.follow").to_string()
                                    } else {
                                        format!("{:.0}%", bg * 100.0)
                                    }),
                            )
                        }
                    })
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .justify_end()
                            .gap_2()
                            .pt_2()
                            .child(self.small_btn(crate::t!("btn.save"), cx, |this, _| this.save_overrides()))
                            .child(self.small_btn(crate::t!("btn.cancel"), cx, |this, _| this.overrides = None)),
                    ),
            )
    }

    fn about_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let oss: &[(&str, &str, &str)] = &[
            ("osu-replay-render", "https://github.com/Ohdmire/osu-replay-render", crate::t!("about.oss_render")),
            ("osu-parse", "https://github.com/Ohdmire/osu-parse", crate::t!("about.oss_parse")),
            ("osu-storyboard-render", "https://github.com/Ohdmire/osu-storyboard-render", crate::t!("about.oss_sb")),
            ("osu-replay-judge", "https://github.com/Ohdmire/osu-replay-judge", crate::t!("about.oss_judge")),
            ("realm-db-reader", "https://github.com/Ohdmire/realm-db-reader", crate::t!("about.oss_realm")),
            ("osu-db", "https://github.com/negamartin/osu-db", crate::t!("about.oss_db")),
            ("GPUI", "https://github.com/zed-industries/zed", crate::t!("about.oss_gpui")),
            ("wgpu", "https://github.com/gfx-rs/wgpu", crate::t!("about.oss_wgpu")),
            ("kira", "https://github.com/tesselode/kira", crate::t!("about.oss_kira")),
            ("Symphonia", "https://github.com/pdeljanov/Symphonia", crate::t!("about.oss_symphonia")),
            ("SoundTouch", "https://codeberg.org/soundtouch/soundtouch", crate::t!("about.oss_soundtouch")),
        ];
        let thanks: &[(&str, &str, &str)] = &[
            ("xlfish233", "https://osu.ppy.sh/users/34424018", "Token Provider"),
            ("Citrusis", "https://osu.ppy.sh/users/30298378", "Logo Design"),
            ("七海灯子", "", "许愿一个 cinema mod"),
        ];
        let item = |name: &'static str, url: &'static str, desc: &'static str, cx: &mut Context<Self>| {
            div()
                .id(gpui::ElementId::Name(format!("ab{name}").into()))
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .px_2()
                .py_1()
                .rounded_md()
                .cursor_pointer()
                .hover(|st| st.bg(rgb(pal().ctl_hover)))
                .child(div().w(px(190.0)).flex_none().text_sm().text_color(rgb(0x6aa0e0)).child(name))
                .child(div().text_xs().text_color(rgb(pal().dim)).child(desc))
                .on_click(cx.listener(move |_t, _e, _w, cx| {
                    if !url.is_empty() {
                        cx.open_url(url);
                    }
                    cx.notify();
                }))
        };
        div()
            .id("about-backdrop")
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgba(0x000000aa))
            // 模态遮罩:挡住下层控件,避免点击穿透
            .occlude()
            .child(
                div()
                    .id("about-card")
                    .w(px(620.0))
                    .max_h(px(660.0))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_4()
                    .rounded_lg()
                    .bg(rgb(pal().panel))
                    .border_1()
                    .border_color(rgb(pal().line))
                    .child(div().text_xl().child("Aria"))
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(pal().dim))
                            .child(crate::tf!("fmt.version", v = env!("CARGO_PKG_VERSION"))),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(pal().dim))
                            .child(crate::t!("about.subtitle")),
                    )
                    .child(
                        div()
                            .id("about-repo")
                            .text_xs()
                            .text_color(rgb(0x6aa0e0))
                            .cursor_pointer()
                            .child("https://github.com/Ohdmire/Aria")
                            .on_click(cx.listener(|_t, _e, _w, cx| {
                                cx.open_url("https://github.com/Ohdmire/Aria");
                                cx.notify();
                            })),
                    )
                    .child(scroll_section(crate::t!("about.oss"), oss.iter().map(|(n, u, d)| item(n, u, d, cx).into_any_element()).collect(), "oss"))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .pt_1()
                            .border_t_1()
                            .border_color(rgb(pal().line))
                            .child(div().text_xs().text_color(rgb(pal().dim)).child(
                                crate::t!("about.disclaimer"),
                            ))
                            .child(
                                div()
                                    .id("sponsor-link")
                                    .text_xs()
                                    .text_color(rgb(0x6aa0e0))
                                    .cursor_pointer()
                                    .child(crate::t!("about.sponsor"))
                                    .on_click(cx.listener(|_t, _e, _w, cx| {
                                        cx.open_url("https://afdian.com/a/ATRI1024");
                                        cx.notify();
                                    })),
                            ),
                    )
                    // 感谢名单放在赞助下面:限高滚动区,名单再长也不会把
                    // 关于窗口撑高。
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(div().text_xs().text_color(rgb(0x6a6a75)).child(crate::t!("about.thanks")))
                            .child(
                                div()
                                    .relative()
                                    .w_full()
                                    .child(
                                        div()
                                            .id("about-thanks")
                                            .max_h(px(120.0))
                                            .pr(px(12.0))
                                            .overflow_y_scroll()
                                            .track_scroll(&self.about_thanks_scroll)
                                            .on_scroll(cx.listener(|_t, _e, _w, cx| cx.notify()))
                                            .flex()
                                            .flex_col()
                                            .gap_1()
                                            .children(
                                                thanks
                                                    .iter()
                                                    .map(|(n, u, d)| item(n, u, d, cx).into_any_element())
                                                    .collect::<Vec<_>>(),
                                            ),
                                    )
                                    .child(self.tracked_scrollbar("thanks", &self.about_thanks_scroll, cx)),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .justify_end()
                            .child(self.small_btn(crate::t!("btn.close"), cx, |this, _| {
                                this.about = false;
                            })),
                    ),
            )
    }
}

/// 关于页的滚动分组(标题 + 条目列表)。
fn scroll_section(title: &'static str, items: Vec<gpui::AnyElement>, id: &'static str) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(div().text_xs().text_color(rgb(0x6a6a75)).child(title))
        .child(
            div()
                .id(gpui::ElementId::Name(format!("about{id}").into()))
                .max_h(px(210.0))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .children(items),
        )
}

fn section(title: &'static str) -> impl IntoElement {
    div().pt_3().pb_1().text_xs().text_color(rgb(0x6a6a75)).child(title)
}

/// 单实例:第一个实例监听 socket,后续实例通知它显示窗口后自行退出。
#[cfg(target_os = "linux")]
fn single_instance() -> bool {
    use std::io::Write;
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    let path = dir.join("aria-ui.sock");
    let spawn_accept = |listener: std::os::unix::net::UnixListener| {
        std::thread::spawn(move || {
            for mut conn in listener.incoming().flatten() {
                let mut buf = [0u8; 16];
                let n = std::io::Read::read(&mut conn, &mut buf).unwrap_or(0);
                let msg = String::from_utf8_lossy(&buf[..n]).to_string();
                if msg.contains("replace") {
                    REPLACE_REQUESTED.store(true, std::sync::atomic::Ordering::Relaxed);
                } else {
                    SHOW_REQUESTED.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            }
        });
    };
    match std::os::unix::net::UnixListener::bind(&path) {
        Ok(listener) => {
            spawn_accept(listener);
            true
        }
        Err(_) => {
            // 已有实例?能连上 = 活着,通知它显示窗口后退出。
            if let Ok(mut s) = std::os::unix::net::UnixStream::connect(&path) {
                // 已有实例:请求它退出(开发时 cargo run 直接热替换),
                // 等 socket 释放后自己接管。
                let _ = s.write_all(b"replace\n");
                drop(s);
                for _ in 0..60 {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    if let Ok(listener) = std::os::unix::net::UnixListener::bind(&path) {
                        spawn_accept(listener);
                        return true;
                    }
                }
                return false;
            }
            // 连不上 = 旧实例崩溃留下的死 socket,清掉重绑。
            let _ = std::fs::remove_file(&path);
            match std::os::unix::net::UnixListener::bind(&path) {
                Ok(listener) => {
                    spawn_accept(listener);
                    true
                }
                Err(_) => false,
            }
        }
    }
}

/// 主窗口所在显示器的区域。Wayland 后端 primary_display() 恒为 None,
/// 退回 displays() 里面积最大的那块;它的 bounds 是"物理尺寸 / 整数缩放"
/// 口径,偏保守,拿它算出来的窗口不会比屏幕大。
fn ui_screen_bounds(cx: &gpui::App) -> Option<gpui::Bounds<gpui::Pixels>> {
    let display = cx.primary_display().or_else(|| {
        // 屏幕上有多块时挑面积最大的那块;area 只在比较里用。
        let area = |d: &std::rc::Rc<dyn gpui::PlatformDisplay>| {
            let s = d.bounds().size;
            f32::from(s.width) * f32::from(s.height)
        };
        cx.displays()
            .into_iter()
            .reduce(|a, b| if area(&b) > area(&a) { b } else { a })
    });
    display.map(|d| d.bounds())
}

/// 主窗口默认尺寸:1180×720,按显示器留 40px 边收缩,再夹在最小尺寸之上。
fn clamp_window_size(w: f32, h: f32, screen_w: f32, screen_h: f32) -> (f32, f32) {
    (
        w.min(screen_w - 40.0).max(560.0),
        h.min(screen_h - 40.0).max(400.0),
    )
}

fn window_default_size(cx: &gpui::App) -> (f32, f32) {
    let (sw, sh) = ui_screen_bounds(cx)
        .map(|b| (f32::from(b.size.width), f32::from(b.size.height)))
        .unwrap_or((1366.0, 768.0));
    clamp_window_size(1180.0, 720.0, sw, sh)
}

fn build_main_window_options(
    cx: &gpui::App,
    saved_w: Option<f32>,
    saved_h: Option<f32>,
    start_hidden: bool,
) -> WindowOptions {
    let (screen_x, screen_y, screen_w, screen_h) = ui_screen_bounds(cx)
        .map(|b| {
            (
                f32::from(b.origin.x),
                f32::from(b.origin.y),
                f32::from(b.size.width),
                f32::from(b.size.height),
            )
        })
        .unwrap_or((0.0, 0.0, 1366.0, 768.0));
    let (default_w, default_h) = clamp_window_size(1180.0, 720.0, screen_w, screen_h);
    let (win_w, win_h) = clamp_window_size(
        saved_w.unwrap_or(default_w),
        saved_h.unwrap_or(default_h),
        screen_w,
        screen_h,
    );
    WindowOptions {
        window_bounds: Some(gpui::WindowBounds::Windowed(gpui::Bounds {
            origin: gpui::point(
                px(screen_x + ((screen_w - win_w) / 2.0).max(0.0)),
                px(screen_y + ((screen_h - win_h) / 2.0).max(0.0)),
            ),
            size: gpui::size(px(win_w), px(win_h)),
        })),
        titlebar: None,
        window_decorations: Some(gpui::WindowDecorations::Client),
        // 拖到多小都不至于把布局挤散(小屏幕上跟着初始尺寸一起收)
        window_min_size: Some(gpui::size(px(win_w.min(860.0)), px(win_h.min(560.0)))),
        // Wayland 托盘恢复窗口需要用 app_id 申请激活令牌。
        app_id: Some("com.ohdmire.aria".into()),
        show: !start_hidden,
        focus: !start_hidden,
        ..Default::default()
    }
}

fn open_main_window(cx: &mut gpui::App, app: gpui::Entity<App>, start_hidden: bool) {
    #[cfg(not(windows))]
    if WINDOW_OPENING
        .compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::Relaxed,
        )
        .is_err()
    {
        return;
    }
    let (saved_w, saved_h) = {
        let s = &app.read(cx).settings;
        (s.window_w, s.window_h)
    };
    let options = build_main_window_options(cx, saved_w, saved_h, start_hidden);
    cx.spawn(async move |cx: &mut gpui::AsyncApp| {
        let app_for_window = app.clone();
        let opened = cx
            .open_window(options, move |window, cx| {
                // 记下主窗口 HWND:原生文件对话框拿它当 owner(否则可能弹在窗口后面)
                #[cfg(windows)]
                {
                    if let Ok(h) = raw_window_handle::HasWindowHandle::window_handle(&*window) {
                        if let raw_window_handle::RawWindowHandle::Win32(w32) = h.as_raw() {
                            let raw = w32.hwnd.get();
                            MAIN_HWND.store(raw, std::sync::atomic::Ordering::Relaxed);
                            crate::win::watch_ask(raw);
                        }
                    }
                }
                let view = app_for_window.clone();
                let close_view = view.clone();
                window.on_window_should_close(cx, move |window, cx| {
                    on_should_close(window, cx, &close_view)
                });
                view
            })
            .await;
        match opened {
            Ok(handle) => {
                cx.update(|cx| {
                    if let Ok(mut slot) = WINDOW.lock() {
                        *slot = Some(handle);
                    }
                    if start_hidden {
                        #[cfg(windows)]
                        crate::win::block_ask();
                    } else {
                        let _ = handle.update(cx, |_, window, cx| {
                            window.activate_window();
                            cx.notify();
                        });
                    }
                });
            }
            Err(e) => {
                log::warn!("[ui] 创建主窗口失败: {e}");
            }
        }
        #[cfg(not(windows))]
        WINDOW_OPENING.store(false, std::sync::atomic::Ordering::SeqCst);
    })
    .detach();
}

pub fn run() {
    #[cfg(target_os = "linux")]
    if !single_instance() {
        return;
    }
    // 开机自启的命令行带 --hidden:不弹出主窗口,只留托盘。
    let start_hidden = std::env::args().any(|a| a == "--hidden");
    gpui_platform::application()
        .with_quit_mode(gpui::QuitMode::Explicit)
        .run(move |cx: &mut gpui::App| {
            // 常驻主应用实体:生命周期与窗口解耦,Linux 隐藏到托盘关闭窗口时继续播放与响应托盘。
            let app = cx.new(App::new);
            cx.set_global(MainApp(app.clone()));

            // KDE 壁纸插件:装包 + 切到 Aria(退出/关窗时还原)。
            // 调试窗口模式或播放器模式不占用桌面壁纸。
            #[cfg(target_os = "linux")]
            {
                let (render_mode, debug_window) = {
                    let s = &app.read(cx).settings;
                    (s.render_mode.clone(), s.debug_window)
                };
                crate::kde::sync_wallpaper(crate::kde::wants_wallpaper(
                    &render_mode,
                    debug_window,
                ));
            }
            // 被 kill(SIGTERM/SIGINT)时也要还原壁纸,否则桌面停在最后一帧。
            #[cfg(target_os = "linux")]
            {
                let signals = signal_hook::iterator::Signals::new([
                    signal_hook::consts::SIGTERM,
                    signal_hook::consts::SIGINT,
                ])
                .ok();
                if let Some(mut signals) = signals {
                    std::thread::spawn(move || {
                        for _ in signals.forever() {
                            let _ = crate::kde::restore_wallpaper();
                            std::process::exit(0);
                        }
                    });
                }
            }
            cx.on_window_closed(|cx, window_id| {
                if let Ok(mut slot) = WINDOW.lock() {
                    if slot.as_ref().is_some_and(|h| h.window_id() == window_id) {
                        *slot = None;
                    }
                }
                #[cfg(not(windows))]
                if take_window_hiding(window_id) {
                    return;
                }
                if let Some(app) = cx.try_global::<MainApp>().map(|g| g.0.clone()) {
                    let _ = app.update(cx, |this, _| this.persist());
                }
                #[cfg(target_os = "linux")]
                let _ = crate::kde::restore_wallpaper();
                cx.quit();
            })
            .detach();

            // 托盘:gpui-tray 的菜单项直接分发 gpui Action,这里把动作接到常驻 App 上。
            let weak = app.downgrade();
            {
                let w = weak.clone();
                cx.on_action(move |_: &crate::tray::ShowWindow, cx: &mut gpui::App| {
                    let _ = w.update(cx, |this, cx| {
                        this.activate_window(cx);
                        cx.notify();
                    });
                });
            }
            {
                let w = weak.clone();
                cx.on_action(move |_: &crate::tray::PrevTrack, cx: &mut gpui::App| {
                    let _ = w.update(cx, |this, cx| {
                        this.step(-1);
                        cx.notify();
                    });
                });
            }
            {
                let w = weak.clone();
                cx.on_action(move |_: &crate::tray::TogglePlay, cx: &mut gpui::App| {
                    let _ = w.update(cx, |this, cx| {
                        this.toggle_pause();
                        cx.notify();
                    });
                });
            }
            {
                let w = weak.clone();
                cx.on_action(move |_: &crate::tray::NextTrack, cx: &mut gpui::App| {
                    let _ = w.update(cx, |this, cx| {
                        this.step(1);
                        cx.notify();
                    });
                });
            }
            {
                let quit_view = weak.clone();
                cx.on_action(move |_: &crate::tray::QuitApp, cx: &mut gpui::App| {
                    if quit_view.update(cx, |this, _| this.quit_now()).is_err() {
                        #[cfg(target_os = "linux")]
                        let _ = crate::kde::restore_wallpaper();
                        std::process::exit(0);
                    }
                });
            }
            crate::tray::init(cx);

            // 主窗口按「普通窗口」打开(不是最大化);Linux --hidden 下完全不创建窗口,只留托盘。
            #[cfg(windows)]
            open_main_window(cx, app.clone(), start_hidden);
            #[cfg(not(windows))]
            if !start_hidden {
                open_main_window(cx, app.clone(), false);
            }

            // 兜底轮询:无窗口或窗口最小化/被遮挡时 gpui 不再出帧,render 里的 poll 也就不会跑,
            // 曲终自动切歌/进度/曲库结果都会停。这里只做"后台兜底 + 有变化才 notify",
            // 它不限制帧率(界面刷新是逐帧的,见 render 里的 request_animation_frame)。
            cx.spawn(async move |cx: &mut gpui::AsyncApp| loop {
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                if weak
                    .update(cx, |this, cx| {
                        if this.poll(cx) {
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            })
            .detach();
        });
}

#[cfg(test)]
mod drag_slot_tests {
    use super::*;

    /// 指针 → 槽位:基于卡片中心(`grab_y`)、精确滚动(`logical_scroll_top`)与越界夹紧。
    #[test]
    fn pointer_maps_to_visible_row() {
        let top = 100.0;
        let mid = QUEUE_ROW_H * 0.5;
        // 从行中抓起:无滚动时行边界 100 / 184 / 268 …
        assert_eq!(drag_slot(100.0, mid, top, 0.0, 5), 0);
        assert_eq!(drag_slot(183.9, mid, top, 0.0, 5), 0);
        assert_eq!(drag_slot(184.0, mid, top, 0.0, 5), 1);
        assert_eq!(drag_slot(268.0, mid, top, 0.0, 5), 2);
        // 抓在行底(grab_y=76)时,卡片中心在 pointer_y - 34,轻动 10px 不会提前跳槽;
        // 下移刚好半行(42px)才切到下一行
        let grab_bottom = 76.0;
        assert_eq!(drag_slot(top + grab_bottom, grab_bottom, top, 0.0, 5), 0);
        assert_eq!(drag_slot(top + grab_bottom + 41.0, grab_bottom, top, 0.0, 5), 0);
        assert_eq!(drag_slot(top + grab_bottom + 42.0, grab_bottom, top, 0.0, 5), 1);
        // 滚动到第 50 行(即使前面全是未测量项,`list_scrolled_px` 依然精确)
        let scrolled = list_scrolled_px(50, 12.0);
        assert_eq!(scrolled, 50.0 * QUEUE_ROW_H + 12.0);
        // 第 50 行顶部被裁 12px,其中心在 top + 30;抓在中点时应精确落回第 50 行
        assert_eq!(drag_slot(top + 30.0, mid, top, scrolled, 100), 50);
        assert_eq!(drag_slot(top + 30.0 + QUEUE_ROW_H, mid, top, scrolled, 100), 51);
        // 拖出列表上下边界:夹到首/尾
        assert_eq!(drag_slot(0.0, mid, top, 0.0, 5), 0);
        assert_eq!(drag_slot(10_000.0, mid, top, 0.0, 5), 4);
        // 空列表不 panic
        assert_eq!(drag_slot(150.0, mid, top, 0.0, 0), 0);
    }

    #[test]
    fn drag_row_targets_and_damping_converge_cleanly() {
        // 向下拖:2 → 5,行 3/4/5 上移一行,其余不动
        assert_eq!(drag_row_target_y(1, 2, 5), 0.0);
        assert_eq!(drag_row_target_y(2, 2, 5), 0.0);
        assert_eq!(drag_row_target_y(3, 2, 5), -QUEUE_ROW_H);
        assert_eq!(drag_row_target_y(5, 2, 5), -QUEUE_ROW_H);
        assert_eq!(drag_row_target_y(6, 2, 5), 0.0);
        // 向上拖:5 → 2,行 2/3/4 下移一行,其余不动
        assert_eq!(drag_row_target_y(1, 5, 2), 0.0);
        assert_eq!(drag_row_target_y(2, 5, 2), QUEUE_ROW_H);
        assert_eq!(drag_row_target_y(4, 5, 2), QUEUE_ROW_H);
        assert_eq!(drag_row_target_y(5, 5, 2), 0.0);
        // 指数阻尼在若干步内收敛并停止
        let mut y = 0.0;
        let mut steps = 0;
        loop {
            let (next, moving) = damp_step(y, QUEUE_ROW_H, 0.3);
            y = next;
            steps += 1;
            if !moving {
                break;
            }
            assert!(steps < 60, "阻尼动画应快速收敛");
        }
        assert_eq!(y, QUEUE_ROW_H);
        // 边缘自动滚动方向正确
        assert!(drag_edge_scroll_delta(110.0, 100.0, 400.0, 0.016) < 0.0);
        assert_eq!(drag_edge_scroll_delta(300.0, 100.0, 400.0, 0.016), 0.0);
        assert!(drag_edge_scroll_delta(490.0, 100.0, 400.0, 0.016) > 0.0);
    }

    /// 滚动条滑块位置:gpui 的 offset 是负值,顶部 0 / 底部 -max。
    /// 之前按正值算,比例恒为 0 → 滑块永远停在顶端。
    #[test]
    fn scrollbar_frac_uses_negative_offset() {
        assert_eq!(scroll_frac(0.0, 200.0), 0.0, "顶部");
        assert_eq!(scroll_frac(-50.0, 200.0), 0.25);
        assert_eq!(scroll_frac(-100.0, 200.0), 0.5);
        assert_eq!(scroll_frac(-200.0, 200.0), 1.0, "底部");
        assert_eq!(scroll_frac(-400.0, 200.0), 1.0, "越界夹到 1");
        assert_eq!(scroll_frac(-10.0, 0.0), 0.0, "不可滚动");
    }

    #[test]
    fn virtual_list_geom_o1_mapping() {
        // 1. 等高 10000 行大列表:精确总高与 O(1) 往返映射
        let fixed = VirtualListGeom {
            item_count: 10_000,
            row_h: 84.0,
            special: None,
        };
        assert_eq!(fixed.total_height(), 840_000.0);
        let max = fixed.max_scroll(600.0);
        assert_eq!(max, 839_400.0);
        for target in [0.0, max * 0.5, max] {
            let (ix, off) = fixed.px_to_offset(target);
            let back = fixed.offset_to_px(ix, off);
            assert!(
                (back - target).abs() < 0.05,
                "fixed roundtrip target={target} -> ({ix}, {off}) -> {back}"
            );
        }

        // 2. 含中间展开特殊项(ix=3, h=130):之前/内部/之后均精确往返
        let with_chips = VirtualListGeom {
            item_count: 10,
            row_h: 84.0,
            special: Some((3, 130.0)),
        };
        assert_eq!(with_chips.total_height(), 9.0 * 84.0 + 130.0);
        for target in [0.0, 100.0, 252.0, 300.0, 382.0, 500.0, with_chips.total_height()] {
            let (ix, off) = with_chips.px_to_offset(target);
            let back = with_chips.offset_to_px(ix, off);
            assert!(
                (back - target).abs() < 0.05,
                "chips roundtrip target={target} -> ({ix}, {off}) -> {back}"
            );
        }

        // 3. 特殊项本身是最后一项时,不越界也不 panic
        let tail_special = VirtualListGeom {
            item_count: 3,
            row_h: 84.0,
            special: Some((2, 130.0)),
        };
        assert_eq!(tail_special.total_height(), 2.0 * 84.0 + 130.0);
        let (ix, off) = tail_special.px_to_offset(tail_special.total_height() + 50.0);
        assert_eq!(ix, 2);
        assert!((off - 130.0).abs() < 0.05);

        // 4. 空列表保护
        let empty = VirtualListGeom {
            item_count: 0,
            row_h: 84.0,
            special: Some((0, 100.0)),
        };
        assert_eq!(empty.total_height(), 0.0);
        assert_eq!(empty.max_scroll(600.0), 0.0);
        assert_eq!(empty.offset_to_px(5, 10.0), 0.0);
        assert_eq!(empty.px_to_offset(120.0), (0, 0.0));
    }

    #[test]
    fn thumb_queue_lifo_and_bounded() {
        let loader = ThumbLoader::new_inert();
        // 1. 无路径不入队
        assert_eq!(loader.get_or_request("missing", None).1, false);
        assert!(!loader.has_pending());

        // 2. 入队超过 THUMB_QUEUE_CAP:仅保留最新的 THUMB_QUEUE_CAP 项且不重复入队
        let total = THUMB_QUEUE_CAP + 12;
        for i in 0..total {
            let id = format!("s{i}");
            let p = PathBuf::from(format!("/tmp/cover_{i}.png"));
            assert!(loader.get_or_request(&id, Some(&p)).1);
            // 重复请求同一个 set_id 应被 pending 去重,不占队列槽位
            let _ = loader.get_or_request(&id, Some(&p));
        }
        {
            let mut q = loader.shared.queue.lock().unwrap();
            assert_eq!(q.stack.len(), THUMB_QUEUE_CAP);
            assert_eq!(q.pending.len(), THUMB_QUEUE_CAP);
            assert!(!q.pending.contains("s0"));
            assert!(q.pending.contains(&format!("s{}", total - 1)));
            // LIFO:栈顶是最晚请求的条目
            let (top_id, _) = q.stack.pop_back().unwrap();
            assert_eq!(top_id, format!("s{}", total - 1));
        }

        // 3. clear() 递增 generation,清空队列与缓存,并把已缓存的 Some(img) 移入 evicted 待释放
        let dummy = Arc::new(gpui::RenderImage::new(vec![image::Frame::new(
            image::RgbaImage::new(2, 2),
        )]));
        {
            let mut c = loader.shared.cache.lock().unwrap();
            c.map.insert("cached".to_string(), Some(dummy));
            c.order.push_back("cached".to_string());
        }
        loader.clear();
        assert_eq!(
            loader
                .shared
                .generation
                .load(std::sync::atomic::Ordering::Acquire),
            1
        );
        assert!(!loader.has_pending());
        assert_eq!(loader.take_evicted().len(), 1);
        assert!(loader.take_evicted().is_empty());
    }

    /// 快捷键捕获:gpui 的按键事件 → 快捷键文本,且必须能被真正注册用的解析器接受。
    #[test]
    fn hotkey_capture_maps_keystrokes() {
        let chord = |s: &'static str| {
            let ks = gpui::Keystroke::parse(s).expect("keystroke 应能解析");
            hotkey_chord_text(&ks)
        };
        assert_eq!(chord("ctrl-alt-right").as_deref(), Some("Ctrl+Alt+Right"));
        assert_eq!(chord("f8").as_deref(), Some("F8"));
        assert_eq!(chord("shift-alt-a").as_deref(), Some("Alt+Shift+A"));
        assert_eq!(chord("ctrl").as_deref(), None, "只按修饰键不产生组合");
        assert_eq!(chord("shift").as_deref(), None, "只按修饰键不产生组合");

        #[cfg(windows)]
        for s in ["ctrl-alt-right", "f8", "ctrl-shift-f5", "alt-space", "ctrl-a"] {
            let text = chord(s).unwrap_or_else(|| panic!("{s} 应产生组合"));
            crate::hotkeys::parse_binding(crate::hotkeys::Action::Next, &text)
                .unwrap_or_else(|e| panic!("捕获到 {text} 但解析失败: {e}"));
        }
    }
}

#[cfg(test)]
mod shuffle_tests {
    use super::*;

    /// 洗牌必须是完整排列:每个下标恰好出现一次。
    #[test]
    fn shuffle_is_a_permutation() {
        for n in [0usize, 1, 2, 3, 17, 250] {
            let mut rng = 0x1234_5678_9ABC_DEF1u64;
            let order = shuffled_indices(&mut rng, n, None);
            assert_eq!(order.len(), n);
            let mut sorted = order.clone();
            sorted.sort_unstable();
            assert_eq!(sorted, (0..n).collect::<Vec<_>>());
        }
    }

    /// 不同种子洗出不同排列,且不等于原顺序 —— 随机模式真的在随机。
    #[test]
    fn shuffle_actually_shuffles() {
        let n = 100;
        let a = shuffled_indices(&mut 1u64, n, None);
        let b = shuffled_indices(&mut 2u64, n, None);
        assert_ne!(a, b, "不同种子必须洗出不同排列");
        assert_ne!(a, (0..n).collect::<Vec<_>>(), "洗牌结果不应等于原顺序");
    }

    /// 轮末重洗:首项避开刚播完的那首;空列表/单曲不 panic。
    #[test]
    fn shuffle_avoids_previous_track() {
        let n = 30;
        for avoid in 0..n {
            let mut rng = 0xDEAD_BEEFu64.wrapping_add(avoid as u64 * 7919);
            let order = shuffled_indices(&mut rng, n, Some(avoid));
            assert_ne!(order[0], avoid, "重洗后第一首不能还是上一首");
        }
        assert_eq!(shuffled_indices(&mut 7u64, 1, Some(0)), vec![0]);
        assert!(shuffled_indices(&mut 7u64, 0, Some(0)).is_empty());
    }

    #[test]
    fn quick_delete_next_index_list_and_single_loop() {
        for mode in [
            crate::playlist::PlayMode::ListOrder,
            crate::playlist::PlayMode::SingleLoop,
        ] {
            let mut order = Vec::new();
            let mut rpos = 0;
            let mut rng = 1u64;
            // 删除首项:新列表下标 0 就是原来的第 1 首
            assert_eq!(quick_delete_next_index(mode, 3, 0, &mut order, &mut rpos, &mut rng), Some(0));
            // 删除中间项:自然落到下一首
            assert_eq!(quick_delete_next_index(mode, 3, 1, &mut order, &mut rpos, &mut rng), Some(1));
            // 删除末项:回绕到开头
            assert_eq!(quick_delete_next_index(mode, 3, 2, &mut order, &mut rpos, &mut rng), Some(0));
            // 删除唯一一首:返回 None
            assert_eq!(quick_delete_next_index(mode, 1, 0, &mut order, &mut rpos, &mut rng), None);
        }
    }

    #[test]
    fn quick_delete_next_index_random() {
        let mut order = Vec::new();
        let mut rpos = 0;
        let mut rng = 0x1234_5678u64;
        for _ in 0..20 {
            let next = quick_delete_next_index(
                crate::playlist::PlayMode::Random,
                5,
                2,
                &mut order,
                &mut rpos,
                &mut rng,
            )
            .unwrap();
            assert!(next < 4);
        }
        assert_eq!(
            quick_delete_next_index(
                crate::playlist::PlayMode::Random,
                1,
                0,
                &mut order,
                &mut rpos,
                &mut rng,
            ),
            None
        );
    }

    #[test]
    fn quick_delete_next_index_shuffle() {
        let mut rng = 0x9999u64;
        let mut order = vec![2, 0, 3, 1];
        let mut rpos = 1;
        // 删除 0(处于洗牌序列下标 1):剩余顺序重映射为 [1, 2, 0],下一个仍是原 3(新 2)
        let next = quick_delete_next_index(
            crate::playlist::PlayMode::Shuffle,
            4,
            0,
            &mut order,
            &mut rpos,
            &mut rng,
        );
        assert_eq!(order, vec![1, 2, 0]);
        assert_eq!(rpos, 1);
        assert_eq!(next, Some(2));

        // 删除当前轮最后一首:重洗新排列并从 0 开始
        let next = quick_delete_next_index(
            crate::playlist::PlayMode::Shuffle,
            3,
            0,
            &mut order,
            &mut rpos,
            &mut rng,
        );
        assert_eq!(order.len(), 2);
        assert_eq!(rpos, 0);
        assert_eq!(next, Some(order[0]));
        let mut sorted = order.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, vec![0, 1]);

        // 排列长度失配时重建洗牌
        order = vec![0];
        let next = quick_delete_next_index(
            crate::playlist::PlayMode::Shuffle,
            4,
            1,
            &mut order,
            &mut rpos,
            &mut rng,
        );
        assert_eq!(order.len(), 3);
        assert_eq!(rpos, 0);
        assert_eq!(next, Some(order[0]));

        // 唯一一首被删除:清空排列并返回 None
        let next = quick_delete_next_index(
            crate::playlist::PlayMode::Shuffle,
            1,
            0,
            &mut order,
            &mut rpos,
            &mut rng,
        );
        assert_eq!(next, None);
        assert!(order.is_empty());
        assert_eq!(rpos, 0);
    }
}

/// 本地进度条插值:子进程每秒才报一次 `Status`,播放中按 `prog_at` 到 `now`
/// 的耗时平滑推进;暂停中或新曲尚在 load 时严格冻结在 `prog_secs`,绝不累加耗时。
fn interp_progress_secs(
    prog_secs: f64,
    prog_at: std::time::Instant,
    now: std::time::Instant,
    playing: bool,
    awaiting_start: bool,
    eff_speed: f64,
    dur_secs: f64,
) -> f64 {
    let mut t = prog_secs;
    if playing && !awaiting_start {
        let elapsed = now.saturating_duration_since(prog_at).as_secs_f64();
        t += elapsed * eff_speed.max(0.25);
        if dur_secs > 0.0 {
            t = t.min(dur_secs);
        }
    }
    t
}

#[cfg(test)]
mod mods_tests {
    use super::*;

    /// 暂停→恢复期间重锚 `prog_at`:即使暂停 20 秒,恢复瞬间时间不得前冲再弹回。
    #[test]
    fn pause_resume_reanchors_progress_without_forward_spike() {
        let t0 = std::time::Instant::now();
        let dur = 180.0;
        // 播到 30.0s 暂停 0.5s 后固化,再停 20s 后恢复
        let t_pause = t0 + std::time::Duration::from_millis(500);
        let frozen = interp_progress_secs(30.0, t0, t_pause, true, false, 1.0, dur);
        assert!((frozen - 30.5).abs() < 1e-6);

        let t_resume = t_pause + std::time::Duration::from_secs(20);
        // 暂停态查询保持冻结
        assert_eq!(interp_progress_secs(frozen, t_pause, t_resume, false, false, 1.0, dur), frozen);
        // 恢复时将 prog_at 重置为 t_resume:恢复瞬间不叠加 20s 暂停时长
        let at_resume = interp_progress_secs(frozen, t_resume, t_resume, true, false, 1.0, dur);
        assert!((at_resume - 30.5).abs() < 1e-6);
        // 恢复后 200ms 按有效速率(如 DT 1.5x)正常推进 0.3s
        let after_dt = interp_progress_secs(
            frozen,
            t_resume,
            t_resume + std::time::Duration::from_millis(200),
            true,
            false,
            1.5,
            dur,
        );
        assert!((after_dt - 30.8).abs() < 1e-6);
    }

    /// 导入/快速选项的 mods 互斥:HR↔EZ、DT/HT/NC 三选一、HD↔TC、FL↔BL,再点取消。
    #[test]
    fn mods_toggle_enforces_exclusive_groups() {
        use crate::settings::VisualMods;
        // HR 与 EZ 互斥
        assert_eq!(toggle_mod(2, 16), 16, "开 HR 关 EZ");
        assert_eq!(toggle_mod(16, 2), 2, "开 EZ 关 HR");
        // DT / HT / NC 三选一
        assert_eq!(toggle_mod(256, 64), 64, "开 DT 关 HT");
        assert_eq!(toggle_mod(64, 512), 512, "开 NC 关 DT");
        assert_eq!(toggle_mod(64 | 256, 512), 512, "开 NC 关 DT+HT");
        // HD 与 TC 互斥
        assert_eq!(toggle_mod(VisualMods::MOD_HD, VisualMods::MOD_TC), VisualMods::MOD_TC, "开 TC 关 HD");
        assert_eq!(toggle_mod(VisualMods::MOD_TC, VisualMods::MOD_HD), VisualMods::MOD_HD, "开 HD 关 TC");
        // FL 与 BL 互斥
        assert_eq!(toggle_mod(VisualMods::MOD_FL, VisualMods::MOD_BL), VisualMods::MOD_BL, "开 BL 关 FL");
        assert_eq!(toggle_mod(VisualMods::MOD_BL, VisualMods::MOD_FL), VisualMods::MOD_FL, "开 FL 关 BL");
        // NS 与以上均可共存
        assert_eq!(
            toggle_mod(VisualMods::MOD_TC | VisualMods::MOD_BL, VisualMods::MOD_NS),
            VisualMods::MOD_TC | VisualMods::MOD_BL | VisualMods::MOD_NS
        );
        // 再点同一位取消
        assert_eq!(toggle_mod(8, 8), 0);
        // 不同组不互相影响(HD/FL 可与 HR/DT/NC 共存)
        assert_eq!(toggle_mod(8, 16), 8 | 16);
        assert_eq!(toggle_mod(8 | 64, 512), 8 | 512);
        assert_eq!(toggle_mod(0, 1024), 1024);
        assert_eq!(toggle_mod(1024, 1024), 0);
        assert_eq!(toggle_mod(8 | 512, 1024), 8 | 512 | 1024);
        assert_eq!(mods_label(1024), "FL");
        assert_eq!(mods_label(8 | 1024), "HD+FL");
        assert_eq!(
            mods_label(VisualMods::MOD_TC | VisualMods::MOD_BL | VisualMods::MOD_NS),
            "TC+BL+NS"
        );
    }

    #[test]
    fn replay_mods_label_formats_cleanly() {
        assert_eq!(replay_mods_label(0), None);
        assert_eq!(replay_mods_label(1 << 6), Some("DT".into()));
        assert_eq!(replay_mods_label((1 << 6) | (1 << 9)), Some("NC".into()));
        assert_eq!(replay_mods_label((1 << 5) | (1 << 14)), Some("PF".into()));
        assert_eq!(
            replay_mods_label((1 << 3) | (1 << 4) | (1 << 6)),
            Some("HD+HR+DT".into())
        );
        assert_eq!(
            replay_mods_label((1 << 1) | (1 << 12) | crate::settings::VisualMods::MOD_TC),
            Some("EZ+TC+SO".into())
        );
    }

    #[test]
    fn order_local_replay_paths_prefers_native_then_closest_fallback() {
        let mk = |path: &str, mods: u32| crate::lazer::LocalReplay {
            path: path.into(),
            player: "p".into(),
            mods,
            lazer_acronyms: Vec::new(),
            total_score: 0,
            accuracy: 1.0,
            max_combo: 0,
            date_ms: 0,
            is_lazer: false,
        };
        let nm_dt_ez = vec![mk("nm.osr", 0), mk("dt.osr", GAMEPLAY_DT), mk("ez.osr", GAMEPLAY_EZ)];

        // follow = true + NoMod (0): 保持原始顺序，遵循回放自带 Mods
        assert_eq!(
            order_local_replay_paths(&nm_dt_ez, 0, true),
            vec!["nm.osr", "dt.osr", "ez.osr"]
        );
        let dt_hr_nm = vec![mk("dt.osr", GAMEPLAY_DT), mk("hr.osr", GAMEPLAY_HR), mk("nm.osr", 0)];
        assert_eq!(
            order_local_replay_paths(&dt_hr_nm, 0, true),
            vec!["dt.osr", "hr.osr", "nm.osr"]
        );

        // follow = false + NoMod (0): 原生 NM 最前，其次剥离 DT，最后剥离 HR
        assert_eq!(
            order_local_replay_paths(&dt_hr_nm, 0, false),
            vec!["nm.osr", "dt.osr", "hr.osr"]
        );
        assert_eq!(
            order_local_replay_paths(&[mk("dt.osr", GAMEPLAY_DT)], 0, false),
            vec!["dt.osr"]
        );

        // EZ: 原生 EZ 最前，其次 NoMod，最后 DT（永不为空）
        assert_eq!(
            order_local_replay_paths(&nm_dt_ez, GAMEPLAY_EZ, true),
            vec!["ez.osr", "nm.osr", "dt.osr"]
        );
        assert_eq!(
            order_local_replay_paths(&[mk("dt.osr", GAMEPLAY_DT), mk("hr.osr", GAMEPLAY_HR), mk("nm.osr", 0)], GAMEPLAY_EZ, false),
            vec!["nm.osr", "dt.osr", "hr.osr"]
        );

        // DT: 原生 DT 第一，NoMod (1x) 第二，HT 第三，HR 最后
        let dt_order = vec![
            mk("hr.osr", GAMEPLAY_HR),
            mk("ht.osr", GAMEPLAY_HT),
            mk("nm.osr", 0),
            mk("dt.osr", GAMEPLAY_DT),
        ];
        assert_eq!(
            order_local_replay_paths(&dt_order, GAMEPLAY_DT, true),
            vec!["dt.osr", "nm.osr", "ht.osr", "hr.osr"]
        );

        // HT: 原生 1x NoMod 优先于剥离后的 DT；仅有 DT 时也可改写兜底
        let dt_nm = vec![mk("dt.osr", GAMEPLAY_DT), mk("nm.osr", 0)];
        assert_eq!(
            order_local_replay_paths(&dt_nm, GAMEPLAY_HT, true),
            vec!["nm.osr", "dt.osr"]
        );
        assert_eq!(
            order_local_replay_paths(&[mk("dt.osr", GAMEPLAY_DT)], GAMEPLAY_HT, false),
            vec!["dt.osr"]
        );

        // HR|DT: 原生 HR|DT -> HR (1x 同 HR +DT) -> DT (+HR 翻转) -> NoMod -> EZ
        let hr_dt_pool = vec![
            mk("ez.osr", GAMEPLAY_EZ),
            mk("nm.osr", 0),
            mk("dt.osr", GAMEPLAY_DT),
            mk("hr.osr", GAMEPLAY_HR),
            mk("hrdt.osr", GAMEPLAY_HR | GAMEPLAY_DT),
        ];
        assert_eq!(
            order_local_replay_paths(&hr_dt_pool, GAMEPLAY_HR | GAMEPLAY_DT, true),
            vec!["hrdt.osr", "hr.osr", "dt.osr", "nm.osr", "ez.osr"]
        );
    }

    #[test]
    fn editor_selection_unicode_and_editing() {
        let mut ed = Editor::new(Field::Search, "千本桜 osu!".into());
        assert_eq!(ed.cursor, ed.buf.len());
        assert!(!ed.has_selection());

        // 全选后替换
        ed.select_all();
        assert_eq!(ed.selected_text(), "千本桜 osu!");
        ed.insert_str("初音ミク hello world");
        assert_eq!(ed.buf, "初音ミク hello world");
        assert!(!ed.has_selection());

        // 按词回退选区(Shift+Ctrl+Left 等价)
        let prev = ed.prev_word(ed.cursor);
        ed.move_to(prev, true);
        assert_eq!(ed.selected_text(), "world");
        ed.insert_str("osu");
        assert_eq!(ed.buf, "初音ミク hello osu");

        // 双击选中单词
        let hello_pos = ed.buf.find("hello").unwrap() + 2;
        ed.select_word_at(hello_pos);
        assert_eq!(ed.selected_text(), "hello");
        assert!(ed.delete_selection());
        assert_eq!(ed.buf, "初音ミク  osu");

        // Backspace / Delete 正确处理多字节 UTF-8 字符
        let end_cjk = "初音ミク".len();
        ed.move_to(end_cjk, false);
        assert!(ed.backspace(false));
        assert_eq!(ed.buf, "初音ミ  osu");
        assert!(ed.delete_forward(false));
        assert_eq!(ed.buf, "初音ミ osu");
    }

    #[test]
    fn paste_text_sanitizes_newlines_and_numbers() {
        assert_eq!(
            App::filter_paste_text(Field::Search, "line1\r\nline2\n\tline3"),
            "line1 line2 line3"
        );
        assert_eq!(
            App::filter_paste_text(Field::NumSpeed, "1.25x\n"),
            "1.25"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn hiding_window_tracking_is_per_id_and_one_shot() {
        let mut set = HashSet::new();
        let w1 = gpui::WindowId::from(1u64);
        let w2 = gpui::WindowId::from(2u64);
        set.insert(w1);
        assert!(!consume_hiding_window(&mut set, w2));
        assert!(consume_hiding_window(&mut set, w1));
        assert!(!consume_hiding_window(&mut set, w1));

        mark_window_hiding(w1);
        assert!(!take_window_hiding(w2));
        assert!(take_window_hiding(w1));
        assert!(!take_window_hiding(w1));
    }
}
