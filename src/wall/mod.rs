//! `--wallpaper` 子进程:壁纸渲染端(osu! autoplay 游玩画面)。
//!
//! stdin 按行读 [`Command`],把 osu-replay-render 的完整场景(自动游玩
//! 光标 + 判定动画 + HUD + storyboard + 背景,全部 wgpu)渲到附加在桌面
//! WorkerW 上的 winit 窗口;stdout 按行回 [`Event`],日志走 stderr。
//!
//! 画面比例:场景内部保留目标显示器原始宽高比(不强制 16:9,长边封顶 2560,
//! 可用 `ARIA_SCENE_MAX` 覆盖),`SurfaceRenderer` 的 blit 自动适配任意桌面比例
//! (2K 16:9 屏正好 1:1 铺满)。音频(rodio)的播放位置是主时钟,
//! 暂停/seek/倍速画面与声音天然同步;stdin EOF 即退出信号。

use crate::audio::AudioOut;
use crate::ipc::{Command, Event, PpGame, VFile};
use crate::loader::{Library, LoadedWall};
// 平台层:Windows → `aria::win`(WorkerW 挂接);Linux → `aria::wayland`
// (显示器枚举 + 共享内存/KDE 相关)。两者都由 `main.rs` 以 `win` 名字
// 重导出,`wall` 子进程也走同一个入口。
use crate::win;
use osu_replay_render::draw::{Atlas, DrawList};
use osu_replay_render::scene::{Assets, SceneState};
use osu_replay_render::storyboard::{self, Assets as SbAssets, ParsedStoryboard, StoryboardLayer};
use osu_replay_render::surface::SurfaceRenderer;
use osu_replay_render::{build_atlas_with_fonts, game, skin, CLEAR, FontOverrides, Fonts, StoryboardSlots};
use std::collections::HashMap;
use std::io::{BufRead, BufWriter, Write};
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use winit::application::ApplicationHandler;
use winit::dpi::PhysicalSize;
use winit::event::{ElementState, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, NamedKey};
#[cfg(windows)]
use winit::platform::windows::WindowAttributesExtWindows;
use winit::window::{Fullscreen, Window, WindowAttributes};

/// 壁纸窗口被外部销毁后,重挂桌面的等待间隔(给 explorer 重启留时间)。
const REATTACH_DELAY: Duration = Duration::from_secs(3);
/// 纯净模式/渲染暂停(无窗口)下的播放推进周期:~60Hz 足够音效对齐与人眼进度条。
const PURE_TICK: Duration = Duration::from_millis(15);
/// 自动暂停迟滞:桌面连续被遮挡多久才暂停渲染(防全屏切换瞬态抖动)。
#[cfg(windows)]
const COVER_HOLD: Duration = Duration::from_millis(1000);
/// 桌面重新可见多久才恢复渲染(重建会话有成本,避免闪烁)。
#[cfg(windows)]
const UNCOVER_HOLD: Duration = Duration::from_millis(500);
/// 场景内部分辨率长边封顶(4K 桌面降载;2K 屏原生)。
/// 可用 `ARIA_SCENE_MAX` 覆盖(弱 GPU / 想换更高帧率时的诊断与降载开关)。
const SCENE_MAX_LONG: u32 = 2560;

fn scene_max_long() -> u32 {
    std::env::var("ARIA_SCENE_MAX")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|v| *v >= 640)
        .unwrap_or(SCENE_MAX_LONG)
}

#[derive(Clone, Copy)]
struct HudOptions {
    visible: bool,
    pp_display: bool,
    bpm_display: bool,
    judgement_counter: bool,
    song_progress: bool,
    strain_graph: bool,
    break_overlay: bool,
    key_flow: bool,
}

impl HudOptions {
    fn apply_to(self, scene: &mut SceneState) {
        scene.hud.visible = self.visible;
        scene.hud.pp_display = self.pp_display;
        scene.hud.bpm_display = self.bpm_display;
        scene.hud.judgement_counter = self.judgement_counter;
        scene.hud.song_progress = self.song_progress;
        scene.hud.strain_graph = self.strain_graph;
        scene.hud.key_flow = self.key_flow;
        scene.hud.ur_bar = false; // autoplay 无 UR/热图意义,恒关
        scene.hud.offset_heatmap = false;
        scene.break_overlay = self.break_overlay;
    }
}

const DUPLICATE_BLIT_SHADER: &str = r#"
struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vi: u32) -> VsOut {
    var quad = array<vec2<f32>, 6>(
        vec2<f32>(-1.0, -1.0), vec2<f32>(1.0, -1.0), vec2<f32>(1.0, 1.0),
        vec2<f32>(-1.0, -1.0), vec2<f32>(1.0, 1.0), vec2<f32>(-1.0, 1.0),
    );
    var out: VsOut;
    let p = quad[vi];
    out.pos = vec4<f32>(p, 0.0, 1.0);
    out.uv = vec2<f32>(p.x * 0.5 + 0.5, 0.5 - p.y * 0.5);
    return out;
}

@group(0) @binding(0) var tex: texture_2d<f32>;
@group(0) @binding(1) var samp: sampler;

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    return textureSampleLevel(tex, samp, in.uv, 0.0);
}
"#;

/// 计算单个显示器区域 `(px, py, mw, mh)` 内按 `src_aspect` 等比居中(letterbox)
/// 后的视口 `(vx, vy, vw, vh)`,并钳位在交换链 `[0..surf_w, 0..surf_h]` 内
/// (wgpu `set_viewport` 越界会直接 panic)。
fn letterbox_viewport(
    mon: (i32, i32, u32, u32),
    src_aspect: f32,
    surf_w: u32,
    surf_h: u32,
) -> Option<(f32, f32, f32, f32)> {
    let (px, py, mw, mh) = mon;
    if mw == 0 || mh == 0 || surf_w == 0 || surf_h == 0 || src_aspect <= 0.0 {
        return None;
    }
    let mw_f = mw as f32;
    let mh_f = mh as f32;
    let dst_aspect = mw_f / mh_f;
    let (vw, vh) = if src_aspect > dst_aspect {
        (mw_f, mw_f / src_aspect)
    } else {
        (mh_f * src_aspect, mh_f)
    };
    let vx = px as f32 + (mw_f - vw) * 0.5;
    let vy = py as f32 + (mh_f - vh) * 0.5;
    let sw = surf_w as f32;
    let sh = surf_h as f32;
    let x0 = vx.clamp(0.0, sw);
    let y0 = vy.clamp(0.0, sh);
    let x1 = (vx + vw).clamp(0.0, sw);
    let y1 = (vy + vh).clamp(0.0, sh);
    let cw = x1 - x0;
    let ch = y1 - y0;
    (cw >= 1.0 && ch >= 1.0).then_some((x0, y0, cw, ch))
}

/// 多屏拷贝渲染器:每帧仅渲染一次场景(保留最大屏原宽高比,长边封顶 2560,含故事板/视频),再在同一个
/// 虚拟桌面交换链的 RenderPass 里按每个显示器的客户区矩形独立 letterbox blit。
/// 单 HWND + 单 SwapChain,避免多 SwapChain VSync 双重阻塞和 z 序竞争。
struct DuplicateSurfaceRenderer {
    renderer: osu_replay_render::render::Renderer,
    _instance: wgpu::Instance,
    surface: Option<wgpu::Surface<'static>>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    blit_pipeline: wgpu::RenderPipeline,
    blit_bind: wgpu::BindGroup,
    surface_format: wgpu::TextureFormat,
    alpha_mode: wgpu::CompositeAlphaMode,
    surface_size: (u32, u32),
    scene_size: (u32, u32),
    monitors: Vec<(i32, i32, u32, u32)>,
    inflight: Option<wgpu::SubmissionIndex>,
}

impl DuplicateSurfaceRenderer {
    fn new(
        width: u32,
        height: u32,
        atlas: &Atlas,
        raw_display: raw_window_handle::RawDisplayHandle,
        raw_window: raw_window_handle::RawWindowHandle,
        monitors: Vec<(i32, i32, u32, u32)>,
    ) -> Result<Self, String> {
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
        descriptor.backends = wgpu::Backends::from_env().unwrap_or(wgpu::Backends::all());
        let instance = wgpu::Instance::new(descriptor);
        let surface = unsafe {
            instance.create_surface_unsafe(wgpu::SurfaceTargetUnsafe::RawHandle {
                raw_display_handle: Some(raw_display),
                raw_window_handle: raw_window,
            })
        }
        .map_err(|e| format!("create duplicate surface: {e:?}"))?;
        let adapter = osu_replay_render::render::block_on(instance.request_adapter(
            &wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                compatible_surface: Some(&surface),
                force_fallback_adapter: false,
                apply_limit_buckets: false,
            },
        ))
        .map_err(|e| format!("没有支持该窗口的 GPU 适配器({e})"))?;

        let renderer = osu_replay_render::render::Renderer::from_adapter_with_readback(
            adapter, width, height, atlas, false,
        );
        let device = renderer.device().clone();
        let queue = renderer.queue().clone();
        let caps = surface.get_capabilities(renderer.adapter());
        let surface_format = if caps.formats.iter().any(|f| *f == wgpu::TextureFormat::Bgra8Unorm) {
            wgpu::TextureFormat::Bgra8Unorm
        } else if let Some(f) = caps.formats.iter().find(|f| !f.has_srgb_suffix()) {
            *f
        } else {
            caps.formats
                .first()
                .copied()
                .unwrap_or(wgpu::TextureFormat::Bgra8Unorm)
        };
        let alpha_mode = caps
            .alpha_modes
            .iter()
            .copied()
            .find(|m| *m == wgpu::CompositeAlphaMode::Opaque)
            .or_else(|| caps.alpha_modes.first().copied())
            .unwrap_or(wgpu::CompositeAlphaMode::Inherit);

        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("duplicate blit shader"),
            source: wgpu::ShaderSource::Wgsl(DUPLICATE_BLIT_SHADER.into()),
        });
        let tex_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("duplicate blit tex layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("duplicate blit layout"),
            bind_group_layouts: &[Some(&tex_layout)],
            immediate_size: 0,
        });
        let blit_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("duplicate blit pipeline"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: surface_format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
        let target_view = renderer.target_view();
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("duplicate blit sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });
        let blit_bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("duplicate blit bind"),
            layout: &tex_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&target_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&sampler),
                },
            ],
        });

        Ok(Self {
            renderer,
            _instance: instance,
            surface: Some(surface),
            device,
            queue,
            blit_pipeline,
            blit_bind,
            surface_format,
            alpha_mode,
            surface_size: (0, 0),
            scene_size: (width, height),
            monitors,
            inflight: None,
        })
    }

    fn scene_size(&self) -> (u32, u32) {
        self.scene_size
    }

    fn detach_surface(&mut self) {
        if let Some(index) = self.inflight.take() {
            let _ = self.device.poll(wgpu::PollType::Wait {
                submission_index: Some(index),
                timeout: None,
            });
        }
        self.surface = None;
        self.surface_size = (0, 0);
    }

    fn set_atlas(&mut self, atlas: &Atlas) {
        self.renderer.set_atlas(atlas);
    }

    fn set_viewports(&mut self, monitors: Vec<(i32, i32, u32, u32)>) {
        self.monitors = monitors;
    }

    fn viewports(&self) -> &[(i32, i32, u32, u32)] {
        &self.monitors
    }

    fn resize(&mut self, width: u32, height: u32) {
        let max_dim = self.device.limits().max_texture_dimension_2d.max(1);
        let width = width.min(max_dim);
        let height = height.min(max_dim);
        if self.surface_size == (width, height) {
            return;
        }
        self.surface_size = (width, height);
        if width == 0 || height == 0 {
            return;
        }
        if let Some(surface) = &self.surface {
            surface.configure(
                &self.device,
                &wgpu::SurfaceConfiguration {
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                    format: self.surface_format,
                    color_space: wgpu::SurfaceColorSpace::Auto,
                    width,
                    height,
                    present_mode: wgpu::PresentMode::Fifo,
                    alpha_mode: self.alpha_mode,
                    view_formats: vec![],
                    desired_maximum_frame_latency: 1,
                },
            );
        }
    }

    fn render(&mut self, list: &DrawList, clear: [f64; 4]) -> bool {
        let (w, h) = self.surface_size;
        if w == 0 || h == 0 {
            return false;
        }
        let Some(surface) = &self.surface else {
            return false;
        };
        let frame = match surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(frame) => frame,
            wgpu::CurrentSurfaceTexture::Suboptimal(frame) => {
                drop(frame);
                self.surface_size = (0, 0);
                self.resize(w, h);
                return false;
            }
            wgpu::CurrentSurfaceTexture::Lost | wgpu::CurrentSurfaceTexture::Outdated => {
                self.surface_size = (0, 0);
                self.resize(w, h);
                return false;
            }
            wgpu::CurrentSurfaceTexture::Timeout
            | wgpu::CurrentSurfaceTexture::Occluded
            | wgpu::CurrentSurfaceTexture::Validation => return false,
        };
        if let Some(index) = self.inflight.take() {
            let _ = self.device.poll(wgpu::PollType::Wait {
                submission_index: Some(index),
                timeout: None,
            });
        }
        let view = frame.texture.create_view(&Default::default());
        let mut encoder = self.renderer.encode_scene(list, clear);
        let src_aspect = self.scene_size.0 as f32 / self.scene_size.1.max(1) as f32;
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("duplicate blit pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: clear[0],
                            g: clear[1],
                            b: clear[2],
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.blit_pipeline);
            pass.set_bind_group(0, &self.blit_bind, &[]);
            if self.monitors.is_empty() {
                if let Some((vx, vy, vw, vh)) = letterbox_viewport((0, 0, w, h), src_aspect, w, h) {
                    pass.set_viewport(vx, vy, vw, vh, 0.0, 1.0);
                    pass.draw(0..6, 0..1);
                }
            } else {
                for &mon in &self.monitors {
                    if let Some((vx, vy, vw, vh)) = letterbox_viewport(mon, src_aspect, w, h) {
                        pass.set_viewport(vx, vy, vw, vh, 0.0, 1.0);
                        pass.draw(0..6, 0..1);
                    }
                }
            }
        }
        self.inflight = self.queue.submit(Some(encoder.finish()));
        self.queue.present(frame);
        true
    }
}

/// 渲染输出端。
///
/// - `Window`:wgpu surface 直接呈现到窗口(单屏 / 跨屏 / 调试窗口);
/// - `Duplicate`:单次场景渲染 → 多显示器同时各自 letterbox 输出(拷贝模式);
/// - `Shm`:Linux KDE 壁纸插件模式 —— 场景离屏渲染,帧写进共享内存,
///   由 plasmashell 桌面 containment 里的 QML 控件显示(图标在它上面,
///   不会被盖住);
/// - `Stream`:本地 WebSocket 中继推流模式 —— 场景离屏渲染并转 NV12/BGRA8,
///   供 Wallpaper Engine Web 壁纸消费(不建桌面窗口,零 Z 序冲突)。
enum Sink {
    Window(SurfaceRenderer),
    Duplicate(DuplicateSurfaceRenderer),
    #[cfg(target_os = "linux")]
    Shm(crate::kde::ShmSink),
}

impl Sink {
    fn new(
        target: Target,
        width: u32,
        height: u32,
        atlas: &Atlas,
    ) -> Result<Sink, String> {
        match target {
            Target::Window { raw_display, raw_window } => {
                SurfaceRenderer::new(width, height, atlas, raw_display, raw_window)
                    .map(Sink::Window)
                    .map_err(|e| format!("初始化渲染失败: {e}"))
            }
            Target::Duplicate { raw_display, raw_window, monitors } => {
                DuplicateSurfaceRenderer::new(
                    width,
                    height,
                    atlas,
                    raw_display,
                    raw_window,
                    monitors,
                )
                .map(Sink::Duplicate)
                .map_err(|e| format!("初始化多屏拷贝渲染失败: {e}"))
            }
            #[cfg(target_os = "linux")]
            Target::Shm => crate::kde::ShmSink::new(width, height, atlas).map(Sink::Shm),
        }
    }

    fn matches_target(&self, target: &Target) -> bool {
        match (self, target) {
            (Sink::Window(_), Target::Window { .. }) => true,
            (Sink::Duplicate(_), Target::Duplicate { .. }) => true,
            #[cfg(target_os = "linux")]
            (Sink::Shm(_), Target::Shm) => true,
            _ => false,
        }
    }

    fn set_viewports(&mut self, monitors: Vec<(i32, i32, u32, u32)>) {
        if let Sink::Duplicate(s) = self {
            s.set_viewports(monitors);
        }
    }

    fn viewports(&self) -> Option<&[(i32, i32, u32, u32)]> {
        match self {
            Sink::Duplicate(s) => Some(s.viewports()),
            _ => None,
        }
    }

    fn scene_size(&self) -> (u32, u32) {
        match self {
            Sink::Window(s) => s.scene_size(),
            Sink::Duplicate(s) => s.scene_size(),
            #[cfg(target_os = "linux")]
            Sink::Shm(s) => s.scene_size(),
        }
    }

    fn detach_surface(&mut self) {
        match self {
            Sink::Window(s) => s.detach_surface(),
            Sink::Duplicate(s) => s.detach_surface(),
            #[cfg(target_os = "linux")]
            Sink::Shm(_) => {}
        }
    }

    fn set_atlas(&mut self, atlas: &Atlas) {
        match self {
            Sink::Window(s) => s.set_atlas(atlas),
            Sink::Duplicate(s) => s.set_atlas(atlas),
            #[cfg(target_os = "linux")]
            Sink::Shm(s) => s.set_atlas(atlas),
        }
    }

    fn resize(&mut self, width: u32, height: u32) {
        match self {
            Sink::Window(s) => s.resize(width, height),
            Sink::Duplicate(s) => s.resize(width, height),
            #[cfg(target_os = "linux")]
            Sink::Shm(s) => s.resize(width, height),
        }
    }

    fn device(&self) -> &wgpu::Device {
        match self {
            Sink::Window(s) => s.device(),
            Sink::Duplicate(s) => &s.device,
            #[cfg(target_os = "linux")]
            Sink::Shm(s) => s.device(),
        }
    }

    fn queue(&self) -> &wgpu::Queue {
        match self {
            Sink::Window(s) => s.queue(),
            Sink::Duplicate(s) => &s.queue,
            #[cfg(target_os = "linux")]
            Sink::Shm(s) => s.queue(),
        }
    }

    fn renderer_mut(&mut self) -> &mut osu_replay_render::render::Renderer {
        match self {
            Sink::Window(s) => s.renderer_mut(),
            Sink::Duplicate(s) => &mut s.renderer,
            #[cfg(target_os = "linux")]
            Sink::Shm(s) => s.renderer_mut(),
        }
    }

    fn render(&mut self, list: &DrawList, clear: [f64; 4]) -> bool {
        match self {
            Sink::Window(s) => s.render(list, clear),
            Sink::Duplicate(s) => s.render(list, clear),
            #[cfg(target_os = "linux")]
            Sink::Shm(s) => s.render(list, clear),
        }
    }
}

/// 渲染目标:窗口原始句柄(单屏/跨屏或拷贝多屏)或 KDE 共享内存。
enum Target {
    Window {
        raw_display: raw_window_handle::RawDisplayHandle,
        raw_window: raw_window_handle::RawWindowHandle,
    },
    Duplicate {
        raw_display: raw_window_handle::RawDisplayHandle,
        raw_window: raw_window_handle::RawWindowHandle,
        monitors: Vec<(i32, i32, u32, u32)>,
    },
    #[cfg(target_os = "linux")]
    Shm,
}

/// 跨平台输出形态(Window / KdeShm)。
#[derive(Clone, Copy, PartialEq, Eq)]
enum OutputMode {
    Window,
    #[cfg(target_os = "linux")]
    KdeShm,
}

impl OutputMode {
    fn from_env() -> OutputMode {
        #[cfg(target_os = "linux")]
        {
            let mode = std::env::var("ARIA_OUTPUT")
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            if mode == "kde" {
                return OutputMode::KdeShm;
            }
        }
        OutputMode::Window
    }
}

/// 渲染模式(设置 render_mode 的运行期形态)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RenderMode {
    /// 始终渲染。
    Always,
    /// 全屏遮挡时不渲染画面(音乐照播,会话拆除省电)。
    AutoPause,
    /// 全屏遮挡时暂停播放(壁纸会话保留,画面冻结在最后一帧)。
    FsPause,
    /// 全屏遮挡时暂停播放并拆除渲染会话(释放内存;恢复时重建续播)。
    FsSleep,
    /// 播放器模式:恒不渲染,只播音乐 + 音效。
    Off,
}

impl RenderMode {
    fn parse(s: &str) -> RenderMode {
        match s {
            "always" => RenderMode::Always,
            "fs_pause" => RenderMode::FsPause,
            "fs_sleep" => RenderMode::FsSleep,
            "off" => RenderMode::Off,
            _ => RenderMode::AutoPause,
        }
    }
    /// 播放器模式(恒不渲染)。
    fn pure(self) -> bool {
        self == RenderMode::Off
    }
    /// 遮挡时是否拆除渲染会话。
    fn drops_render_on_cover(self) -> bool {
        matches!(self, RenderMode::AutoPause | RenderMode::FsSleep)
    }
    /// 遮挡时是否暂停播放(音乐 + 音效一起停)。
    fn pauses_playback_on_cover(self) -> bool {
        matches!(self, RenderMode::FsPause | RenderMode::FsSleep)
    }
}

/// 路径取文件名(日志用)。
fn basename_of(p: &str) -> &str {
    p.rsplit(['\\', '/']).next().unwrap_or(p)
}

/// 解析 `--preview[=WxH]` 调试参数(也接受 `--preview WxH` 两段式):
/// 开启后不挂桌面 WorkerW 层,改为常规带边框、可自由调整大小的预览
/// 窗口,初始尺寸 WxH(默认 1280×720)。返回 None = 正常壁纸模式。
fn parse_preview_args() -> Option<(u32, u32)> {
    let args: Vec<String> = std::env::args().collect();
    parse_preview_from(&args)
}

/// [`parse_preview_args`] 的纯函数形态(测试用)。
fn parse_preview_from(args: &[String]) -> Option<(u32, u32)> {
    let mut size = (1280u32, 720u32);
    let parse_size = |s: &str| -> Option<(u32, u32)> {
        let lower = s.to_lowercase();
        let (w, h) = lower.split_once('x')?;
        Some((w.parse().ok()?, h.parse().ok()?))
    };
    let mut on = false;
    for (i, a) in args.iter().enumerate() {
        if a == "--preview" {
            on = true;
            if let Some(next) = args.get(i + 1) {
                if !next.starts_with('-') {
                    if let Some(s) = parse_size(next) {
                        size = s;
                    }
                }
            }
        } else if let Some(v) = a.strip_prefix("--preview=") {
            on = true;
            if let Some(s) = parse_size(v) {
                size = s;
            }
        }
    }
    on.then_some(size)
}

pub fn main() -> i32 {
    run_wall(OutputMode::from_env())
}

fn run_wall(output_mode: OutputMode) -> i32 {
    // 探测程序能铺满桌面的前提:物理像素,以及 DX12。父进程 spawn 时会设
    // WGPU_BACKEND;直接 --wallpaper 启动时这里补上,避免落到 Vulkan。
    win::enable_per_monitor_dpi();
    #[cfg(windows)]
    if std::env::var_os("WGPU_BACKEND").is_none() {
        unsafe { std::env::set_var("WGPU_BACKEND", "dx12") };
    }

    let _ = crate::logging::init();
    let preview = parse_preview_args();
    if let Some((w, h)) = preview {
        log::info!("调试预览模式: {}×{} 可调窗口(不挂桌面层)", w, h);
    }
    log::info!("壁纸渲染子进程启动 (pid {})", std::process::id());

    let event_loop = match EventLoop::<UserEvent>::with_user_event().build() {
        Ok(l) => l,
        Err(e) => {
            eprintln!("创建事件循环失败: {e}");
            return 1;
        }
    };
    let proxy = event_loop.create_proxy();
    let cmd_inbox = Arc::new(Mutex::new(Vec::<Command>::new()));
    let cancel_gen = Arc::new(AtomicU64::new(0));

    // 清理上次会话残留的预处理临时文件(崩溃/断电未及删除的)
    if let Ok(rd) = std::fs::read_dir(std::env::temp_dir()) {
        for e in rd.flatten() {
            let name = e.file_name();
            if name.to_string_lossy().starts_with("aria-bgm-") {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }

    let out = Arc::new(Out::stdout());
    spawn_stdin_reader(proxy.clone(), cmd_inbox.clone(), cancel_gen.clone());

    // 启动设备:宿主经 ARIA_AUDIO_DEVICE 传入用户设置。首次开流也走
    // 异步构建(渲染线程零 WASAPI 阻塞):结果经 UserEvent::AudioBuilt
    // 回投事件循环后接管播放。WE 联动模式下不打开本机声卡。
    let audio_device = std::env::var("ARIA_AUDIO_DEVICE")
        .ok()
        .filter(|s| !s.is_empty());
    let mut app = WallApp::new(out, proxy, audio_device, preview, output_mode, cmd_inbox, cancel_gen);
    if !app.we_enabled {
        app.rebuild_audio();
    }
    // 设备热拔插事件(kira → wasapi-rs → WASAPI):插回/默认切换即时
    // 响应;订阅失败时内部的轮询探测兜底仍在
    {
        let proxy = app.proxy.clone();
        crate::audio::spawn_device_watcher(move |evs| {
            let _ = proxy.send_event(UserEvent::AudioDevices(evs.to_vec()));
        });
    }
    match event_loop.run_app(&mut app) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("事件循环失败: {e}");
            1
        }
    }
}

/// JSON 事件输出通道（写 stdout）。
struct Out(Mutex<Option<BufWriter<Box<dyn Write + Send>>>>);

impl Out {
    fn stdout() -> Self {
        Self(Mutex::new(Some(BufWriter::new(Box::new(std::io::stdout())))))
    }

    fn send(&self, ev: &Event) {
        if let Ok(mut guard) = self.0.lock() {
            let Some(w) = guard.as_mut() else { return };
            if let Ok(s) = serde_json::to_string(ev) {
                if writeln!(w, "{s}").is_err() || w.flush().is_err() {
                    *guard = None;
                }
            }
        }
    }
}

/// 后台线程:读 stdin 命令行 → 转发进事件循环;EOF 时请求退出。
/// 整曲 SoundTouch tempo 预处理:解码(kira/symphonia 全格式)→ 变速
/// 不变调 → 16bit PCM WAV 临时文件。一首 4 分钟歌 ≈ 1–2 秒。
fn render_tempo_wav(src: &Path, dst: &Path, speed: f64) -> Result<(), String> {
    let data = crate::audio::decode_static_sound_file(src)
        .map_err(|e| format!("解码失败: {e:?}"))?;
    let mut interleaved = Vec::with_capacity(data.frames.len() * 2);
    for f in data.frames.iter() {
        interleaved.push(f.left);
        interleaved.push(f.right);
    }
    let stretched = crate::soundtouch::stretch_tempo(&interleaved, data.sample_rate, speed);
    write_wav_pcm16(dst, &stretched, data.sample_rate).map_err(|e| format!("写 WAV 失败: {e}"))
}

