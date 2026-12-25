use anyhow::{Context as _, Result, ensure};
use glow::HasContext as _;
use std::{
    ffi::{CStr, c_char, c_void},
    num::NonZeroU32,
    os::{
        fd::{AsRawFd, IntoRawFd},
        unix::ffi::OsStrExt,
    },
    path::Path,
    ptr,
};
use video_frame::linux::{Buffer, BufferFormat, ExternalMemory, Frame, Target};
use wgpu::hal::{self, api::Gles, gles::AdapterContext};

use super::{FORMAT, VideoImports, video_texture_extent};

const EGL_NONE: i32 = 0x3038;
const EGL_EXTENSIONS: i32 = 0x3055;
const EGL_HEIGHT: i32 = 0x3056;
const EGL_WIDTH: i32 = 0x3057;
const EGL_SYNC_NATIVE_FENCE_ANDROID: u32 = 0x3144;
const EGL_SYNC_NATIVE_FENCE_FD_ANDROID: i32 = 0x3145;
const EGL_LINUX_DMA_BUF_EXT: u32 = 0x3270;
const EGL_LINUX_DRM_FOURCC_EXT: i32 = 0x3271;
const EGL_DMA_BUF_PLANE0_FD_EXT: i32 = 0x3272;
const EGL_DMA_BUF_PLANE0_OFFSET_EXT: i32 = 0x3273;
const EGL_DMA_BUF_PLANE0_PITCH_EXT: i32 = 0x3274;
const EGL_DRM_RENDER_NODE_FILE_EXT: i32 = 0x3377;
const EGL_DEVICE_UUID_EXT: i32 = 0x335c;
const EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT: i32 = 0x3443;
const EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT: i32 = 0x3444;
const GL_NUM_DEVICE_UUIDS_EXT: u32 = 0x9596;
const GL_DEVICE_UUID_EXT: u32 = 0x9597;
const DEVICE_UUID_SIZE: usize = 16;

type EglDisplay = *mut c_void;
type EglImage = *mut c_void;
type EglSync = *mut c_void;

struct EglInterop {
    create_image: unsafe extern "system" fn(
        EglDisplay,
        *mut c_void,
        u32,
        *mut c_void,
        *const i32,
    ) -> EglImage,
    destroy_image: unsafe extern "system" fn(EglDisplay, EglImage) -> u32,
    create_sync: unsafe extern "system" fn(EglDisplay, u32, *const i32) -> EglSync,
    wait_sync: unsafe extern "system" fn(EglDisplay, EglSync, i32) -> u32,
    destroy_sync: unsafe extern "system" fn(EglDisplay, EglSync) -> u32,
    bind_image: unsafe extern "system" fn(u32, EglImage),
}

pub(super) struct GlesVideo {
    egl: EglInterop,
    target: Target,
    imports: VideoImports<wgpu::TextureView>,
}

