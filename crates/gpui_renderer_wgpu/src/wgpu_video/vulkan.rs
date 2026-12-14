use anyhow::{Context as _, Result, ensure};
use ash::{ext, khr, vk};
use std::{
    ffi::CStr,
    fs,
    os::{
        fd::{AsRawFd, IntoRawFd},
        unix::fs::MetadataExt,
    },
    path::PathBuf,
    sync::Arc,
};
use video_frame::linux::{Buffer, Frame, GpuUse, Target};
use wgpu::hal::{api::Vulkan, vulkan};

use super::{VideoCompletions, VideoImports, VideoTexture, video_texture_extent};

const HDR_FORMAT: vk::Format = vk::Format::A2B10G10R10_UNORM_PACK32;
const FORMAT: vk::Format = vk::Format::R8G8B8A8_UNORM;
const IMAGE_USAGE: vk::ImageUsageFlags = vk::ImageUsageFlags::TRANSFER_SRC;
const MEMORY_HANDLE: vk::ExternalMemoryHandleTypeFlags =
    vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT;
const SYNC_HANDLE: vk::ExternalSemaphoreHandleTypeFlags =
    vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD;

const DEVICE_EXTENSIONS: [&CStr; 5] = [
    khr::external_memory_fd::NAME,
    ext::external_memory_dma_buf::NAME,
    ext::image_drm_format_modifier::NAME,
    ext::queue_family_foreign::NAME,
    khr::external_semaphore_fd::NAME,
];

pub(crate) fn open_device(
    adapter: &wgpu::Adapter,
    descriptor: &wgpu::DeviceDescriptor<'_>,
) -> Result<Option<(wgpu::Device, wgpu::Queue)>> {
    let Some(hal_adapter) = (unsafe { adapter.as_hal::<Vulkan>() }) else {
        return Ok(None);
    };
    if probe(&hal_adapter).is_none() {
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

fn probe(adapter: &vulkan::Adapter) -> Option<Target> {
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

    let importable = |format| {
        let mut external_info =
            vk::PhysicalDeviceExternalImageFormatInfo::default().handle_type(MEMORY_HANDLE);
        let mut modifier_info = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
            .drm_format_modifier(Buffer::MODIFIER)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        let info = vk::PhysicalDeviceImageFormatInfo2::default()
            .format(format)
            .ty(vk::ImageType::TYPE_2D)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(IMAGE_USAGE)
            .push_next(&mut external_info)
            .push_next(&mut modifier_info);
        let mut external_props = vk::ExternalImageFormatProperties::default();
        let mut props = vk::ImageFormatProperties2::default().push_next(&mut external_props);
        unsafe { raw.get_physical_device_image_format_properties2(physical, &info, &mut props) }
            .ok()?;
        if !external_props
            .external_memory_properties
            .external_memory_features
            .contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE)
        {
            return None;
        }

        Some(())
    };
    importable(FORMAT)?;
    let hdr = importable(HDR_FORMAT).is_some();

    let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
    let mut props = vk::PhysicalDeviceProperties2::default().push_next(&mut drm);
    unsafe { raw.get_physical_device_properties2(physical, &mut props) };
    if drm.has_render != vk::TRUE {
        return None;
    }
    let render_node = render_node(
        drm.render_major.try_into().ok()?,
        drm.render_minor.try_into().ok()?,
    )?;
    Some(Target { render_node, hdr })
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

pub(super) struct VulkanVideo {
    device: Arc<VulkanDevice>,
    target: Target,
    imports: VideoImports<Arc<ImportedImage>>,
}

struct VulkanDevice {
    _wgpu: Arc<wgpu::Device>,
    raw: ash::Device,
    external_memory: khr::external_memory_fd::Device,
    external_semaphore: khr::external_semaphore_fd::Device,
    queue_family: u32,
}

struct ImportedImage {
    device: Arc<VulkanDevice>,
    image: vk::Image,
    memory: vk::DeviceMemory,
}

impl Drop for ImportedImage {
    fn drop(&mut self) {
        unsafe {
            self.device.raw.destroy_image(self.image, None);
            self.device.raw.free_memory(self.memory, None);
        }
    }
}

struct ReadySemaphore {
    device: Arc<VulkanDevice>,
    semaphore: vk::Semaphore,
}

impl Drop for ReadySemaphore {
    fn drop(&mut self) {
        unsafe { self.device.raw.destroy_semaphore(self.semaphore, None) };
    }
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
        let target = probe(&hal_adapter)?;
        let instance = hal_device.shared_instance().raw_instance();
        let raw = hal_device.raw_device();
        let device = VulkanDevice {
            _wgpu: device.clone(),
            raw: raw.clone(),
            external_memory: khr::external_memory_fd::Device::new(instance, raw),
            external_semaphore: khr::external_semaphore_fd::Device::new(instance, raw),
            queue_family: hal_device.queue_family_index(),
        };
        Some(Self {
            device: Arc::new(device),
            target,
            imports: VideoImports::new(),
        })
    }

    pub(super) fn target(&self) -> Target {
        self.target.clone()
    }

    pub(super) fn prune_imports(&mut self) -> bool {
        self.imports.prune()
    }

    pub(super) fn discard_imports(&mut self) {
        self.imports.clear();
    }

    pub(super) fn copy_frame(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        destination: &VideoTexture,
        gpu_use: GpuUse,
        completions: &VideoCompletions,
    ) -> Result<()> {
        let frame = gpu_use.frame();
        let source = self.imports.get_or_insert(&frame.buffer, |buffer| {
            ImportedImage::new(self.device.clone(), buffer).map(Arc::new)
        })?;
        let ready = ReadySemaphore::new(self.device.clone(), frame)?;

        let mut prepare = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("prepare video texture"),
        });
        destination.initialize(&mut prepare);
        prepare.transition_resources(
            std::iter::empty(),
            std::iter::once(wgpu::TextureTransition {
                texture: &destination.texture,
                selector: None,
                state: wgpu::TextureUses::COPY_DST,
            }),
        );
        let prepare = prepare.finish();

        let mut copy = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("copy Vulkan video frame"),
        });
        {
            let texture = unsafe { destination.texture.as_hal::<Vulkan>() }
                .context("视频纹理与 Vulkan 设备不匹配")?;
            let image = unsafe { texture.raw_handle() };
            drop(texture);
            unsafe {
                copy.as_hal_mut::<Vulkan, _, _>(|encoder| {
                    let encoder = encoder.context("无法录制 Vulkan 视频帧复制")?;
                    self.device.record_copy(
                        encoder.raw_handle(),
                        source.image,
                        image,
                        frame.buffer.width,
                        frame.buffer.height,
                    );
                    Ok::<_, anyhow::Error>(())
                })?;
            }
        }
        let copy = copy.finish();

        let hal_queue = unsafe { queue.as_hal::<Vulkan>() }.context("视频队列不是 Vulkan 队列")?;
        hal_queue.add_wait_semaphore(ready.semaphore, None, vk::PipelineStageFlags::ALL_COMMANDS);
        queue.submit([prepare, copy]);
        let submitted = !hal_queue.remove_wait_semaphore(ready.semaphore);
        ensure!(submitted, "视频帧复制未进入 Vulkan 队列");
        completions.register(queue, (ready, source, gpu_use));
        Ok(())
    }
}

