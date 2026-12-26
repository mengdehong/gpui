use anyhow::{Context as _, Result, ensure};
use ash::{ext, khr, vk};
use gpui_util::collections::FxHashMap;
use parking_lot::Mutex;
use smallvec::SmallVec;
use std::{
    ffi::CStr,
    fs,
    os::{
        fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd},
        unix::fs::MetadataExt,
    },
    path::PathBuf,
    sync::{Arc, Weak},
};
use video_frame::linux::{Buffer, BufferFormat, DmaSurface, DrmFourcc, ExternalMemory, Target};
use wgpu::hal::{self, api::Vulkan, vulkan};

const MEMORY_DMA_BUF: vk::ExternalMemoryHandleTypeFlags =
    vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT;
const MEMORY_OPAQUE_FD: vk::ExternalMemoryHandleTypeFlags =
    vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD;
const SYNC_HANDLE: vk::ExternalSemaphoreHandleTypeFlags =
    vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD;

const DEVICE_EXTENSIONS: [&CStr; 5] = [
    khr::external_memory_fd::NAME,
    ext::external_memory_dma_buf::NAME,
    ext::image_drm_format_modifier::NAME,
    ext::queue_family_foreign::NAME,
    khr::external_semaphore_fd::NAME,
];

const MAX_CACHED_YUV_SURFACES: usize = 64;
const MAX_CACHED_RGB_SURFACES: usize = 16;

const DMA_BUF_SYNC_READ: u32 = 1;

#[repr(C)]
struct DmaBufImportSyncFile {
    flags: u32,
    fd: i32,
}

const fn iow_ioctl(ty: u8, nr: u8, size: usize) -> libc::Ioctl {
    ((1_u32 << 30) | ((size as u32) << 16) | ((ty as u32) << 8) | (nr as u32)) as libc::Ioctl
}

const DMA_BUF_IOCTL_IMPORT_SYNC_FILE: libc::Ioctl =
    iow_ioctl(b'b', 3, std::mem::size_of::<DmaBufImportSyncFile>());

pub(crate) fn open_device(
    adapter: &wgpu::Adapter,
    descriptor: &wgpu::DeviceDescriptor<'_>,
) -> Result<Option<(wgpu::Device, wgpu::Queue)>> {
    let Some(hal_adapter) = (unsafe { adapter.as_hal::<Vulkan>() }) else {
        return Ok(None);
    };
    if probe(&hal_adapter, descriptor.required_features).is_none() {
        return Ok(None);
    }
    let device = unsafe {
        hal_adapter.open_with_callback(
            descriptor.required_features,
            &descriptor.required_limits,
            &descriptor.memory_hints,
            Some(Box::new(|args| {
                for extension in DEVICE_EXTENSIONS {
                    if !args.extensions.contains(&extension) {
                        args.extensions.push(extension);
                    }
                }
            })),
        )
    }
    .context("创建支持共享视频画面的 Vulkan 设备")?;
    drop(hal_adapter);
    let device = unsafe { adapter.create_device_from_hal(device, descriptor) }
        .context("将共享视频 Vulkan 设备接入 wgpu")?;
    Ok(Some(device))
}

fn probe(adapter: &vulkan::Adapter, features: wgpu::Features) -> Option<Target> {
    let capabilities = adapter.physical_device_capabilities();
    if !capabilities.supports_extension(ext::physical_device_drm::NAME)
        || !DEVICE_EXTENSIONS
            .iter()
            .all(|extension| capabilities.supports_extension(extension))
    {
        return None;
    }

    let instance = adapter.shared_instance();
    let physical = adapter.raw_physical_device();
    let raw = instance.raw_instance();
    let physical_properties = unsafe { raw.get_physical_device_properties(physical) };
    if physical_properties.device_type == vk::PhysicalDeviceType::CPU {
        return None;
    }
    if instance
        .instance_api_version()
        .min(physical_properties.api_version)
        < vk::API_VERSION_1_2
    {
        return None;
    }

    let mut sync_props = vk::ExternalSemaphoreProperties::default();
    unsafe {
        raw.get_physical_device_external_semaphore_properties(
            physical,
            &vk::PhysicalDeviceExternalSemaphoreInfo::default().handle_type(SYNC_HANDLE),
            &mut sync_props,
        );
    }
    if !sync_props
        .external_semaphore_features
        .contains(vk::ExternalSemaphoreFeatureFlags::IMPORTABLE)
    {
        return None;
    }
    let export_sync_fd = sync_props
        .external_semaphore_features
        .contains(vk::ExternalSemaphoreFeatureFlags::EXPORTABLE);

    let dmabuf_rgba = format_has_any_sampled_dmabuf(raw, physical, vk::Format::R8G8B8A8_UNORM);
    let opaque_fd = format_supports_opaque_sampled(raw, physical, vk::Format::R8G8B8A8_UNORM);
    if !dmabuf_rgba && !opaque_fd {
        return None;
    }
    let hdr = format_has_any_sampled_dmabuf(raw, physical, vk::Format::A2B10G10R10_UNORM_PACK32)
        || format_supports_opaque_sampled(raw, physical, vk::Format::A2B10G10R10_UNORM_PACK32);
    let rgba16f = format_has_any_sampled_dmabuf(raw, physical, vk::Format::R16G16B16A16_SFLOAT)
        || format_supports_opaque_sampled(raw, physical, vk::Format::R16G16B16A16_SFLOAT);

    let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
    let mut id_props = vk::PhysicalDeviceIDProperties::default();
    let mut props = vk::PhysicalDeviceProperties2::default()
        .push_next(&mut drm)
        .push_next(&mut id_props);
    unsafe { raw.get_physical_device_properties2(physical, &mut props) };
    if drm.has_render != vk::TRUE {
        return None;
    }
    let render_node = render_node(
        drm.render_major.try_into().ok()?,
        drm.render_minor.try_into().ok()?,
    )?;

    Some(Target {
        render_node,
        device_uuid: id_props.device_uuid,
        vendor_id: physical_properties.vendor_id,
        hdr,
        direct_yuv: true,
        ten_bit_yuv: features.contains(wgpu::Features::TEXTURE_FORMAT_16BIT_NORM),
        opaque_fd,
        rgba16f,
        export_sync_fd,
    })
}

