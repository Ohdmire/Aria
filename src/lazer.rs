//! osu!lazer 曲库:只读解析 client.realm(谱面集 + 收藏夹)。
//! 点播零拷贝:谱面集文件名 → files/ 内容寻址库 blob 实际路径的映射表
//! (manifest)随加载命令直传渲染端,由渲染端按名解析,全程不复制。
//!
//! realm 解析:表加载策略 / RealmNamedFileUsage 解引用 / 收藏夹 md5 →
//! 谱面映射,仅保留 Aria 需要的部分。
//! 数据目录检测:%APPDATA%\osu\storage.ini 的 FullPath 优先(本机 lazer
//! 迁移存储后 client.realm 与 files/ 都在该目录)。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use realm_db_reader::{Group, Link, Realm, Row, Value};
use serde::Serialize;

/// 行数不超过该阈值的表整表全载;超过的表按行懒加载。
const BULK_ROW_LIMIT: usize = 50_000;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LazerFile {
    pub filename: String,
    pub hash: String,
    /// blob 实际大小(解析后 stat;0 = blob 缺失,已过滤)。
    pub size: u64,
}

#[derive(Debug, Default, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LazerBeatmap {
    pub sha2: String,
    pub md5: String,
    /// 难度名(DifficultyName)。
    pub name: String,
    /// 模式短名(osu/taiko/fruits/mania)。
    pub ruleset: String,
    pub star_rating: f64,
    pub length_ms: f64,
    /// 难度参数(class_BeatmapDifficulty;0 = realm 未记录,UI 隐藏)。
    pub ar: f64,
    pub cs: f64,
    pub od: f64,
    pub hp: f64,
    /// BPM(lazer 导入时算好的单值;stable 取未继承 timing point 的最大值)。
    pub bpm: f64,
    /// 在线难度 id(class_Beatmap.OnlineID,未同步的本地谱为 -1/0)。
    pub online_id: i64,
    /// 在线状态(osu! `BeatmapOnlineStatus`):-4 本地修改 / -3 未知 /
    /// -2 graveyard / -1 wip / 0 pending / 1 ranked / 2 approved /
    /// 3 qualified / 4 loved。
    pub status: i32,
}

#[derive(Debug, Default, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LazerSet {
    pub id: String,
    pub online_id: i64,
    /// 列表徽章用的状态,取第一张难度的 `BeatmapOnlineStatus`(与 LazerExporter 一致)。
    #[serde(default)]
    pub status: i32,
    /// 导入 lazer 的时间(class_BeatmapSet.DateAdded,Unix ms;0 = 未记录)。
    /// stable 源用谱面集目录 mtime 近似。曲库默认按此降序(最新导入在前)。
    pub date_added_ms: i64,
    pub artist: String,
    pub artist_unicode: String,
    pub title: String,
    pub title_unicode: String,
    pub creator: String,
    /// 谱面标签(空格分隔;来自 BeatmapMetadata.Tags)。
    pub tags: String,
    /// 来源(BeatmapMetadata.Source,常为空)。
    pub source: String,
    /// stable 源专用:谱面集目录完整路径(目录即物化,直接播放);
    /// lazer 源恒 None。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
    /// 简单判定:谱面集带 storyboard(.osb)或视频文件(只看文件名
    /// 扩展名,不解析 .osu,内嵌 storyboard 检出不到)。曲库过滤用。
    pub sb_video: bool,
    pub beatmaps: Vec<LazerBeatmap>,
    pub files: Vec<LazerFile>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LazerCollection {
    pub name: String,
    /// 收藏顺序的难度 md5 列表(已去重)。
    pub md5s: Vec<String>,
}

/// 本地玩家回放索引项（lazer `class_Score` 或 stable `Data/r` + `Replays/`）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalReplay {
    pub path: String,
    pub player: String,
    pub mods: u32,
    pub lazer_acronyms: Vec<String>,
    pub total_score: i64,
    pub accuracy: f64,
    pub max_combo: i32,
    pub date_ms: i64,
    pub is_lazer: bool,
}

#[derive(Debug, Default, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LazerLibrary {
    pub sets: Vec<LazerSet>,
    pub collections: Vec<LazerCollection>,
    /// 已安装皮肤(class_Skin,含文件清单;内置皮肤无文件列表,不含)。
    pub skins: Vec<LazerSkin>,
    /// 本地回放索引：lazer 以 lowercase `beatmap.sha2` 为键，stable 以 lowercase `beatmap.md5` 为键。
    #[serde(skip_serializing)]
    pub replays: HashMap<String, Vec<LocalReplay>>,
}

/// lazer 已安装皮肤(realm class_Skin):名称 + 文件清单(文件名 →
/// files/ blob)。选中时物化挂载到缓存目录。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LazerSkin {
    pub id: String,
    pub name: String,
    pub creator: String,
    pub files: Vec<LazerFile>,
}

// ---------- 数据目录检测 ----------

/// 用户手动指定的 lazer 数据目录(基础目录,storage.ini FullPath 仍会
/// 解析);None = 自动检测。
static CUSTOM_DIR: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

/// 设置(或清除,None = 回自动检测)手动数据目录。所选目录可直接含
/// client.realm,也可只含 storage.ini(由 FullPath 重定向);按解析后的
/// 实际位置校验,不含 client.realm 则回滚报错。
pub fn set_custom_data_dir(dir: Option<&Path>) -> Result<(), String> {
    let mut slot = CUSTOM_DIR.lock().map_err(|_| "配置锁中毒".to_string())?;
    *slot = None;
    if let Some(dir) = dir {
        let root =
            read_storage_ini_fullpath(&dir.join("storage.ini")).unwrap_or_else(|| dir.to_path_buf());
        if !root.join("client.realm").is_file() {
            return Err(format!("解析后的目录中没有 client.realm:{}", root.display()));
        }
        *slot = Some(dir.to_path_buf());
    }
    Ok(())
}