/// 极简 WAV 写出(16bit PCM 立体声,44 字节头)——避免为写侧引入编码库。
fn write_wav_pcm16(path: &Path, samples: &[f32], sample_rate: u32) -> std::io::Result<()> {
    use std::io::Write;
    let frames = samples.len() / 2;
    let data_len = (frames * 4) as u32;
    let mut f = std::io::BufWriter::new(std::fs::File::create(path)?);
    f.write_all(b"RIFF")?;
    f.write_all(&(36 + data_len).to_le_bytes())?;
    f.write_all(b"WAVEfmt ")?;
    f.write_all(&16u32.to_le_bytes())?; // fmt 块长
    f.write_all(&1u16.to_le_bytes())?; // PCM
    f.write_all(&2u16.to_le_bytes())?; // 立体声
    f.write_all(&sample_rate.to_le_bytes())?;
    f.write_all(&(sample_rate * 4).to_le_bytes())?; // 字节率
    f.write_all(&4u16.to_le_bytes())?; // 块对齐
    f.write_all(&16u16.to_le_bytes())?; // 位深
    f.write_all(b"data")?;
    f.write_all(&data_len.to_le_bytes())?;
    let mut bytes = Vec::with_capacity(data_len as usize);
    for s in samples {
        bytes.extend_from_slice(&((s.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes());
    }
    f.write_all(&bytes)?;
    Ok(())
}

/// 事件循环自定义事件:宿主命令 + 内部异步结果回投。
/// AudioOut 不参与 serde 协议,不能塞进 [`Command`],单独包一层。
enum UserEvent {
    Cmd(Command),
    /// stdin 有命令进了 [`WallApp::cmd_inbox`]。一次唤醒可以排进多条,
    /// 处理时整表取走,连续的 Load 只留最后一首。
    CmdPending,
    /// 后台加载线程完成 CPU/IO/解析/图集准备,回投事件循环做 GPU 收尾并起播。
    LoadPrepared {
        seq: u64,
        generation: u64,
        outcome: Result<Box<PreparedLoad>, String>,
    },
    /// 音频管线异步构建完成(挂到事件循环后接管播放)。
    /// `seq` = 构建序号:超时后重发的构建会作废在途结果。
    AudioBuilt { seq: u64, out: Option<AudioOut> },
    /// 系统音频设备事件(去抖合并,见 audio::spawn_device_watcher)。
    AudioDevices(Vec<crate::audio::AudioDeviceEvent>),
}

/// 渲染会话的纯 CPU 阶段准备结果(可安全跨越线程到事件循环)。
struct RenderCpuPrep {
    sb_parsed: Option<ParsedStoryboard>,
    sb_samples: Vec<(f32, f32, kira::sound::static_sound::StaticSoundData)>,
    atlas: Atlas,
    fonts: Fonts,
    has_bg: bool,
    scene_wh: (u32, u32),
    sb_slot: (u32, u32),
}

enum GpuFinalize {
    Ready(RenderSession),
    Cancelled(Option<Sink>),
}

struct PreparedLoad {
    p: LoadParams,
    source: MapSource,
    game_data: game::GameData,
    resolved_skin: skin::ResolvedSkin,
    audio_path: Option<PathBuf>,
    track_duration_ms: f32,
    effective_start: f32,
    hs_events: Vec<osu_replay_render::hitsound::HitsoundEvent>,
    loop_events: Vec<osu_replay_render::hitsound::LoopSoundEvent>,
    hs_slots: Vec<(osu_replay_render::hitsound::SampleSlot, bool)>,
    hs_sounds: HashMap<(osu_replay_render::hitsound::SampleSlot, bool), kira::sound::static_sound::StaticSoundData>,
    render_cpu: Option<RenderCpuPrep>,
}

fn push_command_line(
    proxy: &EventLoopProxy<UserEvent>,
    inbox: &Arc<Mutex<Vec<Command>>>,
    cancel_gen: &Arc<AtomicU64>,
    line: &str,
) -> bool {
    let line = line.trim();
    if line.is_empty() {
        return true;
    }
    match serde_json::from_str::<Command>(line) {
        Ok(cmd) => {
            let bump = matches!(cmd, Command::Load { .. } | Command::Unload | Command::Quit);
            {
                let mut guard = inbox.lock().unwrap();
                guard.push(cmd);
                if bump {
                    // 读入瞬间立即递增取消代号,正在后台解析/预热的旧 Load 秒停
                    cancel_gen.fetch_add(1, Ordering::SeqCst);
                }
            }
            proxy.send_event(UserEvent::CmdPending).is_ok()
        }
        Err(e) => {
            log::warn!("无法解析命令: {e}");
            true
        }
    }
}

fn spawn_stdin_reader(
    proxy: EventLoopProxy<UserEvent>,
    inbox: Arc<Mutex<Vec<Command>>>,
    cancel_gen: Arc<AtomicU64>,
) {
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            let Ok(line) = line else { break };
            if !push_command_line(&proxy, &inbox, &cancel_gen, &line) {
                return;
            }
        }
        // EOF:父进程退出或关闭了管道
        cancel_gen.fetch_add(1, Ordering::SeqCst);
        let _ = proxy.send_event(UserEvent::Cmd(Command::Quit));
    });
}

/// ---- osu! legacy mod 位(壁纸可选子集;数值 = stable 官方位,
/// 与前端 main.js 的 MOD_BITS 一致。HR=1<<4 / EZ=1<<1 仅由渲染端按位
/// 解释,本文件不单列)----
const MOD_HD: u32 = 1 << 3;
const MOD_DT: u32 = 1 << 6;
const MOD_HT: u32 = 1 << 8;
const MOD_NC: u32 = 1 << 9;
const MOD_FL: u32 = 1 << 10;

/// 曲目速率 mod → 游戏倍速(DT/NC 1.5,HT 0.75,无 1.0)。
fn mods_rate(mods: u32) -> f32 {
    if mods & (MOD_DT | MOD_NC) != 0 {
        1.5
    } else if mods & MOD_HT != 0 {
        0.75
    } else {
        1.0
    }
}

#[derive(Clone)]
struct LoadParams {
    path: String,
    diff: Option<String>,
    speed: f32,
    start: f32,
    start_from_preview: bool,
    loop_playback: bool,
    /// lazer 谱面集虚拟文件表(零拷贝;None = 普通路径流)。
    manifest: Option<Vec<VFile>>,
    /// 皮肤目录(None = 内置 Argon)。
    skin: Option<String>,
    /// 皮肤 combo 颜色强制覆盖谱面 [Colours]。
    force_colours: bool,
    /// HD(Hidden)视觉,加载期生效。
    hidden: bool,
    /// FL(Flashlight)视觉,实时可切。
    flashlight: bool,
    /// osu! legacy mod 位(HD/HR/EZ/DT/HT/NC/FL;见 [`MOD_*`] 常量)。
    mods: u32,
    /// storyboard / 视频层渲染开关(关 = 不解析不渲染)。
    storyboard: bool,
    video: bool,
    /// 谱面自带音效(lazer "Beatmap hitsounds",默认开):谱面集内的
    /// 采样文件按槽位优先于皮肤。加载期生效。
    beatmap_hitsounds: bool,
    /// 超分模式(off / fsr / anime4k):视频帧实时,BG 载入期。
    upscale: String,
    /// Anime4K 质量档(s/m/l/vl/ul)。
    upscale_quality: String,
}

/// 一次加载的谱面来源:普通路径(.osz 解包 / stable 目录)或 lazer 虚拟
/// 文件表(零拷贝)。保留在会话里 —— 渲染暂停后恢复时直接重建,无需
/// 重读任何文件、更不打断音频。
#[derive(Clone)]
enum MapSource {
    Path { map_path: PathBuf },
    Virtual { text: String, files: VirtualFiles },
}

/// 一次构建好的完整渲染会话:storyboard 解析、图集、字体、场景、GPU
/// 资源(含 SurfaceRenderer)。**全部就绪后音频 + 音效 + 画面一起起播**,
/// 不会出现"BGM 先响、音效迟半拍"。
struct RenderSession {
    surf: Sink,
    sb_layer: Option<StoryboardLayer>,
    sb_samples: Vec<(f32, f32, kira::sound::static_sound::StaticSoundData)>,
    atlas: Atlas,
    fonts: Fonts,
    scene: SceneState,
    /// 场景内部分辨率。
    scene_size: (u32, u32),
}


/// lazer 谱面集的虚拟文件表:文件名(小写、`/` 分隔)→ blob 实际路径。
/// 点播时父进程把 realm 解析出的 文件名 → files/ blob 映射直接下发,
/// 渲染端按名解析(.osu / 音频 / 背景 / storyboard 素材 / 视频全程直读
/// blob,不复制)。
#[derive(Clone)]
struct VirtualFiles {
    by_name: HashMap<String, PathBuf>,
}

impl VirtualFiles {
    fn new(files: &[VFile]) -> VirtualFiles {
        let mut by_name = HashMap::with_capacity(files.len());
        for f in files {
            let norm = f.name.trim().trim_matches('"').replace('\\', "/").to_lowercase();
            by_name
                .entry(norm)
                .or_insert_with(|| PathBuf::from(&f.path));
        }
        VirtualFiles { by_name }
    }

    /// 相对文件名 → 实际路径。全名精确匹配(大小写/分隔符归一)优先,
    /// 回退仅文件名匹配(谱面声明带子目录前缀而文件表为平铺名时)。
    fn resolve(&self, name: &str) -> Option<PathBuf> {
        let norm = name.trim().trim_matches('"').replace('\\', "/").to_lowercase();
        if let Some(p) = self.by_name.get(&norm) {
            return Some(p.clone());
        }
        let base = norm.rsplit('/').next()?.to_string();
        self.by_name.get(&base).cloned()
    }

    /// 谱组共享 .osb(文件表内扩展名匹配,文件名稳定序第一个)的内容。
    fn osb_text(&self) -> Option<String> {
        let mut names: Vec<String> =
            self.by_name.keys().filter(|k| k.ends_with(".osb")).cloned().collect();
        names.sort();
        let first = names.first()?;
        std::fs::read_to_string(self.by_name.get(first)?).ok()
    }
}

/// 播放时钟:墙钟积分(平滑、逐帧递增,匹配屏幕刷新率)+ 音频位置锚定
/// (±80ms 限幅校正,消除解码位置的量化抖动)。音频缺位(暂停/播完/
/// 无设备)时自由计时。
///
/// **seek 在途保护**:kira 的 `seek_to` 是异步的,落地前 `position()` 仍报
/// 旧位置 —— 直接锚定会把时钟以 ±80ms/帧 的速度拽回旧位置,倒退 seek
/// 表现为时钟短暂前冲、密集补播打击音效。因此在途(`seek_target` 存在)
/// 时不追陈旧锚点,墙钟自由走;音频位置落到目标附近才硬对齐。
///
/// **阻塞恢复**:事件循环被同步加载阻塞数秒(巨型 storyboard 重建等)
/// 期间音频照播 —— 恢复后墙钟积分会把时间自然补回,与音频误差可能很小,
/// 但播放头停在了阻塞前。两类检测都置 `jumped` 标记:tick 间隔超过
/// `STALL_JUMP`(阻塞必现),或与音频误差超过 `ANCHOR_GATE`;调用方据此
/// 把打击音效播放头跳到当前时刻(期间事件不补播),任何"阻塞→追赶→
/// 密集爆发"的路径都被消除。
#[derive(Clone, Copy)]
struct Clock {
    t: f32,
    playing: bool,
    speed: f32,
    wall_t: f32,
    wall_at: Option<Instant>,
    /// seek 在途的目标位置(ms);音频位置接近它 = 落地,硬对齐并清除。
    seek_target: Option<f32>,
    /// 时钟发生硬跳(seek 落地 / 阻塞恢复对齐);调用方消费后应重置
    /// 打击音效播放头,避免跨段补播。
    jumped: bool,
}

/// 正常锚定门限:误差在其内做 ±80ms 限幅校正;超出视为 seek 在途的
/// 陈旧位置或阻塞后的大偏差,走硬对齐路径。
const ANCHOR_GATE: f32 = 250.0;
/// 墙钟积分的"长阻塞"门限:两个 tick 间隔超过它 = 事件循环被同步加载
/// 阻塞了(storyboard 重建等)。阻塞期间墙钟积分会把时间自然"补"回来,
/// 与音频位置误差依旧很小 —— 但打击音效播放头停在阻塞前,若不标记跳变
/// 会把期间的事件一口气全补播(全屏返回桌面的"爆发"根因)。
const STALL_JUMP: f32 = 500.0;
/// 音频看门狗门限:播放中 BGM 位置冻结超过它 = kira 流管理线程死亡
/// (设备热拔/默认切换恢复路径的 panic 竞态),重建音频管线。kira 自身
/// 的设备跟随轮询是 500ms,正常切换远小于本门限,不会误伤。
const AUDIO_STALL: Duration = Duration::from_secs(2);
/// 位置冻结但仍是 Playing 时,距曲终小于此值视为文件已经播完。
/// kira 在容器帧数大于实际可解码帧时不会把状态打成 Stopped,位置停在
/// 真实结尾。这个窗口里去重建管线只会从结尾再开一次,Ended 永远发不出。
const AUDIO_EOF_SLACK: f32 = 15_000.0;
/// 无输出设备时的重试间隔(插入新设备后 ≤3s 内恢复发声)。
const AUDIO_PROBE: Duration = Duration::from_secs(3);
/// 异步构建音频管线的超时:超时释放单飞锁,允许下一次重试(极少数
/// WASAPI 调用不返回的场景;卡住的构建线程不影响渲染线程)。
const AUDIO_BUILD_TIMEOUT: Duration = Duration::from_secs(5);

impl Clock {
    fn new(t: f32, speed: f32) -> Clock {
        Clock { t, playing: true, speed, wall_t: t, wall_at: None, seek_target: None, jumped: false }
    }

    fn step(&mut self, audio_pos: Option<f64>) {
        let now = Instant::now();
        if let Some(prev) = self.wall_at.replace(now) {
            let dt = now.duration_since(prev).as_secs_f32() * 1000.0;
            if self.playing {
                self.wall_t += dt * self.speed;
                // 长阻塞恢复:播放头将由调用方跳到当前时刻,期间事件不补播
                if dt > STALL_JUMP {
                    self.jumped = true;
                }
            }
        }
        if self.playing {
            if let Some(pos) = audio_pos {
                let err = pos as f32 - self.wall_t;
                if err.abs() <= ANCHOR_GATE {
                    // 常规锚定:小误差限幅校正
                    self.wall_t += err.clamp(-80.0, 80.0);
                    self.seek_target = None;
                } else if let Some(target) = self.seek_target {
                    // seek 在途:音频位置已接近目标 = 落地,硬对齐
                    //(不管落地多晚,一次对齐消除全部延迟偏差);
                    // 否则(仍报旧位置)忽略锚点,墙钟自由走
                    if (pos as f32 - target).abs() <= ANCHOR_GATE {
                        self.wall_t = pos as f32;
                        self.seek_target = None;
                        self.jumped = true;
                    }
                } else {
                    // 无 seek 在途的大偏差:事件循环阻塞后音频先行了 ——
                    // 音频是主时钟,直接硬对齐并置跳变标记(旧行为的
                    // ±80ms/帧 追赶会把跨越的事件密集补播,听感即
                    // "阻塞后爆发",全屏返回桌面重建会话正是此路径)
                    self.wall_t = pos as f32;
                    self.jumped = true;
                }
            }
        } else {
            self.wall_t = self.t; // 暂停时冻结
        }
        self.t = self.wall_t;
    }

    fn seek(&mut self, ms: f32) {
        self.t = ms;
        self.wall_t = ms;
        self.wall_at = None;
        self.seek_target = Some(ms);
    }

    /// 消费"时钟硬跳"标记(seek 落地 / 阻塞恢复对齐);调用方据此重置
    /// 打击音效播放头,跳过期间事件避免补播爆发。
    fn take_jump(&mut self) -> bool {
        std::mem::take(&mut self.jumped)
    }

    /// 事件循环线程上的同步重活(皮肤热换 / 超分热切等)刚完成:手动标记
    /// 跳变,下一 tick 按 STALL_JUMP 同款路径重置播放头。短于 500ms 的
    /// 阻塞不会被自动标记,墙钟积分又把时间补齐,期间跨过的音效事件会
    /// 在恢复后一口气补播 —— 皮肤热换后"音频集中爆发"的根因。
    /// 暂停时不标:时钟冻结、无事件跨过,标了反而会误停暂停中的循环音。
    fn note_stall(&mut self) {
        if self.playing {
            self.jumped = true;
        }
    }
}

#[cfg(test)]
mod preview_args_tests {
    use super::{letterbox_viewport, parse_preview_from};

    #[test]
    fn duplicate_letterbox_viewports_fit_mixed_monitors() {
        let a = 16.0 / 9.0;
        // 2560×1440 + 1920×1080 并排(交换链 4480×1440)
        assert_eq!(
            letterbox_viewport((0, 0, 2560, 1440), a, 4480, 1440),
            Some((0.0, 0.0, 2560.0, 1440.0))
        );
        assert_eq!(
            letterbox_viewport((2560, 0, 1920, 1080), a, 4480, 1440),
            Some((2560.0, 0.0, 1920.0, 1080.0))
        );
        // 竖屏 1080×1920(垂直居中 letterbox)
        let (vx, vy, vw, vh) = letterbox_viewport((2560, 0, 1080, 1920), a, 3640, 1920).unwrap();
        assert!((vx - 2560.0).abs() < 0.01);
        assert!((vw - 1080.0).abs() < 0.01);
        assert!((vh - 607.5).abs() < 0.01);
        assert!((vy - 656.25).abs() < 0.01);
        // 21:9 带鱼屏 3440×1440(水平居中 pillarbox)
        let (vx, vy, vw, vh) = letterbox_viewport((0, 0, 3440, 1440), a, 3440, 1440).unwrap();
        assert!((vx - 440.0).abs() < 0.01);
        assert!((vy - 0.0).abs() < 0.01);
        assert!((vw - 2560.0).abs() < 0.01);
        assert!((vh - 1440.0).abs() < 0.01);
        // 越界安全钳位(绝不让 wgpu set_viewport panic)
        let (vx, vy, vw, vh) = letterbox_viewport((3000, 0, 1920, 1080), a, 3840, 1080).unwrap();
        assert!(vx >= 0.0 && vy >= 0.0 && vx + vw <= 3840.0 && vy + vh <= 1080.0);
    }

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    /// 三种写法等价:裸 --preview(默认 1280×720)、=WxH、两段式 WxH。
    #[test]
    fn preview_forms_parse() {
        assert_eq!(parse_preview_from(&args(&["aria.exe"])), None, "未开启");
        assert_eq!(parse_preview_from(&args(&["aria.exe", "--preview"])), Some((1280, 720)));
        assert_eq!(
            parse_preview_from(&args(&["aria.exe", "--preview=1920x1080"])),
            Some((1920, 1080)),
            "--preview=WxH"
        );
        assert_eq!(
            parse_preview_from(&args(&["aria.exe", "--preview", "1920x1080"])),
            Some((1920, 1080)),
            "--preview WxH 两段式"
        );
        // 非法尺寸回退默认;--preview 后跟其他开关不吞
        assert_eq!(
            parse_preview_from(&args(&["aria.exe", "--preview", "--hidden"])),
            Some((1280, 720)),
            "后跟开关 → 默认尺寸"
        );
        assert_eq!(
            parse_preview_from(&args(&["aria.exe", "--preview=abc"])),
            Some((1280, 720)),
            "非法尺寸 → 默认尺寸"
        );
    }
}

#[cfg(test)]
mod clock_tests {
    use super::*;

    /// 倒退 seek 期间音频仍报旧(较大)位置:时钟不得前冲 —— 否则播放头
    /// 会跨过大量事件,打击音效密集补播。
    #[test]
    fn backward_seek_no_forward_spike_on_stale_audio() {
        let mut c = Clock::new(0.0, 1.0);
        // 推进到 60s(音频同步)
        for _ in 0..5 {
            c.step(Some(60_000.0));
        }
        // 倒退 seek 到 30s;kira 在途,音频继续报 ~60s
        c.seek(30_000.0);
        for _ in 0..60 {
            c.step(Some(59_999.0));
        }
        assert!(
            c.t < 32_000.0,
            "倒退 seek 在途时钟前冲(密集补播的根源): t={}ms",
            c.t
        );
        // 音频落到 30s 附近 → 硬对齐
        c.step(Some(30_050.0));
        assert!((c.t - 30_050.0).abs() < 1.0, "落地后应硬对齐: t={}ms", c.t);
        assert!(c.seek_target.is_none(), "落地后清除在途标记");
    }

    /// 前进 seek:同样不在途追旧(较小)位置,落地对齐。
    #[test]
    fn forward_seek_waits_for_landing() {
        let mut c = Clock::new(0.0, 1.0);
        for _ in 0..5 {
            c.step(Some(10_000.0));
        }
        c.seek(60_000.0);
        for _ in 0..60 {
            c.step(Some(10_001.0)); // 在途仍报 ~10s
        }
        assert!(c.t > 58_000.0 && c.t < 62_500.0, "前进 seek 时钟应留在目标附近: t={}ms", c.t);
        c.step(Some(60_030.0));
        assert!((c.t - 60_030.0).abs() < 1.0, "落地后应对齐音频: t={}ms", c.t);
    }

    /// 事件循环被同步加载阻塞数秒后恢复(全屏返回桌面重建会话):墙钟积分
    /// 会把时间补回、与音频误差很小(不会触发硬对齐),但播放头停在阻塞前
    /// —— 必须由"tick 间隔超限"置跳变标记,否则期间事件一口气全补播。
    #[test]
    fn stalled_loop_marks_jump_even_when_audio_matches() {
        let mut c = Clock::new(10_000.0, 1.0);
        c.wall_at = Some(Instant::now() - Duration::from_millis(3000)); // 上一 tick 在 3s 前
        c.step(Some(13_000.0)); // 音频期间照播 3s
        assert!((c.t - 13_000.0).abs() < 260.0, "时间应与音频对齐: t={}ms", c.t);
        assert!(c.take_jump(), "长阻塞恢复必须置跳变标记(播放头重置依据)");
        // 正常节奏(tick ~15ms)不置标记
        c.step(Some(13_015.0));
        assert!(!c.take_jump(), "正常 tick 不应置跳变");
    }

    /// 无 seek 在途的大偏差 = 事件循环阻塞后音频先行(全屏返回桌面触发
    /// 渲染会话同步重建正是此路径):应**硬对齐**到音频并置跳变标记,
    /// 调用方据此重置播放头 —— 旧的 ±80ms/帧 追赶会密集补播("阻塞爆发")。
    #[test]
    fn large_error_without_seek_snaps_and_marks_jump() {
        let mut c = Clock::new(0.0, 1.0);
        c.seek_target = None;
        c.wall_t = 10_000.0;
        assert!(!c.take_jump(), "初始无跳变");
        c.step(Some(60_000.0)); // 阻塞 50s,音频已先行
        assert!((c.t - 60_000.0).abs() < 1.0, "应硬对齐音频主时钟: t={}ms", c.t);
        assert!(c.take_jump(), "硬对齐应置跳变标记(播放头重置依据)");
        assert!(!c.take_jump(), "标记消费一次即清");
    }
}

/// 场景内部分辨率:保留目标显示器原始宽高比(不强制 16:9),长边封顶 `cap`
/// (且不超过推流协议头 `u16` 上限),最终向下偶数对齐(NV12 / 故事板槽位要求)。
fn scene_size_with_cap(desk_w: u32, desk_h: u32, cap: u32) -> (u32, u32) {
    let mut w = desk_w.max(2);
    let mut h = desk_h.max(2);
    let cap = cap.clamp(2, (u16::MAX as u32) & !1);
    if w.max(h) > cap {
        if w >= h {
            h = ((h as u64 * cap as u64 + (w as u64 / 2)) / w as u64) as u32;
            w = cap;
        } else {
            w = ((w as u64 * cap as u64 + (h as u64 / 2)) / h as u64) as u32;
            h = cap;
        }
    }
    ((w & !1).max(2), (h & !1).max(2))
}

/// 场景内部分辨率:贴合目标显示器原宽高比,长边封顶 `SCENE_MAX_LONG`
/// (默认 2560,可用 `ARIA_SCENE_MAX` 覆盖),所有输出模式统一使用此规则。
fn scene_size(desk_w: u32, desk_h: u32) -> (u32, u32) {
    scene_size_with_cap(desk_w, desk_h, scene_max_long())
}