impl EglInterop {
    fn probe(context: &AdapterContext) -> Option<(Self, Target)> {
        let egl = context.egl_instance()?;
        let display = *context.raw_display()?;
        let extensions = egl.query_string(Some(display), EGL_EXTENSIONS).ok()?;
        for extension in [
            "EGL_EXT_image_dma_buf_import",
            "EGL_EXT_image_dma_buf_import_modifiers",
            "EGL_ANDROID_native_fence_sync",
            "EGL_KHR_wait_sync",
        ] {
            if !extensions
                .to_bytes()
                .split(|byte| *byte == b' ')
                .any(|current| current == extension.as_bytes())
            {
                return None;
            }
        }

        macro_rules! load {
            ($name:literal) => {{
                let function = egl.get_proc_address($name)?;
                unsafe { std::mem::transmute::<extern "system" fn(), _>(function) }
            }};
        }
        let gl_uuid: unsafe extern "system" fn(u32, u32, *mut u8) =
            load!("glGetUnsignedBytei_vEXT");
        let query_devices: unsafe extern "system" fn(i32, *mut *mut c_void, *mut i32) -> u32 =
            load!("eglQueryDevicesEXT");
        let query_device_uuid: unsafe extern "system" fn(
            *mut c_void,
            i32,
            i32,
            *mut u8,
            *mut i32,
        ) -> u32 = load!("eglQueryDeviceBinaryEXT");
        let query_device_string: unsafe extern "system" fn(*mut c_void, i32) -> *const c_char =
            load!("eglQueryDeviceStringEXT");
        let query_modifiers: unsafe extern "system" fn(
            EglDisplay,
            i32,
            i32,
            *mut u64,
            *mut u32,
            *mut i32,
        ) -> u32 = load!("eglQueryDmaBufModifiersEXT");

        let gl = context.lock();
        if !gl.supported_extensions().contains("GL_OES_EGL_image")
            || !gl.supported_extensions().contains("GL_EXT_memory_object")
            || unsafe { gl.get_parameter_i32(GL_NUM_DEVICE_UUIDS_EXT) } != 1
        {
            return None;
        }
        let mut renderer_uuid = [0_u8; DEVICE_UUID_SIZE];
        unsafe { gl_uuid(GL_DEVICE_UUID_EXT, 0, renderer_uuid.as_mut_ptr()) };
        if unsafe { gl.get_error() } != glow::NO_ERROR || renderer_uuid == [0; DEVICE_UUID_SIZE] {
            return None;
        }
        drop(gl);

        let mut device_count = 0;
        if unsafe { query_devices(0, ptr::null_mut(), &mut device_count) } == 0 || device_count <= 0
        {
            return None;
        }
        let mut egl_devices = vec![ptr::null_mut(); device_count as usize];
        if unsafe { query_devices(device_count, egl_devices.as_mut_ptr(), &mut device_count) } == 0
        {
            return None;
        }
        let mut matching_nodes = egl_devices
            .into_iter()
            .take(device_count as usize)
            .filter(|device| !device.is_null())
            .filter_map(|device| {
                let extensions = unsafe { query_device_string(device, EGL_EXTENSIONS) };
                if extensions.is_null()
                    || !unsafe { CStr::from_ptr(extensions) }
                        .to_bytes()
                        .split(|byte| *byte == b' ')
                        .any(|extension| extension == b"EGL_EXT_device_persistent_id")
                {
                    return None;
                }
                let mut size = 0;
                let mut uuid = [0_u8; DEVICE_UUID_SIZE];
                let queried = unsafe {
                    query_device_uuid(
                        device,
                        EGL_DEVICE_UUID_EXT,
                        DEVICE_UUID_SIZE as i32,
                        uuid.as_mut_ptr(),
                        &mut size,
                    )
                };
                if queried == 0 || size != DEVICE_UUID_SIZE as i32 || uuid != renderer_uuid {
                    return None;
                }
                let path = unsafe { query_device_string(device, EGL_DRM_RENDER_NODE_FILE_EXT) };
                if path.is_null() {
                    return None;
                }
                let path = unsafe { CStr::from_ptr(path) };
                let node = Path::new(std::ffi::OsStr::from_bytes(path.to_bytes()));
                node.exists().then(|| node.to_owned())
            });
        let render_node = matching_nodes.next()?;
        if matching_nodes.next().is_some() {
            return None;
        }

        let display = display.as_ptr();
        let mut count = 0;
        if unsafe {
            query_modifiers(
                display,
                Buffer::FORMAT as i32,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut count,
            )
        } == 0
            || count <= 0
        {
            return None;
        }
        let mut modifiers = vec![0; count as usize];
        let mut external_only = vec![0; count as usize];
        if unsafe {
            query_modifiers(
                display,
                Buffer::FORMAT as i32,
                count,
                modifiers.as_mut_ptr(),
                external_only.as_mut_ptr(),
                &mut count,
            )
        } == 0
        {
            return None;
        }
        if !modifiers
            .iter()
            .zip(external_only)
            .take(count as usize)
            .any(|(modifier, external)| *modifier == Buffer::MODIFIER && external == 0)
        {
            return None;
        }

        Some((
            Self {
                create_image: load!("eglCreateImageKHR"),
                destroy_image: load!("eglDestroyImageKHR"),
                create_sync: load!("eglCreateSyncKHR"),
                wait_sync: load!("eglWaitSyncKHR"),
                destroy_sync: load!("eglDestroySyncKHR"),
                bind_image: load!("glEGLImageTargetTexture2DOES"),
            },
            Target {
                render_node,
                device_uuid: renderer_uuid,
                vendor_id: 0,
                hdr: false,
                direct_yuv: false,
                ten_bit_yuv: false,
                opaque_fd: false,
                rgba16f: false,
                export_sync_fd: false,
            },
        ))
    }