pub fn custom_data_dir() -> Option<PathBuf> {
    CUSTOM_DIR.lock().ok().and_then(|s| s.clone())
}

/// osu!lazer 数据根:手动指定优先;storage.ini 的 FullPath 无条件优先。
pub fn data_root() -> Option<PathBuf> {
    let base = custom_data_dir().or_else(default_base_dir)?;
    let root = read_storage_ini_fullpath(&base.join("storage.ini")).unwrap_or(base);
    root.join("client.realm").is_file().then_some(root)
}

/// lazer 默认数据目录(未手动指定时)。
#[cfg(windows)]
fn default_base_dir() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(PathBuf::from).map(|appdata| appdata.join("osu"))
}

/// Linux 上 lazer 的默认位置:`$XDG_DATA_HOME/osu`(通常
/// `~/.local/share/osu`);Flatpak 版在 `~/.var/app/sh.ppy.osu/data/osu`。
/// 按顺序取第一个含 client.realm 的。
#[cfg(not(windows))]
fn default_base_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|h| h.join(".local/share")));
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(d) = data_home {
        candidates.push(d.join("osu"));
    }
    if let Some(h) = &home {
        candidates.push(h.join(".var/app/sh.ppy.osu/data/osu"));
        candidates.push(h.join(".osu"));
    }
    candidates
        .into_iter()
        .find(|p| p.join("client.realm").is_file())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share/osu")))
}

pub fn realm_path() -> Option<PathBuf> {
    data_root().map(|root| root.join("client.realm"))
}

fn read_storage_ini_fullpath(storage_ini: &Path) -> Option<PathBuf> {
    use std::io::BufRead;
    for line in std::io::BufReader::new(std::fs::File::open(storage_ini).ok()?).lines().flatten() {
        if let Some(value) = line.strip_prefix("FullPath").and_then(|rest| rest.split('=').nth(1)) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Some(PathBuf::from(trimmed));
            }
        }
    }
    None
}

/// files/ 内容寻址库中的 blob 相对路径:<首字符>/<前两字符>/<hash>。
pub(crate) fn blob_relative_path(hash: &str) -> String {
    if hash.len() >= 2 {
        format!("{}/{}/{}", hash[..1].to_ascii_lowercase(), hash[..2].to_ascii_lowercase(), hash)
    } else {
        hash.to_string()
    }
}

// ---------- realm 解析 ----------

/// 顺序流式读一遍文件,把内容喂进 OS 页缓存(读后即弃)。随机 mmap
/// 单行访问冷启动时逐页硬缺页,预热后全部命中内存。
fn prewarm_pages(path: &Path) {
    let t = std::time::Instant::now();
    let Ok(mut file) = std::fs::File::open(path) else { return };
    use std::io::Read;
    let mut buf = vec![0u8; 1 << 20];
    let mut total = 0usize;
    while let Ok(n) = file.read(&mut buf) {
        if n == 0 {
            break;
        }
        total += n;
    }
    log::info!("realm 预热:{:.1}MB 顺序读({:.0}ms)", total as f64 / 1048576.0, t.elapsed().as_millis());
}

/// 直接只读解析 client.realm:并发读内存映射是安全的,lazer 正在写时
/// 最多读到写入中间态(行级解析对坏行容忍,极少见的解析失败重试即可)。
pub fn parse(realm: &Path) -> Result<LazerLibrary, String> {
    log::info!("解析 realm: {}", realm.display());
    let started = std::time::Instant::now();
    // 顺序预热:File/NamedFileUsage 两张大表走逐行懒加载,合计约 10 万次
    // 随机 mmap 缺页 —— 冷启动(页缓存空、系统忙)时单页可达毫秒级,
    // 实测行解析阶段能拖到 20s+;先把整个文件流式读一遍(几十 MB 顺序
    // 读 <100ms),后续随机访问全部命中 OS 页缓存,冷热表现一致。
    prewarm_pages(realm);
    let opened = Realm::open(realm).map_err(|e| format!("打开 client.realm 失败：{e}"))?;
    let group = opened
        .into_group()
        .map_err(|e| format!("读取 Realm 组失败：{e}"))?;
    let mut store = RowStore::new(&group);
    let mut library = LazerLibrary::default();
    parse_beatmap_sets(&mut store, &mut library)?;
    log::info!("realm 谱面集:{} 个({:.2}s)", library.sets.len(), started.elapsed().as_secs_f64());
    parse_collections(&mut store, &mut library)?;
    log::info!("realm 收藏夹:{} 个(累计 {:.2}s)", library.collections.len(), started.elapsed().as_secs_f64());
    parse_skins(&mut store, &mut library)?;
    log::info!("realm 皮肤:{} 个(累计 {:.2}s)", library.skins.len(), started.elapsed().as_secs_f64());
    // 文件存在性过滤:曲库里留下
    // 的每个谱面集都必须可物化播放,封面也直接用记录的大小。
    let root = realm.parent().unwrap_or(Path::new(""));
    if let Err(e) = parse_scores(&mut store, &mut library, root) {
        log::warn!("realm 回放解析失败（已忽略）: {e}");
    } else {
        let total_replays: usize = library.replays.values().map(|v| v.len()).sum();
        log::info!(
            "realm 回放:{} 条 / {} 张谱面(累计 {:.2}s)",
            total_replays,
            library.replays.len(),
            started.elapsed().as_secs_f64()
        );
    }
    retain_playable(&mut library, root);
    // SB/视频标记:在 retain 过滤后的文件清单上判定(blob 缺失的
    // .osb/视频本来也播不了),纯内存一趟,开销可忽略
    for set in &mut library.sets {
        set.sb_video = set.files.iter().any(|f| is_sb_video_name(&f.filename));
    }
    Ok(library)
}

