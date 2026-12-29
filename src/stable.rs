//! osu!stable 曲库:
//! `osu!.db` 提供谱面全量数据(元数据 / 星级 / 时长 / 文件夹与 .osu 文件名),
//! `collection.db` 提供收藏夹(MD5 列表)。曲目直接按
//! `Songs\<folder>\<难度>.osu` 完整路径播放 —— 目录本身就是解包形态,
//! 无需物化复制。
//!
//! 数据目录检测:注册表 `HKCU\Software\osu!` 的 `path` 值 >
//! `%LOCALAPPDATA%\osu!` > 各固定盘根下的 `osu!` 目录;以 `osu!.db`
//! 存在为准。

use crate::lazer::{
    declared_background, image_data_url, is_sb_video_name, pick_cover_file, LazerBeatmap,
    LazerCollection, LazerFile, LazerLibrary, LazerSet, LocalReplay,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// 用户手动指定的 stable 安装目录;None = 自动检测。
static CUSTOM_DIR: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

/// 设置(或清除,None = 回自动检测)手动 stable 目录;要求目录内有 osu!.db。
pub fn set_custom_stable_dir(dir: Option<&Path>) -> Result<(), String> {
    let mut slot = CUSTOM_DIR.lock().map_err(|_| "配置锁中毒".to_string())?;
    *slot = None;
    if let Some(dir) = dir {
        if !dir.join("osu!.db").is_file() {
            return Err(format!("所选目录中没有 osu!.db:{}", dir.display()));
        }
        *slot = Some(dir.to_path_buf());
    }
    Ok(())
}

pub fn custom_stable_dir() -> Option<PathBuf> {
    CUSTOM_DIR.lock().ok().and_then(|s| s.clone())
}

/// stable 安装根目录(含 osu!.db 与 Songs/);手动指定优先。
pub fn stable_root() -> Option<PathBuf> {
    if let Some(dir) = custom_stable_dir() {
        return dir.join("osu!.db").is_file().then_some(dir);
    }
    stable_root_auto()
}

#[cfg(windows)]
fn stable_root_auto() -> Option<PathBuf> {
    // 注册表 path(安装器写入;卸载残留只有 UninstallID 时不算)
    if let Ok(key) = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER)
        .open_subkey_with_flags("Software\\osu!", winreg::enums::KEY_QUERY_VALUE)
    {
        if let Ok(path) = key.get_value::<String, _>("path") {
            let p = PathBuf::from(&path);
            if p.join("osu!.db").is_file() {
                return Some(p);
            }
        }
    }
    // 默认安装位置
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let p = PathBuf::from(local).join("osu!");
        if p.join("osu!.db").is_file() {
            return Some(p);
        }
    }
    // 各固定盘根的 osu! 目录(自定义安装的常见摆法)
    for letter in b'C'..=b'Z' {
        let p = PathBuf::from(format!("{}:\\osu!", letter as char));
        if p.join("osu!.db").is_file() {
            return Some(p);
        }
    }
    None
}

/// Linux:osu!stable 只能跑在 Wine/Proton 里,没有注册表可查。
/// 依次探测显式环境变量、Wine 前缀里的常见安装位置、osu-wine 脚本
/// 的默认目录;都不中就靠设置里的"手动指定 stable 目录"。
#[cfg(not(windows))]
fn stable_root_auto() -> Option<PathBuf> {
    let ok = |p: PathBuf| p.join("osu!.db").is_file().then_some(p);

    if let Some(dir) = std::env::var_os("OSU_STABLE_DIR") {
        if let Some(p) = ok(PathBuf::from(dir)) {
            return Some(p);
        }
    }

    let home = std::env::var_os("HOME").map(PathBuf::from)?;

    // osu-wine / 手工解包的常见摆法
    for p in [
        home.join("osu!"),
        home.join("osu"),
        home.join(".local/share/osu-wine/osu!"),
        home.join(".local/share/osu-wine/osu"),
        home.join("Games/osu!"),
    ] {
        if let Some(p) = ok(p) {
            return Some(p);
        }
    }

    // Wine 前缀:drive_c/users/<user>/AppData/Local/osu! 与 drive_c/osu!
    let mut prefixes: Vec<PathBuf> = Vec::new();
    for var in ["WINEPREFIX", "STEAM_COMPAT_DATA_PATH"] {
        if let Some(v) = std::env::var_os(var) {
            prefixes.push(PathBuf::from(v));
        }
    }
    prefixes.push(home.join(".wine"));
    if let Ok(rd) = std::fs::read_dir(home.join(".local/share/wineprefixes")) {
        for e in rd.flatten() {
            prefixes.push(e.path());
        }
    }
    if let Ok(rd) = std::fs::read_dir(home.join(".local/share/lutris/prefixes")) {
        for e in rd.flatten() {
            prefixes.push(e.path());
        }
    }
    for prefix in prefixes {
        let drive_c = prefix.join("drive_c");
        if let Some(p) = ok(drive_c.join("osu!")) {
            return Some(p);
        }
        if let Ok(users) = std::fs::read_dir(drive_c.join("users")) {
            for u in users.flatten() {
                let local = u.path().join("AppData/Local/osu!");
                if let Some(p) = ok(local) {
                    return Some(p);
                }
            }
        }
    }
    None
}