struct WallApp {
    out: Arc<Out>,
    proxy: EventLoopProxy<UserEvent>,
    library: Arc<Mutex<Library>>,
    last_load: Option<LoadParams>,
    /// 当前曲目的音频文件(循环重播用)。
    audio_path: Option<PathBuf>,
    /// None = 本机无音频设备,静音播放。
    audio: Option<AudioOut>,
    /// 指定输出设备(cpal id;None = 跟随系统默认)。SetAudioDevice /
    /// 看门狗重建都按它开流。
    audio_device: Option<String>,
    /// 音频看门狗:(最近 BGM 位置, 该位置首次出现的时刻)。播放中位置
    /// 长时间不动 = kira 流管理线程已死(设备热拔/默认设备切换的恢复
    /// 路径有 panic 竞态,死后无人推进位置三缓冲)—— 时钟会被冻结的
    /// 锚点反复拽回,画面即"卡死"。超时重建音频管线。
    audio_watch: (f64, Option<Instant>),
    /// 流式 BGM 已到真实文件尾,但 kira 仍报 Playing。置位后不再把冻结
    /// 位置当活音频,墙钟继续走到谱面结尾再发 Ended。
    audio_eof: bool,
    /// 同一位置连续冻结的次数。第一次按设备故障重建;重建后仍不动
    /// 则流无法前进,与文件尾同一处理。
    stall_strikes: u8,
    /// 异步构建状态:单飞标志 / 发起时刻 / 序号(作废在途结果)/
    /// 本轮构建目标设备。设备解析与 WASAPI 开流都可能长时间阻塞,
    /// 全部在后台线程,渲染线程零等待。
    audio_building: bool,
    audio_build_at: Instant,
    audio_build_seq: u64,
    audio_building_for: Option<String>,
    /// 期望音量三路(master/bgm/hits):音量命令先落这里再下发当前
    /// 管线;管线重建后按它重放 —— 音量不再随重建丢失。
    vol_master: f32,
    vol_bgm: f32,
    vol_hits: f32,
    /// 打击音效:事件表(按时间排序)+ 采样预载 + 播放头游标。
    hs_events: Vec<osu_replay_render::hitsound::HitsoundEvent>,
    hs_sounds: HashMap<
        (osu_replay_render::hitsound::SampleSlot, bool),
        kira::sound::static_sound::StaticSoundData,
    >,
    /// SB 声音采样(lazer StoryboardSampleInfo):按播放头跨过触发。
    sb_samples: Vec<(f32, f32, kira::sound::static_sound::StaticSoundData)>,
    sb_sample_cursor: usize,
    /// 在播的 SB 采样句柄(seek/切歌时统一停止,避免语音拖尾)。
    sb_sample_handles: Vec<kira::sound::static_sound::StaticSoundHandle>,
    hs_cursor: usize,
    /// 循环音事件(滑条滑动/转盘旋转)与活动播放句柄 (事件下标, run 下标, 句柄)。
    loop_events: Vec<osu_replay_render::hitsound::LoopSoundEvent>,
    loop_playbacks: Vec<(usize, usize, kira::sound::static_sound::StaticSoundHandle)>,
    /// 本次会话的打击音效槽位表(含解析失败的槽位;热切换时按它整表
    /// 重解析 —— 仅看 hs_sounds 的 key 会漏掉"权威静音"的槽位)。
    hs_slots: Vec<(osu_replay_render::hitsound::SampleSlot, bool)>,
    /// 谱面自带音效开关(运行期可热切换,仅重建采样表)。
    beatmap_hitsounds: bool,
    /// HUD(计分板等)开关,壁纸默认关闭。
    hud_visible: bool,
    /// PP 计数器开关(HUD 的子项;PP 时间线在加载期随 HUD 一起计算)。
    pp_display: bool,
    /// BPM 计数器开关(HUD 的子项)。
    bpm_display: bool,
    /// Argon Pro 判定计数开关(HUD 的子项)。
    judgement_counter: bool,
    /// Argon Pro 底部歌曲进度条开关(HUD 的子项)。
    song_progress: bool,
    /// Argon Pro 左上难度波形进度图开关(HUD 的子项)。
    strain_graph: bool,
    /// 休息段倒计时遮罩开关(HUD 的子项)。
    break_overlay: bool,
    /// 按键瀑布流开关(HUD 的子项,默认关)。
    key_flow: bool,
    /// osu! 打击动画(true = 完整动画,默认;false = 减少模式:命中
    /// 圆圈 60ms 整体淡出)。实时生效(纯渲染旗标)。
    hit_animations: bool,
    /// Legacy Kiai 节拍闪烁(`LegacyKiaiFlashingDrawable`):故意默认关
    /// (刻意实现,避免常驻桌面视觉干扰)。
    kiai_flash: bool,
    /// 按 osu!lazer 预览点起播(`WorkingBeatmap.PrepareTrackForPreview`,默认关)。
    start_from_preview: bool,
    /// 休息段背景变亮(break 期间背景图暗度 −0.3,800ms 淡变)。
    break_lighten: bool,
    /// 光标渲染开关(关 = 光标与拖尾都不画)。
    cursor_on: bool,
    /// 光标大小倍率(0.1–2.0)。
    cursor_size: f32,
    /// 滑条渐入 / 渐出 / 光标轨迹 / 光标波纹(lazer 同名设置)。
    snaking_in: bool,
    snaking_out: bool,
    cursor_trail: bool,
    cursor_ripples: bool,
    /// 隐藏游玩画面模式(只渲染背景 + storyboard;音频/判定照常)。
    gameplay_hidden: bool,
    /// 背景亮度(0.0–1.0;谱面背景存在时生效,实时可调)。
    bg_opacity: f32,
    /// storyboard / 视频层渲染开关(当前会话;由 Load 参数带入)。
    sb_enabled: bool,
    video_enabled: bool,
    /// BGM 淡入淡出(只作用于 BGM;换曲淡出旧曲、起播/重挂淡入)。
    fade_audio: bool,
    /// HD(Hidden)视觉(实时;场景渲染旗标)= 用户开关 | 曲目 HD mod。
    hd_on: bool,
    /// FL(Flashlight)视觉(实时;场景渲染旗标)= 用户开关 | 曲目 FL mod。
    fl_on: bool,
    /// 超分模式(off / fsr / anime4k):视频实时热切,BG 下次载入。
    upscale: osu_replay_render::UpscaleMode,
    /// 目标显示器 bounds 兜底(None = 主屏;Some = 调用方显式矩形)。
    monitor: Option<win::MonitorBounds>,
    /// 目标显示器设备名(Windows `\\.\DISPLAY2` / Wayland `DP-1`;None = 主屏)。
    monitor_device: Option<String>,
    /// Anime4K 质量档(s/m/l/vl/ul)。
    upscale_quality: String,
    /// 曲目自带 HD mod 位(加载期;与用户 HD 开关取或得到 hd_on)。
    track_hd: bool,
    /// 曲目自带 FL mod 位(加载期;与用户 FL 开关取或得到 fl_on)。
    track_fl: bool,
    /// 用户倍速(播放条变速按钮;实际速度 = track_rate × user_speed)。
    user_speed: f32,
    /// 曲目速率 mod(DT/NC=1.5,HT=0.75,无=1.0)。
    track_rate: f32,
    /// 变速时是否保持音调(Nightcore 为 false = 升调)。
    pitch_preserve: bool,
    /// SoundTouch tempo 预处理任务序号(后台线程据此丢弃过期结果)。
    stretch_job: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// 当前在播的 tempo 预处理临时文件(换文件/退出时删除)。
    last_stretch: Option<PathBuf>,
    /// 用户手动暂停(与遮挡自动暂停区分):遮挡恢复/渲染模式切换等
    /// 一切自动恢复路径都不得越过它续播。
    user_paused: bool,
    /// 加载起播在等预处理完成:时钟冻结(画面停在起始帧、音效不
    /// 触发),AudioReady 到达后音乐+音效+画面同帧开始。变速路径
    /// (SetSpeed)不置此标志——旧 BGM 在播,时钟照常锚定。
    audio_pending: bool,
    /// 采样解码缓存((皮肤/谱面身份, 槽位) → wav 字节;None = 该槽位
    /// 静音)。解析链含谱面文件层,同谱面(重播/重载)零重解;换谱面按
    /// 需重解 —— mp3/ogg 走进程内 symphonia,每槽位毫秒级。
    sample_cache: Arc<Mutex<HashMap<(String, String), Option<Vec<u8>>>>>,
    /// 进度条/状态上报的曲目时长(ms):优先 BGM 音频真实时长(谱面最后
    /// 物件时间通常比歌短一截),探测失败回退物件时长。
    track_duration_ms: f32,
    /// 音效偏移(ms):正值 = 提前,负值 = 延后(相对 BGM)。
    audio_offset_ms: f32,
    /// BGM 时长探测缓存((路径, 大小) → ms;None = 探测失败)。
    dur_cache: Arc<Mutex<HashMap<(PathBuf, u64), Option<f64>>>>,
    /// 渲染模式(运行期单一真相;派生 pure/遮挡行为)。
    render_mode: RenderMode,
    /// 遮挡触发的播放暂停(FsPause/FsSleep):可见恢复时自动续播;
    /// 手动暂停/恢复不受此标记驱动。
    fs_paused: bool,
    /// 手动指定的 ffmpeg/ffprobe 完整路径(None = PATH 查找):
    /// 视频层解码与视频探测 / BGM 时长用,下次载入生效。
    ffmpeg_bin: Option<PathBuf>,
    ffprobe_bin: Option<PathBuf>,
    font_overrides: Option<FontOverrides>,
    /// 最近一次遮挡检测结果(含迟滞确认时间)。
    covered: bool,
    covered_at: Instant,
    /// 壁纸窗口 HWND(遮挡检测用;渲染暂停、窗口销毁后仍保留,
    /// 新窗口创建时更新)。
    #[cfg(windows)]
    wall_hwnd: Option<windows::Win32::Foundation::HWND>,
    /// Wallpaper Engine 共存双层宿主容器（WE 模式下包裹 winit DX12 子窗口）。
    #[cfg(windows)]
    we_container: Option<win::WeHostContainer>,
    /// 当前曲目的谱面来源(渲染会话重建用;暂停恢复零重读)。
    source: Option<MapSource>,
    /// 帧率上限(0 = 跟随屏幕刷新率,不节流)。
    fps: u32,
    frame_at: Option<Instant>,
    /// 实际渲染帧率统计(每秒结算一次)。
    frame_count: u32,
    measured_fps: u32,
    fps_measure_at: Instant,
    // 壁纸窗口(空 = 桌面空闲);GPU 会话在 Load 时按需构建
    window: Option<Arc<Window>>,
    host: Option<win::Host>,
    desk: (u32, u32),
    // autoplay 会话(Arc:构建期间与字段借用解耦)
    game: Option<Arc<game::GameData>>,
    surf: Option<Sink>,
    atlas: Option<Atlas>,
    fonts: Option<Fonts>,
    skin: Option<skin::ResolvedSkin>,
    sb_layer: Option<StoryboardLayer>,
    scene: Option<SceneState>,
    scene_size: (u32, u32),
    list: DrawList,
    clock: Clock,
    looping: bool,
    ended_sent: bool,
    poll_at: Instant,
    status_at: Instant,
    /// 调试预览模式(--preview[=WxH]):不挂桌面层,常规可调窗口。
    /// Some(初始尺寸) = 开启;None = 正常壁纸。
    preview_size: Option<(u32, u32)>,
    /// 调试窗口模式(设置项/挂接失败兜底):与 preview_size 同形态
    /// (常规带边框窗口,不挂桌面)。--preview 参数优先且运行期不可关。
    debug_window: bool,
    /// 跨平台输出模式(Window / KdeShm)。
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    output_mode: OutputMode,
    /// Wallpaper Engine 控制信标联动开关（由主进程 SetWeControl 下发）。
    we_enabled: bool,
    /// WE 当前是否启用了 Aria 控制壁纸。
    we_active: bool,
    /// WE 是否触发了暂停（全屏/遮挡/托盘暂停）。
    we_paused: bool,
    /// WE 音频端采样率。
    we_sample_rate: u32,
    /// WE 音频输出延迟（ms），用于画面渲染时间轴补偿。
    we_audio_delay_ms: f32,
    /// 外部暂停状态（独立于 user_paused 与 fs_paused）。
    ext_paused: bool,
    /// WE 音频代理动态端口服务。
    we_audio_server: Option<Arc<crate::audio::WeAudioServer>>,
    /// Windows 高精度定时器守卫（WE 音频代理 10ms 步进用）。
    #[cfg(windows)]
    high_res_timer: Option<win::HighResTimer>,
    /// 上一帧耗时告警的节流时间。
    stall_log_at: Instant,
    /// 目标屏刷新率(Hz;创建窗口/会话时探一次,帧调度只读这个值)。
    /// 每帧再枚举显示器会各开一次 Wayland 连接 + roundtrip,是实打实的
    /// 渲染阻塞,绝不能放在热路径上。
    refresh_hz: u32,
    /// 加载序号:每次 apply_load 自增。PP 补算等后台任务携带发起时的
    /// 序号,落地时与当前不符(已切歌/重载)即丢弃,防止旧曲数据热
    /// 替换到新曲上。
    load_seq: u64,
    /// stdin 命令队列。读取线程只往里推,事件循环整表取走。连续 Load
    /// 合并成最后一首,避免每首都走完谱面解析、音效解码和 GPU 构建。
    cmd_inbox: Arc<Mutex<Vec<Command>>>,
    /// 切歌取消代号:stdin 线程写入 Load/Unload/Quit 时递增,后台线程与
    /// GPU 预热/预取据此无条件立即中止旧加载。
    cancel_gen: Arc<AtomicU64>,
    /// 图集边长上限,首次切歌时探测一次。每次切歌都新建 wgpu Instance
    /// 去问这个数,会把 DXGI 适配器枚举的开销叠上去。
    atlas_limit: u32,
}

impl WallApp {
    fn new(
        out: Arc<Out>,
        proxy: EventLoopProxy<UserEvent>,
        audio_device: Option<String>,
        preview: Option<(u32, u32)>,
        output_mode: OutputMode,
        cmd_inbox: Arc<Mutex<Vec<Command>>>,
        cancel_gen: Arc<AtomicU64>,
    ) -> WallApp {
        let we_boot = std::env::var("ARIA_WE_BRIDGE")
            .ok()
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
        #[cfg(windows)]
        win::set_we_compat_mode(we_boot);
        WallApp {
            out,
            proxy,
            library: Arc::new(Mutex::new(Library::new())),
            last_load: None,
            audio_path: None,
            hs_events: Vec::new(),
            hs_sounds: HashMap::new(),
            sb_samples: Vec::new(),
            sb_sample_cursor: 0,
            sb_sample_handles: Vec::new(),
            hs_cursor: 0,
            loop_events: Vec::new(),
            loop_playbacks: Vec::new(),
            hs_slots: Vec::new(),
            beatmap_hitsounds: true,
            fps: 0,
            frame_at: None,
            frame_count: 0,
            measured_fps: 0,
            fps_measure_at: Instant::now(),
            audio: None,
            audio_device,
            audio_watch: (f64::NEG_INFINITY, None),
            audio_eof: false,
            stall_strikes: 0,
            audio_building: false,
            audio_build_at: Instant::now(),
            audio_build_seq: 0,
            audio_building_for: None,
            vol_master: 0.6,
            vol_bgm: 0.6,
            vol_hits: 0.6,
            window: None,
            host: None,
            desk: (0, 0),
            surf: None,
            game: None,
            atlas: None,
            fonts: None,
            skin: None,
            sb_layer: None,
            scene: None,
            scene_size: (1920, 1080),
            list: DrawList::new(),
            hud_visible: false,
            pp_display: false,
            bpm_display: true,
            judgement_counter: true,
            song_progress: true,
            strain_graph: true,
            break_overlay: true,
            key_flow: false,
            hit_animations: true,
            kiai_flash: false, // 壁纸刻意默认关闭 Legacy Kiai 节拍闪烁
            start_from_preview: false,
            break_lighten: false, // 壁纸特设:与上游默认相反
            cursor_on: true,
            cursor_size: 1.0,
            snaking_in: true,
            snaking_out: true,
            cursor_trail: true,
            cursor_ripples: false,
            gameplay_hidden: false,
            bg_opacity: 0.3,
            sb_enabled: true,
            video_enabled: true,
            fade_audio: true,
            hd_on: false,
            fl_on: false,
            upscale: osu_replay_render::UpscaleMode::Off,
            monitor: None,
            monitor_device: None,
            upscale_quality: "m".into(),
            track_hd: false,
            track_fl: false,
            user_speed: 1.0,
            track_rate: 1.0,
            pitch_preserve: true,
            stretch_job: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            last_stretch: None,
            user_paused: false,
            audio_pending: false,
            sample_cache: Arc::new(Mutex::new(HashMap::new())),
            track_duration_ms: 0.0,
            audio_offset_ms: 0.0,
            dur_cache: Arc::new(Mutex::new(HashMap::new())),
            render_mode: RenderMode::AutoPause,
            fs_paused: false,
            ffmpeg_bin: None,
            ffprobe_bin: None,
            font_overrides: None,
            covered: false,
            covered_at: Instant::now(),
            #[cfg(windows)]
            wall_hwnd: None,
            #[cfg(windows)]
            we_container: None,
            source: None,
            clock: Clock { t: 0.0, playing: false, speed: 1.0, wall_t: 0.0, wall_at: None, seek_target: None, jumped: false },
            looping: true,
            ended_sent: false,
            poll_at: Instant::now(),
            status_at: Instant::now(),
            preview_size: preview,
            debug_window: false,
            output_mode,
            we_enabled: we_boot,
            we_active: false,
            we_paused: false,
            we_sample_rate: crate::we_bridge::DEFAULT_SAMPLE_RATE,
            we_audio_delay_ms: 0.0,
            ext_paused: false,
            we_audio_server: None,
            #[cfg(windows)]
            high_res_timer: None,
            stall_log_at: Instant::now(),
            refresh_hz: 60,
            load_seq: 0,
            cmd_inbox,
            cancel_gen,
            atlas_limit: 0,
        }
    }

    fn we_should_pause(&self) -> bool {
        self.we_enabled && (!self.we_active || self.we_paused)
    }

