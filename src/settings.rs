//! 设置持久化(%APPDATA%\<identifier>\settings.json)与开机自启
//! (HKCU\...\CurrentVersion\Run,自启带 `--hidden` 静默到托盘)。

use serde::{Deserialize, Serialize};

use crate::playlist::PlayMode;
use std::collections::HashMap;

/// 可在设置里全局强制开启的纯视觉 Mods（对应 `osu_replay_render::scene::SceneState`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisualModKind {
    Hidden,
    Traceable,
    Flashlight,
    Blinds,
    NoScope,
}

/// 全局强制开启的纯视觉 Mods 集合。
///
/// 冲突规则对齐 osu!lazer `IncompatibleMods`：
/// - `hidden` (HD) ↔ `traceable` (TC)
/// - `flashlight` (FL) ↔ `blinds` (BL)
/// - `no_scope` (NS) 与以上均可共存。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisualMods {
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub traceable: bool,
    #[serde(default)]
    pub flashlight: bool,
    #[serde(default)]
    pub blinds: bool,
    #[serde(default)]
    pub no_scope: bool,
}

impl VisualMods {
    pub const MOD_HD: u32 = 1 << 3;
    pub const MOD_FL: u32 = 1 << 10;
    /// Aria 扩展位（osu!lazer 纯视觉 Mod，无 osu! legacy 位；`load_autoplay` 会按 legacy 掩码过滤）。
    pub const MOD_TC: u32 = 1 << 25;
    pub const MOD_BL: u32 = 1 << 26;
    pub const MOD_NS: u32 = 1 << 27;

    /// 规范化冲突组合（例如读取到异常存档时保证不会同时启用互斥项）。
    pub fn normalize(mut self) -> Self {
        if self.hidden && self.traceable {
            self.traceable = false;
        }
        if self.flashlight && self.blinds {
            self.blinds = false;
        }
        self
    }

    pub fn is_on(self, kind: VisualModKind) -> bool {
        match kind {
            VisualModKind::Hidden => self.hidden,
            VisualModKind::Traceable => self.traceable,
            VisualModKind::Flashlight => self.flashlight,
            VisualModKind::Blinds => self.blinds,
            VisualModKind::NoScope => self.no_scope,
        }
    }

    /// 切换指定视觉 mod；开启时自动关闭其冲突项。
    pub fn toggle(mut self, kind: VisualModKind) -> Self {
        match kind {
            VisualModKind::Hidden => {
                self.hidden = !self.hidden;
                if self.hidden {
                    self.traceable = false;
                }
            }
            VisualModKind::Traceable => {
                self.traceable = !self.traceable;
                if self.traceable {
                    self.hidden = false;
                }
            }
            VisualModKind::Flashlight => {
                self.flashlight = !self.flashlight;
                if self.flashlight {
                    self.blinds = false;
                }
            }
            VisualModKind::Blinds => {
                self.blinds = !self.blinds;
                if self.blinds {
                    self.flashlight = false;
                }
            }
            VisualModKind::NoScope => {
                self.no_scope = !self.no_scope;
            }
        }
        self.normalize()
    }

    /// 合并全局强制视觉 Mods 与曲目自身的 mod 位（HD / TC / FL / BL / NS）。
    /// 全局强制开启的视觉 mod 优先于与其冲突的曲目 mod。
    pub fn resolve_with_track(self, track_mods: u32) -> Self {
        let forced = self.normalize();
        let track_hd = track_mods & Self::MOD_HD != 0;
        let track_tc = track_mods & Self::MOD_TC != 0 && !track_hd;
        let track_fl = track_mods & Self::MOD_FL != 0;
        let track_bl = track_mods & Self::MOD_BL != 0 && !track_fl;
        let track_ns = track_mods & Self::MOD_NS != 0;
        VisualMods {
            hidden: forced.hidden || (track_hd && !forced.traceable),
            traceable: forced.traceable || (track_tc && !forced.hidden),
            flashlight: forced.flashlight || (track_fl && !forced.blinds),
            blinds: forced.blinds || (track_bl && !forced.flashlight),
            no_scope: forced.no_scope || track_ns,
        }
    }
}

/// 规范化 osu! legacy mod 位及 Aria 视觉扩展位，清除互斥组合：
/// - `HR (1<<4)` 与 `EZ (1<<1)` 互斥（保留 HR）
/// - `NC (1<<9)` / `DT (1<<6)` / `HT (1<<8)` 三选一（优先 NC，其次 DT）
/// - `HD (1<<3)` 与 `TC (1<<25)` 互斥（保留 HD）
/// - `FL (1<<10)` 与 `BL (1<<26)` 互斥（保留 FL）
pub fn normalize_legacy_mods(mut bits: u32) -> u32 {
    const EZ: u32 = 1 << 1;
    const HR: u32 = 1 << 4;
    const DT: u32 = 1 << 6;
    const HT: u32 = 1 << 8;
    const NC: u32 = 1 << 9;
    if bits & HR != 0 {
        bits &= !EZ;
    }
    if bits & NC != 0 {
        bits &= !(DT | HT);
    } else if bits & DT != 0 {
        bits &= !HT;
    }
    if bits & VisualMods::MOD_HD != 0 {
        bits &= !VisualMods::MOD_TC;
    }
    if bits & VisualMods::MOD_FL != 0 {
        bits &= !VisualMods::MOD_BL;
    }
    bits
}

/// 单个谱面集(歌曲)的个性设置。None = 跟随全局;`enabled = false` 时整体
/// 跟随全局(保留已填值,方便再次开启)。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SetOverride {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub storyboard: Option<bool>,
    #[serde(default)]
    pub audio_offset_ms: Option<f32>,
    #[serde(default)]
    pub bg_opacity: Option<f32>,
    #[serde(default)]
    pub hitsound: Option<bool>,
    #[serde(default)]
    pub beatmap_hitsounds: Option<bool>,
    /// 隐藏游玩画面(只留背景与故事板)。None = 跟随全局。
    #[serde(default)]
    pub gameplay_hidden: Option<bool>,
    /// 是否自动优化回放打击与轨迹。None = 跟随全局。
    #[serde(default)]
    pub replay_auto_fix: Option<bool>,
    /// 谱面集级指定回放路径（未按难度指定时的回退）。
    #[serde(default)]
    pub replay_path: Option<String>,
    /// 按难度 `sha2` 指定的回放路径。
    #[serde(default)]
    pub replay_by_diff: HashMap<String, String>,
}