    fn import(&self, context: &AdapterContext, buffer: &Buffer) -> Result<glow::NativeTexture> {
        let ExternalMemory::DmaBuf {
            modifier,
            stride,
            offset,
        } = buffer.memory
        else {
            anyhow::bail!("EGL 仅支持 DMA-BUF 视频缓冲区");
        };
        ensure!(
            buffer.format == BufferFormat::Rgba8Unorm,
            "EGL 仅支持 8-bit RGBA 视频缓冲区"
        );
        let display = context
            .raw_display()
            .context("EGL display 已失效")?
            .as_ptr();
        let offset = i32::try_from(offset).context("DMA-BUF 视频偏移超出 EGL 范围")?;
        let stride_i32 = i32::try_from(stride).context("DMA-BUF 视频行跨度超出 EGL 范围")?;
        ensure!(
            stride / 4 >= buffer.width,
            "DMA-BUF 视频行跨度小于画面宽度"
        );
        let attributes = [
            EGL_WIDTH,
            buffer.width as i32,
            EGL_HEIGHT,
            buffer.height as i32,
            EGL_LINUX_DRM_FOURCC_EXT,
            Buffer::FORMAT as i32,
            EGL_DMA_BUF_PLANE0_FD_EXT,
            buffer.fd.as_raw_fd(),
            EGL_DMA_BUF_PLANE0_OFFSET_EXT,
            offset,
            EGL_DMA_BUF_PLANE0_PITCH_EXT,
            stride_i32,
            EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT,
            modifier as i32,
            EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT,
            (modifier >> 32) as i32,
            EGL_NONE,
        ];
        let gl = context.lock();
        let texture = unsafe { gl.create_texture() }
            .map_err(|error| anyhow::anyhow!("创建 EGL 共享视频纹理: {error}"))?;
        let image = unsafe {
            (self.create_image)(
                display,
                ptr::null_mut(),
                EGL_LINUX_DMA_BUF_EXT,
                ptr::null_mut(),
                attributes.as_ptr(),
            )
        };
        if image.is_null() {
            unsafe { gl.delete_texture(texture) };
            let error = context.egl_instance().and_then(|egl| egl.get_error());
            anyhow::bail!("EGL 导入 DMA-BUF 视频缓冲区失败: {error:?}");
        }
        let previous = unsafe { gl.get_parameter_i32(glow::TEXTURE_BINDING_2D) };
        unsafe {
            gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            (self.bind_image)(glow::TEXTURE_2D, image);
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MIN_FILTER,
                glow::NEAREST as i32,
            );
            gl.bind_texture(
                glow::TEXTURE_2D,
                NonZeroU32::new(previous as u32).map(glow::NativeTexture),
            );
            (self.destroy_image)(display, image);
        }
        let error = unsafe { gl.get_error() };
        if error != glow::NO_ERROR {
            unsafe { gl.delete_texture(texture) };
            anyhow::bail!("绑定 EGL 共享视频纹理失败: GL {error:#x}");
        }
        Ok(texture)
    }

    fn wait_for_frame(&self, context: &AdapterContext, frame: &Frame) -> Result<()> {
        let Some(fd) = frame.clone_pending_ready() else {
            return Ok(());
        };
        let fd = fd.context("复制 EGL 视频帧同步文件")?;
        let display = context
            .raw_display()
            .context("EGL display 已失效")?
            .as_ptr();
        let _guard = context.lock();
        let attributes = [EGL_SYNC_NATIVE_FENCE_FD_ANDROID, fd.into_raw_fd(), EGL_NONE];
        let sync = unsafe {
            (self.create_sync)(display, EGL_SYNC_NATIVE_FENCE_ANDROID, attributes.as_ptr())
        };
        if sync.is_null() {
            let error = context.egl_instance().and_then(|egl| egl.get_error());
            anyhow::bail!("EGL 导入视频帧同步文件失败: {error:?}");
        }
        let waited = unsafe { (self.wait_sync)(display, sync, 0) };
        let error = if waited == 0 {
            context.egl_instance().and_then(|egl| egl.get_error())
        } else {
            None
        };
        unsafe { (self.destroy_sync)(display, sync) };
        ensure!(waited != 0, "等待 EGL 视频帧同步文件失败: {error:?}");
        Ok(())
    }
}

impl GlesVideo {
    pub(super) fn new(device: &wgpu::Device) -> Option<Self> {
        let hal_device = unsafe { device.as_hal::<Gles>() }?;
        let (egl, target) = EglInterop::probe(hal_device.context())?;
        Some(Self {
            egl,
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

    pub(super) fn import_frame(
        &mut self,
        device: &wgpu::Device,
        frame: &Frame,
    ) -> Result<wgpu::TextureView> {
        let extent = video_texture_extent(&frame.buffer);
        let view = self.imports.get_or_insert(&frame.buffer, |buffer| {
            let hal_device = unsafe { device.as_hal::<Gles>() }.context("视频设备不是 EGL 设备")?;
            let texture = self.egl.import(hal_device.context(), buffer)?;
            let hal_texture = unsafe {
                hal_device.texture_from_raw(
                    texture.0,
                    &hal::TextureDescriptor {
                        label: Some("DMA-BUF video frame"),
                        size: extent,
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format: FORMAT,
                        usage: wgpu::TextureUses::RESOURCE,
                        memory_flags: hal::MemoryFlags::empty(),
                        view_formats: Vec::new(),
                        texture_binding_view_dimension: Some(wgpu::TextureViewDimension::D2),
                    },
                    None,
                )
            };
            drop(hal_device);
            let texture = unsafe {
                device.create_texture_from_hal::<Gles>(
                    hal_texture,
                    &wgpu::TextureDescriptor {
                        label: Some("DMA-BUF video frame"),
                        size: extent,
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format: FORMAT,
                        usage: wgpu::TextureUsages::TEXTURE_BINDING,
                        view_formats: &[],
                        texture_binding_view_dimension: Some(wgpu::TextureViewDimension::D2),
                    },
                    wgpu::TextureUses::RESOURCE,
                    true,
                )
            };
            Ok(texture.create_view(&wgpu::TextureViewDescriptor::default()))
        })?;
        let hal_device = unsafe { device.as_hal::<Gles>() }.context("视频设备不是 EGL 设备")?;
        self.egl.wait_for_frame(hal_device.context(), frame)?;
        frame.mark_ready_consumed();
        Ok(view)
    }
}
