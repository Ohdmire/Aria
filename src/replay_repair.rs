//! 玩家回放（`.osr`）读取、lazer Mod 解析与自动修复引擎。
//!
//! 核心目标：
//! 1. 自动对齐玩家回放的击打时机至最佳时间（0ms 偏移 / 300 Great）；
//! 2. 当光标轨迹在圆圈、滑条头/身体/滑条点/折返/尾或转盘处发生 Miss 时，
//!    以分段余弦权重平滑修复轨迹与按键区间，并通过 `osu_replay_judge::Engine`
//!    实测验证（最多 2 轮定向精修）。

use std::path::Path;

use osu_replay_judge::beatmap;
use osu_replay_judge::engine::Engine;
use osu_replay_judge::mods::{legacy_bits, Mods};
use osu_replay_judge::process::{self, NestedKind, ProcKind, ProcObject};
use osu_replay_judge::replay::{self, ReplayFrame};
use osu_replay_judge::score::{hit_result_ext, HitResult};
use osu_replay_judge::vec2::Vec2;
use osu_replay_render::game::{self, GameData, LazerMods, MapMeta};

use crate::settings::VisualMods;

/// `OsuAutoGeneratorBase.SPINNER_CENTRE` = playfield 中心。
const SPINNER_CENTRE: Vec2 = Vec2::new(256.0, 192.0);
/// `OsuAutoGeneratorBase.SPIN_RADIUS`。
const SPIN_RADIUS: f32 = 50.0;
/// 交替判定阈值（与 `OsuAutoGenerator` 一致，实测时间 266ms ≈ 225 BPM）。
const ALT_SEPARATION_REAL_MS: f64 = 266.0;
/// 默认按键松开时长（ms）。
const DEFAULT_HOLD_MS: f64 = 38.0;
/// 需要跳过的自动化或会改变物件几何/流速的 Mod 缩写。
const UNSUPPORTED_LAZER_MODS: &[&str] = &[
    "AT", "CN", "AP", "RX", "DA", "RD", "WG", "BR", "AD", "DP", "WU", "WD", "AS", "TR", "DF",
    "MG", "RP", "ST", "TP", "MR",
];
/// legacy 不支持/自动化 mod 位掩码。
pub const UNSUPPORTED_LEGACY_BITS: u32 =
    legacy_bits::AUTO | legacy_bits::RELAX | legacy_bits::AUTOPILOT;

/// 快速读取 `.osr` 头部摘要（不做 LZMA 解压，供曲库扫描加速）。
#[derive(Debug, Clone)]
pub struct OsrHeaderSummary {
    pub game_mode: u8,
    pub version: i32,
    pub beatmap_md5: String,
    pub player_name: String,
    pub count300: u16,
    pub count100: u16,
    pub count50: u16,
    pub misses: u16,
    pub total_score: i32,
    pub max_combo: u16,
    pub mods: u32,
    pub timestamp: u64,
}

/// 回放修复前后统计信息（用于日志与测试验证）。
#[derive(Debug, Clone, Default)]
pub struct RepairStats {
    pub classic: bool,
    pub orig_300: u32,
    pub orig_100: u32,
    pub orig_50: u32,
    pub orig_miss: u32,
    pub orig_sb: u32,
    pub fixed_300: u32,
    pub fixed_100: u32,
    pub fixed_50: u32,
    pub fixed_miss: u32,
    pub fixed_sb: u32,
    pub timing_adjusted: usize,
    pub aim_repaired: usize,
    pub slider_repaired: usize,
    pub spinner_repaired: usize,
}

/// 成功加载并可选修复后的玩家回放产物。
pub struct LoadedReplay {
    pub game_data: GameData,
    pub player: String,
    pub effective_mods: u32,
    pub classic: bool,
    pub stats: Option<RepairStats>,
}

struct ByteReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> ByteReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        let slice = self.data.get(self.pos..end)?;
        self.pos = end;
        Some(slice)
    }

    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }

    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.take(2)?.try_into().ok()?))
    }

    fn i32(&mut self) -> Option<i32> {
        Some(i32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }

    fn string(&mut self) -> Option<String> {
        let marker = self.u8()?;
        if marker == 0 {
            return Some(String::new());
        }
        if marker != 0x0b {
            return None;
        }
        let mut len = 0usize;
        let mut shift = 0u32;
        loop {
            let b = self.u8()?;
            len |= ((b & 0x7f) as usize).checked_shl(shift)?;
            if b & 0x80 == 0 {
                break;
            }
            shift = shift.checked_add(7)?;
            if shift > 28 {
                return None;
            }
        }
        let bytes = self.take(len)?;
        Some(String::from_utf8_lossy(bytes).into_owned())
    }

    fn skip_string(&mut self) -> Option<()> {
        let marker = self.u8()?;
        if marker == 0 {
            return Some(());
        }
        if marker != 0x0b {
            return None;
        }
        let mut len = 0usize;
        let mut shift = 0u32;
        loop {
            let b = self.u8()?;
            len |= ((b & 0x7f) as usize).checked_shl(shift)?;
            if b & 0x80 == 0 {
                break;
            }
            shift = shift.checked_add(7)?;
            if shift > 28 {
                return None;
            }
        }
        self.take(len)?;
        Some(())
    }

    fn byte_array(&mut self) -> Option<&'a [u8]> {
        let len = self.i32()?;
        if len <= 0 {
            return Some(&[]);
        }
        self.take(len as usize)
    }
}

/// 仅读取 `.osr` 文件头（前 8 KiB 起，如字符串更长则完整读取），不做 LZMA 解压。
pub fn peek_osr_header(path: &Path) -> Result<OsrHeaderSummary, String> {
    use std::io::Read;
    let mut file =
        std::fs::File::open(path).map_err(|e| format!("打开回放失败 {}: {e}", path.display()))?;
    let mut buf = vec![0u8; 8192];
    let n = file
        .read(&mut buf)
        .map_err(|e| format!("读取回放头失败 {}: {e}", path.display()))?;
    buf.truncate(n);
    if let Some(h) = parse_osr_header(&buf) {
        return Ok(h);
    }
    let full =
        std::fs::read(path).map_err(|e| format!("读取回放失败 {}: {e}", path.display()))?;
    parse_osr_header(&full).ok_or_else(|| format!("无效的 .osr 头部: {}", path.display()))
}

fn parse_osr_header(data: &[u8]) -> Option<OsrHeaderSummary> {
    let mut r = ByteReader::new(data);
    let game_mode = r.u8()?;
    let version = r.i32()?;
    let beatmap_md5 = r.string()?;
    let player_name = r.string()?;
    r.skip_string()?; // replay_md5
    let count300 = r.u16()?;
    let count100 = r.u16()?;
    let count50 = r.u16()?;
    let _geki = r.u16()?;
    let _katu = r.u16()?;
    let misses = r.u16()?;
    let total_score = r.i32()?;
    let max_combo = r.u16()?;
    let _perfect = r.u8()?;
    let mods = r.u32()?;
    r.skip_string()?; // hp_graph
    let timestamp = r.u64()?;
    Some(OsrHeaderSummary {
        game_mode,
        version,
        beatmap_md5,
        player_name,
        count300,
        count100,
        count50,
        misses,
        total_score,
        max_combo,
        mods,
        timestamp,
    })
}

fn read_lazer_score_info_json(data: &[u8]) -> Option<Vec<u8>> {
    let mut r = ByteReader::new(data);
    let _mode = r.u8()?;
    let version = r.i32()?;
    if version < 30_000_001 {
        return None;
    }
    r.skip_string()?; // beatmap_md5
    r.skip_string()?; // player_name
    r.skip_string()?; // replay_md5
    // 6 u16 counts (12) + i32 total_score (4) + u16 max_combo (2) + u8 perfect (1) + u32 mods (4) = 23
    r.take(23)?;
    r.skip_string()?; // hp_graph
    r.take(8)?; // timestamp
    r.byte_array()?; // compressed replay frames
    r.take(8)?; // online_id (u64)
    let compressed_score_info = r.byte_array()?;
    if compressed_score_info.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    lzma_rs::lzma_decompress(&mut std::io::Cursor::new(compressed_score_info), &mut out).ok()?;
    Some(out)
}

#[derive(serde::Deserialize)]
struct ApiMod {
    acronym: String,
    #[serde(default)]
    settings: serde_json::Map<String, serde_json::Value>,
}

fn speed_change_unsupported(acronym: &str, settings: &serde_json::Map<String, serde_json::Value>) -> bool {
    let Some(val) = settings.get("speed_change").and_then(|v| v.as_f64()) else {
        return false;
    };
    let expected = match acronym {
        "DT" | "NC" => 1.5,
        "HT" | "DC" => 0.75,
        _ => return false,
    };
    (val - expected).abs() > 0.01
}

/// 解析 lazer `.osr` 尾部的 `LegacyReplaySoloScoreInfo` JSON 块。
/// 返回 `(LazerMods, has_classic_mod, has_unsupported_mod)`。
pub fn parse_lazer_score_info(data: &[u8]) -> (LazerMods, bool, bool) {
    let mut lm = LazerMods::default();
    let Some(json) = read_lazer_score_info_json(data) else {
        return (lm, false, false);
    };
    #[derive(serde::Deserialize)]
    struct SoloScoreMods {
        #[serde(default)]
        mods: Vec<ApiMod>,
    }
    let Ok(parsed) = serde_json::from_slice::<SoloScoreMods>(&json) else {
        return (lm, false, false);
    };
    let mut has_classic = false;
    let mut has_unsupported = false;
    for m in parsed.mods {
        let acr = m.acronym.to_ascii_uppercase();
        if UNSUPPORTED_LAZER_MODS.contains(&acr.as_str()) {
            has_unsupported = true;
        }
        if speed_change_unsupported(&acr, &m.settings) {
            has_unsupported = true;
        }
        match acr.as_str() {
            "CL" => has_classic = true,
            "TC" => lm.traceable = true,
            "BL" => lm.blinds = true,
            "DC" => lm.daycore = true,
            "AC" => lm.accuracy_challenge = true,
            "AL" => lm.alternate = true,
            "SG" => lm.single_tap = true,
            "MU" => {
                lm.muted = true;
                if let Some(v) = m.settings.get("inverse_muting").and_then(|v| v.as_bool()) {
                    lm.muted_inverse = v;
                }
                if let Some(v) = m.settings.get("mute_combo_count").and_then(|v| v.as_i64()) {
                    lm.muted_combo_count = (v as i32).clamp(0, 500);
                }
                if let Some(v) = m.settings.get("affects_hit_sounds").and_then(|v| v.as_bool()) {
                    lm.muted_affects_hit_sounds = v;
                }
            }
            "NS" => {
                lm.no_scope = true;
                if let Some(v) = m.settings.get("hidden_combo_count").and_then(|v| v.as_i64()) {
                    lm.no_scope_hidden_combo = (v as i32).clamp(0, 500);
                }
            }
            _ => {}
        }
    }
    (lm, has_classic, has_unsupported)
}

