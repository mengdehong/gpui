mod gles;
mod vulkan;

use self::gles::GlesVideo;
use self::vulkan::{ExternalImageRef, PooledSemaphore, VulkanVideo, import_sync_file_to_dmabuf};
use crate::wgpu_renderer::SurfaceParams;
use anyhow::{Context as _, Result, ensure};
use ash::vk;
use gpui::{AtlasTextureId, AtlasTile, PaintSurface};
use parking_lot::{Condvar, Mutex};
use smallvec::SmallVec;
use std::{
    collections::VecDeque,
    os::fd::{AsRawFd, OwnedFd},
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};
use video_frame::{
    SharedFrame, VideoRange,
    linux::{Buffer, Decoded, DecodedSourceKind, DmaSurface, Frame, GpuUse, Target},
    yuv::{HDR_LUT_EDGE, HdrToSdr, Plane, Planes, Transfer},
};
use wgpu::hal::api::Vulkan;
pub(crate) use vulkan::open_device;

const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

pub(crate) struct VideoAtlas {
    backend: VideoBackend,
    pub(crate) hdr_surface: bool,
    dummy_2d_view: wgpu::TextureView,
    dummy_3d_view: wgpu::TextureView,
    sampler: wgpu::Sampler,
    surface_uniforms: Vec<wgpu::Buffer>,
    hdr_lut: Option<HdrLut>,
    lut_generation: u64,
    sw_yuv: Option<SwYuvTextures>,
    completions: Option<VideoCompletions>,
}

enum VideoBackend {
    Vulkan(VulkanVideo),
    Gles(GlesVideo),
}

struct HdrLut {
    key: HdrToSdr,
    generation: u64,
    _texture: wgpu::Texture,
    view: wgpu::TextureView,
}

struct SwYuvTextures {
    coded_size: [u32; 2],
    planes: Planes,
    textures: SmallVec<[wgpu::Texture; 3]>,
    views: SmallVec<[wgpu::TextureView; 3]>,
    bind_groups: SmallVec<[((usize, u64), wgpu::BindGroup); 2]>,
}

struct VideoImports<T>(VecDeque<(Weak<Buffer>, T)>);

struct VideoCompletions {
    state: Arc<CompletionState>,
}

struct CompletionState {
    pending: AtomicUsize,
    submit_seq: AtomicU64,
    stopped: AtomicBool,
    idle_sync_fd: Mutex<Option<OwnedFd>>,
    wake: Condvar,
}

pub(crate) struct PreparedSurfaceDraw {
    pub(crate) surface_index: usize,
    pub(crate) bind_group: wgpu::BindGroup,
}

pub(crate) struct PreparedVideoFrame {
    pub(crate) draws: SmallVec<[PreparedSurfaceDraw; 2]>,
    external_images: SmallVec<[ExternalImageRef; 4]>,
    wait_semaphores: SmallVec<[PooledSemaphore; 2]>,
    signal_semaphore: Option<PooledSemaphore>,
    path_a_dmabufs: SmallVec<[Arc<DmaSurface>; 2]>,
    path_b_buffers: SmallVec<[Arc<Buffer>; 2]>,
    retained: SmallVec<[RetainedVideo; 2]>,
    consumed: SmallVec<[SharedFrame; 2]>,
}