impl SetOverride {
    /// 获取某难度实际生效的指定回放路径（未开启个性设置时返回 None）。
    pub fn replay_for(&self, sha2: &str) -> Option<&str> {
        if !self.enabled {
            return None;
        }
        if !sha2.is_empty() {
            if let Some(p) = self.replay_by_diff.get(sha2).map(|s| s.trim()).filter(|s| !s.is_empty()) {
                return Some(p);
            }
        }
        self.replay_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    /// 设置或清除某难度的指定回放路径。
    pub fn set_replay_for(&mut self, sha2: Option<&str>, path: Option<String>) {
        let cleaned = path.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        if let Some(key) = sha2.filter(|s| !s.is_empty()) {
            match cleaned {
                Some(p) => {
                    self.replay_by_diff.insert(key.to_string(), p);
                }
                None => {
                    let had = self.replay_by_diff.remove(key).is_some();
                    if !had {
                        self.replay_path = None;
                    }
                }
            }
        } else {
            self.replay_path = cleaned;
        }
    }
}

/// 解析回放候选列表，严格遵循回退链：
/// 指定回放（存在则优先） -> 其他本地回放（去重） -> 空列表（Autoplay）。
pub fn resolve_replay_candidates(
    pinned: Option<&str>,
    global_play_replay: bool,
    local_candidates: &[String],
) -> Vec<String> {
    if let Some(raw) = pinned.map(str::trim).filter(|s| !s.is_empty()) {
        let mut out = Vec::new();
        if std::path::Path::new(raw).is_file() {
            out.push(raw.to_string());
        }
        for c in local_candidates {
            if out.len() >= 6 {
                break;
            }
            if c == raw || out.iter().any(|x| x == c) {
                continue;
            }
            out.push(c.clone());
        }
        return out;
    }
    if global_play_replay {
        return local_candidates.iter().take(5).cloned().collect();
    }
    Vec::new()
}

/// 某谱面集实际生效的播放参数(个性设置覆盖后的结果)。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EffectiveMedia {
    pub storyboard: bool,
    pub beatmap_hitsounds: bool,
    pub bg_opacity: f32,
    pub audio_offset_ms: f32,
    /// 已按打击音效开关折算(关 = 0)。
    pub hits_volume: f32,
    /// 隐藏游玩画面:只渲染背景与故事板。
    pub gameplay_hidden: bool,
    /// 自动优化回放打击与轨迹。
    pub replay_auto_fix: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    pub path: Option<String>,
    pub diff: Option<String>,
    pub fail: bool,
    pub speed: f32,
    #[serde(default)]
    pub loop_playback: bool,
    pub autostart: bool,
    /// 启动后自动播放上次的曲目(默认开)。
    #[serde(default = "default_true")]
    pub play_on_start: bool,
    /// 曲库源:"lazer" / "stable"。
    #[serde(default = "default_source")]
    pub source: String,
    /// 手动指定的 osu!lazer 数据目录(基础目录;None = 自动检测)。
    #[serde(default)]
    pub lazer_dir: Option<String>,
    /// 手动指定的 osu!stable 安装目录(None = 自动检测)。
    #[serde(default)]
    pub stable_dir: Option<String>,
    /// 曲库播放模式(单曲循环/顺序/随机/不重复随机)。
    #[serde(default)]
    pub play_mode: PlayMode,
    /// 按 osu!lazer 预览点起播(`WorkingBeatmap.PrepareTrackForPreview`:
    /// 使用 `[General] PreviewTime`,缺省或超长回落 40% 位置并提前 30ms)。默认关。
    #[serde(default)]
    pub start_from_preview: bool,
    /// 优先播放本地玩家回放（存在可用 `.osr` 时替代 Autoplay；默认开）。
    #[serde(default = "default_true")]
    pub play_replay: bool,
    /// 自动优化回放打击时间至最佳（0ms）并修复 Miss 轨迹（默认开）。
    #[serde(default = "default_true")]
    pub replay_auto_fix: bool,
    /// 播放玩家回放时是否遵循回放自身的 Mods（默认开；关闭时强制按目标 Mods 播放，曲目为 NM 时也将 DT 等回放剥离为 NM，HR 切换自动翻转轨迹）。
    #[serde(default = "default_true")]
    pub replay_follow_mods: bool,
    /// 顺序/随机播放的来源收藏夹(None = 全部谱面)。
    #[serde(default)]
    pub collection: Option<String>,
    #[serde(default = "default_volume")]
    pub volume: f32,
    /// 打击音效开关(默认开)与其音量(无独立 UI,由总音量统一调)。
    #[serde(default = "default_hitsound")]
    pub hitsound: bool,
    /// 谱面自带音效(lazer "Beatmap hitsounds",默认开):谱面集内的
    /// 采样文件(normal-hitnormal.wav / soft-hitclap2.ogg / 显式文件名
    /// 采样)按槽位优先于皮肤。加载期生效。
    #[serde(default = "default_on")]
    pub beatmap_hitsounds: bool,
    #[serde(default = "default_hits_volume")]
    pub hits_volume: f32,
    /// 总音量(0.0–1.0):主增益,同时作用于音乐与打击音效。
    #[serde(default = "default_master")]
    pub master_volume: f32,
    /// BGM 淡入淡出(换曲淡出旧曲、起播淡入;只作用于 BGM,默认开)。
    #[serde(default = "default_true")]
    pub fade_audio: bool,
    /// 指定输出设备(cpal 设备 id;None = 跟随系统默认,热拔插自动跟随)。
    #[serde(default)]
    pub audio_device: Option<String>,
    /// 音效偏移(ms):正值 = 音效提前,负值 = 延后(相对 BGM;实时生效)。
    #[serde(default)]
    pub audio_offset_ms: f32,
    /// HUD(计分板/连击/血条/按键提示),壁纸默认关。
    #[serde(default)]
    pub hud: bool,
    /// PP 计数器显示(HUD 开启时的子项;PP 时间线随 HUD 在加载期计算)。
    /// 默认关,与 HUD/UR 同一套壁纸缺省。
    #[serde(default)]
    pub pp: bool,
    /// BPM 计数器显示(HUD 开启时的子项,默认开,零额外计算开销)。
    #[serde(default = "default_true")]
    pub bpm: bool,
    /// Argon Pro 判定计数显示(300 / 100 / 50 / Miss,HUD 开启时的子项,默认开)。
    #[serde(default = "default_true")]
    pub judgement_counter: bool,
    /// Argon Pro 底部歌曲进度条显示(HUD 开启时的子项,默认开)。
    #[serde(default = "default_true")]
    pub song_progress: bool,
    /// Argon Pro 左上难度波形进度图(含 Miss/SB 标注,HUD 开启时的子项,默认开)。
    #[serde(default = "default_true")]
    pub strain_graph: bool,
    /// 休息段倒计时与进度遮罩(HUD 开启时的子项,默认开)。
    #[serde(default = "default_true")]
    pub break_overlay: bool,
    /// 按键瀑布流(lazer `FlowKeyCounterDisplay`,HUD 开启时的子项,默认关)。
    #[serde(default)]
    pub key_flow: bool,
    /// 减少打击动画(lazer "hit animations" 关闭态,#38371):判定命中的
    /// 圆圈 60ms 整体淡出替代弹出动画。默认关 = 完整动画。
    #[serde(default)]
    pub reduce_anim: bool,
    /// Kiai 节拍闪烁(Legacy `LegacyKiaiFlashingDrawable` 与 Argon Pro `KiaiFlash`):
    /// 故意默认关(避免常驻桌面视觉干扰;需在设置中手动开启)。
    #[serde(default)]
    pub kiai_flash: bool,
    /// 在播放条进度条上显示 Kiai 高潮段落(默认开,可选择关闭)。
    #[serde(default = "default_true")]
    pub show_kiai_bar: bool,
    /// 休息段背景变亮(lazer "Lighten during breaks"):break 期间
    /// 背景图暗度亮起 0.3,进出以 800ms 淡变;前奏与曲末同算 break。
    /// 壁纸特设默认关 —— 刻意与上游/lazer 默认(开)不同,壁纸常驻
    /// 桌面不希望亮度随 break 呼吸;上游 CLI 保持 lazer 同款默认开。
    #[serde(default)]
    pub break_lighten: bool,
    /// 光标渲染开关(默认开;关 = 光标与拖尾都不画)。
    #[serde(default = "default_true")]
    pub cursor: bool,
    /// 光标大小倍率(0.1–2.0,同上游 --cursor-size;光标与拖尾同步缩放)。
    #[serde(default = "default_cursor_size")]
    pub cursor_size: f32,
    /// 滑条渐入(lazer Snaking in sliders,默认开)。
    #[serde(default = "default_true")]
    pub snaking_in: bool,
    /// 滑条渐出(lazer Snaking out sliders,默认开)。
    #[serde(default = "default_true")]
    pub snaking_out: bool,
    /// 光标轨迹(lazer Cursor trail,默认开)。关 = 只留光标。
    #[serde(default = "default_true")]
    pub cursor_trail: bool,
    /// 光标波纹(lazer Cursor ripples,默认关)。按下时扩出一圈。
    #[serde(default)]
    pub cursor_ripples: bool,
    /// 隐藏游玩画面模式:只渲染背景 + storyboard(隐藏 note/光标等;音频照常)。
    pub gameplay_hidden: bool,
    /// 渲染模式:"always"(始终渲染,默认)/ "autopause"(全屏/最大化遮挡时
    /// 不渲染画面)/ "off"(播放器模式:不渲染,只播音乐 + 音效)。
    #[serde(default = "default_render_mode")]
    pub render_mode: String,
    /// 手动指定的 ffmpeg 完整路径(视频层解码;None = PATH 查找)。
    #[serde(default)]
    pub ffmpeg: Option<String>,
    /// 手动指定的 ffprobe 完整路径(视频探测 + BGM 时长;None = PATH 查找)。
    #[serde(default)]
    pub ffprobe: Option<String>,
    /// 可选本地商业 Torus 字体目录(不随仓库分发);None = 内置 Exo 2。
    #[serde(default)]
    pub torus_dir: Option<String>,
    /// 背景亮度(0.0–1.0;谱面背景图与 storyboard 的混合基准)。
    #[serde(default = "default_bg_opacity")]
    pub bg_opacity: f32,
    /// 全局强制开启的纯视觉 Mods（HD / TC / FL / BL / NS；平铺保留旧版 `hidden` / `flashlight` JSON 键）。
    #[serde(flatten)]
    pub visual_mods: VisualMods,
    /// storyboard 渲染开关(关 = 完全跳过解析与渲染,巨型 SB 可省数秒加载;
    /// 视频随之一并关闭——lazer ShowStoryboard 同款单开关)。
    #[serde(default = "default_on")]
    pub storyboard: bool,
    /// storyboard 视频解码硬件加速(`auto` / `off` / `vaapi` / `d3d11va` / `videotoolbox` / `cuda`)。
    /// 默认 `auto`：按平台自动选择，失败自动回退 CPU 解码。
    #[serde(default = "default_video_hwaccel")]
    pub video_hwaccel: String,
    /// 皮肤目录(lazer 已安装皮肤挂载 / stable Skins/ 下目录);None = 内置 Argon。
    #[serde(default)]
    pub skin: Option<String>,
    /// 强制使用皮肤的 combo 颜色(覆盖谱面自带 [Colours];lazer
    /// "Beatmap skins" 关闭时的行为)。加载期生效。
    #[serde(default)]
    pub force_skin_colours: bool,
    /// 超分模式(off / fsr / anime4k):视频帧实时生效,BG 载入期放大。
    #[serde(default = "default_upscale")]
    pub upscale: String,
    /// Anime4K 质量档(s/m/l/vl/ul,缺省 m;仅 Anime4K 滤镜生效)。
    #[serde(default = "default_upscale_quality")]
    pub upscale_quality: String,
    /// 壁纸渲染目标显示器(设备名如 `\.\DISPLAY2`;None = 主屏)。
    /// 更改后重载当前曲目生效。
    #[serde(default)]
    pub monitor: Option<String>,
    /// 调试窗口模式(默认关):不挂桌面层,用常规带边框窗口播放,
    /// 排障用。桌面挂接彻底失败时也会自动退回此模式(仅当次会话)。
    /// --preview 启动参数与之等效且优先。
    #[serde(default)]
    pub debug_window: bool,
    /// 帧率上限(0 = 跟随屏幕刷新率;30/60/120/240/360)。
    #[serde(default)]
    pub fps: u32,
    /// 点播难度目标星数(None = 播最难;Some(x) = 播最接近 x 星的难度)。
    #[serde(default)]
    pub target_star: Option<f64>,
    /// 自动选难度/加入列表时优先选用有本地回放的难度（附加项，跟随最难/最容易/最接近星级策略）。
    #[serde(default = "default_true")]
    pub prefer_replay_diff: bool,
    /// 最近一次使用的「自定义星级」目标值:全局记住,所有"自定义星级"
    /// 入口都读它(缺字段时回退 target_star / quick_star / 5.0)。
    #[serde(default)]
    pub custom_star: Option<f64>,
    /// 曲库全局星级下限(0 = 不过滤;例如 6 = 只显示含 6★+ 谱面的谱面集)。
    #[serde(default)]
    pub star_min: f64,
    /// 曲库全局星级上限(0 = 不设上限,与 star_min 组成区间过滤)。
    /// 用 Option 区分"老存档没有这个字段"(None)和"明确设成不过滤"(Some(0))。
    #[serde(default)]
    pub star_max: Option<f64>,
    /// 曲库"只看带 storyboard/视频"筛选(默认关 = 不过滤)。
    #[serde(default)]
    pub sb_only: bool,
    /// 上次曲库播放的谱面集/难度(启动恢复优先于手动 path)。
    #[serde(default)]
    pub lazer_set: Option<String>,
    #[serde(default)]
    pub lazer_sha2: Option<String>,
    /// 上次播放难度的显示名:曲库还没加载完的那几秒,播放条用它而不是 sha2。
    #[serde(default)]
    pub lazer_diff: Option<String>,
    /// 界面主题:"dark"(默认)/ "light"。
    #[serde(default = "default_theme")]
    pub theme_mode: String,
    /// 强调色:blue(默认)/ purple / green / pink / orange。
    #[serde(default = "default_accent")]
    pub accent: String,
    /// 界面语言:`zh-CN`(简体中文)或 `en`(English)。
    /// 缺字段时按系统语言;安装包写入的 `install-language` 在下次启动时覆盖一次。
    #[serde(default = "default_language")]
    pub language: String,
    /// 关闭主窗口的行为:None = 每次询问;"min" = 最小化到任务栏;
    /// "tray" = 收到托盘;"exit" = 退出程序。
    #[serde(default)]
    pub close_action: Option<String>,
    /// 主窗口上次的尺寸(逻辑像素;None = 用默认 1180×720)。
    /// 只在窗口没最大化时记录 —— 最大化时那是屏幕尺寸,不是用户选的窗口大小;
    /// 启动时按它恢复,设置页「重置窗口大小」会把它改回默认尺寸。
    #[serde(default)]
    pub window_w: Option<f32>,
    #[serde(default)]
    pub window_h: Option<f32>,
    /// 日志记录开关:开 = 本进程与壁纸子进程的运行日志写入数据目录
    /// log/aria.log(设置界面可导出);关 = 仅 stderr。
    #[serde(default)]
    pub log_enabled: bool,
    /// 双击曲库谱面行改为加入播放列表(默认关 = 双击立即播放)。纯 UI 行为。
    #[serde(default)]
    pub dblclick_add: bool,
    /// 默认导入选项(默认开):单击曲库封面直接快速导入播放列表,
    /// 不弹对话框;右键/批量按钮仍走完整对话框。
    #[serde(default = "default_true")]
    pub quick_add: bool,
    /// 快速导入应用的默认 mods(osu! legacy 位,0 = 无)。
    #[serde(default)]
    pub quick_mods: u32,
    /// 快速加入的默认难度策略:hardest / easiest / custom。
    #[serde(default = "default_quick_policy")]
    pub quick_policy: String,
    /// 自定义策略下的目标星级。
    #[serde(default)]
    pub quick_star: Option<f32>,
    /// 曲名 / 作者优先显示 Unicode 原名(默认开;关 = 罗马音 / 英文)。
    #[serde(default = "default_true")]
    pub display_unicode: bool,
    /// 全局快捷键总开关(默认关:不开机注册任何热键)。
    #[serde(default)]
    pub hotkeys_enabled: bool,
    /// 上一首组合键(如 `Ctrl+Alt+Left`;None/空 = 不绑定,默认留空)。
    #[serde(default)]
    pub hotkey_prev: Option<String>,
    /// 播放/暂停组合键(默认留空)。
    #[serde(default)]
    pub hotkey_toggle: Option<String>,
    /// 下一首组合键(默认留空)。
    #[serde(default)]
    pub hotkey_next: Option<String>,
    /// 快速删除组合键:删除正在播放的播放列表曲目并切歌(默认留空)。
    #[serde(default)]
    pub hotkey_quick_delete: Option<String>,
    /// 谱面集个性设置(set_id → override);只包含用户改过的集。
    #[serde(default)]
    pub set_overrides: HashMap<String, SetOverride>,
    /// 播放列表持久化(用户手动增删的队列 + 当前位置)。
    #[serde(default)]
    pub playlist: Vec<SavedTrack>,
    #[serde(default)]
    pub playlist_pos: usize,
}

