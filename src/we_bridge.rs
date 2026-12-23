//! Wallpaper Engine 极简控制信标桥接服务（主进程常驻，仅传递轻量 JSON 控制与协议层 Ping/Pong）。
//!
//! ## 设计要点
//! - **零外部网络依赖**：内置 RFC 6455 SHA-1 握手与帧编解码，并导出给 `src/audio.rs` 复用。
//! - **防假死心跳**：每 3s 发送 RFC 6455 `Ping (0x9)`，超过 6.5s 无任何回包（含 `Pong`）即断开清理，
//!   不受 WE `setPaused` 节流 JS 定时器影响。
//! - **防抖状态机**：收到 `goodbye` 主动切走仅等待 150ms 快停；无 `goodbye` 意外断开（如 WE 属性刷新）
//!   保留 600ms 宽限期，期间重连不断画面不断音。
//! - **唯一 Audio Leader 选举**：多屏同时挂载多个信标时，仅给未暂停的最小 `id` 信标下发真实
//!   `audioPort`，其余信标收到 `audioPort: 0`，彻底避免多屏重音。

use base64::Engine;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 默认本地控制 WebSocket 端口（仅绑定 127.0.0.1）。
pub const DEFAULT_PORT: u16 = 19720;
/// 安装到 `<WE>/projects/myprojects/` 下的极简控制壁纸项目目录名。
#[cfg_attr(not(windows), allow(dead_code))]
pub const WE_PROJECT_DIR_NAME: &str = "aria_control";
/// 默认音频采样率（客户端未上报时兜底）。
pub const DEFAULT_SAMPLE_RATE: u32 = 48_000;

/// RFC 6455 握手魔串。
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
/// 主动发送 goodbye 断开后的快停宽限期。
const GOODBYE_GRACE: Duration = Duration::from_millis(150);
/// 意外断开（如 WE 刷新属性）的防抖宽限期。
const DROP_GRACE: Duration = Duration::from_millis(600);
/// 服务端主动下发 RFC 6455 Ping 的间隔。
const PING_INTERVAL: Duration = Duration::from_secs(3);
/// 客户端超过该时长未收到任何帧（含 Pong）即判定假死。
const PONG_TIMEOUT: Duration = Duration::from_millis(6500);
/// 仲裁与心跳线程 tick 周期。
const HEARTBEAT_TICK: Duration = Duration::from_millis(100);

// ============================================================================
// 轻量 SHA-1 与 RFC 6455 WebSocket 编解码（无外部网络依赖，供 src/audio.rs 复用）
// ============================================================================

/// 标准 FIPS 180-4 SHA-1 摘要（仅用于 WebSocket `Sec-WebSocket-Accept`）。
pub fn sha1(input: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (input.len() as u64) * 8;
    let mut msg = input.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 80];
    for chunk in msg.chunks_exact(64) {
        for (i, slot) in w.iter_mut().take(16).enumerate() {
            let b = &chunk[i * 4..i * 4 + 4];
            *slot = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

pub fn ws_accept_key(client_key: &str) -> String {
    let mut combined = String::with_capacity(client_key.len() + WS_GUID.len());
    combined.push_str(client_key.trim());
    combined.push_str(WS_GUID);
    let digest = sha1(combined.as_bytes());
    base64::engine::general_purpose::STANDARD.encode(digest)
}

/// 从原始 HTTP Upgrade 请求文本中提取 `Sec-WebSocket-Key`（放行 `Origin: null`）。
pub fn parse_ws_key(req: &str) -> Option<String> {
    for line in req.split("\r\n").skip(1) {
        if let Some((name, val)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("sec-websocket-key") {
                let k = val.trim();
                if !k.is_empty() {
                    return Some(k.to_string());
                }
            }
        }
    }
    None
}

/// 执行 RFC 6455 服务端握手（不拦截 CEF `file://` 的 `Origin: null`）。
pub fn ws_handshake(stream: &mut TcpStream) -> Result<(), String> {
    let _ = stream.set_nonblocking(false);
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| format!("set_read_timeout: {e}"))?;
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        let n = stream.read(&mut chunk).map_err(|e| format!("读握手失败: {e}"))?;
        if n == 0 {
            return Err("握手期间连接关闭".into());
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
        if buf.len() > 16 * 1024 {
            return Err("HTTP 握手头过大".into());
        }
    }
    let req = std::str::from_utf8(&buf).map_err(|_| "握手请求非 UTF-8".to_string())?;
    let key = parse_ws_key(req).ok_or_else(|| "缺少 Sec-WebSocket-Key".to_string())?;
    let accept = ws_accept_key(&key);
    let resp = format!(
        "HTTP/1.1 101 Switching Protocols\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    stream
        .write_all(resp.as_bytes())
        .map_err(|e| format!("发送握手响应失败: {e}"))?;
    stream.flush().map_err(|e| format!("flush 握手响应失败: {e}"))?;
    let _ = stream.set_read_timeout(None);
    Ok(())
}

/// 写入一帧 RFC 6455 服务端帧（FIN=1，无掩码）。
pub fn ws_write_frame(stream: &mut TcpStream, opcode: u8, payload: &[u8]) -> std::io::Result<()> {
    let mut hdr = [0u8; 10];
    hdr[0] = 0x80 | (opcode & 0x0F);
    let len = payload.len();
    let hdr_len = if len <= 125 {
        hdr[1] = len as u8;
        2
    } else if len <= u16::MAX as usize {
        hdr[1] = 126;
        hdr[2..4].copy_from_slice(&(len as u16).to_be_bytes());
        4
    } else {
        hdr[1] = 127;
        hdr[2..10].copy_from_slice(&(len as u64).to_be_bytes());
        10
    };
    stream.write_all(&hdr[..hdr_len])?;
    if !payload.is_empty() {
        stream.write_all(payload)?;
    }
    Ok(())
}

/// 编码一帧 RFC 6455 服务端帧到 `Vec<u8>`（供测试使用）。
#[cfg(test)]
pub fn ws_encode_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(10 + payload.len());
    out.push(0x80 | (opcode & 0x0F));
    let len = payload.len();
    if len <= 125 {
        out.push(len as u8);
    } else if len <= u16::MAX as usize {
        out.push(126);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(127);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }
    out.extend_from_slice(payload);
    out
}

/// 从 `Read` 读取一帧完整的 RFC 6455 帧（处理分片、解掩码）。
/// 返回 `Ok(None)` 表示连接正常 EOF；`Err` 表示协议或 IO 错误。
pub fn ws_read_frame<R: Read>(reader: &mut R) -> std::io::Result<Option<(u8, Vec<u8>)>> {
    let mut acc_opcode = 0u8;
    let mut acc_payload = Vec::new();
    let mut in_frag = false;

    loop {
        let mut h2 = [0u8; 2];
        match reader.read_exact(&mut h2) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof && !in_frag => {
                return Ok(None);
            }
            Err(e) => return Err(e),
        }
        let fin = (h2[0] & 0x80) != 0;
        let opcode = h2[0] & 0x0F;
        let masked = (h2[1] & 0x80) != 0;
        let len_code = h2[1] & 0x7F;

        let len: usize = match len_code {
            0..=125 => len_code as usize,
            126 => {
                let mut ext = [0u8; 2];
                reader.read_exact(&mut ext)?;
                u16::from_be_bytes(ext) as usize
            }
            _ => {
                let mut ext = [0u8; 8];
                reader.read_exact(&mut ext)?;
                let v = u64::from_be_bytes(ext);
                if v > 16 * 1024 * 1024 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "WebSocket 帧过大",
                    ));
                }
                v as usize
            }
        };

        let mask = if masked {
            let mut m = [0u8; 4];
            reader.read_exact(&mut m)?;
            Some(m)
        } else {
            None
        };

        let mut payload = vec![0u8; len];
        if len > 0 {
            reader.read_exact(&mut payload)?;
            if let Some(m) = mask {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= m[i & 3];
                }
            }
        }

        // 控制帧（Ping/Pong/Close）允许插入分片之间，立即返回给上层处理。
        if opcode >= 0x8 {
            return Ok(Some((opcode, payload)));
        }
        if opcode == 0x0 {
            acc_payload.extend_from_slice(&payload);
            if fin {
                return Ok(Some((acc_opcode, acc_payload)));
            }
        } else if fin {
            return Ok(Some((opcode, payload)));
        } else {
            in_frag = true;
            acc_opcode = opcode;
            acc_payload = payload;
        }
    }
}

