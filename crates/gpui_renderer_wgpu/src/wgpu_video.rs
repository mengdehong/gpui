mod gles;
mod vulkan;

use self::gles::GlesVideo;
use self::vulkan::VulkanVideo;
use anyhow::{Context as _, Result, ensure};
use gpui::{
    AtlasTextureId, AtlasTextureKind, AtlasTile, Bounds, DevicePixels, Point, Size, TileId,
};
use gpui_util::collections::FxHashMap;
use std::{
    collections::VecDeque,
    sync::{
        Arc, Weak,
        atomic::{AtomicUsize, Ordering},
        mpsc::{SyncSender, sync_channel},
    },
    thread,
    time::Duration,
};
use video_frame::linux::{Buffer, Frame, Target};
pub(crate) use vulkan::open_device;

const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
const IDLE_TEXTURE_LIMIT: usize = 2;

pub(crate) struct VideoAtlas {
    backend: VideoBackend,
    pub(crate) hdr_surface: bool,
    textures: FxHashMap<u32, VideoTile>,
    idle_textures: Vec<VideoTexture>,
    next_id: u32,
    completions: Option<VideoCompletions>,
}

enum VideoBackend {
    Vulkan(VulkanVideo),
    Gles(GlesVideo),
}

enum VideoTile {
    Shared {
        view: wgpu::TextureView,
        frame: Arc<Frame>,
    },
    Copied(VideoTexture),
}

struct VideoImports<T>(VecDeque<(Weak<Buffer>, T)>);

struct VideoCompletions {
    wake: SyncSender<()>,
    pending: Arc<AtomicUsize>,
}

struct VideoTexture {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    initialized: bool,
}