/// stat 每个 set 文件在 files/ 中的 blob:缺失条目剔除(内容寻址,hash
/// 在即内容在);文件列表或难度 blob 缺失的谱面集整体剔除。files/ 目录
/// 不存在(异常布局)时跳过,保留原始解析结果。约 4 万次 stat 串行在
/// 实测盘上要 20s+(首触扫描),按 CPU 数并行压到秒级。
fn retain_playable(library: &mut LazerLibrary, root: &Path) {
    let files_root = root.join("files");
    if !files_root.is_dir() {
        log::warn!("{} 下没有 files/ 目录,跳过文件存在性过滤", files_root.display());
        return;
    }
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .clamp(1, 8);
    let chunk_size = library.sets.len().div_ceil(threads);
    let started = std::time::Instant::now();
    std::thread::scope(|scope| {
        for chunk in library.sets.chunks_mut(chunk_size) {
            scope.spawn(|| {
                for set in chunk {
                    for file in &mut set.files {
                        // 缺失 blob 与 0 字节文件都是 size 0，必须分开：
                        // 0 字节 wav/mp3/ogg 是谱面作者的静音占位（lazer
                        // `LegacyBeatmapSkin` 命中该文件后不再回退皮肤）。
                        match std::fs::metadata(files_root.join(blob_relative_path(&file.hash))) {
                            Ok(meta) => file.size = meta.len(),
                            Err(_) => file.size = u64::MAX,
                        }
                    }
                    set.files.retain(|f| f.size != u64::MAX && (f.size > 0 || is_sample_filename(&f.filename)));
                    set.beatmaps.retain(|b| set.files.iter().any(|f| f.hash == b.sha2));
                }
            });
        }
    });
    let before = library.sets.len();
    library.sets.retain(|s| !s.files.is_empty() && !s.beatmaps.is_empty());
    log::info!(
        "曲库过滤:{before} → {} 个可播放谱面集({} 个线程,{:.2}s)",
        library.sets.len(),
        threads,
        started.elapsed().as_secs_f64()
    );
}

fn parse_beatmap_sets(store: &mut RowStore<'_>, library: &mut LazerLibrary) -> Result<(), String> {
    for row in store.bulk_rows("class_BeatmapSet")? {
        if matches!(row.get("DeletePending"), Some(Value::Bool(true))) {
            continue;
        }
        let files = resolve_named_files(store, row.get("Files"))?;
        let mut beatmaps = Vec::new();
        if let Some(Value::LinkList(links)) = row.get("Beatmaps") {
            for link in links {
                let Some(beatmap) = store.row(link)? else { continue };
                let sha2 = string_value(beatmap.get("Hash"));
                if sha2.is_empty() || !files.iter().any(|file| file.hash == sha2) {
                    continue;
                }
                // 只保留 osu! 模式:autoplay 渲染器(osu-replay-render)仅支持
                // osu!standard,其他模式点击必失败 —— 直接从曲库剔除
                if ruleset_short_name(store, beatmap.get("Ruleset")) != "osu" {
                    continue;
                }
                // 难度参数(class_BeatmapDifficulty 链接行;Information 卡显示)
                let (ar, cs, od, hp) = match beatmap.get("Difficulty") {
                    Some(Value::Link(link)) => match store.row(&link)? {
                        Some(diff) => (
                            float_value(diff.get("ApproachRate")),
                            float_value(diff.get("CircleSize")),
                            float_value(diff.get("OverallDifficulty")),
                            float_value(diff.get("DrainRate")),
                        ),
                        None => (0.0, 0.0, 0.0, 0.0),
                    },
                    _ => (0.0, 0.0, 0.0, 0.0),
                };
                beatmaps.push(LazerBeatmap {
                    sha2,
                    md5: string_value(beatmap.get("MD5Hash")),
                    name: string_value(beatmap.get("DifficultyName")),
                    ruleset: ruleset_short_name(store, beatmap.get("Ruleset")),
                    star_rating: double_value(beatmap.get("StarRating"), 0.0),
                    length_ms: double_value(beatmap.get("Length"), 0.0),
                    ar,
                    cs,
                    od,
                    hp,
                    bpm: double_value(beatmap.get("BPM"), 0.0),
                    online_id: int_value(beatmap.get("OnlineID"), -1),
                    status: int_value(beatmap.get("Status"), -3) as i32,
                });
            }
        }
        if beatmaps.is_empty() {
            continue;
        }
        // 元数据取第一张难度关联的 BeatmapMetadata(与 lazer 一致)。
        let metadata = row
            .get("Beatmaps")
            .and_then(first_link)
            .and_then(|link| store.row(link).ok().flatten())
            .and_then(|beatmap| match beatmap.get("Metadata") {
                Some(Value::Link(link)) => Some(link.clone()),
                _ => None,
            })
            .and_then(|link| store.row(&link).ok().flatten());
        let (artist, artist_unicode, title, title_unicode, creator, tags, source) = match metadata {
            Some(metadata) => {
                let artist = string_value(metadata.get("Artist"));
                let title = string_value(metadata.get("Title"));
                (
                    artist.clone(),
                    non_empty_or(string_value(metadata.get("ArtistUnicode")), artist),
                    title.clone(),
                    non_empty_or(string_value(metadata.get("TitleUnicode")), title),
                    match metadata.get("Author") {
                        Some(Value::Link(user_link)) => store
                            .row(user_link)
                            .ok()
                            .flatten()
                            .map(|user| string_value(user.get("Username")))
                            .unwrap_or_default(),
                        _ => String::new(),
                    },
                    string_value(metadata.get("Tags")),
                    string_value(metadata.get("Source")),
                )
            }
            None => (
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                String::new(),
            ),
        };
        library.sets.push(LazerSet {
            id: uuid_string(row.get("ID")),
            online_id: int_value(row.get("OnlineID"), -1),
            status: beatmaps.first().map(|b| b.status).unwrap_or(-3),
            date_added_ms: timestamp_ms(row.get("DateAdded")),
            artist,
            artist_unicode,
            title,
            title_unicode,
            creator,
            tags,
            source,
            root: None,
            sb_video: false,
            beatmaps,
            files,
        });
    }
    Ok(())
}