// ============================================================================
// WeBridgeServer：WE 信标仲裁状态机 + RFC 6455 心跳 + Audio Leader 选举
// ============================================================================

/// 对外暴露的 WE 联动实时快照。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WeBridgeSnapshot {
    /// 至少有一个活跃信标或仍处于断连防抖宽限期内。
    pub active: bool,
    /// 所有活跃信标都已上报 `setPaused(true)`。
    pub paused: bool,
    /// 当前已连接的信标数量。
    pub client_count: usize,
    /// 当前生效的音频采样率（来自 Audio Leader 或最新上报）。
    pub sample_rate: u32,
    /// 客户端上报的音频输出延迟（ms）。
    pub audio_delay_ms: f32,
    /// 客户端上报的 WE 全局 FPS 上限。
    pub engine_fps: u32,
}

impl Default for WeBridgeSnapshot {
    fn default() -> Self {
        Self {
            active: false,
            paused: false,
            client_count: 0,
            sample_rate: DEFAULT_SAMPLE_RATE,
            audio_delay_ms: 0.0,
            engine_fps: 0,
        }
    }
}

struct ClientRecord {
    writer: Arc<Mutex<TcpStream>>,
    sample_rate: u32,
    audio_delay_ms: f32,
    engine_fps: u32,
    paused: bool,
    saw_goodbye: bool,
    last_rx_at: Instant,
    last_ping_at: Instant,
    /// 已发送过的最新 state 快照，避免重复推送。
    last_sent_state: Option<(bool, bool, u16)>,
}

/// 纯状态机内核（持有所有连接元数据与防抖计时，便于单元测试）。
struct BridgeState {
    clients: BTreeMap<u64, ClientRecord>,
    active: bool,
    paused: bool,
    /// 客户端归零后的停用截止时刻（Some 表示处于宽限停用期）。
    grace_deadline: Option<Instant>,
    audio_leader_id: Option<u64>,
    audio_port: u16,
    rendering: bool,
    playing: bool,
}

impl BridgeState {
    fn new() -> Self {
        Self {
            clients: BTreeMap::new(),
            active: false,
            paused: false,
            grace_deadline: None,
            audio_leader_id: None,
            audio_port: 0,
            rendering: false,
            playing: false,
        }
    }

    fn on_client_connected(&mut self, id: u64, writer: Arc<Mutex<TcpStream>>, now: Instant) {
        self.clients.insert(
            id,
            ClientRecord {
                writer,
                sample_rate: DEFAULT_SAMPLE_RATE,
                audio_delay_ms: 0.0,
                engine_fps: 0,
                paused: false,
                saw_goodbye: false,
                last_rx_at: now,
                last_ping_at: now,
                last_sent_state: None,
            },
        );
        self.grace_deadline = None;
        self.recompute(now);
    }

    fn on_client_disconnected(&mut self, id: u64, now: Instant) {
        let Some(rec) = self.clients.remove(&id) else {
            return;
        };
        if self.clients.is_empty() && self.active {
            let grace = if rec.saw_goodbye {
                GOODBYE_GRACE
            } else {
                DROP_GRACE
            };
            self.grace_deadline = Some(now + grace);
            self.audio_leader_id = None;
        } else {
            self.recompute(now);
        }
    }

    fn tick(&mut self, now: Instant) {
        if self.clients.is_empty() {
            if let Some(deadline) = self.grace_deadline {
                if now >= deadline {
                    self.active = false;
                    self.paused = false;
                    self.grace_deadline = None;
                    self.audio_leader_id = None;
                }
            }
        }
    }