    fn is_kde_output(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            return matches!(self.output_mode, OutputMode::KdeShm) && !self.window_is_debug();
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    fn is_headless_output(&self) -> bool {
        self.is_kde_output()
    }

    /// 切换或更新 Wallpaper Engine 控制信标门控与音频代理状态。
    fn apply_we_control(
        &mut self,
        event_loop: &ActiveEventLoop,
        enabled: bool,
        active: bool,
        paused: bool,
        sample_rate: u32,
    ) {
        let sr = if (8000..=192_000).contains(&sample_rate) {
            sample_rate
        } else if self.we_sample_rate >= 8000 {
            self.we_sample_rate
        } else {
            crate::we_bridge::DEFAULT_SAMPLE_RATE
        };
        let was_enabled = self.we_enabled;
        self.we_enabled = enabled;
        #[cfg(windows)]
        win::set_we_compat_mode(enabled);

        if !enabled {
            if was_enabled {
                log::info!("[we-bridge] 关闭 WE 联动，恢复独立原生模式");
                if let Some(srv) = self.we_audio_server.take() {
                    srv.stop();
                }
                self.out.send(&Event::WeAudioPort { port: 0 });
                #[cfg(windows)]
                {
                    self.high_res_timer = None;
                }
                self.we_active = false;
                self.we_paused = false;
                self.we_audio_delay_ms = 0.0;
                // 恢复本地 cpal 声卡
                self.audio_build_seq = self.audio_build_seq.wrapping_add(1);
                self.audio_building = false;
                self.rebuild_audio();
                if self.ext_paused {
                    self.ext_paused = false;
                    self.cover_resume_playback(event_loop);
                } else {
                    self.sync_render(event_loop);
                }
            }
            return;
        }

        // 确保 WE 音频代理服务与 Bridge AudioOut 已就绪
        if self.we_audio_server.is_none() {
            match crate::audio::WeAudioServer::start(sr) {
                Ok(srv) => {
                    let port = srv.port();
                    self.we_audio_server = Some(srv);
                    #[cfg(windows)]
                    {
                        self.high_res_timer = win::HighResTimer::new(1);
                    }
                    self.out.send(&Event::WeAudioPort { port });
                }
                Err(e) => {
                    log::error!("[we-bridge] 启动 WE 音频代理失败: {e}");
                    self.out.send(&Event::Error { message: e });
                }
            }
        }
        if let Some(srv) = self.we_audio_server.clone() {
            let need_bridge_audio = self.audio.as_ref().is_none_or(|a| !a.is_bridge());
            if need_bridge_audio {
                // 取消任何在途的 cpal 异步构建
                self.audio_build_seq = self.audio_build_seq.wrapping_add(1);
                self.audio_building = false;
                if let Some(mut out) = crate::audio::AudioOut::new_bridge(sr, srv) {
                    out.set_master(self.vol_master);
                    out.set_volume(self.vol_bgm);
                    out.set_hits_volume(self.vol_hits);
                    let old = self.audio.take();
                    self.audio = Some(out);
                    if let Some(o) = old {
                        std::thread::spawn(move || drop(o));
                    }
                    self.resume_audio_tail();
                }
            } else if sr != self.we_sample_rate {
                if let Some(out) = &self.audio {
                    out.set_bridge_sample_rate(sr);
                }
            }
        }

        self.we_active = active;
        self.we_paused = paused;
        self.we_sample_rate = sr;

        let want_run = active && !paused;
        if let Some(srv) = &self.we_audio_server {
            srv.set_push_enabled(want_run);
        }

        if !want_run {
            // 切走 (!active) 始终拆窗停音；WE 暂停 (active && paused) 默认保留冻结帧并停重绘停音频
            // （0% GPU），仅 autopause / fs_sleep 才拆窗露出离线备用图。
            let drop_window = !active || self.render_mode.drops_render_on_cover();
            if drop_window && (self.surf.is_some() || self.window.is_some()) {
                self.drop_render_session();
            }
            if !self.ext_paused {
                self.ext_paused = true;
                self.cover_pause_playback();
            }
        } else {
            let was_ext_paused = self.ext_paused;
            self.ext_paused = false;
            self.sync_render(event_loop);
            if (was_ext_paused || !self.clock.playing) && !self.user_paused && self.game.is_some() {
                if let Some(out) = &self.audio {
                    out.reset_bridge_stream();
                }
                self.cover_resume_playback(event_loop);
            }
            if let Some(w) = &self.window {
                w.request_redraw();
            }
        }
    }

    fn atlas_limit(&mut self) -> u32 {
        if self.atlas_limit == 0 {
            self.atlas_limit = osu_replay_render::render::Renderer::probe_max_texture_dimension_2d();
        }
        self.atlas_limit
    }

    fn hud_options(&self) -> HudOptions {
        HudOptions {
            visible: self.hud_visible,
            pp_display: self.pp_display,
            bpm_display: self.bpm_display,
            judgement_counter: self.judgement_counter,
            song_progress: self.song_progress,
            strain_graph: self.strain_graph,
            break_overlay: self.break_overlay,
            key_flow: self.key_flow,
        }
    }

    /// 队列里是否已经有更新的 Load。用来在谱面解析或 GPU 构建前放弃
    /// 已经被连点切掉的那一首。
    fn newer_load_waiting(&self) -> bool {
        self.cmd_inbox
            .lock()
            .unwrap()
            .iter()
            .any(|c| matches!(c, Command::Load { .. }))
    }

    /// 取走当前积压的命令。所有被后续 Load 取代的早期 Load 全部丢弃(即便中间夹了 setter 命令)。
    fn drain_commands(&mut self) -> Vec<Command> {
        let batch = std::mem::take(&mut *self.cmd_inbox.lock().unwrap());
        coalesce_commands(batch)
    }

    /// 曲目时长(引擎最后快照 + 1s 收尾)。
    fn limit(&self) -> f32 {
        self.game
            .as_ref()
            .and_then(|g| g.snapshots.last().map(|s| s.time as f32 + 1000.0))
            .unwrap_or(f32::MAX)
    }

    fn apply_load(&mut self, event_loop: &ActiveEventLoop, p: LoadParams, internal_reload: bool) {
        if !internal_reload && self.newer_load_waiting() {
            log::info!("[load] 跳过已被后续切歌取代的加载");
            return;
        }
        let mut p = p;
        p.start = p.start.max(0.0);
        // 内部重载(Command::Reload 等)不经 stdin 读取线程,这里主动推进取消代号,
        // 作废尚未落地的旧 Load 后台线程。
        let my_gen = if internal_reload {
            self.cancel_gen.fetch_add(1, Ordering::SeqCst).saturating_add(1)
        } else {
            self.cancel_gen.load(Ordering::SeqCst)
        };
        if !internal_reload {
            self.user_paused = false; // 换曲 = 新的播放意图
        }
        self.load_seq += 1; // 作废在途的后台载入/PP 补算等任务
        let seq = self.load_seq;
        self.last_load = Some(p.clone());
        self.looping = p.loop_playback;
        self.start_from_preview = p.start_from_preview;
        // 切歌瞬间先停住旧曲时钟与循环/SB 音效,避免异步加载期间 BGM 渐出/停止后
        // 旧谱面仍在墙钟下继续推进并触发打击音效或误判曲终。
        self.clock.playing = false;
        self.clock.wall_at = None;
        self.audio_watch = (f64::NEG_INFINITY, None);
        self.stop_loops();
        self.stop_sb_samples();
        // 淡出旧曲 BGM(关闭淡入淡出时立刻停止;与下方异步载入并行,换曲过渡无硬切)
        if let Some(out) = &mut self.audio {
            if self.fade_audio {
                out.fade_out(800.0);
            } else {
                out.stop();
            }
        }

        // 若需要渲染,在主线程先保证窗口/desk 尺寸已就绪并取好图集上限,
        // 随后将全部重 CPU/IO/解码/解包/ffprobe 工作丢到后台线程,主循环零阻塞。
        let render_cfg = if self.render_desired() {
            match self.ensure_window_for_load(event_loop) {
                Ok(()) => {
                    let wh = self.desired_scene_size();
                    let atlas_max = self.atlas_limit();
                    Some((wh.0, wh.1, atlas_max))
                }
                Err(e) => {
                    if !e.is_empty() {
                        self.out.send(&Event::Error { message: e });
                    }
                    None
                }
            }
        } else {
            None
        };

        let proxy = self.proxy.clone();
        let cancel_gen = self.cancel_gen.clone();
        let library = self.library.clone();
        let sample_cache = self.sample_cache.clone();
        let dur_cache = self.dur_cache.clone();
        let pp_display = self.pp_display;
        let ffprobe_bin = self.ffprobe_bin.clone();
        let font_overrides = self.font_overrides.clone();
        let want_dup = self.wants_duplicate_sink();
        let monitor_sizes: Vec<(u32, u32)> = if want_dup {
            #[cfg(windows)]
            {
                self.host
                    .map(|h| {
                        win::monitor_rects_in_parent(h.parent)
                            .into_iter()
                            .map(|(_, _, mw, mh)| (mw, mh))
                            .collect()
                    })
                    .unwrap_or_default()
            }
            #[cfg(not(windows))]
            {
                Vec::new()
            }
        } else {
            Vec::new()
        };

        let _ = std::thread::Builder::new()
            .name("aria-load".into())
            .spawn(move || {
                let is_cancelled = || cancel_gen.load(Ordering::Acquire) != my_gen;
                let res = run_load_worker(
                    p,
                    pp_display,
                    ffprobe_bin,
                    font_overrides,
                    render_cfg,
                    monitor_sizes,
                    library,
                    sample_cache,
                    dur_cache,
                    &is_cancelled,
                );
                match res {
                    Ok(Some(prepared)) => {
                        if !is_cancelled() {
                            let _ = proxy.send_event(UserEvent::LoadPrepared {
                                seq,
                                generation: my_gen,
                                outcome: Ok(Box::new(prepared)),
                            });
                        }
                    }
                    Ok(None) => {
                        log::info!("[load] 后台加载已被新切歌打断");
                    }
                    Err(msg) => {
                        if !is_cancelled() {
                            let _ = proxy.send_event(UserEvent::LoadPrepared {
                                seq,
                                generation: my_gen,
                                outcome: Err(msg),
                            });
                        }
                    }
                }
            });
    }

    fn finish_load(
        &mut self,
        event_loop: &ActiveEventLoop,
        seq: u64,
        my_gen: u64,
        outcome: Result<Box<PreparedLoad>, String>,
    ) {
        let is_stale = |this: &WallApp| {
            seq != this.load_seq
                || this.cancel_gen.load(Ordering::Acquire) != my_gen
                || this.newer_load_waiting()
        };
        if is_stale(self) {
            log::info!("[load] 丢弃过期的后台加载结果");
            return;
        }
        let prepared = match outcome {
            Ok(p) => *p,
            Err(e) => {
                if !e.is_empty() && !is_stale(self) {
                    self.out.send(&Event::Error { message: e });
                }
                return;
            }
        };

        let PreparedLoad {
            p,
            source,
            game_data,
            mut resolved_skin,
            audio_path,
            track_duration_ms,
            effective_start,
            hs_events,
            loop_events,
            hs_slots,
            hs_sounds,
            render_cpu,
        } = prepared;

        let pause_after = self.user_paused || self.we_should_pause();
        self.clear_old_render();

        let mut ready_session: Option<RenderSession> = None;
        if self.render_desired() {
            let result: Result<GpuFinalize, String> = (|| {
                self.ensure_window_for_load(event_loop)?;
                let want_scene = self.desired_scene_size();
                let cpu = match render_cpu {
                    Some(c) if c.scene_wh == want_scene => c,
                    _ => {
                        let (w, h) = want_scene;
                        let atlas_max = self.atlas_limit();
                        let mut cancelled = || {
                            self.cancel_gen.load(Ordering::Acquire) != my_gen
                                || self.newer_load_waiting()
                        };
                        match prep_render_cpu(
                            &game_data,
                            &mut resolved_skin,
                            &source,
                            (w, h),
                            self.sb_enabled,
                            self.ffprobe_bin.as_deref(),
                            self.font_overrides.as_ref(),
                            atlas_max,
                            &mut cancelled,
                        )? {
                            Some(c) => c,
                            None => return Ok(GpuFinalize::Cancelled(self.surf.take())),
                        }
                    }
                };
                let target = self.current_render_target()?;
                let existing_surf = self.surf.take();
                let mut cancelled = || {
                    self.cancel_gen.load(Ordering::Acquire) != my_gen
                        || self.newer_load_waiting()
                };
                finalize_render_gpu(
                    cpu,
                    &game_data,
                    &resolved_skin,
                    target,
                    self.desk,
                    self.hud_options(),
                    self.hit_animations,
                    self.kiai_flash,
                    self.break_lighten,
                    self.cursor_on,
                    self.cursor_size,
                    self.snaking_in,
                    self.snaking_out,
                    self.cursor_trail,
                    self.cursor_ripples,
                    self.gameplay_hidden,
                    self.bg_opacity,
                    self.video_enabled,
                    self.hd_on_for(p.hidden, p.mods),
                    self.fl_on_for(p.flashlight, p.mods),
                    self.ffmpeg_bin.as_deref(),
                    self.upscale,
                    effective_start,
                    existing_surf,
                    &mut cancelled,
                )
            })();

            match result {
                Ok(GpuFinalize::Ready(session)) => {
                    if is_stale(self) {
                        log::info!("[load] GPU 就绪瞬间被新切歌取代,保留表面并放弃起播");
                        self.surf = Some(session.surf);
                        return;
                    }
                    ready_session = Some(session);
                }
                Ok(GpuFinalize::Cancelled(returned_surf)) => {
                    self.surf = returned_surf;
                    log::info!("[load] GPU 收尾期间被新切歌打断");
                    return;
                }
                Err(e) => {
                    if !e.is_empty() && !is_stale(self) {
                        self.out.send(&Event::Error { message: e });
                    }
                }
            }
        }

        if is_stale(self) {
            log::info!("[load] 起播前检测到新切歌,中止旧曲接管");
            if let Some(session) = ready_session {
                self.surf = Some(session.surf);
            }
            return;
        }

        // ---- 核心会话接管,同时起播 ----
        // 必须先写入新曲 `game` / `skin` / `source`,再 adopt_render_session 与
        // hot_swap_bg_upscale:否则超分热换会读取上一首的 `game`/`source` 把背景覆盖回旧曲。
        self.game = Some(Arc::new(game_data));
        self.skin = Some(resolved_skin);
        self.source = Some(source);
        if let Some(session) = ready_session {
            self.adopt_render_session(session);
            if self.upscale != osu_replay_render::UpscaleMode::Off {
                self.hot_swap_bg_upscale(self.upscale);
            }
        }
        self.audio_path = audio_path;
        self.hs_slots = hs_slots;
        self.beatmap_hitsounds = p.beatmap_hitsounds;
        self.sb_enabled = p.storyboard;
        self.video_enabled = p.video;
        self.track_hd = p.mods & MOD_HD != 0;
        self.hd_on = p.hidden || self.track_hd;
        self.track_fl = p.mods & MOD_FL != 0;
        self.fl_on = p.flashlight || self.track_fl;
        self.track_rate = mods_rate(p.mods);
        self.pitch_preserve = p.mods & MOD_NC == 0;
        self.track_duration_ms = track_duration_ms;
        self.clock = Clock::new(effective_start, self.track_rate * p.speed.clamp(0.05, 16.0));
        if pause_after {
            self.clock.playing = false;
        }
        self.ended_sent = false;
        self.audio_eof = false;
        self.stall_strikes = 0;
        self.audio_watch = (f64::NEG_INFINITY, None);
        self.hs_events = hs_events;
        self.loop_events = loop_events;
        self.hs_sounds = hs_sounds;
        self.hs_cursor = self
            .hs_events
            .partition_point(|e| e.time <= (effective_start + self.audio_offset_ms) as f64);
        // SB 采样游标同样按起始时刻定位:原位重载(start 在曲中)时若归
        // 零,首个 tick 会把开头到当前位置的 storyboard 语音一口气补播
        //(adopt_render_session 的归零只适合从头起播)。
        self.sb_sample_cursor = self.sb_samples.partition_point(|(t0, _, _)| {
            *t0 as f64 <= (effective_start + self.audio_offset_ms) as f64
        });
        self.stop_loops();

        let duration = self.track_duration_ms;
        let fade_in = self.fade_in_ms();
        self.drop_stretch();
        let eff = self.clock.speed;
        let has_audio = match (&mut self.audio, &self.audio_path) {
            (Some(out), Some(path)) => {
                if self.pitch_preserve && (eff - 1.0).abs() > 1e-3 {
                    // 变速不变调:后台 SoundTouch tempo 预处理(整曲一次性,
                    // 完成后 AudioReady 起播,播放链路零效果器零延迟)。
                    // 等待期间时钟冻结(画面停在起始帧、音效不触发),
                    // 处理完成音乐+音效+画面同帧开始。
                    self.audio_pending = true;
                    self.spawn_stretch(eff, fade_in);
                    true
                } else {
                    // 1× 直通 / Nightcore 升调:原文件直接播
                    let ok = out.play(path, effective_start, eff, 1.0, fade_in);
                    if pause_after && ok {
                        out.pause(0.0);
                    }
                    ok
                }
            }
            (Some(out), None) => {
                out.stop();
                false
            }
            (None, _) => false,
        };
        let kiai_ranges: Vec<[f32; 2]> = self
            .game
            .as_ref()
            .map(|g| {
                g.kiai_ranges_until(duration as f64)
                    .into_iter()
                    .map(|(s, e)| [s as f32, e as f32])
                    .collect()
            })
            .unwrap_or_default();
        self.out.send(&Event::Loaded {
            path: p.path.clone(),
            diff: None,
            duration_ms: duration,
            widescreen: true,
            has_audio,
            mods: p.mods,
            kiai_ranges,
            start_ms: effective_start,
        });
        if let Some(w) = &self.window {
            w.request_redraw();
        }
    }

    fn hd_on_for(&self, hidden: bool, mods: u32) -> bool {
        hidden || (mods & MOD_HD != 0)
    }

    fn fl_on_for(&self, flashlight: bool, mods: u32) -> bool {
        flashlight || (mods & MOD_FL != 0)
    }

    /// 曲终(BGM 流已终结)后的 seek 重建:按当前会话形态重启流式声 ——
    /// 直通/升调 = 原文件 × 有效速率;变速不变调 = 预处理临时文件
    /// (素材时间换算),预处理不可用回退原文件变调。与
    /// [`Self::apply_load`] 的起播分支同构。
    fn revive_bgm_at(&mut self, ms: f32) {
        if self.audio_pending {
            return;
        }
        let eff = self.clock.speed;
        let fade = self.fade_in_ms();
        let Some(out) = &mut self.audio else { return };
        let played = if self.pitch_preserve && (eff - 1.0).abs() > 1e-3 {
            match self.last_stretch.clone() {
                Some(tmp) => out.play(&tmp, ms, 1.0, eff as f64, fade),
                None => match self.audio_path.clone() {
                    Some(src) => out.play(&src, ms, eff, 1.0, fade),
                    None => false,
                },
            }
        } else {
            match self.audio_path.clone() {
                Some(src) => out.play(&src, ms, eff, 1.0, fade),
                None => false,
            }
        };
        if !played {
            log::warn!("曲终重播失败:无法在 {:.0}ms 重建 BGM 流", ms);
        }
    }

    /// 重建音频管线(输出设备切换 / 看门狗判定管线死亡 / 无设备重试 /
    /// 启动首次开流)。**全异步**:设备解析与 WASAPI 开流在后台线程
    /// —— 设备刚消失/插入时这些 COM 调用可能长时间阻塞,发生在渲染
    /// 线程上就是整个壁纸卡死(此前"切设备后卡住再也回不来"的根源)。
    /// 旧管线同样移到后台线程销毁;构建结果经 UserEvent::AudioBuilt
    /// 回投,挂载时按期望音量重放并续播。单飞 + 序号:构建中目标不变
    /// 则等待,目标变了(用户刚切设备)作废在途结果重发。
    fn rebuild_audio(&mut self) {
        if self.we_enabled {
            return;
        }
        if self.audio_building && self.audio_building_for == self.audio_device {
            return;
        }
        self.audio_building = true;
        self.audio_build_at = Instant::now();
        self.audio_build_seq += 1;
        self.audio_building_for = self.audio_device.clone();
        let seq = self.audio_build_seq;
        let desired = self.audio_device.clone();
        let proxy = self.proxy.clone();
        // **旧管线保持在线继续出声**:新管线在后台建好(含插入窗口期的
        // 多次重试探测)才原子换管 —— 切换无缝,没有"先静音再找设备"
        // 的空窗。旧管线的下线发生在挂载新管线的那一刻(见 attach_audio)。
        log::info!(
            "[audio] 重建音频管线(设备:{})…",
            desired.as_deref().unwrap_or("<系统默认>")
        );
        std::thread::spawn(move || {
            // 目标恒解析为**具体端点**打开(指定 id 优先,失效/跟随默认时
            // 取当前默认)。绝不走 cpal 的默认设备哨兵 —— 它的 IAudioClient
            // 后台预激活在部分环境稳定触发 COM 公寓冲突(RPC_E_CHANGED_MODE,
            // 实测指定端点必成、默认哨兵必败即此因)。默认跟随由设备事件
            // 监听(DefaultChanged → 重建)驱动。
            //
            // **插入场景两个坑都在这兜**:刚插入的端点常短暂开不了流
            // (Activate 未就绪即失败);插入事件落在构建窗口时端点解析
            // 又取到旧值。故失败即快重试(200/400/600ms),且**每次重试
            // 重新解析**,重试期间新插入/新默认自然被下一轮吃到 —— 全程
            // 旧管线在播,用户无感。全部后台线程。
            let mut out = None;
            let mut resolved = None;
            for attempt in 0..4 {
                let (target, id) = crate::audio::resolve_target(desired.as_deref());
                resolved = id;
                out = AudioOut::new(target);
                if out.is_some() {
                    break;
                }
                if attempt < 3 {
                    std::thread::sleep(Duration::from_millis(200 * (attempt as u64 + 1)));
                }
            }
            match &resolved {
                Some(id) => log::info!("[audio] 目标端点:{id}"),
                None => log::warn!("[audio] 无可用输出端点(指定失效且无默认)"),
            }
            let _ = proxy.send_event(UserEvent::AudioBuilt { seq, out });
        });
    }

    /// AudioBuilt 回投:**原子换管** —— 新管线在后台完整建好(含插入
    /// 窗口期的多次重试)的这一刻,旧管线才下线(后台销毁,不占渲染
    /// 线程),全程旧管线持续出声,切换无缝。期望音量重放 + 续播。
    fn attach_audio(&mut self, seq: u64, mut out: Option<AudioOut>) {
        if self.we_enabled || seq != self.audio_build_seq || !self.audio_building {
            log::info!("[audio] 丢弃过期的音频构建结果(seq {seq})");
            std::thread::spawn(move || drop(out));
            return;
        }
        self.audio_building = false;
        self.audio_watch = (f64::NEG_INFINITY, None);
        if let Some(o) = &mut out {
            o.set_master(self.vol_master);
            o.set_volume(self.vol_bgm);
            o.set_hits_volume(self.vol_hits);
        }
        log::info!(
            "[audio] 音频管线就绪({}),换管",
            if out.is_some() { "设备已打开" } else { "无可用设备,静音播放" }
        );
        // 换管:旧管线此刻下线(后台销毁 —— WASAPI 拆流可能阻塞)
        let old = self.audio.take();
        self.audio = out;
        std::thread::spawn(move || drop(old));
        self.resume_audio_tail();
    }

    /// 系统设备事件(去抖后)的决策。kira 恒按**具体端点**打开(见
    /// rebuild_audio),默认跟随由本监听驱动:
    /// - **跟随默认**:默认设备变化(含拔出后落到新默认)→ 立即重建;
    /// - **指定设备**:该设备失活 → 重建(回退默认);恢复 → 重建(切回)。
    fn on_device_events(&mut self, evs: &[crate::audio::AudioDeviceEvent]) {
        use crate::audio::AudioDeviceEvent;
        if self.we_enabled {
            return;
        }
        if self.audio.is_none() {
            if !self.audio_building {
                log::info!("[audio] 设备事件:尝试(重)开音频");
                self.rebuild_audio();
            }
            return;
        }
        match self.audio_device.clone() {
            None => {
                let changed = evs
                    .iter()
                    .any(|e| matches!(e, AudioDeviceEvent::DefaultChanged(_)));
                if changed {
                    log::info!("[audio] 设备事件:默认输出设备变化,跟随切换");
                    self.rebuild_audio();
                }
            }
            Some(id) => {
                let hit = evs.iter().any(|e| match e {
                    AudioDeviceEvent::DeviceActive(x) | AudioDeviceEvent::DeviceGone(x) => {
                        *x == id
                    }
                    _ => false,
                });
                if hit {
                    log::info!("[audio] 设备事件:指定设备状态变化,重建(失效回退默认/恢复切回)");
                    self.rebuild_audio();
                }
            }
        }
    }

    /// 音频重建/恢复后的续播尾巴:BGM 从当前进度重启;**非播放态也要
    /// 重建并立即置回暂停** —— 否则句柄为空,之后 Resume 对着空 BGM
    /// 恢复就是无声死路(无设备期曲目自由走完关掉 playing 的场景)。
    fn resume_audio_tail(&mut self) {
        if self.game.is_none() || self.audio_pending || self.audio_path.is_none() {
            return;
        }
        self.revive_bgm_at(self.clock.t);
        if self.clock.playing {
            // 重建耗时不计入墙钟 dt
            self.clock.wall_at = None;
        } else if let Some(out) = &mut self.audio {
            out.pause(0.0);
        }
    }

    /// 旧渲染会话退场:先渲染一帧清屏色(不留上一曲残影),再拆 GPU 会话。
    /// 窗口/桌面挂接保留复用。
    fn clear_old_render(&mut self) {
        if let Some(surf) = &mut self.surf {
            self.list.clear();
            self.list.finish();
            surf.render(&self.list, CLEAR);
        }
        // 窗口和 SurfaceRenderer 留下复用。每首重建 wgpu Instance / 设备
        // 是连续切歌越来越卡的主要来源。
        self.sb_layer = None;
        self.atlas = None;
        self.fonts = None;
        self.scene = None;
    }

    /// 当前是否应渲染:播放器模式恒不渲染;WE 联动模式切走必停,暂停按 render_mode 决定是否拆窗;
    /// 独立模式下 AutoPause/FsSleep 在桌面被完全遮挡(迟滞确认)时拆除渲染会话。
    fn render_desired(&self) -> bool {
        if self.we_enabled {
            return !self.render_mode.pure()
                && self.we_active
                && !(self.we_paused && self.render_mode.drops_render_on_cover());
        }
        !self.render_mode.pure() && !(self.render_mode.drops_render_on_cover() && self.covered)
    }

    /// 按期望状态无缝切换渲染(音频/时钟/曲目全程不动):
    /// - 需要:同步重建(storyboard/图集/GPU,可能数秒;恢复场景音频
    ///   一直在播,构建期间画面保持清屏,完成后接管);
    /// - 不需要:拆会话省电。
    fn sync_render(&mut self, event_loop: &ActiveEventLoop) {
        if self.game.is_none() {
            return;
        }
        if self.render_desired() {
            if self.surf.is_none() {
                self.rebuild_render(event_loop);
            }
        } else if self.surf.is_some() || self.window.is_some() {
            self.drop_render_session();
        }
    }

    /// 暂停淡出的统一时长(Wallpaper Engine 式快速过渡:
    /// 仅防爆音,不拖泥带水;受"淡入淡出"设置控制;循环音同)。
    fn fade_swap_ms(&self) -> f64 {
        if self.fade_audio { 500.0 } else { 0.0 }
    }

    /// 恢复/起播的淡入时长:比淡出短——回来要干脆,防爆音 250ms 足够
    /// (受"淡入淡出"设置控制;循环音同)。
    fn fade_in_ms(&self) -> f64 {
        if self.fade_audio { 250.0 } else { 0.0 }
    }

    /// 遮挡触发的播放暂停(与手动 Pause 同一动作;游戏全屏场景)。
    fn cover_pause_playback(&mut self) {
        log::info!("[render] 遮挡暂停播放");
        self.clock.playing = false;
        let fade = self.fade_swap_ms();
        if let Some(out) = &mut self.audio {
            out.pause(fade);
        }
        let tween = kira::Tween {
            duration: std::time::Duration::from_secs_f64(fade.max(0.0) / 1000.0),
            ..kira::Tween::default()
        };
        for (_, _, h) in self.loop_playbacks.iter_mut() {
            h.pause(tween);
        }
        self.send_status();
    }

    /// 遮挡恢复:FsSleep 先重建渲染会话(数秒),就绪后再续播 ——
    /// 画面与音乐同时回来,没有"黑屏放歌"的窗口期。
    fn cover_resume_playback(&mut self, event_loop: &ActiveEventLoop) {
        if self.render_mode.drops_render_on_cover() {
            self.sync_render(event_loop);
        }
        // 用户手动暂停:一切自动恢复不得越过(渲染会话照常重建,画面
        // 停在暂停帧,音乐/音效保持静默)
        if self.user_paused {
            log::info!("[render] 遮挡恢复:用户已手动暂停,不续播");
            return;
        }
        log::info!("[render] 遮挡恢复播放");
        if self.game.is_some() {
            self.clock.playing = true;
            self.clock.wall_at = None;
            let fade = self.fade_in_ms();
            if let Some(out) = &mut self.audio {
                out.resume(fade);
            }
            let tween = kira::Tween {
                duration: std::time::Duration::from_secs_f64(fade.max(0.0) / 1000.0),
                ..kira::Tween::default()
            };
            for (_, _, h) in self.loop_playbacks.iter_mut() {
                h.resume(tween);
            }
            self.send_status();
        }
    }

    /// 拆除渲染会话(窗口 + GPU),保留曲目/音频/时钟/音效 —— 暂停渲染
    /// 省电的核心。窗口先置 None 再丢弃 Arc:Destroyed 事件到达时看到
    /// window 已空,不会触发"被外部销毁"的重挂流程。
    fn drop_render_session(&mut self) {
        self.sb_layer = None;
        if let Some(mut surf) = self.surf.take() {
            surf.detach_surface();
        }
        self.atlas = None;
        self.fonts = None;
        self.scene = None;
        self.window = None;
        #[cfg(windows)]
        if let Some(c) = self.we_container.take() {
            win::destroy_we_container(c.container, c.shell_parent);
            self.host = None;
        } else if let Some(host) = self.host.take() {
            win::refresh_parent(host.parent);
        }
        #[cfg(not(windows))]
        {
            self.host = None;
        }
        self.measured_fps = 0;
        self.frame_count = 0;
        log::info!("[render] 暂停(音乐 + 音效继续)");
        // GPU 会话拆掉后堆里全是死页(图集/字体/GPU staging 的高水位残留),
        // 修剪工作集把 RAM 还给系统(实测 266MB → 个位数 MB)
        win::trim_working_set();
        self.send_status();
    }

    /// 同步重建渲染会话(暂停/纯净恢复路径):复用保留的谱面来源,
    /// 零文件重读;音频/时钟全程不动,构建期间画面保持清屏。
    /// 失败保持无渲染态(音频继续)。
    fn rebuild_render(&mut self, event_loop: &ActiveEventLoop) {
        if !self.render_desired() {
            return;
        }
        let Some(game) = self.game.clone() else { return };
        let Some(mut skin) = self.skin.take() else { return };
        // 会话重建(遮挡恢复等):按当前播放头预热视频管道,恢复后画面
        // 从正确位置继续(warm ffmpeg 首帧 ~0.3s,在重建阻塞预算内)
        let result = self.build_render_session(event_loop, &game, &mut skin, self.clock.t);
        self.skin = Some(skin);
        match result {
            Ok(session) => {
                self.adopt_render_session(session);
                if self.upscale != osu_replay_render::UpscaleMode::Off {
                    self.hot_swap_bg_upscale(self.upscale);
                }
                self.clock.note_stall();
                log::info!("[render] 会话就绪(播放未中断)");
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }
            Err(e) => {
                if !e.is_empty() {
                    log::warn!("[render] 会话重建失败(渲染保持停用,音频继续): {e}");
                    self.out.send(&Event::Error { message: e });
                }
            }
        }
        win::trim_working_set();
    }

    fn ensure_window_for_load(&mut self, event_loop: &ActiveEventLoop) -> Result<(), String> {
        if !self.render_desired() {
            return Err(String::new());
        }
        let need_window = if self.is_kde_output() {
            self.host.is_none()
        } else {
            self.window.is_none()
        };
        if need_window {
            if let Err(e) = self.create_window(event_loop) {
                if !e.is_empty() {
                    log::error!("[window] {e}");
                }
                return Err(e);
            }
        } else {
            // 复用已有窗口时也要把窗口挪到最新的目标显示器并同步 self.desk,
            // 否则切屏后再 Load 仍按旧显示器位置与尺寸渲染。
            self.apply_monitor_layout(event_loop, false);
            // Windows DX12 Flip 模式下,同一 HWND 不能用新 Device 建第二个 SwapChain
            // (会报 E_ACCESSDENIED 0x80070005)。场景分辨率变化或拷贝/普通模式切换
            // 需要重建 Sink 时,先完整释放旧会话与旧 HWND,再用新窗口重建。
            #[cfg(windows)]
            if !self.window_is_debug() {
                let want_dup = self.wants_duplicate_sink();
                let want_scene = self.desired_scene_size();
                if self.surf.as_ref().is_some_and(|s| {
                    matches!(s, Sink::Duplicate(_)) != want_dup || s.scene_size() != want_scene
                }) {
                    self.drop_render_session();
                    if let Err(e) = self.create_window(event_loop) {
                        if !e.is_empty() {
                            log::error!("[window] {e}");
                        }
                        return Err(e);
                    }
                }
            }
        }
        Ok(())
    }

    fn current_render_target(&self) -> Result<Target, String> {
        #[cfg(target_os = "linux")]
        if self.is_kde_output() {
            return Ok(Target::Shm);
        }
        let (raw_display, raw_window) = self.raw_handles()?;
        #[cfg(not(target_os = "linux"))]
        if self.wants_duplicate_sink() {
            let monitors = self
                .host
                .map(|h| win::monitor_rects_in_parent(h.parent))
                .unwrap_or_default();
            return Ok(Target::Duplicate {
                raw_display,
                raw_window,
                monitors,
            });
        }
        Ok(Target::Window { raw_display, raw_window })
    }

    /// 构建渲染会话(窗口 + storyboard + 图集 + GPU)。调用前需已清掉旧
    /// GPU 会话(clear_old_render)。纯音频模式下不应调用。
    /// `start_ms` = 起播时刻(新载入 = Load.start;会话重建 = 当前播放
    /// 头),视频管道预热按它定位。
    fn build_render_session(
        &mut self,
        event_loop: &ActiveEventLoop,
        game: &game::GameData,
        skin: &mut skin::ResolvedSkin,
        start_ms: f32,
    ) -> Result<RenderSession, String> {
        self.ensure_window_for_load(event_loop)?;
        let target = self.current_render_target()?;
        let atlas_max = self.atlas_limit();
        let existing_surf = self.surf.take();
        let Some(source) = self.source.as_ref() else {
            self.surf = existing_surf;
            return Err("会话缺谱面来源".into());
        };
        prep_render_session(
            game,
            skin,
            source,
            target,
            self.desk,
            self.hud_options(),
            self.hit_animations,
            self.kiai_flash,
            self.break_lighten,
            self.cursor_on,
            self.cursor_size,
            self.snaking_in,
            self.snaking_out,
            self.cursor_trail,
            self.cursor_ripples,
            self.gameplay_hidden,
            self.bg_opacity,
            self.sb_enabled,
            self.video_enabled,
            self.hd_on,
            self.fl_on,
            self.ffmpeg_bin.as_deref(),
            self.ffprobe_bin.as_deref(),
            self.upscale,
            start_ms,
            existing_surf,
            atlas_max,
        )
    }

    /// 渲染会话接管(字段整体替换,丢旧的会释放其 GPU 资源)。
    fn adopt_render_session(&mut self, mut session: RenderSession) {
        session.surf.resize(self.desk.0, self.desk.1);
        self.surf = Some(session.surf);
        self.sb_layer = session.sb_layer;
        self.sb_samples = session.sb_samples;
        self.stop_sb_samples();
        self.sb_sample_cursor = 0;
        self.atlas = Some(session.atlas);
        self.fonts = Some(session.fonts);
        self.scene = Some(session.scene);
        self.scene_size = session.scene_size;
        self.send_status();
    }

    /// 当前是否为调试窗口形态(--preview 或调试设置/兜底):不挂桌面层,
    /// 常规可调窗口。窗口生命周期与遮挡检测等分支共用。
    fn window_is_debug(&self) -> bool {
        self.preview_size.is_some() || self.debug_window
    }

    /// 当前窗口的原始句柄(wgpu surface 用)。
    fn raw_handles(
        &self,
    ) -> Result<
        (raw_window_handle::RawDisplayHandle, raw_window_handle::RawWindowHandle),
        String,
    > {
        use raw_window_handle::{HasDisplayHandle, HasWindowHandle};
        let window = self.window.as_ref().ok_or("无壁纸窗口")?;
        let display = window
            .display_handle()
            .map_err(|e| format!("display handle: {e}"))?
            .as_raw();
        let window = window
            .window_handle()
            .map_err(|e| format!("window handle: {e}"))?
            .as_raw();
        Ok((display, window))
    }

    /// 创建壁纸窗口(隐藏)→ 附加桌面(attach 内部完成布局探测/撑开/定位)。
    /// GPU 会话在 Load 时创建。
    /// 预览模式(--preview):跳过桌面附加,开常规带边框、可自由调整大小
    /// 的窗口,初始尺寸即参数值;host 为 None,遮挡检测/桌面尺寸跟随
    /// 随之停用(见 about_to_wait)。
    ///
    /// **终极兜底**:桌面挂接彻底失败(attach 三轮重试全拒)时不再报错
    /// 退出 —— 销毁无装饰的暗窗,改开调试窗口继续播放,并上报一次性
    /// 提示;设置里的"调试窗口"开关可主动选择该形态。
    /// 当前是否处于 Windows 多屏拷贝模式(非调试窗口)。
    fn wants_duplicate_sink(&self) -> bool {
        cfg!(windows)
            && !self.window_is_debug()
            && win::is_duplicate_mode(self.monitor_device.as_deref())
    }

    /// 按当前目标显示器配置(`monitor_device` 优先,缺省落到主屏;跨屏/拷贝返回 None)解析物理 bounds。
    fn resolved_monitor_bounds(&self) -> Option<win::MonitorBounds> {
        win::resolve_monitor_bounds(self.monitor_device.as_deref(), self.monitor)
    }

    /// 当前模式对应的内部场景渲染分辨率:保留目标显示器原宽高比,长边封顶 2560;
    /// 拷贝模式取各在线显示器 scene_size 的最大者,保证最高分辨率屏原生清晰。
    fn desired_scene_size(&self) -> (u32, u32) {
        #[cfg(windows)]
        if self.wants_duplicate_sink() {
            if let Some(host) = self.host {
                let rects = win::monitor_rects_in_parent(host.parent);
                if let Some(best) = rects
                    .iter()
                    .map(|&(_, _, w, h)| scene_size(w, h))
                    .max_by_key(|&(w, h)| (w as u64) * (h as u64))
                {
                    return best;
                }
            }
        }
        scene_size(self.desk.0, self.desk.1)
    }

    /// 同步已有壁纸窗口到当前目标显示器(切屏 / 跨屏 / 拷贝 / 显示器热插拔 / 分辨率变化)。
    /// `allow_rebuild`: 是否在场景内部分辨率或输出形态变化时原地无缝重建渲染会话(不打断音频)。
    fn apply_monitor_layout(&mut self, event_loop: &ActiveEventLoop, allow_rebuild: bool) {
        if self.window_is_debug() {
            return;
        }
        #[cfg(windows)]
        if let Some(mut host) = self.host {
            let target_bounds = self.resolved_monitor_bounds();
            let desired = win::target_rect_in_parent(host.parent, target_bounds);
            let current = win::child_rect_in_parent(host.child, host.parent);
            self.refresh_hz = win::monitor_refresh_hz_for(self.monitor_device.as_deref()).max(1);
            let (px, py, dw, dh) = desired;
            let want_dup = self.wants_duplicate_sink();
            let dup_rects = if want_dup {
                win::monitor_rects_in_parent(host.parent)
            } else {
                Vec::new()
            };
            let want_scene = if want_dup {
                dup_rects
                    .iter()
                    .map(|&(_, _, w, h)| scene_size(w, h))
                    .max_by_key(|&(w, h)| (w as u64) * (h as u64))
                    .unwrap_or_else(|| scene_size(dw.max(1), dh.max(1)))
            } else {
                scene_size(dw.max(1), dh.max(1))
            };
            let sink_kind_changed = self
                .surf
                .as_ref()
                .is_some_and(|s| matches!(s, Sink::Duplicate(_)) != want_dup);
            let scene_changed = self
                .surf
                .as_ref()
                .is_some_and(|s| s.scene_size() != want_scene);
            let rects_changed = want_dup
                && self
                    .surf
                    .as_ref()
                    .is_some_and(|s| s.viewports() != Some(dup_rects.as_slice()));
            let geom_changed = dw > 0 && dh > 0 && (current != Some(desired) || self.desk != (dw, dh));

            if allow_rebuild && self.surf.is_some() && (sink_kind_changed || scene_changed) {
                log::info!(
                    "[monitor] 重建壁纸会话: dup={want_dup} scene={:?}→{:?} target=({px},{py},{dw}×{dh}) device={:?}",
                    self.scene_size,
                    want_scene,
                    self.monitor_device
                );
                self.drop_render_session();
                self.rebuild_render(event_loop);
                return;
            }
            if geom_changed || rects_changed {
                if geom_changed {
                    log::info!(
                        "[monitor] 调整壁纸窗口: current={current:?} → target=({px},{py},{dw}×{dh}) device={:?}",
                        self.monitor_device
                    );
                    let (nw, nh) = if let (Some(mut c), Some(win_arc)) = (self.we_container, &self.window) {
                        let child_hwnd = win::window_hwnd(win_arc).unwrap_or_default();
                        let sz = win::fill_we_container(c.container, child_hwnd, c.shell_parent, target_bounds);
                        c.width = sz.0.max(1);
                        c.height = sz.1.max(1);
                        self.we_container = Some(c);
                        sz
                    } else {
                        win::fill_parent(host.child, host.parent, target_bounds)
                    };
                    host.width = nw.max(1);
                    host.height = nh.max(1);
                    self.host = Some(host);
                    self.desk = (host.width, host.height);
                }
                if let Some(surf) = &mut self.surf {
                    if want_dup {
                        surf.set_viewports(dup_rects);
                    }
                    surf.resize(self.desk.0, self.desk.1);
                }
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }
        }
        #[cfg(target_os = "linux")]
        if self.is_kde_output() {
            let target_bounds = self.resolved_monitor_bounds();
            let host = win::host_of(target_bounds);
            self.refresh_hz = win::refresh_hz(target_bounds).max(1);
            let new_desk = (host.width.max(1), host.height.max(1));
            self.host = Some(host);
            if new_desk != self.desk {
                log::info!(
                    "[monitor] KDE 目标输出尺寸变化: {}×{} → {}×{}",
                    self.desk.0,
                    self.desk.1,
                    new_desk.0,
                    new_desk.1
                );
                self.desk = new_desk;
                if allow_rebuild && self.surf.is_some() {
                    if scene_size(self.desk.0, self.desk.1) != self.scene_size {
                        self.rebuild_render(event_loop);
                    } else if let Some(surf) = &mut self.surf {
                        surf.resize(self.desk.0, self.desk.1);
                    }
                } else if let Some(surf) = &mut self.surf {
                    surf.resize(self.desk.0, self.desk.1);
                }
            }
        }
    }

    fn create_window(&mut self, event_loop: &ActiveEventLoop) -> Result<(), String> {
        let target_bounds = self.resolved_monitor_bounds();
        // ---- Linux KDE 壁纸插件形态:不建窗口,离屏渲染 + 共享内存发布 ----
        #[cfg(target_os = "linux")]
        if self.is_kde_output() {
            let host = win::host_of(target_bounds);
            self.host = Some(host);
            self.window = None;
            self.desk = (host.width.max(1), host.height.max(1));
            self.refresh_hz = win::refresh_hz(target_bounds).max(1);
            log::info!("[kde] 目标屏刷新率 {} Hz", self.refresh_hz);
            log::info!(
                "KDE 壁纸插件模式就绪:{}×{}(画面由 plasmashell 壁纸 item 显示)",
                self.desk.0,
                self.desk.1
            );
            self.out.send(&Event::Ready {
                width: self.desk.0,
                height: self.desk.1,
                refresh_hz: self.refresh_hz,
            });
            return Ok(());
        }

        // Linux 非 KDE 环境:没有 Plasma containment 可挂,退回调试窗口
        // (layer-shell 在 KWin 上会盖住桌面图标,不做默认)。
        #[cfg(target_os = "linux")]
        if !self.window_is_debug() {
            log::warn!("[window] 无 KDE 壁纸插件,退回调试窗口播放");
            self.debug_window = true;
            self.out.send(&Event::Error {
                message: "未启用 KDE Plasma 壁纸插件,已退回调试窗口播放".into(),
            });
        }

        #[cfg(windows)]
        if !self.window_is_debug() {
            // ---- WE 共存双层容器形态:WorkerW[0] AriaWeHost(ex=0x82800A0) -> winit DX12 子窗口 ----
            if self.we_enabled {
                match win::create_we_host_container(target_bounds) {
                    Ok(c) => {
                        let mut attrs = WindowAttributes::default()
                            .with_title("aria wallpaper")
                            .with_decorations(false)
                            .with_resizable(false)
                            .with_visible(true)
                            .with_inner_size(PhysicalSize::new(c.width, c.height))
                            .with_no_redirection_bitmap(true);
                        if let Some(parent) = win::hwnd_raw(c.container) {
                            attrs = unsafe { attrs.with_parent_window(Some(parent)) };
                        }
                        match event_loop.create_window(attrs) {
                            Ok(window) => {
                                let window = Arc::new(window);
                                let hwnd = win::window_hwnd(&window).map_err(|e| format!("{e}"))?;
                                win::seal_we_child(hwnd, c.container, c.width, c.height);
                                self.we_container = Some(c);
                                self.host = Some(win::WallpaperHost {
                                    parent: c.shell_parent,
                                    child: c.container,
                                    width: c.width,
                                    height: c.height,
                                });
                                self.window = Some(window);
                                self.wall_hwnd = Some(c.container);
                                self.desk = (c.width, c.height);
                                self.refresh_hz =
                                    win::monitor_refresh_hz_for(self.monitor_device.as_deref()).max(1);
                                log::info!(
                                    "[attach] WE 双层壁纸窗口就绪: {}×{} {}Hz container={:?} child={:?}",
                                    self.desk.0,
                                    self.desk.1,
                                    self.refresh_hz,
                                    c.container.0,
                                    hwnd.0
                                );
                                self.out.send(&Event::Ready {
                                    width: self.desk.0,
                                    height: self.desk.1,
                                    refresh_hz: self.refresh_hz,
                                });
                                return Ok(());
                            }
                            Err(e) => {
                                log::warn!("[attach] 创建 WE 子窗口失败，回退常规挂接: {e}");
                                win::destroy_we_container(c.container, c.shell_parent);
                            }
                        }
                    }
                    Err(e) => {
                        log::warn!("[attach] 创建 WE 双层容器失败，回退常规挂接: {e}");
                        if win::is_low_integrity() {
                            return Err("当前进程处于低完整性级别(Low Integrity)，Windows 禁止附加到桌面层，请将 aria.exe 移出受限目录后运行".into());
                        }
                    }
                }
            }
            // ---- 壁纸形态:隐藏无装饰窗口 → 挂桌面 ----
            let (init_w, init_h) = target_bounds
                .map(|(_, _, w, h)| (w.max(1), h.max(1)))
                .or_else(win::virtual_desktop_size)
                .unwrap_or((2560, 1440));
            let mut attrs = WindowAttributes::default()
                .with_title("aria wallpaper")
                .with_decorations(false)
                .with_resizable(false)
                .with_visible(false)
                .with_inner_size(PhysicalSize::new(init_w, init_h))
                .with_no_redirection_bitmap(true);
            if let Some(parent) = win::progman_raw_parent() {
                attrs = unsafe { attrs.with_parent_window(Some(parent)) };
            }
            let window = event_loop.create_window(attrs).map_err(|e| {
                if win::is_low_integrity() {
                    "当前进程处于低完整性级别(Low Integrity)，Windows 禁止附加到桌面层，请将 aria.exe 移出受限目录后运行".to_string()
                } else {
                    format!("创建壁纸窗口失败: {e}")
                }
            })?;
            let window = Arc::new(window);
            let hwnd = win::window_hwnd(&window).map_err(|e| format!("{e}"))?;
            let host = win::attach(hwnd, target_bounds);
            if host.width > 0 && host.height > 0 {
                self.host = Some(host);
                self.window = Some(window);
                self.wall_hwnd = Some(hwnd);
                self.desk = (host.width, host.height);
                // set_visible 会重写 GWL_STYLE/EXSTYLE,清掉 WS_CHILD 和
                // WS_EX_LAYERED。必须在它之后再封一次,GPU surface 才建在
                // 桌面真正会合成的那层窗口上。
                // 忽略鼠标:winit 会因此带上 WS_EX_LAYERED。事后自己 SetWindowLong
                // 会被下一次样式刷新清掉,raised desktop 就不合成。
                self.window.as_ref().unwrap().set_visible(true);
                let sealed = win::reattach(hwnd, target_bounds);
                if sealed.width > 0 && sealed.height > 0 {
                    self.host = Some(sealed);
                    self.desk = (sealed.width, sealed.height);
                } else {
                    log::warn!("[attach] 显示后重新封样式失败,壁纸可能不可见");
                }
                win::show_no_activate(hwnd);
                let hit = self.window.as_ref().unwrap().set_cursor_hittest(false);
                self.refresh_hz =
                    win::monitor_refresh_hz_for(self.monitor_device.as_deref()).max(1);
                log::info!(
                    "窗口就绪,已附加桌面: {}×{} {}Hz layered_hittest={hit:?} ex={:#x}",
                    self.desk.0,
                    self.desk.1,
                    self.refresh_hz,
                    win::ex_style(hwnd)
                );
                self.out.send(&Event::Ready {
                    width: self.desk.0,
                    height: self.desk.1,
                    refresh_hz: self.refresh_hz,
                });
                return Ok(());
            }
            // 挂接失败 → 调试窗口兜底:暗窗作废,改走下方常规窗口分支
            log::warn!("[attach] 桌面挂接失败,退回调试窗口模式继续播放");
            self.out.send(&Event::Error {
                message: "桌面壁纸层不可用,已退回调试窗口播放(设置 → 画面 → 调试窗口可控制)".into(),
            });
            self.debug_window = true;
            drop(window); // 无装饰暗窗销毁,不与调试窗口并存
        }

        // ---- 调试窗口形态(--preview / 调试开关 / 挂接失败兜底) ----
        #[cfg(windows)]
        {
            self.refresh_hz = win::monitor_refresh_hz().max(1);
        }
        #[cfg(target_os = "linux")]
        {
            self.refresh_hz = win::refresh_hz(self.monitor).max(1);
        }
        let (w, h) = self.preview_size.unwrap_or((1280, 720));
        let attrs = WindowAttributes::default()
            .with_title("aria debug window")
            .with_decorations(true)
            .with_resizable(true)
            .with_visible(false)
            .with_inner_size(PhysicalSize::new(w.max(1), h.max(1)));
        let window = event_loop
            .create_window(attrs)
            .map_err(|e| format!("创建调试窗口失败: {e}"))?;
        let window = Arc::new(window);
        #[cfg(windows)]
        let hwnd = win::window_hwnd(&window).map_err(|e| format!("{e}"))?;
        self.host = None;
        self.window = Some(window);
        #[cfg(windows)]
        {
            self.wall_hwnd = Some(hwnd);
        }
        self.desk = (w.max(1), h.max(1));
        self.window.as_ref().unwrap().set_visible(true);
        log::info!("窗口就绪(调试窗口): {}×{}", self.desk.0, self.desk.1);
        self.out.send(&Event::Ready {
            width: self.desk.0,
            height: self.desk.1,
            refresh_hz: self.refresh_hz,
        });
        Ok(())
    }

    /// 丢弃窗口与 GPU 会话,回到桌面空闲态。
    fn destroy_state(&mut self) {
        self.load_seq = self.load_seq.wrapping_add(1);
        self.cancel_gen.fetch_add(1, Ordering::SeqCst);
        self.sb_layer = None;
        if let Some(mut surf) = self.surf.take() {
            surf.detach_surface();
        }
        self.window = None;
        #[cfg(windows)]
        if let Some(c) = self.we_container.take() {
            win::destroy_we_container(c.container, c.shell_parent);
            self.host = None;
        } else if let Some(host) = self.host.take() {
            win::refresh_parent(host.parent);
            if !self.we_enabled {
                win::refresh_desktop();
            }
        }
        #[cfg(not(windows))]
        {
            self.host = None;
        }
        self.scene = None;
        self.game = None;
        self.atlas = None;
        self.fonts = None;
        self.skin = None;
        self.source = None;
        self.audio_path = None;
        self.hs_events = Vec::new();
        self.hs_sounds = HashMap::new();
        self.hs_cursor = 0;
        self.stop_sb_samples();
        self.sb_sample_cursor = 0;
        self.loop_events = Vec::new();
        self.hs_slots = Vec::new();
        self.stop_loops();
        if let Some(out) = &mut self.audio {
            out.stop();
        }
    }

    /// 音效时间轴位置(时钟 + 偏移):所有音效触发/循环音/播放头重置共用,
    /// 保证偏移全局一致。
    fn hs_time(&self) -> f64 {
        self.clock.t as f64 + self.audio_offset_ms as f64
    }

    /// 停掉所有在播 SB 采样句柄(seek/切歌;语音不该拖到新位置)。
    fn stop_sb_samples(&mut self) {
        for mut h in self.sb_sample_handles.drain(..) {
            let _ = h.stop(kira::Tween::default());
        }
    }

    /// 打击音效推进:播放头跨过的事件即触发,随后更新循环音。
    fn fire_hitsounds(&mut self) {
        let t = self.hs_time();
        if let Some(out) = &mut self.audio {
            loop {
                let Some(event) = self.hs_events.get(self.hs_cursor).cloned() else { break };
                if event.time > t {
                    break;
                }
                out.fire(&self.hs_sounds, &event);
                self.hs_cursor += 1;
            }
        }
        // SB 采样(tutorial 语音):同一时钟跨过即触发;先回收已播完句柄
        self.sb_sample_handles.retain(|h| {
            !matches!(h.state(), kira::sound::PlaybackState::Stopped)
        });
        if let Some(out) = &mut self.audio {
            loop {
                let Some(&(time, volume, _)) = self.sb_samples.get(self.sb_sample_cursor) else { break };
                if time as f64 > t {
                    break;
                }
                let v = (volume / 100.0).clamp(0.0, 1.0) * out.hits_volume();
                if v > 0.0 {
                    let mut d = self.sb_samples[self.sb_sample_cursor].2.clone();
                    d.settings = kira::sound::static_sound::StaticSoundSettings::new()
                        .volume(crate::audio::amplitude_to_decibels(v));
                    if let Some(h) = out.play_effect(d) {
                        self.sb_sample_handles.push(h);
                    }
                }
                self.sb_sample_cursor += 1;
            }
        } else {
            self.sb_sample_cursor = self.sb_sample_cursor.max(
                self.sb_samples.partition_point(|(t0, _, _)| *t0 as f64 <= t),
            );
        }
        if self.audio.is_none() {
            // 无音频设备也要推进游标,恢复后不至于补播爆音
            self.hs_cursor = self.hs_cursor.max(
                self.hs_events.partition_point(|e| e.time <= t),
            );
        }
        self.update_loops();
    }

    /// 循环音推进:进 run 起播、区间内随参数
    /// 调整、离 run 停播。kira 声音归混音器所有,必须显式 stop。
    fn update_loops(&mut self) {
        if self.loop_events.is_empty() || !self.clock.playing {
            return;
        }
        let t = self.hs_time();
        let hits_on = self.audio.as_ref().map(|a| a.hits_volume() > 0.0).unwrap_or(false);
        if !hits_on {
            self.stop_loops();
            return;
        }
        // `OsuSkinConfiguration.SpinnerFrequencyModulate` (默认 true):
        // 设为 0 时锁定原速(1.0x),不随转盘进度升调。
        let freq_modulate = self
            .skin
            .as_ref()
            .and_then(|s| {
                osu_replay_render::skin::Skin::get_config(
                    s,
                    osu_replay_render::skin::SkinLookup::Generic(
                        "SpinnerFrequencyModulate".into(),
                    ),
                )
            })
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let mut active: Vec<(usize, usize)> = Vec::new();
        for (i, event) in self.loop_events.iter().enumerate() {
            if let Some(run) = event.run_at(t) {
                active.push((i, run));
            }
        }
        let mut stale: Vec<usize> = Vec::new();
        for (idx, (i, run, handle)) in self.loop_playbacks.iter_mut().enumerate() {
            match active.iter().find(|(ai, _)| *ai == *i) {
                Some((_, arun)) if *arun == *run => {
                    // 参数微更新
                    let event = &self.loop_events[*i];
                    let Some(game) = self.game.as_ref() else { continue };
                    let (rate, amp, pan_x) = event.params_at(*run, t, freq_modulate, game);
                    let vol = self.audio.as_ref().map(|a| a.hits_volume()).unwrap_or(0.8);
                    let tween = kira::Tween::default();
                    handle.set_playback_rate(kira::PlaybackRate(rate), tween);
                    handle.set_volume(
                        crate::audio::amplitude_to_decibels(amp as f32 * vol),
                        tween,
                    );
                    handle.set_panning(kira::Panning(crate::audio::osu_panning(pan_x)), tween);
                }
                _ => {
                    handle.stop(kira::Tween::default());
                    stale.push(idx);
                }
            }
        }
        for idx in stale.into_iter().rev() {
            self.loop_playbacks.swap_remove(idx);
        }
        // 新 run 起播
        let Some(out) = &mut self.audio else { return };
        let vol = out.hits_volume();
        for (i, run) in active {
            if self.loop_playbacks.iter().any(|(pi, prun, _)| *pi == i && *prun == run) {
                continue;
            }
            let event = &self.loop_events[i];
            let Some(game) = self.game.as_ref() else { break };
            let (rate, amp, pan_x) = event.params_at(run, t, freq_modulate, game);
            let Some(data) = self.hs_sounds.get(&(event.slot(), event.layered)) else { continue };
            let mut data = data.clone();
            // 0 帧采样(ArgonPro 滑条循环是空文件)配 loop_region 会让
            // kira 音频线程死循环,跳过
            if data.frames.is_empty() {
                continue;
            }
            data.settings = kira::sound::static_sound::StaticSoundSettings::new()
                .loop_region(..)
                .playback_rate(kira::PlaybackRate(rate))
                .volume(crate::audio::amplitude_to_decibels(amp as f32 * vol))
                .panning(kira::Panning(crate::audio::osu_panning(pan_x)));
            if let Some(h) = out.play_effect(data) {
                self.loop_playbacks.push((i, run, h));
            }
        }
    }

    /// 皮肤热切换:只重建皮肤相关的资源 —— 重解皮肤目录、重打包图集
    /// (背景图重新解码,storyboard 槽位原尺寸重开;SB 层的 GPU 资源与
    /// 解析结果不动,每帧按新图集槽位区域合成)、`set_atlas` 热换 GPU
    /// 纹理、丢弃场景/HUD 的皮肤缓存、`Arc::get_mut` 原地重涂 combo 色、
    /// 音效采样表热换。谱面/判定/storyboard/音频/时钟全部保留:切换
    /// 只是那一帧晚到一次图集重打包,音乐不断。无渲染会话(纯音频/
    /// 未加载)时跳过 GPU 部分,只换皮肤与后续加载参数。
    /// 失败语义:皮肤目录解析失败、或此前有背景现在却解码失败时报错
    /// 并完全保持现状(热换前不做任何变更)。
    /// 只改 combo 着色开关:重涂物件颜色并丢掉皮肤色缓存。不重解皮肤、
    /// 不重打包图集。图集重建会在渲染线程上再探一次 GPU 上限,切换这个
    /// 开关时没必要,也会把画面卡住。
    fn recolor_combo(&mut self, force_colours: bool) {
        if let Some(load) = &mut self.last_load {
            load.force_colours = force_colours;
        }
        let Some(resolved) = self.skin.as_ref() else { return };
        if let Some(g) = self.game.as_mut().and_then(std::sync::Arc::get_mut) {
            game::apply_skin_combo_colours(g, resolved, force_colours);
        }
        if let Some(scene) = &mut self.scene {
            scene.invalidate_skin_cache();
        }
    }

    fn reswap_skin(&mut self, skin_path: Option<String>, force_colours: bool) {
        // ---- 前置解析(失败即返回,零副作用) ----
        let mut resolved = match skin::load_skin(skin_path.as_deref().map(std::path::Path::new)) {
            Ok(s) => s,
            Err(e) => {
                self.out.send(&Event::Error { message: format!("加载皮肤失败: {e}") });
                return;
            }
        };
        // 背景图:storyboard 接管时与原加载一致地跳过;否则重新解码。
        // 原会话有背景而现在解码失败 → 放弃热换(避免图集缺背景)。
        let sb_replaces = self.scene.as_ref().is_some_and(|s| s.sb_replaces_bg);
        let bg_name = self.game.as_ref().and_then(|g| g.map_background.clone());
        let want_bg = !sb_replaces && bg_name.is_some();
        let source = self.source.clone();
        let bg_image = if want_bg {
            bg_name.as_deref().and_then(|name| match source.as_ref() {
                Some(MapSource::Path { map_path }) => {
                    let cand = map_path
                        .parent()
                        .map(|d| d.join(name))
                        .unwrap_or_else(|| PathBuf::from(name));
                    cand.is_file().then_some(cand)
                }
                Some(MapSource::Virtual { files, .. }) => files.resolve(name),
                None => None,
            })
            .and_then(|cand| osu_replay_render::decode_image_file(&cand).ok())
        } else {
            None
        };
        if want_bg && bg_image.is_none() && self.scene.as_ref().is_some_and(|s| s.has_bg) {
            self.out.send(&Event::Error { message: "皮肤热切换中止:背景图重新解码失败".into() });
            return;
        }

        // ---- 以下开始变更 ----
        // last_load 先行:音效重换与后续重挂/重载都按新皮肤走。
        if let Some(load) = &mut self.last_load {
            load.skin = skin_path;
            load.force_colours = force_colours;
        }
        // combo 色:命令处理期间 self.game 是唯一持有者 → get_mut 原地
        // 重涂(零拷贝;有渲染会话时 build 路径的克隆早已释放)。
        if let Some(g) = self.game.as_mut().and_then(std::sync::Arc::get_mut) {
            game::apply_skin_combo_colours(g, &resolved, force_colours);
        }
        // GPU 会话存在:重打包图集并热换。
        if let Some(surf) = &mut self.surf {
            let (w, h) = self.scene_size;
            let sb_slot = (w.max(1) & !1, h.max(1) & !1);
            let slots = self.sb_layer.is_some().then(|| StoryboardSlots {
                width: sb_slot.0,
                height: sb_slot.1,
                foreground: self.scene.as_ref().is_some_and(|s| s.storyboard_fg),
            });
            let max_dim = osu_replay_render::render::Renderer::probe_max_texture_dimension_2d();
            let (mut atlas, fonts) = build_atlas_with_fonts(
                bg_image,
                Some(w as f32 / h.max(1) as f32),
                None,
                &mut resolved,
                max_dim,
                slots,
                self.font_overrides.as_ref(),
            );
            surf.set_atlas(&atlas);
            atlas.release_cpu_copy();
            self.atlas = Some(atlas);
            self.fonts = Some(fonts);
            if let Some(scene) = &mut self.scene {
                // 内置 Argon 皮肤在 osu_replay_render 中已统一只保留 Argon Pro
                // (刻意移除普通 Argon 分支);用户 legacy 皮肤由 ResolvedSkin 自动走 legacy 路径。
                scene.invalidate_skin_cache();
            }
        }
        self.skin = Some(resolved);
        self.reswap_hitsounds();
    }

    /// 谱面自带音效运行期热切换:按新开关状态重解析当前会话的全部槽位,
    /// 整表替换 `hs_sounds`。音乐/画面/进度/事件游标都不动 —— 音效槽位
    /// 的时间轴与开关无关。在播的一次性采样自然放完(<几百 ms);循环音
    /// 停掉,下一 tick(≤1 帧)用新采样原参数重启。两种开关状态的解析
    /// 结果各占一份缓存项,来回切换零重解。
    /// 超分模式热切换的 BG 部分:重新解码背景 → 新模式放大 → 重打包
    /// 图集热换(视频链由调用方先行热切)。无渲染会话、故事板接管背景
    /// 或解码失败时静默跳过 —— 音频/时钟/判定全程不动。
    fn hot_swap_bg_upscale(&mut self, mode: osu_replay_render::UpscaleMode) {
        let Some(surf) = &mut self.surf else { return };
        let device = surf.device().clone();
        let queue = surf.queue().clone();
        if self.scene.as_ref().is_some_and(|s| s.sb_replaces_bg) {
            return;
        }
        let Some(bg_name) = self.game.as_ref().and_then(|g| g.map_background.clone()) else {
            return;
        };
        let source = self.source.clone();
        let cand = match source.as_ref() {
            Some(MapSource::Path { map_path }) => map_path
                .parent()
                .map(|d| d.join(&bg_name))
                .unwrap_or_else(|| PathBuf::from(&bg_name)),
            Some(MapSource::Virtual { files, .. }) => match files.resolve(&bg_name) {
                Some(p) => p,
                None => return,
            },
            None => return,
        };
        let Some(img) = osu_replay_render::decode_image_file(&cand)
            .ok()
            .and_then(|i| osu_replay_render::upscale_bg(&device, &queue, Some(i), mode, self.scene_size))
        else {
            return;
        };
        let (w, h) = self.scene_size;
        let sb_slot = (w.max(1) & !1, h.max(1) & !1);
        let slots = self.sb_layer.is_some().then(|| StoryboardSlots {
            width: sb_slot.0,
            height: sb_slot.1,
            foreground: self.scene.as_ref().is_some_and(|s| s.storyboard_fg),
        });
        let max_dim = osu_replay_render::render::Renderer::probe_max_texture_dimension_2d();
        if let Some(skin) = self.skin.as_mut() {
            let (mut atlas, fonts) = build_atlas_with_fonts(
                Some(img),
                Some(w as f32 / h.max(1) as f32),
                None,
                skin,
                max_dim,
                slots,
                self.font_overrides.as_ref(),
            );
            log::info!(
                "超分热换({:?}): 图集重打包 {}x{}",
                mode,
                atlas.width,
                atlas.height
            );
            surf.set_atlas(&atlas);
            atlas.release_cpu_copy();
            self.atlas = Some(atlas);
            self.fonts = Some(fonts);
        }
    }

    fn reswap_hitsounds(&mut self) {
        if self.hs_slots.is_empty() {
            return;
        }
        let Some(load) = self.last_load.clone() else { return };
        let Some(skin) = self.skin.as_ref() else { return };
        let store: Option<Box<dyn osu_replay_render::hitsound::BeatmapSampleStore>> =
            if self.beatmap_hitsounds {
                match &self.source {
                    Some(MapSource::Path { map_path }) => map_path.parent().map(|dir| {
                        Box::new(osu_replay_render::hitsound::DirectorySampleStore::new(dir))
                            as Box<dyn osu_replay_render::hitsound::BeatmapSampleStore>
                    }),
                    Some(MapSource::Virtual { files, .. }) => Some(Box::new(VirtualSampleStore {
                        files: files.clone(),
                    })),
                    None => None,
                }
            } else {
                None
            };
        let slots = self.hs_slots.clone();
        let mut fresh = HashMap::new();
        {
            for (slot, layered) in &slots {
                if let Some(bytes) = resolve_slot_sample_shared(
                    &self.sample_cache,
                    load.skin.as_deref(),
                    load.path.as_str(),
                    slot,
                    *layered,
                    store.as_deref(),
                    &skin,
                ) {
                    if let Ok(data) = kira::sound::static_sound::StaticSoundData::from_cursor(
                        std::io::Cursor::new(bytes),
                    ) {
                        fresh.insert((slot.clone(), *layered), data);
                    }
                }
            }
        }
        log::info!(
            "谱面音效热切换: {} 采样(谱面层{})",
            fresh.len(),
            if self.beatmap_hitsounds { "开" } else { "关" }
        );
        self.hs_sounds = fresh;
        self.stop_loops();
    }

    /// 停掉全部循环音。
    fn stop_loops(&mut self) {
        for (_, _, h) in self.loop_playbacks.iter_mut() {
            h.stop(kira::Tween::default());
        }
        self.loop_playbacks.clear();
    }

    fn render_frame(&mut self) {
        let Some(surf) = &mut self.surf else { return };
        let Some(game_data) = &self.game else { return };
        let Some(scene) = &mut self.scene else { return };
        let Some(atlas) = &self.atlas else { return };
        let Some(fonts) = &self.fonts else { return };
        let Some(skin) = &self.skin else { return };

        // WE 音频代理模式下扣除客户端上报的输出延迟，保持音画同轴。
        let t = if self.we_enabled && self.audio.as_ref().is_some_and(AudioOut::is_bridge) {
            (self.clock.t - self.we_audio_delay_ms).max(0.0) as f64
        } else {
            self.clock.t as f64
        };
        let snap = game::snapshot_at(game_data, t);
        self.list.clear();
        let assets = Assets {
            atlas,
            bold: &fonts.bold,
            semibold: &fonts.semibold,
            light: &fonts.light,
            venera: &fonts.venera,
            regular: &fonts.regular,
            skin,
        };
        scene.build_frame(game_data, &assets, &snap, &mut self.list);
        self.list.finish();
        // storyboard 先合成进图集槽位(队列序在场景提交之前)
        if let Some(sb) = &mut self.sb_layer {
            let bright = osu_replay_render::scene::effective_brightness(
                self.bg_opacity,
                scene.break_lighten,
                game_data,
                t,
            );
            sb.set_dim(bright);
            sb.set_passing(game::health_at(game_data, t) >= 0.5);
            sb.render(t as f32, surf.renderer_mut(), atlas);
        }
        surf.render(&self.list, CLEAR);
    }

    fn send_status(&self) {
        if self.game.is_none() {
            return;
        }
        let duration = self.track_duration_ms;
        self.out.send(&Event::Status {
            t_ms: self.clock.t,
            duration_ms: duration,
            playing: self.clock.playing,
            speed: self.clock.speed,
            user_speed: self.user_speed,
            looping: self.looping,
            fps: self.measured_fps,
            rendering: self.surf.is_some(),
        });
    }

    /// 播放推进(窗口渲染与暂停态共用):时钟积分 + 音频锚定、打击音效
    /// 触发、曲终循环/结束判定。
    fn step_playback(&mut self) {
        // 预处理等待期:时钟冻结(不积分、不锚定、不触发音效、不判
        // 曲终),渲染循环照常画出起始帧 —— BGM 就绪后同帧起播
        if self.audio_pending {
            return;
        }
        let raw_pos = self.audio.as_ref().and_then(|a| a.position_ms());
        // 文件尾被误报成仍在播放时,冻结位置不能再当主时钟,否则谱面
        // 时间停在结尾,`t >= limit` 永远等不到。
        let audio_pos = if self.audio_eof { None } else { raw_pos };
        self.clock.step(audio_pos);
        // 音频看门狗:见 WallApp::audio_watch 字段注释。暂停/曲终
        // (audio_pos = None)时清零,不参与判定。
        if self.clock.playing && !self.audio_eof {
            if let Some(pos) = raw_pos {
                let (stalled, advanced) = {
                    let (last, last_at) = &mut self.audio_watch;
                    if (*last - pos).abs() > 0.5 {
                        // 位置仍在前进(含 seek/循环回跳):重置观察窗
                        *last = pos;
                        *last_at = Some(Instant::now());
                        (false, true)
                    } else if last_at.is_none() {
                        *last_at = Some(Instant::now());
                        (false, false)
                    } else {
                        (last_at.is_some_and(|at| at.elapsed() >= AUDIO_STALL), false)
                    }
                };
                if advanced {
                    self.stall_strikes = 0;
                }
                if stalled && !self.audio_building {
                    let near_end = (pos as f32) + AUDIO_EOF_SLACK >= self.track_duration_ms
                        || self.clock.t + AUDIO_EOF_SLACK >= self.limit();
                    // 距结尾 15s 内的冻结就是文件尾。更早的冻结先重建一次;
                    // 重建后仍停在原地,流已经无法前进,同样当成音频结束,
                    // 否则看门狗会从结尾把歌反复重开,Ended 发不出去。
                    if near_end || self.stall_strikes >= 1 {
                        log::info!("[audio] BGM 不再前进,按音频结束处理");
                        self.audio_eof = true;
                        self.audio_watch = (f64::NEG_INFINITY, None);
                    } else {
                        self.stall_strikes = self.stall_strikes.saturating_add(1);
                        log::warn!("[audio] BGM 位置冻结超过 2s(设备热拔/流管理线程死亡),重建音频管线");
                        self.rebuild_audio();
                    }
                }
            } else {
                self.audio_watch = (f64::NEG_INFINITY, None);
            }
        } else if !self.clock.playing {
            self.audio_watch = (f64::NEG_INFINITY, None);
        }
        // 时钟硬跳(seek 落地 / 事件循环阻塞后的音频对齐):播放头直接跳
        // 到当前时刻,期间事件不补播(否则密集爆发),循环音重置后由
        // update_loops 按新时刻重启
        if self.clock.take_jump() {
            let t = self.hs_time();
            self.hs_cursor = self.hs_events.partition_point(|e| e.time <= t);
            // SB 采样游标同步跳过阻塞/seek 期间的事件,否则语音同样集中补播
            self.sb_sample_cursor =
                self.sb_samples.partition_point(|(t0, _, _)| *t0 as f64 <= t);
            self.stop_loops();
            // 场景里按"计数变化"触发的动画(转盘 MAX 回弹等)必须在新时刻
            // 重新播种,否则拖回去后缓存的 CompletedFullSpins 还停在未来值,
            // 下一圈不再算"新的一圈",MAX 永远不弹。
            if let Some(scene) = &mut self.scene {
                scene.reset_animations();
            }
        }
        self.fire_hitsounds();
        // 有音频在播时以"音频播完"为准;音频播完(position 不可用)后墙钟
        // 从歌末位置继续,自然进入循环/结束分支。
        let audio_alive = !self.audio_eof && raw_pos.is_some();
        let limit = self.limit();
        if self.clock.playing && self.clock.t >= limit && !audio_alive {
            self.finish_track();
        }
    }

    /// 曲终:单曲循环则重开,否则停钟并通知父进程切下一首。
    fn finish_track(&mut self) {
        if self.looping {
            self.restart_from_zero();
            return;
        }
        self.clock.playing = false;
        if !self.ended_sent {
            self.ended_sent = true;
            log::info!("[play] 曲终,请求下一首");
            self.out.send(&Event::Ended);
        }
    }

    /// 循环回到开头(开启预览点起播时回到 `preview_start_ms`):重建场景状态(重置动画,HUD 保持当前开关),
    /// 两路音频从目标起播点重开;视频管道重置(只向前推帧,不重置会冻在上一遍的最后帧)。
    fn restart_from_zero(&mut self) {
        let restart_ms = if self.start_from_preview {
            self.game
                .as_ref()
                .map(|g| g.preview_start_ms(self.track_duration_ms as f64) as f32)
                .unwrap_or(0.0)
        } else {
            0.0
        };
        self.clock.seek(restart_ms);
        self.ended_sent = false;
        self.audio_eof = false;
        self.stall_strikes = 0;
        self.audio_watch = (f64::NEG_INFINITY, None);
        let game_data = self.game.as_ref().unwrap();
        if self.window.is_some() {
            let (w, h) = self.scene_size;
            let mut scene = SceneState::new(game_data, w, h);
            self.hud_options().apply_to(&mut scene);
            scene.hit_animations = self.hit_animations;
            scene.kiai_flash = self.kiai_flash;
            scene.break_lighten = self.break_lighten;
            scene.show_cursor = self.cursor_on;
            scene.cursor_size = self.cursor_size;
            scene.snaking_in = self.snaking_in;
            scene.snaking_out = self.snaking_out;
            scene.show_cursor_trail = self.cursor_trail;
            scene.show_cursor_ripples = self.cursor_ripples;
            scene.gameplay_hidden = self.gameplay_hidden;
            scene.hidden = self.hd_on;
            scene.flashlight = self.fl_on;
            if let Some(prev) = self.scene.as_ref() {
                scene.bg_opacity = prev.bg_opacity;
                scene.has_bg = prev.has_bg;
                scene.storyboard = prev.storyboard;
                scene.storyboard_fg = prev.storyboard_fg;
                scene.sb_replaces_bg = prev.sb_replaces_bg;
            }
            self.scene = Some(scene);
        }
        let sample_cutoff = (restart_ms + self.audio_offset_ms) as f64;
        self.hs_cursor = self.hs_events.partition_point(|e| e.time <= sample_cutoff);
        self.stop_sb_samples();
        self.sb_sample_cursor = self
            .sb_samples
            .partition_point(|(t0, _, _)| *t0 as f64 <= sample_cutoff);
        self.stop_loops();
        if let Some(sb) = &mut self.sb_layer {
            sb.reset_video();
        }
        let path = self.audio_path.clone();
        let speed = self.clock.speed;
        let fade_in = self.fade_in_ms();
        if let Some(out) = &mut self.audio {
            // 循环重开:tempo 预处理文件直接复用(无需重新处理);
            // 变调路径回原文件带速率
            if let Some(tmp) = self.last_stretch.clone() {
                out.play(&tmp, restart_ms, 1.0, speed as f64, fade_in);
            } else if let Some(p) = &path {
                out.play(p, restart_ms, speed, 1.0, fade_in);
            }
        }
        self.send_status();
    }

    /// 后台 SoundTouch tempo 预处理:整曲解码 → 变速不变调 → 临时 WAV,
    /// 完成后经 [`Command::AudioReady`] 回事件循环起播。多次变速时,
    /// 过期任务(`stretch_job` 序号落后)静默丢弃。
    fn spawn_stretch(&mut self, speed: f32, fade_ms: f64) {
        let Some(src) = self.audio_path.clone() else { return };
        let id = self.stretch_job.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        let out_path = std::env::temp_dir().join(format!("aria-bgm-{id}.wav"));
        let proxy = self.proxy.clone();
        let job = self.stretch_job.clone();
        std::thread::spawn(move || {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                render_tempo_wav(&src, &out_path, speed as f64)
            }))
            .unwrap_or_else(|_| Err("预处理线程 panic".into()));
            if job.load(std::sync::atomic::Ordering::Relaxed) != id {
                // 已有更新的任务:丢弃本份结果
                let _ = std::fs::remove_file(&out_path);
                return;
            }
            match r {
                Ok(()) => {
                    let _ = proxy.send_event(UserEvent::Cmd(Command::AudioReady { speed, path: Some(out_path), fade_ms }));
                }
                Err(e) => {
                    log::warn!("tempo 预处理失败({e:?})");
                    let _ = std::fs::remove_file(&out_path);
                    let _ = proxy.send_event(UserEvent::Cmd(Command::AudioReady { speed, path: None, fade_ms }));
                }
            }
        });
    }

    /// PP 途中开启的立即补算:加载期 PP 关(`with_pp=false`)的谱面没有
    /// PP/星级时间线 —— 后台按同谱面同 mods 重跑加载路径(autoplay 判定
    /// 是确定性的,新 GameData 与在播数据逐字段一致,仅多出 PP 数据),
    /// 完成后经 [`Command::PpReady`] 热替换 `self.game`。rosu-pp 全程
    /// 计算可观,放后台不阻塞事件循环;播放/画面全程无感。
    /// `seq` 防过期:切歌/重载后旧结果落地即丢弃。
    fn spawn_pp_backfill(&mut self) {
        let (Some(game), Some(load), Some(source)) =
            (self.game.as_ref(), self.last_load.as_ref(), self.source.as_ref())
        else {
            return;
        };
        if !game.pp_events.is_empty() {
            return; // 加载期已算(PP 开启时加载)或已补算过
        }
        let seq = self.load_seq;
        let (mods, hidden) = (load.mods, load.hidden);
        let source = source.clone();
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match &source {
                MapSource::Path { map_path } => {
                    game::load_autoplay(&map_path.to_string_lossy(), mods, hidden, true)
                }
                MapSource::Virtual { text, .. } => {
                    game::load_autoplay_content(text, mods, hidden, true)
                }
            }))
            .unwrap_or_else(|_| Err("PP 补算线程 panic".into()));
            let game = result.ok().map(|g| PpGame(std::sync::Arc::new(g)));
            if game.is_none() {
                log::warn!("PP 补算失败(保持无 PP 显示)");
            }
            let _ = proxy.send_event(UserEvent::Cmd(Command::PpReady { seq, game }));
        });
    }

    /// 丢弃预处理状态:作废在途任务 + 删除在播临时文件 + 解除等待。
    fn drop_stretch(&mut self) {
        self.audio_pending = false;
        self.stretch_job.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Some(p) = self.last_stretch.take() {
            let _ = std::fs::remove_file(p);
        }
    }

    /// 壁纸窗口被外部销毁(explorer 重启):清状态,延迟重挂。
    fn on_detached(&mut self) {
        if self.window.is_none() {
            return;
        }
        self.destroy_state();
        log::warn!("壁纸窗口被外部销毁,{} 后重挂桌面", REATTACH_DELAY.as_secs());
        self.out.send(&Event::Detached);
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            std::thread::sleep(REATTACH_DELAY);
            let _ = proxy.send_event(UserEvent::Cmd(Command::Reload));
        });
    }
}