fn render_node(major: u32, minor: u32) -> Option<PathBuf> {
    fs::read_dir("/dev/dri").ok()?.flatten().find_map(|node| {
        let metadata = node.metadata().ok()?;
        let rdev = metadata.rdev();
        (node.file_name().as_encoded_bytes().starts_with(b"renderD")
            && libc::major(rdev) == major
            && libc::minor(rdev) == minor)
            .then(|| node.path())
    })
}

fn drm_modifier_properties(
    raw: &ash::Instance,
    physical: vk::PhysicalDevice,
    format: vk::Format,
) -> Vec<vk::DrmFormatModifierPropertiesEXT> {
    let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
    let mut props = vk::FormatProperties2::default().push_next(&mut list);
    unsafe { raw.get_physical_device_format_properties2(physical, format, &mut props) };
    if list.drm_format_modifier_count == 0 {
        return Vec::new();
    }
    let mut entries =
        vec![vk::DrmFormatModifierPropertiesEXT::default(); list.drm_format_modifier_count as usize];
    let mut list =
        vk::DrmFormatModifierPropertiesListEXT::default().drm_format_modifier_properties(&mut entries);
    let mut props = vk::FormatProperties2::default().push_next(&mut list);
    unsafe { raw.get_physical_device_format_properties2(physical, format, &mut props) };
    entries
}

fn dmabuf_importable(
    raw: &ash::Instance,
    physical: vk::PhysicalDevice,
    format: vk::Format,
    modifier: u64,
    flags: vk::ImageCreateFlags,
) -> bool {
    let mut external_info =
        vk::PhysicalDeviceExternalImageFormatInfo::default().handle_type(MEMORY_DMA_BUF);
    let mut modifier_info = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
        .drm_format_modifier(modifier)
        .sharing_mode(vk::SharingMode::EXCLUSIVE);
    let info = vk::PhysicalDeviceImageFormatInfo2::default()
        .format(format)
        .ty(vk::ImageType::TYPE_2D)
        .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
        .usage(vk::ImageUsageFlags::SAMPLED)
        .flags(flags)
        .push_next(&mut external_info)
        .push_next(&mut modifier_info);
    let mut external_props = vk::ExternalImageFormatProperties::default();
    let mut props = vk::ImageFormatProperties2::default().push_next(&mut external_props);
    unsafe { raw.get_physical_device_image_format_properties2(physical, &info, &mut props) }
        .is_ok()
        && external_props
            .external_memory_properties
            .external_memory_features
            .contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE)
}

fn format_has_any_sampled_dmabuf(
    raw: &ash::Instance,
    physical: vk::PhysicalDevice,
    format: vk::Format,
) -> bool {
    let required = vk::FormatFeatureFlags::SAMPLED_IMAGE
        | vk::FormatFeatureFlags::SAMPLED_IMAGE_FILTER_LINEAR;
    drm_modifier_properties(raw, physical, format)
        .into_iter()
        .any(|entry| {
            entry.drm_format_modifier_plane_count == 1
                && entry.drm_format_modifier_tiling_features.contains(required)
                && dmabuf_importable(
                    raw,
                    physical,
                    format,
                    entry.drm_format_modifier,
                    vk::ImageCreateFlags::empty(),
                )
        })
}

fn single_plane_dmabuf_importable(
    raw: &ash::Instance,
    physical: vk::PhysicalDevice,
    format: vk::Format,
    modifier: u64,
) -> bool {
    let required =
        vk::FormatFeatureFlags::SAMPLED_IMAGE | vk::FormatFeatureFlags::SAMPLED_IMAGE_FILTER_LINEAR;
    drm_modifier_properties(raw, physical, format)
        .into_iter()
        .any(|entry| {
            entry.drm_format_modifier == modifier
                && entry.drm_format_modifier_plane_count == 1
                && entry.drm_format_modifier_tiling_features.contains(required)
        })
        && dmabuf_importable(
            raw,
            physical,
            format,
            modifier,
            vk::ImageCreateFlags::empty(),
        )
}

const OPAQUE_IMAGE_USAGE: vk::ImageUsageFlags = vk::ImageUsageFlags::from_raw(
    vk::ImageUsageFlags::COLOR_ATTACHMENT.as_raw()
        | vk::ImageUsageFlags::TRANSFER_SRC.as_raw()
        | vk::ImageUsageFlags::TRANSFER_DST.as_raw()
        | vk::ImageUsageFlags::SAMPLED.as_raw(),
);

fn find_memory_type_index(
    raw: &ash::Instance,
    physical: vk::PhysicalDevice,
    type_bits: u32,
) -> Option<u32> {
    if type_bits == 0 {
        return None;
    }
    // SAFETY: The importing device retains the instance that enumerated this physical device.
    let props = unsafe { raw.get_physical_device_memory_properties(physical) };
    let count = usize::min(props.memory_type_count as usize, props.memory_types.len());
    for i in 0..count {
        if (type_bits & (1u32 << i)) != 0
            && props.memory_types[i]
                .property_flags
                .contains(vk::MemoryPropertyFlags::DEVICE_LOCAL)
        {
            return Some(i as u32);
        }
    }
    Some(type_bits.trailing_zeros())
}

fn format_supports_opaque_sampled(
    raw: &ash::Instance,
    physical: vk::PhysicalDevice,
    format: vk::Format,
) -> bool {
    let mut external_info =
        vk::PhysicalDeviceExternalImageFormatInfo::default().handle_type(MEMORY_OPAQUE_FD);
    let info = vk::PhysicalDeviceImageFormatInfo2::default()
        .format(format)
        .ty(vk::ImageType::TYPE_2D)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(OPAQUE_IMAGE_USAGE)
        .push_next(&mut external_info);
    let mut external_props = vk::ExternalImageFormatProperties::default();
    let mut props = vk::ImageFormatProperties2::default().push_next(&mut external_props);
    unsafe { raw.get_physical_device_image_format_properties2(physical, &info, &mut props) }
        .is_ok()
        && external_props
            .external_memory_properties
            .external_memory_features
            .contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE)
}

pub(super) struct VulkanVideo {
    device: Arc<VulkanDevice>,
    target: Target,
    clock: u64,
    decoded_surfaces: FxHashMap<u64, CachedYuvSurface>,
    rgb_surfaces: FxHashMap<u64, CachedRgbSurface>,
}