    fn recompute(&mut self, _now: Instant) {
        if self.clients.is_empty() {
            // 由 on_client_disconnected / tick 管理宽限期。
            self.audio_leader_id = None;
            return;
        }
        self.active = true;
        self.grace_deadline = None;
        self.paused = self.clients.values().all(|c| c.paused);
        // 选举唯一 Audio Leader：未暂停的活跃信标中取最小 id。
        self.audio_leader_id = self
            .clients
            .iter()
            .find(|(_, c)| !c.paused)
            .map(|(id, _)| *id);
    }

    fn snapshot(&self) -> WeBridgeSnapshot {
        let leader = self.audio_leader_id.and_then(|id| self.clients.get(&id));
        let fallback = leader.or_else(|| self.clients.values().next());
        let sample_rate = fallback
            .map(|c| c.sample_rate)
            .filter(|&sr| (8000..=192_000).contains(&sr))
            .unwrap_or(DEFAULT_SAMPLE_RATE);
        let audio_delay_ms = leader
            .map(|c| c.audio_delay_ms)
            .unwrap_or(0.0)
            .clamp(0.0, 250.0);
        let engine_fps = self
            .clients
            .values()
            .filter(|c| !c.paused)
            .map(|c| c.engine_fps)
            .max()
            .unwrap_or(0);
        WeBridgeSnapshot {
            active: self.active,
            paused: self.active && self.paused,
            client_count: self.clients.len(),
            sample_rate,
            audio_delay_ms,
            engine_fps,
        }
    }

    /// 收集当前需要下发 `state` 的目标 `(writer, json_text)` 列表，并更新缓存。
    fn collect_state_updates(&mut self) -> Vec<(Arc<Mutex<TcpStream>>, String)> {
        let mut out = Vec::new();
        let leader = self.audio_leader_id;
        let port = self.audio_port;
        let rendering = self.rendering;
        let playing = self.playing;
        for (id, c) in self.clients.iter_mut() {
            let assigned_port = if leader == Some(*id) { port } else { 0 };
            let target = (rendering, playing, assigned_port);
            if c.last_sent_state == Some(target) {
                continue;
            }
            c.last_sent_state = Some(target);
            let json = serde_json::json!({
                "type": "state",
                "rendering": rendering,
                "playing": playing,
                "audioPort": assigned_port,
            })
            .to_string();
            out.push((c.writer.clone(), json));
        }
        out
    }

    /// 收集需要发送 Ping 的连接与超时的僵尸连接。
    fn collect_heartbeats(&mut self, now: Instant) -> (Vec<Arc<Mutex<TcpStream>>>, Vec<Arc<Mutex<TcpStream>>>) {
        let mut to_ping = Vec::new();
        let mut to_close = Vec::new();
        for c in self.clients.values_mut() {
            if now.saturating_duration_since(c.last_rx_at) >= PONG_TIMEOUT {
                to_close.push(c.writer.clone());
            } else if now.saturating_duration_since(c.last_ping_at) >= PING_INTERVAL {
                c.last_ping_at = now;
                to_ping.push(c.writer.clone());
            }
        }
        (to_ping, to_close)
    }
}

fn send_state_batch(batch: Vec<(Arc<Mutex<TcpStream>>, String)>) {
    for (writer, text) in batch {
        if let Ok(mut sock) = writer.lock() {
            let _ = ws_write_frame(&mut sock, 0x1, text.as_bytes());
        }
    }
}

/// Aria 主进程持有的常驻 WE 控制信标服务端。
pub struct WeBridgeServer {
    port: u16,
    next_id: AtomicU64,
    shutdown: AtomicBool,
    state: Mutex<BridgeState>,
}