fn parse_collections(store: &mut RowStore<'_>, library: &mut LazerLibrary) -> Result<(), String> {
    for row in store.bulk_rows("class_BeatmapCollection")? {
        let name = string_value(row.get("Name"));
        if name.is_empty() {
            continue;
        }
        let mut md5s: Vec<String> = Vec::new();
        if let Some(Value::List(values)) = row.get("BeatmapMD5Hashes") {
            for value in values {
                if let Value::String(md5) = value {
                    // 同一难度可能被收藏多次,去重
                    if !md5s.contains(md5) {
                        md5s.push(md5.clone());
                    }
                }
            }
        }
        library.collections.push(LazerCollection { name, md5s });
    }
    // lazer 的 "Favourites" 收藏夹固定置顶
    library.collections.sort_by_key(|c| !c.name.eq_ignore_ascii_case("favourites"));
    Ok(())
}

/// 解析已安装皮肤(class_Skin):跳过 DeletePending;无 skin.ini
/// 的(内置 Argon/Triangles 等,无文件列表)不含。文件清单指向 files/
/// 内容寻址 blob,选中时物化挂载。
fn parse_skins(store: &mut RowStore<'_>, library: &mut LazerLibrary) -> Result<(), String> {
    for row in store.bulk_rows("class_Skin")? {
        if matches!(row.get("DeletePending"), Some(Value::Bool(true))) {
            continue;
        }
        let files = resolve_named_files(store, row.get("Files"))?;
        if !files.iter().any(|f| f.filename.eq_ignore_ascii_case("skin.ini")) {
            continue; // 内置皮肤
        }
        library.skins.push(LazerSkin {
            id: uuid_string(row.get("ID")),
            name: string_value(row.get("Name")),
            creator: string_value(row.get("Creator")),
            files,
        });
    }
    library.skins.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    Ok(())
}

/// 解析本地玩家回放（`class_Score`）：仅保留 osu!standard、带有效 `.osr` blob、
/// 且不含自动化/不支持 Mod 的成绩；按 `(total_score desc, accuracy desc, date_ms desc)` 排序。
fn parse_scores(store: &mut RowStore<'_>, library: &mut LazerLibrary, root: &Path) -> Result<(), String> {
    let files_root = root.join("files");
    if !files_root.is_dir() {
        return Ok(());
    }
    let mut rows = Vec::new();
    store.for_each_row("class_Score", |row| {
        if !matches!(row.get("DeletePending"), Some(Value::Bool(true))) {
            rows.push(row);
        }
    })?;
    for row in rows {
        if ruleset_short_name(store, row.get("Ruleset")) != "osu" {
            continue;
        }
        let beatmap_hash = string_value(row.get("BeatmapHash")).to_ascii_lowercase();
        if beatmap_hash.is_empty() {
            continue;
        }
        let files = resolve_named_files(store, row.get("Files"))?;
        let Some(osr) = files
            .iter()
            .find(|f| f.filename.to_ascii_lowercase().ends_with(".osr"))
        else {
            continue;
        };
        let blob_path = files_root.join(blob_relative_path(&osr.hash));
        let ok = std::fs::metadata(&blob_path)
            .map(|m| m.is_file() && m.len() > 0)
            .unwrap_or(false);
        if !ok {
            continue;
        }
        let mods_json = string_value(row.get("Mods"));
        let Some((mods, lazer_acronyms)) =
            crate::replay_repair::legacy_bits_from_lazer_mods_json(&mods_json)
        else {
            continue;
        };
        let player = match row.get("User") {
            Some(Value::Link(user_link)) => store
                .row(user_link)
                .ok()
                .flatten()
                .map(|user| string_value(user.get("Username")))
                .unwrap_or_default(),
            _ => String::new(),
        };
        let total_score = int_value(row.get("TotalScore"), 0);
        let accuracy = double_value(row.get("Accuracy"), 0.0);
        let max_combo = int_value(row.get("MaxCombo"), 0) as i32;
        let date_ms = timestamp_ms(row.get("Date"));
        library.replays.entry(beatmap_hash).or_default().push(LocalReplay {
            path: blob_path.to_string_lossy().into_owned(),
            player,
            mods,
            lazer_acronyms,
            total_score,
            accuracy,
            max_combo,
            date_ms,
            is_lazer: true,
        });
    }
    for list in library.replays.values_mut() {
        list.sort_by(|a, b| {
            b.total_score
                .cmp(&a.total_score)
                .then_with(|| b.accuracy.total_cmp(&a.accuracy))
                .then_with(|| b.date_ms.cmp(&a.date_ms))
        });
    }
    Ok(())
}