/// 播放列表里的一首曲目(谱面集;难度 None = 播放时按目标星级解析)。
/// title/artist/length_ms 为显示快照:播放列表启动秒显,不等曲库解析。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedTrack {
    pub set_id: String,
    #[serde(default)]
    pub sha2: Option<String>,
    /// osu! legacy mod 位(0 = 无;加入播放列表时选定)。
    #[serde(default)]
    pub mods: u32,
    #[serde(default)]
    pub title: String,
    /// 原名标题的另一种写法(osu! 的 romaji / unicode 两套名字都存,显示时按开关挑)
    #[serde(default)]
    pub title_u: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub artist_u: String,
    #[serde(default)]
    pub length_ms: f64,
}

fn default_source() -> String {
    "lazer".to_string()
}

fn default_volume() -> f32 {
    0.6
}

fn default_hitsound() -> bool {
    true
}

fn default_theme() -> String {
    "dark".into()
}

fn default_accent() -> String {
    "blue".into()
}

fn default_language() -> String {
    crate::i18n::system_language_code().to_string()
}

/// 默认始终渲染(与设置页「渲染模式」默认项「始终渲染」一致;
/// 新装/缺字段都不会退到 autopause)。
fn default_render_mode() -> String {
    "always".to_string()
}

fn default_bg_opacity() -> f32 {
    0.7
}

