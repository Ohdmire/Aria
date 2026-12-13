//! Linux dmabuf 零拷贝输出。
//!
//! Windows 上壁纸进程自己拥有 WorkerW 子窗口,`present` 直接进 DWM;KDE
//! Wayland 下壁纸只能是 plasmashell 桌面 containment 里的 QML item,画面
//! 必须跨进程交给 plasmashell。这条链路之前是"GPU 回读 → CPU 拷贝 →
//! QML 纹理上传",1440p 下 plasmashell 每帧要烧 ~12ms。
//!
//! 这里把渲染目标导出成 **dmabuf**(Linux 版的 D3D11 shared texture):
//!
//! 1. 在 wgpu 的 Vulkan 设备上建一个可导出内存的 `VkImage`
//!    (`VK_EXT_external_memory_dma_buf` + `VK_KHR_external_memory_fd`);
//! 2. 用 wgpu 自己的 encoder 把场景 target 拷进这个图像
//!    (`create_texture_from_hal` 把外部图像包成 wgpu 纹理,走 wgpu 的
//!    队列/屏障,不和 wgpu 抢 `vkQueueSubmit`);
//! 3. `vkGetMemoryFdKHR` 拿到 fd,通过 unix socket 一次性交给 plasmashell
//!    的壁纸控件(SCM_RIGHTS);之后每帧只更新共享内存里的序号。
//!
//! 消费端(插件)把 fd 用 EGL 导入成 GL 纹理直接采样,不再有 CPU 像素
//! 拷贝和纹理上传。

use std::ffi::{c_void, CString};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::Arc;

use ash::vk;
use osu_replay_render::render::Renderer;

/// DRM_FORMAT_ARGB8888(`AR24`):小端内存里就是 B,G,R,A,对应
/// 渲染目标 `Bgra8Unorm`。
pub const FOURCC_ARGB8888: u32 = 0x3432_5241;
/// 与 QML 控件约定的握手版本。
const PROTO_VERSION: u32 = 1;
/// 四缓冲:支持 1 帧异步 GPU 流水线(1 槽 GPU 在写 + 1 槽上一帧待发 +
/// 1 槽 plasmashell 正在采样 + 1 槽富余),高刷下零写读冲突。
const SLOTS: usize = 4;

/// 一个导出槽位。image/memory 的所有权在 `DropCallback` 里,纹理 drop 时
/// 才 destroy/free,所以这里只留 fd / 行距 / 拷贝目标。
struct Slot {
    fd: OwnedFd,
    stride: u64,
    /// 包成 wgpu 纹理(拷贝目标)。
    texture: wgpu::Texture,
}

pub struct Exporter {
    width: u32,
    height: u32,
    slots: Vec<Slot>,
    next: usize,
    /// 首帧尚未发布:首帧立即同步发布避免黑屏延迟,之后切入 1 帧流水线。
    first_frame: bool,
    /// 上一帧在途 GPU 提交(槽位下标 + SubmissionIndex):下一帧提交后再等
    /// 上一帧完成并发布,让 CPU 建帧与 GPU 渲染并行,消除每帧 PollType::Wait 气泡。
    pending: Option<(usize, Option<wgpu::SubmissionIndex>)>,
    socket: Option<PathBuf>,
}

impl Exporter {
    /// 为给定渲染器创建 N 个 dmabuf 槽位,并在
    /// `$XDG_RUNTIME_DIR/aria-wallpaper.sock` 上等消费端来取 fd。
    pub fn new(renderer: &Renderer) -> Result<Exporter, String> {
        let (width, height) = (renderer.width, renderer.height);
        let device = renderer.device();
        // as_hal 返回持锁 guard；建完 hal_tex 后先释放 guard 再调用 create_texture_from_hal，避免重入锁。
        let (raw_slots, device_local) = unsafe {
            let hal_dev = device
                .as_hal::<wgpu::hal::api::Vulkan>()
                .ok_or("dmabuf 需要 wgpu 的 Vulkan 后端(WGPU_BACKEND=vulkan)")?;
            let raw_device = hal_dev.raw_device();
            let vk_device = raw_device.handle();
            let mem_props = hal_dev
                .shared_instance()
                .raw_instance()
                .get_physical_device_memory_properties(hal_dev.raw_physical_device());
            let get_memory_fd = load_get_memory_fd(vk_device)?;
            let mut raw_slots = Vec::with_capacity(SLOTS);
            let mut is_vram = false;
            for _ in 0..SLOTS {
                let (fd, stride, hal_tex, vram) = create_hal_slot(
                    &hal_dev,
                    raw_device,
                    vk_device,
                    &mem_props,
                    get_memory_fd,
                    width,
                    height,
                )?;
                is_vram = vram;
                raw_slots.push((fd, stride, hal_tex));
            }
            (raw_slots, is_vram)
        };
        let desc = wgpu::TextureDescriptor {
            label: Some("aria dmabuf"),
            size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Bgra8Unorm,
            usage: wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        };
        let slots = raw_slots
            .into_iter()
            .map(|(fd, stride, hal_tex)| {
                let texture = unsafe {
                    device.create_texture_from_hal::<wgpu::hal::api::Vulkan>(
                        hal_tex,
                        &desc,
                        wgpu_types::TextureUses::UNINITIALIZED,
                        false,
                    )
                };
                Slot { fd, stride, texture }
            })
            .collect::<Vec<_>>();
        log::info!(
            "[kde] dmabuf 零拷贝就绪:{}x{} × {} 槽(线性 tiling, {})",
            width,
            height,
            SLOTS,
            if device_local { "VRAM DEVICE_LOCAL" } else { "系统内存回退" }
        );

        let mut exporter = Exporter {
            width,
            height,
            slots,
            next: 0,
            first_frame: true,
            pending: None,
            socket: None,
        };
        if let Err(e) = exporter.serve() {
            log::warn!("[kde] dmabuf socket 启动失败,退回共享内存拷贝: {e}");
            return Err(e);
        }
        Ok(exporter)
    }