/// 皮肤采样解析(带缓存):wav 直读;mp3/ogg/flac 由上游 symphonia
/// 进程内解码(不再起 ffmpeg 子进程)。槽位语义与上游一致 —— 皮肤提供
/// 该槽位(含 0 字节禁用占位)= 权威,解码失败即静音、**不回退内置**;
/// lazer 虚拟文件表形态的谱面采样存储:stem 按 stable 扩展顺序
/// (stem → .wav → .mp3 → .ogg)经 `VirtualFiles` 解析(全小写匹配)。
struct VirtualSampleStore {
    files: VirtualFiles,
}

impl osu_replay_render::hitsound::BeatmapSampleStore for VirtualSampleStore {
    fn sample_path(&self, stem: &str) -> Option<PathBuf> {
        let stem = stem.replace('\\', "/");
        for ext in osu_replay_render::hitsound::SAMPLE_EXTENSIONS {
            let probe = if ext.is_empty() { stem.clone() } else { format!("{stem}.{ext}") };
            if let Some(p) = self.files.resolve(&probe) {
                return Some(p);
            }
        }
        None
    }
}

/// 打击音效槽位 → wav 字节,按 lazer 层级解析:谱面自带文件
/// (LegacyBeatmapSkin,`beatmap` = None 时跳过该层)→ 皮肤 → 内置
/// 默认。`layered` 交给库里的 `LayeredHitSounds: 0` 闸门(只静音
/// 用户皮肤层,谱面文件仍优先)。结果按 (皮肤, 槽位, layered) 缓存,
/// 换歌零重解。
fn resolve_slot_sample(
    cache: &mut HashMap<(String, String), Option<Vec<u8>>>,
    skin_path: Option<&str>,
    map_path: &str,
    slot: &osu_replay_render::hitsound::SampleSlot,
    layered: bool,
    beatmap: Option<&dyn osu_replay_render::hitsound::BeatmapSampleStore>,
    skin: &skin::ResolvedSkin,
) -> Option<Vec<u8>> {
    // 谱面层开关状态入 key:开关切换后的原位重载必须重新解析(同谱面
    // 同槽位,开/关两种状态的结果不同),否则旧缓存会让开关"看起来
    // 没生效"。
    let key = (
        format!("{}/{map_path}#bm{}", skin_path.unwrap_or_default(), beatmap.is_some() as u8),
        slot_cache_key(slot, layered),
    );
    if let Some(hit) = cache.get(&key) {
        return hit.clone();
    }
    let resolved = resolve_slot_sample_uncached(slot, layered, beatmap, skin);
    cache.insert(key, resolved.clone());
    resolved
}