struct VulkanDevice {
    wgpu: Arc<wgpu::Device>,
    instance: ash::Instance,
    physical: vk::PhysicalDevice,
    raw: ash::Device,
    external_memory: khr::external_memory_fd::Device,
    external_semaphore: khr::external_semaphore_fd::Device,
    queue_family: u32,
    wait_sem_pool: Mutex<Vec<vk::Semaphore>>,
    signal_sem_pool: Mutex<Vec<vk::Semaphore>>,
}

impl Drop for VulkanDevice {
    fn drop(&mut self) {
        let wait = self.wait_sem_pool.get_mut();
        for sem in wait.drain(..) {
            unsafe { self.raw.destroy_semaphore(sem, None) };
        }
        let signal = self.signal_sem_pool.get_mut();
        for sem in signal.drain(..) {
            unsafe { self.raw.destroy_semaphore(sem, None) };
        }
    }
}

struct ExternalVkImage {
    device: Arc<VulkanDevice>,
    image: vk::Image,
    memories: SmallVec<[vk::DeviceMemory; 4]>,
}

impl Drop for ExternalVkImage {
    fn drop(&mut self) {
        unsafe {
            self.device.raw.destroy_image(self.image, None);
            for &memory in &self.memories {
                self.device.raw.free_memory(memory, None);
            }
        }
    }
}

pub(super) struct PooledSemaphore {
    device: Arc<VulkanDevice>,
    semaphore: vk::Semaphore,
    exportable: bool,
}

impl PooledSemaphore {
    pub(super) fn raw(&self) -> vk::Semaphore {
        self.semaphore
    }
}