    /// 将场景命令与 dmabuf 拷贝合并为**单次提交**,并走 1 帧异步流水线:
    /// - 首帧立即等待完成并发布(避免起播黑屏);
    /// - 后续帧提交本帧后只等待**上一帧**的 `SubmissionIndex` 完成再发布上一帧,
    ///   让本帧 GPU 执行与下一帧 CPU 场景构建并行,消除每帧排干管线的停顿。
    ///
    /// 返回 `Some(stride)` 表示应当递增共享内存 `seq` 发布刚完成的槽位;
    /// 槽位严格按 `0, 1, ..., SLOTS-1` 顺序发布,满足读者 `(seq - 1) % SLOTS`。
    pub fn submit_and_publish(
        &mut self,
        renderer: &Renderer,
        mut enc: wgpu::CommandEncoder,
    ) -> Option<u32> {
        let idx = self.next % SLOTS;
        self.next = (self.next + 1) % SLOTS;
        let src = renderer.target_texture().as_image_copy();
        let dst = self.slots[idx].texture.as_image_copy();
        let extent = wgpu::Extent3d {
            width: self.width,
            height: self.height,
            depth_or_array_layers: 1,
        };
        enc.copy_texture_to_texture(src, dst, extent);
        let sub = renderer.queue().submit(Some(enc.finish()));
        let device = renderer.device();
        if self.first_frame {
            self.first_frame = false;
            let _ = device.poll(wgpu::PollType::Wait {
                submission_index: sub,
                timeout: None,
            });
            return Some(self.slots[idx].stride as u32);
        }
        if let Some((prev_idx, prev_sub)) = self.pending.replace((idx, sub)) {
            let _ = device.poll(wgpu::PollType::Wait {
                submission_index: prev_sub,
                timeout: None,
            });
            return Some(self.slots[prev_idx].stride as u32);
        }
        None
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// 在 unix socket 上把槽位 fd 交给消费端(每次连接发一遍)。
    fn serve(&mut self) -> Result<(), String> {
        let path = socket_path().ok_or("无法定位 XDG_RUNTIME_DIR")?;
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path)
            .map_err(|e| format!("绑定 {} 失败:{e}", path.display()))?;
        let mut payload = Vec::with_capacity(40);
        payload.extend_from_slice(&0x4149_5241u32.to_le_bytes()); // "ARIA"
        payload.extend_from_slice(&PROTO_VERSION.to_le_bytes());
        payload.extend_from_slice(&self.width.to_le_bytes());
        payload.extend_from_slice(&self.height.to_le_bytes());
        payload.extend_from_slice(&(SLOTS as u32).to_le_bytes());
        payload.extend_from_slice(&FOURCC_ARGB8888.to_le_bytes());
        payload.extend_from_slice(&(self.slots[0].stride as u32).to_le_bytes());
        payload.extend_from_slice(&0u32.to_le_bytes()); // plane offset
        payload.extend_from_slice(&0u64.to_le_bytes()); // modifier(线性)
        payload.extend_from_slice(&0u32.to_le_bytes()); // reserved
        let fds: Vec<RawFd> = self.slots.iter().map(|s| s.fd.as_raw_fd()).collect();
        let fds = Arc::new(fds);
        let payload = Arc::new(payload);
        std::thread::Builder::new()
            .name("aria-dmabuf".into())
            .spawn(move || {
                for conn in listener.incoming() {
                    let Ok(conn) = conn else { continue };
                    let mut dup: Vec<RawFd> = Vec::with_capacity(fds.len());
                    for fd in fds.iter() {
                        let d = unsafe { libc::dup(*fd) };
                        if d >= 0 {
                            dup.push(d);
                        }
                    }
                    if let Err(e) = send_fds(conn.as_raw_fd(), &payload, &dup) {
                        log::warn!("[kde] 发送 dmabuf fd 失败: {e}");
                    }
                    for fd in dup {
                        unsafe { libc::close(fd) };
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        self.socket = Some(path);
        Ok(())
    }
}

impl Drop for Exporter {
    fn drop(&mut self) {
        // 槽位的 wgpu 纹理先 drop(会触发 DropCallback 销毁 image/释放内存)
        self.slots.clear();
        if let Some(p) = &self.socket {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn socket_path() -> Option<PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .or_else(|| Some(PathBuf::from("/tmp")))?;
    Some(dir.join("aria-wallpaper-dmabuf.sock"))
}

/// `vkGetDeviceProcAddr(vk_device, "vkGetMemoryFdKHR")`。
/// 返回的函数指针在设备存活期间一直有效。
unsafe fn load_get_memory_fd(
    vk_device: vk::Device,
) -> Result<unsafe extern "system" fn(vk::Device, *const vk::MemoryGetFdInfoKHR<'_>, *mut RawFd) -> vk::Result, String>
{
    let name = CString::new("vkGetDeviceProcAddr").unwrap();
    // ash 用 RTLD_LOCAL 载入 libvulkan,它的符号不在 RTLD_DEFAULT 里;
    // 自己 dlopen 同一个 loader 再取符号(同一个实例,句柄通用)。句柄
    // 故意不 dlclose —— loader 活得比本进程的 Vulkan 设备久。
    let lib = CString::new("libvulkan.so.1").unwrap();
    let handle = unsafe { libc::dlopen(lib.as_ptr(), libc::RTLD_NOW) };
    let sym = if handle.is_null() {
        unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) }
    } else {
        unsafe { libc::dlsym(handle, name.as_ptr()) }
    };
    if sym.is_null() {
        return Err("libvulkan 未加载/找不到 vkGetDeviceProcAddr".into());
    }
    let get_proc: unsafe extern "system" fn(vk::Device, *const std::ffi::c_char) -> *const c_void =
        unsafe { std::mem::transmute(sym) };
    let fn_name = CString::new("vkGetMemoryFdKHR").unwrap();
    let p = unsafe { get_proc(vk_device, fn_name.as_ptr()) };
    if p.is_null() {
        return Err("VK_KHR_external_memory_fd 不可用".into());
    }
    Ok(unsafe { std::mem::transmute(p) })
}

/// 挑选 dmabuf 内存类型:优先 `DEVICE_LOCAL_BIT`(留在 VRAM 内,避免每帧
/// 1440p 画面经 PCIe 往返系统内存),无可用 VRAM 类型时才回退首个兼容类型。
fn select_dmabuf_memory_type(
    type_bits: u32,
    props: &vk::PhysicalDeviceMemoryProperties,
) -> Option<(u32, bool)> {
    let count = props.memory_type_count.min(32);
    for i in 0..count {
        if (type_bits & (1 << i)) != 0
            && props.memory_types[i as usize]
                .property_flags
                .contains(vk::MemoryPropertyFlags::DEVICE_LOCAL)
        {
            return Some((i, true));
        }
    }
    for i in 0..count {
        if (type_bits & (1 << i)) != 0 {
            return Some((i, false));
        }
    }
    None
}

fn create_hal_slot(
    hal_dev: &wgpu::hal::vulkan::Device,
    raw_device: &ash::Device,
    vk_device: vk::Device,
    mem_props: &vk::PhysicalDeviceMemoryProperties,
    get_memory_fd: unsafe extern "system" fn(
        vk::Device,
        *const vk::MemoryGetFdInfoKHR<'_>,
        *mut RawFd,
    ) -> vk::Result,
    width: u32,
    height: u32,
) -> Result<(OwnedFd, u64, wgpu::hal::vulkan::Texture, bool), String> {
    let _ = vk_device;
    let mut ext_image = vk::ExternalMemoryImageCreateInfo::default()
        .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let image_info = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(vk::Format::B8G8R8A8_UNORM)
        .extent(vk::Extent3D { width, height, depth: 1 })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        // 线性:EGL 导入最稳(NVIDIA 对带 modifier 的 dmabuf 支持有限)
        .tiling(vk::ImageTiling::LINEAR)
        .usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::SAMPLED)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .push_next(&mut ext_image);
    let image = unsafe { raw_device.create_image(&image_info, None) }
        .map_err(|e| format!("vkCreateImage 失败:{e}"))?;

    let req = unsafe { raw_device.get_image_memory_requirements(image) };
    let (type_index, is_vram) = select_dmabuf_memory_type(req.memory_type_bits, mem_props)
        .ok_or("找不到兼容的 dmabuf Vulkan 内存类型")?;
    let mut export_info = vk::ExportMemoryAllocateInfo::default()
        .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
    let alloc_info = vk::MemoryAllocateInfo::default()
        .allocation_size(req.size)
        .memory_type_index(type_index)
        .push_next(&mut export_info)
        .push_next(&mut dedicated);
    let memory = unsafe { raw_device.allocate_memory(&alloc_info, None) }
        .map_err(|e| format!("vkAllocateMemory 失败:{e}"))?;
    unsafe { raw_device.bind_image_memory(image, memory, 0) }
        .map_err(|e| format!("vkBindImageMemory 失败:{e}"))?;

    let layout = unsafe {
        raw_device.get_image_subresource_layout(
            image,
            vk::ImageSubresource::default()
                .aspect_mask(vk::ImageAspectFlags::COLOR)
                .mip_level(0)
                .array_layer(0),
        )
    };
    let fd_raw = unsafe {
        let mut fd: RawFd = -1;
        let info = vk::MemoryGetFdInfoKHR::default()
            .memory(memory)
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        (get_memory_fd)(vk_device, &info, &mut fd).result().map_err(|e| format!("vkGetMemoryFdKHR 失败:{e}"))?;
        fd
    };
    if fd_raw < 0 {
        return Err("vkGetMemoryFdKHR 返回无效 fd".into());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd_raw) };

    // 包成 wgpu 纹理:走 wgpu 自己的队列做拷贝,不和 wgpu 抢 vkQueueSubmit。
    let hal_desc = wgpu::hal::TextureDescriptor {
        label: Some("aria-dmabuf"),
        size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Bgra8Unorm,
        usage: wgpu_types::TextureUses::COPY_DST,
        memory_flags: wgpu::hal::MemoryFlags::empty(),
        texture_binding_view_dimension: None,
        view_formats: vec![],
    };
    // DropCallback 要求 Send + Sync;用地址避免裸指针的 auto-trait 问题。
    let dev_addr = raw_device as *const ash::Device as usize;
    let drop_cb: wgpu::hal::DropCallback = {
        Box::new(move || unsafe {
            let dev = &*(dev_addr as *const ash::Device);
            dev.destroy_image(image, None);
            dev.free_memory(memory, None);
        })
    };
    let hal_tex = unsafe {
        hal_dev.texture_from_raw(
            image,
            &hal_desc,
            Some(drop_cb),
            wgpu::hal::vulkan::TextureMemory::External,
        )
    };
    Ok((fd, layout.row_pitch, hal_tex, is_vram))
}

fn send_fds(sock: RawFd, payload: &[u8], fds: &[RawFd]) -> std::io::Result<()> {
    let mut iov = libc::iovec {
        iov_base: payload.as_ptr() as *mut c_void,
        iov_len: payload.len(),
    };
    let fd_bytes = std::mem::size_of_val(fds);
    let mut cmsg_buf = vec![0u8; unsafe { libc::CMSG_SPACE(fd_bytes as u32) } as usize];
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cmsg_buf.as_mut_ptr() as *mut c_void;
    msg.msg_controllen = cmsg_buf.len();
    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        if cmsg.is_null() {
            return Err(std::io::Error::other("cmsg 初始化失败"));
        }
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(fd_bytes as u32) as usize;
        std::ptr::copy_nonoverlapping(fds.as_ptr() as *const u8, libc::CMSG_DATA(cmsg), fd_bytes);
    }
    let n = unsafe { libc::sendmsg(sock, &msg, 0) };
    if n < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 兼容位同时包含系统内存(type 0)和 VRAM DEVICE_LOCAL(type 1)时,必须选 VRAM。
    #[test]
    fn select_dmabuf_memory_type_prefers_device_local() {
        let mut props = vk::PhysicalDeviceMemoryProperties::default();
        props.memory_type_count = 3;
        props.memory_types[0].property_flags = vk::MemoryPropertyFlags::empty();
        props.memory_types[1].property_flags = vk::MemoryPropertyFlags::DEVICE_LOCAL;
        props.memory_types[2].property_flags =
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;

        assert_eq!(select_dmabuf_memory_type(0b111, &props), Some((1, true)));
        // 无 DEVICE_LOCAL 兼容位时回退首个兼容类型
        assert_eq!(select_dmabuf_memory_type(0b101, &props), Some((0, false)));
        assert_eq!(select_dmabuf_memory_type(0, &props), None);
    }
}