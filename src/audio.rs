//! 子进程音频输出:kira —— 谱面 BGM(它的播放位置是主时钟)
//! + 打击音效按**事件实时触发**(播放头跨过事件表即播放对应
//! 采样,与画面共用同一时钟,天然无偏移)。循环音(滑条滑动/转盘旋转)
//! 由调用方管理生命周期,经 `play_effect` 起播。无音频设备时
//! `AudioOut::new` 返回 None,壁纸照常。
//!
//! 一次性打击音有**同采样并发上限**(lazer 同款 [`SAMPLE_CONCURRENCY`],
//! 单实例复用的采样只有 1 个槽,见 [`AudioOut::fire`]):谱面把大量同槽位
//! 事件压进同一毫秒时(aspire 的 65 连零长滑条),不限制会直接叠成爆音。
//!
//! 变速不变调由宿主**离线预处理**实现(wall.rs:SoundTouch tempo 全曲
//! 处理成临时 WAV 后 1.0× 播放)——播放链路上没有实时效果器,**零管线
//! 延迟**,音效/画面/BGM 同轴。变调路径(Nightcore / 预处理失败回退)
//! 直接 kira `playback_rate` 重采样。两条路径的时间轴换算见
//! [`AudioOut::timeline_scale`]。

use kira::sound::static_sound::{StaticSoundData, StaticSoundHandle, StaticSoundSettings};
use kira::sound::streaming::{
    Decoder as StreamingDecoder, StreamingSoundData, StreamingSoundHandle, StreamingSoundSettings,
};
use kira::sound::{FromFileError, PlaybackState};
use kira::{
    AudioManager, AudioManagerSettings, Decibels, Frame, Panning, PlaybackRate, Tween,
    backend::{
        Backend, Renderer as KiraRenderer,
        // cpal 经 kira re-export 借用(同一实例,选设备 API 的类型就是它),
        // 本工程不直接依赖 cpal
        cpal::{CpalBackend, CpalBackendSettings, cpal},
    },
};
use std::collections::HashMap;
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};
use symphonia::core::audio::{
    Audio, AudioBuffer, GenericAudioBufferRef,
    conv::{FromSample, IntoSample},
    sample::Sample,
};
use symphonia::core::codecs::{CodecParameters, audio::AudioDecoder};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatReader, SeekMode, SeekTo, TrackType, probe::Hint};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::units::{TimeBase, Timestamp};

use osu_replay_render::hitsound::{HitsoundEvent, SampleSlot};

/// lazer `OsuGameBase.SAMPLE_CONCURRENCY` → `ISample.PlaybackConcurrency`:
/// 同一个采样文件最多几个实例同时发声。游戏里 BASS 以
/// `BassFlags.SampleOverrideLongestPlaying` 装载,第 7 个同时播放会顶掉
/// **播得最久**的那个。
const SAMPLE_CONCURRENCY: usize = 6;

/// 被顶掉实例的停止补间(ms)。BASS 是在同一时刻硬停(波形跳变 = "咔哒");
/// 这里保持**切断时刻完全一致**,只把边沿做成 2ms 线性淡出,消掉咔哒。
const STEAL_FADE_MS: f64 = 2.0;

/// 一条打击音事件允许的并发实例数(与 `osu-replay-render` 的
/// `HitSample::voice_cap` 以及 lazer 一致):
///
/// - 普通采样 = [`SAMPLE_CONCURRENCY`](6);
/// - `spinnerbonus-max`(`DrawableSpinner.maxBonusSample`)与
///   `combobreak`(`ComboEffects.comboBreakSample`)由**同一个**
///   `SkinnableSound` 实例复用,`Play()` 等价 `Stop(); Play();`,只有 1 个槽。
fn hitsound_concurrency(name: &str) -> usize {
    match name {
        "spinnerbonus-max" | "combobreak" => 1,
        _ => SAMPLE_CONCURRENCY,
    }
}

/// 枚举系统输出设备(id 用于设置/命令,名字给 UI 显示)。id 为
/// DeviceId 的 Display 形态(可持久化/跨进程传,kira 侧同源)。
pub fn output_devices() -> Vec<(String, String)> {
    use cpal::traits::{DeviceTrait, HostTrait};
    let host = cpal::default_host();
    let mut out = Vec::new();
    if let Some(devices) = host.output_devices().ok() {
        for d in devices {
            let id = d.id().map(|i| i.to_string()).unwrap_or_default();
            let name = d
                .description()
                .map(|x| x.name().to_string())
                .unwrap_or_else(|_| id.clone());
            if !id.is_empty() {
                out.push((id, name));
            }
        }
    }
    out
}

/// 按 id 找输出设备(找不到 = 已拔出/禁用,调用方决定回退)。
pub fn device_by_id(id: &str) -> Option<cpal::Device> {
    use cpal::traits::{DeviceTrait, HostTrait};
    if id.is_empty() {
        return None;
    }
    cpal::default_host()
        .output_devices()
        .ok()?
        .find(|d| d.id().map(|i| i.to_string() == id).unwrap_or(false))
}

/// 当前默认输出端点 id。
///
/// Windows 走 wasapi-rs 查询(`wasapi:{端点id}` 形态):"跟随系统默认"
/// 不再走 cpal 的默认设备哨兵 —— 该路径的 IAudioClient 后台预激活在
/// 部分环境稳定触发 COM 公寓冲突(RPC_E_CHANGED_MODE),而按具体端点
/// 打开无此问题;默认跟随改由本函数解析出具体端点 + 设备事件监听驱动
/// 重建。Linux 直接用 cpal(ALSA/PipeWire/PulseAudio 由 cpal 选)。
#[cfg(windows)]
pub fn default_output_id() -> Option<String> {
    let enumerator = wasapi::DeviceEnumerator::new().ok()?;
    let dev = enumerator.get_default_device(&wasapi::Direction::Render).ok()?;
    Some(format!("wasapi:{}", dev.get_id().ok()?))
}

#[cfg(not(windows))]
pub fn default_output_id() -> Option<String> {
    use cpal::traits::{DeviceTrait, HostTrait};
    cpal::default_host()
        .default_output_device()
        .and_then(|d| d.id().ok())
        .map(|id| id.to_string())
}

/// 解析应打开的**具体端点**:指定 id 优先,失效/未指定时回退当前默认。
/// 返回 (设备, 解析到的端点 id)。解析与打开都含 WASAPI 调用,只在
/// 后台构建线程上执行(见 wall::rebuild_audio)。
pub fn resolve_target(desired: Option<&str>) -> (Option<cpal::Device>, Option<String>) {
    // 构建线程同样要先初始化 COM(wasapi-rs 查询默认端点要用;Windows only)
    #[cfg(windows)]
    com_init_mta();
    if let Some(id) = desired {
        if let Some(d) = device_by_id(id) {
            return (Some(d), Some(id.to_string()));
        }
    }
    match default_output_id() {
        Some(id) => (device_by_id(&id), Some(id)),
        None => (None, None),
    }
}

/// 线程级 COM 初始化(MTA)。wasapi-rs 的 `DeviceEnumerator::new()`
/// 直接 `CoCreateInstance`,不预初始化 COM 的裸线程上会
/// CO_E_NOTINITIALIZED 失败(设备事件监听"从未启动"的根因)。已初始化
/// 成其他公寓(RPC_E_CHANGED_MODE)无妨 —— COM 会跨公寓封送,照常可用;
/// cpal 侧自己的 STA 初始化也容忍该返回值,互不冲突。
#[cfg(windows)]
fn com_init_mta() {
    use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
    // 初始化后不再撤销:调用线程要么常驻(监视线程),要么短命但重复
    // 调用得到 S_FALSE,均无害
    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    debug_assert!(hr.is_ok() || hr == RPC_E_CHANGED_MODE);
}

/// 设备热拔插事件(去抖合并后的一组,见 [`spawn_device_watcher`])。
/// id 统一为 cpal DeviceId 的 Display 形态(`wasapi:{端点id}`),
/// 与设置存储/`device_by_id` 同源可比。
#[derive(Debug, Clone)]
pub enum AudioDeviceEvent {
    /// 默认输出设备变化(新默认 id;None = 已无默认设备)。
    DefaultChanged(Option<String>),
    /// 设备出现/激活。
    DeviceActive(String),
    /// 设备移除/失活。
    DeviceGone(String),
}