impl WeBridgeServer {
    pub fn start(port: u16) -> Result<Arc<Self>, String> {
        let addr = format!("127.0.0.1:{port}");
        let listener = TcpListener::bind(&addr)
            .map_err(|e| format!("绑定 WE 控制端口 {addr} 失败: {e}"))?;
        let actual_port = listener.local_addr().map(|a| a.port()).unwrap_or(port);
        let _ = listener.set_nonblocking(true);

        let server = Arc::new(Self {
            port: actual_port,
            next_id: AtomicU64::new(1),
            shutdown: AtomicBool::new(false),
            state: Mutex::new(BridgeState::new()),
        });

        let accept_srv = server.clone();
        std::thread::Builder::new()
            .name("aria-we-bridge-accept".into())
            .spawn(move || accept_loop(accept_srv, listener))
            .map_err(|e| format!("启动 WE 控制监听线程失败: {e}"))?;

        let hb_srv = server.clone();
        std::thread::Builder::new()
            .name("aria-we-bridge-hb".into())
            .spawn(move || heartbeat_loop(hb_srv))
            .map_err(|e| format!("启动 WE 控制心跳线程失败: {e}"))?;

        log::info!("[we-bridge] 控制信标服务已启动: ws://127.0.0.1:{actual_port}");
        Ok(server)
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn set_audio_port(&self, port: u16) {
        let batch = {
            let Ok(mut st) = self.state.lock() else {
                return;
            };
            if st.audio_port == port {
                return;
            }
            st.audio_port = port;
            st.collect_state_updates()
        };
        send_state_batch(batch);
    }

    pub fn set_aria_state(&self, rendering: bool, playing: bool) {
        let batch = {
            let Ok(mut st) = self.state.lock() else {
                return;
            };
            if st.rendering == rendering && st.playing == playing {
                return;
            }
            st.rendering = rendering;
            st.playing = playing;
            st.collect_state_updates()
        };
        send_state_batch(batch);
    }

    pub fn snapshot(&self) -> WeBridgeSnapshot {
        self.state
            .lock()
            .map(|st| st.snapshot())
            .unwrap_or_default()
    }

    pub fn stop(&self) {
        if self.shutdown.swap(true, Ordering::SeqCst) {
            return;
        }
        let writers: Vec<Arc<Mutex<TcpStream>>> = self
            .state
            .lock()
            .map(|st| st.clients.values().map(|c| c.writer.clone()).collect())
            .unwrap_or_default();
        for w in writers {
            if let Ok(mut sock) = w.lock() {
                let _ = ws_write_frame(&mut sock, 0x8, &[]);
                let _ = sock.shutdown(Shutdown::Both);
            }
        }
        log::info!("[we-bridge] 控制信标服务已停止");
    }
}

impl Drop for WeBridgeServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn accept_loop(server: Arc<WeBridgeServer>, listener: TcpListener) {
    while !server.shutdown.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _peer)) => {
                let srv = server.clone();
                std::thread::Builder::new()
                    .name("aria-we-bridge-conn".into())
                    .spawn(move || handle_client(srv, stream))
                    .ok();
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                log::debug!("[we-bridge] accept 异常: {e}");
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

fn heartbeat_loop(server: Arc<WeBridgeServer>) {
    while !server.shutdown.load(Ordering::Acquire) {
        std::thread::sleep(HEARTBEAT_TICK);
        if server.shutdown.load(Ordering::Acquire) {
            break;
        }
        let now = Instant::now();
        let (to_ping, to_close, updates) = {
            let Ok(mut st) = server.state.lock() else {
                continue;
            };
            st.tick(now);
            let (p, c) = st.collect_heartbeats(now);
            let u = st.collect_state_updates();
            (p, c, u)
        };
        send_state_batch(updates);
        for w in to_ping {
            if let Ok(mut sock) = w.lock() {
                let _ = ws_write_frame(&mut sock, 0x9, &[]);
            }
        }
        for w in to_close {
            log::info!("[we-bridge] 客户端心跳超时，主动断开");
            if let Ok(sock) = w.lock() {
                let _ = sock.shutdown(Shutdown::Both);
            }
        }
    }
}

fn handle_client(server: Arc<WeBridgeServer>, mut stream: TcpStream) {
    let peer = stream.peer_addr().ok();
    let _ = stream.set_nodelay(true);
    if let Err(e) = ws_handshake(&mut stream) {
        log::debug!("[we-bridge] WebSocket 握手失败 ({peer:?}): {e}");
        return;
    }

    let Ok(mut read_stream) = stream.try_clone() else {
        return;
    };
    let writer = Arc::new(Mutex::new(stream));
    let id = server.next_id.fetch_add(1, Ordering::Relaxed);
    let now = Instant::now();

    let updates = {
        let Ok(mut st) = server.state.lock() else {
            return;
        };
        st.on_client_connected(id, writer.clone(), now);
        st.collect_state_updates()
    };
    log::info!("[we-bridge] WE 信标已连接: id={id} peer={peer:?}");
    send_state_batch(updates);

    loop {
        if server.shutdown.load(Ordering::Acquire) {
            break;
        }
        let frame = match ws_read_frame(&mut read_stream) {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => {
                log::debug!("[we-bridge] WE 信标 id={id} 读结束: {e}");
                break;
            }
        };
        let rx_now = Instant::now();
        let (opcode, payload) = frame;
        match opcode {
            0x1 => {
                let updates = handle_client_json(&server, id, &payload, rx_now);
                send_state_batch(updates);
            }
            0x8 => {
                if let Ok(mut sock) = writer.lock() {
                    let _ = ws_write_frame(&mut sock, 0x8, &[]);
                }
                break;
            }
            0x9 => {
                if let Ok(mut st) = server.state.lock() {
                    if let Some(c) = st.clients.get_mut(&id) {
                        c.last_rx_at = rx_now;
                    }
                }
                if let Ok(mut sock) = writer.lock() {
                    let _ = ws_write_frame(&mut sock, 0xA, &payload);
                }
            }
            0xA => {
                if let Ok(mut st) = server.state.lock() {
                    if let Some(c) = st.clients.get_mut(&id) {
                        c.last_rx_at = rx_now;
                    }
                }
            }
            _ => {
                if let Ok(mut st) = server.state.lock() {
                    if let Some(c) = st.clients.get_mut(&id) {
                        c.last_rx_at = rx_now;
                    }
                }
            }
        }
    }

    let updates = {
        let Ok(mut st) = server.state.lock() else {
            return;
        };
        st.on_client_disconnected(id, Instant::now());
        st.collect_state_updates()
    };
    send_state_batch(updates);
    log::info!("[we-bridge] WE 信标已断开: id={id}");
}

fn handle_client_json(
    server: &WeBridgeServer,
    id: u64,
    payload: &[u8],
    now: Instant,
) -> Vec<(Arc<Mutex<TcpStream>>, String)> {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(payload) else {
        return Vec::new();
    };
    let Some(msg_type) = v["type"].as_str() else {
        return Vec::new();
    };
    let Ok(mut st) = server.state.lock() else {
        return Vec::new();
    };
    let Some(c) = st.clients.get_mut(&id) else {
        return Vec::new();
    };
    c.last_rx_at = now;

    match msg_type {
        "hello" => {
            if let Some(sr) = v["sampleRate"].as_u64() {
                let sr = sr as u32;
                if (8000..=192_000).contains(&sr) {
                    c.sample_rate = sr;
                }
            }
            if let Some(fps) = v["engineFps"].as_u64() {
                c.engine_fps = (fps as u32).min(500);
            }
            if let Some(paused) = v["paused"].as_bool() {
                c.paused = paused;
            }
            st.recompute(now);
            st.collect_state_updates()
        }
        "visibility" => {
            if let Some(paused) = v["paused"].as_bool() {
                c.paused = paused;
            }
            st.recompute(now);
            st.collect_state_updates()
        }
        "latency" => {
            if let Some(ms) = v["audioDelayMs"].as_f64() {
                if ms.is_finite() {
                    c.audio_delay_ms = (ms as f32).clamp(0.0, 250.0);
                }
            }
            Vec::new()
        }
        "goodbye" => {
            c.saw_goodbye = true;
            Vec::new()
        }
        _ => Vec::new(),
    }
}

// ============================================================================
// Wallpaper Engine 自动检测与极简控制壁纸导入
// ============================================================================

/// 从 Steam `libraryfolders.vdf` 文本中解析所有 `"path"` 字段（反转义 `\\`）。
pub fn parse_vdf_library_paths(vdf: &str) -> Vec<std::path::PathBuf> {
    let mut paths = Vec::new();
    for line in vdf.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("\"path\"") else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(after_open) = rest.strip_prefix('"') else {
            continue;
        };
        let mut raw = String::new();
        let mut chars = after_open.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                if let Some(next) = chars.next() {
                    raw.push(next);
                } else {
                    raw.push('\\');
                }
            } else if ch == '"' {
                break;
            } else {
                raw.push(ch);
            }
        }
        if !raw.is_empty() {
            paths.push(std::path::PathBuf::from(raw));
        }
    }
    paths
}