impl Drop for PooledSemaphore {
    fn drop(&mut self) {
        let pool = if self.exportable {
            &self.device.signal_sem_pool
        } else {
            &self.device.wait_sem_pool
        };
        let mut guard = pool.lock();
        if guard.len() < 16 {
            guard.push(self.semaphore);
        } else {
            drop(guard);
            unsafe { self.device.raw.destroy_semaphore(self.semaphore, None) };
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ExternalImageRef {
    pub(super) image: vk::Image,
    pub(super) foreign_queue_family: u32,
}

pub(super) struct CachedYuvSurface {
    owner: Weak<DmaSurface>,
    last_used: u64,
    pub(super) images: SmallVec<[ExternalImageRef; 2]>,
    _textures: SmallVec<[wgpu::Texture; 2]>,
    pub(super) y_view: wgpu::TextureView,
    pub(super) uv_view: wgpu::TextureView,
    pub(super) bind_groups: SmallVec<[((usize, u64), wgpu::BindGroup); 2]>,
}

pub(super) struct CachedRgbSurface {
    owner: Weak<Buffer>,
    last_used: u64,
    pub(super) image: ExternalImageRef,
    _texture: wgpu::Texture,
    pub(super) view: wgpu::TextureView,
    pub(super) bind_groups: SmallVec<[((usize, u64), wgpu::BindGroup); 2]>,
}

impl VulkanVideo {
    pub(super) fn new(adapter: &wgpu::Adapter, device: Arc<wgpu::Device>) -> Option<Self> {
        let hal_adapter = unsafe { adapter.as_hal::<Vulkan>() }?;
        let hal_device = unsafe { device.as_hal::<Vulkan>() }?;
        if !DEVICE_EXTENSIONS
            .iter()
            .all(|ext| hal_device.enabled_device_extensions().contains(ext))
            || hal_adapter.raw_physical_device() != hal_device.raw_physical_device()
        {
            return None;
        }
        let target = probe(&hal_adapter, device.features())?;
        let instance = hal_device.shared_instance().raw_instance();
        let raw = hal_device.raw_device();
        let device = VulkanDevice {
            wgpu: device.clone(),
            instance: instance.clone(),
            physical: hal_device.raw_physical_device(),
            raw: raw.clone(),
            external_memory: khr::external_memory_fd::Device::new(instance, raw),
            external_semaphore: khr::external_semaphore_fd::Device::new(instance, raw),
            queue_family: hal_device.queue_family_index(),
            wait_sem_pool: Mutex::new(Vec::new()),
            signal_sem_pool: Mutex::new(Vec::new()),
        };
        Some(Self {
            device: Arc::new(device),
            target,
            clock: 0,
            decoded_surfaces: FxHashMap::default(),
            rgb_surfaces: FxHashMap::default(),
        })
    }

    pub(super) fn target(&self) -> Target {
        self.target.clone()
    }

    pub(super) fn prune_imports(&mut self) -> bool {
        self.decoded_surfaces
            .retain(|_, entry| entry.owner.strong_count() != 0);
        self.rgb_surfaces
            .retain(|_, entry| entry.owner.strong_count() != 0);
        !self.decoded_surfaces.is_empty() || !self.rgb_surfaces.is_empty()
    }

    pub(super) fn discard_imports(&mut self) {
        self.decoded_surfaces.clear();
        self.rgb_surfaces.clear();
    }

    pub(super) fn get_or_import_yuv(
        &mut self,
        surface: &Arc<DmaSurface>,
    ) -> Result<&mut CachedYuvSurface> {
        self.clock = self.clock.wrapping_add(1);
        let now = self.clock;
        let id = surface.surface_id;
        let hit = self
            .decoded_surfaces
            .get(&id)
            .is_some_and(|entry| entry.owner.ptr_eq(&Arc::downgrade(surface)));
        if !hit {
            self.decoded_surfaces.remove(&id);
            if self.decoded_surfaces.len() >= MAX_CACHED_YUV_SURFACES {
                self.decoded_surfaces
                    .retain(|_, entry| entry.owner.strong_count() != 0);
                if self.decoded_surfaces.len() >= MAX_CACHED_YUV_SURFACES
                    && let Some(&oldest) = self
                        .decoded_surfaces
                        .iter()
                        .min_by_key(|(_, entry)| entry.last_used)
                        .map(|(k, _)| k)
                {
                    self.decoded_surfaces.remove(&oldest);
                }
            }
            let imported = self.import_yuv_surface(surface, now)?;
            self.decoded_surfaces.insert(id, imported);
        }
        let entry = self
            .decoded_surfaces
            .get_mut(&id)
            .context("已缓存的 YUV 视频表面缺失")?;
        entry.last_used = now;
        Ok(entry)
    }

    pub(super) fn get_or_import_rgb(
        &mut self,
        buffer: &Arc<Buffer>,
    ) -> Result<&mut CachedRgbSurface> {
        self.clock = self.clock.wrapping_add(1);
        let now = self.clock;
        let id = buffer.slot_id;
        let hit = self
            .rgb_surfaces
            .get(&id)
            .is_some_and(|entry| entry.owner.ptr_eq(&Arc::downgrade(buffer)));
        if !hit {
            self.rgb_surfaces.remove(&id);
            if self.rgb_surfaces.len() >= MAX_CACHED_RGB_SURFACES {
                self.rgb_surfaces
                    .retain(|_, entry| entry.owner.strong_count() != 0);
                if self.rgb_surfaces.len() >= MAX_CACHED_RGB_SURFACES
                    && let Some(&oldest) = self
                        .rgb_surfaces
                        .iter()
                        .min_by_key(|(_, entry)| entry.last_used)
                        .map(|(k, _)| k)
                {
                    self.rgb_surfaces.remove(&oldest);
                }
            }
            let imported = self.import_rgb_buffer(buffer, now)?;
            self.rgb_surfaces.insert(id, imported);
        }
        let entry = self
            .rgb_surfaces
            .get_mut(&id)
            .context("已缓存的共享视频纹理缺失")?;
        entry.last_used = now;
        Ok(entry)
    }

    pub(super) fn import_wait_semaphore(&self, ready_fd: OwnedFd) -> Result<PooledSemaphore> {
        let sem = self.device.acquire_semaphore(false)?;
        let info = vk::ImportSemaphoreFdInfoKHR::default()
            .semaphore(sem.semaphore)
            .handle_type(SYNC_HANDLE)
            .flags(vk::SemaphoreImportFlags::TEMPORARY)
            .fd(ready_fd.as_raw_fd());
        unsafe { self.device.external_semaphore.import_semaphore_fd(&info) }
            .context("将视频帧同步文件导入 Vulkan 信号量")?;
        let _ = ready_fd.into_raw_fd();
        Ok(sem)
    }

    pub(super) fn acquire_signal_semaphore(&self) -> Result<Option<PooledSemaphore>> {
        if !self.target.export_sync_fd {
            return Ok(None);
        }
        self.device.acquire_semaphore(true).map(Some)
    }

    pub(super) fn export_sync_fd(&self, semaphore: &PooledSemaphore) -> Result<OwnedFd> {
        let info = vk::SemaphoreGetFdInfoKHR::default()
            .semaphore(semaphore.semaphore)
            .handle_type(SYNC_HANDLE);
        let raw_fd = unsafe { self.device.external_semaphore.get_semaphore_fd(&info) }
            .context("导出 Vulkan 释放同步文件")?;
        ensure!(raw_fd >= 0, "Vulkan 返回了无效的同步文件描述符");
        Ok(unsafe { OwnedFd::from_raw_fd(raw_fd) })
    }

    pub(super) fn record_acquire_barriers(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        images: &[ExternalImageRef],
    ) -> Result<()> {
        if images.is_empty() {
            return Ok(());
        }
        let subresource = vk::ImageSubresourceRange::default()
            .aspect_mask(vk::ImageAspectFlags::COLOR)
            .level_count(1)
            .layer_count(1);
        let barriers: SmallVec<[vk::ImageMemoryBarrier<'_>; 4]> = images
            .iter()
            .map(|entry| {
                vk::ImageMemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::empty())
                    .dst_access_mask(vk::AccessFlags::SHADER_READ)
                    .old_layout(vk::ImageLayout::GENERAL)
                    .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                    .src_queue_family_index(entry.foreign_queue_family)
                    .dst_queue_family_index(self.device.queue_family)
                    .image(entry.image)
                    .subresource_range(subresource)
            })
            .collect();
        unsafe {
            encoder.as_hal_mut::<Vulkan, _, _>(|hal_encoder| {
                let hal_encoder = hal_encoder.context("无法录制 Vulkan 视频获取屏障")?;
                self.device.raw.cmd_pipeline_barrier(
                    hal_encoder.raw_handle(),
                    vk::PipelineStageFlags::FRAGMENT_SHADER,
                    vk::PipelineStageFlags::FRAGMENT_SHADER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &barriers,
                );
                Ok::<_, anyhow::Error>(())
            })
        }
    }

    pub(super) fn record_release_barriers(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        images: &[ExternalImageRef],
    ) -> Result<()> {
        if images.is_empty() {
            return Ok(());
        }
        let subresource = vk::ImageSubresourceRange::default()
            .aspect_mask(vk::ImageAspectFlags::COLOR)
            .level_count(1)
            .layer_count(1);
        let barriers: SmallVec<[vk::ImageMemoryBarrier<'_>; 4]> = images
            .iter()
            .map(|entry| {
                vk::ImageMemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::SHADER_READ)
                    .dst_access_mask(vk::AccessFlags::empty())
                    .old_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                    .new_layout(vk::ImageLayout::GENERAL)
                    .src_queue_family_index(self.device.queue_family)
                    .dst_queue_family_index(entry.foreign_queue_family)
                    .image(entry.image)
                    .subresource_range(subresource)
            })
            .collect();
        unsafe {
            encoder.as_hal_mut::<Vulkan, _, _>(|hal_encoder| {
                let hal_encoder = hal_encoder.context("无法录制 Vulkan 视频释放屏障")?;
                self.device.raw.cmd_pipeline_barrier(
                    hal_encoder.raw_handle(),
                    vk::PipelineStageFlags::FRAGMENT_SHADER,
                    vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &barriers,
                );
                Ok::<_, anyhow::Error>(())
            })
        }
    }

    fn import_yuv_surface(
        &self,
        surface: &Arc<DmaSurface>,
        last_used: u64,
    ) -> Result<CachedYuvSurface> {
        let [width, height] = surface.coded_size;
        let limit = self.device.wgpu.limits().max_texture_dimension_2d;
        ensure!(
            width > 0 && height > 0 && width <= limit && height <= limit,
            "解码视频尺寸 {}×{} 超出 GPU 纹理范围",
            width,
            height,
        );
        ensure!(
            !surface.objects.is_empty() && !surface.planes.is_empty(),
            "解码 DMA-BUF 缺少平面描述"
        );

        let features = self.device.wgpu.features();
        let multiplanar_feature = match surface.format {
            DrmFourcc::Nv12 => features.contains(wgpu::Features::TEXTURE_FORMAT_NV12),
            DrmFourcc::P010 => {
                features.contains(wgpu::Features::TEXTURE_FORMAT_P010)
                    && features.contains(wgpu::Features::TEXTURE_FORMAT_16BIT_NORM)
            }
            other => anyhow::bail!("不支持的解码 DMA-BUF 格式: {other:?}"),
        };

        if multiplanar_feature {
            match self.import_yuv_multiplanar(surface, last_used) {
                Ok(cached) => return Ok(cached),
                Err(error) => {
                    if surface.planes.len() != 2 {
                        return Err(error);
                    }
                    log::debug!("多平面 DMA-BUF 导入回退到分平面模式: {error:#}");
                }
            }
        }
        self.import_yuv_separate_planes(surface, last_used)
    }

    fn import_yuv_multiplanar(
        &self,
        surface: &Arc<DmaSurface>,
        last_used: u64,
    ) -> Result<CachedYuvSurface> {
        let (vk_format, wgpu_format, y_format, uv_format) = match surface.format {
            DrmFourcc::Nv12 => (
                vk::Format::G8_B8R8_2PLANE_420_UNORM,
                wgpu::TextureFormat::NV12,
                wgpu::TextureFormat::R8Unorm,
                wgpu::TextureFormat::Rg8Unorm,
            ),
            DrmFourcc::P010 => (
                vk::Format::G10X6_B10X6R10X6_2PLANE_420_UNORM_3PACK16,
                wgpu::TextureFormat::P010,
                wgpu::TextureFormat::R16Unorm,
                wgpu::TextureFormat::Rg16Unorm,
            ),
            other => anyhow::bail!("不支持的多平面格式: {other:?}"),
        };

        let modifier = surface.objects[0].modifier;
        let modifier_props =
            drm_modifier_properties(&self.device.instance, self.device.physical, vk_format)
                .into_iter()
                .find(|entry| entry.drm_format_modifier == modifier)
                .context("Vulkan 驱动不支持该多平面 DRM modifier")?;
        ensure!(
            modifier_props.drm_format_modifier_plane_count as usize == surface.planes.len(),
            "DRM modifier 平面数与导出描述符不匹配"
        );
        let required = vk::FormatFeatureFlags::SAMPLED_IMAGE
            | vk::FormatFeatureFlags::SAMPLED_IMAGE_FILTER_LINEAR;
        ensure!(
            modifier_props
                .drm_format_modifier_tiling_features
                .contains(required),
            "多平面 DRM modifier 不支持线性采样"
        );
        let disjoint = surface.objects.len() > 1;
        if disjoint {
            ensure!(
                modifier_props
                    .drm_format_modifier_tiling_features
                    .contains(vk::FormatFeatureFlags::DISJOINT),
                "多平面 DRM modifier 不支持分离内存对象"
            );
        }

        let mut flags = vk::ImageCreateFlags::MUTABLE_FORMAT | vk::ImageCreateFlags::EXTENDED_USAGE;
        if disjoint {
            flags |= vk::ImageCreateFlags::DISJOINT;
        }
        ensure!(
            dmabuf_importable(
                &self.device.instance,
                self.device.physical,
                vk_format,
                modifier,
                flags,
            ),
            "Vulkan 设备不支持导入该多平面 DMA-BUF"
        );

        let plane_layouts: SmallVec<[vk::SubresourceLayout; 4]> = surface
            .planes
            .iter()
            .map(|plane| vk::SubresourceLayout {
                offset: u64::from(plane.offset),
                row_pitch: u64::from(plane.stride),
                ..Default::default()
            })
            .collect();
        let mut modifier_info = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
            .drm_format_modifier(modifier)
            .plane_layouts(&plane_layouts);
        let mut external_info =
            vk::ExternalMemoryImageCreateInfo::default().handle_types(MEMORY_DMA_BUF);
        let [width, height] = surface.coded_size;
        let image_info = vk::ImageCreateInfo::default()
            .flags(flags)
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk_format)
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(vk::ImageUsageFlags::SAMPLED)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut modifier_info)
            .push_next(&mut external_info);

        let image = unsafe { self.device.raw.create_image(&image_info, None) }
            .context("创建多平面 DMA-BUF Vulkan 图像失败")?;
        let mut owned = ExternalVkImage {
            device: self.device.clone(),
            image,
            memories: SmallVec::new(),
        };

        if !disjoint {
            let obj = &surface.objects[0];
            let req = unsafe { self.device.raw.get_image_memory_requirements(image) };
            let mem = self.device.import_dmabuf_memory(
                &obj.fd,
                obj.size.max(req.size),
                req.memory_type_bits,
                Some(image),
            )?;
            owned.memories.push(mem);
            unsafe { self.device.raw.bind_image_memory(image, mem, 0) }
                .context("绑定多平面 DMA-BUF 内存失败")?;
        } else {
            let aspects = [
                vk::ImageAspectFlags::MEMORY_PLANE_0_EXT,
                vk::ImageAspectFlags::MEMORY_PLANE_1_EXT,
                vk::ImageAspectFlags::MEMORY_PLANE_2_EXT,
                vk::ImageAspectFlags::MEMORY_PLANE_3_EXT,
            ];
            let mut obj_memories: SmallVec<[Option<vk::DeviceMemory>; 4]> =
                smallvec::smallvec![None; surface.objects.len()];
            let mut plane_memories: SmallVec<[vk::DeviceMemory; 4]> = SmallVec::new();
            for (plane_idx, plane) in surface.planes.iter().enumerate() {
                let aspect = *aspects
                    .get(plane_idx)
                    .context("DMA-BUF 内存平面索引越界")?;
                let obj_idx = usize::from(plane.object_index);
                let obj = surface
                    .objects
                    .get(obj_idx)
                    .context("DMA-BUF 对象索引越界")?;
                let mut plane_req_info =
                    vk::ImagePlaneMemoryRequirementsInfo::default().plane_aspect(aspect);
                let req_info = vk::ImageMemoryRequirementsInfo2::default()
                    .image(image)
                    .push_next(&mut plane_req_info);
                let mut req2 = vk::MemoryRequirements2::default();
                unsafe {
                    self.device
                        .raw
                        .get_image_memory_requirements2(&req_info, &mut req2);
                }
                let req = req2.memory_requirements;
                let mem = if let Some(existing) = obj_memories[obj_idx] {
                    existing
                } else {
                    let imported = self.device.import_dmabuf_memory(
                        &obj.fd,
                        obj.size.max(req.size),
                        req.memory_type_bits,
                        None,
                    )?;
                    owned.memories.push(imported);
                    obj_memories[obj_idx] = Some(imported);
                    imported
                };
                plane_memories.push(mem);
            }
            let mut plane_bind_infos: SmallVec<[vk::BindImagePlaneMemoryInfo<'_>; 4]> =
                SmallVec::new();
            for plane_idx in 0..surface.planes.len() {
                plane_bind_infos.push(
                    vk::BindImagePlaneMemoryInfo::default().plane_aspect(aspects[plane_idx]),
                );
            }
            let mut bind_infos: SmallVec<[vk::BindImageMemoryInfo<'_>; 4]> = SmallVec::new();
            for (plane_idx, plane_bind) in plane_bind_infos.iter_mut().enumerate() {
                bind_infos.push(
                    vk::BindImageMemoryInfo::default()
                        .image(image)
                        .memory(plane_memories[plane_idx])
                        .memory_offset(0)
                        .push_next(plane_bind),
                );
            }
            unsafe { self.device.raw.bind_image_memory2(&bind_infos) }
                .context("绑定分离多平面 DMA-BUF 内存失败")?;
        }

        let texture = self.wrap_external_texture(
            owned,
            wgpu_format,
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            "DMA-BUF YUV video",
        )?;
        let y_view = texture.create_view(&wgpu::TextureViewDescriptor {
            label: Some("DMA-BUF Y plane"),
            format: Some(y_format),
            dimension: Some(wgpu::TextureViewDimension::D2),
            aspect: wgpu::TextureAspect::Plane0,
            ..Default::default()
        });
        let uv_view = texture.create_view(&wgpu::TextureViewDescriptor {
            label: Some("DMA-BUF UV plane"),
            format: Some(uv_format),
            dimension: Some(wgpu::TextureViewDimension::D2),
            aspect: wgpu::TextureAspect::Plane1,
            ..Default::default()
        });

        let mut images = SmallVec::new();
        images.push(ExternalImageRef {
            image,
            foreign_queue_family: vk::QUEUE_FAMILY_FOREIGN_EXT,
        });
        let mut textures = SmallVec::new();
        textures.push(texture);

        Ok(CachedYuvSurface {
            owner: Arc::downgrade(surface),
            last_used,
            images,
            _textures: textures,
            y_view,
            uv_view,
            bind_groups: SmallVec::new(),
        })
    }

    fn import_yuv_separate_planes(
        &self,
        surface: &Arc<DmaSurface>,
        last_used: u64,
    ) -> Result<CachedYuvSurface> {
        ensure!(
            surface.planes.len() == 2,
            "分平面导入仅支持 2 平面 DMA-BUF"
        );
        let (plane_formats, plane_bytes) = match surface.format {
            DrmFourcc::Nv12 => (
                [
                    (vk::Format::R8_UNORM, wgpu::TextureFormat::R8Unorm),
                    (vk::Format::R8G8_UNORM, wgpu::TextureFormat::Rg8Unorm),
                ],
                [1_u64, 2_u64],
            ),
            DrmFourcc::P010 => {
                ensure!(
                    self.device
                        .wgpu
                        .features()
                        .contains(wgpu::Features::TEXTURE_FORMAT_16BIT_NORM),
                    "设备不支持 P010 采样"
                );
                (
                    [
                        (vk::Format::R16_UNORM, wgpu::TextureFormat::R16Unorm),
                        (vk::Format::R16G16_UNORM, wgpu::TextureFormat::Rg16Unorm),
                    ],
                    [2_u64, 4_u64],
                )
            }
            other => anyhow::bail!("不支持的解码 DMA-BUF 格式: {other:?}"),
        };

        let [w, h] = surface.coded_size;
        let sizes = [[w, h], [w.div_ceil(2), h.div_ceil(2)]];
        let mut images = SmallVec::new();
        let mut textures = SmallVec::new();
        let mut views = SmallVec::<[wgpu::TextureView; 2]>::new();

        for i in 0..2 {
            let plane = surface.planes[i];
            let obj = surface
                .objects
                .get(usize::from(plane.object_index))
                .context("DMA-BUF 对象索引越界")?;
            let (vk_fmt, wgpu_fmt) = plane_formats[i];
            let [pw, ph] = sizes[i];
            let width_in_bytes = u64::from(pw) * plane_bytes[i];
            ensure!(
                u64::from(plane.stride) >= width_in_bytes,
                "DMA-BUF 平面行跨度小于宽度"
            );
            ensure!(
                single_plane_dmabuf_importable(
                    &self.device.instance,
                    self.device.physical,
                    vk_fmt,
                    obj.modifier,
                ),
                "设备不支持导入该分平面 DMA-BUF"
            );
            let owned = self.device.import_single_plane_dmabuf(
                &obj.fd,
                obj.size,
                vk_fmt,
                pw,
                ph,
                obj.modifier,
                plane.offset,
                plane.stride,
            )?;
            let raw_image = owned.image;
            let texture = self.wrap_external_texture(
                owned,
                wgpu_fmt,
                wgpu::Extent3d {
                    width: pw,
                    height: ph,
                    depth_or_array_layers: 1,
                },
                "DMA-BUF YUV plane",
            )?;
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            images.push(ExternalImageRef {
                image: raw_image,
                foreign_queue_family: vk::QUEUE_FAMILY_FOREIGN_EXT,
            });
            textures.push(texture);
            views.push(view);
        }

        let mut iter = views.into_iter();
        let y_view = iter.next().context("缺少 Y 平面视图")?;
        let uv_view = iter.next().context("缺少 UV 平面视图")?;

        Ok(CachedYuvSurface {
            owner: Arc::downgrade(surface),
            last_used,
            images,
            _textures: textures,
            y_view,
            uv_view,
            bind_groups: SmallVec::new(),
        })
    }

    fn import_rgb_buffer(
        &self,
        buffer: &Arc<Buffer>,
        last_used: u64,
    ) -> Result<CachedRgbSurface> {
        let limit = self.device.wgpu.limits().max_texture_dimension_2d;
        ensure!(
            buffer.width > 0
                && buffer.height > 0
                && buffer.width <= limit
                && buffer.height <= limit,
            "共享视频画面尺寸 {}×{} 超出 GPU 纹理范围",
            buffer.width,
            buffer.height,
        );
        let (vk_format, wgpu_format) = match buffer.format {
            BufferFormat::Rgba8Unorm => (vk::Format::R8G8B8A8_UNORM, wgpu::TextureFormat::Rgba8Unorm),
            BufferFormat::Rgb10a2Unorm => (
                vk::Format::A2B10G10R10_UNORM_PACK32,
                wgpu::TextureFormat::Rgb10a2Unorm,
            ),
            BufferFormat::Rgba16Float => (
                vk::Format::R16G16B16A16_SFLOAT,
                wgpu::TextureFormat::Rgba16Float,
            ),
        };

        let (owned, foreign_queue_family) = match buffer.memory {
            ExternalMemory::DmaBuf {
                modifier,
                stride,
                offset,
            } => {
                let width_in_bytes = u64::from(buffer.width) * u64::from(buffer.format.bytes_per_pixel());
                ensure!(
                    u64::from(stride) >= width_in_bytes,
                    "DMA-BUF 视频行跨度小于画面宽度"
                );
                let allocation_size = query_fd_size(&buffer.fd)?;
                let visible_size = u64::from(offset)
                    .checked_add(u64::from(stride) * u64::from(buffer.height - 1))
                    .and_then(|size| size.checked_add(width_in_bytes))
                    .context("DMA-BUF 视频范围溢出")?;
                ensure!(allocation_size >= visible_size, "DMA-BUF 小于视频画面范围");
                ensure!(
                    single_plane_dmabuf_importable(
                        &self.device.instance,
                        self.device.physical,
                        vk_format,
                        modifier,
                    ),
                    "Vulkan 设备不支持采样导入该 DMA-BUF 格式与布局"
                );
                let owned = self.device.import_single_plane_dmabuf(
                    &buffer.fd,
                    allocation_size,
                    vk_format,
                    buffer.width,
                    buffer.height,
                    modifier,
                    offset,
                    stride,
                )?;
                (owned, vk::QUEUE_FAMILY_FOREIGN_EXT)
            }
            ExternalMemory::OpaqueFd {
                allocation_size,
                dedicated,
            } => {
                ensure!(
                    format_supports_opaque_sampled(
                        &self.device.instance,
                        self.device.physical,
                        vk_format,
                    ),
                    "Vulkan 设备不支持采样导入 OPAQUE_FD 视频纹理"
                );
                let owned = self.device.import_opaque_fd_image(
                    &buffer.fd,
                    allocation_size,
                    dedicated,
                    vk_format,
                    buffer.width,
                    buffer.height,
                )?;
                (owned, vk::QUEUE_FAMILY_EXTERNAL)
            }
        };

        let raw_image = owned.image;
        let texture = self.wrap_external_texture(
            owned,
            wgpu_format,
            wgpu::Extent3d {
                width: buffer.width,
                height: buffer.height,
                depth_or_array_layers: 1,
            },
            "shared Vulkan video frame",
        )?;
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());

        Ok(CachedRgbSurface {
            owner: Arc::downgrade(buffer),
            last_used,
            image: ExternalImageRef {
                image: raw_image,
                foreign_queue_family,
            },
            _texture: texture,
            view,
            bind_groups: SmallVec::new(),
        })
    }

    fn wrap_external_texture(
        &self,
        owned: ExternalVkImage,
        format: wgpu::TextureFormat,
        size: wgpu::Extent3d,
        label: &'static str,
    ) -> Result<wgpu::Texture> {
        let vk_image = owned.image;
        let hal_device = unsafe { self.device.wgpu.as_hal::<Vulkan>() }
            .context("视频设备不是 Vulkan 设备")?;
        let hal_texture = unsafe {
            hal_device.texture_from_raw(
                vk_image,
                &hal::TextureDescriptor {
                    label: Some(label),
                    size,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage: wgpu::TextureUses::RESOURCE,
                    memory_flags: hal::MemoryFlags::empty(),
                    view_formats: Vec::new(),
                    texture_binding_view_dimension: Some(wgpu::TextureViewDimension::D2),
                },
                Some(Box::new(move || drop(owned))),
                vulkan::TextureMemory::External,
            )
        };
        drop(hal_device);
        let texture = unsafe {
            self.device.wgpu.create_texture_from_hal::<Vulkan>(
                hal_texture,
                &wgpu::TextureDescriptor {
                    label: Some(label),
                    size,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                    texture_binding_view_dimension: Some(wgpu::TextureViewDimension::D2),
                },
                wgpu::TextureUses::RESOURCE,
                true,
            )
        };
        Ok(texture)
    }
}

impl VulkanDevice {
    fn acquire_semaphore(self: &Arc<Self>, exportable: bool) -> Result<PooledSemaphore> {
        let pool = if exportable {
            &self.signal_sem_pool
        } else {
            &self.wait_sem_pool
        };
        if let Some(semaphore) = pool.lock().pop() {
            return Ok(PooledSemaphore {
                device: self.clone(),
                semaphore,
                exportable,
            });
        }
        let mut export_info =
            vk::ExportSemaphoreCreateInfo::default().handle_types(SYNC_HANDLE);
        let mut create_info = vk::SemaphoreCreateInfo::default();
        if exportable {
            create_info = create_info.push_next(&mut export_info);
        }
        let semaphore = unsafe { self.raw.create_semaphore(&create_info, None) }
            .context("创建 Vulkan 视频同步信号量")?;
        Ok(PooledSemaphore {
            device: self.clone(),
            semaphore,
            exportable,
        })
    }

    fn import_dmabuf_memory(
        &self,
        source_fd: &OwnedFd,
        allocation_size: u64,
        required_memory_type_bits: u32,
        dedicated_image: Option<vk::Image>,
    ) -> Result<vk::DeviceMemory> {
        let fd = source_fd.try_clone().context("复制 DMA-BUF 文件描述符")?;
        let mut fd_properties = vk::MemoryFdPropertiesKHR::default();
        unsafe {
            self.external_memory.get_memory_fd_properties(
                MEMORY_DMA_BUF,
                fd.as_raw_fd(),
                &mut fd_properties,
            )
        }
        .context("查询 DMA-BUF 的 Vulkan 内存类型")?;
        let types = required_memory_type_bits & fd_properties.memory_type_bits;
        ensure!(types != 0, "DMA-BUF 与当前 Vulkan 设备的内存类型不匹配");

        let mut import = vk::ImportMemoryFdInfoKHR::default()
            .handle_type(MEMORY_DMA_BUF)
            .fd(fd.as_raw_fd());
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default();
        let mut alloc_info = vk::MemoryAllocateInfo::default()
            .allocation_size(allocation_size)
            .memory_type_index(types.trailing_zeros())
            .push_next(&mut import);
        if let Some(image) = dedicated_image {
            dedicated = dedicated.image(image);
            alloc_info = alloc_info.push_next(&mut dedicated);
        }
        let memory = unsafe { self.raw.allocate_memory(&alloc_info, None) }
            .context("将 DMA-BUF 导入 Vulkan 内存")?;
        let _ = fd.into_raw_fd();
        Ok(memory)
    }

    #[allow(clippy::too_many_arguments)]
    fn import_single_plane_dmabuf(
        self: &Arc<Self>,
        source_fd: &OwnedFd,
        allocation_size: u64,
        format: vk::Format,
        width: u32,
        height: u32,
        modifier: u64,
        offset: u32,
        stride: u32,
    ) -> Result<ExternalVkImage> {
        let plane_layout = [vk::SubresourceLayout {
            offset: u64::from(offset),
            row_pitch: u64::from(stride),
            ..Default::default()
        }];
        let mut modifier_info = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
            .drm_format_modifier(modifier)
            .plane_layouts(&plane_layout);
        let mut external_info =
            vk::ExternalMemoryImageCreateInfo::default().handle_types(MEMORY_DMA_BUF);
        let image_info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(vk::ImageUsageFlags::SAMPLED)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut modifier_info)
            .push_next(&mut external_info);

        let image = unsafe { self.raw.create_image(&image_info, None) }
            .context("创建 DMA-BUF Vulkan 图像")?;
        let mut owned = ExternalVkImage {
            device: self.clone(),
            image,
            memories: SmallVec::new(),
        };
        let requirements = unsafe { self.raw.get_image_memory_requirements(image) };
        let alloc_size = allocation_size.max(requirements.size);
        let memory = self.import_dmabuf_memory(
            source_fd,
            alloc_size,
            requirements.memory_type_bits,
            Some(image),
        )?;
        owned.memories.push(memory);
        unsafe { self.raw.bind_image_memory(image, memory, 0) }
            .context("将 Vulkan 图像绑定到 DMA-BUF 内存")?;
        Ok(owned)
    }

    fn import_opaque_fd_image(
        self: &Arc<Self>,
        source_fd: &OwnedFd,
        allocation_size: u64,
        dedicated: bool,
        format: vk::Format,
        width: u32,
        height: u32,
    ) -> Result<ExternalVkImage> {
        let mut external_info =
            vk::ExternalMemoryImageCreateInfo::default().handle_types(MEMORY_OPAQUE_FD);
        let image_info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(OPAQUE_IMAGE_USAGE)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut external_info);

        let image = unsafe { self.raw.create_image(&image_info, None) }
            .context("创建 OPAQUE_FD Vulkan 图像")?;
        let mut owned = ExternalVkImage {
            device: self.clone(),
            image,
            memories: SmallVec::new(),
        };
        let requirements = unsafe { self.raw.get_image_memory_requirements(image) };
        let alloc_size = allocation_size.max(requirements.size);
        let memory_type_index =
            find_memory_type_index(&self.instance, self.physical, requirements.memory_type_bits)
                .context("OPAQUE_FD 与当前 Vulkan 设备的内存类型不匹配")?;
        let fd = source_fd.try_clone().context("复制 OPAQUE_FD 文件描述符")?;

        let mut import = vk::ImportMemoryFdInfoKHR::default()
            .handle_type(MEMORY_OPAQUE_FD)
            .fd(fd.as_raw_fd());
        let mut dedicated_info = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let mut alloc_info = vk::MemoryAllocateInfo::default()
            .allocation_size(alloc_size)
            .memory_type_index(memory_type_index)
            .push_next(&mut import);
        if dedicated {
            alloc_info = alloc_info.push_next(&mut dedicated_info);
        }
        let memory = unsafe { self.raw.allocate_memory(&alloc_info, None) }
            .context("将 OPAQUE_FD 导入 Vulkan 内存")?;
        let _ = fd.into_raw_fd();
        owned.memories.push(memory);
        unsafe { self.raw.bind_image_memory(image, memory, 0) }
            .context("将 Vulkan 图像绑定到 OPAQUE_FD 内存")?;
        Ok(owned)
    }
}

fn query_fd_size(fd: &OwnedFd) -> Result<u64> {
    let size = unsafe { libc::lseek(fd.as_raw_fd(), 0, libc::SEEK_END) };
    u64::try_from(size)
        .map_err(|_| std::io::Error::last_os_error())
        .context("查询 DMA-BUF 分配大小")
}

pub(super) fn import_sync_file_to_dmabuf(dmabuf_fd: &OwnedFd, sync_fd: &OwnedFd) {
    let arg = DmaBufImportSyncFile {
        flags: DMA_BUF_SYNC_READ,
        fd: sync_fd.as_raw_fd(),
    };
    let _ = unsafe {
        libc::ioctl(
            dmabuf_fd.as_raw_fd(),
            DMA_BUF_IOCTL_IMPORT_SYNC_FILE,
            &arg,
        )
    };
}