/// 订阅系统音频设备事件(IMMNotificationClient,wasapi-rs 封装),
/// 去抖 300ms 合并为一次回调 —— 一次拔插会触发成簇事件。回调在专用
/// 监视线程上执行(非渲染线程)。枚举器与注册句柄都是 !Send 且必须
/// 同线程存活,本函数自管线程,随进程存活。返回是否订阅成功(失败时
/// 调用方退回轮询兜底)。
#[cfg(windows)]
pub fn spawn_device_watcher(
    on_events: impl Fn(&[AudioDeviceEvent]) + Send + 'static,
) -> bool {
    use std::sync::mpsc;
    // wasapi-rs 给裸端点 id;本项目标识带 "wasapi:" 前缀(cpal Display),
    // 统一转换后发出
    fn with_host_prefix(id: String) -> String {
        format!("wasapi:{id}")
    }
    let (tx, rx) = mpsc::channel::<AudioDeviceEvent>();
    let spawned = std::thread::Builder::new()
        .name("audio-dev-watch".into())
        .spawn(move || {
            // 裸线程先初始化 COM(见 com_init_mta 注释),否则下面的
            // CoCreateInstance 必败 —— 监听从未启动过正是这个原因
            com_init_mta();
            // 启动期可能撞上设备切换的扰动,失败带错误重试几次
            let mut enumerator = None;
            for attempt in 1..=3 {
                match wasapi::DeviceEnumerator::new() {
                    Ok(e) => {
                        enumerator = Some(e);
                        break;
                    }
                    Err(err) => {
                        log::warn!("[audio] 设备事件枚举器创建失败(第{attempt}次):{err:?}");
                        std::thread::sleep(std::time::Duration::from_secs(1));
                    }
                }
            }
            let Some(mut enumerator) = enumerator else {
                log::warn!("[audio] 设备事件监听不可用,退回轮询兜底");
                return;
            };
            let mut cbs = wasapi::DeviceEventCallbacks::new();
            {
                let tx = tx.clone();
                cbs.set_default_device_callback(move |dir, _role, id| {
                    if matches!(dir, wasapi::Direction::Render) {
                        let _ = tx.send(AudioDeviceEvent::DefaultChanged(
                            id.map(with_host_prefix),
                        ));
                    }
                });
            }
            {
                let tx = tx.clone();
                cbs.set_device_added_callback(move |id| {
                    let _ = tx.send(AudioDeviceEvent::DeviceActive(with_host_prefix(id)));
                });
            }
            {
                let tx = tx.clone();
                cbs.set_device_removed_callback(move |id| {
                    let _ = tx.send(AudioDeviceEvent::DeviceGone(with_host_prefix(id)));
                });
            }
            {
                let tx = tx.clone();
                cbs.set_device_state_callback(move |id, state| {
                    // 状态回到 Active 视为出现,其余(禁用/拔出/不在场)视为失活
                    let ev = if matches!(state, wasapi::DeviceState::Active) {
                        AudioDeviceEvent::DeviceActive(with_host_prefix(id))
                    } else {
                        AudioDeviceEvent::DeviceGone(with_host_prefix(id))
                    };
                    let _ = tx.send(ev);
                });
            }
            // 注册句柄必须与枚举器同线程持有直到进程退出
            let _registration = match enumerator.register_notification_callback(cbs) {
                Ok(r) => r,
                Err(e) => {
                    log::warn!("[audio] 设备事件注册失败({e:?}),退回轮询兜底");
                    return;
                }
            };
            log::info!("[audio] 设备事件监听已启动 (IMMNotificationClient)");
            // 去抖循环:首事件后 300ms 内到达的合并为一组,一次回调
            while let Ok(first) = rx.recv() {
                let mut batch = vec![first];
                while let Ok(ev) = rx.recv_timeout(std::time::Duration::from_millis(300)) {
                    batch.push(ev);
                }
                on_events(&batch);
            }
        });
    spawned.is_ok()
}


/// Linux 版设备事件:没有 IMMNotificationClient 那种系统级回调(ALSA /
/// PipeWire / PulseAudio 各自一套),用**低频轮询**代替:每 2s 枚举一次
/// 输出设备,对比上次的集合与默认端点,只在变化时成组回调。轮询开销是
/// 几次 cpal 枚举查询,远小于开流本身,且只在独立线程上跑。
#[cfg(not(windows))]
pub fn spawn_device_watcher(
    on_events: impl Fn(&[AudioDeviceEvent]) + Send + 'static,
) -> bool {
    use std::time::Duration;
    std::thread::Builder::new()
        .name("audio-dev-watch".into())
        .spawn(move || {
            let snapshot = || -> (Vec<String>, Option<String>) {
                let mut ids: Vec<String> =
                    output_devices().into_iter().map(|(id, _)| id).collect();
                ids.sort();
                (ids, default_output_id())
            };
            let (mut last_ids, mut last_default) = snapshot();
            loop {
                std::thread::sleep(Duration::from_secs(2));
                let (ids, default) = snapshot();
                let mut batch: Vec<AudioDeviceEvent> = Vec::new();
                for id in ids.iter().filter(|id| !last_ids.contains(id)) {
                    batch.push(AudioDeviceEvent::DeviceActive(id.clone()));
                }
                for id in last_ids.iter().filter(|id| !ids.contains(id)) {
                    batch.push(AudioDeviceEvent::DeviceGone(id.clone()));
                }
                if default != last_default {
                    batch.push(AudioDeviceEvent::DefaultChanged(default.clone()));
                }
                last_ids = ids;
                last_default = default;
                if !batch.is_empty() {
                    on_events(&batch);
                }
            }
        })
        .is_ok()
}

/// 线性振幅 → 分贝(kira 音量单位)。
pub fn amplitude_to_decibels(amplitude: f32) -> Decibels {
    if amplitude <= 0.001 {
        Decibels::SILENCE
    } else {
        Decibels(20.0 * amplitude.log10())
    }
}

/// osu 打击位置 x(0..512)→ kira 声像(0..1)。
/// `OsuSetting.PositionalHitsoundsLevel` 默认 `0.2f`(`OsuConfigManager.cs:147`),
/// 乘 2 得系数 `0.4` → `[-0.20, +0.20]` → kira `[0.40, 0.60]`。
pub fn osu_panning(x: f32) -> f32 {
    let b = (0.4 * (x as f64 / 512.0 - 0.5) * 100.0).round() / 100.0;
    ((b.clamp(-1.0, 1.0) + 1.0) / 2.0).clamp(0.0, 1.0) as f32
}

/// 淡入淡出补间(等强缓动,听感线性)。
fn fade_tween(ms: f64) -> Tween {
    Tween { duration: std::time::Duration::from_secs_f64(ms.max(0.0) / 1000.0), ..Tween::default() }
}

// ============================================================================
// Wallpaper Engine AudioWorklet 音频代理后端（kira::backend::Backend）
// ============================================================================

/// 音频 PCM 二进制帧魔数。
pub const AUDIO_FRAME_MAGIC: [u8; 4] = *b"ARAU";
/// 音频 PCM 二进制帧头长度：`magic(4) + generation(4) + sample_rate(4)`。
pub const AUDIO_FRAME_HEADER_SIZE: usize = 12;
/// 默认 WE 代理音频采样率。
const DEFAULT_BRIDGE_SR: u32 = 48_000;
/// 全静音后继续推送的尾声时长（ms），避免尾音被提前截断。
const SILENCE_TAIL_MS: u64 = 50;

/// 构造一帧发往 WE `AudioWorklet` 的小端二进制音频包。
pub fn encode_audio_packet(generation: u32, sample_rate: u32, interleaved_stereo: &[f32]) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(AUDIO_FRAME_HEADER_SIZE + interleaved_stereo.len() * 4);
    pkt.extend_from_slice(&AUDIO_FRAME_MAGIC);
    pkt.extend_from_slice(&generation.to_le_bytes());
    pkt.extend_from_slice(&sample_rate.to_le_bytes());
    for &sample in interleaved_stereo {
        pkt.extend_from_slice(&sample.to_le_bytes());
    }
    pkt
}

/// 子进程持有的动态端口 WebSocket 音频推送服务（仅给唯一的 Audio Leader 连接）。
pub struct WeAudioServer {
    port: u16,
    shutdown: AtomicBool,
    push_enabled: AtomicBool,
    generation: AtomicU32,
    sample_rate: AtomicU32,
    has_client: AtomicBool,
    tx: Mutex<Option<mpsc::SyncSender<Vec<u8>>>>,
    active_sock: Mutex<Option<Arc<Mutex<TcpStream>>>>,
}

impl WeAudioServer {
    pub fn start(initial_sample_rate: u32) -> Result<Arc<Self>, String> {
        let sr = initial_sample_rate.clamp(8000, 192_000);
        let listener = TcpListener::bind("127.0.0.1:0")
            .map_err(|e| format!("绑定 WE 音频端口失败: {e}"))?;
        let port = listener
            .local_addr()
            .map(|a| a.port())
            .map_err(|e| format!("获取 WE 音频端口失败: {e}"))?;
        let _ = listener.set_nonblocking(true);

        let srv = Arc::new(Self {
            port,
            shutdown: AtomicBool::new(false),
            push_enabled: AtomicBool::new(false),
            generation: AtomicU32::new(1),
            sample_rate: AtomicU32::new(sr),
            has_client: AtomicBool::new(false),
            tx: Mutex::new(None),
            active_sock: Mutex::new(None),
        });

        let accept_srv = srv.clone();
        std::thread::Builder::new()
            .name("aria-we-audio-accept".into())
            .spawn(move || accept_we_audio_loop(accept_srv, listener))
            .map_err(|e| format!("启动 WE 音频监听线程失败: {e}"))?;

        log::info!("[audio-bridge] WE 音频代理服务已启动: ws://127.0.0.1:{port} sr={sr}");
        Ok(srv)
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate.load(Ordering::Acquire).clamp(8000, 192_000)
    }