#[cfg(windows)]
fn is_we_dir(dir: &std::path::Path) -> bool {
    dir.is_dir()
        && (dir.join("wallpaper64.exe").is_file()
            || dir.join("wallpaper32.exe").is_file()
            || dir.join("projects").is_dir())
}

#[cfg(windows)]
fn push_unique_path(list: &mut Vec<std::path::PathBuf>, path: std::path::PathBuf) {
    if !path.as_os_str().is_empty()
        && !list
            .iter()
            .any(|p| p.to_string_lossy().eq_ignore_ascii_case(&path.to_string_lossy()))
    {
        list.push(path);
    }
}

/// 自动检测本机 Wallpaper Engine 安装目录。
///
/// 优先级：
/// 1. 环境变量 `ARIA_WE_DIR`
/// 2. 注册表 Steam App 431960 卸载项 / `HKCU\Software\WallpaperEngine`
/// 3. 注册表 Steam 安装路径及 `libraryfolders.vdf` 中记录的全部 Steam 库
/// 4. 常见盘符 `C:`..=`G:` 下的默认 Steam / SteamLibrary 目录
#[cfg(windows)]
pub fn detect_we_dir() -> Option<std::path::PathBuf> {
    use std::path::PathBuf;
    use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ};
    use winreg::RegKey;

    if let Some(env_dir) = std::env::var_os("ARIA_WE_DIR") {
        let p = PathBuf::from(env_dir);
        if is_we_dir(&p) {
            return Some(p);
        }
    }

    let mut we_candidates: Vec<PathBuf> = Vec::new();
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);

    let direct_keys = [
        (&hklm, r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\Steam App 431960", "InstallLocation"),
        (&hklm, r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\Steam App 431960", "InstallLocation"),
        (&hkcu, r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\Steam App 431960", "InstallLocation"),
        (&hkcu, r"Software\WallpaperEngine", "installDirectory"),
    ];
    for (root, subkey, val_name) in direct_keys {
        if let Ok(key) = root.open_subkey_with_flags(subkey, KEY_READ) {
            if let Ok(val) = key.get_value::<String, _>(val_name) {
                let p = PathBuf::from(val.trim());
                if is_we_dir(&p) {
                    return Some(p);
                }
                push_unique_path(&mut we_candidates, p);
            }
        }
    }

    let mut steam_roots: Vec<PathBuf> = Vec::new();
    let steam_keys = [
        (&hkcu, r"Software\Valve\Steam", "SteamPath"),
        (&hklm, r"SOFTWARE\WOW6432Node\Valve\Steam", "InstallPath"),
        (&hklm, r"SOFTWARE\Valve\Steam", "InstallPath"),
    ];
    for (root, subkey, val_name) in steam_keys {
        if let Ok(key) = root.open_subkey_with_flags(subkey, KEY_READ) {
            if let Ok(val) = key.get_value::<String, _>(val_name) {
                push_unique_path(&mut steam_roots, PathBuf::from(val.trim().replace('/', "\\")));
            }
        }
    }

    for drive in ['C', 'D', 'E', 'F', 'G'] {
        push_unique_path(&mut steam_roots, PathBuf::from(format!(r"{drive}:\Program Files (x86)\Steam")));
        push_unique_path(&mut steam_roots, PathBuf::from(format!(r"{drive}:\Steam")));
        push_unique_path(&mut steam_roots, PathBuf::from(format!(r"{drive}:\SteamLibrary")));
    }

    let mut lib_roots: Vec<PathBuf> = Vec::new();
    for root in steam_roots {
        push_unique_path(&mut lib_roots, root.clone());
        for rel in [r"steamapps\libraryfolders.vdf", r"config\libraryfolders.vdf"] {
            let vdf_path = root.join(rel);
            if let Ok(text) = std::fs::read_to_string(&vdf_path) {
                for lib in parse_vdf_library_paths(&text) {
                    push_unique_path(&mut lib_roots, lib);
                }
            }
        }
    }

    for lib in lib_roots {
        let candidate = lib.join("steamapps").join("common").join("wallpaper_engine");
        if is_we_dir(&candidate) {
            return Some(candidate);
        }
    }

    we_candidates.into_iter().find(|p| is_we_dir(p))
}

#[cfg(windows)]
fn is_we_package_dir(dir: &std::path::Path) -> bool {
    dir.join("project.json").is_file() && dir.join("index.html").is_file()
}

#[cfg(windows)]
fn we_package_source() -> Option<std::path::PathBuf> {
    use std::path::{Path, PathBuf};
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(p) = std::env::var_os("ARIA_WE_PACKAGE") {
        candidates.push(PathBuf::from(p));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("wallpaper-engine"));
            if let Some(parent2) = dir.parent().and_then(|p| p.parent()) {
                candidates.push(parent2.join("wallpaper-engine"));
            }
        }
    }
    if let Some(manifest_dir) = option_env!("CARGO_MANIFEST_DIR") {
        candidates.push(Path::new(manifest_dir).join("wallpaper-engine"));
    }
    candidates.into_iter().find(|p| is_we_package_dir(p))
}

#[cfg(windows)]
fn to_wide_null(s: &str) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

#[cfg(windows)]
fn quote_win_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.chars().any(|c| matches!(c, ' ' | '\t' | '\n' | '"')) {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
            out.push('"');
            backslashes = 0;
        } else {
            out.extend(std::iter::repeat_n('\\', backslashes));
            out.push(ch);
            backslashes = 0;
        }
    }
    // 末尾反斜杠必须加倍，避免转义闭合引号。
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
    out
}