fn default_on() -> bool {
    true
}

fn default_video_hwaccel() -> String {
    "auto".into()
}

fn default_upscale() -> String {
    "off".into()
}

fn default_upscale_quality() -> String {
    "m".into()
}

fn default_hits_volume() -> f32 {
    0.6
}

fn default_quick_policy() -> String {
    "hardest".to_string()
}

fn default_true() -> bool {
    true
}

fn default_cursor_size() -> f32 {
    1.0
}

fn default_master() -> f32 {
    0.6
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            path: None,
            diff: None,
            fail: false,
            speed: 1.0,
            loop_playback: false,
            autostart: false,
        play_on_start: true,
            source: default_source(),
            lazer_dir: None,
            stable_dir: None,
            play_mode: PlayMode::ListOrder,
            start_from_preview: false,
            play_replay: true,
            replay_auto_fix: true,
            replay_follow_mods: true,
            collection: None,
            volume: default_volume(),
            hitsound: default_hitsound(),
            beatmap_hitsounds: default_on(),
            hits_volume: default_hits_volume(),
            master_volume: default_master(),
            fade_audio: true,
            audio_device: None,
            audio_offset_ms: 0.0,
            hud: false,
            pp: false,
            bpm: true,
            judgement_counter: true,
            song_progress: true,
            strain_graph: true,
            break_overlay: true,
            key_flow: false,
            reduce_anim: false,
            kiai_flash: false,
            show_kiai_bar: true,
            break_lighten: false,
            cursor: true,
            cursor_size: default_cursor_size(),
            snaking_in: true,
            snaking_out: true,
            cursor_trail: true,
            cursor_ripples: false,
            gameplay_hidden: false,
            render_mode: default_render_mode(),
            ffmpeg: None,
            ffprobe: None,
            torus_dir: None,
            bg_opacity: default_bg_opacity(),
            visual_mods: VisualMods::default(),
            storyboard: default_on(),
            video_hwaccel: default_video_hwaccel(),
            skin: None,
            force_skin_colours: false,
            upscale: default_upscale(),
            upscale_quality: default_upscale_quality(),
            monitor: None,
            debug_window: false,
            fps: 0,
            target_star: None,
            prefer_replay_diff: true,
            custom_star: None,
            star_min: 0.0,
            star_max: Some(0.0),
            sb_only: false,
            lazer_set: None,
            lazer_sha2: None,
            lazer_diff: None,
            theme_mode: default_theme(),
            accent: default_accent(),
            language: default_language(),
            close_action: None,
            window_w: None,
            window_h: None,
            log_enabled: false,
            dblclick_add: false,
            quick_add: true,
            quick_mods: 0,
            quick_policy: default_quick_policy(),
            quick_star: None,
            display_unicode: true,
            hotkeys_enabled: false,
            hotkey_prev: None,
            hotkey_toggle: None,
            hotkey_next: None,
            hotkey_quick_delete: None,
            set_overrides: HashMap::new(),
            playlist: Vec::new(),
            playlist_pos: 0,
        }
    }
}

impl Settings {
    /// 全局「自定义星级」:最近一次设置优先,其次旧字段,最后 5.0;
    /// 统一钳到 0.5–12.0。
    pub fn custom_star_value(&self) -> f64 {
        self.custom_star
            .or_else(|| self.target_star.filter(|t| *t > 0.0))
            .or_else(|| self.quick_star.map(f64::from))
            .unwrap_or(5.0)
            .clamp(0.5, 12.0)
    }

    /// 某谱面集实际生效的播放参数:个性设置开启时逐项覆盖全局,
    /// 未填(None)的项继续跟随全局。数值统一钳位,避免坏存档。
    pub fn effective_for(&self, set_id: &str) -> EffectiveMedia {
        let over = self.set_overrides.get(set_id).filter(|o| o.enabled);
        let storyboard = over.and_then(|o| o.storyboard).unwrap_or(self.storyboard);
        let beatmap_hitsounds = over
            .and_then(|o| o.beatmap_hitsounds)
            .unwrap_or(self.beatmap_hitsounds);
        let hitsound = over.and_then(|o| o.hitsound).unwrap_or(self.hitsound);
        let bg_opacity = over.and_then(|o| o.bg_opacity).unwrap_or(self.bg_opacity);
        let audio_offset_ms = over
            .and_then(|o| o.audio_offset_ms)
            .unwrap_or(self.audio_offset_ms);
        let gameplay_hidden = over
            .and_then(|o| o.gameplay_hidden)
            .unwrap_or(self.gameplay_hidden);
        let replay_auto_fix = over
            .and_then(|o| o.replay_auto_fix)
            .unwrap_or(self.replay_auto_fix);
        EffectiveMedia {
            storyboard,
            beatmap_hitsounds,
            bg_opacity: bg_opacity.clamp(0.0, 1.0),
            audio_offset_ms: audio_offset_ms.clamp(-1000.0, 1000.0),
            gameplay_hidden,
            replay_auto_fix,
            hits_volume: if hitsound {
                self.hits_volume.clamp(0.0, 1.0)
            } else {
                0.0
            },
        }
    }
}