/// 文件名是否为 storyboard(.osb)或视频(扩展名大小写不敏感,
/// 不分配)。视频扩展名 = osu! 支持列表(ffmpeg 直读)。
pub(crate) fn is_sb_video_name(name: &str) -> bool {
    const SUFFIXES: [&[u8]; 8] = [b".osb", b".mp4", b".avi", b".flv", b".m4v", b".mov", b".webm", b".wmv"];
    let bytes = name.as_bytes();
    SUFFIXES.iter().any(|suf| {
        bytes.len() >= suf.len()
            && bytes[bytes.len() - suf.len()..]
                .iter()
                .zip(*suf)
                .all(|(a, b)| a.eq_ignore_ascii_case(b))
    })
}

/// 文件名清洗(物化挂载用,同 zip 条目规则)。
pub(crate) fn sanitize_filename(name: &str) -> String {
    let name = name.replace('\\', "/");
    let mut out = String::with_capacity(name.len());
    for seg in name.split('/') {
        if seg == ".." || seg.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push('/');
        }
        out.push_str(&seg.replace([':', '*', '?', '"', '<', '>', '|'], "_"));
    }
    out
}

/// 物化挂载 realm 皮肤:files/ blob → 缓存目录内的普通文件名(幂等,
/// 大小一致跳过)。之后渲染端按目录直接使用。
pub fn mount_skin(root: &Path, skin: &LazerSkin, cache: &Path) -> Result<PathBuf, String> {
    let dir_name = sanitize_filename(&skin.name);
    let dir = if dir_name.is_empty() { cache.to_path_buf() } else { cache.join(&dir_name) };
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建皮肤缓存目录失败:{e}"))?;
    for f in &skin.files {
        let blob = root.join("files").join(blob_relative_path(&f.hash));
        let target = dir.join(sanitize_filename(&f.filename));
        let cached = std::fs::metadata(&target)
            .map(|m| m.len() == std::fs::metadata(&blob).map(|b| b.len()).unwrap_or(u64::MAX))
            .unwrap_or(false);
        if cached {
            continue;
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("创建皮肤子目录失败:{e}"))?;
        }
        std::fs::copy(&blob, &target)
            .map_err(|e| format!("挂载皮肤文件 {} 失败:{e}", f.filename))?;
    }
    Ok(dir)
}

/// 谱面集封面。osu! 选歌卡用的是难度 `[Events]` 声明的背景图
/// (`0,0,"bg.jpg"`),不是目录里最大的那张——故事板素材(MariannE 的
/// `SB\blackbroke4.png`)经常比封面更大。声明的文件找不到时,退回
/// 最大的非 `sb/` 图片,再退回最大的图片。
pub fn cover_data_url(root: &Path, set: &LazerSet) -> Option<String> {
    let declared = declared_background(set, |sha2| {
        std::fs::read_to_string(root.join("files").join(blob_relative_path(sha2))).ok()
    });
    let best = pick_cover_file(&set.files, declared.as_deref())?;
    let bytes = std::fs::read(root.join("files").join(blob_relative_path(&best.hash))).ok()?;
    image_data_url(&bytes)
}

/// `[Events]` 第一条背景事件的文件名。路径可含逗号(引号包裹);
/// 无引号时取到下一个逗号。只认 Events 节,避开 `[HitObjects]` 里
/// 同样以 `0,0,` 开头的物件行。
pub fn background_filename(osu_text: &str) -> Option<String> {
    let text = osu_text.strip_prefix('\u{feff}').unwrap_or(osu_text);
    let mut in_events = false;
    for raw in text.lines() {
        let line = raw.trim().trim_end_matches('\r');
        if line.is_empty() || line.starts_with("//") {
            continue;
        }
        if let Some(header) = line.strip_prefix('[') {
            in_events = header.trim_end_matches(']').eq_ignore_ascii_case("Events");
            continue;
        }
        if !in_events {
            continue;
        }
        let Some(rest) = line.strip_prefix("0,0,") else { continue };
        let rest = rest.trim();
        let name = if let Some(inner) = rest.strip_prefix('"') {
            inner.split('"').next().unwrap_or("").trim()
        } else {
            rest.split(',').next().unwrap_or("").trim()
        };
        if !name.is_empty() {
            return Some(name.to_string());
        }
    }
    None
}

/// 按难度顺序找第一张能解析出背景文件名的 .osu。`read_osu` 读失败则跳过。
pub fn declared_background(set: &LazerSet, mut read_osu: impl FnMut(&str) -> Option<String>) -> Option<String> {
    for beatmap in &set.beatmaps {
        let Some(text) = read_osu(&beatmap.sha2) else { continue };
        if let Some(name) = background_filename(&text) {
            return Some(name);
        }
    }
    None
}

fn is_image_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [".jpg", ".jpeg", ".png", ".webp"].iter().any(|ext| lower.ends_with(ext))
}

fn norm_path(name: &str) -> String {
    name.replace('\\', "/").to_ascii_lowercase()
}