#[cfg(windows)]
#[repr(C)]
struct ShellExecuteInfoW {
    cb_size: u32,
    f_mask: u32,
    hwnd: *mut std::ffi::c_void,
    lp_verb: *const u16,
    lp_file: *const u16,
    lp_parameters: *const u16,
    lp_directory: *const u16,
    n_show: i32,
    h_inst_app: *mut std::ffi::c_void,
    lp_id_list: *mut std::ffi::c_void,
    lp_class: *const u16,
    hkey_class: *mut std::ffi::c_void,
    dw_hot_key: u32,
    h_icon_or_monitor: *mut std::ffi::c_void,
    h_process: *mut std::ffi::c_void,
}

#[cfg(windows)]
#[link(name = "shell32")]
unsafe extern "system" {
    fn ShellExecuteExW(p_exec_info: *mut ShellExecuteInfoW) -> i32;
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn WaitForSingleObject(h_handle: *mut std::ffi::c_void, dw_milliseconds: u32) -> u32;
    fn GetExitCodeProcess(h_process: *mut std::ffi::c_void, lp_exit_code: *mut u32) -> i32;
    fn CloseHandle(h_object: *mut std::ffi::c_void) -> i32;
    fn GetLastError() -> u32;
}

/// 探测写入 `dst_dir`（或其最近已存在祖先目录）是否需要管理员权限。
#[cfg(windows)]
fn dir_needs_elevation(dst_dir: &std::path::Path) -> bool {
    let mut probe_dir = dst_dir;
    while !probe_dir.is_dir() {
        match probe_dir.parent() {
            Some(p) => probe_dir = p,
            None => return false,
        }
    }
    let probe_path = probe_dir.join(format!(".aria-perm-probe-{}.tmp", std::process::id()));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe_path)
    {
        Ok(f) => {
            drop(f);
            let _ = std::fs::remove_file(&probe_path);
            false
        }
        Err(e) => {
            e.kind() == std::io::ErrorKind::PermissionDenied || e.raw_os_error() == Some(5)
        }
    }
}

/// 通过 `ShellExecuteExW("runas")` 请求 UAC 临时管理员权限完成导入。
#[cfg(windows)]
fn run_elevated_install(
    src_exe: &std::path::Path,
    we_dir: &std::path::Path,
    src_pkg: &std::path::Path,
) -> Result<(), String> {
    const SEE_MASK_NOCLOSEPROCESS: u32 = 0x0000_0040;
    const SW_HIDE: i32 = 0;
    const ERROR_CANCELLED: u32 = 1223;
    const WAIT_OBJECT_0: u32 = 0;

    let verb = to_wide_null("runas");
    let file = to_wide_null(&src_exe.to_string_lossy());
    let params_str = format!(
        "--install-we --elevated --we-dir {} --we-pkg {}",
        quote_win_arg(&we_dir.to_string_lossy()),
        quote_win_arg(&src_pkg.to_string_lossy())
    );
    let params = to_wide_null(&params_str);

    // ShellExecuteExW("runas") 在独立后台线程调用，必须显式初始化 STA COM。
    struct ComGuard(bool);
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe {
                    windows::Win32::System::Com::CoUninitialize();
                }
            }
        }
    }
    let com_hr = unsafe {
        windows::Win32::System::Com::CoInitializeEx(
            None,
            windows::Win32::System::Com::COINIT_APARTMENTTHREADED
                | windows::Win32::System::Com::COINIT_DISABLE_OLE1DDE,
        )
    };
    let _com_guard = ComGuard(com_hr.is_ok());

    let mut info = ShellExecuteInfoW {
        cb_size: std::mem::size_of::<ShellExecuteInfoW>() as u32,
        f_mask: SEE_MASK_NOCLOSEPROCESS,
        hwnd: std::ptr::null_mut(),
        lp_verb: verb.as_ptr(),
        lp_file: file.as_ptr(),
        lp_parameters: params.as_ptr(),
        lp_directory: std::ptr::null(),
        n_show: SW_HIDE,
        h_inst_app: std::ptr::null_mut(),
        lp_id_list: std::ptr::null_mut(),
        lp_class: std::ptr::null(),
        hkey_class: std::ptr::null_mut(),
        dw_hot_key: 0,
        h_icon_or_monitor: std::ptr::null_mut(),
        h_process: std::ptr::null_mut(),
    };

    log::info!("[we-bridge] 目标目录需要管理员权限，正在请求 UAC 临时提权导入...");
    let ok = unsafe { ShellExecuteExW(&mut info) };
    if ok == 0 {
        let err = unsafe { GetLastError() };
        if err == ERROR_CANCELLED {
            return Err("已取消管理员权限请求".into());
        }
        return Err(format!("请求管理员权限失败: err={err}"));
    }

    if info.h_process.is_null() {
        return Ok(());
    }
    let wait_rc = unsafe { WaitForSingleObject(info.h_process, 60_000) };
    let mut exit_code: u32 = 1;
    let got_code = unsafe { GetExitCodeProcess(info.h_process, &mut exit_code) } != 0;
    unsafe {
        let _ = CloseHandle(info.h_process);
    }
    if wait_rc != WAIT_OBJECT_0 {
        return Err(format!("等待提权导入进程超时或失败: wait_rc={wait_rc}"));
    }
    if got_code && exit_code == 0 {
        Ok(())
    } else {
        Err(format!("提权导入失败: exit_code={exit_code}"))
    }
}

/// 只读检查 `dst` 目录内容是否已与 `src` 完全一致（用于避免无必要弹 UAC）。
#[cfg(windows)]
fn dir_is_up_to_date(
    src: &std::path::Path,
    dst: &std::path::Path,
    fallback_icon: Option<&std::path::Path>,
) -> bool {
    if !dst.is_dir() {
        return false;
    }
    let Ok(entries) = std::fs::read_dir(src) else {
        return false;
    };
    for entry in entries.flatten() {
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if from.is_dir() {
            if !dir_is_up_to_date(&from, &to, None) {
                return false;
            }
        } else {
            let Ok(src_bytes) = std::fs::read(&from) else {
                return false;
            };
            let Ok(dst_bytes) = std::fs::read(&to) else {
                return false;
            };
            if src_bytes != dst_bytes {
                return false;
            }
        }
    }
    if let Some(icon) = fallback_icon {
        let preview_dst = dst.join("preview.png");
        if !preview_dst.is_file() && icon.is_file() {
            return false;
        }
    }
    true
}