/// `osu!.db` 的 RankedStatus 收成和 lazer 一样的 `BeatmapOnlineStatus`。
///
/// 库里 pending、wip、graveyard 是同一个字节,分不开,都显示成 pending。
/// unknown 和 unsubmitted 没有对应徽章。
fn stable_status(status: osu_db::listing::RankedStatus) -> i32 {
    use osu_db::listing::RankedStatus::*;
    match status {
        Ranked => 1,
        Approved => 2,
        Qualified => 3,
        Loved => 4,
        PendingWipGraveyard => 0,
        Unknown | Unsubmitted => -3,
    }
}

/// 无 Mod 星级(osu!.db 星级表按 ModSet 位掩码存,0 = NM)。
fn nomod_star(ratings: &[(osu_db::ModSet, f64)]) -> f64 {
    ratings
        .iter()
        .find(|(m, _)| m.0 == 0)
        .map(|(_, r)| *r)
        .unwrap_or(0.0)
}

/// BPM:未继承(green)timing point 在 osu!.db 里 ms_per_beat 为正
/// (继承点为负的百分比),BPM = 60000 / ms;多段取最大值。
fn bpm_max(timing_points: &[osu_db::listing::TimingPoint]) -> f64 {
    timing_points
        .iter()
        .filter(|tp| tp.bpm > 0.0)
        .map(|tp| 60_000.0 / tp.bpm)
        .fold(0.0, f64::max)
}