fn resolve_slot_sample_uncached(
    slot: &osu_replay_render::hitsound::SampleSlot,
    layered: bool,
    beatmap: Option<&dyn osu_replay_render::hitsound::BeatmapSampleStore>,
    skin: &skin::ResolvedSkin,
) -> Option<Vec<u8>> {
    let (bank, name, custom, filename) = match slot {
        osu_replay_render::hitsound::SampleSlot::File { filename } => {
            ("normal", "hitnormal", 1, Some(filename.as_str()))
        }
        osu_replay_render::hitsound::SampleSlot::Bank { bank, name, custom } => {
            (*bank, *name, *custom, None)
        }
    };
    osu_replay_render::hitsound::resolve_sample_parts(
        bank, name, custom, filename, layered, beatmap, skin,
    )
}

/// [`resolve_slot_sample`] 的共享锁版本:解包/解码期间释放互斥锁,
/// 不阻塞热切换或下一首的取消读取。
fn resolve_slot_sample_shared(
    cache: &Arc<Mutex<HashMap<(String, String), Option<Vec<u8>>>>>,
    skin_path: Option<&str>,
    map_path: &str,
    slot: &osu_replay_render::hitsound::SampleSlot,
    layered: bool,
    beatmap: Option<&dyn osu_replay_render::hitsound::BeatmapSampleStore>,
    skin: &skin::ResolvedSkin,
) -> Option<Vec<u8>> {
    let key = (
        format!("{}/{map_path}#bm{}", skin_path.unwrap_or_default(), beatmap.is_some() as u8),
        slot_cache_key(slot, layered),
    );
    if let Some(hit) = cache.lock().unwrap().get(&key).cloned() {
        return hit;
    }
    let resolved = resolve_slot_sample_uncached(slot, layered, beatmap, skin);
    let mut guard = cache.lock().unwrap();
    guard.entry(key).or_insert_with(|| resolved.clone());
    resolved
}

/// 合并积压队列中的连续切歌命令:无论中间是否夹杂 setter 命令,
/// 所有早于最后一条 `Command::Load` 的旧 `Command::Load` 全部丢弃。
fn coalesce_commands(batch: Vec<Command>) -> Vec<Command> {
    if batch.is_empty() {
        return batch;
    }
    let last_load = batch.iter().rposition(|c| matches!(c, Command::Load { .. }));
    let mut out = Vec::with_capacity(batch.len());
    let mut skipped = 0u32;
    for (idx, cmd) in batch.into_iter().enumerate() {
        if matches!(cmd, Command::Load { .. }) && Some(idx) != last_load {
            skipped += 1;
            continue;
        }
        out.push(cmd);
    }
    if skipped > 0 {
        log::info!("[load] 合并连续切歌,跳过中间 {skipped} 首");
    }
    out
}

/// 槽位缓存键:bank/name/customIndex 或显式文件名,再加上 `layered`
/// (`LayeredHitSounds: 0` 下普通与附带两版的结论不同)。
fn slot_cache_key(slot: &osu_replay_render::hitsound::SampleSlot, layered: bool) -> String {
    match slot {
        osu_replay_render::hitsound::SampleSlot::Bank { bank, name, custom } => {
            format!("{bank}-{name}@{custom}L{layered}")
        }
        osu_replay_render::hitsound::SampleSlot::File { filename } => format!("file:{filename}"),
    }
}