/// 解析 realm `class_Score.Mods` JSON 数组。
/// 若包含自动化或不支持的 mod，返回 `None`；否则返回 `(legacy_bits, lazer_acronyms)`。
pub fn legacy_bits_from_lazer_mods_json(json_str: &str) -> Option<(u32, Vec<String>)> {
    let trimmed = json_str.trim();
    if trimmed.is_empty() {
        return Some((0, Vec::new()));
    }
    let mods: Vec<ApiMod> = serde_json::from_str(trimmed).ok()?;
    let mut bits = 0u32;
    let mut acronyms = Vec::with_capacity(mods.len());
    for m in mods {
        let acr = m.acronym.to_ascii_uppercase();
        if UNSUPPORTED_LAZER_MODS.contains(&acr.as_str()) {
            return None;
        }
        if speed_change_unsupported(&acr, &m.settings) {
            return None;
        }
        match acr.as_str() {
            "NF" => bits |= legacy_bits::NOFAIL,
            "EZ" => bits |= legacy_bits::EASY,
            "TD" => bits |= legacy_bits::TOUCH_DEVICE,
            "HD" => bits |= legacy_bits::HIDDEN,
            "HR" => bits |= legacy_bits::HARDROCK,
            "SD" => bits |= legacy_bits::SUDDENDEATH,
            "DT" => bits |= legacy_bits::DOUBLETIME,
            "HT" => bits |= legacy_bits::HALFTIME,
            "NC" => bits |= legacy_bits::NIGHTCORE,
            "DC" => bits |= legacy_bits::HALFTIME,
            "FL" => bits |= legacy_bits::FLASHLIGHT,
            "SO" => bits |= legacy_bits::SPUN_OUT,
            "PF" => bits |= legacy_bits::PERFECT,
            "TC" => bits |= VisualMods::MOD_TC,
            "BL" => bits |= VisualMods::MOD_BL,
            "NS" => bits |= VisualMods::MOD_NS,
            _ => {}
        }
        acronyms.push(acr);
    }
    Some((bits, acronyms))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum KeyBtn {
    Left,
    Right,
}

impl KeyBtn {
    fn idx(self) -> usize {
        match self {
            KeyBtn::Left => 0,
            KeyBtn::Right => 1,
        }
    }

    fn other(self) -> KeyBtn {
        match self {
            KeyBtn::Left => KeyBtn::Right,
            KeyBtn::Right => KeyBtn::Left,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct SamplePoint {
    time: f64,
    pos: Vec2,
    smoke: bool,
}

#[derive(Clone, Copy, Debug)]
struct RawPress {
    time: f64,
    btn: KeyBtn,
    hold_dur: f64,
}

#[derive(Clone, Copy, Debug)]
struct PressInterval {
    btn: KeyBtn,
    press: f64,
    release: f64,
    is_circle: bool,
}

fn slider_ball_pos(obj: &ProcObject, t: f64) -> Vec2 {
    match &obj.kind {
        ProcKind::Slider { path, span_count, duration, .. } => {
            let progress = if *duration > 0.0 {
                ((t - obj.start_time) / *duration).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let sc = *span_count as f64;
            let mut p = (progress * sc) % 1.0;
            let span = (progress * sc) as i32;
            if span % 2 == 1 {
                p = 1.0 - p;
            }
            obj.stacked_position() + path.position_at(p)
        }
        _ => obj.stacked_position(),
    }
}

fn count_judgements(engine: &Engine, classic: bool) -> (u32, u32, u32, u32, u32) {
    let mut n300 = 0u32;
    let mut n100 = 0u32;
    let mut n50 = 0u32;
    let mut nmiss = 0u32;
    for e in &engine.timeline {
        match e.label.as_str() {
            "circle" | "spinner" => match e.result {
                HitResult::Great | HitResult::Perfect => n300 += 1,
                HitResult::Ok => n100 += 1,
                HitResult::Meh => n50 += 1,
                HitResult::Miss => nmiss += 1,
                _ => {}
            },
            "head" if !classic => match e.result {
                HitResult::Great | HitResult::Perfect => n300 += 1,
                HitResult::Ok => n100 += 1,
                HitResult::Meh => n50 += 1,
                HitResult::Miss => nmiss += 1,
                _ => {}
            },
            "slider" if classic => match e.result {
                HitResult::Great | HitResult::Perfect => n300 += 1,
                HitResult::Ok => n100 += 1,
                HitResult::Meh => n50 += 1,
                HitResult::Miss => nmiss += 1,
                _ => {}
            },
            _ => {}
        }
    }
    let nsb = if classic {
        engine.stable_slider_breaks().max(0) as u32
    } else {
        let missed_bodies: std::collections::HashSet<usize> = engine
            .timeline
            .iter()
            .filter(|e| e.label == "slider" && e.result == HitResult::Miss)
            .map(|e| e.object_index)
            .collect();
        let mut sb_sliders: std::collections::HashSet<usize> = std::collections::HashSet::new();
        for e in &engine.timeline {
            if e.result == HitResult::LargeTickMiss && !missed_bodies.contains(&e.object_index) {
                sb_sliders.insert(e.object_index);
            }
        }
        sb_sliders.len() as u32
    };
    (n300, n100, n50, nmiss, nsb)
}

fn extract_raw_presses(frames: &[ReplayFrame]) -> (Vec<RawPress>, KeyBtn) {
    let mut presses = Vec::new();
    let mut active: [Option<f64>; 2] = [None, None];
    let mut counts = [0usize; 2];

    for f in frames {
        for (btn, down) in [(KeyBtn::Left, f.left), (KeyBtn::Right, f.right)] {
            let slot = &mut active[btn.idx()];
            if down && slot.is_none() {
                *slot = Some(f.time);
                counts[btn.idx()] += 1;
            } else if !down {
                if let Some(t0) = slot.take() {
                    presses.push(RawPress {
                        time: t0,
                        btn,
                        hold_dur: (f.time - t0).max(0.0),
                    });
                }
            }
        }
    }
    for (i, slot) in active.iter().enumerate() {
        if let Some(t0) = *slot {
            presses.push(RawPress {
                time: t0,
                btn: if i == 0 { KeyBtn::Left } else { KeyBtn::Right },
                hold_dur: DEFAULT_HOLD_MS,
            });
        }
    }
    presses.sort_by(|a, b| a.time.total_cmp(&b.time));
    let dominant = if counts[1] > counts[0] {
        KeyBtn::Right
    } else {
        KeyBtn::Left
    };
    (presses, dominant)
}

fn warp_time(anchors: &[(f64, f64)], t: f64) -> f64 {
    if anchors.is_empty() {
        return t;
    }
    if t <= anchors[0].0 {
        return anchors[0].1 + (t - anchors[0].0);
    }
    if t >= anchors[anchors.len() - 1].0 {
        let last = anchors[anchors.len() - 1];
        return last.1 + (t - last.0);
    }
    let idx = anchors.partition_point(|&(to, _)| to <= t);
    let (x0, y0) = anchors[idx - 1];
    let (x1, y1) = anchors[idx];
    let span = x1 - x0;
    if span <= 1e-9 {
        y0
    } else {
        y0 + (y1 - y0) * ((t - x0) / span)
    }
}

fn sample_pos_at(samples: &[SamplePoint], t: f64) -> Vec2 {
    if samples.is_empty() {
        return SPINNER_CENTRE;
    }
    if t <= samples[0].time {
        return samples[0].pos;
    }
    if t >= samples[samples.len() - 1].time {
        return samples[samples.len() - 1].pos;
    }
    let idx = samples.partition_point(|s| s.time <= t);
    let a = &samples[idx - 1];
    let b = &samples[idx];
    let span = b.time - a.time;
    if span <= 1e-9 {
        a.pos
    } else {
        Vec2::lerp(a.pos, b.pos, (t - a.time) / span)
    }
}

fn sample_smoke_at(samples: &[SamplePoint], t: f64) -> bool {
    if samples.is_empty() {
        return false;
    }
    let idx = samples.partition_point(|s| s.time <= t);
    if idx == 0 {
        false
    } else {
        samples[idx - 1].smoke
    }
}

fn find_anchor_bounds(anchors: &[f64], t: f64, default_left: f64, default_right: f64) -> (f64, f64) {
    let idx_left = anchors.partition_point(|&a| a < t - 0.5);
    let prev_t = if idx_left > 0 {
        anchors[idx_left - 1]
    } else {
        t - default_left
    };
    let idx_right = anchors.partition_point(|&a| a <= t + 0.5);
    let next_t = anchors.get(idx_right).copied().unwrap_or(t + default_right);
    (prev_t, next_t)
}

fn insert_critical_timestamps(base: &[SamplePoint], extra_times: &mut [f64], snap_eps: f64) -> Vec<SamplePoint> {
    extra_times.sort_by(|a, b| a.total_cmp(b));
    let mut merged: Vec<SamplePoint> = Vec::with_capacity(base.len() + extra_times.len());
    let mut bi = 0usize;
    let mut ei = 0usize;

    let push_sample = |out: &mut Vec<SamplePoint>, sp: SamplePoint, is_critical: bool| {
        if let Some(last) = out.last_mut() {
            let dt = sp.time - last.time;
            if dt <= snap_eps {
                if is_critical {
                    // 关键时刻保留其精确坐标与时间戳，覆盖临近非关键点
                    last.pos = sp.pos;
                    last.smoke = sp.smoke;
                }
                return;
            }
        }
        out.push(sp);
    };

    while bi < base.len() || ei < extra_times.len() {
        let take_extra = match (base.get(bi), extra_times.get(ei)) {
            (Some(b), Some(&e)) => e < b.time - snap_eps,
            (None, Some(_)) => true,
            _ => false,
        };
        if take_extra {
            let t = extra_times[ei];
            ei += 1;
            let sp = SamplePoint {
                time: t,
                pos: sample_pos_at(base, t),
                smoke: sample_smoke_at(base, t),
            };
            push_sample(&mut merged, sp, true);
        } else {
            let sp = base[bi];
            bi += 1;
            push_sample(&mut merged, sp, false);
        }
    }
    merged
}

fn repair_point_hits(
    samples: &mut [SamplePoint],
    objects: &[ProcObject],
    anchor_times: &[f64],
    rate: f64,
    target_indices: &[usize],
    r_check_frac: f32,
    r_goal_close: f32,
    r_goal_far: f32,
) -> usize {
    let mut repaired = 0usize;
    for &i in target_indices {
        let obj = &objects[i];
        if matches!(obj.kind, ProcKind::Spinner { .. }) {
            continue;
        }
        let t_star = obj.start_time;
        let center = obj.stacked_position();
        let radius = obj.radius.max(1.0);
        let p = sample_pos_at(samples, t_star);
        let dist = Vec2::distance(p, center);
        let r_check = r_check_frac * radius;
        if dist <= r_check {
            continue;
        }
        repaired += 1;
        let frac = ((dist - r_check) / (2.5 * radius - r_check).max(1e-3)).clamp(0.0, 1.0);
        let r_goal = (r_goal_close + (r_goal_far - r_goal_close) * frac) * radius;
        let target = if dist < 1e-4 {
            center
        } else {
            center + (p - center) * (r_goal / dist)
        };
        let delta = target - p;

        let (prev_t, next_t) = find_anchor_bounds(anchor_times, t_star, 220.0 * rate, 220.0 * rate);
        let w_left = (220.0 * rate).min((t_star - prev_t) * 0.85).max(1.0);
        let w_right = (220.0 * rate).min((next_t - t_star) * 0.85).max(1.0);

        let lo = samples.partition_point(|s| s.time < t_star - w_left);
        let hi = samples.partition_point(|s| s.time <= t_star + w_right);
        for s in &mut samples[lo..hi] {
            let u = if s.time < t_star {
                (t_star - s.time) / w_left
            } else {
                (s.time - t_star) / w_right
            };
            if u <= 1.0 {
                let w = 0.5 * (1.0 + (std::f64::consts::PI * u).cos()) as f32;
                s.pos = s.pos + delta * w;
            }
        }
    }
    repaired
}

fn repair_sliders(
    samples: &mut [SamplePoint],
    objects: &[ProcObject],
    anchor_times: &[f64],
    rate: f64,
    target_indices: &[usize],
    follow_frac: f32,
) -> usize {
    let mut repaired = 0usize;
    for &i in target_indices {
        let obj = &objects[i];
        if !matches!(obj.kind, ProcKind::Slider { .. }) {
            continue;
        }
        let t0 = obj.start_time;
        let t1 = obj.end_time;
        if t1 <= t0 {
            continue;
        }
        let r_follow = (obj.radius * follow_frac).max(1.0);
        let lo = samples.partition_point(|s| s.time <= t0);
        let hi = samples.partition_point(|s| s.time <= t1);
        if lo >= hi {
            continue;
        }

        let mut corr = vec![Vec2::ZERO; hi - lo];
        let mut any = false;
        for (k, s) in samples[lo..hi].iter().enumerate() {
            let ball = slider_ball_pos(obj, s.time);
            let diff = s.pos - ball;
            let dist = diff.length();
            if dist > r_follow {
                any = true;
                let dir = if dist < 1e-4 {
                    Vec2::ZERO
                } else {
                    diff * (1.0 / dist)
                };
                let target = ball + dir * r_follow;
                corr[k] = target - s.pos;
            }
        }
        if !any {
            continue;
        }
        repaired += 1;

        // 一次 (0.25, 0.5, 0.25) 内部平滑，避免滑条内突然折角。
        let mut smoothed = corr.clone();
        if corr.len() >= 3 {
            for k in 1..corr.len() - 1 {
                smoothed[k] = corr[k - 1] * 0.25 + corr[k] * 0.5 + corr[k + 1] * 0.25;
            }
        }
        let mut end_delta = Vec2::ZERO;
        for (k, s) in samples[lo..hi].iter_mut().enumerate() {
            let before = s.pos;
            s.pos = s.pos + smoothed[k];
            // 再钳制一次，确保平滑后每个点仍在随动圆内。
            let ball = slider_ball_pos(obj, s.time);
            let diff = s.pos - ball;
            let dist = diff.length();
            if dist > r_follow {
                let dir = if dist < 1e-4 {
                    Vec2::ZERO
                } else {
                    diff * (1.0 / dist)
                };
                s.pos = ball + dir * r_follow;
            }
            if k + 1 == hi - lo {
                end_delta = s.pos - before;
            }
        }

        // 将末尾位移向后做余弦渐出，避免滑条尾跳变。
        if end_delta.length_squared() > 1e-4 {
            let (_, next_t) = find_anchor_bounds(anchor_times, t1, 180.0 * rate, 180.0 * rate);
            let w_out = (180.0 * rate).min((next_t - t1) * 0.85).max(1.0);
            let out_hi = samples.partition_point(|s| s.time <= t1 + w_out);
            for s in &mut samples[hi..out_hi] {
                let u = ((s.time - t1) / w_out).clamp(0.0, 1.0);
                let w = 0.5 * (1.0 + (std::f64::consts::PI * u).cos()) as f32;
                s.pos = s.pos + end_delta * w;
            }
        }
    }
    repaired
}

fn repair_spinner(
    samples: &mut [SamplePoint],
    obj: &ProcObject,
    anchor_times: &[f64],
    rate: f64,
    spin_mult: f64,
) -> bool {
    let spins_required = match &obj.kind {
        ProcKind::Spinner { spins_required, .. } => *spins_required,
        _ => return false,
    };
    if spins_required == 0 {
        return false;
    }
    let t0 = obj.start_time;
    let t1 = obj.end_time;
    let dur = (t1 - t0).max(1.0);

    let required_omega = ((spins_required as f64 + 2.5) * spin_mult) * std::f64::consts::TAU
        / (dur * rate).max(1.0);
    // 单帧步长在 dt<=12*rate 下保持远小于 180°（防止 atan2 混叠反转）。
    let max_omega = 0.11 / rate.max(0.05);
    let omega = (0.048 / rate).max(required_omega).min(max_omega);

    let p0 = sample_pos_at(samples, t0);
    let d0 = p0 - SPINNER_CENTRE;
    let start_angle = if d0.length_squared() > 1e-4 {
        (d0.y as f64).atan2(d0.x as f64)
    } else {
        0.0
    };

    let lo = samples.partition_point(|s| s.time < t0);
    let hi = samples.partition_point(|s| s.time <= t1);
    if lo >= hi {
        return false;
    }

    let orig_start_pos = sample_pos_at(samples, t0);
    let orig_end_pos = sample_pos_at(samples, t1);
    let new_start_pos = SPINNER_CENTRE
        + Vec2::new(
            start_angle.cos() as f32 * SPIN_RADIUS,
            start_angle.sin() as f32 * SPIN_RADIUS,
        );
    let end_angle = start_angle + omega * dur;
    let new_end_pos = SPINNER_CENTRE
        + Vec2::new(
            end_angle.cos() as f32 * SPIN_RADIUS,
            end_angle.sin() as f32 * SPIN_RADIUS,
        );

    for s in &mut samples[lo..hi] {
        let angle = start_angle + omega * (s.time - t0);
        s.pos = SPINNER_CENTRE
            + Vec2::new(
                angle.cos() as f32 * SPIN_RADIUS,
                angle.sin() as f32 * SPIN_RADIUS,
            );
    }

    let (prev_t, _) = find_anchor_bounds(anchor_times, t0, 120.0 * rate, 120.0 * rate);
    let w_in = (120.0 * rate).min((t0 - prev_t) * 0.8).max(1.0);
    let in_delta = new_start_pos - orig_start_pos;
    let in_lo = samples.partition_point(|s| s.time < t0 - w_in);
    for s in &mut samples[in_lo..lo] {
        let u = ((t0 - s.time) / w_in).clamp(0.0, 1.0);
        let w = 0.5 * (1.0 + (std::f64::consts::PI * u).cos()) as f32;
        s.pos = s.pos + in_delta * w;
    }

    let (_, next_t) = find_anchor_bounds(anchor_times, t1, 120.0 * rate, 120.0 * rate);
    let w_out = (120.0 * rate).min((next_t - t1) * 0.8).max(1.0);
    let out_delta = new_end_pos - orig_end_pos;
    let out_hi = samples.partition_point(|s| s.time <= t1 + w_out);
    for s in &mut samples[hi..out_hi] {
        let u = ((s.time - t1) / w_out).clamp(0.0, 1.0);
        let w = 0.5 * (1.0 + (std::f64::consts::PI * u).cos()) as f32;
        s.pos = s.pos + out_delta * w;
    }

    true
}

fn build_key_intervals(
    objects: &[ProcObject],
    mods: &Mods,
    obj_btn: &[Option<KeyBtn>],
    obj_hold: &[Option<f64>],
    dominant: KeyBtn,
) -> (Vec<PressInterval>, Vec<Option<usize>>) {
    let mut intervals: Vec<PressInterval> = Vec::with_capacity(objects.len());
    let mut obj_interval_idx: Vec<Option<usize>> = vec![None; objects.len()];
    let mut locked_until = [f64::NEG_INFINITY; 2];
    let mut last_idx: [Option<usize>; 2] = [None, None];
    let mut prev_press_time = f64::NEG_INFINITY;
    let mut prev_btn = dominant;

    for (i, obj) in objects.iter().enumerate() {
        if let ProcKind::Spinner { spins_required, .. } = &obj.kind {
            if *spins_required == 0 || mods.spun_out {
                continue;
            }
        }
        let mut t_press = obj.start_time;
        if t_press <= prev_press_time + 0.05 {
            t_press = prev_press_time + 0.5;
        }
        let desired = obj_btn.get(i).copied().flatten().unwrap_or_else(|| {
            if prev_press_time.is_finite()
                && t_press - prev_press_time < ALT_SEPARATION_REAL_MS * mods.rate
            {
                prev_btn.other()
            } else {
                dominant
            }
        });

        let mut btn = desired;
        if t_press < locked_until[btn.idx()] + 1.0 {
            btn = btn.other();
        }

        // 若同键上一段还未松开：圆圈则提前收尾；滑条/转盘则尝试换另一键。
        if let Some(li) = last_idx[btn.idx()] {
            if intervals[li].release >= t_press - 0.5 {
                if intervals[li].is_circle && t_press - intervals[li].press >= 2.0 {
                    let gap = ((t_press - intervals[li].press) * 0.35).clamp(0.5, 12.0);
                    intervals[li].release = (t_press - gap).max(intervals[li].press + 0.5);
                } else {
                    let alt = btn.other();
                    if t_press >= locked_until[alt.idx()] + 1.0 {
                        btn = alt;
                        if let Some(ali) = last_idx[btn.idx()] {
                            if intervals[ali].release >= t_press - 0.5
                                && intervals[ali].is_circle
                                && t_press - intervals[ali].press >= 2.0
                            {
                                let gap =
                                    ((t_press - intervals[ali].press) * 0.35).clamp(0.5, 12.0);
                                intervals[ali].release =
                                    (t_press - gap).max(intervals[ali].press + 0.5);
                            }
                        }
                    } else if t_press - intervals[li].press >= 1.0 {
                        intervals[li].release = (t_press - 0.5).max(intervals[li].press + 0.5);
                    }
                }
            }
        }

        let is_circle = matches!(obj.kind, ProcKind::Circle);
        let t_release = if is_circle {
            t_press + obj_hold.get(i).copied().flatten().unwrap_or(DEFAULT_HOLD_MS).clamp(18.0, 65.0)
        } else {
            locked_until[btn.idx()] = locked_until[btn.idx()].max(obj.end_time + 1.0);
            obj.end_time + 15.0
        };

        let idx = intervals.len();
        intervals.push(PressInterval {
            btn,
            press: t_press,
            release: t_release.max(t_press + 0.5),
            is_circle,
        });
        obj_interval_idx[i] = Some(idx);
        last_idx[btn.idx()] = Some(idx);
        prev_press_time = t_press;
        prev_btn = btn;
    }

    (intervals, obj_interval_idx)
}

fn apply_key_schedule(samples: &[SamplePoint], intervals: &[PressInterval]) -> Vec<ReplayFrame> {
    let mut extra: Vec<f64> = Vec::with_capacity(intervals.len() * 2 + 1);
    if let Some(first) = intervals.first() {
        extra.push(first.press - 16.0);
    }
    for iv in intervals {
        extra.push(iv.press);
        extra.push(iv.release);
    }
    let merged = insert_critical_timestamps(samples, &mut extra, 0.05);

    let mut frames: Vec<ReplayFrame> = Vec::with_capacity(merged.len());
    // 双指针扫区间（区间按 press 升序，但 release 可能交错，用小活动集）。
    let mut next_iv = 0usize;
    let mut active_left: Vec<f64> = Vec::new();
    let mut active_right: Vec<f64> = Vec::new();

    for sp in merged {
        while next_iv < intervals.len() && intervals[next_iv].press <= sp.time + 0.05 {
            let iv = intervals[next_iv];
            if iv.release > sp.time + 0.05 {
                match iv.btn {
                    KeyBtn::Left => active_left.push(iv.release),
                    KeyBtn::Right => active_right.push(iv.release),
                }
            }
            next_iv += 1;
        }
        active_left.retain(|&rel| rel > sp.time + 0.05);
        active_right.retain(|&rel| rel > sp.time + 0.05);
        frames.push(ReplayFrame {
            time: sp.time,
            position: (sp.pos.x, sp.pos.y),
            left: !active_left.is_empty(),
            right: !active_right.is_empty(),
            smoke: sp.smoke,
        });
    }
    frames
}

/// 将任意回放修复为最佳打击时间（0ms 偏移）+ 零 Miss 轨迹，并返回经 `Engine` 验证的运行结果。
pub fn repair_replay(
    map: &beatmap::Beatmap,
    difficulty: beatmap::Difficulty,
    mods: &Mods,
    classic: bool,
    raw_frames: &[ReplayFrame],
) -> (Vec<ReplayFrame>, Engine, RepairStats) {
    let mut stats = RepairStats::default();
    let diag_processed = process::process(map, difficulty, classic, mods.hard_rock);
    let mut diag_engine = Engine::new(diag_processed, mods);
    diag_engine.run(raw_frames);

    let (o300, o100, o50, omiss, osb) = count_judgements(&diag_engine, classic);
    stats.classic = classic;
    stats.orig_300 = o300;
    stats.orig_100 = o100;
    stats.orig_50 = o50;
    stats.orig_miss = omiss;
    stats.orig_sb = osb;

    let objects = diag_engine.objects();
    let n = objects.len();
    let mut orig_hit_time: Vec<Option<f64>> = vec![None; n];
    let mut spinner_passed: Vec<bool> = vec![false; n];
    for e in &diag_engine.timeline {
        match e.label.as_str() {
            "circle" | "head" if hit_result_ext::is_hit(e.result) => {
                if let Some(slot) = orig_hit_time.get_mut(e.object_index) {
                    slot.get_or_insert(e.time);
                }
            }
            "spinner" if e.result == HitResult::Great => {
                if let Some(slot) = spinner_passed.get_mut(e.object_index) {
                    *slot = true;
                }
            }
            _ => {}
        }
    }

    let (raw_presses, dominant) = extract_raw_presses(raw_frames);
    let mut obj_btn: Vec<Option<KeyBtn>> = vec![None; n];
    let mut obj_hold: Vec<Option<f64>> = vec![None; n];
    for (i, obj) in objects.iter().enumerate() {
        let matched = if let Some(t_hit) = orig_hit_time[i] {
            raw_presses
                .iter()
                .filter(|p| (p.time - t_hit).abs() <= 25.0)
                .min_by(|a, b| (a.time - t_hit).abs().total_cmp(&(b.time - t_hit).abs()))
        } else {
            raw_presses
                .iter()
                .filter(|p| (p.time - obj.start_time).abs() <= 150.0)
                .min_by(|a, b| {
                    (a.time - obj.start_time)
                        .abs()
                        .total_cmp(&(b.time - obj.start_time).abs())
                })
        };
        if let Some(p) = matched {
            obj_btn[i] = Some(p.btn);
            obj_hold[i] = Some(p.hold_dur);
        }
    }

    // ---- Stage A: 分段线性单调时间扭曲（最佳打击时间对齐）----
    let max_warp = diag_engine.windows().meh.min(180.0);
    let mut time_anchors: Vec<(f64, f64)> = Vec::new();
    let try_push_anchor = |anchors: &mut Vec<(f64, f64)>, to: f64, tt: f64| -> bool {
        if let Some(&(po, pt)) = anchors.last() {
            if to <= po + 2.0 || tt <= pt + 2.0 {
                return false;
            }
            let ratio = (tt - pt) / (to - po);
            if !(0.4..=2.5).contains(&ratio) {
                return false;
            }
        }
        anchors.push((to, tt));
        true
    };

    if let Some(first) = objects.first() {
        let t = first.start_time - 400.0;
        time_anchors.push((t, t));
    }

    for (i, obj) in objects.iter().enumerate() {
        if matches!(obj.kind, ProcKind::Spinner { .. }) {
            continue;
        }
        let Some(t_hit) = orig_hit_time[i] else {
            continue;
        };
        if (t_hit - obj.start_time).abs() > max_warp {
            continue;
        }
        // 长间隔内插入 1:1 锚点，避免休息段被拉长/压缩。
        if let Some(&(po, _)) = time_anchors.last() {
            if t_hit - po > 800.0 {
                let g0 = po + 300.0;
                let g1 = t_hit - 300.0;
                if g1 > g0 + 50.0 {
                    let _ = try_push_anchor(&mut time_anchors, g0, g0);
                    let _ = try_push_anchor(&mut time_anchors, g1, g1);
                }
            }
        }
        if try_push_anchor(&mut time_anchors, t_hit, obj.start_time)
            && (t_hit - obj.start_time).abs() > 0.5
        {
            stats.timing_adjusted += 1;
        }
        if let ProcKind::Slider { duration, .. } = &obj.kind {
            if *duration >= 80.0 {
                let _ = try_push_anchor(&mut time_anchors, obj.end_time, obj.end_time);
            }
        }
    }
    if let Some(last) = objects.last() {
        let t = last.end_time + 400.0;
        let _ = try_push_anchor(&mut time_anchors, t, t);
    }

    let mut warped: Vec<SamplePoint> = Vec::with_capacity(raw_frames.len());
    for f in raw_frames {
        let wt = warp_time(&time_anchors, f.time);
        let pos = Vec2::new(f.position.0, f.position.1);
        if let Some(last) = warped.last_mut() {
            if wt - last.time < 0.1 {
                last.pos = pos;
                last.smoke = f.smoke;
                continue;
            }
        }
        warped.push(SamplePoint {
            time: wt,
            pos,
            smoke: f.smoke,
        });
    }

    // ---- Stage B: 密集采样 + 平滑轨迹修复 ----
    let rate = if mods.rate.is_finite() && mods.rate > 0.0 {
        mods.rate
    } else {
        1.0
    };
    let mut critical: Vec<f64> = Vec::with_capacity(objects.len() * 4);
    let mut anchor_times: Vec<f64> = Vec::with_capacity(objects.len() * 2);
    for (i, obj) in objects.iter().enumerate() {
        critical.push(obj.start_time);
        anchor_times.push(obj.start_time);
        match &obj.kind {
            ProcKind::Slider { nested, .. } => {
                anchor_times.push(obj.end_time);
                for nobj in nested {
                    if matches!(nobj.kind, NestedKind::Tick | NestedKind::Repeat) {
                        critical.push(nobj.time);
                    }
                }
                critical.push((obj.end_time + process::TAIL_LENIENCY).max(obj.start_time));
                critical.push(obj.end_time);
                let step = (12.0 * rate).max(2.0);
                let mut t = obj.start_time + step;
                while t < obj.end_time {
                    critical.push(t);
                    t += step;
                }
            }
            ProcKind::Spinner { spins_required, .. } => {
                anchor_times.push(obj.end_time);
                if !mods.spun_out && *spins_required > 0 && !spinner_passed[i] {
                    critical.push(obj.start_time - 15.0);
                    let step = (10.0 * rate).max(2.0);
                    let mut t = obj.start_time + step;
                    while t < obj.end_time {
                        critical.push(t);
                        t += step;
                    }
                    critical.push(obj.end_time);
                    critical.push(obj.end_time + 15.0);
                }
            }
            ProcKind::Circle => {}
        }
    }
    anchor_times.sort_by(|a, b| a.total_cmp(b));
    anchor_times.dedup_by(|a, b| (*a - *b).abs() < 0.05);

    let mut samples = insert_critical_timestamps(&warped, &mut critical, 0.05);

    let all_indices: Vec<usize> = (0..objects.len()).collect();
    stats.aim_repaired = repair_point_hits(
        &mut samples,
        objects,
        &anchor_times,
        rate,
        &all_indices,
        0.78,
        0.72,
        0.28,
    );
    stats.slider_repaired =
        repair_sliders(&mut samples, objects, &anchor_times, rate, &all_indices, 1.85);
    for (i, obj) in objects.iter().enumerate() {
        if !mods.spun_out && matches!(obj.kind, ProcKind::Spinner { .. }) && !spinner_passed[i] {
            if repair_spinner(&mut samples, obj, &anchor_times, rate, 1.15) {
                stats.spinner_repaired += 1;
            }
        }
    }

    // ---- Stage C: 物件驱动的干净按键排程 ----
    let (mut intervals, obj_interval_idx) =
        build_key_intervals(objects, mods, &obj_btn, &obj_hold, dominant);
    let mut frames = apply_key_schedule(&samples, &intervals);

    // ---- Stage D: 判定引擎实测验证与定向精修（最多 3 轮，兼容 classic sliderbreak & note-lock）----
    let mut engine = Engine::new(process::process(map, difficulty, classic, mods.hard_rock), mods);
    engine.run(&frames);

    for _pass in 0..3 {
        let mut bad_points: Vec<usize> = Vec::new();
        let mut bad_sliders: Vec<usize> = Vec::new();
        let mut bad_spinners: Vec<usize> = Vec::new();

        for e in &engine.timeline {
            match e.label.as_str() {
                "circle" => {
                    if e.result != HitResult::Great || e.time_offset.abs() > 2.0 {
                        bad_points.push(e.object_index);
                    }
                }
                "head" => {
                    if !hit_result_ext::is_hit(e.result)
                        || (!classic && e.result != HitResult::Great)
                        || e.time_offset.abs() > 2.0
                    {
                        bad_points.push(e.object_index);
                        bad_sliders.push(e.object_index);
                    }
                }
                "slider" if classic => {
                    if e.result != HitResult::Great {
                        bad_points.push(e.object_index);
                        bad_sliders.push(e.object_index);
                    }
                }
                "spinner" => {
                    if e.result != HitResult::Great {
                        bad_spinners.push(e.object_index);
                    }
                }
                _ => {
                    // classic: 任何 LargeTickMiss（head/tick/repeat 断连 SB）或 SmallTickMiss（断尾 100）都必须修复
                    if !hit_result_ext::is_hit(e.result)
                        && e.label != "smax"
                        && !e.label.starts_with("stick")
                    {
                        bad_sliders.push(e.object_index);
                    }
                }
            }
        }
        bad_points.sort_unstable();
        bad_points.dedup();
        bad_sliders.sort_unstable();
        bad_sliders.dedup();
        bad_spinners.sort_unstable();
        bad_spinners.dedup();

        if bad_points.is_empty() && bad_sliders.is_empty() && bad_spinners.is_empty() {
            break;
        }

        // 加密失败滑条内部采样点
        if !bad_sliders.is_empty() {
            let mut extra = Vec::new();
            let step = (6.0 * rate).max(1.5);
            for &si in &bad_sliders {
                let obj = &objects[si];
                if let ProcKind::Slider { nested, .. } = &obj.kind {
                    for nobj in nested {
                        if matches!(nobj.kind, NestedKind::Tick | NestedKind::Repeat) {
                            extra.push(nobj.time);
                        }
                    }
                    let mut t = obj.start_time + step;
                    while t < obj.end_time {
                        extra.push(t);
                        t += step;
                    }
                    extra.push((obj.end_time + process::TAIL_LENIENCY).max(obj.start_time));
                    extra.push(obj.end_time);
                }
            }
            if !extra.is_empty() {
                samples = insert_critical_timestamps(&samples, &mut extra, 0.05);
            }
        }

        if !bad_points.is_empty() {
            repair_point_hits(
                &mut samples,
                objects,
                &anchor_times,
                rate,
                &bad_points,
                0.20,
                0.12,
                0.04,
            );
            // classic note-lock / 重叠滑条边界保护：若光标已在圈内仍未命中，微移按压时刻 +1.0ms
            for &pi in &bad_points {
                let obj = &objects[pi];
                let shaken = engine.shakes.iter().any(|s| s.object_index == pi);
                let hovered = Vec2::distance(
                    sample_pos_at(&samples, obj.start_time),
                    obj.stacked_position(),
                ) <= obj.radius;
                if shaken || hovered {
                    if let Some(iv_idx) = obj_interval_idx.get(pi).copied().flatten() {
                        let new_press = intervals[iv_idx].press + 1.0;
                        let max_press = obj.start_time + engine.windows().great.min(10.0);
                        if new_press <= max_press {
                            let btn = intervals[iv_idx].btn;
                            intervals[iv_idx].press = new_press;
                            let min_rel = if intervals[iv_idx].is_circle {
                                new_press + 15.0
                            } else {
                                obj.end_time + 15.0
                            };
                            if intervals[iv_idx].release < min_rel {
                                intervals[iv_idx].release = min_rel;
                            }
                            if iv_idx > 0 {
                                for prev in (0..iv_idx).rev() {
                                    if intervals[prev].btn == btn {
                                        if intervals[prev].release >= new_press - 0.5
                                            && intervals[prev].is_circle
                                        {
                                            intervals[prev].release =
                                                (new_press - 0.5).max(intervals[prev].press + 0.5);
                                        }
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        if !bad_sliders.is_empty() {
            repair_sliders(&mut samples, objects, &anchor_times, rate, &bad_sliders, 0.40);
        }
        for &si in &bad_spinners {
            let obj = &objects[si];
            if !mods.spun_out {
                repair_spinner(&mut samples, obj, &anchor_times, rate, 1.5);
            }
        }

        frames = apply_key_schedule(&samples, &intervals);
        engine = Engine::new(process::process(map, difficulty, classic, mods.hard_rock), mods);
        engine.run(&frames);
    }

    let (f300, f100, f50, fmiss, fsb) = count_judgements(&engine, classic);
    stats.fixed_300 = f300;
    stats.fixed_100 = f100;
    stats.fixed_50 = f50;
    stats.fixed_miss = fmiss;
    stats.fixed_sb = fsb;

    (frames, engine, stats)
}

/// 从谱面文本 + `.osr` 文件加载玩家回放并组装 `GameData`。
/// - `auto_fix = true` 时执行最佳打击时间对齐与轨迹 Miss 修复。
/// - `follow_replay_mods = true` 时：若 `track_mods` 不含玩法 Mod（HR/EZ/DT/NC/HT），遵循回放自带 Mods；
///   若 `track_mods` 指定了玩法 Mod，则剥离回放原有玩法 Mod 并套用 `track_mods`（保留其他兼容 Mod）。
/// - `follow_replay_mods = false` 时：强制剥离全部回放 Mods，直接使用 `track_mods`（曲目为 NM 时也转为 NM）。
/// - 只要回放与目标 `HardRock` 状态不一致，则垂直翻转回放轨迹（`y' = 384 - y`）以对齐谱面。
pub fn load_replay_content(
    osu_text: &str,
    replay_path: &Path,
    auto_fix: bool,
    follow_replay_mods: bool,
    track_mods: u32,
    forced_visual: VisualMods,
    with_pp: bool,
) -> Result<LoadedReplay, String> {
    let bytes = std::fs::read(replay_path)
        .map_err(|e| format!("读取回放文件失败 {}: {e}", replay_path.display()))?;
    let mut map = beatmap::decode(osu_text)?;
    let rep = replay::decode(&bytes, map.version)?;

    if rep.header.game_mode != 0 {
        return Err(format!("仅支持 osu!standard 回放（模式 {}）", rep.header.game_mode));
    }
    if rep.frames.len() < 10 {
        return Err("回放帧数过少".into());
    }
    if rep.header.mods & UNSUPPORTED_LEGACY_BITS != 0 {
        return Err("跳过自动化 Mod 回放（AT/RX/AP）".into());
    }

    let is_legacy_score = (rep.header.version as i64) < 30_000_000;
    let (lazer_mods, has_classic_mod, has_unsupported_mod) = if !is_legacy_score {
        parse_lazer_score_info(&bytes)
    } else {
        (LazerMods::default(), false, false)
    };
    if has_unsupported_mod {
        return Err("跳过包含不支持/自动化 Mod 的 lazer 回放".into());
    }

    let classic = is_legacy_score || has_classic_mod;
    let replay_had_hr = rep.header.mods & legacy_bits::HARDROCK != 0;
    const GAMEPLAY_MOD_MASK: u32 = legacy_bits::HARDROCK
        | legacy_bits::EASY
        | legacy_bits::DOUBLETIME
        | legacy_bits::NIGHTCORE
        | legacy_bits::HALFTIME;
    let norm_track = crate::settings::normalize_legacy_mods(track_mods);
    let (effective_bits, active_lazer_mods) = if follow_replay_mods {
        let req_gameplay = norm_track & GAMEPLAY_MOD_MASK;
        let mut lm = lazer_mods;
        let mut bits = if lm.daycore {
            rep.header.mods | legacy_bits::HALFTIME
        } else {
            rep.header.mods
        };
        if req_gameplay != 0 {
            bits = (bits & !GAMEPLAY_MOD_MASK) | req_gameplay;
            if req_gameplay & legacy_bits::HALFTIME == 0 {
                lm.daycore = false;
            }
        }
        if norm_track & VisualMods::MOD_HD != 0 {
            bits |= VisualMods::MOD_HD;
            lm.traceable = false;
        } else if norm_track & VisualMods::MOD_TC != 0 {
            bits &= !VisualMods::MOD_HD;
            lm.traceable = true;
        }
        if norm_track & VisualMods::MOD_FL != 0 {
            bits |= VisualMods::MOD_FL;
            lm.blinds = false;
        } else if norm_track & VisualMods::MOD_BL != 0 {
            bits &= !VisualMods::MOD_FL;
            lm.blinds = true;
        }
        if norm_track & VisualMods::MOD_NS != 0 {
            lm.no_scope = true;
        }
        (bits, lm)
    } else {
        let visual_ext = VisualMods::MOD_TC | VisualMods::MOD_BL | VisualMods::MOD_NS;
        let bits = norm_track & !visual_ext;
        let lm = LazerMods {
            traceable: norm_track & VisualMods::MOD_TC != 0,
            blinds: norm_track & VisualMods::MOD_BL != 0,
            no_scope: norm_track & VisualMods::MOD_NS != 0,
            ..LazerMods::default()
        };
        (bits, lm)
    };
    let mods = Mods::from_legacy(effective_bits, classic)?;
    let difficulty = process::apply_difficulty_mods(map.difficulty, mods.hard_rock, mods.easy);

    // 若回放本身带 HR 而目标不带 HR（或反之），垂直镜像光标轨迹以对齐谱面坐标系。
    let need_flip_y = replay_had_hr ^ mods.hard_rock;
    let mut input_frames = rep.frames;
    if need_flip_y {
        for f in &mut input_frames {
            f.position.1 = 384.0 - f.position.1;
        }
    }

    // 校验回放完整性（过滤中途退出的残缺回放）
    let processed_check = process::process(&map, difficulty, classic, mods.hard_rock);
    if let (Some(first_obj), Some(last_obj)) =
        (processed_check.objects.first(), processed_check.objects.last())
    {
        let first_t = first_obj.start_time;
        let last_t = last_obj.start_time;
        let rep_end = input_frames.last().map(|f| f.time).unwrap_or(0.0);
        if last_t - first_t > 5000.0
            && rep_end < last_t - 3000.0
            && (rep_end - first_t) < 0.85 * (last_t - first_t)
        {
            return Err("回放未完成整曲（提前退出）".into());
        }
    }
    let breaks = processed_check.breaks.clone();

    let (used_frames, engine, stats) = if auto_fix {
        let (f, eng, st) = repair_replay(&map, difficulty, &mods, classic, &input_frames);
        (f, eng, Some(st))
    } else {
        let mut eng = Engine::new(processed_check, &mods);
        eng.run(&input_frames);
        (input_frames, eng, None)
    };

    let mut data = game::build(
        mods.clone(),
        classic,
        map.combo_colours,
        map.custom_colours.clone(),
        MapMeta::from_metadata(&map.metadata),
        &engine,
    )?;

    let (key_transitions, _) = game::build_key_transitions(&used_frames);
    data.key_transitions = key_transitions;
    data.cursor_actions = game::build_cursor_actions(&used_frames);
    data.cursor_frames = game::build_cursor_frames(&used_frames);
    data.smoke_strokes = game::build_smoke_strokes(&used_frames, None);
    data.breaks = breaks;

    let gameplay_start = data
        .objects
        .first()
        .map(|o| o.start_time - o.preempt.max(2000.0))
        .unwrap_or(0.0);
    let completed_at = (!data.objects.is_empty()
        && data.objects.iter().all(|o| o.body_judged.is_some()))
    .then(|| {
        data.objects
            .iter()
            .filter_map(|o| o.body_judged.map(|(bt, _)| bt))
            .reduce(f64::max)
    })
    .flatten();
    data.key_events = game::build_key_events_with_breaks(
        &data.key_transitions,
        &data.breaks,
        gameplay_start,
        completed_at,
    );

    data.timing_points = map.timing_points;
    data.kiai_points = map
        .difficulty_points
        .iter()
        .map(|dp| (dp.time, (dp.effects & 1) != 0))
        .collect();
    let kiai_end = data.objects.iter().map(|o| o.end_time).fold(0.0, f64::max);
    data.kiai_ranges = data.kiai_ranges_until(kiai_end);
    data.player = rep.header.player_name.clone();
    data.played_at_ticks = Some(rep.header.timestamp);
    data.map_audio = map.general.audio_filename.clone();
    data.map_background = map.background.clone();
    data.map_base_difficulty = map.difficulty;
    data.map_difficulty = difficulty;
    data.letterbox_in_breaks = map.general.letterbox_in_breaks.unwrap_or(false);
    data.preview_time = map.general.preview_time;
    data.sample_data = std::mem::take(&mut map.sample_data);

    let mut replay_mod_bits = effective_bits;
    if active_lazer_mods.traceable {
        replay_mod_bits |= VisualMods::MOD_TC;
    }
    if active_lazer_mods.blinds {
        replay_mod_bits |= VisualMods::MOD_BL;
    }
    if active_lazer_mods.no_scope {
        replay_mod_bits |= VisualMods::MOD_NS;
    }
    let eff_visual = forced_visual.resolve_with_track(replay_mod_bits);
    data.lazer_mods = active_lazer_mods;
    data.hidden = eff_visual.hidden;
    data.traceable = eff_visual.traceable;
    data.lazer_mods.traceable = eff_visual.traceable;
    data.lazer_mods.blinds = eff_visual.blinds;
    data.lazer_mods.no_scope = eff_visual.no_scope;
    data.flashlight = eff_visual.flashlight;

    // 对齐 `osu_replay_render::game::load_with_pp` 的 BL/TC 分数倍率
    let extra_mult: f64 = if data.lazer_mods.blinds {
        if data.mods.hidden {
            1.24 / 1.04
        } else {
            1.24
        }
    } else if data.lazer_mods.traceable {
        1.02
    } else {
        1.0
    };
    if (extra_mult - 1.0).abs() > 1e-9 {
        data.final_score = (data.final_score as f64 * extra_mult).round() as i64;
        for ev in &mut data.events {
            ev.score = (ev.score as f64 * extra_mult).round() as i64;
        }
        for ev in &mut data.score_events {
            ev.score = (ev.score as f64 * extra_mult).round() as i64;
        }
    }

    if with_pp {
        if let Some(pp) = osu_replay_render::pp::calculate_with_lazer_mods(
            osu_text.as_bytes(),
            effective_bits,
            classic,
            &data.lazer_mods,
            &engine,
        ) {
            data.pp = pp.pp;
            data.pp_max = pp.pp_max;
            data.pp_events = pp.events;
            data.stars = pp.stars;
            data.pp_breakdown = Some((pp.breakdown, pp.breakdown_max));
            data.strain_aim_pts = pp.strain_aim_pts;
            data.strain_speed_pts = pp.strain_speed_pts;
            data.strain_reading_pts = pp.strain_reading_pts;
        }
    }

    Ok(LoadedReplay {
        game_data: data,
        player: rep.header.player_name,
        effective_mods: replay_mod_bits,
        classic,
        stats,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_frame(time: f64, x: f32, y: f32, left: bool, right: bool) -> ReplayFrame {
        ReplayFrame {
            time,
            position: (x, y),
            left,
            right,
            smoke: false,
        }
    }

    fn base_map(hit_objects: &str) -> String {
        format!(
            "osu file format v14\n\n\
            [General]\nMode: 0\n\n\
            [Difficulty]\nHPDrainRate:5\nCircleSize:4\nOverallDifficulty:8\nApproachRate:9\nSliderMultiplier:1.4\nSliderTickRate:1\n\n\
            [TimingPoints]\n0,500,4,1,0,100,1,0\n\n\
            [HitObjects]\n{hit_objects}\n"
        )
    }

    fn encode_dotnet_string(out: &mut Vec<u8>, s: &str) {
        if s.is_empty() {
            out.push(0);
            return;
        }
        out.push(0x0b);
        let mut len = s.len();
        loop {
            let mut b = (len & 0x7f) as u8;
            len >>= 7;
            if len != 0 {
                b |= 0x80;
            }
            out.push(b);
            if len == 0 {
                break;
            }
        }
        out.extend_from_slice(s.as_bytes());
    }

    fn build_osr_bytes(frames: &[ReplayFrame], mods: u32, version: i32, player: &str) -> Vec<u8> {
        let mut out = Vec::new();
        out.push(0u8); // osu!standard
        out.extend_from_slice(&version.to_le_bytes());
        encode_dotnet_string(&mut out, "0123456789abcdef0123456789abcdef");
        encode_dotnet_string(&mut out, player);
        encode_dotnet_string(&mut out, "fedcba9876543210fedcba9876543210");
        out.extend_from_slice(&10u16.to_le_bytes()); // 300
        out.extend_from_slice(&0u16.to_le_bytes()); // 100
        out.extend_from_slice(&0u16.to_le_bytes()); // 50
        out.extend_from_slice(&0u16.to_le_bytes()); // geki
        out.extend_from_slice(&0u16.to_le_bytes()); // katu
        out.extend_from_slice(&0u16.to_le_bytes()); // miss
        out.extend_from_slice(&100000i32.to_le_bytes());
        out.extend_from_slice(&10u16.to_le_bytes());
        out.push(1u8); // perfect
        out.extend_from_slice(&mods.to_le_bytes());
        encode_dotnet_string(&mut out, "");
        out.extend_from_slice(&638000000000000000u64.to_le_bytes());

        let mut text = String::new();
        let mut last_t = 0i64;
        for f in frames {
            let ti = f.time.round() as i64;
            let dt = ti - last_t;
            last_t = ti;
            let btns = (if f.left { 5 } else { 0 }) | (if f.right { 10 } else { 0 });
            text.push_str(&format!("{}|{:.2}|{:.2}|{},", dt, f.position.0, f.position.1, btns));
        }
        text.push_str("-12345|0|0|0,");
        let mut compressed = Vec::new();
        lzma_rs::lzma_compress(&mut std::io::Cursor::new(text.as_bytes()), &mut compressed)
            .expect("lzma compress");
        out.extend_from_slice(&(compressed.len() as i32).to_le_bytes());
        out.extend_from_slice(&compressed);
        out.extend_from_slice(&0u64.to_le_bytes()); // online_id
        out
    }

    #[test]
    fn repairs_early_and_late_circle_timings_to_zero_offset_ss() {
        let map_text = base_map(
            "120,192,1000,1,0,0:0:0:0:\n\
             260,192,1500,1,0,0:0:0:0:\n\
             390,192,2000,1,0,0:0:0:0:\n\
             256,192,2500,1,0,0:0:0:0:",
        );
        let map = beatmap::decode(&map_text).unwrap();
        let mods = Mods::from_legacy(0, false).unwrap();
        let difficulty = map.difficulty;

        // 分别偏早/偏晚 45~75ms，并交替使用左右键
        let frames = vec![
            mk_frame(800.0, 120.0, 192.0, false, false),
            mk_frame(945.0, 120.0, 192.0, true, false), // -55ms, Left
            mk_frame(980.0, 120.0, 192.0, false, false),
            mk_frame(1560.0, 260.0, 192.0, false, true), // +60ms, Right
            mk_frame(1595.0, 260.0, 192.0, false, false),
            mk_frame(1930.0, 390.0, 192.0, true, false), // -70ms, Left
            mk_frame(1965.0, 390.0, 192.0, false, false),
            mk_frame(2550.0, 256.0, 192.0, false, true), // +50ms, Right
            mk_frame(2590.0, 256.0, 192.0, false, false),
            mk_frame(3000.0, 256.0, 192.0, false, false),
        ];

        let (fixed, engine, stats) = repair_replay(&map, difficulty, &mods, false, &frames);
        assert!(stats.orig_100 + stats.orig_50 + stats.orig_miss > 0);
        assert_eq!(stats.fixed_miss, 0);
        assert_eq!(stats.fixed_100, 0);
        assert_eq!(stats.fixed_50, 0);
        assert_eq!(stats.fixed_300, 4);
        assert!(stats.timing_adjusted >= 3);

        for e in engine.timeline.iter().filter(|e| e.label == "circle") {
            assert_eq!(e.result, HitResult::Great);
            assert!(e.time_offset.abs() < 1e-6, "expected 0ms offset, got {}", e.time_offset);
        }

        // 保留玩家的左右键选择：L, R, L, R
        let pressed_at = |t: f64| -> (bool, bool) {
            let f = fixed.iter().find(|f| (f.time - t).abs() < 0.1).unwrap();
            (f.left, f.right)
        };
        assert_eq!(pressed_at(1000.0), (true, false));
        assert_eq!(pressed_at(1500.0), (false, true));
        assert_eq!(pressed_at(2000.0), (true, false));
        assert_eq!(pressed_at(2500.0), (false, true));
    }

    #[test]
    fn repairs_missed_circles_smoothly_without_disturbing_neighbors() {
        let map_text = base_map(
            "100,192,1000,1,0,0:0:0:0:\n\
             256,192,1500,1,0,0:0:0:0:\n\
             412,192,2000,1,0,0:0:0:0:",
        );
        let map = beatmap::decode(&map_text).unwrap();
        let mods = Mods::from_legacy(0, false).unwrap();

        // 第二个圆圈完全偏离（平滑偏到 y=20）且没有任何点击；第三个圆圈偏离且早点空击
        let mut frames = Vec::new();
        for i in 0..=160 {
            let t = 800.0 + i as f64 * 10.0;
            let x = 100.0 + (412.0 - 100.0) * ((t - 1000.0) / 1000.0).clamp(0.0, 1.0) as f32;
            let bump = if t > 1050.0 && t < 1950.0 {
                let u = ((t - 1050.0) / 900.0) * std::f64::consts::PI;
                u.sin() as f32
            } else {
                0.0
            };
            let y = 192.0 - 172.0 * bump;
            let left = (1000.0..1035.0).contains(&t) || (1880.0..1920.0).contains(&t);
            frames.push(mk_frame(t, x, y, left, false));
        }

        let (fixed, engine, stats) = repair_replay(&map, map.difficulty, &mods, false, &frames);
        assert!(stats.orig_miss >= 1);
        assert_eq!(stats.fixed_miss, 0);
        assert_eq!(stats.fixed_300, 3);
        assert!(stats.aim_repaired >= 1);
        assert!(engine.timeline.iter().all(|e| e.result == HitResult::Great));

        // 邻居圆圈 1000ms 的位置未被破坏（仍在原位）
        let p0 = fixed.iter().find(|f| (f.time - 1000.0).abs() < 0.1).unwrap().position;
        assert!((p0.0 - 100.0).abs() < 1.0 && (p0.1 - 192.0).abs() < 1.0);

        // 运动连续平滑，无单帧瞬移
        for w in fixed.windows(2) {
            let dt = (w[1].time - w[0].time).max(1.0);
            let dist = ((w[1].position.0 - w[0].position.0).powi(2)
                + (w[1].position.1 - w[0].position.1).powi(2))
            .sqrt();
            assert!(
                dist / (dt as f32) < 5.0,
                "cursor teleport detected: dist={dist} dt={dt} ({} -> {})",
                w[0].time,
                w[1].time
            );
        }
    }

    #[test]
    fn repairs_missed_slider_head_ticks_repeats_and_tail() {
        let map_text = base_map("100,192,1000,2,0,L|380:192,2,280");
        let map = beatmap::decode(&map_text).unwrap();
        let mods = Mods::from_legacy(0, false).unwrap();

        // 光标全程在滑条外下方，完全漏掉滑条头/点/折返/尾
        let mut frames = Vec::new();
        for i in 0..=200 {
            let t = 800.0 + i as f64 * 12.0;
            frames.push(mk_frame(t, 250.0, 360.0, false, false));
        }

        let (_fixed, engine, stats) = repair_replay(&map, map.difficulty, &mods, false, &frames);
        assert!(stats.orig_miss >= 1);
        assert_eq!(stats.fixed_miss, 0);
        assert!(stats.slider_repaired >= 1);
        for e in &engine.timeline {
            assert!(
                hit_result_ext::is_hit(e.result),
                "slider event {:?} ({}) was not hit",
                e.result,
                e.label
            );
        }
    }

    #[test]
    fn repairs_underspun_spinner_to_great() {
        let map_text = base_map("256,192,1000,12,0,3500,0:0:0:0:");
        let map = beatmap::decode(&map_text).unwrap();
        let mods = Mods::from_legacy(0, false).unwrap();

        let mut frames = Vec::new();
        for i in 0..=150 {
            let t = 800.0 + i as f64 * 20.0;
            frames.push(mk_frame(t, 256.0, 192.0, false, false));
        }

        let (_fixed, engine, stats) = repair_replay(&map, map.difficulty, &mods, false, &frames);
        assert_eq!(stats.orig_miss, 1);
        assert_eq!(stats.fixed_miss, 0);
        assert_eq!(stats.spinner_repaired, 1);
        let sp = engine.timeline.iter().find(|e| e.label == "spinner").unwrap();
        assert_eq!(sp.result, HitResult::Great);
    }

    #[test]
    fn repairs_hr_and_dt_replay_to_ss() {
        let map_text = base_map(
            "120,80,1000,1,0,0:0:0:0:\n\
             260,300,1500,2,0,L|390:300,1,130\n\
             400,100,2300,1,0,0:0:0:0:",
        );
        let map = beatmap::decode(&map_text).unwrap();
        let mods_bits = legacy_bits::HARDROCK | legacy_bits::DOUBLETIME;
        let mods = Mods::from_legacy(mods_bits, false).unwrap();
        let difficulty = process::apply_difficulty_mods(map.difficulty, mods.hard_rock, mods.easy);

        // 故意偏离所有物件的 HR+DT 原始回放
        let mut frames = Vec::new();
        for i in 0..=140 {
            let t = 700.0 + i as f64 * 15.0;
            frames.push(mk_frame(t, 50.0, 50.0, (1040.0..1080.0).contains(&t), false));
        }

        let (_fixed, engine, stats) = repair_replay(&map, difficulty, &mods, false, &frames);
        assert_eq!(stats.fixed_miss, 0);
        assert_eq!(stats.fixed_100, 0);
        assert_eq!(stats.fixed_50, 0);
        for e in &engine.timeline {
            assert!(
                hit_result_ext::is_hit(e.result),
                "HR+DT event {:?} ({}) failed",
                e.result,
                e.label
            );
        }
    }

    #[test]
    fn rejects_incomplete_aborted_replay() {
        let mut objs = String::new();
        for i in 0..15 {
            objs.push_str(&format!("{},192,{},1,0,0:0:0:0:\n", 100 + i * 20, 1000 + i * 1000));
        }
        let map_text = base_map(&objs);
        let mut frames = Vec::new();
        for i in 0..=20 {
            frames.push(mk_frame(800.0 + i as f64 * 100.0, 120.0, 192.0, i == 2, false));
        }
        let tmp = std::env::temp_dir().join(format!("aria-incomplete-{}.osr", std::process::id()));
        std::fs::write(&tmp, build_osr_bytes(&frames, 0, 20240101, "tester")).unwrap();
        let res = load_replay_content(&map_text, &tmp, true, true, 0, VisualMods::default(), false);
        let _ = std::fs::remove_file(&tmp);
        assert!(res.is_err(), "incomplete replay must be rejected");
    }

    #[test]
    fn smoke_real_lazer_replays_repair_to_zero_miss() {
        let Some(realm) = crate::lazer::realm_path() else {
            eprintln!("本机无 client.realm，跳过真实回放冒烟测试");
            return;
        };
        let root = realm.parent().unwrap().to_path_buf();
        let lib = crate::lazer::parse(&realm).expect("parse realm");
        if lib.replays.is_empty() {
            eprintln!("本机 client.realm 无可用玩家回放，跳过");
            return;
        }
        let mut tested = 0usize;
        for set in &lib.sets {
            for b in &set.beatmaps {
                let key = b.sha2.to_ascii_lowercase();
                let Some(cands) = lib.replays.get(&key) else {
                    continue;
                };
                let osu_path = crate::lazer::beatmap_blob(&root, &b.sha2);
                let Ok(osu_text) = std::fs::read_to_string(&osu_path) else {
                    continue;
                };
                for cand in cands {
                    let rp = Path::new(&cand.path);
                    let Ok(loaded) =
                        load_replay_content(&osu_text, rp, true, true, 0, VisualMods::default(), false)
                    else {
                        continue;
                    };
                    let st = loaded.stats.unwrap();
                    eprintln!(
                        "repaired {} - {} [{}] by {} (mods={:#x}): orig {}/{}/{}/{} -> fixed {}/{}/{}/{} (t={} aim={} sl={} sp={})",
                        set.title, b.name, loaded.player, cand.player, loaded.effective_mods,
                        st.orig_300, st.orig_100, st.orig_50, st.orig_miss,
                        st.fixed_300, st.fixed_100, st.fixed_50, st.fixed_miss,
                        st.timing_adjusted, st.aim_repaired, st.slider_repaired, st.spinner_repaired
                    );
                    assert_eq!(
                        st.fixed_miss, 0,
                        "real replay still had misses on {} [{}]: {:?}",
                        set.title, b.name, st
                    );
                    tested += 1;
                    break;
                }
                if tested >= 5 {
                    break;
                }
            }
            if tested >= 5 {
                break;
            }
        }
        eprintln!("verified {tested} real lazer replays repaired to 0 miss");
    }

    #[test]
    fn repairs_stable_classic_sliderbreaks_head_tick_repeat_and_tail() {
        // 3 条 classic 滑条：
        // 1) t=1000..1500: 漏滑条头（SB），中后段跟上尾端 -> body=Ok, 1 SB
        // 2) t=2000..3000: 命中滑条头，中途偏离滑条点（SB），再回尾端 -> body=Ok, 1 SB
        // 3) t=3500..4000: 命中滑条头但提前松键断尾（SmallTickMiss）-> body=Ok, 0 SB
        let map_text = base_map(
            "100,192,1000,2,0,L|240:192,1,140\n\
             100,192,2000,2,0,L|380:192,1,280\n\
             100,192,3500,2,0,L|240:192,1,140",
        );
        let map = beatmap::decode(&map_text).unwrap();
        let mods = Mods::from_legacy(0, true).unwrap();

        let mut frames = Vec::new();
        for i in 0..=360 {
            let t = 800.0 + i as f64 * 10.0;
            let (x, y, left) = if t < 1200.0 {
                // 滑条 1 漏头：在 y=40 不按键
                (100.0, 40.0, false)
            } else if t <= 1550.0 {
                // 滑条 1 后半段接住尾端
                (240.0, 192.0, true)
            } else if t < 1980.0 {
                (100.0, 192.0, false)
            } else if t < 2250.0 {
                // 滑条 2 命中头
                let p = ((t - 2000.0) / 1000.0).clamp(0.0, 1.0) as f32;
                (100.0 + 280.0 * p, 192.0, true)
            } else if t < 2650.0 {
                // 滑条 2 中途偏出滑条点
                (250.0, 360.0, false)
            } else if t <= 3050.0 {
                // 滑条 2 回到尾端
                let p = ((t - 2000.0) / 1000.0).clamp(0.0, 1.0) as f32;
                (100.0 + 280.0 * p, 192.0, true)
            } else if t < 3500.0 {
                (100.0, 192.0, false)
            } else if t < 3650.0 {
                // 滑条 3 命中头后提前松键断尾
                (120.0, 192.0, true)
            } else {
                (380.0, 40.0, false)
            };
            frames.push(mk_frame(t, x, y, left, false));
        }

        let (_fixed, engine, stats) = repair_replay(&map, map.difficulty, &mods, true, &frames);
        assert!(stats.classic);
        assert_eq!(stats.orig_sb, 2, "expected 2 raw stable sliderbreaks, got {:?}", stats);
        assert_eq!(stats.fixed_sb, 0, "expected 0 fixed stable sliderbreaks, got {:?}", stats);
        assert_eq!(stats.fixed_miss, 0);
        assert_eq!(stats.fixed_100, 0);
        assert_eq!(stats.fixed_50, 0);
        assert_eq!(stats.fixed_300, 3);
        assert_eq!(engine.stable_slider_breaks(), 0);
        for e in &engine.timeline {
            assert!(
                hit_result_ext::is_hit(e.result),
                "classic slider event {:?} ({}) failed",
                e.result,
                e.label
            );
        }
    }

    #[test]
    fn preserves_raw_replay_unmodified_when_auto_fix_off() {
        let map_text = base_map(
            "120,192,1000,1,0,0:0:0:0:\n\
             260,192,1500,1,0,0:0:0:0:",
        );
        let frames = vec![
            mk_frame(800.0, 120.0, 192.0, false, false),
            mk_frame(930.0, 120.0, 192.0, true, false), // 偏早 70ms -> Ok/Meh
            mk_frame(970.0, 120.0, 192.0, false, false),
            mk_frame(1050.0, 120.0, 192.0, false, false),
            mk_frame(1150.0, 150.0, 192.0, false, false),
            mk_frame(1250.0, 180.0, 192.0, false, false),
            mk_frame(1350.0, 220.0, 192.0, false, false),
            mk_frame(1450.0, 260.0, 192.0, false, false),
            mk_frame(1500.0, 450.0, 40.0, false, false), // Miss
            mk_frame(1700.0, 450.0, 40.0, false, false),
        ];
        let tmp = std::env::temp_dir().join(format!("aria-raw-check-{}.osr", std::process::id()));
        std::fs::write(&tmp, build_osr_bytes(&frames, 0, 20240101, "rawplayer")).unwrap();
        let raw = load_replay_content(&map_text, &tmp, false, true, 0, VisualMods::default(), false).unwrap();
        let _ = std::fs::remove_file(&tmp);

        assert!(raw.classic);
        assert!(raw.stats.is_none());
        assert_eq!(raw.player, "rawplayer");
        assert!(raw.game_data.classic);
        let counts = raw.game_data.judgement_counts_at(10_000.0);
        assert!(counts[3] >= 1, "raw replay should preserve original miss: {counts:?}");
    }

    #[test]
    fn smoke_real_stable_replays_repair_to_zero_miss_and_sb() {
        let Some(root) = crate::stable::stable_root() else {
            eprintln!("本机无 osu!stable，跳过真实 stable 回放冒烟测试");
            return;
        };
        let lib = crate::stable::library(&root).expect("parse stable library");
        assert!(!lib.replays.is_empty(), "expected non-empty stable replays");
        eprintln!(
            "stable replays indexed: {} entries across {} maps",
            lib.replays.values().map(|v| v.len()).sum::<usize>(),
            lib.replays.len()
        );

        let mut tested = 0usize;
        let mut tested_with_sb_or_miss = 0usize;
        for set in &lib.sets {
            let Some(dir) = set.root.as_deref() else { continue };
            for b in &set.beatmaps {
                let key = b.md5.to_ascii_lowercase();
                let Some(cands) = lib.replays.get(&key) else { continue };
                let osu_path = Path::new(dir).join(&b.sha2);
                let Ok(osu_text) = std::fs::read_to_string(&osu_path) else { continue };
                for cand in cands.iter().take(2) {
                    let rp = Path::new(&cand.path);
                    let Ok(raw) =
                        load_replay_content(&osu_text, rp, false, true, 0, VisualMods::default(), false)
                    else {
                        continue;
                    };
                    if !raw.classic {
                        continue;
                    }
                    let Ok(loaded) =
                        load_replay_content(&osu_text, rp, true, true, 0, VisualMods::default(), false)
                    else {
                        continue;
                    };
                    let st = loaded.stats.unwrap();
                    assert!(st.classic);
                    if st.orig_sb == 0 && st.orig_miss == 0 && tested_with_sb_or_miss < 2 {
                        continue;
                    }
                    eprintln!(
                        "stable repaired {} - {} [{}] by {} (mods={:#x}): orig {}/{}/{}/{} ({} SB) -> fixed {}/{}/{}/{} ({} SB) (t={} aim={} sl={} sp={})",
                        set.title, b.name, loaded.player, cand.player, loaded.effective_mods,
                        st.orig_300, st.orig_100, st.orig_50, st.orig_miss, st.orig_sb,
                        st.fixed_300, st.fixed_100, st.fixed_50, st.fixed_miss, st.fixed_sb,
                        st.timing_adjusted, st.aim_repaired, st.slider_repaired, st.spinner_repaired
                    );
                    assert_eq!(
                        st.fixed_miss, 0,
                        "stable replay still had misses on {} [{}]: {:?}",
                        set.title, b.name, st
                    );
                    assert_eq!(
                        st.fixed_sb, 0,
                        "stable replay still had sliderbreaks on {} [{}]: {:?}",
                        set.title, b.name, st
                    );
                    if st.orig_sb > 0 || st.orig_miss > 0 {
                        tested_with_sb_or_miss += 1;
                    }
                    tested += 1;
                    break;
                }
                if tested >= 5 {
                    break;
                }
            }
            if tested >= 5 {
                break;
            }
        }
        eprintln!(
            "verified {tested} real stable replays ({tested_with_sb_or_miss} had orig miss/SB) repaired to 0 miss / 0 SB"
        );
    }

    #[test]
    fn adapts_replay_mods_to_track_and_flips_hr_trajectory() {
        // 非对称 Y 坐标：圆圈在 y=60 与 y=320，滑条在 y=90 -> y=300
        let map_text = base_map(
            "120,60,1000,1,0,0:0:0:0:\n\
             260,320,1500,1,0,0:0:0:0:\n\
             120,90,2000,2,0,L|300:90,1,180",
        );
        // 构造带 HR|HD|DT 的回放：光标瞄准 HR 翻转后的 Y (384 - y)
        let hr_hd_dt = legacy_bits::HARDROCK | legacy_bits::HIDDEN | legacy_bits::DOUBLETIME;
        let mut hr_frames = Vec::new();
        for i in 0..=260 {
            let t = 800.0 + i as f64 * 10.0;
            let (x, y, left) = if t < 1000.0 {
                (120.0, 384.0 - 60.0, false)
            } else if t < 1040.0 {
                (120.0, 384.0 - 60.0, true)
            } else if t < 1500.0 {
                let p = ((t - 1040.0) / 460.0).clamp(0.0, 1.0) as f32;
                (120.0 + 140.0 * p, 384.0 - (60.0 + 260.0 * p), false)
            } else if t < 1540.0 {
                (260.0, 384.0 - 320.0, true)
            } else if t < 2000.0 {
                let p = ((t - 1540.0) / 460.0).clamp(0.0, 1.0) as f32;
                (260.0 - 140.0 * p, 384.0 - (320.0 - 230.0 * p), false)
            } else if t <= 2700.0 {
                // 滑条长度 180，vel = 1.4 * 100 = 140 px/beat, beat=500ms -> 持续 ~643ms
                let p = ((t - 2000.0) / 643.0).clamp(0.0, 1.0) as f32;
                (120.0 + 180.0 * p, 384.0 - 90.0, true)
            } else {
                (300.0, 384.0 - 90.0, false)
            };
            hr_frames.push(mk_frame(t, x, y, left, false));
        }

        let tmp_hr_hd_dt =
            std::env::temp_dir().join(format!("aria-hr-adapt-{}.osr", std::process::id()));
        std::fs::write(
            &tmp_hr_hd_dt,
            build_osr_bytes(&hr_frames, hr_hd_dt, 20240101, "hrplayer"),
        )
        .unwrap();

        // 1) follow = true, track_mods = 0：HR|HD|DT 回放保留自身 Mods，rate = 1.5，不翻转 Y
        let kept = load_replay_content(
            &map_text,
            &tmp_hr_hd_dt,
            false,
            true,
            0,
            VisualMods::default(),
            false,
        )
        .unwrap();
        assert_eq!(kept.effective_mods, hr_hd_dt);
        assert!((kept.game_data.rate - 1.5).abs() < 1e-6);
        assert!(kept.game_data.mods.hard_rock);
        assert!(kept.game_data.hidden);
        let c_kept = game::cursor_at(&kept.game_data, 1010.0);
        assert!(
            (c_kept.y - (384.0 - 60.0)).abs() < 2.0,
            "expected HR Y {}, got {}",
            384.0 - 60.0,
            c_kept.y
        );
        assert_eq!(kept.game_data.judgement_counts_at(10_000.0)[3], 0);

        // 1b) follow = false, track_mods = 0（NM）：强制剥离全部回放 Mods 变为纯 NM，并垂直翻转 Y
        let force_nm = load_replay_content(
            &map_text,
            &tmp_hr_hd_dt,
            false,
            false,
            0,
            VisualMods::default(),
            false,
        )
        .unwrap();
        assert_eq!(force_nm.effective_mods, 0);
        assert!((force_nm.game_data.rate - 1.0).abs() < 1e-6);
        assert!(!force_nm.game_data.mods.hard_rock);
        assert!(!force_nm.game_data.hidden);
        let c_nm = game::cursor_at(&force_nm.game_data, 1010.0);
        assert!(
            (c_nm.y - 60.0).abs() < 2.0,
            "expected forced NM flipped Y 60.0, got {}",
            c_nm.y
        );
        assert_eq!(force_nm.game_data.judgement_counts_at(10_000.0)[3], 0);

        // 2) track_mods = DT on HR|HD|DT（auto_fix = false）：剥离 HR，保留 HD，套用 DT，垂直翻转 Y
        let strip_hr_raw = load_replay_content(
            &map_text,
            &tmp_hr_hd_dt,
            false,
            true,
            legacy_bits::DOUBLETIME,
            VisualMods::default(),
            false,
        )
        .unwrap();
        assert_eq!(
            strip_hr_raw.effective_mods,
            legacy_bits::HIDDEN | legacy_bits::DOUBLETIME
        );
        assert!((strip_hr_raw.game_data.rate - 1.5).abs() < 1e-6);
        assert!(!strip_hr_raw.game_data.mods.hard_rock);
        assert!(strip_hr_raw.game_data.hidden);
        let c_flip = game::cursor_at(&strip_hr_raw.game_data, 1010.0);
        assert!(
            (c_flip.y - 60.0).abs() < 2.0,
            "expected flipped upright Y 60.0, got {}",
            c_flip.y
        );
        assert_eq!(strip_hr_raw.game_data.judgement_counts_at(10_000.0)[3], 0);

        // 3) track_mods = DT on HR|HD|DT（auto_fix = true）：剥离 HR，翻转 Y，修复至 0 Miss / 0 SB / 100% SS
        let strip_hr_fixed = load_replay_content(
            &map_text,
            &tmp_hr_hd_dt,
            true,
            true,
            legacy_bits::DOUBLETIME,
            VisualMods::default(),
            false,
        )
        .unwrap();
        assert_eq!(
            strip_hr_fixed.effective_mods,
            legacy_bits::HIDDEN | legacy_bits::DOUBLETIME
        );
        let st = strip_hr_fixed.stats.unwrap();
        assert_eq!(st.fixed_miss, 0);
        assert_eq!(st.fixed_sb, 0);
        assert_eq!(st.fixed_100, 0);
        assert_eq!(st.fixed_50, 0);
        assert_eq!(st.fixed_300, 3);
        let _ = std::fs::remove_file(&tmp_hr_hd_dt);

        // 4) track_mods = HR|DT on HR：保留 HR，叠加 +DT，不翻转 Y
        let tmp_hr =
            std::env::temp_dir().join(format!("aria-hr-add-dt-{}.osr", std::process::id()));
        std::fs::write(
            &tmp_hr,
            build_osr_bytes(&hr_frames, legacy_bits::HARDROCK, 20240101, "hr1x"),
        )
        .unwrap();
        let hr_to_hrdt = load_replay_content(
            &map_text,
            &tmp_hr,
            false,
            true,
            legacy_bits::HARDROCK | legacy_bits::DOUBLETIME,
            VisualMods::default(),
            false,
        )
        .unwrap();
        let _ = std::fs::remove_file(&tmp_hr);
        assert_eq!(
            hr_to_hrdt.effective_mods,
            legacy_bits::HARDROCK | legacy_bits::DOUBLETIME
        );
        assert!((hr_to_hrdt.game_data.rate - 1.5).abs() < 1e-6);
        assert!(hr_to_hrdt.game_data.mods.hard_rock);
        let c_hrdt = game::cursor_at(&hr_to_hrdt.game_data, 1010.0);
        assert!((c_hrdt.y - (384.0 - 60.0)).abs() < 2.0);
        assert_eq!(hr_to_hrdt.game_data.judgement_counts_at(10_000.0)[3], 0);

        // 5) track_mods = HR on NoMod：叠加 +HR 并翻转 Y，auto_fix = true 达成 0 Miss / 0 SB
        let nomod_frames: Vec<ReplayFrame> = hr_frames
            .into_iter()
            .map(|mut f| {
                f.position.1 = 384.0 - f.position.1;
                f
            })
            .collect();
        let tmp_nm = std::env::temp_dir().join(format!("aria-nm-to-hr-{}.osr", std::process::id()));
        std::fs::write(&tmp_nm, build_osr_bytes(&nomod_frames, 0, 20240101, "nmplayer")).unwrap();
        let nm_to_hr_raw = load_replay_content(
            &map_text,
            &tmp_nm,
            false,
            true,
            legacy_bits::HARDROCK,
            VisualMods::default(),
            false,
        )
        .unwrap();
        assert_eq!(nm_to_hr_raw.effective_mods, legacy_bits::HARDROCK);
        assert!(nm_to_hr_raw.game_data.mods.hard_rock);
        let c_nm_hr = game::cursor_at(&nm_to_hr_raw.game_data, 1010.0);
        assert!(
            (c_nm_hr.y - (384.0 - 60.0)).abs() < 2.0,
            "expected upright->HR flipped Y {}, got {}",
            384.0 - 60.0,
            c_nm_hr.y
        );
        assert_eq!(nm_to_hr_raw.game_data.judgement_counts_at(10_000.0)[3], 0);

        let nm_to_hr_fixed = load_replay_content(
            &map_text,
            &tmp_nm,
            true,
            true,
            legacy_bits::HARDROCK,
            VisualMods::default(),
            false,
        )
        .unwrap();
        let _ = std::fs::remove_file(&tmp_nm);
        let st_nm = nm_to_hr_fixed.stats.unwrap();
        assert_eq!(st_nm.fixed_miss, 0);
        assert_eq!(st_nm.fixed_sb, 0);
    }

    #[test]
    fn dt_replay_strips_to_ht_when_track_requests_ht() {
        let map_text = base_map(
            "120,192,1000,1,0,0:0:0:0:\n\
             260,192,1500,1,0,0:0:0:0:",
        );
        let mut frames = Vec::new();
        for i in 0..=120 {
            let t = 800.0 + i as f64 * 10.0;
            let (x, left) = if t < 1000.0 {
                (120.0, false)
            } else if t < 1040.0 {
                (120.0, true)
            } else if t < 1500.0 {
                let p = ((t - 1040.0) / 460.0).clamp(0.0, 1.0) as f32;
                (120.0 + 140.0 * p, false)
            } else if t < 1540.0 {
                (260.0, true)
            } else {
                (260.0, false)
            };
            frames.push(mk_frame(t, x, 192.0, left, false));
        }
        let tmp = std::env::temp_dir().join(format!("aria-dt-to-ht-{}.osr", std::process::id()));
        std::fs::write(
            &tmp,
            build_osr_bytes(&frames, legacy_bits::DOUBLETIME, 20240101, "dtplayer"),
        )
        .unwrap();
        let loaded = load_replay_content(
            &map_text,
            &tmp,
            false,
            true,
            legacy_bits::HALFTIME,
            VisualMods::default(),
            false,
        )
        .unwrap();
        let forced_nm = load_replay_content(
            &map_text,
            &tmp,
            false,
            false,
            0,
            VisualMods::default(),
            false,
        )
        .unwrap();
        let _ = std::fs::remove_file(&tmp);

        assert_eq!(loaded.effective_mods, legacy_bits::HALFTIME);
        assert!((loaded.game_data.rate - 0.75).abs() < 1e-6);
        assert!(loaded.game_data.mods.half_time);
        assert!(!loaded.game_data.mods.double_time);
        assert_eq!(loaded.game_data.judgement_counts_at(10_000.0)[3], 0);

        assert_eq!(forced_nm.effective_mods, 0);
        assert!((forced_nm.game_data.rate - 1.0).abs() < 1e-6);
        assert!(!forced_nm.game_data.mods.double_time);
        assert_eq!(forced_nm.game_data.judgement_counts_at(10_000.0)[3], 0);
    }

    #[test]
    fn nomod_replay_adopts_track_speed_mod_as_second_candidate() {
        let map_text = base_map(
            "120,192,1000,1,0,0:0:0:0:\n\
             260,192,1500,1,0,0:0:0:0:",
        );
        let mut frames = Vec::new();
        for i in 0..=120 {
            let t = 800.0 + i as f64 * 10.0;
            let (x, left) = if t < 1000.0 {
                (120.0, false)
            } else if t < 1040.0 {
                (120.0, true)
            } else if t < 1500.0 {
                let p = ((t - 1040.0) / 460.0).clamp(0.0, 1.0) as f32;
                (120.0 + 140.0 * p, false)
            } else if t < 1540.0 {
                (260.0, true)
            } else {
                (260.0, false)
            };
            frames.push(mk_frame(t, x, 192.0, left, false));
        }

        // NoMod 回放在曲目带 DT / HT 时自动套用变速 Mod
        let tmp_nm = std::env::temp_dir().join(format!("aria-nm-speed-{}.osr", std::process::id()));
        std::fs::write(&tmp_nm, build_osr_bytes(&frames, 0, 20240101, "nmplayer")).unwrap();
        let as_dt = load_replay_content(
            &map_text,
            &tmp_nm,
            false,
            true,
            legacy_bits::DOUBLETIME,
            VisualMods::default(),
            false,
        )
        .unwrap();
        let as_ht = load_replay_content(
            &map_text,
            &tmp_nm,
            false,
            true,
            legacy_bits::HALFTIME,
            VisualMods::default(),
            false,
        )
        .unwrap();
        let _ = std::fs::remove_file(&tmp_nm);

        assert_eq!(as_dt.effective_mods, legacy_bits::DOUBLETIME);
        assert!((as_dt.game_data.rate - 1.5).abs() < 1e-6);
        assert_eq!(as_dt.game_data.judgement_counts_at(10_000.0)[3], 0);

        assert_eq!(as_ht.effective_mods, legacy_bits::HALFTIME);
        assert!((as_ht.game_data.rate - 0.75).abs() < 1e-6);
        assert_eq!(as_ht.game_data.judgement_counts_at(10_000.0)[3], 0);

        // 原生 DT 回放在曲目无玩法 Mod 且遵循回放 Mods 开启时保持 DT
        let tmp_dt = std::env::temp_dir().join(format!("aria-dt-keep-{}.osr", std::process::id()));
        std::fs::write(
            &tmp_dt,
            build_osr_bytes(&frames, legacy_bits::DOUBLETIME, 20240101, "dtplayer"),
        )
        .unwrap();
        let keep_dt = load_replay_content(
            &map_text,
            &tmp_dt,
            false,
            true,
            0,
            VisualMods::default(),
            false,
        )
        .unwrap();
        let _ = std::fs::remove_file(&tmp_dt);
        assert_eq!(keep_dt.effective_mods, legacy_bits::DOUBLETIME);
        assert!((keep_dt.game_data.rate - 1.5).abs() < 1e-6);
    }

}