/// 从指定数据目录读设置(非 Tauri 前端用,如 GPUI)。
pub fn load_from(dir: &std::path::Path) -> Settings {
    let file = dir.join("settings.json");
    let mut s: Settings = std::fs::read_to_string(file)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    #[cfg(windows)]
    let render_mode_ok = matches!(
        s.render_mode.as_str(),
        "always" | "autopause" | "fs_pause" | "fs_sleep" | "off"
    );
    #[cfg(not(windows))]
    let render_mode_ok = matches!(s.render_mode.as_str(), "always" | "off");
    if !render_mode_ok {
        s.render_mode = default_render_mode();
    }
    if !matches!(
        s.video_hwaccel.as_str(),
        "auto" | "off" | "vaapi" | "d3d11va" | "videotoolbox" | "cuda"
    ) {
        s.video_hwaccel = default_video_hwaccel();
    }
    s.visual_mods = s.visual_mods.normalize();
    s.quick_mods = normalize_legacy_mods(s.quick_mods);
    for t in &mut s.playlist {
        t.mods = normalize_legacy_mods(t.mods);
    }
    // 旧存档没有 star_max 字段(旧版只有下限过滤,新界面也从未持久化过
    // 区间):一次性清成"不过滤",避免升级后被残留的星级下限一直过滤;
    // 之后用户在星级过滤里设置的区间会正常保存。
    if s.star_max.is_none() {
        s.star_min = 0.0;
        s.star_max = Some(0.0);
    }
    // 旧存档还没有自定义星级字段:从旧的目标星级 / 快速加入星级补一次,
    // 之后用户在任意入口设置的自定义星级都会记到这里。
    if s.custom_star.is_none() {
        s.custom_star = s
            .target_star
            .filter(|t| *t > 0.0)
            .or_else(|| s.quick_star.map(f64::from));
    }
    // 安装包选定的语言优先于已保存的值(用过一次就删掉标记文件)。
    // 没有标记、存档里也没有合法语言时,跟系统界面语言。
    if let Some(code) = crate::i18n::take_install_file(dir) {
        s.language = code.to_string();
        save_to(dir, &s);
    } else if let Some(code) = crate::i18n::canonical_language(&s.language) {
        s.language = code.to_string();
    } else {
        s.language = crate::i18n::system_language_code().to_string();
    }
    s
}

/// 写入指定数据目录(非 Tauri 前端用)。
pub fn save_to(dir: &std::path::Path, s: &Settings) {
    let _ = std::fs::create_dir_all(dir);
    if let Ok(json) = serde_json::to_string_pretty(s) {
        let _ = std::fs::write(dir.join("settings.json"), json);
    }
}

#[cfg(windows)]
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg(windows)]
const RUN_VALUE: &str = "Aria";

/// Linux 开机自启走 XDG autostart(`~/.config/autostart/*.desktop`),
/// 与桌面环境无关(GNOME/KDE 都认)。
#[cfg(not(windows))]
fn autostart_path() -> Option<std::path::PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".config")))?;
    Some(base.join("autostart").join("com.ohdmire.aria.desktop"))
}