/// 故事板素材目录。这些图经常比谱面背景更大,不能当封面。
fn is_storyboard_asset(name: &str) -> bool {
    let path = norm_path(name);
    path.starts_with("sb/") || path.starts_with("storyboard/")
}

/// 从文件清单里挑封面。`declared` 是 .osu 背景文件名。
pub fn pick_cover_file<'a>(files: &'a [LazerFile], declared: Option<&str>) -> Option<&'a LazerFile> {
    let images: Vec<&LazerFile> = files.iter().filter(|f| f.size > 0 && is_image_name(&f.filename)).collect();
    if let Some(name) = declared {
        let want = norm_path(name);
        if let Some(file) = images.iter().copied().find(|f| norm_path(&f.filename) == want) {
            return Some(file);
        }
        let base = want.rsplit('/').next().unwrap_or(want.as_str());
        let same_base: Vec<&LazerFile> = images
            .iter()
            .copied()
            .filter(|f| norm_path(&f.filename).rsplit('/').next() == Some(base))
            .collect();
        if let Some(file) = same_base.iter().copied().find(|f| !is_storyboard_asset(&f.filename)) {
            return Some(file);
        }
        if let Some(file) = same_base.into_iter().next() {
            return Some(file);
        }
    }
    images
        .iter()
        .copied()
        .filter(|f| !is_storyboard_asset(&f.filename))
        .max_by_key(|f| f.size)
        .or_else(|| images.into_iter().max_by_key(|f| f.size))
}

pub fn image_data_url(bytes: &[u8]) -> Option<String> {
    use base64::Engine as _;
    let mime = if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        "image/png"
    } else if bytes.starts_with(&[0xFF, 0xD8]) {
        "image/jpeg"
    } else if bytes.starts_with(b"RIFF") && bytes.len() > 11 && &bytes[8..12] == b"WEBP" {
        "image/webp"
    } else {
        return None;
    };
    Some(format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes)))
}

// ---------- 谱面集点播(零拷贝) ----------

/// 谱面集难度 blob 的实际路径(点播的 .osu 直接传给渲染端)。
pub fn beatmap_blob(root: &Path, sha2: &str) -> PathBuf {
    root.join("files").join(blob_relative_path(sha2))
}

/// 谱面采样扩展名。0 字节的这些文件是静音占位，必须留在文件表里。
fn is_sample_filename(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [".wav", ".mp3", ".ogg"].iter().any(|ext| lower.ends_with(ext))
}

fn non_empty_or(value: String, fallback: String) -> String {
    if value.is_empty() { fallback } else { value }
}

fn first_link<'a>(value: &'a Value) -> Option<&'a Link> {
    match value {
        Value::LinkList(links) => links.first(),
        _ => None,
    }
}

fn string_value(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(value)) => value.clone(),
        _ => String::new(),
    }
}

fn int_value(value: Option<&Value>, fallback: i64) -> i64 {
    match value {
        Some(Value::Int(value)) => *value,
        _ => fallback,
    }
}

fn double_value(value: Option<&Value>, fallback: f64) -> f64 {
    match value {
        Some(Value::Double(value)) => *value,
        _ => fallback,
    }
}

/// realm 单精度列(AR/CS/OD/HP 存为 Float)。
fn float_value(value: Option<&Value>) -> f64 {
    match value {
        Some(Value::Float(value)) => *value as f64,
        _ => 0.0,
    }
}

/// realm 时间值 → Unix ms(realm Timestamp 为 chrono DateTime<Utc>)。
fn timestamp_ms(value: Option<&Value>) -> i64 {
    match value {
        Some(Value::Timestamp(t)) => t.timestamp_millis(),
        _ => 0,
    }
}

fn uuid_string(value: Option<&Value>) -> String {
    match value {
        Some(Value::Uuid(bytes)) => bytes.iter().map(|b| format!("{b:02x}")).collect(),
        _ => String::new(),
    }
}

fn ruleset_short_name(store: &mut RowStore<'_>, value: Option<&Value>) -> String {
    let link = match value {
        Some(Value::Link(link)) => link.clone(),
        _ => return String::new(),
    };
    store
        .row(&link)
        .ok()
        .flatten()
        .map(|row| string_value(row.get("ShortName")))
        .unwrap_or_default()
}