impl VideoAtlas {
    pub(crate) fn new(adapter: &wgpu::Adapter, device: Arc<wgpu::Device>) -> Option<Self> {
        let backend = match adapter.get_info().backend {
            wgpu::Backend::Vulkan => VideoBackend::Vulkan(VulkanVideo::new(adapter, device)?),
            wgpu::Backend::Gl => VideoBackend::Gles(GlesVideo::new(&device)?),
            _ => return None,
        };
        Some(Self {
            backend,
            hdr_surface: false,
            textures: FxHashMap::default(),
            idle_textures: Vec::new(),
            next_id: 0,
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

    pub(crate) fn texture(
        &self,
        id: AtlasTextureId,
    ) -> Option<(wgpu::TextureView, Option<Arc<Frame>>)> {
        Some(match self.textures.get(&id.index)? {
            VideoTile::Shared { view, frame } => (view.clone(), Some(frame.clone())),
            VideoTile::Copied(texture) => (texture.view.clone(), None),
        })
    }

    pub(crate) fn texture_bytes(&self, id: AtlasTextureId) -> usize {
        match self.textures.get(&id.index) {
            Some(VideoTile::Shared { frame, .. }) => {
                (frame.buffer.stride as usize).saturating_mul(frame.buffer.height as usize)
            }
            Some(VideoTile::Copied(texture)) => {
                let size = texture.texture.size();
                (size.width as usize)
                    .saturating_mul(size.height as usize)
                    .saturating_mul(FORMAT.block_copy_size(None).unwrap_or_default() as usize)
            }
            None => 0,
        }
    }

    pub(crate) fn retain_until_complete(&self, queue: &wgpu::Queue, frames: impl Send + 'static) {
        if let Some(completions) = &self.completions {
            completions.register(queue, frames);
        }
    }

    pub(crate) fn clear(&mut self) {
        self.textures.clear();
        self.idle_textures.clear();
        match &mut self.backend {
            VideoBackend::Vulkan(backend) => backend.discard_imports(),
            VideoBackend::Gles(backend) => backend.discard_imports(),
        }
    }

    pub(crate) fn prune(&mut self) {
        let has_imports = match &mut self.backend {
            VideoBackend::Vulkan(backend) => backend.prune_imports(),
            VideoBackend::Gles(backend) => backend.prune_imports(),
        };
        if self.textures.is_empty() && !has_imports {
            self.idle_textures.clear();
        }
    }

    pub(crate) fn remove(&mut self, tile: AtlasTile) {
        if let Some(VideoTile::Copied(texture)) = self.textures.remove(&tile.texture_id.index) {
            if self.idle_textures.len() == IDLE_TEXTURE_LIMIT {
                self.idle_textures.remove(0);
            }
            self.idle_textures.push(texture);
        }
    }

    pub(crate) fn insert(
        &mut self,
        device: &Arc<wgpu::Device>,
        queue: &wgpu::Queue,
        frame: Arc<Frame>,
    ) -> Result<Option<AtlasTile>> {
        let range = frame.range;
        let format = if frame.buffer.ten_bit {
            wgpu::TextureFormat::Rgb10a2Unorm
        } else {
            FORMAT
        };
        let extent = video_texture_extent(&frame.buffer);
        let limit = device.limits().max_texture_dimension_2d;
        ensure!(
            (1..=limit).contains(&extent.width) && (1..=limit).contains(&extent.height),
            "共享视频画面尺寸 {}×{} 超出 GPU 纹理范围",
            extent.width,
            extent.height,
        );

        let index = self.next_id;
        let next_id = index.checked_add(1).context("共享视频纹理编号耗尽")?;
        let completions = match &mut self.completions {
            Some(completions) => completions,
            None => self.completions.insert(VideoCompletions::new(device)?),
        };
        let texture = match &mut self.backend {
            VideoBackend::Vulkan(backend) => {
                let Some(gpu_use) = frame.try_gpu_use() else {
                    return Ok(None);
                };
                let mut destination = if let Some(index) =
                    self.idle_textures.iter().position(|texture| {
                        texture.texture.size() == extent && texture.texture.format() == format
                    }) {
                    self.idle_textures.swap_remove(index)
                } else {
                    VideoTexture::new(device, extent, format)
                };
                backend.copy_frame(device, queue, &destination, gpu_use, completions)?;
                destination.initialized = true;
                VideoTile::Copied(destination)
            }
            VideoBackend::Gles(backend) => {
                let view = backend.import_frame(device, &frame)?;
                VideoTile::Shared { view, frame }
            }
        };
        self.next_id = next_id;
        self.textures.insert(index, texture);

        Ok(Some(AtlasTile {
            texture_id: AtlasTextureId {
                index,
                kind: AtlasTextureKind::Video,
            },
            tile_id: TileId(match range {
                video_frame::VideoRange::Sdr => 0,
                video_frame::VideoRange::Pq => 1,
                video_frame::VideoRange::Expand => 2,
            }),
            padding: 0,
            bounds: Bounds {
                origin: Point::default(),
                size: Size {
                    width: DevicePixels(extent.width as i32),
                    height: DevicePixels(extent.height as i32),
                },
            },
        }))
    }
}

impl VideoCompletions {
    fn new(device: &Arc<wgpu::Device>) -> Result<Self> {
        let device = Arc::downgrade(device);
        let pending = Arc::new(AtomicUsize::new(0));
        let (wake, receive) = sync_channel(1);
        thread::Builder::new()
            .name("video-gpu-completions".into())
            .spawn({
                let pending = pending.clone();
                move || {
                    while receive.recv().is_ok() {
                        while pending.load(Ordering::Relaxed) != 0 {
                            let Some(device) = device.upgrade() else {
                                return;
                            };
                            if let Err(error) = device.poll(wgpu::PollType::Poll) {
                                log::debug!("轮询共享视频 GPU 提交失败: {error}");
                                return;
                            }
                            if pending.load(Ordering::Relaxed) != 0 {
                                thread::sleep(Duration::from_millis(2));
                            }
                        }
                    }
                }
            })
            .context("启动共享视频 GPU 完成轮询")?;
        Ok(Self { wake, pending })
    }

    fn register(&self, queue: &wgpu::Queue, submitted_resources: impl Send + 'static) {
        let pending = self.pending.clone();
        pending.fetch_add(1, Ordering::Relaxed);
        queue.on_submitted_work_done(move || {
            drop(submitted_resources);
            pending.fetch_sub(1, Ordering::Relaxed);
        });
        let _ = self.wake.try_send(());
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

impl VideoTexture {
    fn new(device: &wgpu::Device, size: wgpu::Extent3d, format: wgpu::TextureFormat) -> Self {
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("video frame"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        Self {
            texture,
            view,
            initialized: false,
        }
    }

    fn initialize(&self, encoder: &mut wgpu::CommandEncoder) {
        if self.initialized {
            return;
        }
        encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("initialize video texture"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &self.view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
    }
}

fn video_texture_extent(buffer: &Buffer) -> wgpu::Extent3d {
    wgpu::Extent3d {
        width: buffer.width,
        height: buffer.height,
        depth_or_array_layers: 1,
    }
}