    pub fn set_sample_rate(&self, sr: u32) {
        let clamped = sr.clamp(8000, 192_000);
        if self.sample_rate.swap(clamped, Ordering::AcqRel) != clamped {
            self.reset_stream();
        }
    }

    pub fn generation(&self) -> u32 {
        self.generation.load(Ordering::Acquire)
    }

    /// 切歌 / seek / 恢复播放 / 采样率变更时递增代数，通知 AudioWorklet 清空环形缓冲。
    pub fn reset_stream(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    pub fn set_push_enabled(&self, on: bool) {
        let prev = self.push_enabled.swap(on, Ordering::AcqRel);
        if !prev && on {
            self.reset_stream();
        }
    }

    pub fn should_push(&self) -> bool {
        !self.shutdown.load(Ordering::Acquire)
            && self.push_enabled.load(Ordering::Acquire)
            && self.has_client.load(Ordering::Acquire)
    }

    fn try_send_packet(&self, pkt: Vec<u8>) {
        if let Ok(guard) = self.tx.lock() {
            if let Some(tx) = guard.as_ref() {
                // 非阻塞发送：通道满时宁可丢弃本帧，也绝不阻塞音频渲染线程。
                let _ = tx.try_send(pkt);
            }
        }
    }

    pub fn stop(&self) {
        if self.shutdown.swap(true, Ordering::SeqCst) {
            return;
        }
        self.has_client.store(false, Ordering::Release);
        if let Ok(mut tx) = self.tx.lock() {
            *tx = None;
        }
        if let Ok(mut sock_guard) = self.active_sock.lock() {
            if let Some(sock) = sock_guard.take() {
                if let Ok(mut s) = sock.lock() {
                    let _ = crate::we_bridge::ws_write_frame(&mut s, 0x8, &[]);
                    let _ = s.shutdown(Shutdown::Both);
                }
            }
        }
        log::info!("[audio-bridge] WE 音频代理服务已停止");
    }
}

impl Drop for WeAudioServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn accept_we_audio_loop(server: Arc<WeAudioServer>, listener: TcpListener) {
    while !server.shutdown.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((mut stream, peer)) => {
                let _ = stream.set_nodelay(true);
                if let Err(e) = crate::we_bridge::ws_handshake(&mut stream) {
                    log::debug!("[audio-bridge] 握手失败 ({peer:?}): {e}");
                    continue;
                }
                let Ok(mut read_stream) = stream.try_clone() else {
                    continue;
                };
                // 仅保留最新一条连接：关闭旧连接防止重复推流。
                if let Ok(mut sock_guard) = server.active_sock.lock() {
                    if let Some(old) = sock_guard.take() {
                        if let Ok(mut s) = old.lock() {
                            let _ = crate::we_bridge::ws_write_frame(&mut s, 0x8, &[]);
                            let _ = s.shutdown(Shutdown::Both);
                        }
                    }
                }
                let sock = Arc::new(Mutex::new(stream));
                let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(4);
                {
                    if let Ok(mut g) = server.active_sock.lock() {
                        *g = Some(sock.clone());
                    }
                    if let Ok(mut g) = server.tx.lock() {
                        *g = Some(tx);
                    }
                }
                server.reset_stream();
                server.has_client.store(true, Ordering::Release);
                log::info!("[audio-bridge] WE Audio Leader 已连接: {peer:?}");

                let tx_srv = server.clone();
                let tx_sock = sock.clone();
                let writer_thread = std::thread::Builder::new()
                    .name("aria-we-audio-tx".into())
                    .spawn(move || {
                        while let Ok(pkt) = rx.recv() {
                            if tx_srv.shutdown.load(Ordering::Acquire) {
                                break;
                            }
                            let ok = tx_sock
                                .lock()
                                .map(|mut s| crate::we_bridge::ws_write_frame(&mut s, 0x2, &pkt).is_ok())
                                .unwrap_or(false);
                            if !ok {
                                break;
                            }
                        }
                    })
                    .ok();

                let rx_srv = server.clone();
                let rx_sock = sock.clone();
                std::thread::Builder::new()
                    .name("aria-we-audio-rx".into())
                    .spawn(move || {
                        loop {
                            if rx_srv.shutdown.load(Ordering::Acquire) {
                                break;
                            }
                            match crate::we_bridge::ws_read_frame(&mut read_stream) {
                                Ok(Some((0x8, _))) => {
                                    if let Ok(mut s) = rx_sock.lock() {
                                        let _ = crate::we_bridge::ws_write_frame(&mut s, 0x8, &[]);
                                    }
                                    break;
                                }
                                Ok(Some((0x9, payload))) => {
                                    if let Ok(mut s) = rx_sock.lock() {
                                        let _ = crate::we_bridge::ws_write_frame(&mut s, 0xA, &payload);
                                    }
                                }
                                Ok(Some(_)) => {}
                                Ok(None) | Err(_) => break,
                            }
                        }
                        if let Ok(s) = rx_sock.lock() {
                            let _ = s.shutdown(Shutdown::Both);
                        }
                        if let Some(t) = writer_thread {
                            let _ = t.join();
                        }
                        // 仅当自己仍是当前活跃连接时清理标志，避免新连接被旧连接退出误清。
                        let is_current = rx_srv
                            .active_sock
                            .lock()
                            .map(|g| g.as_ref().is_some_and(|cur| Arc::ptr_eq(cur, &rx_sock)))
                            .unwrap_or(false);
                        if is_current {
                            rx_srv.has_client.store(false, Ordering::Release);
                            if let Ok(mut g) = rx_srv.tx.lock() {
                                *g = None;
                            }
                            if let Ok(mut g) = rx_srv.active_sock.lock() {
                                *g = None;
                            }
                            log::info!("[audio-bridge] WE Audio Leader 已断开");
                        }
                    })
                    .ok();
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                log::debug!("[audio-bridge] accept 异常: {e}");
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

/// [`BridgeAudioBackend`] 初始化参数。
#[derive(Clone)]
pub struct BridgeAudioSettings {
    pub sample_rate: u32,
    pub server: Arc<WeAudioServer>,
}

/// 将 `kira` 混音输出打包为 10ms 立体声 `f32` PCM 块并推给 [`WeAudioServer`] 的自定义后端。
pub struct BridgeAudioBackend {
    server: Arc<WeAudioServer>,
    sample_rate: u32,
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Backend for BridgeAudioBackend {
    type Settings = BridgeAudioSettings;
    type Error = String;

    fn setup(
        settings: Self::Settings,
        _internal_buffer_size: usize,
    ) -> Result<(Self, u32), Self::Error> {
        let sr = settings.sample_rate.clamp(8000, 192_000);
        settings.server.set_sample_rate(sr);
        Ok((
            Self {
                server: settings.server,
                sample_rate: sr,
                stop: Arc::new(AtomicBool::new(false)),
                worker: None,
            },
            sr,
        ))
    }

    fn start(&mut self, mut renderer: KiraRenderer) -> Result<(), Self::Error> {
        let server = self.server.clone();
        let stop = self.stop.clone();
        let mut current_sr = self.sample_rate;
        let handle = std::thread::Builder::new()
            .name("aria-we-audio-render".into())
            .spawn(move || {
                let mut chunk_frames = (current_sr as usize / 100).max(64);
                let mut buf = vec![0.0f32; chunk_frames * 2];
                let mut period = Duration::from_secs_f64(chunk_frames as f64 / current_sr as f64);
                let mut next_tick = Instant::now() + period;
                let mut last_nonzero_at: Option<Instant> = None;

                while !stop.load(Ordering::Acquire) {
                    let target_sr = server.sample_rate();
                    if target_sr != current_sr {
                        current_sr = target_sr;
                        renderer.on_change_sample_rate(current_sr);
                        chunk_frames = (current_sr as usize / 100).max(64);
                        buf.resize(chunk_frames * 2, 0.0);
                        period = Duration::from_secs_f64(chunk_frames as f64 / current_sr as f64);
                        next_tick = Instant::now() + period;
                        last_nonzero_at = None;
                        log::info!("[audio-bridge] 渲染采样率已切换: {current_sr}Hz ({chunk_frames} 帧/包)");
                    }

                    // 无论是否推流都持续驱动 kira 渲染器，确保 pause/seek/fade 命令队列不积压。
                    buf.fill(0.0);
                    renderer.on_start_processing();
                    renderer.process(&mut buf, 2);

                    if server.should_push() {
                        let now = Instant::now();
                        let has_signal = buf.iter().any(|&s| s.abs() > 1e-6);
                        if has_signal {
                            last_nonzero_at = Some(now);
                        }
                        let in_tail = last_nonzero_at
                            .is_some_and(|at| now.saturating_duration_since(at) <= Duration::from_millis(SILENCE_TAIL_MS));
                        if has_signal || in_tail {
                            let pkt = encode_audio_packet(server.generation(), current_sr, &buf);
                            server.try_send_packet(pkt);
                        }
                    } else {
                        last_nonzero_at = None;
                    }

                    let now = Instant::now();
                    if next_tick > now {
                        std::thread::sleep(next_tick - now);
                        next_tick += period;
                    } else {
                        // 落后超过 5 拍时重新对齐时间锚点，防止突发连发追帧。
                        if now.saturating_duration_since(next_tick) > period * 5 {
                            next_tick = now + period;
                        } else {
                            next_tick += period;
                        }
                    }
                }
            })
            .map_err(|e| format!("启动 WE 音频渲染线程失败: {e}"))?;
        self.worker = Some(handle);
        Ok(())
    }
}

impl Drop for BridgeAudioBackend {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

enum AudioBackend {
    Cpal(AudioManager<CpalBackend>),
    Bridge(AudioManager<BridgeAudioBackend>),
}

impl AudioBackend {
    fn play<D: kira::sound::SoundData>(
        &mut self,
        data: D,
    ) -> Result<D::Handle, kira::PlaySoundError<D::Error>> {
        match self {
            AudioBackend::Cpal(m) => m.play(data),
            AudioBackend::Bridge(m) => m.play(data),
        }
    }
}

pub struct AudioOut {
    manager: AudioBackend,
    bridge_server: Option<Arc<WeAudioServer>>,
    /// 谱面 BGM(流式解码,内存占用 ≈ 小缓冲而非整曲 PCM)。
    bgm: Option<StreamingSoundHandle<FromFileError>>,
    /// 音乐时间换算:position()/seek 的文件时间 × scale = 音乐时间。
    /// 1.0 = 原文件(kira 的 playback_rate 已按速率推进素材时间轴);
    /// s = tempo 预处理文件以 1.0× 播放(文件时长 = 音乐时长 / s)。
    timeline_scale: f64,
    bgm_volume: f32,
    hits_volume: f32,
    /// 总音量(主增益):实际音量 = master × 各分量。
    master: f32,
    /// 在播的一次性打击音句柄,按**池**(槽位 + `layered`)分组 —— 并发上限
    /// 的账本,见 [`AudioOut::fire`]。kira 的句柄只是控制柄,丢弃不会停声,
    /// 所以必须留着才能"顶掉最久的那个"。
    hits_active: HashMap<(SampleSlot, bool), Vec<StaticSoundHandle>>,
}

impl AudioOut {
    /// 打开输出设备(`None` = 系统默认,kira 内置 500ms 轮询跟随默认设备
    /// 切换/热拔插);失败则本进程无音频(壁纸继续)。
    /// **含 WASAPI 阻塞调用,不得在渲染线程上执行**(由 wall.rs 后台
    /// 线程构建后经事件循环挂载)。
    pub fn new(device: Option<cpal::Device>) -> Option<AudioOut> {
        let settings = AudioManagerSettings {
            backend_settings: CpalBackendSettings { device, config: None },
            ..Default::default()
        };
        match AudioManager::<CpalBackend>::new(settings) {
            Ok(manager) => {
                log::info!("音频输出已打开 (kira/cpal)");
                Some(AudioOut {
                    manager: AudioBackend::Cpal(manager),
                    bridge_server: None,
                    bgm: None,
                    timeline_scale: 1.0,
                    bgm_volume: 0.6,
                    hits_volume: 0.6,
                    master: 0.6,
                    hits_active: HashMap::new(),
                })
            }
            Err(e) => {
                log::warn!("无可用音频设备,静音播放: {e:?}");
                None
            }
        }
    }

    /// 创建走 Wallpaper Engine AudioWorklet 代理的音频输出（不打开本机声卡）。
    pub fn new_bridge(sample_rate: u32, server: Arc<WeAudioServer>) -> Option<AudioOut> {
        let sr = if (8000..=192_000).contains(&sample_rate) {
            sample_rate
        } else {
            DEFAULT_BRIDGE_SR
        };
        let settings = AudioManagerSettings {
            capacities: Default::default(),
            main_track_builder: Default::default(),
            backend_settings: BridgeAudioSettings {
                sample_rate: sr,
                server: server.clone(),
            },
            internal_buffer_size: 128,
        };
        match AudioManager::<BridgeAudioBackend>::new(settings) {
            Ok(manager) => {
                log::info!("音频输出已切换至 WE AudioWorklet 代理 ({sr}Hz)");
                Some(AudioOut {
                    manager: AudioBackend::Bridge(manager),
                    bridge_server: Some(server),
                    bgm: None,
                    timeline_scale: 1.0,
                    bgm_volume: 0.6,
                    hits_volume: 0.6,
                    master: 0.6,
                    hits_active: HashMap::new(),
                })
            }
            Err(e) => {
                log::warn!("启动 WE 音频代理后端失败: {e}");
                None
            }
        }
    }

    pub fn is_bridge(&self) -> bool {
        matches!(self.manager, AudioBackend::Bridge(_))
    }

    pub fn set_bridge_sample_rate(&self, sr: u32) {
        if let Some(srv) = &self.bridge_server {
            srv.set_sample_rate(sr);
        }
    }

    pub fn reset_bridge_stream(&self) {
        if let Some(srv) = &self.bridge_server {
            srv.reset_stream();
        }
    }

    /// 换曲:BGM 流式起播,从音乐时间 `start_ms` 起。`rate` = kira 播放
    /// 速率(变调路径 = 有效速度,恒播原文件;预处理文件恒 1.0);
    /// `timeline_scale` 见结构体字段。`fade_ms > 0` 时从静音淡入。
    ///
    /// 音量/淡入/起点必须全部写进**创建参数**(StreamingSoundSettings),
    /// 不能起播后拿句柄补:句柄命令最早也要到下一个渲染批次才被声音
    /// 读到,窗口期里新声以 kira 默认音量 0dB(满格振幅)直出——换曲
    /// 瞬间"突然很大声、音量限制不生效"正是这个竞态;seek_to 同理由
    /// 解码线程异步消费,跳转生效前会先把预充的开头帧放掉。settings 的
    /// volume 从第一帧就位,fade_in_tween 由 kira 原生从静音补间到该
    /// 音量,start_position 让解码器出声前就定位到目标帧。
    pub fn play(
        &mut self,
        bgm_path: &Path,
        start_ms: f32,
        rate: f32,
        timeline_scale: f64,
        fade_ms: f64,
    ) -> bool {
        self.reset_bridge_stream();
        // 旧句柄让位:带短淡出(与新句柄的淡入交叉,变速替换/换曲无
        // 硬切);fade_ms = 0(用户关淡入淡出)时瞬切。kira 的
        // stop(tween) = 补间到静音后停止。
        if let Some(mut h) = self.bgm.take() {
            let _ = h.stop(if fade_ms > 0.0 { fade_tween(120.0) } else { Tween::default() });
        }
        // 旧谱面还在响的一次性打击音同样让位(和新 BGM 同一条淡出曲线),
        // 否则换曲后残留的打击音会盖到新曲开头
        self.stop_hits(if fade_ms > 0.0 { 120.0 } else { 0.0 });
        self.timeline_scale = timeline_scale.max(1e-6);
        let build_settings = |duration_secs: f64| -> StreamingSoundSettings {
            // 起播即带速率与目标音量(起播后再 set 会有按默认值直出的瞬态)
            let mut settings = StreamingSoundSettings::new()
                .playback_rate(rate.clamp(0.05, 16.0) as f64)
                .volume(amplitude_to_decibels(self.master * self.bgm_volume));
            if fade_ms > 0.0 {
                settings = settings.fade_in_tween(fade_tween(fade_ms));
            }
            if start_ms > 250.0 {
                let raw_secs = start_ms as f64 / 1000.0 / self.timeline_scale;
                // 钳制在音频真实时长内:谱面末尾常比 BGM 长一截,直接按原值 seek 会 OutOfRange
                let clamped = if duration_secs > 0.0 {
                    raw_secs.clamp(0.0, (duration_secs - 0.05).max(0.0))
                } else {
                    0.0
                };
                if clamped > 0.0 {
                    settings = settings.start_position(clamped);
                }
            }
            settings
        };

        // 优先走自研 SymphoniaStreamDecoder(修正 kira 0.12.6 的 start_ts 偏移与 0ms 无谓 seek);
        // 若容器头缺失总帧数或极少数畸形文件流式起播仍失败,自动回退到顺序解码的 StaticStreamDecoder。
        let stream_err = match SymphoniaStreamDecoder::from_file(bgm_path) {
            Ok(dec) => {
                let data = StreamingSoundData::from_decoder(dec);
                let settings = build_settings(data.duration().as_secs_f64());
                match self.manager.play(data.with_settings(settings)) {
                    Ok(h) => {
                        self.bgm = Some(h);
                        return true;
                    }
                    Err(e) => format!("流式起播失败: {e:?}"),
                }
            }
            Err(e) => format!("流式打开失败: {e:?}"),
        };

        log::warn!(
            "BGM 流式路径异常({stream_err}),尝试顺序解码回退: {} (start={:.0}ms)",
            bgm_path.display(),
            start_ms
        );
        match StaticStreamDecoder::from_file(bgm_path) {
            Ok(dec) => {
                let data = StreamingSoundData::from_decoder(dec);
                let settings = build_settings(data.duration().as_secs_f64());
                match self.manager.play(data.with_settings(settings)) {
                    Ok(h) => {
                        self.bgm = Some(h);
                        true
                    }
                    Err(e) => {
                        log::warn!("BGM 回退起播失败 {}: {e:?}", bgm_path.display());
                        false
                    }
                }
            }
            Err(e) => {
                log::warn!("BGM 解码失败(格式不受支持?) {}: {e:?}", bgm_path.display());
                false
            }
        }
    }

    /// 当前 BGM 淡出(换曲/停止前调用:与载入耗时重叠,过渡无感)。
    pub fn fade_out(&mut self, ms: f64) {
        if let Some(h) = &mut self.bgm {
            h.set_volume(Decibels::SILENCE, fade_tween(ms));
        }
    }

    /// 当前 BGM 淡入到目标音量(暂停恢复防曝音)。
    pub fn fade_in(&mut self, ms: f64) {
        if let Some(h) = &mut self.bgm {
            h.set_volume(amplitude_to_decibels(self.master * self.bgm_volume), fade_tween(ms));
        }
    }

    /// 触发一次性打击音效:事件音量 × 音效主音量
    /// + 位置声像。采样在加载时预解码,此处仅克隆 settings 起播。表的
    /// key 是槽位(bank/name/customIndex 或谱面显式文件名)加 `layered`
    /// 位:同一槽位可能来自普通采样,也可能来自自动附带的 layered
    /// hitnormal,而 `LayeredHitSounds: 0` 只静音后者。
    ///
    /// **同采样并发上限**(lazer 同款,见 [`hitsound_concurrency`]):每个池
    /// 最多 `cap` 个实例同时发声,再多就顶掉**播得最久**的那个。没有这层
    /// 限制时,谱面把大量同槽位事件压进同一毫秒就会叠成爆音 —— 例如
    /// aspire 图 5839931(`Camellia - FM Synthesis Experiment`)第 5774 行的
    /// `398,380,124774,6,0,L|399:381,65,2147483647`:`slides=65` 的零长度
    /// 滑条让 64 个 repeat 全判在同一毫秒,同一发 `soft-hitnormal`(85%)
    /// 要叠 65 层 ≈ +36 dB,直接削顶;游戏里 BASS 只留 6 个,所以不会这样。
    /// 池按 `(槽位, layered)` 分:BASS 是按**文件**分池的,若谱面里两个
    /// 槽位恰好解析到同一个文件会有两个池(只是这种谱面才有的近似,两个
    /// 池各自最多 6 个,总量仍被限制住,不会再现 65 层)。
    pub fn fire(
        &mut self,
        sounds: &HashMap<(SampleSlot, bool), StaticSoundData>,
        event: &HitsoundEvent,
    ) {
        // 用 hits_volume()(master × hits_volume)而非原始字段——
        // 之前直接读 self.hits_volume 导致总音量不影响单击音效
        if self.hits_volume() <= 0.0 {
            return;
        }
        let slot = event.slot();
        let Some(data) = sounds.get(&(slot.clone(), event.layered)) else { return };
        let volume = event.volume.max(5) as f32 / 100.0 * self.hits_volume();
        let mut data = data.clone();
        data.settings = StaticSoundSettings::new()
            .volume(amplitude_to_decibels(volume))
            .panning(Panning(osu_panning(event.pan_x)));

        let cap = hitsound_concurrency(event.name);
        let pool = self.hits_active.entry((slot, event.layered)).or_default();
        // 先清掉已经播完的(账本只留活着的,否则句柄无限增长)
        pool.retain(|h| !matches!(h.state(), PlaybackState::Stopped));
        // 满了就顶掉队首(最早起播 = 播得最久),与
        // `SampleOverrideLongestPlaying` 同一时刻、同一个受害者
        while pool.len() >= cap {
            let mut oldest = pool.remove(0);
            let _ = oldest.stop(fade_tween(STEAL_FADE_MS));
        }
        if let Ok(handle) = self.manager.play(data) {
            pool.push(handle);
        }
    }

    /// 循环音(滑条/转盘)起播:调用方持有句柄管理生命周期。
    pub fn play_effect(&mut self, data: StaticSoundData) -> Option<StaticSoundHandle> {
        self.manager.play(data).ok()
    }

    /// 打击音效实际音量(总音量 × 音效分量)。
    pub fn hits_volume(&self) -> f32 {
        self.master * self.hits_volume
    }

    /// 收掉在播的一次性打击音(换曲/停止/重建会话时调用)。
    ///
    /// kira 的 `StaticSoundHandle` 只是控制柄:句柄丢弃**不会**停止声音,
    /// 所以这些实例必须由本结构显式 `stop`,否则换曲后旧谱面的打击音还会
    /// 继续响完,且账本里留下再也无法回收的死句柄。
    fn stop_hits(&mut self, ms: f64) {
        for (_, pool) in self.hits_active.drain() {
            for mut h in pool {
                let _ = h.stop(if ms > 0.0 { fade_tween(ms) } else { Tween::default() });
            }
        }
    }

    pub fn stop(&mut self) {
        if let Some(mut h) = self.bgm.take() {
            let _ = h.stop(Tween::default());
        }
        self.stop_hits(0.0);
        // 循环音句柄由调用方持有并停止
    }

    /// 暂停:`ms > 0` 时音量补间到静音再暂停(kira pause(tween) 语义),
    /// 防瞬断曝音。
    pub fn pause(&mut self, ms: f64) {
        if let Some(h) = &mut self.bgm {
            h.pause(if ms > 0.0 { fade_tween(ms) } else { Tween::default() });
        }
    }

    /// 恢复:`ms > 0` 时从静音补间回目标音量,防瞬起曝音。
    pub fn resume(&mut self, ms: f64) {
        if let Some(h) = &mut self.bgm {
            h.resume(if ms > 0.0 { fade_tween(ms) } else { Tween::default() });
        }
    }

    /// 跳到音乐时间 `ms`(换算到当前文件的素材时间)。
    pub fn seek(&mut self, ms: f32) {
        self.reset_bridge_stream();
        let secs = ms.max(0.0) as f64 / 1000.0 / self.timeline_scale;
        if let Some(h) = &mut self.bgm {
            h.seek_to(secs);
        }
    }

    /// 实时变速(变调:kira 重采样)。仅原文件路径适用——tempo 预处理
    /// 文件的变速需要重新预处理,由宿主负责换文件。
    pub fn set_rate(&mut self, x: f32) {
        if let Some(h) = &mut self.bgm {
            h.set_playback_rate(PlaybackRate(x.clamp(0.05, 16.0) as f64), Tween::default());
        }
    }

    /// BGM 音量(0.0–1.0 线性振幅;总音量之下的分量)。
    pub fn set_volume(&mut self, v: f32) {
        self.bgm_volume = v.clamp(0.0, 1.0);
        if let Some(h) = &mut self.bgm {
            h.set_volume(amplitude_to_decibels(self.master * self.bgm_volume), Tween::default());
        }
    }

    /// 总音量(主增益):立即作用于在播 BGM;音效为触发时读取,天然生效。
    pub fn set_master(&mut self, v: f32) {
        self.master = v.clamp(0.0, 1.0);
        if let Some(h) = &mut self.bgm {
            h.set_volume(amplitude_to_decibels(self.master * self.bgm_volume), Tween::default());
        }
    }

    /// 打击音效主音量(0.0–1.0,0 = 关;作用于事件触发与循环音)。
    pub fn set_hits_volume(&mut self, v: f32) {
        self.hits_volume = v.clamp(0.0, 1.0);
    }

    /// BGM 时间线(音乐时间)上的当前位置(毫秒)。Paused/WaitingToResume
    /// 返回冻结位置(锚),播完(Stopped,不可再恢复)返回 None,调用方
    /// 回退自由计时。补间中(Pausing/Resuming/Stopping)仍在出声,必须
    /// 算活 —— 漏掉 Resuming 会把刚 resume/重建的流误判为死,曲终门
    /// 一帧瞬杀(表现为"seek 进结尾无 note 段立刻跳下一首")。
    pub fn position_ms(&self) -> Option<f64> {
        let h = self.bgm.as_ref()?;
        match h.state() {
            PlaybackState::Stopped => None,
            _ => Some(h.position() * 1000.0 * self.timeline_scale),
        }
    }
}

/// 将相对帧号 `index` 映射为容器时间戳(加上音轨 `start_ts` 并钳制在 `[0, num_frames]`),
/// 避免首包 granule 非零的 OGG 在 seek(0) 时因 `0 < track.start_ts` 触发 OutOfRange。
fn seek_target_ts(index: usize, start_ts: i64, num_frames: usize) -> Timestamp {
    let clamped = index.min(num_frames) as i64;
    Timestamp::new(start_ts.saturating_add(clamped))
}

/// 将容器实际落点时间戳还原为相对音轨起点的逻辑帧号。
fn seek_actual_rel(actual_ts: Timestamp, start_ts: i64, num_frames: usize) -> usize {
    actual_ts.get().saturating_sub(start_ts).clamp(0, num_frames as i64) as usize
}

/// 单次拉包内允许连续跳过的损坏包上限(避免彻底损毁的流无限自旋)。
const MAX_CONSECUTIVE_DECODE_ERRORS: usize = 64;
/// 单条解码流最多打几条损坏帧警告,防止坏文件刷爆日志。
const MAX_LOGGED_DECODE_ERRORS: usize = 5;

/// 将损坏包的 `packet.dur` 换算为等长静音帧数,用于 `DecodeError` 容错占位,
/// 保证后续音频与谱面时钟零漂移。上限 1 秒,防止畸形包头声明超大时长导致爆内存。
fn packet_silence_frames(dur: u64, time_base: Option<TimeBase>, sample_rate: u32) -> usize {
    if sample_rate == 0 {
        return 0;
    }
    match time_base {
        Some(tb) => {
            let num = (dur as u128)
                .saturating_mul(tb.numer.get() as u128)
                .saturating_mul(sample_rate as u128);
            (num / tb.denom.get() as u128).min(sample_rate as u128) as usize
        }
        None => dur.min(sample_rate as u64) as usize,
    }
}

/// 容错拉取并解码下一个音轨包:
/// - `Ok(Some(frames))`:成功解码或以等长静音帧占位(允许空 Vec 表示被完全裁掉的 priming 包)。
/// - `Ok(None)`:流自然结束(或截断尾 `UnexpectedEof`)。
///
/// Symphonia 对 MP3 等流式容器的个别损坏帧(如 `mpa: huffman decode overrun`)
/// 会返回可恢复的 `Error::DecodeError`,并在内部自动清空 bit reservoir;若直接
/// 把该错误透传给 kira `DecodeScheduler`,kira 会立刻置 `encountered_error`
/// 并在下一音频回调把整条 BGM 停成 `Stopped`(表现为自然播到坏帧处 BGM 突然静音,
/// 而拖过该时间点重建流后又能正常出声)。此处按包时长填等长静音并继续解码,
/// 既不中断播放也不引入任何音画时间漂移。
fn decode_next_packet(
    format_reader: &mut dyn FormatReader,
    decoder: &mut dyn AudioDecoder,
    track_id: u32,
    sample_rate: u32,
    time_base: Option<TimeBase>,
    error_count: &mut usize,
) -> Result<Option<Vec<Frame>>, FromFileError> {
    let mut consecutive_errors = 0usize;
    loop {
        let packet = match format_reader.next_packet() {
            Ok(Some(packet)) if packet.track_id == track_id => packet,
            Ok(Some(_)) => continue,
            Ok(None) => return Ok(None),
            Err(SymphoniaError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                return Ok(None);
            }
            Err(SymphoniaError::DecodeError(msg)) => {
                *error_count = error_count.saturating_add(1);
                if *error_count <= MAX_LOGGED_DECODE_ERRORS {
                    log::warn!("[audio] 解封装遇到损坏包,跳过继续解码: {msg}");
                }
                consecutive_errors += 1;
                if consecutive_errors >= MAX_CONSECUTIVE_DECODE_ERRORS {
                    return Err(SymphoniaError::DecodeError(msg).into());
                }
                continue;
            }
            Err(SymphoniaError::ResetRequired) => {
                decoder.reset();
                consecutive_errors += 1;
                if consecutive_errors >= MAX_CONSECUTIVE_DECODE_ERRORS {
                    return Err(SymphoniaError::ResetRequired.into());
                }
                continue;
            }
            Err(e) => return Err(e.into()),
        };

        match decoder.decode(&packet) {
            Ok(buffer) => return Ok(Some(load_frames_from_buffer_ref(&buffer)?)),
            Err(SymphoniaError::DecodeError(msg)) => {
                *error_count = error_count.saturating_add(1);
                let silence = packet_silence_frames(packet.dur.get(), time_base, sample_rate);
                if *error_count <= MAX_LOGGED_DECODE_ERRORS {
                    log::warn!(
                        "[audio] 解码遇到损坏帧(pts={}, 以 {} 静音帧占位保持同步): {msg}",
                        packet.pts.get(),
                        silence
                    );
                }
                if silence > 0 {
                    return Ok(Some(vec![Frame::ZERO; silence]));
                }
                consecutive_errors += 1;
                if consecutive_errors >= MAX_CONSECUTIVE_DECODE_ERRORS {
                    return Err(SymphoniaError::DecodeError(msg).into());
                }
            }
            Err(SymphoniaError::ResetRequired) => {
                decoder.reset();
                consecutive_errors += 1;
                if consecutive_errors >= MAX_CONSECUTIVE_DECODE_ERRORS {
                    return Err(SymphoniaError::ResetRequired.into());
                }
            }
            Err(SymphoniaError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                let silence = packet_silence_frames(packet.dur.get(), time_base, sample_rate);
                if silence > 0 {
                    return Ok(Some(vec![Frame::ZERO; silence]));
                }
                return Ok(None);
            }
            Err(e) => return Err(e.into()),
        }
    }
}

/// 容错整曲解码为内存 `StaticSoundData`(替代 `kira::StaticSoundData::from_file`),
/// 用于顺序解码回退与 SoundTouch 变速预处理,遇到个别损坏帧时以静音占位而非整曲失败。
pub fn decode_static_sound_file(path: &Path) -> Result<StaticSoundData, FromFileError> {
    let file = std::fs::File::open(path)?;
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    decode_static_sound_source(Box::new(file), &hint)
}

fn decode_static_sound_source(
    media_source: Box<dyn MediaSource>,
    hint: &Hint,
) -> Result<StaticSoundData, FromFileError> {
    let mss = MediaSourceStream::new(media_source, Default::default());
    let mut format_reader =
        symphonia::default::get_probe().probe(hint, mss, Default::default(), Default::default())?;
    let default_track = format_reader
        .default_track(TrackType::Audio)
        .ok_or(FromFileError::NoDefaultTrack)?;
    let audio_params = match default_track.codec_params.as_ref() {
        Some(CodecParameters::Audio(p)) => p,
        _ => return Err(FromFileError::NoDefaultTrack),
    };
    let sample_rate = audio_params
        .sample_rate
        .ok_or(FromFileError::UnknownSampleRate)?;
    let track_id = default_track.id;
    let time_base = default_track.time_base;
    let mut decoder =
        symphonia::default::get_codecs().make_audio_decoder(audio_params, &Default::default())?;
    let mut frames = Vec::new();
    let mut error_count = 0usize;
    while let Some(mut chunk) = decode_next_packet(
        format_reader.as_mut(),
        decoder.as_mut(),
        track_id,
        sample_rate,
        time_base,
        &mut error_count,
    )? {
        frames.append(&mut chunk);
    }
    Ok(StaticSoundData {
        sample_rate,
        frames: frames.into(),
        settings: StaticSoundSettings::default(),
        slice: None,
    })
}

/// 流式 Symphonia 解码器:替代 `kira 0.12.6` 内置 `SymphoniaDecoder`。
///
/// 解决三处上游缺陷:
/// 1. `kira` 的 `DecodeScheduler::new` 在 `start_position = 0` 时也会强行
///    `seek(0)`,且忽略 `track.start_ts` —— 首帧 `start_ts > 0` 的 OGG 会直接
///    报 `SeekError(OutOfRange)`。本解码器在刚打开且目标为 0 时直接跳过 seek,
///    真正 seek 时统一叠加 `start_ts` 并钳制上界。
/// 2. 探测时附带文件扩展名 Hint,并兼容任意声道位深转换。
/// 3. 单包 `DecodeError` / `ResetRequired` / 截断尾 `UnexpectedEof` 容错恢复
///    (坏帧按 `packet.dur` 补静音保持音画同步),防止 kira 因个别损坏帧直接杀掉整条流。
struct SymphoniaStreamDecoder {
    format_reader: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    sample_rate: u32,
    num_frames: usize,
    track_id: u32,
    /// 音轨时间基准(用于将损坏包的 `packet.dur` 精确换算为静音帧数)。
    time_base: Option<TimeBase>,
    /// 容器音轨的起始时间戳(常见为 0;裁剪/重封装 OGG 可能为正数)。
    start_ts: i64,
    /// 流尚未读取过任何包也未 seek 离开开头:此时 `seek(0)` 是无害空操作。
    at_start: bool,
    /// 已记录的损坏帧计数(日志限流用)。
    decode_error_count: usize,
}

impl SymphoniaStreamDecoder {
    fn from_file(path: &Path) -> Result<Self, FromFileError> {
        let file = std::fs::File::open(path)?;
        let mut hint = Hint::new();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }
        Self::from_source(Box::new(file), &hint)
    }

    fn from_source(media_source: Box<dyn MediaSource>, hint: &Hint) -> Result<Self, FromFileError> {
        let mss = MediaSourceStream::new(media_source, Default::default());
        let format_reader = symphonia::default::get_probe().probe(
            hint,
            mss,
            Default::default(),
            Default::default(),
        )?;
        let default_track = format_reader
            .default_track(TrackType::Audio)
            .ok_or(FromFileError::NoDefaultTrack)?;
        let audio_params = match default_track.codec_params.as_ref() {
            Some(CodecParameters::Audio(p)) => p,
            _ => return Err(FromFileError::NoDefaultTrack),
        };
        let sample_rate = audio_params
            .sample_rate
            .ok_or(FromFileError::UnknownSampleRate)?;
        let num_frames = default_track
            .num_frames
            .ok_or(FromFileError::UnknownDuration)?
            .try_into()
            .map_err(|_| FromFileError::UnknownDuration)?;
        let time_base = default_track.time_base;
        let start_ts = default_track.start_ts.get();
        let track_id = default_track.id;
        let decoder =
            symphonia::default::get_codecs().make_audio_decoder(audio_params, &Default::default())?;
        Ok(Self {
            format_reader,
            decoder,
            sample_rate,
            num_frames,
            track_id,
            time_base,
            start_ts,
            at_start: true,
            decode_error_count: 0,
        })
    }
}

impl StreamingDecoder for SymphoniaStreamDecoder {
    type Error = FromFileError;

    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn num_frames(&self) -> usize {
        self.num_frames
    }

    fn decode(&mut self) -> Result<Vec<Frame>, Self::Error> {
        self.at_start = false;
        loop {
            match decode_next_packet(
                self.format_reader.as_mut(),
                self.decoder.as_mut(),
                self.track_id,
                self.sample_rate,
                self.time_base,
                &mut self.decode_error_count,
            )? {
                Some(frames) if frames.is_empty() => continue,
                Some(frames) => return Ok(frames),
                None => return Ok(vec![]),
            }
        }
    }

    fn seek(&mut self, index: usize) -> Result<usize, Self::Error> {
        let clamped = index.min(self.num_frames);
        // 刚打开文件就在流起点:跳过无意义 seek,避免 0ms 起播触发 demuxer 边界异常
        if clamped == 0 && self.at_start {
            return Ok(0);
        }
        let target = seek_target_ts(clamped, self.start_ts, self.num_frames);
        let seeked_to = self.format_reader.seek(
            SeekMode::Accurate,
            SeekTo::Timestamp {
                ts: target,
                track_id: self.track_id,
            },
        )?;
        self.decoder.reset();
        self.at_start = false;
        Ok(seek_actual_rel(seeked_to.actual_ts, self.start_ts, self.num_frames))
    }
}

/// 顺序解码回退适配器:当极少数畸形容器无法流式打开/seek 时,用
/// 容错解码器顺序解码到内存并包装为 `StreamingDecoder`,
/// 保证任何可读音频都能零报错起播与任意位置 seek。
struct StaticStreamDecoder {
    frames: Arc<[Frame]>,
    sample_rate: u32,
    cursor: usize,
}

impl StaticStreamDecoder {
    const CHUNK_FRAMES: usize = 2048;

    fn from_file(path: &Path) -> Result<Self, FromFileError> {
        let data = decode_static_sound_file(path)?;
        Ok(Self {
            frames: data.frames,
            sample_rate: data.sample_rate,
            cursor: 0,
        })
    }
}

impl StreamingDecoder for StaticStreamDecoder {
    type Error = FromFileError;

    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn num_frames(&self) -> usize {
        self.frames.len()
    }

    fn decode(&mut self) -> Result<Vec<Frame>, Self::Error> {
        if self.cursor >= self.frames.len() {
            return Ok(vec![]);
        }
        let end = (self.cursor + Self::CHUNK_FRAMES).min(self.frames.len());
        let chunk = self.frames[self.cursor..end].to_vec();
        self.cursor = end;
        Ok(chunk)
    }

    fn seek(&mut self, index: usize) -> Result<usize, Self::Error> {
        self.cursor = index.min(self.frames.len());
        Ok(self.cursor)
    }
}

fn load_frames_from_buffer_ref(
    buffer: &GenericAudioBufferRef,
) -> Result<Vec<Frame>, FromFileError> {
    match buffer {
        GenericAudioBufferRef::U8(b) => load_frames_from_buffer(b),
        GenericAudioBufferRef::U16(b) => load_frames_from_buffer(b),
        GenericAudioBufferRef::U24(b) => load_frames_from_buffer(b),
        GenericAudioBufferRef::U32(b) => load_frames_from_buffer(b),
        GenericAudioBufferRef::S8(b) => load_frames_from_buffer(b),
        GenericAudioBufferRef::S16(b) => load_frames_from_buffer(b),
        GenericAudioBufferRef::S24(b) => load_frames_from_buffer(b),
        GenericAudioBufferRef::S32(b) => load_frames_from_buffer(b),
        GenericAudioBufferRef::F32(b) => load_frames_from_buffer(b),
        GenericAudioBufferRef::F64(b) => load_frames_from_buffer(b),
    }
}

fn load_frames_from_buffer<S: Sample>(buffer: &AudioBuffer<S>) -> Result<Vec<Frame>, FromFileError>
where
    f32: FromSample<S>,
{
    match buffer.num_planes() {
        1 => Ok(buffer
            .plane(0)
            .unwrap()
            .iter()
            .map(|s| Frame::from_mono((*s).into_sample()))
            .collect()),
        2 => Ok(buffer
            .plane(0)
            .unwrap()
            .iter()
            .zip(buffer.plane(1).unwrap().iter())
            .map(|(l, r)| Frame::new((*l).into_sample(), (*r).into_sample()))
            .collect()),
        _ => Err(FromFileError::UnsupportedChannelConfiguration),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 设备枚举/按 id 解析冒烟:枚举不 panic;本机有设备时 id 能回查。
    /// (无输出设备的 CI 机器上仅验证不 panic。)
    #[test]
    fn audio_device_enumerate_and_lookup() {
        let devs = output_devices();
        if let Some((id, name)) = devs.first().cloned() {
            assert!(!id.is_empty() && !name.is_empty());
            assert!(
                device_by_id(&id).is_some(),
                "枚举出的设备应能按 id 回查"
            );
        }
        assert!(device_by_id("").is_none(), "空 id 不应解析出设备");
        assert!(device_by_id("不存在的设备id").is_none());
    }

    /// 并发池容量与 lazer(`osu-replay-render::hitsound` 的
    /// `HitSample::voice_cap`)一致:普通采样 6,单实例复用的
    /// `spinnerbonus-max` / `combobreak` 只 1 个槽。
    #[test]
    fn hitsound_concurrency_matches_lazer() {
        assert_eq!(hitsound_concurrency("hitnormal"), SAMPLE_CONCURRENCY);
        assert_eq!(hitsound_concurrency("hitclap"), SAMPLE_CONCURRENCY);
        assert_eq!(hitsound_concurrency("slidertick"), SAMPLE_CONCURRENCY);
        assert_eq!(hitsound_concurrency("spinnerbonus"), SAMPLE_CONCURRENCY);
        assert_eq!(hitsound_concurrency("spinnerbonus-max"), 1);
        assert_eq!(hitsound_concurrency("combobreak"), 1);
        assert_eq!(SAMPLE_CONCURRENCY, 6, "OsuGameBase.SAMPLE_CONCURRENCY");
    }

    /// 声像必须夹在 [0,1]:aspire 的 `pixelLength = i32::MAX` 滑条会把
    /// 路径位置放大到 ~1.5e9(见 `osu-replay-render` 的 `balance`),不夹
    /// 的话 kira 会收到越界 panning。
    #[test]
    fn osu_panning_clamps_out_of_range_positions() {
        assert!((osu_panning(0.0) - 0.4).abs() < 1e-6, "最左:bal=-0.2 → 0.4");
        assert!((osu_panning(512.0) - 0.6).abs() < 1e-6, "最右:bal=+0.2 → 0.6");
        assert_eq!(osu_panning(256.0), 0.5);
        for x in [1518500608.0f32, -1518500608.0, 1.0e30, -1.0e30] {
            let p = osu_panning(x);
            assert!((0.0..=1.0).contains(&p), "osu_panning({x}) = {p} 必须落在 [0,1]");
        }
        assert_eq!(osu_panning(1518500608.0), 1.0, "越界 → 硬右");
        assert_eq!(osu_panning(-1518500608.0), 0.0, "越界 → 硬左");
    }

    /// 音轨 `start_ts > 0`(如带非零首包 granule 的 OGG)时,seek 目标必须叠加
    /// `start_ts` 且不超 `num_frames`,落点时间戳需还原为相对逻辑帧号。
    #[test]
    fn seek_timestamp_offsets_by_track_start_ts_and_clamps() {
        // 常规 start_ts = 0
        assert_eq!(seek_target_ts(0, 0, 1000).get(), 0);
        assert_eq!(seek_target_ts(500, 0, 1000).get(), 500);
        assert_eq!(seek_target_ts(5000, 0, 1000).get(), 1000);
        // MP3 pre-roll 返回负 actual_ts 时还原为 0
        assert_eq!(seek_actual_rel(Timestamp::new(-576), 0, 1000), 0);

        // 带非零首包偏移的 OGG: start_ts = 2048
        assert_eq!(seek_target_ts(0, 2048, 10_000).get(), 2048);
        assert_eq!(seek_target_ts(3000, 2048, 10_000).get(), 5048);
        assert_eq!(seek_target_ts(99_999, 2048, 10_000).get(), 12_048);
        assert_eq!(seek_actual_rel(Timestamp::new(2048), 2048, 10_000), 0);
        assert_eq!(seek_actual_rel(Timestamp::new(5000), 2048, 10_000), 2952);
        assert_eq!(seek_actual_rel(Timestamp::new(1024), 2048, 10_000), 0);
    }

    /// 顺序解码回退适配器:任意位置 seek(含越界)均钳制到合法范围并正确出帧。
    #[test]
    fn static_stream_decoder_seeks_and_decodes_cleanly() {
        let frames: Arc<[Frame]> = (0..10).map(|i| Frame::from_mono(i as f32)).collect();
        let mut dec = StaticStreamDecoder {
            frames,
            sample_rate: 44_100,
            cursor: 0,
        };
        assert_eq!(dec.seek(0).unwrap(), 0);
        assert_eq!(dec.seek(4).unwrap(), 4);
        let chunk = dec.decode().unwrap();
        assert_eq!(chunk.len(), 6);
        assert_eq!(chunk[0].left, 4.0);
        assert_eq!(dec.decode().unwrap().len(), 0);
        assert_eq!(dec.seek(999).unwrap(), 10);
    }

    #[test]
    fn packet_silence_frames_converts_and_caps() {
        let tb_44k = TimeBase::try_new(1, 44_100);
        assert_eq!(packet_silence_frames(1152, tb_44k, 44_100), 1152);
        let tb_ms = TimeBase::try_new(1, 1_000);
        assert_eq!(packet_silence_frames(100, tb_ms, 44_100), 4_410);
        assert_eq!(packet_silence_frames(1152, None, 44_100), 1152);
        assert_eq!(packet_silence_frames(0, tb_44k, 44_100), 0);
        assert_eq!(packet_silence_frames(1152, tb_44k, 0), 0);
        // 畸形包头声明超大时长时封顶 1 秒,绝不爆内存
        assert_eq!(packet_silence_frames(u64::MAX, tb_44k, 44_100), 44_100);
        assert_eq!(packet_silence_frames(u64::MAX, None, 48_000), 48_000);
    }

    /// 构造 4 帧合法的 MPEG-1 Layer3 (32kbps/44100Hz/单声道,每帧 104 字节 / 1152 样本),
    /// 并将第 2 帧 side_info 破坏以触发 Symphonia `DecodeError`:
    /// 流式与整曲容错解码器都必须以等长静音占位并继续解码后续帧,总帧数零漂移。
    #[test]
    fn decoders_recover_from_corrupt_mp3_packet_without_drift() {
        // MPEG-1 Layer3, no CRC, 32kbps, 44100Hz, no padding, mono => 104 bytes/frame
        const FRAME_LEN: usize = 104;
        const HEADER: [u8; 4] = [0xFF, 0xFB, 0x10, 0xC0];
        let mut mp3 = Vec::with_capacity(FRAME_LEN * 5);
        // 第 0 帧: 标准 Info/Xing 头帧(单声道 side_info 占 17 字节,偏移 4+17=21)声明 4 个音频帧
        let mut info_frame = [0u8; FRAME_LEN];
        info_frame[..4].copy_from_slice(&HEADER);
        info_frame[21..25].copy_from_slice(b"Info");
        info_frame[25..29].copy_from_slice(&1u32.to_be_bytes()); // FRAMES_FLAG
        info_frame[29..33].copy_from_slice(&4u32.to_be_bytes()); // 4 audio frames
        mp3.extend_from_slice(&info_frame);
        for i in 0..4 {
            let mut frame = [0u8; FRAME_LEN];
            frame[..4].copy_from_slice(&HEADER);
            if i == 1 {
                // 破坏第 2 帧的 side_info / main_data,触发 Layer3 DecodeError
                frame[4..40].fill(0xFF);
            }
            mp3.extend_from_slice(&frame);
        }

        let mut hint = Hint::new();
        hint.with_extension("mp3");

        // 1. 流式解码器:不中断流,记录 1 次坏帧并输出完整 4×1152 帧
        let mut stream =
            SymphoniaStreamDecoder::from_source(Box::new(std::io::Cursor::new(mp3.clone())), &hint)
                .expect("应成功打开 MP3 流");
        let mut streamed_frames = 0usize;
        loop {
            let chunk = stream.decode().expect("损坏帧应被容错占位而非报错终止");
            if chunk.is_empty() {
                break;
            }
            streamed_frames += chunk.len();
        }
        assert_eq!(stream.decode_error_count, 1, "应恰好捕获并恢复 1 个损坏帧");
        assert_eq!(streamed_frames, 4 * 1152, "占位静音后总帧数必须保持 4×1152 零漂移");

        // 2. 整曲静态解码(StaticStreamDecoder 回退 & SoundTouch 变速共用):同样完整通过
        let static_data =
            decode_static_sound_source(Box::new(std::io::Cursor::new(mp3)), &hint)
                .expect("整曲容错解码不应因单个损坏帧失败");
        assert_eq!(static_data.sample_rate, 44_100);
        assert_eq!(static_data.frames.len(), 4 * 1152);
    }

    #[test]
    fn encode_audio_packet_header_and_payload_layout() {
        let samples = [0.25f32, -0.5, 0.75, 1.0];
        let pkt = encode_audio_packet(7, 48_000, &samples);
        assert_eq!(pkt.len(), AUDIO_FRAME_HEADER_SIZE + samples.len() * 4);
        assert_eq!(&pkt[0..4], b"ARAU");
        assert_eq!(u32::from_le_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]), 7);
        assert_eq!(u32::from_le_bytes([pkt[8], pkt[9], pkt[10], pkt[11]]), 48_000);
        for (i, &expected) in samples.iter().enumerate() {
            let off = AUDIO_FRAME_HEADER_SIZE + i * 4;
            let got = f32::from_le_bytes([pkt[off], pkt[off + 1], pkt[off + 2], pkt[off + 3]]);
            assert_eq!(got, expected);
        }
    }

    #[test]
    fn bridge_audio_backend_initializes_and_updates_sample_rate() {
        let srv = WeAudioServer::start(48_000).expect("启动 WE 音频服务失败");
        assert!(srv.port() > 0);
        let gen0 = srv.generation();
        let out = AudioOut::new_bridge(48_000, srv.clone()).expect("创建 Bridge AudioOut 失败");
        assert!(out.is_bridge());

        out.set_bridge_sample_rate(44_100);
        assert_eq!(srv.sample_rate(), 44_100);
        assert!(srv.generation() > gen0, "切换采样率应递增 generation");

        let gen1 = srv.generation();
        out.reset_bridge_stream();
        assert_eq!(srv.generation(), gen1 + 1);

        drop(out);
        srv.stop();
    }
}