fn resolve_named_files(store: &mut RowStore<'_>, value: Option<&Value>) -> Result<Vec<LazerFile>, String> {
    let Some(Value::LinkList(links)) = value else {
        return Ok(Vec::new());
    };
    let mut files = Vec::with_capacity(links.len());
    for link in links {
        let Some(usage) = store.row(link)? else { continue };
        let filename = string_value(usage.get("Filename"));
        if filename.is_empty() {
            continue;
        }
        let hash = match usage.get("File") {
            Some(Value::Link(file_link)) => match store.row(file_link)? {
                Some(row) => string_value(row.get("Hash")),
                None => continue,
            },
            _ => continue,
        };
        files.push(LazerFile { filename, hash, size: 0 });
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(filename: &str, size: u64) -> LazerFile {
        LazerFile { filename: filename.to_string(), hash: String::new(), size }
    }

    #[test]
    fn background_filename_is_the_events_image() {
        let text = "\
osu file format v14
[Events]
//Background and Video events
0,0,\"SO57p38.jpg\",0,0
//Storyboard Layer 0 (Background)
Sprite,Background,Centre,\"SB\\Flashy.jpg\",320,240
[HitObjects]
0,0,40265,1,0,0:0:0:70:cymbol.wav
";
        assert_eq!(background_filename(text).as_deref(), Some("SO57p38.jpg"));
    }

    #[test]
    fn cover_prefers_declared_background_over_larger_storyboard_art() {
        let files = vec![
            file("SB\\blackbroke4.png", 846_000),
            file("SB\\Flashy.jpg", 370_000),
            file("SO57p38.jpg", 548_000),
        ];
        let picked = pick_cover_file(&files, Some("SO57p38.jpg")).unwrap();
        assert_eq!(picked.filename, "SO57p38.jpg");
    }

    #[test]
    fn cover_without_declaration_skips_storyboard_directory() {
        let files = vec![
            file("sb/blackbroke4.png", 900_000),
            file("bg.jpg", 100_000),
        ];
        let picked = pick_cover_file(&files, None).unwrap();
        assert_eq!(picked.filename, "bg.jpg");
    }

    /// 手动冒烟辅助(默认忽略):打印第一个"带真 storyboard + 音频"谱面集
    /// 的零拷贝 Load 命令 JSON,可管道给 `aria.exe --wallpaper`:
    /// `cargo test smoke_load_command -- --ignored --nocapture`。
    #[test]
    #[ignore]
    fn smoke_load_command() {
        let Some(realm) = realm_path() else {
            eprintln!("本机无 client.realm,跳过");
            return;
        };
        let lib = parse(&realm).expect("parse");
        let root = realm.parent().unwrap().to_path_buf();
        let set = lib
            .sets
            .iter()
            .find(|s| {
                !s.beatmaps.is_empty()
                    && s.files.iter().any(|f| {
                        f.filename.to_ascii_lowercase().ends_with(".osb") && f.size > 10_000
                    })
                    && s.files.iter().any(|f| {
                        let l = f.filename.to_ascii_lowercase();
                        l.ends_with(".mp3") || l.ends_with(".ogg") || l.ends_with(".wav")
                    })
            })
            .unwrap();
        let files: Vec<crate::ipc::VFile> = set
            .files
            .iter()
            .map(|f| crate::ipc::VFile {
                name: f.filename.clone(),
                path: root
                    .join("files")
                    .join(blob_relative_path(&f.hash))
                    .to_string_lossy()
                    .into_owned(),
            })
            .collect();
        let cmd = crate::ipc::Command::Load {
            path: beatmap_blob(&root, &set.beatmaps[0].sha2).to_string_lossy().into_owned(),
            diff: None,
            fail: false,
            speed: 1.0,
            mods: 0,
            start: 0.0,
            start_from_preview: false,
            loop_playback: false,
            manifest: Some(files),
            skin: None,
            force_colours: false,
            hidden: false,
            traceable: false,
            flashlight: false,
            blinds: false,
            no_scope: false,
            storyboard: true,
            video: true,
            beatmap_hitsounds: true,
            upscale: "off".into(),
            upscale_quality: "m".into(),
            monitor: None,
            monitor_device: None,
            replay_paths: Vec::new(),
            replay_auto_fix: true,
            replay_follow_mods: true,
        };
        println!("SMOKE {}", serde_json::to_string(&cmd).unwrap());
    }

    #[test]
    fn empty_sample_names_are_kept_as_silence_placeholders() {
        assert!(is_sample_filename("soft-hitclap2.wav"));
        assert!(is_sample_filename("SB\\tick.MP3"));
        assert!(!is_sample_filename("SB\\dot.png"));
        assert!(!is_sample_filename("beatmap.osu"));
    }

    #[test]
    fn parse_real_realm() {
        let Some(realm) = realm_path() else {
            eprintln!("本机无 client.realm,跳过");
            return;
        };
        eprintln!("realm: {}", realm.display());
        let lib = parse(&realm).expect("parse 失败");
        eprintln!("sets={} collections={}", lib.sets.len(), lib.collections.len());
        assert!(!lib.sets.is_empty(), "谱面集为空");
        let with_files = lib.sets.iter().filter(|s| !s.files.is_empty()).count();
        eprintln!("含文件列表的谱面集: {with_files}");
        assert!(with_files > 0, "所有谱面集都无文件列表");
        // 过滤后 blob 必须真实存在。size=0 只剩空音效占位(静音)，不是缺失文件。
        assert!(
            lib.sets.iter().all(|s| s.files.iter().all(|f| f.size > 0 || is_sample_filename(&f.filename))),
            "过滤后仍有非音效的 size=0 文件"
        );
        // 零拷贝路径:.osu blob 与 manifest 内全部 blob 都必须真实存在
        let root = realm.parent().unwrap().to_path_buf();
        for set in lib.sets.iter().take(20) {
            for b in &set.beatmaps {
                let osu = beatmap_blob(&root, &b.sha2);
                assert!(osu.is_file(), "难度 blob 缺失: {}", osu.display());
            }
            for f in &set.files {
                let blob = root.join("files").join(blob_relative_path(&f.hash));
                assert!(blob.is_file(), "素材 blob 缺失: {}", blob.display());
            }
        }
    }
}

/// 表加载策略:小表整表全载,大表(RealmNamedFileUsage/File)按行懒加载。
enum TableData {
    Bulk(Vec<Row<'static>>),
    Lazy {
        table: realm_db_reader::Table,
        rows: HashMap<usize, Row<'static>>,
    },
}

struct RowStore<'a> {
    group: &'a Group,
    tables: HashMap<usize, TableData>,
}

impl<'a> RowStore<'a> {
    fn new(group: &'a Group) -> Self {
        Self { group, tables: HashMap::new() }
    }

    fn load_table(&mut self, number: usize) -> Result<(), String> {
        if self.tables.contains_key(&number) {
            return Ok(());
        }
        let table = self
            .group
            .get_table(number)
            .map_err(|error| error.to_string())?;
        let data = if table.row_count().unwrap_or(0) <= BULK_ROW_LIMIT {
            let rows: Vec<Row<'static>> = table
                .get_rows()
                .map_err(|error| error.to_string())?
                .into_iter()
                .map(Row::into_owned)
                .collect();
            TableData::Bulk(rows)
        } else {
            TableData::Lazy { table, rows: HashMap::new() }
        };
        self.tables.insert(number, data);
        Ok(())
    }

    fn bulk_rows(&mut self, name: &str) -> Result<Vec<Row<'static>>, String> {
        let number = self
            .group
            .get_table_names()
            .iter()
            .position(|table_name| table_name == name)
            .ok_or_else(|| format!("数据库中没有 {name} 表"))?;
        self.load_table(number)?;
        match self.tables.get(&number).expect("上面已确保存在") {
            TableData::Bulk(rows) => Ok(rows.clone()),
            TableData::Lazy { .. } => Err(format!("{name} 行数过多，不支持整表载入")),
        }
    }

    fn for_each_row(&mut self, name: &str, mut f: impl FnMut(Row<'static>)) -> Result<(), String> {
        let Some(number) = self
            .group
            .get_table_names()
            .iter()
            .position(|table_name| table_name == name)
        else {
            return Ok(());
        };
        self.load_table(number)?;
        match self.tables.get(&number).expect("上面已确保存在") {
            TableData::Bulk(rows) => {
                for row in rows {
                    f(row.clone());
                }
            }
            TableData::Lazy { table, .. } => {
                let count = table.row_count().unwrap_or(0);
                for i in 0..count {
                    if let Ok(row) = table.get_row(i) {
                        f(row.into_owned());
                    }
                }
            }
        }
        Ok(())
    }

    fn row(&mut self, link: &Link) -> Result<Option<Row<'static>>, String> {
        self.load_table(link.target_table_number)?;
        let data = self
            .tables
            .get_mut(&link.target_table_number)
            .expect("上面已确保存在");
        match data {
            TableData::Bulk(rows) => Ok(rows.get(link.row_number).cloned()),
            TableData::Lazy { table, rows } => {
                if let Some(row) = rows.get(&link.row_number) {
                    return Ok(Some(row.clone()));
                }
                let row = table
                    .get_row(link.row_number)
                    .map_err(|error| error.to_string())?
                    .into_owned();
                rows.insert(link.row_number, row.clone());
                Ok(Some(row))
            }
        }
    }
}