#[cfg(not(windows))]
pub fn set_autostart(on: bool) -> Result<(), String> {
    let path = autostart_path().ok_or("无法定位 ~/.config")?;
    if on {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let body = format!(
            "[Desktop Entry]\nType=Application\nName=Aria\nComment=osu! storyboard wallpaper\nExec=\"{}\" --hidden\nTerminal=false\nX-GNOME-Autostart-enabled=true\n",
            exe.display()
        );
        std::fs::write(&path, body).map_err(|e| e.to_string())?;
    } else if let Some(p) = autostart_path() {
        let _ = std::fs::remove_file(p);
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn autostart_enabled() -> bool {
    autostart_path().is_some_and(|p| p.is_file())
}

#[cfg(windows)]
pub fn set_autostart(on: bool) -> Result<(), String> {
    use winreg::enums::{HKEY_CURRENT_USER, KEY_SET_VALUE};
    use winreg::RegKey;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    if on {
        let (key, _) = hkcu.create_subkey(RUN_KEY).map_err(|e| e.to_string())?;
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        key.set_value(RUN_VALUE, &format!("\"{}\" --hidden", exe.display()))
            .map_err(|e| e.to_string())?;
    } else if let Ok(key) = hkcu.open_subkey_with_flags(RUN_KEY, KEY_SET_VALUE) {
        let _ = key.delete_value(RUN_VALUE);
    }
    Ok(())
}

#[cfg(windows)]
pub fn autostart_enabled() -> bool {
    use winreg::enums::{HKEY_CURRENT_USER, KEY_QUERY_VALUE};
    use winreg::RegKey;
    let key = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags(RUN_KEY, KEY_QUERY_VALUE);
    match key {
        Ok(k) => k.get_value::<String, _>(RUN_VALUE).is_ok(),
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 谱面音效默认开。settings.json 缺该字段时同样回落默认开。
    #[test]
    fn beatmap_hitsounds_defaults_on() {
        assert!(Settings::default().beatmap_hitsounds, "默认必须开启谱面音效");
        let legacy = serde_json::from_str::<Settings>(
            "{\"path\":null,\"diff\":null,\"fail\":false,\"speed\":1.0,\"autostart\":false,\"gameplay_hidden\":false}",
        )
        .unwrap();
        assert!(legacy.beatmap_hitsounds, "缺字段应回落默认开");
        // 关闭后持久化为 false,重载读回仍为关
        let mut off = Settings::default();
        off.beatmap_hitsounds = false;
        let json = serde_json::to_string(&off).unwrap();
        let reread: Settings = serde_json::from_str(&json).unwrap();
        assert!(!reread.beatmap_hitsounds, "显式关闭必须被持久化");
    }

    /// 休息段背景变亮壁纸特设默认关(刻意与上游/lazer 的默认开不同)。
    /// settings.json 缺该字段时同样回落默认关。
    #[test]
    fn break_lighten_defaults_off() {
        assert!(!Settings::default().break_lighten, "壁纸特设:默认关");
        let legacy = serde_json::from_str::<Settings>(
            "{\"path\":null,\"diff\":null,\"fail\":false,\"speed\":1.0,\"autostart\":false,\"gameplay_hidden\":false}",
        )
        .unwrap();
        assert!(!legacy.break_lighten, "缺字段应回落默认关");
    }

    #[test]
    fn fl_and_kiai_flash_default_off() {
        let d = Settings::default();
        assert!(!d.visual_mods.flashlight, "FL 视觉开关默认关");
        assert!(!d.kiai_flash, "Legacy Kiai 节拍闪烁刻意默认关");
        let legacy = serde_json::from_str::<Settings>(
            "{\"path\":null,\"diff\":null,\"fail\":false,\"speed\":1.0,\"autostart\":false,\"gameplay_hidden\":false}",
        )
        .unwrap();
        assert!(!legacy.visual_mods.flashlight, "缺字段 FL 应回落默认关");
        assert!(!legacy.kiai_flash, "缺字段 kiai_flash 应回落默认关");
        assert!(d.show_kiai_bar, "进度条 Kiai 段落标记默认开");
        assert!(legacy.show_kiai_bar, "缺字段 show_kiai_bar 应回落默认开");
        assert!(!d.start_from_preview, "从预览点起播默认关");
        assert!(!legacy.start_from_preview, "缺字段 start_from_preview 应回落默认关");
    }

    #[test]
    fn replay_options_default_on_and_compat() {
        let d = Settings::default();
        assert!(d.play_replay, "优先播放玩家回放默认开");
        assert!(d.replay_auto_fix, "自动优化回放打击与轨迹默认开");
        assert!(d.replay_follow_mods, "遵循回放 Mods 默认开");
        let legacy = serde_json::from_str::<Settings>(
            "{\"path\":null,\"diff\":null,\"fail\":false,\"speed\":1.0,\"autostart\":false,\"gameplay_hidden\":false}",
        )
        .unwrap();
        assert!(legacy.play_replay, "缺字段 play_replay 应回落默认开");
        assert!(legacy.replay_auto_fix, "缺字段 replay_auto_fix 应回落默认开");
        assert!(legacy.replay_follow_mods, "缺字段 replay_follow_mods 应回落默认开");
        let mut off = d;
        off.play_replay = false;
        off.replay_auto_fix = false;
        off.replay_follow_mods = false;
        let json = serde_json::to_string(&off).unwrap();
        let reread: Settings = serde_json::from_str(&json).unwrap();
        assert!(!reread.play_replay);
        assert!(!reread.replay_auto_fix);
        assert!(!reread.replay_follow_mods);
    }

    #[test]
    fn set_override_replay_pinned_and_fallback_chain() {
        let dir = std::env::temp_dir().join(format!("aria-replay-ov-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pinned_file = dir.join("pinned.osr");
        std::fs::write(&pinned_file, b"ok").unwrap();
        let pinned_str = pinned_file.to_string_lossy().into_owned();
        let missing_str = dir.join("deleted.osr").to_string_lossy().into_owned();
        let alt1 = "alt1.osr".to_string();
        let alt2 = "alt2.osr".to_string();
        let locals = vec![pinned_str.clone(), alt1.clone(), alt2.clone()];

        // 1. 指定回放存在 -> 排首位，后跟去重后的其他本地回放
        let got = resolve_replay_candidates(Some(&pinned_str), false, &locals);
        assert_eq!(got, vec![pinned_str.clone(), alt1.clone(), alt2.clone()]);

        // 2. 指定回放已删除 -> 自动跳过并回退到其他本地回放（即使全局回放关闭）
        let got = resolve_replay_candidates(Some(&missing_str), false, &[alt1.clone(), alt2.clone()]);
        assert_eq!(got, vec![alt1.clone(), alt2.clone()]);

        // 3. 指定回放已删除且无其他本地回放 -> 空列表（回退 Autoplay）
        let got = resolve_replay_candidates(Some(&missing_str), true, &[]);
        assert!(got.is_empty());

        // 4. 未指定回放时跟随全局开关
        assert_eq!(resolve_replay_candidates(None, true, &locals).len(), 3);
        assert!(resolve_replay_candidates(None, false, &locals).is_empty());

        // 5. 旧存档缺 replay_path / replay_by_diff 正常反序列化
        let legacy: SetOverride = serde_json::from_str("{\"enabled\":true}").unwrap();
        assert!(legacy.replay_for("abc").is_none());

        // 6. SetOverride 按难度读写与清除
        let mut ov = SetOverride { enabled: true, ..Default::default() };
        ov.set_replay_for(Some("diff_a"), Some(pinned_str.clone()));
        assert_eq!(ov.replay_for("diff_a"), Some(pinned_str.as_str()));
        assert_eq!(ov.replay_for("diff_b"), None);
        ov.set_replay_for(Some("diff_a"), None);
        assert_eq!(ov.replay_for("diff_a"), None);
        // 有谱面集级回退时，清除未单独设置的难度也会清除回退
        ov.set_replay_for(None, Some(alt1.clone()));
        assert_eq!(ov.replay_for("diff_b"), Some(alt1.as_str()));
        ov.set_replay_for(Some("diff_b"), None);
        assert_eq!(ov.replay_for("diff_b"), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn visual_mods_toggle_and_conflict_rules() {
        let vm = VisualMods::default();
        let vm = vm.toggle(VisualModKind::Hidden);
        assert!(vm.hidden && !vm.traceable);

        // HD ↔ TC 互斥：开 TC 自动关 HD
        let vm = vm.toggle(VisualModKind::Traceable);
        assert!(!vm.hidden && vm.traceable);

        // 反之开 HD 自动关 TC
        let vm = vm.toggle(VisualModKind::Hidden);
        assert!(vm.hidden && !vm.traceable);

        // FL ↔ BL 互斥：开 BL 自动关 FL
        let vm = vm.toggle(VisualModKind::Flashlight);
        assert!(vm.hidden && vm.flashlight && !vm.blinds);
        let vm = vm.toggle(VisualModKind::Blinds);
        assert!(vm.hidden && !vm.flashlight && vm.blinds);
        let vm = vm.toggle(VisualModKind::Flashlight);
        assert!(vm.hidden && vm.flashlight && !vm.blinds);

        // NS 与其他视觉 mod 均可共存
        let vm = vm.toggle(VisualModKind::NoScope);
        assert!(vm.hidden && vm.flashlight && vm.no_scope);

        // 再次点击关闭
        let vm = vm.toggle(VisualModKind::NoScope);
        assert!(!vm.no_scope && vm.hidden && vm.flashlight);
    }

    #[test]
    fn visual_mods_resolve_with_track_overrides_conflicts() {
        // 强制 TC 覆盖曲目自带 HD
        let forced_tc = VisualMods { traceable: true, ..Default::default() };
        let eff = forced_tc.resolve_with_track(VisualMods::MOD_HD);
        assert!(eff.traceable && !eff.hidden);

        // 取消强制 TC 后，曲目自带 HD 恢复生效
        let eff = VisualMods::default().resolve_with_track(VisualMods::MOD_HD);
        assert!(eff.hidden && !eff.traceable);

        // 强制 BL 覆盖曲目自带 FL
        let forced_bl = VisualMods { blinds: true, ..Default::default() };
        let eff = forced_bl.resolve_with_track(VisualMods::MOD_FL);
        assert!(eff.blinds && !eff.flashlight);

        // 取消强制 BL 后，曲目自带 FL 恢复生效
        let eff = VisualMods::default().resolve_with_track(VisualMods::MOD_FL);
        assert!(eff.flashlight && !eff.blinds);

        // 非冲突组合共存
        let forced = VisualMods {
            traceable: true,
            no_scope: true,
            ..Default::default()
        };
        let eff = forced.resolve_with_track(VisualMods::MOD_HD | VisualMods::MOD_FL);
        assert!(!eff.hidden && eff.traceable && eff.flashlight && !eff.blinds && eff.no_scope);

        // 曲目自带 TC / BL / NS 在无全局冲突强制项时生效
        let eff = VisualMods::default()
            .resolve_with_track(VisualMods::MOD_TC | VisualMods::MOD_BL | VisualMods::MOD_NS);
        assert!(!eff.hidden && eff.traceable && !eff.flashlight && eff.blinds && eff.no_scope);

        // 全局强制 HD 覆盖曲目自带 TC；全局强制 FL 覆盖曲目自带 BL
        let forced_hd_fl = VisualMods {
            hidden: true,
            flashlight: true,
            ..Default::default()
        };
        let eff = forced_hd_fl
            .resolve_with_track(VisualMods::MOD_TC | VisualMods::MOD_BL | VisualMods::MOD_NS);
        assert!(eff.hidden && !eff.traceable && eff.flashlight && !eff.blinds && eff.no_scope);
    }

    #[test]
    fn load_from_sanitizes_conflicting_mods_and_reads_legacy_visual_keys() {
        let dir = std::env::temp_dir().join(format!("aria-visual-mods-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 兼容旧版顶层 hidden/flashlight 字段
        std::fs::write(
            dir.join("settings.json"),
            "{\"path\":null,\"diff\":null,\"fail\":false,\"speed\":1.0,\"autostart\":false,\"gameplay_hidden\":false,\"hidden\":true,\"flashlight\":true}",
        )
        .unwrap();
        let legacy = load_from(&dir);
        assert!(legacy.visual_mods.hidden);
        assert!(legacy.visual_mods.flashlight);
        assert!(!legacy.visual_mods.traceable);
        assert!(!legacy.visual_mods.blinds);
        assert!(!legacy.visual_mods.no_scope);

        // 异常存档中的互斥组合自动规范化
        std::fs::write(
            dir.join("settings.json"),
            "{\"path\":null,\"diff\":null,\"fail\":false,\"speed\":1.0,\"autostart\":false,\"gameplay_hidden\":false,\"hidden\":true,\"traceable\":true,\"flashlight\":true,\"blinds\":true,\"no_scope\":true,\"quick_mods\":850,\"playlist\":[{\"set_id\":\"1\",\"mods\":850}]}",
        )
        .unwrap();
        // 850 = EZ(2) | HR(16) | DT(64) | HT(256) | NC(512)
        let s = load_from(&dir);
        assert!(s.visual_mods.hidden && !s.visual_mods.traceable);
        assert!(s.visual_mods.flashlight && !s.visual_mods.blinds);
        assert!(s.visual_mods.no_scope);
        assert_eq!(s.quick_mods, 16 | 512);
        assert_eq!(s.playlist[0].mods, 16 | 512);
        assert_eq!(normalize_legacy_mods(64 | 256), 64);
        assert_eq!(
            normalize_legacy_mods(VisualMods::MOD_HD | VisualMods::MOD_TC),
            VisualMods::MOD_HD
        );
        assert_eq!(
            normalize_legacy_mods(VisualMods::MOD_FL | VisualMods::MOD_BL),
            VisualMods::MOD_FL
        );
        assert_eq!(
            normalize_legacy_mods(VisualMods::MOD_TC | VisualMods::MOD_BL | VisualMods::MOD_NS),
            VisualMods::MOD_TC | VisualMods::MOD_BL | VisualMods::MOD_NS
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hud_sub_options_defaults_and_compat() {
        let d = Settings::default();
        assert!(d.bpm);
        assert!(d.judgement_counter);
        assert!(d.song_progress);
        assert!(d.strain_graph);
        assert!(d.break_overlay);
        assert!(!d.key_flow);

        let legacy = serde_json::from_str::<Settings>(
            "{\"path\":null,\"diff\":null,\"fail\":false,\"speed\":1.0,\"autostart\":false,\"gameplay_hidden\":false}",
        )
        .unwrap();
        assert!(legacy.bpm);
        assert!(legacy.judgement_counter);
        assert!(legacy.song_progress);
        assert!(legacy.strain_graph);
        assert!(legacy.break_overlay);
        assert!(!legacy.key_flow);

        let mut custom = d;
        custom.bpm = false;
        custom.judgement_counter = false;
        custom.song_progress = false;
        custom.strain_graph = false;
        custom.break_overlay = false;
        custom.key_flow = true;
        let json = serde_json::to_string(&custom).unwrap();
        let reread: Settings = serde_json::from_str(&json).unwrap();
        assert!(!reread.bpm);
        assert!(!reread.judgement_counter);
        assert!(!reread.song_progress);
        assert!(!reread.strain_graph);
        assert!(!reread.break_overlay);
        assert!(reread.key_flow);
    }

    /// 全局快捷键默认关闭,且不预设任何组合(留给用户自行填写)。
    #[test]
    fn hotkeys_default_off_and_empty() {
        let d = Settings::default();
        assert!(!d.hotkeys_enabled, "快捷键默认必须关闭");
        assert_eq!(d.hotkey_prev, None);
        assert_eq!(d.hotkey_toggle, None);
        assert_eq!(d.hotkey_next, None);
        assert_eq!(d.hotkey_quick_delete, None);
        let legacy = serde_json::from_str::<Settings>(
            "{\"path\":null,\"diff\":null,\"fail\":false,\"speed\":1.0,\"autostart\":false,\"gameplay_hidden\":false}",
        )
        .unwrap();
        assert!(!legacy.hotkeys_enabled, "缺字段应回落默认关");
        assert_eq!(legacy.hotkey_next, None, "缺字段不指定默认快捷键");
        assert_eq!(legacy.hotkey_quick_delete, None, "缺字段不指定默认快捷键");
    }

    /// 曲名默认按 Unicode 原名显示(旧设置缺字段时同样默认勾选)。
    #[test]
    fn display_unicode_defaults_on() {
        assert!(Settings::default().display_unicode, "Unicode 显示默认开");
        let legacy = serde_json::from_str::<Settings>(
            "{\"path\":null,\"diff\":null,\"fail\":false,\"speed\":1.0,\"autostart\":false,\"gameplay_hidden\":false}",
        )
        .unwrap();
        assert!(legacy.display_unicode, "缺字段应回落默认开");
    }

    /// 渲染模式默认始终渲染(设置页默认项、字段注释、缺字段回落三者一致)。
    #[test]
    fn render_mode_defaults_always() {
        assert_eq!(Settings::default().render_mode, "always", "默认始终渲染");
        let legacy = serde_json::from_str::<Settings>(
            "{\"path\":null,\"diff\":null,\"fail\":false,\"speed\":1.0,\"autostart\":false,\"gameplay_hidden\":false}",
        )
        .unwrap();
        assert_eq!(legacy.render_mode, "always", "缺字段应回落 always");
    }

    #[cfg(not(windows))]
    #[test]
    fn render_mode_linux_excludes_cover_modes() {
        let dir = std::env::temp_dir().join(format!("aria-render-mode-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for mode in ["autopause", "fs_pause", "fs_sleep"] {
            std::fs::write(
                dir.join("settings.json"),
                format!(
                    "{{\"path\":null,\"diff\":null,\"fail\":false,\"speed\":1.0,\"autostart\":false,\"gameplay_hidden\":false,\"render_mode\":\"{mode}\"}}"
                ),
            )
            .unwrap();
            assert_eq!(load_from(&dir).render_mode, "always");
        }
        std::fs::write(
            dir.join("settings.json"),
            "{\"path\":null,\"diff\":null,\"fail\":false,\"speed\":1.0,\"autostart\":false,\"gameplay_hidden\":false,\"render_mode\":\"off\"}",
        )
        .unwrap();
        assert_eq!(load_from(&dir).render_mode, "off");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn video_hwaccel_defaults_auto_and_compat() {
        assert_eq!(Settings::default().video_hwaccel, "auto");
        let legacy = serde_json::from_str::<Settings>(
            "{\"path\":null,\"diff\":null,\"fail\":false,\"speed\":1.0,\"autostart\":false,\"gameplay_hidden\":false}",
        )
        .unwrap();
        assert_eq!(legacy.video_hwaccel, "auto");

        for mode in ["off", "vaapi"] {
            let mut s = Settings::default();
            s.video_hwaccel = mode.into();
            let json = serde_json::to_string(&s).unwrap();
            let reread: Settings = serde_json::from_str(&json).unwrap();
            assert_eq!(reread.video_hwaccel, mode);
        }

        let dir = std::env::temp_dir().join(format!("aria-hwaccel-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            "{\"path\":null,\"diff\":null,\"fail\":false,\"speed\":1.0,\"autostart\":false,\"gameplay_hidden\":false,\"video_hwaccel\":\"bogus\"}",
        )
        .unwrap();
        let loaded = load_from(&dir);
        assert_eq!(loaded.video_hwaccel, "auto");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 星级过滤默认不过滤;旧存档残留的下限一次性清掉;用户设置区间能记住。
    #[test]
    fn star_filter_defaults_none_and_remembers_range() {
        let d = Settings::default();
        assert_eq!(d.star_min, 0.0, "默认不设星级下限");
        assert_eq!(d.star_max, Some(0.0), "默认不设星级上限");
        assert!(!d.sb_only, "默认不过滤 SB/视频");

        let dir = std::env::temp_dir().join(format!("aria-star-filter-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // 旧格式:只有 star_min(10.0),没有 star_max 字段
        std::fs::write(
            dir.join("settings.json"),
            "{\"path\":null,\"diff\":null,\"fail\":false,\"speed\":1.0,\"autostart\":false,\"gameplay_hidden\":false,\"star_min\":10.0}",
        )
        .unwrap();
        let migrated = load_from(&dir);
        assert_eq!(migrated.star_min, 0.0, "旧存档残留的星级下限应清成不过滤");
        assert_eq!(migrated.star_max, Some(0.0));
        assert!(!migrated.sb_only, "缺字段 = 不过滤");

        // 用户设置区间并落盘后,重启读取必须原样保留
        let mut saved = migrated;
        saved.star_min = 5.0;
        saved.star_max = Some(7.5);
        saved.sb_only = true;
        save_to(&dir, &saved);
        let reread = load_from(&dir);
        assert_eq!(reread.star_min, 5.0, "用户设置的下限要记住");
        assert_eq!(reread.star_max, Some(7.5), "用户设置的上限要记住");
        assert!(reread.sb_only, "用户设置的 SB 过滤要记住");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 全局「自定义星级」:最近设置优先,旧字段兜底,范围钳位。
    #[test]
    fn custom_star_is_global_and_clamped() {
        let mut s = Settings::default();
        assert_eq!(s.custom_star_value(), 5.0, "默认 5.0");
        s.custom_star = Some(7.5);
        assert_eq!(s.custom_star_value(), 7.5);
        // 还没写过 custom_star 时回退旧的 target_star / quick_star
        let legacy = serde_json::from_str::<Settings>(
            "{\"path\":null,\"diff\":null,\"fail\":false,\"speed\":1.0,\"autostart\":false,\"gameplay_hidden\":false,\"target_star\":6.5}",
        )
        .unwrap();
        assert_eq!(legacy.custom_star, None);
        assert_eq!(legacy.custom_star_value(), 6.5, "旧 target_star 兜底");
        let quick = serde_json::from_str::<Settings>(
            "{\"path\":null,\"diff\":null,\"fail\":false,\"speed\":1.0,\"autostart\":false,\"gameplay_hidden\":false,\"quick_policy\":\"custom\",\"quick_star\":8.0}",
        )
        .unwrap();
        assert_eq!(quick.custom_star_value(), 8.0, "旧 quick_star 兜底");
        // 越界钳位
        s.custom_star = Some(99.0);
        assert_eq!(s.custom_star_value(), 12.0);
        s.custom_star = Some(0.0);
        assert_eq!(s.custom_star_value(), 0.5);
    }

    /// 旧存档迁移:缺 custom_star 时用旧 quick_star 补一次,之后落盘记住。
    #[test]
    fn custom_star_migrates_from_legacy_fields() {
        let dir = std::env::temp_dir().join(format!("aria-custom-star-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            "{\"path\":null,\"diff\":null,\"fail\":false,\"speed\":1.0,\"autostart\":false,\"gameplay_hidden\":false,\"quick_policy\":\"custom\",\"quick_star\":7.0}",
        )
        .unwrap();
        let s = load_from(&dir);
        assert_eq!(s.custom_star, Some(7.0), "旧 quick_star 迁成全局自定义星级");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 谱面集个性设置:关闭时整体跟随全局;开启后逐项覆盖,未填项回退全局。
    #[test]
    fn set_override_effective_media() {
        let mut s = Settings::default();
        s.storyboard = true;
        s.beatmap_hitsounds = true;
        s.hitsound = true;
        s.hits_volume = 0.8;
        s.bg_opacity = 0.7;
        s.audio_offset_ms = 0.0;
        s.replay_auto_fix = true;

        // 无条目 / enabled=false:完全跟随全局
        let base = s.effective_for("s1");
        assert_eq!(base.storyboard, true);
        assert_eq!(base.hits_volume, 0.8);
        assert!(base.replay_auto_fix);
        s.set_overrides.insert(
            "s1".into(),
            SetOverride {
                enabled: false,
                storyboard: Some(false),
                audio_offset_ms: Some(120.0),
                bg_opacity: Some(0.2),
                hitsound: Some(false),
                beatmap_hitsounds: Some(false),
                gameplay_hidden: Some(true),
                replay_auto_fix: Some(false),
                ..Default::default()
            },
        );
        assert_eq!(s.effective_for("s1"), base, "未开启时忽略全部覆盖");

        // 开启后:覆盖项生效,未填项跟随全局
        s.set_overrides.get_mut("s1").unwrap().enabled = true;
        let over = s.effective_for("s1");
        assert!(!over.storyboard);
        assert!(!over.beatmap_hitsounds);
        assert_eq!(over.bg_opacity, 0.2);
        assert_eq!(over.audio_offset_ms, 120.0);
        assert_eq!(over.hits_volume, 0.0, "关闭打击音效 = 音量 0");
        assert!(over.gameplay_hidden, "覆盖开启隐藏游玩画面");
        assert!(!over.replay_auto_fix, "覆盖关闭回放优化");

        // 只覆盖部分字段:其余仍用全局
        s.set_overrides.insert(
            "s2".into(),
            SetOverride {
                enabled: true,
                bg_opacity: Some(1.5),
                ..Default::default()
            },
        );
        let partial = s.effective_for("s2");
        assert!(partial.storyboard, "未覆盖 storyboard 跟随全局");
        assert!(!partial.gameplay_hidden, "未覆盖隐藏游玩画面跟随全局");
        assert!(partial.replay_auto_fix, "未覆盖 replay_auto_fix 跟随全局");
        assert_eq!(partial.bg_opacity, 1.0, "坏值钳位");
        assert_eq!(partial.audio_offset_ms, 0.0);
    }

    #[test]
    fn prefer_replay_diff_defaults_true_and_roundtrips() {
        let legacy = serde_json::from_str::<Settings>(
            "{\"path\":null,\"diff\":null,\"fail\":false,\"speed\":1.0,\"autostart\":false,\"gameplay_hidden\":false}",
        )
        .unwrap();
        assert!(legacy.prefer_replay_diff);

        let mut s = Settings::default();
        assert!(s.prefer_replay_diff);
        s.prefer_replay_diff = false;
        let json = serde_json::to_string(&s).unwrap();
        let back: Settings = serde_json::from_str(&json).unwrap();
        assert!(!back.prefer_replay_diff);
    }
}