enum RetainedVideo {
    Decoded(#[allow(dead_code)] Arc<Decoded>),
    DmaBuf(#[allow(dead_code)] GpuUse),
}

impl PreparedVideoFrame {
    pub(crate) fn has_external_vulkan(&self) -> bool {
        !self.external_images.is_empty()
    }

    pub(crate) fn draw_for(&self, surface_index: usize) -> Option<&wgpu::BindGroup> {
        self.draws
            .iter()
            .find(|draw| draw.surface_index == surface_index)
            .map(|draw| &draw.bind_group)
    }
}

impl VideoAtlas {
    pub(crate) fn new(adapter: &wgpu::Adapter, device: Arc<wgpu::Device>) -> Option<Self> {
        let backend = match adapter.get_info().backend {
            wgpu::Backend::Vulkan => VideoBackend::Vulkan(VulkanVideo::new(adapter, device.clone())?),
            wgpu::Backend::Gl => VideoBackend::Gles(GlesVideo::new(&device)?),
            _ => return None,
        };
        let dummy_2d = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("video dummy 2d"),
            size: wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: FORMAT,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let dummy_2d_view = dummy_2d.create_view(&wgpu::TextureViewDescriptor::default());
        let dummy_3d = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("video dummy 3d"),
            size: wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D3,
            format: FORMAT,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let dummy_3d_view = dummy_3d.create_view(&wgpu::TextureViewDescriptor::default());
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("video surface sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Some(Self {
            backend,
            hdr_surface: false,
            dummy_2d_view,
            dummy_3d_view,
            sampler,
            surface_uniforms: Vec::new(),
            hdr_lut: None,
            lut_generation: 0,
            sw_yuv: None,
            completions: None,
        })
    }

    pub(crate) fn target(&self) -> Target {
        match &self.backend {
            VideoBackend::Vulkan(backend) => {
                let mut target = backend.target();
                target.hdr &= self.hdr_surface;
                target
            }
            VideoBackend::Gles(backend) => backend.target(),
        }
    }

    pub(crate) fn clear(&mut self) {
        self.sw_yuv = None;
        self.hdr_lut = None;
        self.surface_uniforms.clear();
        match &mut self.backend {
            VideoBackend::Vulkan(backend) => backend.discard_imports(),
            VideoBackend::Gles(backend) => backend.discard_imports(),
        }
    }

    pub(crate) fn prune(&mut self) {
        match &mut self.backend {
            VideoBackend::Vulkan(backend) => {
                let _ = backend.prune_imports();
            }
            VideoBackend::Gles(backend) => {
                let _ = backend.prune_imports();
            }
        }
    }

    pub(crate) fn texture_bytes(&self, _id: AtlasTextureId) -> usize {
        0
    }

    pub(crate) fn remove(&mut self, _tile: AtlasTile) {}

    pub(crate) fn prepare_surfaces(
        &mut self,
        device: &Arc<wgpu::Device>,
        queue: &wgpu::Queue,
        surface_layout: &wgpu::BindGroupLayout,
        surfaces: &[PaintSurface],
        output_encoding: u32,
    ) -> PreparedVideoFrame {
        let mut prepared = PreparedVideoFrame {
            draws: SmallVec::new(),
            external_images: SmallVec::new(),
            wait_semaphores: SmallVec::new(),
            signal_semaphore: None,
            path_a_dmabufs: SmallVec::new(),
            path_b_buffers: SmallVec::new(),
            retained: SmallVec::new(),
            consumed: SmallVec::new(),
        };

        if surfaces.is_empty() {
            return prepared;
        }

        let mut slot = 0usize;
        for (surface_index, surface) in surfaces.iter().enumerate() {
            let Some(frame) = &surface.video_frame else {
                continue;
            };
            while self.surface_uniforms.len() <= slot {
                self.surface_uniforms
                    .push(device.create_buffer(&wgpu::BufferDescriptor {
                        label: Some("video surface params"),
                        size: std::mem::size_of::<SurfaceParams>() as u64,
                        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                        mapped_at_creation: false,
                    }));
            }

            let result = match frame {
                SharedFrame::Decoded(decoded) => self.prepare_decoded(
                    device,
                    queue,
                    surface_layout,
                    surface,
                    decoded,
                    slot,
                    output_encoding,
                    &mut prepared,
                ),
                SharedFrame::DmaBuf(dma_frame) => self.prepare_dmabuf(
                    device,
                    queue,
                    surface_layout,
                    surface,
                    dma_frame,
                    slot,
                    output_encoding,
                    &mut prepared,
                ),
            };
            match result {
                Ok(Some(bind_group)) => {
                    prepared.draws.push(PreparedSurfaceDraw {
                        surface_index,
                        bind_group,
                    });
                    slot += 1;
                }
                Ok(None) => {}
                Err(error) => {
                    frame.reject_import(|| format!("{error:#}"));
                }
            }
        }

        if let VideoBackend::Vulkan(backend) = &self.backend
            && (!prepared.external_images.is_empty() || !prepared.retained.is_empty())
        {
            match backend.acquire_signal_semaphore() {
                Ok(sem) => prepared.signal_semaphore = sem,
                Err(error) => log::debug!("获取 Vulkan 视频释放信号量失败: {error:#}"),
            }
        }

        prepared
    }

    pub(crate) fn record_acquire(
        &self,
        device: &wgpu::Device,
        prepared: &PreparedVideoFrame,
    ) -> Result<Option<wgpu::CommandBuffer>> {
        if !prepared.has_external_vulkan() {
            return Ok(None);
        }
        let VideoBackend::Vulkan(backend) = &self.backend else {
            return Ok(None);
        };
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("video acquire barriers"),
        });
        backend.record_acquire_barriers(&mut encoder, &prepared.external_images)?;
        Ok(Some(encoder.finish()))
    }

    pub(crate) fn record_release(
        &self,
        device: &wgpu::Device,
        prepared: &PreparedVideoFrame,
    ) -> Result<Option<wgpu::CommandBuffer>> {
        if !prepared.has_external_vulkan() {
            return Ok(None);
        }
        let VideoBackend::Vulkan(backend) = &self.backend else {
            return Ok(None);
        };
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("video release barriers"),
        });
        backend.record_release_barriers(&mut encoder, &prepared.external_images)?;
        Ok(Some(encoder.finish()))
    }

    pub(crate) fn stage_semaphores(&self, queue: &wgpu::Queue, prepared: &PreparedVideoFrame) {
        if prepared.wait_semaphores.is_empty() && prepared.signal_semaphore.is_none() {
            return;
        }
        let Some(hal_queue) = (unsafe { queue.as_hal::<Vulkan>() }) else {
            return;
        };
        for wait in &prepared.wait_semaphores {
            hal_queue.add_wait_semaphore(wait.raw(), None, vk::PipelineStageFlags::FRAGMENT_SHADER);
        }
        if let Some(signal) = &prepared.signal_semaphore {
            hal_queue.add_signal_semaphore(signal.raw(), None);
        }
    }

    pub(crate) fn finish_submission(
        &mut self,
        device: &Arc<wgpu::Device>,
        queue: &wgpu::Queue,
        submitted: bool,
        prepared: PreparedVideoFrame,
    ) {
        let mut signal_consumed = false;
        if let Some(hal_queue) = unsafe { queue.as_hal::<Vulkan>() } {
            for wait in &prepared.wait_semaphores {
                let _ = hal_queue.remove_wait_semaphore(wait.raw());
            }
            if let Some(signal) = &prepared.signal_semaphore {
                signal_consumed = !hal_queue.remove_signal_semaphore(signal.raw());
            }
        }

        if !submitted {
            return;
        }

        for frame in &prepared.consumed {
            match frame {
                SharedFrame::Decoded(f) => f.mark_ready_consumed(),
                SharedFrame::DmaBuf(f) => f.mark_ready_consumed(),
            }
        }

        let mut watcher_sync_fd = None;
        if signal_consumed
            && let (VideoBackend::Vulkan(backend), Some(signal)) =
                (&self.backend, prepared.signal_semaphore.as_ref())
        {
            match backend.export_sync_fd(signal) {
                Ok(sync_fd) => {
                    for surface in &prepared.path_a_dmabufs {
                        for obj in &surface.objects {
                            import_sync_file_to_dmabuf(&obj.fd, &sync_fd);
                        }
                    }
                    for buffer in &prepared.path_b_buffers {
                        if let Ok(cloned) = sync_fd.try_clone() {
                            buffer.set_release_sync(cloned);
                        }
                    }
                    watcher_sync_fd = Some(sync_fd);
                }
                Err(error) => log::debug!("导出 Vulkan 视频释放同步文件失败: {error:#}"),
            }
        }

        if prepared.retained.is_empty()
            && prepared.wait_semaphores.is_empty()
            && prepared.signal_semaphore.is_none()
        {
            return;
        }

        let completions = match &mut self.completions {
            Some(completions) => completions,
            None => match VideoCompletions::new(device) {
                Ok(completions) => self.completions.insert(completions),
                Err(error) => {
                    log::debug!("初始化视频完成回收器失败: {error:#}");
                    let _ = device.poll(wgpu::PollType::wait_indefinitely());
                    return;
                }
            },
        };
        let keep_alive = (
            prepared.retained,
            prepared.wait_semaphores,
            prepared.signal_semaphore,
        );
        completions.register(queue, watcher_sync_fd, keep_alive);
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_decoded(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        surface_layout: &wgpu::BindGroupLayout,
        surface: &PaintSurface,
        decoded: &Arc<Decoded>,
        slot: usize,
        output_encoding: u32,
        prepared: &mut PreparedVideoFrame,
    ) -> Result<Option<wgpu::BindGroup>> {
        let VideoBackend::Vulkan(_) = &self.backend else {
            anyhow::bail!("当前渲染后端不支持直接采样解码 YUV 视频帧");
        };
        let source = decoded
            .source
            .source()
            .context("解码视频平面已失效")?;

        let lut_key = if output_encoding == 0 {
            match decoded.yuv.color.transfer {
                Transfer::Pq => Some(HdrToSdr::new(decoded.yuv.color.hdr)),
                Transfer::Hlg => Some(HdrToSdr::new_hlg()),
                _ => None,
            }
        } else {
            None
        };
        let (lut_gen, use_lut) = self.ensure_hdr_lut(device, queue, lut_key);
        let is_three_plane = decoded.yuv.planes.is_three_plane();
        let params = build_surface_params(
            surface,
            decoded.coded_size,
            decoded.visible_rect,
            decoded.mirrored,
            if is_three_plane { 2 } else { 1 },
            video_range_code(decoded.range),
            transfer_code(decoded.yuv.color.transfer),
            use_lut,
            decoded.yuv.conversion(),
            decoded.yuv.color.chroma_offset,
        );
        queue.write_buffer(&self.surface_uniforms[slot], 0, bytemuck::bytes_of(&params));

        let bind_group = match source {
            DecodedSourceKind::DmaBuf(dma_surface) => {
                let lut_view = self
                    .hdr_lut
                    .as_ref()
                    .filter(|lut| lut.generation == lut_gen && use_lut)
                    .map(|lut| &lut.view)
                    .unwrap_or(&self.dummy_3d_view);
                let dummy_v = &self.dummy_2d_view;
                let sampler = &self.sampler;
                let uniform = &self.surface_uniforms[slot];

                let VideoBackend::Vulkan(backend) = &mut self.backend else {
                    unreachable!();
                };
                let (cached_images, bind_group) = {
                    let cached = backend.get_or_import_yuv(dma_surface)?;
                    let bg_key = (slot, if use_lut { lut_gen } else { 0 });
                    let bind_group = if let Some((_, bg)) =
                        cached.bind_groups.iter().find(|(k, _)| *k == bg_key)
                    {
                        bg.clone()
                    } else {
                        let bg = create_surface_bind_group(
                            device,
                            surface_layout,
                            uniform,
                            &cached.y_view,
                            &cached.uv_view,
                            dummy_v,
                            lut_view,
                            sampler,
                        );
                        if cached.bind_groups.len() >= 2 {
                            cached.bind_groups.remove(0);
                        }
                        cached.bind_groups.push((bg_key, bg.clone()));
                        bg
                    };
                    (cached.images.clone(), bind_group)
                };
                let wait_sem = if let Some(ready_res) = decoded.clone_pending_ready() {
                    let ready_fd = ready_res.context("复制解码视频同步文件")?;
                    Some(backend.import_wait_semaphore(ready_fd)?)
                } else {
                    None
                };

                for img in cached_images {
                    if !prepared.external_images.contains(&img) {
                        prepared.external_images.push(img);
                    }
                }
                if let Some(sem) = wait_sem {
                    prepared.wait_semaphores.push(sem);
                    prepared
                        .consumed
                        .push(SharedFrame::Decoded(decoded.clone()));
                }
                if !prepared
                    .path_a_dmabufs
                    .iter()
                    .any(|s| Arc::ptr_eq(s, dma_surface))
                {
                    prepared.path_a_dmabufs.push(dma_surface.clone());
                }
                prepared
                    .retained
                    .push(RetainedVideo::Decoded(decoded.clone()));
                bind_group
            }
            DecodedSourceKind::Software2Plane(planes) => {
                self.upload_sw_yuv(
                    device,
                    queue,
                    surface_layout,
                    decoded.coded_size,
                    decoded.yuv.planes,
                    &planes,
                    slot,
                    lut_gen,
                    use_lut,
                )?
            }
            DecodedSourceKind::Software3Plane(planes) => {
                self.upload_sw_yuv(
                    device,
                    queue,
                    surface_layout,
                    decoded.coded_size,
                    decoded.yuv.planes,
                    &planes,
                    slot,
                    lut_gen,
                    use_lut,
                )?
            }
        };

        Ok(Some(bind_group))
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_dmabuf(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        surface_layout: &wgpu::BindGroupLayout,
        surface: &PaintSurface,
        frame: &Arc<Frame>,
        slot: usize,
        output_encoding: u32,
        prepared: &mut PreparedVideoFrame,
    ) -> Result<Option<wgpu::BindGroup>> {
        let Some(gpu_use) = frame.clone().try_gpu_use() else {
            return Ok(None);
        };
        let lut_key = if output_encoding == 0 {
            frame.hdr.map(HdrToSdr::new)
        } else {
            None
        };
        let (lut_gen, use_lut) = self.ensure_hdr_lut(device, queue, lut_key);
        let size = [frame.buffer.width, frame.buffer.height];
        let params = build_surface_params(
            surface,
            size,
            [0, 0, size[0], size[1]],
            frame.mirrored,
            0,
            video_range_code(frame.range),
            if frame.range == VideoRange::Pq { 1 } else { 0 },
            use_lut,
            [[0.; 4]; 3],
            [0., 0.],
        );
        queue.write_buffer(&self.surface_uniforms[slot], 0, bytemuck::bytes_of(&params));

        let lut_view = self
            .hdr_lut
            .as_ref()
            .filter(|lut| lut.generation == lut_gen && use_lut)
            .map(|lut| &lut.view)
            .unwrap_or(&self.dummy_3d_view);
        let dummy_2d = &self.dummy_2d_view;
        let sampler = &self.sampler;
        let uniform = &self.surface_uniforms[slot];
        let bg_key = (slot, if use_lut { lut_gen } else { 0 });

        let bind_group = match &mut self.backend {
            VideoBackend::Vulkan(backend) => {
                let (cached_image, bg) = {
                    let cached = backend.get_or_import_rgb(&frame.buffer)?;
                    let bg = if let Some((_, bg)) =
                        cached.bind_groups.iter().find(|(k, _)| *k == bg_key)
                    {
                        bg.clone()
                    } else {
                        let bg = create_surface_bind_group(
                            device,
                            surface_layout,
                            uniform,
                            &cached.view,
                            dummy_2d,
                            dummy_2d,
                            lut_view,
                            sampler,
                        );
                        if cached.bind_groups.len() >= 2 {
                            cached.bind_groups.remove(0);
                        }
                        cached.bind_groups.push((bg_key, bg.clone()));
                        bg
                    };
                    (cached.image, bg)
                };
                let wait_sem = if let Some(ready_res) = frame.clone_pending_ready() {
                    let ready_fd = ready_res.context("复制共享视频帧同步文件")?;
                    Some(backend.import_wait_semaphore(ready_fd)?)
                } else {
                    None
                };

                if !prepared.external_images.contains(&cached_image) {
                    prepared.external_images.push(cached_image);
                }
                if let Some(sem) = wait_sem {
                    prepared.wait_semaphores.push(sem);
                    prepared.consumed.push(SharedFrame::DmaBuf(frame.clone()));
                }
                if !prepared
                    .path_b_buffers
                    .iter()
                    .any(|b| Arc::ptr_eq(b, &frame.buffer))
                {
                    prepared.path_b_buffers.push(frame.buffer.clone());
                }
                bg
            }
            VideoBackend::Gles(backend) => {
                let view = backend.import_frame(device, frame)?;
                create_surface_bind_group(
                    device,
                    surface_layout,
                    uniform,
                    &view,
                    dummy_2d,
                    dummy_2d,
                    lut_view,
                    sampler,
                )
            }
        };

        prepared.retained.push(RetainedVideo::DmaBuf(gpu_use));
        Ok(Some(bind_group))
    }

    #[allow(clippy::too_many_arguments)]
    fn upload_sw_yuv(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        surface_layout: &wgpu::BindGroupLayout,
        coded_size: [u32; 2],
        planes_kind: Planes,
        planes: &[Plane<'_>],
        slot: usize,
        lut_gen: u64,
        use_lut: bool,
    ) -> Result<wgpu::BindGroup> {
        let [w, h] = coded_size;
        let limit = device.limits().max_texture_dimension_2d;
        ensure!(
            w > 0 && h > 0 && w <= limit && h <= limit,
            "软件解码视频尺寸 {}×{} 超出 GPU 纹理范围",
            w,
            h,
        );
        if planes_kind.is_ten_bit() {
            ensure!(
                device
                    .features()
                    .contains(wgpu::Features::TEXTURE_FORMAT_16BIT_NORM),
                "设备不支持 10-bit YUV 采样"
            );
        }

        let recreate = self
            .sw_yuv
            .as_ref()
            .is_none_or(|sw| sw.coded_size != coded_size || sw.planes != planes_kind);
        if recreate {
            let cw = w.div_ceil(2);
            let ch = h.div_ceil(2);
            let specs: SmallVec<[(wgpu::TextureFormat, u32, u32); 3]> = match planes_kind {
                Planes::EightBit => smallvec::smallvec![
                    (wgpu::TextureFormat::R8Unorm, w, h),
                    (wgpu::TextureFormat::Rg8Unorm, cw, ch),
                ],
                Planes::TenBit => smallvec::smallvec![
                    (wgpu::TextureFormat::R16Unorm, w, h),
                    (wgpu::TextureFormat::Rg16Unorm, cw, ch),
                ],
                Planes::Yuv420p => smallvec::smallvec![
                    (wgpu::TextureFormat::R8Unorm, w, h),
                    (wgpu::TextureFormat::R8Unorm, cw, ch),
                    (wgpu::TextureFormat::R8Unorm, cw, ch),
                ],
                Planes::Yuv420p10 => smallvec::smallvec![
                    (wgpu::TextureFormat::R16Unorm, w, h),
                    (wgpu::TextureFormat::R16Unorm, cw, ch),
                    (wgpu::TextureFormat::R16Unorm, cw, ch),
                ],
            };
            let mut textures = SmallVec::new();
            let mut views = SmallVec::new();
            for (format, tw, th) in specs {
                let texture = device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("software YUV plane"),
                    size: wgpu::Extent3d {
                        width: tw,
                        height: th,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                    view_formats: &[],
                    texture_binding_view_dimension: None,
                });
                let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
                textures.push(texture);
                views.push(view);
            }
            self.sw_yuv = Some(SwYuvTextures {
                coded_size,
                planes: planes_kind,
                textures,
                views,
                bind_groups: SmallVec::new(),
            });
        }

        let sw = self.sw_yuv.as_mut().context("软件 YUV 纹理缓存不可用")?;
        ensure!(
            planes.len() == sw.textures.len(),
            "软件解码视频平面数不匹配"
        );
        for (plane, texture) in planes.iter().zip(&sw.textures) {
            let stride = u32::try_from(plane.stride).context("视频平面行跨度溢出")?;
            queue.write_texture(
                texture.as_image_copy(),
                plane.data,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(stride),
                    rows_per_image: Some(texture.height()),
                },
                texture.size(),
            );
        }

        let lut_view = self
            .hdr_lut
            .as_ref()
            .filter(|lut| lut.generation == lut_gen && use_lut)
            .map(|lut| &lut.view)
            .unwrap_or(&self.dummy_3d_view);
        let bg_key = (slot, if use_lut { lut_gen } else { 0 });
        if let Some((_, bg)) = sw.bind_groups.iter().find(|(k, _)| *k == bg_key) {
            return Ok(bg.clone());
        }
        let v_view = sw.views.get(2).unwrap_or(&self.dummy_2d_view);
        let bg = create_surface_bind_group(
            device,
            surface_layout,
            &self.surface_uniforms[slot],
            &sw.views[0],
            &sw.views[1],
            v_view,
            lut_view,
            &self.sampler,
        );
        if sw.bind_groups.len() >= 2 {
            sw.bind_groups.remove(0);
        }
        sw.bind_groups.push((bg_key, bg.clone()));
        Ok(bg)
    }

    fn ensure_hdr_lut(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        key: Option<HdrToSdr>,
    ) -> (u64, bool) {
        let Some(key) = key else {
            return (0, false);
        };
        if let Some(lut) = &self.hdr_lut
            && lut.key == key
        {
            return (lut.generation, true);
        }
        let edge = HDR_LUT_EDGE as u32;
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("video HDR tone LUT"),
            size: wgpu::Extent3d {
                width: edge,
                height: edge,
                depth_or_array_layers: edge,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D3,
            format: FORMAT,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let data = key.lut();
        queue.write_texture(
            texture.as_image_copy(),
            &data,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(edge * 4),
                rows_per_image: Some(edge),
            },
            texture.size(),
        );
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        self.lut_generation = self.lut_generation.wrapping_add(1).max(1);
        let generation = self.lut_generation;
        self.hdr_lut = Some(HdrLut {
            key,
            generation,
            _texture: texture,
            view,
        });
        (generation, true)
    }
}