impl ImportedImage {
    fn new(device: Arc<VulkanDevice>, buffer: &Buffer) -> Result<Self> {
        let width_in_bytes = u64::from(buffer.width) * 4;
        ensure!(
            u64::from(buffer.stride) >= width_in_bytes,
            "DMA-BUF 视频行跨度小于画面宽度"
        );
        let fd = buffer.fd.try_clone().context("复制 DMA-BUF 文件描述符")?;
        let allocation_size = unsafe { libc::lseek(fd.as_raw_fd(), 0, libc::SEEK_END) };
        let allocation_size = u64::try_from(allocation_size)
            .map_err(|_| std::io::Error::last_os_error())
            .context("查询 DMA-BUF 分配大小")?;
        let visible_size = u64::from(buffer.offset)
            .checked_add(u64::from(buffer.stride) * u64::from(buffer.height - 1))
            .and_then(|size| size.checked_add(width_in_bytes))
            .context("DMA-BUF 视频范围溢出")?;
        ensure!(allocation_size >= visible_size, "DMA-BUF 小于视频画面范围");

        let plane_layout = [vk::SubresourceLayout {
            offset: u64::from(buffer.offset),
            row_pitch: u64::from(buffer.stride),
            ..Default::default()
        }];
        let mut modifier_info = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
            .drm_format_modifier(Buffer::MODIFIER)
            .plane_layouts(&plane_layout);
        let mut external_info =
            vk::ExternalMemoryImageCreateInfo::default().handle_types(MEMORY_HANDLE);
        let extent = video_texture_extent(buffer);
        let image_info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(if buffer.ten_bit { HDR_FORMAT } else { FORMAT })
            .extent(vk::Extent3D {
                width: extent.width,
                height: extent.height,
                depth: extent.depth_or_array_layers,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(IMAGE_USAGE)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut modifier_info)
            .push_next(&mut external_info);
        let image = unsafe { device.raw.create_image(&image_info, None) }
            .context("创建 DMA-BUF Vulkan 图像")?;
        let mut imported = Self {
            image,
            device,
            memory: vk::DeviceMemory::null(),
        };
        let device = &imported.device;
        let requirements = unsafe { device.raw.get_image_memory_requirements(image) };
        ensure!(
            allocation_size >= requirements.size,
            "DMA-BUF 小于 Vulkan 图像分配要求"
        );
        let mut fd_properties = vk::MemoryFdPropertiesKHR::default();
        unsafe {
            device.external_memory.get_memory_fd_properties(
                MEMORY_HANDLE,
                fd.as_raw_fd(),
                &mut fd_properties,
            )
        }
        .context("查询 DMA-BUF 的 Vulkan 内存类型")?;
        let types = requirements.memory_type_bits & fd_properties.memory_type_bits;
        ensure!(types != 0, "DMA-BUF 与当前 Vulkan 设备的内存类型不匹配");
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let mut import = vk::ImportMemoryFdInfoKHR::default()
            .handle_type(MEMORY_HANDLE)
            .fd(fd.as_raw_fd());
        let alloc_info = vk::MemoryAllocateInfo::default()
            .allocation_size(allocation_size)
            .memory_type_index(types.trailing_zeros())
            .push_next(&mut dedicated)
            .push_next(&mut import);
        imported.memory = unsafe { device.raw.allocate_memory(&alloc_info, None) }
            .context("将 DMA-BUF 导入 Vulkan 内存")?;
        let _ = fd.into_raw_fd();
        unsafe { device.raw.bind_image_memory(image, imported.memory, 0) }
            .context("将 Vulkan 图像绑定到 DMA-BUF 内存")?;
        Ok(imported)
    }
}

impl ReadySemaphore {
    fn new(device: Arc<VulkanDevice>, frame: &Frame) -> Result<Self> {
        let fd = frame
            .ready
            .try_clone()
            .context("复制视频帧同步文件描述符")?;
        let semaphore = unsafe {
            device
                .raw
                .create_semaphore(&vk::SemaphoreCreateInfo::default(), None)
        }
        .context("创建 Vulkan 视频同步信号量")?;
        let ready = Self { device, semaphore };
        let info = vk::ImportSemaphoreFdInfoKHR::default()
            .semaphore(semaphore)
            .handle_type(SYNC_HANDLE)
            .flags(vk::SemaphoreImportFlags::TEMPORARY)
            .fd(fd.as_raw_fd());
        unsafe { ready.device.external_semaphore.import_semaphore_fd(&info) }
            .context("将视频帧同步文件导入 Vulkan 信号量")?;
        let _ = fd.into_raw_fd();
        Ok(ready)
    }
}

impl VulkanDevice {
    unsafe fn record_copy(
        &self,
        command: vk::CommandBuffer,
        source: vk::Image,
        destination: vk::Image,
        width: u32,
        height: u32,
    ) {
        let subresource = vk::ImageSubresourceRange::default()
            .aspect_mask(vk::ImageAspectFlags::COLOR)
            .level_count(1)
            .layer_count(1);
        let acquire = vk::ImageMemoryBarrier::default()
            .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
            .old_layout(vk::ImageLayout::GENERAL)
            .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
            .src_queue_family_index(vk::QUEUE_FAMILY_FOREIGN_EXT)
            .dst_queue_family_index(self.queue_family)
            .image(source)
            .subresource_range(subresource);
        let layers = vk::ImageSubresourceLayers::default()
            .aspect_mask(vk::ImageAspectFlags::COLOR)
            .layer_count(1);
        let copy = vk::ImageCopy::default()
            .src_subresource(layers)
            .dst_subresource(layers)
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            });
        let release = vk::ImageMemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::TRANSFER_READ)
            .old_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
            .new_layout(vk::ImageLayout::GENERAL)
            .src_queue_family_index(self.queue_family)
            .dst_queue_family_index(vk::QUEUE_FAMILY_FOREIGN_EXT)
            .image(source)
            .subresource_range(subresource);
        unsafe {
            self.raw.cmd_pipeline_barrier(
                command,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[acquire],
            );
            self.raw.cmd_copy_image(
                command,
                source,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                destination,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &[copy],
            );
            self.raw.cmd_pipeline_barrier(
                command,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[release],
            );
        }
    }
}