/// BGM 真实时长(ms):ffprobe format=duration(隐藏窗口;mp3 无 Xing 头时
/// symphonia 的帧数不可靠,ffprobe 对 mp3/ogg/flac/wav 都稳)。支持每 10ms
/// 轮询 `cancelled()`,切歌时立刻 `kill` 子进程。
fn audio_duration_ms_cancellable(
    path: &std::path::Path,
    ffprobe: Option<&std::path::Path>,
    cancelled: &dyn Fn() -> bool,
) -> Option<f64> {
    if cancelled() {
        return None;
    }
    #[cfg(windows)]
    use std::os::windows::process::CommandExt;
    #[cfg(windows)]
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let bin = ffprobe.unwrap_or_else(|| std::path::Path::new("ffprobe"));
    let mut cmd = std::process::Command::new(bin);
    cmd.args(["-v", "error", "-show_entries", "format=duration", "-of", "csv=p=0"])
        .arg(path)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let mut child = cmd.spawn().ok()?;
    let mut stdout = child.stdout.take();
    loop {
        if cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                let mut text = String::new();
                if let Some(ref mut out) = stdout {
                    use std::io::Read;
                    let _ = out.read_to_string(&mut text);
                }
                return text.trim().parse::<f64>().ok().map(|d| d * 1000.0);
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_load_worker(
    p: LoadParams,
    pp_display: bool,
    ffprobe_bin: Option<PathBuf>,
    font_overrides: Option<FontOverrides>,
    render_cfg: Option<(u32, u32, u32)>,
    _monitor_sizes: Vec<(u32, u32)>,
    library: Arc<Mutex<Library>>,
    sample_cache: Arc<Mutex<HashMap<(String, String), Option<Vec<u8>>>>>,
    dur_cache: Arc<Mutex<HashMap<(PathBuf, u64), Option<f64>>>>,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<PreparedLoad>, String> {
    if cancelled() {
        return Ok(None);
    }

    // ---- 谱面来源:虚拟文件表(lazer 零拷贝,直读 blob)或普通路径 ----
    let source = if let Some(manifest) = p.manifest.clone() {
        let files = VirtualFiles::new(&manifest);
        let map_path = PathBuf::from(&p.path);
        match std::fs::read_to_string(&map_path) {
            Ok(text) => MapSource::Virtual { text, files },
            Err(e) => return Err(format!("读取谱面失败 {}: {e}", map_path.display())),
        }
    } else {
        let loaded: anyhow::Result<LoadedWall> =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                Library::load_shared(&library, &p.path, p.diff.as_deref())
            }))
            .unwrap_or_else(|_| Err(anyhow::anyhow!("加载谱面时发生内部错误")));
        match loaded {
            Ok(l) => MapSource::Path { map_path: l.map_path },
            Err(e) => return Err(format!("{e:#}")),
        }
    };
    if cancelled() {
        return Ok(None);
    }

    log::info!("[load] 解析谱面: {}", basename_of(&p.path));
    let mut game_data = match &source {
        MapSource::Path { map_path } => {
            game::load_autoplay(&map_path.to_string_lossy(), p.mods, p.hidden, pp_display)
        }
        MapSource::Virtual { text, .. } => {
            game::load_autoplay_content(text, p.mods, p.hidden, pp_display)
        }
    }
    .map_err(|e| format!("解析谱面失败: {e}"))?;
    if cancelled() {
        return Ok(None);
    }
    log::info!("[load] 音频/背景/storyboard 解析");

    let resolve = |name: &str| -> Option<PathBuf> {
        match &source {
            MapSource::Path { map_path } => {
                let cand = map_path
                    .parent()
                    .map(|d| d.join(name))
                    .unwrap_or_else(|| PathBuf::from(name));
                cand.is_file().then_some(cand)
            }
            MapSource::Virtual { files, .. } => files.resolve(name),
        }
    };

    let audio_path = game_data
        .map_audio
        .as_ref()
        .and_then(|name| resolve(name))
        .filter(|cand| {
            if cand.is_file() {
                true
            } else {
                log::warn!("音频文件缺失: {}", cand.display());
                false
            }
        });

    let mut resolved_skin = skin::load_skin(p.skin.as_deref().map(Path::new))
        .map_err(|e| format!("加载皮肤失败: {e}"))?;
    if cancelled() {
        return Ok(None);
    }

    let hs_events = osu_replay_render::hitsound::collect_events(&game_data, &game_data.sample_data);
    let loop_events =
        osu_replay_render::hitsound::collect_loop_events(&game_data, &game_data.sample_data);
    let beatmap_store: Option<Box<dyn osu_replay_render::hitsound::BeatmapSampleStore>> =
        if p.beatmap_hitsounds {
            match &source {
                MapSource::Path { map_path } => map_path.parent().map(|dir| {
                    Box::new(osu_replay_render::hitsound::DirectorySampleStore::new(dir))
                        as Box<dyn osu_replay_render::hitsound::BeatmapSampleStore>
                }),
                MapSource::Virtual { files, .. } => {
                    Some(Box::new(VirtualSampleStore { files: files.clone() }))
                }
            }
        } else {
            None
        };
    let mut slots: Vec<(osu_replay_render::hitsound::SampleSlot, bool)> = hs_events
        .iter()
        .map(|e| (e.slot(), e.layered))
        .chain(loop_events.iter().map(|e| (e.slot(), e.layered)))
        .collect();
    slots.sort_by_key(|(s, layered)| format!("{s:?}{layered}"));
    slots.dedup();
    let hs_slots = slots.clone();
    {
        let mut cache = sample_cache.lock().unwrap();
        if cache.len() > 192 {
            let marker = p.path.as_str();
            cache.retain(|(k, _), _| k.contains(marker));
        }
    }
    let mut hs_sounds = HashMap::new();
    for (slot, layered) in slots {
        if cancelled() {
            return Ok(None);
        }
        let bytes = resolve_slot_sample_shared(
            &sample_cache,
            p.skin.as_deref(),
            p.path.as_str(),
            &slot,
            layered,
            beatmap_store.as_deref(),
            &resolved_skin,
        );
        if cancelled() {
            return Ok(None);
        }
        if let Some(bytes) = bytes {
            if let Ok(data) =
                kira::sound::static_sound::StaticSoundData::from_cursor(std::io::Cursor::new(bytes))
            {
                hs_sounds.insert((slot, layered), data);
            }
        }
    }
    log::info!(
        "打击音效: {} 事件 / {} 循环音 / {} 采样",
        hs_events.len(),
        loop_events.len(),
        hs_sounds.len()
    );

    if cancelled() {
        return Ok(None);
    }

    let limit = game_data
        .snapshots
        .last()
        .map(|s| s.time as f32 + 1000.0)
        .unwrap_or(f32::MAX);
    let track_duration_ms = match &audio_path {
        Some(path) => {
            let len = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
            let cached = dur_cache.lock().unwrap().get(&(path.clone(), len)).copied();
            let dur = match cached {
                Some(d) => d,
                None => {
                    let d = audio_duration_ms_cancellable(path, ffprobe_bin.as_deref(), cancelled);
                    if cancelled() {
                        return Ok(None);
                    }
                    dur_cache.lock().unwrap().insert((path.clone(), len), d);
                    d
                }
            };
            let lim64 = limit as f64;
            dur.filter(|d| *d > lim64 && *d < 36_000_000.0)
                .map(|d| d as f32)
                .unwrap_or(limit)
        }
        None => limit,
    };
    if cancelled() {
        return Ok(None);
    }

    let effective_start = if p.start > 0.0 || !p.start_from_preview {
        p.start
    } else {
        game_data.preview_start_ms(track_duration_ms as f64) as f32
    };

    game::apply_skin_combo_colours(&mut game_data, &resolved_skin, p.force_colours);

    let render_cpu = if let Some((w, h, atlas_max)) = render_cfg {
        match prep_render_cpu(
            &game_data,
            &mut resolved_skin,
            &source,
            (w, h),
            p.storyboard,
            ffprobe_bin.as_deref(),
            font_overrides.as_ref(),
            atlas_max,
            cancelled,
        )? {
            Some(c) => Some(c),
            None => return Ok(None),
        }
    } else {
        None
    };

    if cancelled() {
        return Ok(None);
    }

    Ok(Some(PreparedLoad {
        p,
        source,
        game_data,
        resolved_skin,
        audio_path,
        track_duration_ms,
        effective_start,
        hs_events,
        loop_events,
        hs_slots,
        hs_sounds,
        render_cpu,
    }))
}