/// 解析 stable 曲库:osu!.db 全量 → 按文件夹聚合谱面集(只保留 osu!
/// standard 难度),folder 目录必须真实存在;.osu 文件按 sha2 字段携带
/// 文件名(md5 照实填充,收藏夹关联用)。collection.db 收藏夹与 lazer
/// 同构(name + md5 序列)。
pub fn library(root: &Path) -> Result<LazerLibrary, String> {
    let started = std::time::Instant::now();
    let songs = root.join("Songs");
    let listing = osu_db::listing::Listing::from_file(root.join("osu!.db"))
        .map_err(|e| format!("解析 osu!.db 失败：{e}"))?;

    // 文件夹聚合(osu!.db 顺序即导入顺序,同文件夹难度保持库内顺序)
    struct Acc {
        artist: String,
        artist_unicode: String,
        title: String,
        title_unicode: String,
        creator: String,
        online_id: i64,
        tags: String,
        source: String,
        beatmaps: Vec<LazerBeatmap>,
    }
    let mut folders: HashMap<String, Acc> = HashMap::new();
    let mut order: Vec<String> = Vec::new(); // 首次出现的文件夹序,保住曲库排序
    for b in &listing.beatmaps {
        if b.mode != osu_db::Mode::Standard {
            continue;
        }
        let (Some(folder), Some(file)) = (&b.folder_name, &b.file_name) else { continue };
        let acc = folders.entry(folder.clone()).or_insert_with(|| {
            order.push(folder.clone());
            Acc {
                artist: b.artist_ascii.clone().unwrap_or_default(),
                artist_unicode: b.artist_unicode.clone().unwrap_or_default(),
                title: b.title_ascii.clone().unwrap_or_default(),
                title_unicode: b.title_unicode.clone().unwrap_or_default(),
                creator: b.creator.clone().unwrap_or_default(),
                online_id: b.beatmapset_id as i64,
                tags: b.tags.clone().unwrap_or_default(),
                source: b.song_source.clone().unwrap_or_default(),
                beatmaps: Vec::new(),
            }
        });
        // 上架编号只信非零值:首难度的 beatmapset_id 可能为 0(未上架
        // 本地图),后续难度带合法 ID 时补上,排序键不会恒卡在 0
        if acc.online_id <= 0 && b.beatmapset_id > 0 {
            acc.online_id = b.beatmapset_id as i64;
        }
        acc.beatmaps.push(LazerBeatmap {
            sha2: file.clone(), // stable:难度 .osu 文件名(集合内唯一)
            md5: b.hash.clone().unwrap_or_default(),
            name: b.difficulty_name.clone().unwrap_or_default(),
            ruleset: "osu".to_string(),
            star_rating: nomod_star(&b.std_ratings),
            length_ms: b.total_time as f64,
            ar: b.approach_rate as f64,
            cs: b.circle_size as f64,
            od: b.overall_difficulty as f64,
            hp: b.hp_drain as f64,
            bpm: bpm_max(&b.timing_points),
            online_id: b.beatmap_id as i64,
            status: stable_status(b.status),
        });
    }

    // 组装谱面集:目录必须存在,图片文件列出供封面挑选(并行 stat)
    let mut sets: Vec<LazerSet> = Vec::with_capacity(order.len());
    let mut missing = 0usize;
    {
        let mut prepared: Vec<(String, Acc, PathBuf)> = Vec::new();
        for folder in order {
            if let Some(acc) = folders.remove(&folder) {
                let dir = songs.join(&folder);
                if !dir.is_dir() || acc.beatmaps.is_empty() {
                    missing += 1;
                    continue;
                }
                prepared.push((folder, acc, dir));
            }
        }
        let chunk = prepared.len().div_ceil(
            std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).clamp(1, 8),
        );
        let threads = std::thread::scope(|scope| {
            let handles: Vec<_> = prepared
                .chunks_mut(chunk)
                .map(|chunk| {
                    scope.spawn(|| {
                        let mut out = Vec::new();
                        for (folder, acc, dir) in chunk.iter_mut() {
                            let mut files = Vec::new();
                            // SB/视频标记与图片清单一趟判定(同一次 read_dir,
                            // 零额外 I/O)
                            let mut sb_video = false;
                            if let Ok(entries) = std::fs::read_dir(&*dir) {
                                for e in entries.flatten() {
                                    let name = e.file_name().to_string_lossy().into_owned();
                                    let lower = name.to_ascii_lowercase();
                                    if [".jpg", ".jpeg", ".png", ".webp"].iter().any(|x| lower.ends_with(x)) {
                                        let size = e.metadata().map(|m| m.len()).unwrap_or(0);
                                        if size > 0 {
                                            files.push(LazerFile { filename: name, hash: String::new(), size });
                                        }
                                    } else if is_sb_video_name(&name) {
                                        sb_video = true;
                                    }
                                }
                            }
                            // stable 无导入时间记录,用谱面集目录 mtime 近似
                            let date_added_ms = std::fs::metadata(&*dir)
                                .and_then(|m| m.modified())
                                .ok()
                                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                                .map(|d| d.as_millis() as i64)
                                .unwrap_or(0);
                            out.push(LazerSet {
                                id: folder.clone(),
                                online_id: acc.online_id,
                                status: acc.beatmaps.first().map(|b| b.status).unwrap_or(-3),
                                date_added_ms,
                                artist: std::mem::take(&mut acc.artist),
                                artist_unicode: std::mem::take(&mut acc.artist_unicode),
                                title: std::mem::take(&mut acc.title),
                                title_unicode: std::mem::take(&mut acc.title_unicode),
                                creator: std::mem::take(&mut acc.creator),
                                tags: std::mem::take(&mut acc.tags),
                                source: std::mem::take(&mut acc.source),
                                root: Some(dir.to_string_lossy().into_owned()),
                                sb_video,
                                beatmaps: std::mem::take(&mut acc.beatmaps),
                                files,
                            });
                        }
                        out
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap_or_default()).collect::<Vec<Vec<LazerSet>>>()
        });
        for part in threads {
            sets.extend(part);
        }
    }

    // collection.db 收藏夹(name + md5 序列,与 lazer 同构;去重)
    let mut collections: Vec<LazerCollection> = Vec::new();
    if let Ok(list) = osu_db::collection::CollectionList::from_file(root.join("collection.db")) {
        for c in list.collections {
            let name = c.name.unwrap_or_default();
            if name.is_empty() {
                continue;
            }
            let mut md5s: Vec<String> = Vec::new();
            for hash in c.beatmap_hashes.iter().flatten() {
                if !md5s.contains(hash) {
                    md5s.push(hash.clone());
                }
            }
            collections.push(LazerCollection { name, md5s });
        }
    }
    collections.sort_by_key(|c| !c.name.eq_ignore_ascii_case("favourites"));

    let replays = discover_replays(root);
    let total_replays: usize = replays.values().map(|v| v.len()).sum();
    log::info!(
        "stable 曲库:{} 个谱面集({} 个目录缺失)/ {} 个收藏夹 / {} 条回放({:.2}s)",
        sets.len(),
        missing,
        collections.len(),
        total_replays,
        started.elapsed().as_secs_f64()
    );
    Ok(LazerLibrary { sets, collections, skins: Vec::new(), replays })
}

/// 扫描 osu!stable 本地回放：`Data/r/<md5>-<ticks>.osr`（优先与 `scores.db` 关联元数据）
/// 以及 `Replays/*.osr`（上限 2000 个）。键为小写 `beatmap_md5`。
fn discover_replays(root: &Path) -> HashMap<String, Vec<LocalReplay>> {
    use std::collections::HashSet;

    const DOTNET_UNIX_EPOCH_SECS: i64 = 62_135_596_800;
    const WINDOWS_FILETIME_UNIX_EPOCH_SECS: i64 = 11_644_473_600;
    const MAX_SCAN_FILES: usize = 2000;

    let mut out: HashMap<String, Vec<LocalReplay>> = HashMap::new();
    let mut seen_paths: HashSet<String> = HashSet::new();

    // 1. 收集 Data/r/*.osr 按 md5 分组：(ticks_opt, full_path)
    let mut data_r: HashMap<String, Vec<(Option<i64>, PathBuf)>> = HashMap::new();
    let data_r_dir = root.join("Data").join("r");
    if let Ok(entries) = std::fs::read_dir(&data_r_dir) {
        for e in entries.flatten() {
            let path = e.path();
            let ext_ok = path
                .extension()
                .and_then(|x| x.to_str())
                .is_some_and(|x| x.eq_ignore_ascii_case("osr"));
            if !ext_ok || !path.is_file() {
                continue;
            }
            let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            if let Some((md5_part, tick_part)) = stem.split_once('-') {
                if md5_part.len() == 32 && md5_part.bytes().all(|b| b.is_ascii_hexdigit()) {
                    let ticks = tick_part.parse::<i64>().ok();
                    data_r
                        .entry(md5_part.to_ascii_lowercase())
                        .or_default()
                        .push((ticks, path));
                }
            }
        }
    }

    // 2. 解析 scores.db 并匹配 Data/r/ 下的 .osr 文件
    let mut matched_paths: HashSet<PathBuf> = HashSet::new();
    if let Ok(score_list) = osu_db::score::ScoreList::from_file(root.join("scores.db")) {
        for bm in score_list.beatmaps {
            let Some(md5_raw) = bm.hash else { continue };
            let md5 = md5_raw.to_ascii_lowercase();
            let Some(files) = data_r.get(&md5) else { continue };
            for sc in bm.scores {
                if sc.mode != osu_db::Mode::Standard {
                    continue;
                }
                let mod_bits = sc.mods.bits();
                if mod_bits & crate::replay_repair::UNSUPPORTED_LEGACY_BITS != 0 {
                    continue;
                }
                let sub_ticks = (sc.timestamp.timestamp_subsec_nanos() / 100) as i64;
                let filetime_ticks = sc
                    .timestamp
                    .timestamp()
                    .checked_add(WINDOWS_FILETIME_UNIX_EPOCH_SECS)
                    .map(|s| s * 10_000_000 + sub_ticks);
                let dotnet_ticks = sc
                    .timestamp
                    .timestamp()
                    .checked_add(DOTNET_UNIX_EPOCH_SECS)
                    .map(|s| s * 10_000_000 + sub_ticks);
                let match_ticks = |tt: i64| {
                    files
                        .iter()
                        .find(|(ft, _)| *ft == Some(tt))
                        .or_else(|| {
                            files.iter().find(|(ft, _)| {
                                ft.is_some_and(|v| (v - tt).abs() <= 10_000_000)
                            })
                        })
                        .map(|(_, p)| p)
                };
                let chosen = filetime_ticks
                    .and_then(match_ticks)
                    .or_else(|| dotnet_ticks.and_then(match_ticks));
                let Some(path) = chosen else { continue };
                let path_str = path.to_string_lossy().into_owned();
                if !seen_paths.insert(path_str.clone()) {
                    continue;
                }
                matched_paths.insert(path.clone());
                let total_hits = sc.count_300 as f64 + sc.count_100 as f64 + sc.count_50 as f64 + sc.count_miss as f64;
                let acc = if total_hits > 0.0 {
                    (sc.count_300 as f64 * 300.0 + sc.count_100 as f64 * 100.0 + sc.count_50 as f64 * 50.0)
                        / (total_hits * 300.0)
                } else {
                    0.0
                };
                out.entry(md5.clone()).or_default().push(LocalReplay {
                    path: path_str,
                    player: sc.player_name.unwrap_or_default(),
                    mods: mod_bits,
                    lazer_acronyms: Vec::new(),
                    total_score: sc.score as i64,
                    accuracy: acc,
                    max_combo: sc.max_combo as i32,
                    date_ms: sc.timestamp.timestamp_millis(),
                    is_lazer: false,
                });
            }
        }
    }

    // 3. 补扫未匹配的 Data/r/*.osr 与 Replays/*.osr（仅读头，上限 2000）
    let mut extras: Vec<PathBuf> = data_r
        .into_values()
        .flatten()
        .map(|(_, p)| p)
        .filter(|p| !matched_paths.contains(p))
        .collect();
    let replays_dir = root.join("Replays");
    if let Ok(entries) = std::fs::read_dir(&replays_dir) {
        for e in entries.flatten() {
            let path = e.path();
            let ext_ok = path
                .extension()
                .and_then(|x| x.to_str())
                .is_some_and(|x| x.eq_ignore_ascii_case("osr"));
            if ext_ok && path.is_file() {
                extras.push(path);
            }
        }
    }
    for path in extras.into_iter().take(MAX_SCAN_FILES) {
        let path_str = path.to_string_lossy().into_owned();
        if seen_paths.contains(&path_str) {
            continue;
        }
        let Ok(h) = crate::replay_repair::peek_osr_header(&path) else {
            continue;
        };
        if h.game_mode != 0 || h.mods & crate::replay_repair::UNSUPPORTED_LEGACY_BITS != 0 {
            continue;
        }
        let md5 = h.beatmap_md5.to_ascii_lowercase();
        if md5.is_empty() {
            continue;
        }
        seen_paths.insert(path_str.clone());
        let total_hits = h.count300 as f64 + h.count100 as f64 + h.count50 as f64 + h.misses as f64;
        let acc = if total_hits > 0.0 {
            (h.count300 as f64 * 300.0 + h.count100 as f64 * 100.0 + h.count50 as f64 * 50.0)
                / (total_hits * 300.0)
        } else {
            0.0
        };
        let date_ms = (h.timestamp as i64 / 10_000)
            .saturating_sub(DOTNET_UNIX_EPOCH_SECS * 1000);
        out.entry(md5).or_default().push(LocalReplay {
            path: path_str,
            player: h.player_name,
            mods: h.mods,
            lazer_acronyms: Vec::new(),
            total_score: h.total_score as i64,
            accuracy: acc,
            max_combo: h.max_combo as i32,
            date_ms,
            is_lazer: h.version >= 30_000_001,
        });
    }

    for list in out.values_mut() {
        list.sort_by(|a, b| {
            b.total_score
                .cmp(&a.total_score)
                .then_with(|| b.accuracy.total_cmp(&a.accuracy))
                .then_with(|| b.date_ms.cmp(&a.date_ms))
        });
    }
    out
}

/// stable 谱面集封面:难度 `.osu` 声明的背景图。文件清单只有目录
/// 顶层图片,子目录里的故事板素材不参与;声明路径仍按谱面集目录解析。
pub fn cover_data_url(set: &LazerSet) -> Option<String> {
    let dir = PathBuf::from(set.root.as_deref()?);
    let declared = declared_background(set, |name| std::fs::read_to_string(dir.join(name)).ok());
    if let Some(name) = &declared {
        if let Ok(bytes) = std::fs::read(dir.join(name)) {
            if let Some(url) = image_data_url(&bytes) {
                return Some(url);
            }
        }
    }
    let best = pick_cover_file(&set.files, declared.as_deref())?;
    let bytes = std::fs::read(dir.join(&best.filename)).ok()?;
    image_data_url(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_real_stable() {
        let Some(root) = stable_root() else {
            eprintln!("本机无 osu!stable,跳过");
            return;
        };
        eprintln!("stable: {}", root.display());
        let lib = library(&root).expect("解析失败");
        assert!(!lib.sets.is_empty(), "谱面集为空");
        assert!(lib.sets.iter().all(|s| s.root.is_some()), "root 缺失");
        // 难度 .osu 必须真实存在
        for s in lib.sets.iter().take(50) {
            let dir = PathBuf::from(s.root.as_deref().unwrap());
            for b in &s.beatmaps {
                assert!(dir.join(&b.sha2).is_file(), "缺 .osu: {}", b.sha2);
            }
        }
        let starred = lib.sets.iter().filter(|s| s.beatmaps.iter().any(|b| b.star_rating > 0.0)).count();
        eprintln!("含星级谱面集: {starred}/{} 收藏夹: {}", lib.sets.len(), lib.collections.len());
        // 封面抽查
        let with_cover = lib.sets.iter().find(|s| !s.files.is_empty()).unwrap();
        assert!(cover_data_url(with_cover).is_some(), "封面读取失败");
    }
}

#[cfg(test)]
mod missing_diag {
    use super::*;

    /// 诊断:难度参数(AR/CS/OD/HP/BPM)与 tags 是否从 osu!.db 读出
    /// (Information 卡显示的数据来源)。
    #[test]
    fn dump_stable_params() {
        let Some(root) = stable_root() else { return };
        let lib = library(&root).expect("parse");
        let with_ar = lib.sets.iter().filter(|s| s.beatmaps.iter().any(|b| b.ar > 0.0)).count();
        let with_tags = lib.sets.iter().filter(|s| !s.tags.is_empty()).count();
        eprintln!("=== 含 AR: {with_ar}/{}  含 tags: {with_tags}", lib.sets.len());
        if let Some(set) = lib
            .sets
            .iter()
            .find(|s| !s.tags.is_empty() && s.beatmaps.iter().any(|b| b.ar > 0.0 && b.bpm > 0.0))
        {
            let b = &set.beatmaps[0];
            eprintln!(
                "    {} | {} | ★{:.2} AR{} CS{} OD{} HP{} BPM{} bid={} | tags={}",
                set.title, b.name, b.star_rating, b.ar, b.cs, b.od, b.hp, b.bpm, b.online_id, set.tags
            );
            let with_bid = lib
                .sets
                .iter()
                .filter(|s| s.beatmaps.iter().any(|b| b.online_id > 0))
                .count();
            eprintln!("=== 含 bid 的谱面集: {with_bid}/{}", lib.sets.len());
        }
    }
    /// 全量诊断"部分谱面找不到文件夹/文件":目录存在性、.osu 存在性、
    /// .osu [Events] 声明的 Video 文件存在性。
    #[test]
    fn find_missing_files() {
        let Some(root) = stable_root() else { return };
        let lib = library(&root).expect("parse");
        let mut bad_folder = 0usize;
        let mut bad_osu: Vec<String> = Vec::new();
        let mut bad_video: Vec<String> = Vec::new();
        for set in &lib.sets {
            let Some(r) = &set.root else { continue };
            let dir = PathBuf::from(r);
            if !dir.is_dir() {
                bad_folder += 1;
                continue;
            }
            for b in &set.beatmaps {
                let osu = dir.join(&b.sha2);
                if !osu.is_file() {
                    bad_osu.push(format!("{} | {}", set.title, b.sha2));
                    continue;
                }
                if let Ok(text) = std::fs::read_to_string(&osu) {
                    for line in text.lines() {
                        let line = line.trim();
                        if let Some(rest) = line.strip_prefix("Video,") {
                            let name = rest.splitn(3, ',').nth(2).unwrap_or("").trim().trim_matches('"');
                            if !name.is_empty() && !dir.join(name).is_file() {
                                bad_video.push(format!("{} | {}", set.title, name));
                            }
                        }
                    }
                }
            }
        }
        eprintln!("=== 坏目录: {bad_folder}");
        eprintln!("=== 缺 .osu: {}", bad_osu.len());
        for x in bad_osu.iter().take(8) { eprintln!("    {x}") }
        eprintln!("=== 缺视频文件: {}", bad_video.len());
        for x in bad_video.iter().take(8) { eprintln!("    {x}") }
    }
}