#[cfg(windows)]
fn sync_file_if_changed(src: &std::path::Path, dst: &std::path::Path) -> Result<bool, String> {
    let src_bytes = std::fs::read(src)
        .map_err(|e| format!("读取 {} 失败: {e}", src.display()))?;
    if let Ok(dst_bytes) = std::fs::read(dst) {
        if dst_bytes == src_bytes {
            return Ok(false);
        }
    }
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("创建目录 {} 失败: {e}", parent.display()))?;
    }
    let tmp_name = format!(
        "{}.aria-tmp",
        dst.file_name().and_then(|n| n.to_str()).unwrap_or("file")
    );
    let tmp = dst.with_file_name(tmp_name);
    std::fs::write(&tmp, &src_bytes)
        .map_err(|e| format!("写入 {} 失败: {e}", tmp.display()))?;
    if let Err(e) = std::fs::rename(&tmp, dst) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("替换 {} 失败: {e}", dst.display()));
    }
    Ok(true)
}

#[cfg(windows)]
fn copy_dir_incremental(src: &std::path::Path, dst: &std::path::Path) -> Result<usize, String> {
    std::fs::create_dir_all(dst).map_err(|e| {
        if e.kind() == std::io::ErrorKind::PermissionDenied || e.raw_os_error() == Some(5) {
            format!("没有写入 {} 的权限，请以管理员身份运行或手动复制 wallpaper-engine 目录", dst.display())
        } else {
            format!("创建目录 {} 失败: {e}", dst.display())
        }
    })?;
    let entries = std::fs::read_dir(src)
        .map_err(|e| format!("读取目录 {} 失败: {e}", src.display()))?;
    let mut updated = 0usize;
    for entry in entries.flatten() {
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if from.is_dir() {
            updated += copy_dir_incremental(&from, &to)?;
        } else if sync_file_if_changed(&from, &to)? {
            updated += 1;
        }
    }
    Ok(updated)
}

/// 自动检测本机 Wallpaper Engine 并幂等导入/更新 Aria 控制信标 Web 壁纸项目。
/// 若需要更新且目标目录无写权限，会按需请求 UAC 临时管理员权限完成写入。
#[cfg(windows)]
pub fn install_we_wallpaper() -> Result<std::path::PathBuf, String> {
    install_we_wallpaper_with(None, None, false)
}