#[allow(clippy::too_many_arguments)]
fn create_surface_bind_group(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    uniform: &wgpu::Buffer,
    y_view: &wgpu::TextureView,
    cb_cr_view: &wgpu::TextureView,
    v_view: &wgpu::TextureView,
    lut_view: &wgpu::TextureView,
    sampler: &wgpu::Sampler,
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("video surface bind group"),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(y_view),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::TextureView(cb_cr_view),
            },
            wgpu::BindGroupEntry {
                binding: 3,
                resource: wgpu::BindingResource::TextureView(v_view),
            },
            wgpu::BindGroupEntry {
                binding: 4,
                resource: wgpu::BindingResource::TextureView(lut_view),
            },
            wgpu::BindGroupEntry {
                binding: 5,
                resource: wgpu::BindingResource::Sampler(sampler),
            },
        ],
    })
}

fn video_range_code(range: VideoRange) -> u32 {
    match range {
        VideoRange::Sdr => 0,
        VideoRange::Pq => 1,
        VideoRange::Expand => 2,
    }
}

fn transfer_code(transfer: Transfer) -> u32 {
    match transfer {
        Transfer::Pq => 1,
        Transfer::Hlg => 2,
        Transfer::Bt1886 | Transfer::Srgb | Transfer::Gamma22 => 0,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_surface_params(
    surface: &PaintSurface,
    coded_size: [u32; 2],
    visible_rect: [u32; 4],
    mirrored: bool,
    mode: u32,
    video_range: u32,
    transfer: u32,
    use_lut: bool,
    yuv_matrix: [[f32; 4]; 3],
    chroma_offset: [f32; 2],
) -> SurfaceParams {
    let cw = coded_size[0].max(1) as f32;
    let ch = coded_size[1].max(1) as f32;
    let [rx, ry, rw, rh] = visible_rect;
    let vx = (rx as f32).min(cw - 1.);
    let vy = (ry as f32).min(ch - 1.);
    let vw = if rw == 0 {
        cw - vx
    } else {
        (rw as f32).min(cw - vx).max(1.)
    };
    let vh = if rh == 0 {
        ch - vy
    } else {
        (rh as f32).min(ch - vy).max(1.)
    };

    let u_min = vx / cw;
    let u_max = (vx + vw) / cw;
    let v_min = vy / ch;
    let v_max = (vy + vh) / ch;
    let [cu0, cv0, cu1, cv1] = surface.uv_bounds;
    let du = u_max - u_min;
    let dv = v_max - v_min;
    let uv_rect = if mirrored {
        [
            u_max - cu0 * du,
            v_min + cv0 * dv,
            u_max - cu1 * du,
            v_min + cv1 * dv,
        ]
    } else {
        [
            u_min + cu0 * du,
            v_min + cv0 * dv,
            u_min + cu1 * du,
            v_min + cv1 * dv,
        ]
    };

    let luma_u0 = (vx + 0.5) / cw;
    let luma_v0 = (vy + 0.5) / ch;
    let luma_u1 = ((vx + vw - 0.5) / cw).max(luma_u0);
    let luma_v1 = ((vy + vh - 0.5) / ch).max(luma_v0);

    let chroma_w = coded_size[0].div_ceil(2).max(1) as f32;
    let chroma_h = coded_size[1].div_ceil(2).max(1) as f32;
    let chroma_u0 = (vx * 0.5 + 0.5) / chroma_w;
    let chroma_v0 = (vy * 0.5 + 0.5) / chroma_h;
    let chroma_u1 = (((vx + vw) * 0.5 - 0.5) / chroma_w).max(chroma_u0);
    let chroma_v1 = (((vy + vh) * 0.5 - 0.5) / chroma_h).max(chroma_v0);

    SurfaceParams {
        bounds: surface.bounds.into(),
        content_mask: surface.content_mask.bounds.into(),
        corner_radii: [
            surface.corner_radii.top_left.0,
            surface.corner_radii.top_right.0,
            surface.corner_radii.bottom_right.0,
            surface.corner_radii.bottom_left.0,
        ],
        uv_rect,
        luma_uv_clamp: [luma_u0, luma_v0, luma_u1, luma_v1],
        chroma_uv_clamp: [chroma_u0, chroma_v0, chroma_u1, chroma_v1],
        yuv_red: yuv_matrix[0],
        yuv_green: yuv_matrix[1],
        yuv_blue: yuv_matrix[2],
        options: [
            chroma_offset[0] / cw,
            chroma_offset[1] / ch,
            surface.opacity,
            if use_lut { HDR_LUT_EDGE as f32 } else { 1.0 },
        ],
        flags: [mode, video_range, transfer, u32::from(use_lut)],
    }
}

impl Drop for VideoCompletions {
    fn drop(&mut self) {
        self.state.stopped.store(true, Ordering::Release);
        self.state.wake.notify_all();
    }
}

impl VideoCompletions {
    fn new(device: &Arc<wgpu::Device>) -> Result<Self> {
        let device = Arc::downgrade(device);
        let state = Arc::new(CompletionState {
            pending: AtomicUsize::new(0),
            submit_seq: AtomicU64::new(0),
            stopped: AtomicBool::new(false),
            idle_sync_fd: Mutex::new(None),
            wake: Condvar::new(),
        });
        let worker_state = state.clone();
        thread::Builder::new()
            .name("video-gpu-reap".into())
            .spawn(move || {
                loop {
                    {
                        let mut guard = worker_state.idle_sync_fd.lock();
                        while worker_state.pending.load(Ordering::Acquire) == 0 {
                            if worker_state.stopped.load(Ordering::Acquire) {
                                return;
                            }
                            worker_state.wake.wait(&mut guard);
                        }
                    }

                    while worker_state.pending.load(Ordering::Acquire) != 0 {
                        if worker_state.stopped.load(Ordering::Acquire) {
                            return;
                        }
                        let seq = worker_state.submit_seq.load(Ordering::Acquire);
                        let fd = {
                            let mut guard = worker_state.idle_sync_fd.lock();
                            let _ = worker_state
                                .wake
                                .wait_for(&mut guard, Duration::from_millis(80));
                            if worker_state.stopped.load(Ordering::Acquire) {
                                return;
                            }
                            if worker_state.pending.load(Ordering::Acquire) == 0
                                || worker_state.submit_seq.load(Ordering::Acquire) != seq
                            {
                                continue;
                            }
                            guard.take()
                        };

                        if let Some(fd) = fd {
                            let mut pfd = libc::pollfd {
                                fd: fd.as_raw_fd(),
                                events: libc::POLLIN,
                                revents: 0,
                            };
                            let _ = unsafe { libc::poll(&mut pfd, 1, 250) };
                        }
                        let Some(device) = device.upgrade() else {
                            return;
                        };
                        if let Err(error) = device.poll(wgpu::PollType::Poll) {
                            log::debug!("轮询共享视频 GPU 完成失败: {error}");
                            return;
                        }
                    }
                }
            })
            .context("启动共享视频 GPU 回收线程")?;
        Ok(Self { state })
    }

    fn register(
        &self,
        queue: &wgpu::Queue,
        sync_fd: Option<OwnedFd>,
        submitted_resources: impl Send + 'static,
    ) {
        let state = self.state.clone();
        state.submit_seq.fetch_add(1, Ordering::AcqRel);
        let was_idle = state.pending.fetch_add(1, Ordering::AcqRel) == 0;
        if let Some(fd) = sync_fd {
            *state.idle_sync_fd.lock() = Some(fd);
        }
        queue.on_submitted_work_done(move || {
            drop(submitted_resources);
            state.pending.fetch_sub(1, Ordering::AcqRel);
        });
        if was_idle {
            self.state.wake.notify_one();
        }
    }
}

impl<T: Clone> VideoImports<T> {
    fn new() -> Self {
        Self(VecDeque::new())
    }

    fn get_or_insert(
        &mut self,
        buffer: &Arc<Buffer>,
        import: impl FnOnce(&Buffer) -> Result<T>,
    ) -> Result<T> {
        const CACHED_BUFFER_LIMIT: usize = 8;
        self.prune();
        let buffer_id = Arc::downgrade(buffer);
        if let Some((_, image)) = self.0.iter().find(|(id, _)| id.ptr_eq(&buffer_id)) {
            return Ok(image.clone());
        }
        let image = import(buffer)?;
        if self.0.len() == CACHED_BUFFER_LIMIT {
            self.0.pop_front();
        }
        self.0.push_back((buffer_id, image.clone()));
        Ok(image)
    }

    fn prune(&mut self) -> bool {
        self.0.retain(|(buffer, _)| buffer.strong_count() != 0);
        !self.0.is_empty()
    }

    fn clear(&mut self) {
        self.0.clear();
    }
}

fn video_texture_extent(buffer: &Buffer) -> wgpu::Extent3d {
    wgpu::Extent3d {
        width: buffer.width,
        height: buffer.height,
        depth_or_array_layers: 1,
    }
}