#[allow(clippy::too_many_arguments)]
fn prep_render_cpu(
    game: &game::GameData,
    skin: &mut skin::ResolvedSkin,
    source: &MapSource,
    scene_wh: (u32, u32),
    storyboard: bool,
    ffprobe_bin: Option<&std::path::Path>,
    font_overrides: Option<&FontOverrides>,
    atlas_max_dim: u32,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<RenderCpuPrep>, String> {
    if cancelled() {
        return Ok(None);
    }
    let resolve = |name: &str| -> Option<PathBuf> {
        match source {
            MapSource::Path { map_path } => {
                let cand = map_path
                    .parent()
                    .map(|d| d.join(name))
                    .unwrap_or_else(|| PathBuf::from(name));
                cand.is_file().then_some(cand)
            }
            MapSource::Virtual { files, .. } => files.resolve(name),
        }
    };
    let (w, h) = scene_wh;

    let mut sb_parsed = if !storyboard {
        log::info!("[load] storyboard: 关闭(跳过解析)");
        None
    } else {
        match source {
            MapSource::Path { map_path } => {
                storyboard::parse_beatmap_bins(map_path, game.map_background.as_deref(), ffprobe_bin)
            }
            MapSource::Virtual { text, files } => {
                let osb_text = files.osb_text();
                let lookup = files.clone();
                let assets = SbAssets::resolver(Box::new(move |logical: &str| {
                    lookup.resolve(logical).and_then(|blob| std::fs::read(blob).ok())
                }));
                storyboard::parse_beatmap_sourced(
                    text,
                    osb_text.as_deref(),
                    game.map_background.as_deref(),
                    &|name| files.resolve(name),
                    ffprobe_bin,
                    assets,
                )
            }
        }
    };
    if cancelled() {
        return Ok(None);
    }
    if storyboard {
        log::info!(
            "[load] storyboard: {}",
            match (&sb_parsed, source) {
                (Some(_), MapSource::Virtual { files, .. }) if files.osb_text().is_some() => {
                    "active(含共享 .osb,零拷贝)"
                }
                (Some(_), _) => "active",
                (None, _) => "none",
            }
        );
    }

    let bg_replaced = sb_parsed.as_ref().is_some_and(|p| p.replaces_background());
    let bg_image = if bg_replaced {
        log::info!("[load] 背景: 故事板接管,跳过加载");
        None
    } else {
        game.map_background
            .as_ref()
            .and_then(|name| resolve(name))
            .and_then(|cand| match osu_replay_render::decode_image_file(&cand) {
                Ok(img) => Some(img),
                Err(e) => {
                    log::warn!("背景解码失败 {}: {e}", cand.display());
                    None
                }
            })
    };
    if cancelled() {
        return Ok(None);
    }
    let has_bg = bg_image.is_some();

    let mut sb_samples: Vec<(f32, f32, kira::sound::static_sound::StaticSoundData)> = Vec::new();
    if let Some(p) = sb_parsed.as_ref() {
        for smp in p.samples.iter() {
            if cancelled() {
                return Ok(None);
            }
            let Some(path) = resolve(&smp.path) else { continue };
            let Ok(bytes) = std::fs::read(&path) else { continue };
            if let Ok(data) =
                kira::sound::static_sound::StaticSoundData::from_cursor(std::io::Cursor::new(bytes))
            {
                sb_samples.push((smp.time, smp.volume, data));
            }
        }
        if sb_samples.len() > 1 {
            sb_samples.sort_by_key(|(t, _, _)| *t as i64);
        }
        if !sb_samples.is_empty() {
            log::info!("[load] SB 采样: {} 条", sb_samples.len());
        }
    }
    if cancelled() {
        return Ok(None);
    }
    if let Some(parsed) = sb_parsed.as_mut() {
        if parsed.use_skin_sprites() {
            if let Some(files) = skin.legacy().map(|s| s.image_files().clone()) {
                parsed.set_skin_files(files);
            }
        }
    }

    let sb_slot = (w.max(1) & !1, h.max(1) & !1);
    let slots = sb_parsed
        .as_ref()
        .map(|p| StoryboardSlots { width: sb_slot.0, height: sb_slot.1, foreground: p.has_foreground() });
    let (atlas, fonts) = build_atlas_with_fonts(
        bg_image,
        Some(w as f32 / h.max(1) as f32),
        None,
        skin,
        atlas_max_dim,
        slots,
        font_overrides,
    );
    if cancelled() {
        return Ok(None);
    }
    log::info!(
        "图集: {}x{}({} MB,上限 {})",
        atlas.width,
        atlas.height,
        atlas.width as u64 * atlas.height as u64 * 4 / 1024 / 1024,
        atlas_max_dim
    );

    Ok(Some(RenderCpuPrep {
        sb_parsed,
        sb_samples,
        atlas,
        fonts,
        has_bg,
        scene_wh: (w, h),
        sb_slot,
    }))
}

#[allow(clippy::too_many_arguments)]
fn finalize_render_gpu(
    cpu: RenderCpuPrep,
    game: &game::GameData,
    skin: &skin::ResolvedSkin,
    target: Target,
    desk: (u32, u32),
    hud_opts: HudOptions,
    hit_animations: bool,
    kiai_flash: bool,
    break_lighten: bool,
    cursor_on: bool,
    cursor_size: f32,
    snaking_in: bool,
    snaking_out: bool,
    cursor_trail: bool,
    cursor_ripples: bool,
    gameplay_hidden: bool,
    bg_opacity: f32,
    video: bool,
    hd_on: bool,
    fl_on: bool,
    ffmpeg_bin: Option<&std::path::Path>,
    upscale: osu_replay_render::UpscaleMode,
    start_ms: f32,
    existing_surf: Option<Sink>,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<GpuFinalize, String> {
    if cancelled() {
        return Ok(GpuFinalize::Cancelled(existing_surf));
    }
    let RenderCpuPrep {
        sb_parsed,
        sb_samples,
        mut atlas,
        fonts,
        has_bg,
        scene_wh: (w, h),
        sb_slot,
    } = cpu;

    let surf = match existing_surf {
        Some(mut surf) if surf.scene_size() == (w, h) && surf.matches_target(&target) => {
            log::info!("[load] 复用渲染设备,只换图集");
            if let Target::Duplicate { monitors, .. } = target {
                surf.set_viewports(monitors);
            }
            surf.set_atlas(&atlas);
            surf.resize(desk.0, desk.1);
            surf
        }
        old => {
            if let Some(mut s) = old {
                s.detach_surface();
                drop(s);
            }
            Sink::new(target, w, h, &atlas)?
        }
    };
    atlas.release_cpu_copy();
    if cancelled() {
        return Ok(GpuFinalize::Cancelled(Some(surf)));
    }

    let sb_layer = match sb_parsed {
        Some(p) => {
            let mut l = p.into_layer(surf.device(), surf.queue(), sb_slot.0, sb_slot.1);
            l.arm_triggers(&storyboard::gameplay_trigger_events(game));
            l.set_video_bins(ffmpeg_bin);
            l.set_video_enabled(video);
            if l.prewarm_video_cancellable(
                start_ms as f64,
                Instant::now() + Duration::from_secs(2),
                &mut *cancelled,
            ) {
                return Ok(GpuFinalize::Cancelled(Some(surf)));
            }
            l.set_video_upscale(upscale, sb_slot);
            l.set_dim(bg_opacity.clamp(0.0, 1.0));
            let t0 = Instant::now();
            let n = l.prefetch_textures_cancellable(
                Some(t0 + Duration::from_secs(2)),
                &mut *cancelled,
            );
            if cancelled() {
                return Ok(GpuFinalize::Cancelled(Some(surf)));
            }
            if n > 0 {
                log::info!("[load] SB 贴图预取 {n} 张({:.2}s)", t0.elapsed().as_secs_f32());
            }
            Some(l)
        }
        None => None,
    };
    let sb_active = sb_layer.is_some();

    let mut scene = SceneState::new(game, w, h);
    hud_opts.apply_to(&mut scene);
    scene.hit_animations = hit_animations;
    scene.kiai_flash = kiai_flash;
    scene.break_lighten = break_lighten;
    scene.show_cursor = cursor_on;
    scene.cursor_size = cursor_size.clamp(0.1, 2.0);
    scene.snaking_in = snaking_in;
    scene.snaking_out = snaking_out;
    scene.show_cursor_trail = cursor_trail;
    scene.show_cursor_ripples = cursor_ripples;
    scene.gameplay_hidden = gameplay_hidden;
    scene.hidden = hd_on;
    scene.flashlight = fl_on;
    let _ = &skin;
    scene.bg_opacity = if has_bg { Some(bg_opacity.clamp(0.0, 1.0)) } else { None };
    scene.storyboard = if sb_active { Some(bg_opacity.clamp(0.0, 1.0)) } else { None };
    scene.storyboard_fg = sb_layer.as_ref().is_some_and(|l| l.has_foreground());
    scene.sb_replaces_bg = sb_layer.as_ref().is_some_and(|l| l.replaces_background());
    scene.has_bg = has_bg;

    Ok(GpuFinalize::Ready(RenderSession {
        surf,
        sb_layer,
        sb_samples,
        atlas,
        fonts,
        scene,
        scene_size: (w, h),
    }))
}

/// 构建渲染会话的全部重活(同步路径,供遮挡恢复等热重建复用)。
#[allow(clippy::too_many_arguments)]
fn prep_render_session(
    game: &game::GameData,
    skin: &mut skin::ResolvedSkin,
    source: &MapSource,
    target: Target,
    desk: (u32, u32),
    hud_opts: HudOptions,
    hit_animations: bool,
    kiai_flash: bool,
    break_lighten: bool,
    cursor_on: bool,
    cursor_size: f32,
    snaking_in: bool,
    snaking_out: bool,
    cursor_trail: bool,
    cursor_ripples: bool,
    gameplay_hidden: bool,
    bg_opacity: f32,
    storyboard: bool,
    video: bool,
    hd_on: bool,
    fl_on: bool,
    ffmpeg_bin: Option<&std::path::Path>,
    ffprobe_bin: Option<&std::path::Path>,
    upscale: osu_replay_render::UpscaleMode,
    start_ms: f32,
    existing_surf: Option<Sink>,
    atlas_max_dim: u32,
) -> Result<RenderSession, String> {
    let scene_wh = match &target {
        Target::Duplicate { monitors, .. } => monitors
            .iter()
            .map(|&(_, _, mw, mh)| scene_size(mw, mh))
            .max_by_key(|&(sw, sh)| (sw as u64) * (sh as u64))
            .unwrap_or_else(|| scene_size(desk.0, desk.1)),
        _ => scene_size(desk.0, desk.1),
    };
    let cpu = prep_render_cpu(
        game,
        skin,
        source,
        scene_wh,
        storyboard,
        ffprobe_bin,
        None,
        atlas_max_dim,
        &|| false,
    )?
    .expect("uncancellable prep_render_cpu cannot be cancelled");
    let mut never = || false;
    match finalize_render_gpu(
        cpu,
        game,
        skin,
        target,
        desk,
        hud_opts,
        hit_animations,
        kiai_flash,
        break_lighten,
        cursor_on,
        cursor_size,
        snaking_in,
        snaking_out,
        cursor_trail,
        cursor_ripples,
        gameplay_hidden,
        bg_opacity,
        video,
        hd_on,
        fl_on,
        ffmpeg_bin,
        upscale,
        start_ms,
        existing_surf,
        &mut never,
    )? {
        GpuFinalize::Ready(session) => Ok(session),
        GpuFinalize::Cancelled(_) => unreachable!("never-cancelled finalize cannot cancel"),
    }
}

impl WallApp {
    /// 处理 stdin 积压。连续 Load 在 [`Self::drain_commands`] 里已经并成
    /// 最后一首;这里再套一层,加载过程中新到的切歌会让本次提前退出,
    /// 回来立刻做最新的那首。
    fn flush_commands(&mut self, event_loop: &ActiveEventLoop) {
        loop {
            let batch = self.drain_commands();
            if batch.is_empty() {
                break;
            }
            for cmd in batch {
                self.handle_command(event_loop, cmd);
            }
        }
    }

    /// stdin 命令分发。
    fn handle_command(&mut self, event_loop: &ActiveEventLoop, cmd: Command) {
        match cmd {
            Command::Probe { path } => match self.library.lock().unwrap().probe(&path) {
                Ok(input) => {
                    self.out.send(&Event::DiffList { path, diffs: input.diffs.clone() })
                }
                Err(e) => self.out.send(&Event::Error { message: format!("{e:#}") }),
            },
            Command::Load { path, diff, speed, start, start_from_preview, loop_playback, manifest, skin, force_colours, hidden, flashlight, mods, storyboard, video, beatmap_hitsounds, upscale, upscale_quality, monitor, monitor_device, .. } => {
                self.upscale_quality = upscale_quality.clone();
                self.upscale = osu_replay_render::UpscaleMode::parse(&upscale);
                self.monitor_device = monitor_device.filter(|s| !s.trim().is_empty());
                self.monitor = monitor.and_then(|v| match v.as_slice() {
                    [x, y, w, h] if *w > 0 && *h > 0 => Some((*x, *y, *w as u32, *h as u32)),
                    _ => None,
                });
                self.apply_load(
                    event_loop,
                    LoadParams { path, diff, speed, start, start_from_preview, loop_playback, manifest, skin, force_colours, hidden, flashlight, mods, storyboard, video, beatmap_hitsounds, upscale, upscale_quality },
                    false,
                );
            }
            Command::Reload => {
                // 重挂桌面:窗口已销毁,按上次参数重走加载。重挂**不是**
                // 新的播放意图:保留用户手动暂停与当前进度 —— 否则窗口
                // 被外部销毁(explorer 重启/显示拓扑变化,拔带音频的
                // HDMI 也算)后自动重挂,暂停中的壁纸会自己唱起来。
                let was_paused = self.user_paused;
                // 未播完:从当前进度续;已播完(曲终未循环):按当前预览点设置重开
                let at_end = self.clock.t >= self.limit();
                if let Some(mut p) = self.last_load.clone() {
                    if !at_end {
                        p.start = self.clock.t;
                        p.start_from_preview = false;
                    } else {
                        p.start = 0.0;
                        p.start_from_preview = self.start_from_preview;
                    }
                    self.apply_load(event_loop, p, true);
                    if was_paused {
                        self.user_paused = true;
                        self.clock.playing = false;
                        let fade = self.fade_swap_ms();
                        if let Some(out) = &mut self.audio {
                            out.pause(fade);
                        }
                    }
                }
            }
            Command::AudioReady { speed, path, fade_ms } => match path {
                Some(tmp) => {
                    // 预处理产物先落账 + pending 必须无条件清 —— 整段逻辑
                    // 若包在 "audio 在场" 里,设备拔出(管线置空)期间完成
                    // 的预处理会卡死 pending:step_playback 永久早退,画面
                    // 冻结、无声,attach 也被 pending 拦下(热拔插"卡一下
                    // 全没了"的死锁路径)。管线缺席时由 attach 后的
                    // resume_audio_tail 按当前进度续播。
                    if let Some(old) = self.last_stretch.replace(tmp.clone()) {
                        let _ = std::fs::remove_file(old);
                    }
                    if let Some(out) = &mut self.audio {
                        // clock.t = 冻结的起播点(加载等待)或当前进度
                        // (变速替换);play 内换算到压缩文件的素材时间
                        let t = self.clock.t;
                        out.play(&tmp, t, 1.0, speed as f64, fade_ms);
                        // 等待期结束:用户已暂停则 BGM 同步暂停
                        if self.audio_pending && !self.clock.playing {
                            let fade = if self.fade_audio { 40.0 } else { 0.0 };
                            out.pause(fade);
                        }
                    }
                    if self.audio_pending {
                        // 重置墙钟锚(等待时长不计入 dt)
                        self.audio_pending = false;
                        self.clock.wall_at = None;
                        self.send_status();
                    }
                }
                None => {
                    // 预处理失败:回退原文件变调
                    log::warn!("tempo 预处理失败,回退变调播放");
                    if let (Some(out), Some(src)) = (&mut self.audio, self.audio_path.clone()) {
                        out.play(&src, self.clock.t, speed, 1.0, 0.0);
                    }
                    self.audio_pending = false;
                    self.clock.wall_at = None;
                }
            },
            Command::Unload => {
                self.destroy_state();
                self.out.send(&Event::Unloaded);
            }
            Command::Pause => {
                self.clock.playing = false;
                self.user_paused = true;
                let fade = self.fade_swap_ms();
                if let Some(out) = &mut self.audio {
                    out.pause(fade);
                }
                let tween = kira::Tween {
                    duration: std::time::Duration::from_secs_f64(fade.max(0.0) / 1000.0),
                    ..kira::Tween::default()
                };
                for (_, _, h) in self.loop_playbacks.iter_mut() {
                    h.pause(tween);
                }
                // 立即向 UI 回报最新位置与暂停态,避免等待下一次每秒轮询
                self.send_status();
            }
            Command::Resume => {
                self.user_paused = false;
                if self.game.is_some() && !self.we_should_pause() {
                    self.clock.playing = true;
                    self.clock.wall_at = None;
                    let fade = self.fade_in_ms();
                    if let Some(out) = &mut self.audio {
                        out.resume(fade);
                    }
                    let tween = kira::Tween {
                        duration: std::time::Duration::from_secs_f64(fade.max(0.0) / 1000.0),
                        ..kira::Tween::default()
                    };
                    for (_, _, h) in self.loop_playbacks.iter_mut() {
                        h.resume(tween);
                    }
                    self.send_status();
                }
            }
            Command::Seek { ms } => {
                // 钳制到音频末尾以内:seek 落在 EOF 上/之外(UI 进度条拉满、
                // 或上一首的陈旧时长)会让 kira 流式声立刻终结 →
                // audio_alive=false;Lullaby 一类低 limit(物件早早结束)
                // 的谱面下一帧就判定曲终,表现为"点击立刻自动切歌"。
                // 留 500ms 余量,让结尾走自然结束路径。
                let ms = ms
                    .max(0.0)
                    .min((self.track_duration_ms - 500.0).max(0.0));
                // 视频 seek:倒退(管道只能向前推帧)与大前跳都重置管道,
                // 按新时刻 -ss 重起(冻旧帧 ~0.3s 后直接跳到位)。大前跳
                // 不重置的话泵按 4 帧/拍顺序追赶,30s @30fps ≈ 3.7s 的
                // 高速快进——观感即"动画很长"。小步前跳(≤2s)保留顺序
                // 追赶:画面连续推进,无冻结。
                let jump = ms - self.clock.t;
                if jump < -500.0 || jump > 2000.0 {
                    if let Some(sb) = &mut self.sb_layer {
                        sb.reset_video();
                    }
                }
                let was_eof = self.audio_eof;
                self.clock.seek(ms);
                self.ended_sent = false;
                self.audio_eof = false;
                self.stall_strikes = 0;
                self.audio_watch = (f64::NEG_INFINITY, None);
                let t = self.hs_time();
                self.hs_cursor = self.hs_events.partition_point(|e| e.time <= t);
                // SB 采样:seek 即停掉在播语音,游标按目标时刻重定位
                self.stop_sb_samples();
                self.sb_sample_cursor =
                    self.sb_samples.partition_point(|(t0, _, _)| *t0 as f64 <= t);
                self.stop_loops();
                // 曲终后 BGM 流已死(Stopped):对死流 seek 无效、后续
                // resume 也救不回 kira 句柄 —— 按当前会话形态原位重建
                // 流式声、从 seek 点续播(拖回重听)。不重建的话下一帧
                // `t >= limit && !audio_alive` 立即再判曲终:BGM 一个音
                // 都不放就跳下一首。
                // was_eof:句柄仍报 Playing,但解码已经停在文件尾,seek_to
                // 救不回,必须按死流原位重建。
                let stream_dead = was_eof
                    || self
                        .audio
                        .as_ref()
                        .is_some_and(|a| a.position_ms().is_none());
                if stream_dead {
                    self.revive_bgm_at(ms);
                    if self.clock.playing && !self.user_paused {
                        // seek = 新的播放意图(镜像 apply_load;UI 的 seek
                        // 后总跟 resume,这里先行置位让无 resume 的调用方
                        // 也成立)
                        self.clock.playing = true;
                        self.user_paused = false;
                    } else {
                        // 暂停/已停态 seek:流重建后立即回暂停,不得借机
                        // 开播(需要续播由显式 Resume 决定)
                        if let Some(out) = &mut self.audio {
                            out.pause(0.0);
                        }
                    }
                } else if let Some(out) = &mut self.audio {
                    out.seek(ms);
                }
            }
            Command::SetSpeed { x } => {
                // x 是用户倍速:实际会话速度还要乘上曲目速率 mod(DT/HT)
                self.user_speed = x.clamp(0.05, 16.0);
                let eff = (self.track_rate * self.user_speed).clamp(0.05, 16.0);
                self.clock.speed = eff;
                if self.pitch_preserve && (eff - 1.0).abs() > 1e-3 {
                    // 保持音调:后台重新预处理;旧速率播放继续到 AudioReady
                    // 无缝替换(约 1–2 秒后生效)
                    self.spawn_stretch(eff, 150.0);
                } else if self.last_stretch.is_some() {
                    // 变调路径(NC / 回到 1×):从 tempo 文件切回原文件
                    self.drop_stretch();
                    if let (Some(out), Some(src)) = (&mut self.audio, self.audio_path.clone()) {
                        out.play(&src, self.clock.t, eff, 1.0, 150.0);
                    }
                } else if let Some(out) = &mut self.audio {
                    out.set_rate(eff);
                }
            }
            Command::SetFail { .. } => {} // autoplay 模式无 Pass/Fail 层区分
            Command::SetLoop { on } => self.looping = on,
            Command::SetStartFromPreview { on } => self.start_from_preview = on,
            Command::Status => self.send_status(),
            Command::SetVolume { v } => {
                // 期望音量先落字段(管线重建后按它重放),再下发当前管线
                self.vol_bgm = v.clamp(0.0, 1.0);
                if let Some(out) = &mut self.audio {
                    out.set_volume(v);
                }
            }
            Command::SetAudioDevice { id } => {
                self.audio_device = id.clone().filter(|s| !s.is_empty());
                log::info!(
                    "[audio] 切换输出设备:{}",
                    self.audio_device.as_deref().unwrap_or("<系统默认>")
                );
                self.rebuild_audio();
            }
            Command::SetMaster { v } => {
                self.vol_master = v.clamp(0.0, 1.0);
                if let Some(out) = &mut self.audio {
                    out.set_master(v);
                }
            }
            Command::SetOffset { ms } => {
                // 实时生效:时间轴即时平移,已过/未过的事件由下帧游标自然对齐
                self.audio_offset_ms = ms;
                let t = self.hs_time();
                self.hs_cursor = self.hs_events.partition_point(|e| e.time <= t);
            }
            Command::SetHitsVolume { v } => {
                self.vol_hits = v.clamp(0.0, 1.0);
                if let Some(out) = &mut self.audio {
                    out.set_hits_volume(v);
                }
            }
            Command::SetBeatmapHitsounds { on } => {
                self.beatmap_hitsounds = on;
                self.reswap_hitsounds();
                self.clock.note_stall();
            }
            Command::SetFps { fps } => {
                self.fps = fps;
                self.frame_at = None;
            }
            Command::SetLog { on } => crate::logging::set_enabled(on),
            Command::SetFade { on } => {
                self.fade_audio = on;
            }
            Command::SetGameplayHidden { on } => {
                self.gameplay_hidden = on;
                if let Some(scene) = &mut self.scene {
                    scene.gameplay_hidden = on;
                }
            }
            Command::SetHud { on } => {
                self.hud_visible = on;
                if let Some(scene) = &mut self.scene {
                    scene.hud.visible = on;
                }
            }
            Command::SetPp { on } => {
                self.pp_display = on;
                if let Some(scene) = &mut self.scene {
                    scene.hud.pp_display = on;
                }
                // 途中开启:加载期 PP 关的谱面没有时间线,立即后台补算
                // 热注入(同谱面同 mods 重跑一遍,不打断播放)
                if on {
                    self.spawn_pp_backfill();
                }
            }
            Command::SetBpm { on } => {
                self.bpm_display = on;
                if let Some(scene) = &mut self.scene {
                    scene.hud.bpm_display = on;
                }
            }
            Command::SetJudgementCounter { on } => {
                self.judgement_counter = on;
                if let Some(scene) = &mut self.scene {
                    scene.hud.judgement_counter = on;
                }
            }
            Command::SetSongProgress { on } => {
                self.song_progress = on;
                if let Some(scene) = &mut self.scene {
                    scene.hud.song_progress = on;
                }
            }
            Command::SetStrainGraph { on } => {
                self.strain_graph = on;
                if let Some(scene) = &mut self.scene {
                    scene.hud.strain_graph = on;
                }
            }
            Command::SetBreakOverlay { on } => {
                self.break_overlay = on;
                if let Some(scene) = &mut self.scene {
                    scene.break_overlay = on;
                }
            }
            Command::SetKeyFlow { on } => {
                self.key_flow = on;
                if let Some(scene) = &mut self.scene {
                    scene.hud.key_flow = on;
                }
            }
            Command::PpReady { seq, game } => {
                // 过期任务(已切歌/重载):丢弃,不得把旧曲数据换上来
                if seq != self.load_seq {
                    return;
                }
                let Some(pp) = game else {
                    log::warn!("PP 补算失败(保持无 PP 显示)");
                    return;
                };
                let mut new_game = pp.0;
                // 复刻加载期的组合色处理(新 Arc 唯一持有 → get_mut 原地涂色)
                if let (Some(skin), Some(load)) = (self.skin.as_ref(), self.last_load.as_ref()) {
                    if let Some(g) = std::sync::Arc::get_mut(&mut new_game) {
                        game::apply_skin_combo_colours(g, skin, load.force_colours);
                    }
                }
                log::info!("PP 补算完成:时间线 {} 条,已热注入", new_game.pp_events.len());
                // 场景逐帧从 self.game 取数,下一拍 PP 计数器即有数;
                // 判定/快照/音效与原数据完全一致(autoplay 确定性),无缝
                self.game = Some(new_game);
            }
            Command::SetHitAnimations { on } => {
                self.hit_animations = on;
                if let Some(scene) = &mut self.scene {
                    scene.hit_animations = on;
                }
            }
            Command::SetBreakLighten { on } => {
                self.break_lighten = on;
                if let Some(scene) = &mut self.scene {
                    scene.break_lighten = on;
                }
            }
            Command::SetTorusDir { dir } => {
                self.font_overrides = match dir {
                    Some(p) if !p.trim().is_empty() => match FontOverrides::from_dir(Path::new(&p)) {
                        Ok(f) => {
                            log::info!("已加载自定义 Torus 字体: {} ({})", p, f.summary());
                            Some(f)
                        }
                        Err(e) => {
                            log::warn!("自定义 Torus 字体目录不可用({p}): {e}，回退内置 Exo 2");
                            None
                        }
                    },
                    _ => None,
                };
            }
            Command::SetWeControl {
                enabled,
                active,
                paused,
                sample_rate,
            } => {
                self.apply_we_control(event_loop, enabled, active, paused, sample_rate);
            }
            Command::SetWeAudioDelay { ms } => {
                if ms.is_finite() {
                    self.we_audio_delay_ms = ms.clamp(0.0, 250.0);
                }
            }
            Command::SetCursor { on } => {
                self.cursor_on = on;
                if let Some(scene) = &mut self.scene {
                    scene.show_cursor = on;
                }
            }
            Command::SetCursorSize { x } => {
                self.cursor_size = x.clamp(0.1, 2.0);
                if let Some(scene) = &mut self.scene {
                    scene.cursor_size = self.cursor_size;
                }
            }
            Command::SetSnakingIn { on } => {
                self.snaking_in = on;
                if let Some(scene) = &mut self.scene {
                    scene.snaking_in = on;
                }
            }
            Command::SetSnakingOut { on } => {
                self.snaking_out = on;
                if let Some(scene) = &mut self.scene {
                    scene.snaking_out = on;
                }
            }
            Command::SetCursorTrail { on } => {
                self.cursor_trail = on;
                if let Some(scene) = &mut self.scene {
                    scene.show_cursor_trail = on;
                }
            }
            Command::SetCursorRipples { on } => {
                self.cursor_ripples = on;
                if let Some(scene) = &mut self.scene {
                    scene.show_cursor_ripples = on;
                }
            }
            Command::SetKiaiFlash { on } => {
                self.kiai_flash = on;
                if let Some(scene) = &mut self.scene {
                    scene.kiai_flash = on;
                }
            }
            Command::SetSkin { skin, force_colours } => {
                let same = self.last_load.as_ref().is_some_and(|l| l.skin == skin);
                if same {
                    self.recolor_combo(force_colours);
                } else {
                    self.reswap_skin(skin, force_colours);
                    self.clock.note_stall();
                }
            }
            Command::SetBgOpacity { v } => {
                self.bg_opacity = v.clamp(0.0, 1.0);
                // 暗度逐实例预乘进故事板精灵(合成端不再乘),实时生效
                if let Some(sb) = &mut self.sb_layer {
                    sb.set_dim(self.bg_opacity);
                }
                if let Some(scene) = &mut self.scene {
                    if scene.has_bg {
                        scene.bg_opacity = Some(self.bg_opacity);
                    }
                }
            }
            Command::SetHidden { on } => {
                self.hd_on = on || self.track_hd;
                if let Some(scene) = &mut self.scene {
                    scene.hidden = self.hd_on;
                }
            }
            Command::SetFlashlight { on } => {
                self.fl_on = on || self.track_fl;
                if let Some(scene) = &mut self.scene {
                    scene.flashlight = self.fl_on;
                }
            }
            Command::SetVideo { on } => {
                self.video_enabled = on;
                if let Some(sb) = &mut self.sb_layer {
                    sb.set_video_enabled(on);
                }
            }
            Command::SetUpscale { mode, quality } => {
                // 热切换:视频链即时重建;BG 重解码→重放大→图集热换
                // (音乐/时钟/判定全保留,与皮肤热换同款机制)
                self.upscale_quality = quality.clone();
                let full = if mode.starts_with("anime4k") && matches!(quality.as_str(), "s" | "l" | "vl" | "ul") {
                    format!("{mode}-{quality}")
                } else {
                    mode.clone()
                };
                let m = osu_replay_render::UpscaleMode::parse(&full);
                self.upscale = m;
                if let Some(load) = &mut self.last_load {
                    load.upscale = full;
                    load.upscale_quality = quality;
                }
                if let Some(sb) = &mut self.sb_layer {
                    let (w, h) = self.scene_size;
                    sb.set_video_upscale(m, (w, h));
                }
                self.hot_swap_bg_upscale(m);
                self.clock.note_stall();
            }
            // 无缝切换:不重载、不打断音频,仅拆/建渲染会话与暂停/恢复播放
            Command::SetRenderMode { mode } => {
                let m = RenderMode::parse(&mode);
                if m != self.render_mode {
                    self.render_mode = m;
                    // 从"遮挡暂停播放"系切走:恢复播放(桌面可见场景)
                    if self.fs_paused && !m.pauses_playback_on_cover() && !self.covered {
                        self.fs_paused = false;
                        self.cover_resume_playback(event_loop);
                    }
                    self.sync_render(event_loop);
                }
            }
            Command::SetFfmpegBins { ffmpeg, ffprobe } => {
                // 仅供下次载入使用:不打断当前播放/渲染
                self.ffmpeg_bin = ffmpeg.map(PathBuf::from);
                self.ffprobe_bin = ffprobe.map(PathBuf::from);
            }
            Command::SetMonitor { device, monitor } => {
                self.monitor_device = device.filter(|s| !s.trim().is_empty());
                self.monitor = monitor.and_then(|v| match v.as_slice() {
                    [x, y, w, h] if *w > 0 && *h > 0 => Some((*x, *y, *w as u32, *h as u32)),
                    _ => None,
                });
                self.apply_monitor_layout(event_loop, true);
            }
            Command::SetDebugWindow { on } => {
                // --preview 启动参数优先:运行期切换对其无效
                if self.preview_size.is_none() && on != self.debug_window {
                    self.debug_window = on;
                    log::info!("[window] 调试窗口模式: {on},重建窗口");
                    if self.window.is_some() || self.is_headless_output() {
                        // 拆会话 + 销毁窗口,立即按新形态重走加载(挂桌面
                        // 或开调试窗口)。Destroyed 事件随后到达:两个方向
                        // 都不会重复 Reload —— 开启方向 helper 为真直接跳过;
                        // 关闭方向 on_detached 见窗口已 None 即返回。
                        self.destroy_state();
                        let _ = self.proxy.send_event(UserEvent::Cmd(Command::Reload));
                    }
                }
            }
            Command::Quit => {
                self.load_seq = self.load_seq.wrapping_add(1);
                self.cancel_gen.fetch_add(1, Ordering::SeqCst);
                if let Some(srv) = self.we_audio_server.take() {
                    srv.stop();
                }
                self.drop_stretch();
                self.out.send(&Event::Exited);
                event_loop.exit();
                return; // 已退出,不再上报状态
            }
        }
        if self.window.is_some() || self.game.is_some() {
            self.send_status();
        }
    }
}

impl WallApp {
    /// 推进一拍播放并渲染一帧(窗口 RedrawRequested 与 KDE 共享内存
    /// 发布路径共用的帧体)。
    fn on_redraw(&mut self) {
        if self.game.is_none() {
            return;
        }
        self.step_playback();
        self.render_frame();
        self.frame_count += 1;
        if self.fps_measure_at.elapsed() >= Duration::from_secs(1) {
            self.measured_fps = self.frame_count;
            self.frame_count = 0;
            self.fps_measure_at = Instant::now();
        }
        if self.status_at.elapsed() >= Duration::from_secs(1) {
            self.status_at = Instant::now();
            self.send_status();
        }
    }
}

impl ApplicationHandler<UserEvent> for WallApp {
    fn resumed(&mut self, _event_loop: &ActiveEventLoop) {}

    fn user_event(&mut self, event_loop: &ActiveEventLoop, ev: UserEvent) {
        match ev {
            UserEvent::Cmd(cmd) => self.handle_command(event_loop, cmd),
            UserEvent::CmdPending => self.flush_commands(event_loop),
            UserEvent::LoadPrepared { seq, generation, outcome } => {
                self.finish_load(event_loop, seq, generation, outcome);
            }
            UserEvent::AudioBuilt { seq, out } => self.attach_audio(seq, out),
            UserEvent::AudioDevices(evs) => self.on_device_events(&evs),
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: winit::window::WindowId,
        event: WindowEvent,
    ) {
        // 忽略已主动销毁旧窗口迟到的事件(如跨分辨率切屏重建 HWND 后旧窗口的
        // Destroyed/Resized),避免误触发 on_detached() 把新窗口也拆掉。
        if self.window.as_ref().is_none_or(|w| w.id() != window_id) {
            return;
        }
        match event {
            WindowEvent::Resized(size) => {
                if size.width > 0 && size.height > 0 {
                    self.desk = (size.width, size.height);
                    if let Some(surf) = &mut self.surf {
                        surf.resize(self.desk.0, self.desk.1);
                    }
                }
            }
            WindowEvent::RedrawRequested => self.on_redraw(),
            WindowEvent::KeyboardInput { event, .. } => {
                if !self.window_is_debug()
                    || event.state != ElementState::Pressed
                    || event.repeat
                {
                    return;
                }
                match event.logical_key {
                    Key::Named(NamedKey::F11) => {
                        if let Some(window) = &self.window {
                            let fullscreen = window.fullscreen().is_some();
                            window.set_fullscreen(if fullscreen {
                                None
                            } else {
                                Some(Fullscreen::Borderless(None))
                            });
                        }
                    }
                    Key::Named(NamedKey::Escape) => {
                        self.drop_stretch();
                        self.out.send(&Event::Exited);
                        event_loop.exit();
                    }
                    _ => {}
                }
            }
            WindowEvent::CloseRequested => {
                // 调试窗口:关闭即退出渲染进程;桌面挂接窗口不接受用户关闭
                if self.window_is_debug() {
                    self.drop_stretch();
                    self.out.send(&Event::Exited);
                    event_loop.exit();
                }
            }
            WindowEvent::Destroyed => {
                // 调试窗口只在退出时销毁;桌面挂接窗口被外部销毁视为 explorer 重启。
                if !self.window_is_debug() {
                    self.on_detached();
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // 每秒轮询(先于播放泵:暂停态没有窗口,遮挡检测仍需推进):
        // 桌面尺寸跟随 + 渲染自动暂停的遮挡检测
        if self.poll_at.elapsed() >= Duration::from_secs(1) {
            self.poll_at = Instant::now();
            // 音频构建超时兜底:WASAPI 在极端情况下可能不返回 —— 释放
            // 单飞锁让看门狗/探测可再次发起(卡住的构建线程随它去,
            // 结果回来时序号对不上会被丢弃,不占渲染线程)
            if self.audio_building
                && self.audio_build_at.elapsed() >= AUDIO_BUILD_TIMEOUT
            {
                log::warn!("[audio] 音频构建超时,允许重试");
                self.audio_building = false;
            }
            // 无输出设备(audio == None 且不在构建)时定期重试:插入/
            // 启用新设备后自动恢复发声(异步构建,见 rebuild_audio)
            if !self.we_enabled
                && self.audio.is_none()
                && !self.audio_building
                && self.audio_build_at.elapsed() >= AUDIO_PROBE
            {
                self.rebuild_audio();
            }
            // 尺寸与位置跟随:显示器热插拔 / 分辨率变化 / 排列变更(Win32 专属)
            #[cfg(windows)]
            if let Some(host) = self.host {
                if let Some(c) = self.we_container {
                    win::keep_we_container_on_top(c.container, c.shell_parent);
                } else {
                    // raised desktop:静态壁纸 WorkerW 浮上来会盖住画面。
                    // 每秒核对一次 z 序,缺了就请 shell 再生并压回最底。
                    win::keep_workerw_under(host.child);
                }
                self.apply_monitor_layout(event_loop, true);
            }
            // 遮挡检测(带迟滞:连续遮挡 1s 才触发,桌面重新可见 0.5s 即恢复)。
            // WE 联动模式下由 WE 的 setPaused 统一接管全屏/遮挡判断。
            #[cfg(windows)]
            if !self.we_enabled
                && !self.render_mode.pure()
                && self.render_mode != RenderMode::Always
                && self.game.is_some()
                && !self.window_is_debug()
                && (self.host.is_some() || self.wall_hwnd.is_some())
            {
                let covered = self.wall_hwnd.map(win::desktop_covered).unwrap_or(false);
                if covered != self.covered {
                    log::info!("[render] 桌面遮挡: {} → {}", self.covered, covered);
                    self.covered = covered;
                    self.covered_at = Instant::now();
                }
                let dwell = self.covered_at.elapsed();
                if (self.covered && dwell >= COVER_HOLD)
                    || (!self.covered && dwell >= UNCOVER_HOLD)
                {
                    // 播放暂停(边沿触发,fs_paused 防重入)
                    if self.render_mode.pauses_playback_on_cover() && self.game.is_some() {
                        if self.covered && !self.fs_paused {
                            self.fs_paused = true;
                            self.cover_pause_playback();
                        } else if !self.covered && self.fs_paused {
                            self.fs_paused = false;
                            self.cover_resume_playback(event_loop);
                        }
                    }
                    // 会话拆/建(AutoPause/FsSleep 遮挡拆、可见建)
                    if self.render_mode.drops_render_on_cover() {
                        self.sync_render(event_loop);
                    }
                }
            }
        }
        // WE 联动停用/暂停态：音画全停，休眠等待控制指令。
        if self.we_should_pause() {
            event_loop.set_control_flow(ControlFlow::WaitUntil(
                Instant::now() + Duration::from_millis(100),
            ));
            return;
        }
        // 无渲染会话(纯净模式 / 渲染暂停):事件循环自驱动
        // —— 音乐与打击音效照播(storyboard 预备再久也不停),只是不画。
        if self.game.is_some() && self.surf.is_none() {
            self.step_playback();
            if self.status_at.elapsed() >= Duration::from_secs(1) {
                self.status_at = Instant::now();
                self.send_status();
            }
            event_loop.set_control_flow(ControlFlow::WaitUntil(Instant::now() + PURE_TICK));
            return;
        }
        // ---- 无窗口离屏输出(KDE 共享内存):自己按帧率节流 ----
        if self.is_headless_output() {
            if self.surf.is_some() {
                let target_fps = if self.fps > 0 {
                    self.fps
                } else {
                    self.refresh_hz.max(1)
                };
                // 暂停态降频到 20fps(仍可即时响应 seek/设置微调,但不再空转占 GPU)。
                let fps = if self.clock.playing { target_fps } else { target_fps.min(20) };
                let period = Duration::from_secs_f64(1.0 / fps as f64);
                let now = Instant::now();
                // 容忍 Windows WaitUntil 毫秒截断导致的 <1ms 早醒，避免多睡一拍触发丢帧。
                const EARLY_WAKE_TOLERANCE: Duration = Duration::from_millis(1);
                match self.frame_at {
                    Some(last) if now + EARLY_WAKE_TOLERANCE < last + period => {
                        event_loop.set_control_flow(ControlFlow::WaitUntil(last + period));
                    }
                    prev => {
                        // 固定步进节拍:按 `last + period` 推进而非 `now`,避免每次唤醒
                        // 抖动与帧耗时不断累积漂移;
                        // 落后超过 1 整帧时重新对齐到 `now` 防止连发追帧。
                        let anchor = match prev {
                            Some(last) if now.saturating_duration_since(last + period) <= period => {
                                last + period
                            }
                            _ => now,
                        };
                        self.frame_at = Some(anchor);
                        let started = Instant::now();
                        self.on_redraw();
                        // 帧耗时超过目标 2 倍 = 这一拍被 GPU/回读拖住;节流 5s 报一次
                        let cost = started.elapsed();
                        if cost > period.mul_f32(2.0)
                            && cost > Duration::from_millis(50)
                            && self.stall_log_at.elapsed() >= Duration::from_secs(5)
                        {
                            self.stall_log_at = Instant::now();
                            log::warn!(
                                "[render] 帧耗时 {:.1}ms 超过目标 {:.1}ms(目标 {}fps)",
                                cost.as_secs_f64() * 1000.0,
                                period.as_secs_f64() * 1000.0,
                                fps
                            );
                        }
                        event_loop.set_control_flow(ControlFlow::WaitUntil(anchor + period));
                    }
                }
            } else {
                event_loop.set_control_flow(ControlFlow::WaitUntil(
                    Instant::now() + Duration::from_millis(100),
                ));
            }
            return;
        }

        // 帧率门限:0 = 跟随屏幕刷新率(不节流);否则按目标帧率节流重绘。
        // 关键:未到帧边界时必须用 ControlFlow::WaitUntil 定时唤醒 —— 只
        // 跳过 request_redraw 而不设唤醒源的话,事件循环会休眠,壁纸冻结。
        // 动画(缩圈等)由主时钟采样,速度不随帧率变化,帧率只决定采样密度。
        let Some(w) = &self.window else { return };
        let now = Instant::now();
        match self.fps {
            0 => w.request_redraw(),
            fps => {
                let min_dt = Duration::from_secs_f64(1.0 / fps as f64);
                const EARLY_WAKE_TOLERANCE: Duration = Duration::from_millis(1);
                match self.frame_at {
                    Some(last) if now + EARLY_WAKE_TOLERANCE < last + min_dt => {
                        event_loop.set_control_flow(ControlFlow::WaitUntil(last + min_dt));
                    }
                    prev => {
                        let anchor = match prev {
                            Some(last) if now.saturating_duration_since(last + min_dt) <= min_dt => {
                                last + min_dt
                            }
                            _ => now,
                        };
                        self.frame_at = Some(anchor);
                        w.request_redraw();
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod hits_cache_tests {
    use super::*;

    /// 手工最小 PCM16 单声道 wav(长度即层身份:谱面文件原样透传,
    /// 内置默认是另一套字节)。
    fn tiny_wav(frames: usize) -> Vec<u8> {
        let data_len = frames * 2;
        let mut out = Vec::with_capacity(44 + data_len);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&((36 + data_len) as u32).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&44100u32.to_le_bytes());
        out.extend_from_slice(&88200u32.to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data_len as u32).to_le_bytes());
        out.extend(std::iter::repeat(0u8).take(data_len));
        out
    }

    /// 播放途中开关谱面音效 = 原位重载同谱面:缓存不得让关状态命中
    /// 开状态的旧解析(谱面文件 vs 皮肤/内置,字节不同),来回切换各自
    /// 稳定。
    #[test]
    fn toggle_reresolves_instead_of_stale_cache() {
        let dir = std::env::temp_dir().join(format!("aria_bm_toggle_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let wav = tiny_wav(2205); // 50ms
        std::fs::write(dir.join("soft-hitnormal.wav"), &wav).unwrap();
        let store = osu_replay_render::hitsound::DirectorySampleStore::new(&dir);
        let skin = skin::load_skin(None).unwrap();
        let slot = osu_replay_render::hitsound::SampleSlot::Bank {
            bank: "soft",
            name: "hitnormal",
            custom: 1,
        };

        let mut cache: HashMap<(String, String), Option<Vec<u8>>> = HashMap::new();
        let on = resolve_slot_sample(&mut cache, None, "map.osu", &slot, false, Some(&store), &skin)
            .expect("开状态应命中谱面文件");
        assert_eq!(on.len(), wav.len(), "谱面 wav 原样透传");
        let off = resolve_slot_sample(&mut cache, None, "map.osu", &slot, false, None, &skin)
            .expect("关状态应回退内置默认");
        assert_ne!(off.len(), on.len(), "关状态不得沿用开状态的缓存字节");

        // 来回切换:各自缓存项命中,结果稳定
        let on2 = resolve_slot_sample(&mut cache, None, "map.osu", &slot, false, Some(&store), &skin).unwrap();
        let off2 = resolve_slot_sample(&mut cache, None, "map.osu", &slot, false, None, &skin).unwrap();
        assert_eq!(on2.len(), on.len());
        assert_eq!(off2.len(), off.len());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn audio_duration_ms_cancellable_stops_immediately() {
        let missing = std::path::Path::new("/nonexistent/audio.mp3");
        assert_eq!(audio_duration_ms_cancellable(missing, None, &|| true), None);
    }

    #[test]
    fn coalesce_commands_drops_earlier_loads_even_across_setters() {
        let mk_load = |p: &str| Command::Load {
            path: p.into(),
            diff: None,
            fail: false,
            speed: 1.0,
            start: 0.0,
            start_from_preview: false,
            loop_playback: false,
            manifest: None,
            skin: None,
            force_colours: false,
            hidden: false,
            flashlight: false,
            mods: 0,
            storyboard: true,
            video: true,
            beatmap_hitsounds: true,
            upscale: "off".into(),
            monitor: None,
            monitor_device: None,
            upscale_quality: "m".into(),
        };
        let cmds = coalesce_commands(vec![
            mk_load("a.osu"),
            Command::SetFade { on: true },
            mk_load("b.osu"),
            Command::SetBgOpacity { v: 0.5 },
            mk_load("c.osu"),
            Command::SetHud { on: true },
        ]);
        let loads: Vec<String> = cmds
            .iter()
            .filter_map(|c| match c {
                Command::Load { path, .. } => Some(path.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(loads, vec!["c.osu"]);
        assert_eq!(cmds.len(), 4);
    }

    #[test]
    fn scene_size_preserves_aspect_with_long_edge_cap() {
        assert_eq!(scene_size_with_cap(1920, 1080, 2560), (1920, 1080));
        assert_eq!(scene_size_with_cap(2560, 1440, 2560), (2560, 1440));
        assert_eq!(scene_size_with_cap(2560, 1600, 2560), (2560, 1600));
        assert_eq!(scene_size_with_cap(3440, 1440, 2560), (2560, 1072));
        assert_eq!(scene_size_with_cap(3840, 2160, 2560), (2560, 1440));
        assert_eq!(scene_size_with_cap(1080, 1920, 2560), (1080, 1920));
        assert_eq!(scene_size_with_cap(2160, 3840, 2560), (1440, 2560));
        assert_eq!(scene_size_with_cap(1921, 1081, 2560), (1920, 1080));
        assert_eq!(scene_size_with_cap(3440, 1440, 1920), (1920, 804));
    }
}