/// 带显式目录与提权标志的导入入口（供 `--install-we --elevated --we-dir --we-pkg` 复用）。
#[cfg(windows)]
pub fn install_we_wallpaper_with(
    we_dir_override: Option<std::path::PathBuf>,
    pkg_dir_override: Option<std::path::PathBuf>,
    elevated: bool,
) -> Result<std::path::PathBuf, String> {
    let we_dir = match we_dir_override {
        Some(dir) if dir.is_dir() => dir,
        Some(dir) => {
            return Err(format!("指定的 Wallpaper Engine 目录不存在: {}", dir.display()));
        }
        None => detect_we_dir().ok_or_else(|| {
            "未检测到本机 Wallpaper Engine 安装目录（可设置环境变量 ARIA_WE_DIR）".to_string()
        })?,
    };
    let src = match pkg_dir_override {
        Some(dir) if is_we_package_dir(&dir) => dir,
        Some(dir) => {
            return Err(format!("指定的壁纸源目录无效: {}", dir.display()));
        }
        None => we_package_source().ok_or_else(|| {
            "找不到 wallpaper-engine 壁纸源目录（可设置环境变量 ARIA_WE_PACKAGE）".to_string()
        })?,
    };
    let dst = we_dir
        .join("projects")
        .join("myprojects")
        .join(WE_PROJECT_DIR_NAME);
    let fallback_icon = src.parent().map(|root| root.join("icons").join("icon.png"));

    // 只读一致性检查，全部最新则直接返回
    if dir_is_up_to_date(&src, &dst, fallback_icon.as_deref()) {
        log::info!(
            "[we-bridge] Wallpaper Engine 控制壁纸已是最新: {}",
            dst.display()
        );
        return Ok(dst);
    }

    // 需要更新且目标目录无写权限时，按需请求 UAC 临时提权执行导入。
    if !elevated && dir_needs_elevation(&dst) {
        let src_exe = std::env::current_exe().map_err(|e| format!("获取当前 exe 路径失败: {e}"))?;
        run_elevated_install(&src_exe, &we_dir, &src)?;
        log::info!(
            "[we-bridge] Wallpaper Engine 控制壁纸已通过管理员权限导入: {}",
            dst.display()
        );
        return Ok(dst);
    }

    let updated = copy_dir_incremental(&src, &dst)?;
    let preview_dst = dst.join("preview.png");
    if !preview_dst.is_file() {
        if let Some(icon) = fallback_icon.filter(|p| p.is_file()) {
            let _ = sync_file_if_changed(&icon, &preview_dst);
        }
    }
    log::info!(
        "[we-bridge] Wallpaper Engine 控制壁纸就绪: {} (本次更新 {updated} 个文件)",
        dst.display()
    );
    Ok(dst)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn parse_vdf_library_paths_handles_escapes_and_spaces() {
        let vdf = r#"
"libraryfolders"
{
    "0"
    {
        "path"		"C:\\Program Files (x86)\\Steam"
        "label"		""
    }
    "1"
    {
        "path"		"D:\\Games\\Steam Library"
        "apps"
        {
            "431960" "1000"
        }
    }
}
"#;
        let paths = parse_vdf_library_paths(vdf);
        assert_eq!(
            paths,
            vec![
                std::path::PathBuf::from(r"C:\Program Files (x86)\Steam"),
                std::path::PathBuf::from(r"D:\Games\Steam Library"),
            ]
        );
    }

    #[test]
    fn sha1_fips_vectors() {
        let to_hex = |b: [u8; 20]| -> String {
            b.iter().map(|x| format!("{x:02x}")).collect()
        };
        assert_eq!(
            to_hex(sha1(b"")),
            "da39a3ee5e6b4b0d3255bfef95601890afd80709"
        );
        assert_eq!(
            to_hex(sha1(b"abc")),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            ws_accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn parse_ws_key_case_insensitive_and_allows_null_origin() {
        let req = "GET / HTTP/1.1\r\n\
                   Host: 127.0.0.1:19720\r\n\
                   Origin: null\r\n\
                   Upgrade: websocket\r\n\
                   sec-websocket-key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n";
        assert_eq!(parse_ws_key(req).as_deref(), Some("dGhlIHNhbXBsZSBub25jZQ=="));
    }

    #[test]
    fn ws_frame_encode_and_masked_read_roundtrip() {
        let msg = b"hello aria bridge";
        let encoded = ws_encode_frame(0x1, msg);
        assert_eq!(encoded[0], 0x81);
        assert_eq!(encoded[1], msg.len() as u8);
        assert_eq!(&encoded[2..], msg);

        let payload = vec![0x5Au8; 300];
        let mask = [0x12u8, 0x34, 0x56, 0x78];
        let mut wire = Vec::new();
        wire.push(0x82);
        wire.push(0x80 | 126);
        wire.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        wire.extend_from_slice(&mask);
        for (i, &b) in payload.iter().enumerate() {
            wire.push(b ^ mask[i & 3]);
        }
        let mut cur = Cursor::new(wire);
        let (op, out) = ws_read_frame(&mut cur).unwrap().unwrap();
        assert_eq!(op, 0x2);
        assert_eq!(out, payload);
    }

    fn dummy_writer() -> Arc<Mutex<TcpStream>> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).unwrap();
        let _server = listener.accept().unwrap();
        Arc::new(Mutex::new(client))
    }

    #[test]
    fn bridge_state_goodbye_and_drop_grace_periods() {
        let mut st = BridgeState::new();
        let t0 = Instant::now();

        // 1. 连接后立即激活
        st.on_client_connected(1, dummy_writer(), t0);
        assert!(st.snapshot().active);
        assert!(!st.snapshot().paused);

        // 2. 收到 goodbye 后断开：150ms 快停
        st.clients.get_mut(&1).unwrap().saw_goodbye = true;
        st.on_client_disconnected(1, t0);
        st.tick(t0 + Duration::from_millis(149));
        assert!(st.snapshot().active, "150ms 内应仍在宽限期");
        st.tick(t0 + Duration::from_millis(150));
        assert!(!st.snapshot().active, "goodbye 后满 150ms 应停用");

        // 3. 无 goodbye 意外断开：600ms 防抖
        let t1 = t0 + Duration::from_secs(1);
        st.on_client_connected(2, dummy_writer(), t1);
        assert!(st.snapshot().active);
        st.on_client_disconnected(2, t1);
        st.tick(t1 + Duration::from_millis(500));
        assert!(st.snapshot().active, "意外断开 500ms 应仍在宽限期");
        // 宽限期内重连则无缝取消停用
        st.on_client_connected(3, dummy_writer(), t1 + Duration::from_millis(550));
        st.tick(t1 + Duration::from_millis(1000));
        assert!(st.snapshot().active, "重连后不得停用");

        // 再次无 goodbye 断开直至到期
        let t2 = t1 + Duration::from_secs(2);
        st.on_client_disconnected(3, t2);
        st.tick(t2 + Duration::from_millis(600));
        assert!(!st.snapshot().active, "意外断开满 600ms 应停用");
    }

    #[test]
    fn bridge_state_elects_single_audio_leader_and_fails_over() {
        let mut st = BridgeState::new();
        st.audio_port = 45678;
        let t0 = Instant::now();

        st.on_client_connected(1, dummy_writer(), t0);
        st.on_client_connected(2, dummy_writer(), t0);
        assert_eq!(st.audio_leader_id, Some(1));

        let updates = st.collect_state_updates();
        assert_eq!(updates.len(), 2);
        let v1: serde_json::Value = serde_json::from_str(&updates[0].1).unwrap();
        let v2: serde_json::Value = serde_json::from_str(&updates[1].1).unwrap();
        assert_eq!(v1["audioPort"], 45678);
        assert_eq!(v2["audioPort"], 0);

        // Leader 1 暂停 -> 立刻切换到 2
        st.clients.get_mut(&1).unwrap().paused = true;
        st.recompute(t0);
        assert_eq!(st.audio_leader_id, Some(2));
        assert!(!st.snapshot().paused);

        let updates2 = st.collect_state_updates();
        assert_eq!(updates2.len(), 2);
        let v1b: serde_json::Value = serde_json::from_str(&updates2[0].1).unwrap();
        let v2b: serde_json::Value = serde_json::from_str(&updates2[1].1).unwrap();
        assert_eq!(v1b["audioPort"], 0);
        assert_eq!(v2b["audioPort"], 45678);

        // 两个都暂停 -> 全局 paused，无 leader
        st.clients.get_mut(&2).unwrap().paused = true;
        st.recompute(t0);
        assert_eq!(st.audio_leader_id, None);
        assert!(st.snapshot().paused);
    }

    #[test]
    #[cfg(all(windows, target_pointer_width = "64"))]
    fn shell_execute_info_size_matches_win64_abi() {
        assert_eq!(std::mem::size_of::<ShellExecuteInfoW>(), 112);
    }

    #[test]
    #[cfg(windows)]
    fn quote_win_arg_handles_spaces_and_trailing_backslash() {
        assert_eq!(quote_win_arg(r"D:\Steam\WE"), r"D:\Steam\WE");
        assert_eq!(
            quote_win_arg(r"C:\Program Files (x86)\Steam\wallpaper_engine\"),
            r#""C:\Program Files (x86)\Steam\wallpaper_engine\\""#
        );
        assert_eq!(quote_win_arg(r#"a "b" c\"#), r#""a \"b\" c\\""#);
    }
}