#[cfg(test)]
mod diag_tests {
    use super::*;

    /// 诊断:按标题模糊查找谱面集(SB_QUERY 环境变量),打印 .osu/.osb
    /// 的实际 blob 路径(SB 内容排查用)。
    #[test]
    fn find_map_by_title() {
        let q = std::env::var("SB_QUERY").unwrap_or_default().to_lowercase();
        if q.is_empty() {
            return;
        }
        let Some(realm) = realm_path() else { return };
        let lib = parse(&realm).expect("parse");
        let root = realm.parent().unwrap().to_path_buf();
        for s in &lib.sets {
            if s.id.to_lowercase() == q
                || s.title.to_lowercase().contains(&q)
                || s.artist.to_lowercase().contains(&q)
            {
                eprintln!("=== {} - {} (set {})", s.artist, s.title, s.id);
                for f in &s.files {
                    let l = f.filename.to_ascii_lowercase();
                    if l.ends_with(".osb") || l.ends_with(".osu") {
                        eprintln!(
                            "    {} ({})",
                            f.filename,
                            root.join("files").join(blob_relative_path(&f.hash)).display()
                        );
                    }
                }
            }
        }
    }

    /// 诊断:难度参数(AR/CS/OD/HP/BPM)与 tags 是否从 realm 读出
    /// (Information 卡显示的数据来源)。
    #[test]
    fn dump_difficulty_params() {
        let Some(realm) = realm_path() else { return };
        let lib = parse(&realm).expect("parse");
        let with_ar = lib.sets.iter().filter(|s| s.beatmaps.iter().any(|b| b.ar > 0.0)).count();
        let with_tags = lib.sets.iter().filter(|s| !s.tags.is_empty()).count();
        eprintln!("=== 含 AR: {with_ar}/{}  含 tags: {with_tags}", lib.sets.len());
        if let Some(set) = lib
            .sets
            .iter()
            .find(|s| !s.tags.is_empty() && s.beatmaps.iter().any(|b| b.ar > 0.0))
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

    /// 诊断:含视频文件的谱面集占比(视频 blob 由 ffmpeg 直读,零拷贝路径
    /// 同样适用)。
    #[test]
    fn count_video_sets() {
        let Some(realm) = realm_path() else { return };
        let lib = parse(&realm).expect("parse");
        let video_sets = lib
            .sets
            .iter()
            .filter(|s| {
                s.files.iter().any(|f| {
                    let l = f.filename.to_ascii_lowercase();
                    l.ends_with(".mp4")
                        || l.ends_with(".avi")
                        || l.ends_with(".flv")
                        || l.ends_with(".m4v")
                        || l.ends_with(".mov")
                        || l.ends_with(".webm")
                        || l.ends_with(".wmv")
                })
            })
            .count();
        eprintln!("=== 含视频文件的谱面集: {video_sets} / {}", lib.sets.len());
    }
}

