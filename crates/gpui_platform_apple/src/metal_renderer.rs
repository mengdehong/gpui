use crate::metal_atlas::MetalAtlas;
use anyhow::{Context as _, Result};
use block2::RcBlock;
use gpui::{
    AtlasTextureId, Bounds, ContentMask, DevicePixels, PaintSurface, PaintedPath, PrimitiveBatch,
    ScaledPixels, Scene, Size, quad_depth, quad_depth_scale, size,
};
#[cfg(any(test, feature = "headless-renderer"))]
use image::RgbaImage;
use objc2::{Message, rc::Retained, runtime::ProtocolObject};
use objc2_core_foundation::{CFRetained, CGSize};
use objc2_core_graphics::{CGColorSpace, kCGColorSpaceDisplayP3};
use objc2_core_video::{
    CVMetalTexture, CVMetalTextureCache, CVMetalTextureGetTexture, CVPixelBufferGetHeight,
    CVPixelBufferGetHeightOfPlane, CVPixelBufferGetPixelFormatType, CVPixelBufferGetWidth,
    CVPixelBufferGetWidthOfPlane, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange, kCVReturnSuccess,
};
#[cfg(target_os = "macos")]
use objc2_core_video::{
    CVPixelBuffer, kCVPixelFormatType_32BGRA, kCVPixelFormatType_ARGB2101010LEPacked,
};
use objc2_foundation::{NSRange, NSString};
#[cfg(any(test, feature = "headless-renderer"))]
use objc2_metal::MTLBlitCommandEncoder;
#[cfg(any(test, feature = "bench-support"))]
use objc2_metal::MTLCommandBufferStatus;
use objc2_metal::{
    MTLBlendFactor, MTLBlendOperation, MTLBuffer, MTLClearColor, MTLCommandBuffer,
    MTLCommandEncoder, MTLCommandQueue, MTLCompareFunction, MTLCreateSystemDefaultDevice,
    MTLDataType, MTLDepthStencilDescriptor, MTLDepthStencilState, MTLDevice, MTLDrawable,
    MTLFunctionConstantValues, MTLGPUFamily, MTLLibrary, MTLLoadAction, MTLPixelFormat,
    MTLPrimitiveType, MTLRenderCommandEncoder, MTLRenderPassDescriptor,
    MTLRenderPipelineDescriptor, MTLRenderPipelineState, MTLResourceOptions, MTLStorageMode,
    MTLStoreAction, MTLTexture, MTLTextureDescriptor, MTLTextureUsage, MTLViewport,
};
#[cfg(target_os = "macos")]
use objc2_metal::{MTLCopyAllDevices, MTLTextureType};
#[cfg(any(target_os = "macos", test, feature = "headless-renderer"))]
use objc2_metal::{MTLOrigin, MTLRegion, MTLSize};
use objc2_quartz_core::{CAMetalDrawable, CAMetalLayer};
use parking_lot::Mutex;
#[cfg(target_os = "macos")]
use video_frame::macos::{HDR_LUT_EDGE, HdrToSdr, Planes, Primaries, Transfer, Yuv};

#[cfg(feature = "bench-support")]
use std::collections::VecDeque;
use std::{cell::Cell, mem, mem::MaybeUninit, ops::Range, ptr, rc::Rc, slice, sync::Arc};

#[cfg(not(feature = "runtime_shaders"))]
const SHADERS_METALLIB: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/shaders.metallib"));
#[cfg(feature = "runtime_shaders")]
const SHADERS_SOURCE_FILE: &str = include_str!(concat!(env!("OUT_DIR"), "/stitched_shaders.metal"));
/// Metal requires the offset a buffer is bound at to be 256-byte aligned.
const INSTANCE_BUFFER_ALIGNMENT: usize = 256;
const MAX_INSTANCE_BUFFER_SIZE: usize = 256 * 1024 * 1024;

pub type Context = Arc<Mutex<InstanceBufferPool>>;
pub type Renderer = MetalRenderer;

pub fn new_renderer(
    context: self::Context,
    transparent: bool,
    use_display_p3: bool,
) -> Result<Renderer> {
    MetalRenderer::new(context, transparent, use_display_p3)
}

pub struct InstanceBufferPool {
    buffer_size: usize,
    buffers: Vec<InstanceBuffer>,
}

impl Default for InstanceBufferPool {
    fn default() -> Self {
        Self {
            buffer_size: 2 * 1024 * 1024,
            buffers: Vec::new(),
        }
    }
}

struct InstanceBuffer {
    metal_buffer: Retained<ProtocolObject<dyn MTLBuffer>>,
    size: usize,
}

// SAFETY: Each buffer has one CPU writer and returns to the mutex-protected pool only after GPU completion.
unsafe impl Send for InstanceBuffer {}

impl InstanceBufferPool {
    pub(crate) fn reset(&mut self, buffer_size: usize) {
        self.buffer_size = buffer_size;
        self.buffers.clear();
    }

    fn acquire(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        unified_memory: bool,
    ) -> Result<InstanceBuffer> {
        if let Some(buffer) = self.buffers.pop() {
            return Ok(buffer);
        }
        let options = if unified_memory {
            MTLResourceOptions::StorageModeShared
                // Buffers are write only which can benefit from the combined cache
                // https://developer.apple.com/documentation/metal/mtlresourceoptions/cpucachemodewritecombined
                | MTLResourceOptions::CPUCacheModeWriteCombined
        } else {
            MTLResourceOptions::StorageModeManaged
        };
        let buffer = device
            .newBufferWithLength_options(self.buffer_size, options)
            .with_context(|| format!("allocating {}-byte instance buffer", self.buffer_size))?;
        Ok(InstanceBuffer {
            metal_buffer: buffer,
            size: self.buffer_size,
        })
    }

    fn release(&mut self, buffer: InstanceBuffer) {
        if buffer.size == self.buffer_size {
            self.buffers.push(buffer)
        }
    }
}

#[cfg(target_os = "macos")]
pub fn has_hdr_video(scene: &Scene) -> bool {
    scene.surfaces.iter().any(|surface| {
        surface.video_frame.as_ref().is_some_and(|frame| {
            frame.sdr_to_hdr()
                || frame.packed_pq()
                || frame
                    .yuv()
                    .is_some_and(|yuv| yuv.color.transfer == Transfer::Pq)
        })
    })
}

struct BackgroundLayer {
    identity: Rc<()>,
    texture: Retained<ProtocolObject<dyn MTLTexture>>,
    opaque: bool,
}

struct VideoGeometry {
    identity: Rc<()>,
    bindings: InstanceBindings,
    batches: Vec<PrimitiveBatch>,
    buffer: Arc<Mutex<InstanceBuffer>>,
}

enum FrameBuffer {
    Owned(InstanceBuffer),
    Shared(Arc<Mutex<InstanceBuffer>>),
}

impl FrameBuffer {
    fn release(self, pool: &Mutex<InstanceBufferPool>) {
        let buffer = match self {
            Self::Owned(buffer) => buffer,
            Self::Shared(buffer) => {
                let Some(buffer) = Arc::into_inner(buffer) else {
                    return;
                };
                buffer.into_inner()
            }
        };
        pool.lock().release(buffer);
    }
}

pub struct MetalRenderer {
    background: Option<BackgroundLayer>,
    video_geometry: Option<VideoGeometry>,
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    layer: Option<Retained<CAMetalLayer>>,
    is_apple_gpu: bool,
    is_unified_memory: bool,
    presents_with_transaction: bool,
    /// For headless rendering, tracks whether output should be opaque
    opaque: bool,
    /// Whether the last scene drawn to the layer let native views show through it.
    shows_native_views: bool,
    command_queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    pipelines: MetalPipelines,
    #[cfg(target_os = "macos")]
    library: Retained<ProtocolObject<dyn MTLLibrary>>,
    #[cfg(target_os = "macos")]
    edr: std::cell::OnceCell<Option<EdrOutput>>,
    #[cfg(target_os = "macos")]
    hdr_lut: Option<(HdrToSdr, Retained<ProtocolObject<dyn MTLTexture>>)>,
    depth_texture: Option<Retained<ProtocolObject<dyn MTLTexture>>>,
    instance_buffer_pool: Arc<Mutex<InstanceBufferPool>>,
    sprite_atlas: Arc<MetalAtlas>,
    core_video_texture_cache: Option<CFRetained<CVMetalTextureCache>>,
    surface_sizes: Vec<[usize; 2]>,
    /// Offscreen render target reused across `render_scene` calls when
    /// rendering headlessly without reading pixels back.
    #[cfg(any(test, feature = "headless-renderer"))]
    headless_render_target: Option<Retained<ProtocolObject<dyn MTLTexture>>>,
}

impl MetalRenderer {
    /// Creates a new MetalRenderer with a CAMetalLayer for window-based rendering.
    pub fn new(
        instance_buffer_pool: Arc<Mutex<InstanceBufferPool>>,
        transparent: bool,
        use_display_p3: bool,
    ) -> Result<Self> {
        Ok(PreparedRenderer::new()?.create_renderer(
            instance_buffer_pool,
            transparent,
            use_display_p3,
        ))
    }

    /// Creates a renderer for a CAMetalLayer owned by a platform view, such as
    /// the backing layer UIKit creates for a view whose `layerClass` is
    /// `CAMetalLayer`. The renderer retains the layer.
    pub fn from_layer(
        instance_buffer_pool: Arc<Mutex<InstanceBufferPool>>,
        layer: &CAMetalLayer,
        transparent: bool,
    ) -> Result<Self> {
        let prepared = PreparedRenderer::new()?;
        let layer = layer.retain();
        Self::configure_layer(&layer, &prepared.device, transparent, false);
        Ok(prepared.finish(Some(layer), !transparent, instance_buffer_pool))
    }

    fn configure_layer(
        layer: &CAMetalLayer,
        device: &ProtocolObject<dyn MTLDevice>,
        transparent: bool,
        use_display_p3: bool,
    ) {
        layer.setDevice(Some(device));
        layer.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
        if use_display_p3 {
            // SAFETY: The constant is extern, from Core Graphics
            let display_p3_name = unsafe { kCGColorSpaceDisplayP3 };
            if let Some(display_p3_color_space) = CGColorSpace::with_name(Some(display_p3_name)) {
                layer.setColorspace(Some(&display_p3_color_space));
            } else {
                log::error!("unable to create the Display P3 color space");
            }
        }
        // Support direct-to-display rendering if the window is not transparent
        // https://developer.apple.com/documentation/metal/managing-your-game-window-for-metal-in-macos
        layer.setOpaque(!transparent);
        layer.setMaximumDrawableCount(3);
        layer.setNeedsDisplayOnBoundsChange(true);
        // UIKit sizes a view's backing layer itself; only AppKit-hosted
        // layers need to track their superlayer's bounds.
        #[cfg(target_os = "macos")]
        layer.setAutoresizingMask(
            objc2_quartz_core::CAAutoresizingMask::LayerWidthSizable
                | objc2_quartz_core::CAAutoresizingMask::LayerHeightSizable,
        );
    }

    /// Creates a new headless MetalRenderer for offscreen rendering without a window.
    ///
    /// This renderer can render scenes to images without requiring a CAMetalLayer,
    /// window, or AppKit. Use `render_scene_to_image()` to render scenes.
    #[cfg(any(test, feature = "headless-renderer"))]
    pub fn new_headless(instance_buffer_pool: Arc<Mutex<InstanceBufferPool>>) -> Result<Self> {
        Ok(PreparedRenderer::new()?.finish(None, true, instance_buffer_pool))
    }

    #[cfg(target_os = "macos")]
    fn create_device() -> Result<Retained<ProtocolObject<dyn MTLDevice>>> {
        // Prefer low‐power integrated GPUs on Intel Mac. On Apple
        // Silicon, there is only ever one GPU, so this is equivalent to
        // `metal::Device::system_default()`.
        if let Some(device) = MTLCopyAllDevices()
            .iter()
            .min_by_key(|device| (device.isRemovable(), !device.isLowPower()))
        {
            Ok(device)
        } else {
            // For some reason `all()` can return an empty list, see https://github.com/zed-industries/zed/issues/37689
            // In that case, we fall back to the system default device.
            log::error!(
                "Unable to enumerate Metal devices; attempting to use system default device"
            );
            Self::system_default_device()
        }
    }

    #[cfg(target_os = "ios")]
    fn create_device() -> Result<Retained<ProtocolObject<dyn MTLDevice>>> {
        Self::system_default_device()
    }

    fn system_default_device() -> Result<Retained<ProtocolObject<dyn MTLDevice>>> {
        MTLCreateSystemDefaultDevice().context("accessing a compatible Metal device")
    }
}

struct MetalPipelines {
    background_pipeline_state: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    path_tiles_pipeline_state: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    shadows_pipeline_state: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    quads_pipeline_state: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    opaque_quads_pipeline_state: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    underlines_pipeline_state: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    monochrome_sprites_pipeline_state: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    polychrome_sprites_pipeline_state: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    surfaces_pipeline_state: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    #[cfg(target_os = "macos")]
    bgra_surfaces_pipeline_state: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    #[cfg(target_os = "macos")]
    yuv_pipeline_states: [Retained<ProtocolObject<dyn MTLRenderPipelineState>>; 2],
    native_views_pipeline_state: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    depth_write_state: Retained<ProtocolObject<dyn MTLDepthStencilState>>,
    depth_test_state: Retained<ProtocolObject<dyn MTLDepthStencilState>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
enum OutputSpace {
    Sdr = 0,
    #[cfg(target_os = "macos")]
    LinearP3FromSrgb = 1,
    #[cfg(target_os = "macos")]
    LinearP3 = 2,
}

impl MetalPipelines {
    fn new(
        device: &ProtocolObject<dyn MTLDevice>,
        library: &ProtocolObject<dyn MTLLibrary>,
        output: OutputSpace,
    ) -> Result<Self> {
        let constants = MTLFunctionConstantValues::new();
        // SAFETY: Metal copies the repr(u32) value into the uint constant at index zero.
        unsafe {
            constants.setConstantValue_type_atIndex(
                ptr::NonNull::from_ref(&output).cast(),
                MTLDataType::UInt,
                0,
            );
        }
        let pixel_format = if output == OutputSpace::Sdr {
            MTLPixelFormat::BGRA8Unorm
        } else {
            MTLPixelFormat::RGBA16Float
        };
        let pipeline = |label, vertex, fragment, blending| {
            build_pipeline_state(
                device,
                library,
                label,
                vertex,
                fragment,
                (pixel_format, &constants),
                blending,
            )
        };
        let background_pipeline_state = pipeline(
            "background",
            "background_vertex",
            "background_fragment",
            false,
        )?;
        let path_tiles_pipeline_state =
            pipeline("path_tiles", "path_tile_vertex", "path_tile_fragment", true)?;
        let shadows_pipeline_state = pipeline("shadows", "shadow_vertex", "shadow_fragment", true)?;
        let quads_pipeline_state = pipeline("quads", "quad_vertex", "quad_fragment", true)?;
        let opaque_quads_pipeline_state = pipeline(
            "opaque_quads",
            "opaque_quad_vertex",
            "opaque_quad_fragment",
            false,
        )?;
        let underlines_pipeline_state =
            pipeline("underlines", "underline_vertex", "underline_fragment", true)?;
        let monochrome_sprites_pipeline_state = pipeline(
            "monochrome_sprites",
            "monochrome_sprite_vertex",
            "monochrome_sprite_fragment",
            true,
        )?;
        let polychrome_sprites_pipeline_state = pipeline(
            "polychrome_sprites",
            "polychrome_sprite_vertex",
            "polychrome_sprite_fragment",
            true,
        )?;
        let surfaces_pipeline_state =
            pipeline("surfaces", "surface_vertex", "surface_fragment", true)?;
        #[cfg(target_os = "macos")]
        let bgra_surfaces_pipeline_state = pipeline(
            "bgra_surfaces",
            "surface_vertex",
            "bgra_surface_fragment",
            true,
        )?;
        #[cfg(target_os = "macos")]
        let yuv_pipeline_states = [
            pipeline("YUV SDR", "surface_vertex", "video_yuv_fragment", false)?,
            pipeline(
                "YUV HDR",
                "surface_vertex",
                if output == OutputSpace::Sdr {
                    "video_pq_fragment"
                } else {
                    "video_edr_fragment"
                },
                false,
            )?,
        ];
        // Blending is off so that the transparent output replaces what was drawn beneath it.
        let native_views_pipeline_state = pipeline(
            "native_views",
            "native_view_vertex",
            "native_view_fragment",
            false,
        )?;

        let depth_write_state = build_depth_stencil_state(device, true)?;
        let depth_test_state = build_depth_stencil_state(device, false)?;

        Ok(Self {
            path_tiles_pipeline_state,
            shadows_pipeline_state,
            quads_pipeline_state,
            background_pipeline_state,
            opaque_quads_pipeline_state,
            underlines_pipeline_state,
            monochrome_sprites_pipeline_state,
            polychrome_sprites_pipeline_state,
            surfaces_pipeline_state,
            #[cfg(target_os = "macos")]
            bgra_surfaces_pipeline_state,
            #[cfg(target_os = "macos")]
            yuv_pipeline_states,
            native_views_pipeline_state,
            depth_write_state,
            depth_test_state,
        })
    }
}

#[cfg(target_os = "macos")]
struct EdrOutput {
    pipelines: MetalPipelines,
    color_space: CFRetained<CGColorSpace>,
    original_space: Option<Retained<CGColorSpace>>,
    headroom: f32,
    rendering: bool,
}

#[cfg(target_os = "macos")]
impl EdrOutput {
    fn new(
        layer: &CAMetalLayer,
        device: &ProtocolObject<dyn MTLDevice>,
        library: &ProtocolObject<dyn MTLLibrary>,
    ) -> Result<Self> {
        // SAFETY: Core Graphics owns both static color space names.
        let (linear_p3, p3) = unsafe {
            (
                objc2_core_graphics::kCGColorSpaceExtendedLinearDisplayP3,
                kCGColorSpaceDisplayP3,
            )
        };
        let color_space = CGColorSpace::with_name(Some(linear_p3))
            .context("creating extended linear Display P3 color space")?;
        let original_space = layer.colorspace();
        let original_name = original_space
            .as_deref()
            .and_then(|space| CGColorSpace::name(Some(space)));
        let output = if original_name.as_deref() == Some(p3) {
            OutputSpace::LinearP3
        } else {
            OutputSpace::LinearP3FromSrgb
        };
        Ok(Self {
            pipelines: MetalPipelines::new(device, library, output)?,
            color_space,
            original_space,
            headroom: 1.,
            rendering: false,
        })
    }
}

pub struct PreparedRenderer {
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    command_queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    is_apple_gpu: bool,
    is_unified_memory: bool,
    pipelines: MetalPipelines,
    #[cfg(target_os = "macos")]
    library: Retained<ProtocolObject<dyn MTLLibrary>>,
}

impl PreparedRenderer {
    pub fn new() -> Result<Self> {
        let device = MetalRenderer::create_device()?;
        #[cfg(feature = "runtime_shaders")]
        let library = device
            .newLibraryWithSource_options_error(
                &NSString::from_str(SHADERS_SOURCE_FILE),
                Some(&objc2_metal::MTLCompileOptions::new()),
            )
            .context("building Metal library")?;
        #[cfg(not(feature = "runtime_shaders"))]
        let library = device
            .newLibraryWithData_error(&dispatch2::DispatchData::from_static_bytes(
                SHADERS_METALLIB,
            ))
            .context("loading Metal library")?;

        // Shared memory can be used only if CPU and GPU share the same memory space.
        // https://developer.apple.com/documentation/metal/setting-resource-storage-modes
        // iOS does not support managed resources. Its simulator may report a
        // non-unified host GPU even though resources must still use shared storage.
        let is_unified_memory = cfg!(target_os = "ios") || device.hasUnifiedMemory();
        // Only Apple GPUs can create shared-storage textures on macOS.
        // https://developer.apple.com/documentation/metal/mtlgpufamily
        let is_apple_gpu = device.supportsFamily(MTLGPUFamily::Apple1);

        let pipelines = MetalPipelines::new(&device, &library, OutputSpace::Sdr)?;
        let command_queue = device.newCommandQueue().context("creating command queue")?;
        Ok(Self {
            device,
            command_queue,
            is_apple_gpu,
            is_unified_memory,
            #[cfg(target_os = "macos")]
            library,
            pipelines,
        })
    }

    pub fn create_renderer(
        self,
        context: Context,
        transparent: bool,
        use_display_p3: bool,
    ) -> MetalRenderer {
        let layer = CAMetalLayer::new();
        MetalRenderer::configure_layer(&layer, &self.device, transparent, use_display_p3);
        self.finish(Some(layer), !transparent, context)
    }

    fn finish(
        self,
        layer: Option<Retained<CAMetalLayer>>,
        opaque: bool,
        instance_buffer_pool: Context,
    ) -> MetalRenderer {
        let supports_shared_storage = cfg!(target_os = "ios") || self.is_apple_gpu;
        #[expect(
            clippy::arc_with_non_send_sync,
            reason = "PlatformWindow::sprite_atlas requires Arc, not Send or Sync"
        )]
        let sprite_atlas = Arc::new(MetalAtlas::new(
            self.device.clone(),
            supports_shared_storage,
        ));
        MetalRenderer {
            background: None,
            video_geometry: None,
            device: self.device,
            layer,
            presents_with_transaction: false,
            is_apple_gpu: self.is_apple_gpu,
            is_unified_memory: self.is_unified_memory,
            opaque,
            shows_native_views: false,
            command_queue: self.command_queue,
            pipelines: self.pipelines,
            #[cfg(target_os = "macos")]
            library: self.library,
            #[cfg(target_os = "macos")]
            edr: Default::default(),
            #[cfg(target_os = "macos")]
            hdr_lut: None,
            depth_texture: None,
            instance_buffer_pool,
            sprite_atlas,
            core_video_texture_cache: None,
            surface_sizes: Vec::new(),
            #[cfg(any(test, feature = "headless-renderer"))]
            headless_render_target: None,
        }
    }
}

impl MetalRenderer {
    pub fn layer(&self) -> Option<&CAMetalLayer> {
        self.layer.as_deref()
    }

    pub fn layer_ptr(&self) -> *mut CAMetalLayer {
        self.layer
            .as_ref()
            .map(|layer| Retained::as_ptr(layer).cast_mut())
            .unwrap_or(ptr::null_mut())
    }

    pub fn sprite_atlas(&self) -> &Arc<MetalAtlas> {
        &self.sprite_atlas
    }

    pub fn presents_with_transaction(&self) -> bool {
        self.presents_with_transaction
    }

    pub fn set_presents_with_transaction(&mut self, presents_with_transaction: bool) {
        self.presents_with_transaction = presents_with_transaction;
        if let Some(layer) = &self.layer {
            layer.setPresentsWithTransaction(presents_with_transaction);
        }
    }

    pub fn update_drawable_size(&mut self, size: Size<DevicePixels>) {
        if let Some(layer) = &self.layer {
            layer.setDrawableSize(CGSize::new(size.width.0 as f64, size.height.0 as f64));
        }
    }

    pub fn update_transparency(&mut self, transparent: bool) {
        self.opaque = !transparent;
        if let Some(layer) = &self.layer {
            layer.setOpaque(self.opaque && !self.shows_native_views);
        }
    }

    pub fn destroy(&self) {
        // nothing to do
    }

    #[cfg(target_os = "macos")]
    fn edr_target(&self) -> Option<&EdrOutput> {
        self.edr
            .get()
            .and_then(Option::as_ref)
            .filter(|edr| edr.rendering)
    }

    fn pipelines(&self) -> &MetalPipelines {
        #[cfg(target_os = "macos")]
        if let Some(edr) = self.edr_target() {
            return &edr.pipelines;
        }
        &self.pipelines
    }

    #[cfg(target_os = "macos")]
    fn prepare_output(&mut self, layer: &CAMetalLayer, headroom: Option<f32>) {
        let wants_edr = headroom.is_some();
        if wants_edr {
            self.edr.get_or_init(|| {
                EdrOutput::new(layer, &self.device, &self.library)
                    .inspect_err(|error| log::warn!("EDR unavailable, using SDR: {error:#}"))
                    .ok()
            });
        }
        let Some(edr) = self.edr.get_mut().and_then(Option::as_mut) else {
            return;
        };
        edr.headroom = headroom
            .filter(|v| v.is_finite())
            .unwrap_or(1.)
            .clamp(1., 10_000. / 203.);
        if wants_edr == layer.wantsExtendedDynamicRangeContent() {
            return;
        }
        if wants_edr {
            layer.setPixelFormat(MTLPixelFormat::RGBA16Float);
            layer.setColorspace(Some(&edr.color_space));
            layer.setWantsExtendedDynamicRangeContent(true);
        } else {
            layer.setWantsExtendedDynamicRangeContent(false);
            layer.setColorspace(edr.original_space.as_deref());
            layer.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
        }
    }

    pub fn draw(&mut self, scene: &Scene) {
        self.draw_layer(scene, None);
    }

    #[cfg(target_os = "macos")]
    /// Draws EDR video using the current display headroom. Pass None for an SDR
    /// display, and Some(1.0) while an EDR display is still gaining headroom.
    pub fn draw_with_edr(&mut self, scene: &Scene, headroom: Option<f32>) {
        self.draw_layer(scene, headroom.filter(|_| has_hdr_video(scene)));
    }

    fn draw_layer(&mut self, scene: &Scene, _headroom: Option<f32>) {
        let layer = match &self.layer {
            Some(l) => l.clone(),
            None => {
                log::error!(
                    "draw() called on headless renderer - use render_scene_to_image() instead"
                );
                return;
            }
        };
        // Native views sit beneath the layer, so it can only be opaque, and
        // eligible for direct-to-display presentation, while none are showing.
        let shows_native_views = !scene.native_views.is_empty();
        if shows_native_views != self.shows_native_views {
            self.shows_native_views = shows_native_views;
            layer.setOpaque(self.opaque && !shows_native_views);
        }
        #[cfg(target_os = "macos")]
        self.prepare_output(&layer, _headroom);
        let Some(drawable) = layer.nextDrawable() else {
            log::error!(
                "failed to retrieve next drawable, drawable size: {:?}",
                layer.drawableSize()
            );
            return;
        };
        // The drawable was sized when the layer handed it out, which can be
        // before a resize the layer has since taken.
        let texture = drawable.texture();
        let viewport_size: Size<DevicePixels> = size(
            (texture.width() as i32).into(),
            (texture.height() as i32).into(),
        );

        let command_buffer = match self.render_frame(scene, &texture, viewport_size) {
            Ok(command_buffer) => command_buffer,
            Err(error) => {
                log::error!("failed to render: {error:#}");
                return;
            }
        };

        if self.presents_with_transaction {
            command_buffer.commit();
            command_buffer.waitUntilScheduled();
            drawable.present();
        } else {
            command_buffer.presentDrawable(ProtocolObject::from_ref(&*drawable));
            command_buffer.commit();
        }
    }

    fn render_frame(
        &mut self,
        scene: &Scene,
        texture: &ProtocolObject<dyn MTLTexture>,
        viewport_size: Size<DevicePixels>,
    ) -> Result<Retained<ProtocolObject<dyn MTLCommandBuffer>>> {
        #[cfg(target_os = "macos")]
        if let Some(edr) = self.edr.get_mut().and_then(Option::as_mut) {
            edr.rendering = texture.pixelFormat() == MTLPixelFormat::RGBA16Float;
        }
        if scene.surfaces.is_empty() {
            self.core_video_texture_cache = None;
            self.surface_sizes.clear();
        } else if self.core_video_texture_cache.is_none() {
            let mut cache = ptr::null_mut();
            let status = unsafe {
                CVMetalTextureCache::create(
                    None,
                    None,
                    &self.device,
                    None,
                    ptr::NonNull::from(&mut cache),
                )
            };
            anyhow::ensure!(
                status == kCVReturnSuccess,
                "creating CoreVideo Metal texture cache: status {status}"
            );
            let cache =
                ptr::NonNull::new(cache).context("retrieving CoreVideo Metal texture cache")?;
            self.core_video_texture_cache = Some(unsafe { CFRetained::from_raw(cache) });
        }
        if let Some(cache) = &self.core_video_texture_cache {
            let sizes = scene.surfaces.iter().map(|surface| {
                [
                    CVPixelBufferGetWidth(&surface.image_buffer),
                    CVPixelBufferGetHeight(&surface.image_buffer),
                ]
            });
            if !self.surface_sizes.iter().copied().eq(sizes.clone()) {
                if !self.surface_sizes.is_empty() {
                    cache.flush(0);
                }
                self.surface_sizes.clear();
                self.surface_sizes.extend(sizes);
            }
        }
        let Some((identity, base, foreground)) = scene.raster_layers(viewport_size) else {
            self.background = None;
            return self.encode_scene(scene, texture, viewport_size);
        };
        if !self.background.as_ref().is_some_and(|layer| {
            Rc::ptr_eq(identity, &layer.identity)
                && layer.opaque == self.opaque
                && layer.texture.width() == texture.width()
                && layer.texture.height() == texture.height()
                && layer.texture.pixelFormat() == texture.pixelFormat()
        }) {
            self.background = None;
            let descriptor = Self::matching_descriptor(texture);
            descriptor.setPixelFormat(texture.pixelFormat());
            descriptor.setUsage(MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead);
            descriptor.setStorageMode(MTLStorageMode::Private);
            let Some(snapshot) = self.device.newTextureWithDescriptor(&descriptor) else {
                return self.encode_scene(scene, texture, viewport_size);
            };
            self.encode_scene(base, &snapshot, viewport_size)?.commit();
            self.background = Some(BackgroundLayer {
                identity: identity.clone(),
                texture: snapshot,
                opaque: self.opaque,
            });
        }
        self.encode_scene(foreground, texture, viewport_size)
    }

    fn encode_scene(
        &mut self,
        scene: &Scene,
        texture: &ProtocolObject<dyn MTLTexture>,
        viewport_size: Size<DevicePixels>,
    ) -> Result<Retained<ProtocolObject<dyn MTLCommandBuffer>>> {
        let identity = scene.video_geometry();
        let mut geometry = self.video_geometry.take();
        if let Some(old) =
            geometry.take_if(|old| identity.is_none_or(|id| !Rc::ptr_eq(id, &old.identity)))
        {
            FrameBuffer::Shared(old.buffer).release(&self.instance_buffer_pool);
        }
        let mut surface_textures = Vec::new();
        let (command_buffer, buffer) = if let Some(geometry) = geometry {
            let command = self.draw_primitives_to_texture(
                scene,
                &geometry.bindings,
                geometry.batches.iter().cloned(),
                texture,
                viewport_size,
                &mut surface_textures,
            )?;
            let buffer = FrameBuffer::Shared(geometry.buffer.clone());
            self.video_geometry = Some(geometry);
            (command, buffer)
        } else {
            let mut writer = InstanceBufferWriter::new(
                &self.device,
                &self.instance_buffer_pool,
                self.is_unified_memory,
            )?;
            let bindings = write_instances(scene, &mut writer).with_context(|| {
                format!(
                    "writing instance data: {} paths, {} shadows, {} quads, {} underlines, {} mono, {} poly, {} surfaces",
                    scene.paths.len(),
                    scene.shadows.len(),
                    scene.quads.len(),
                    scene.underlines.len(),
                    scene.monochrome_sprites.len(),
                    scene.polychrome_sprites.len(),
                    scene.surfaces.len(),
                )
            })?;
            let mut batches = Vec::new();
            let command = self.draw_primitives_to_texture(
                scene,
                &bindings,
                scene.batches().inspect(|batch| {
                    if identity.is_some() {
                        batches.push(batch.clone());
                    }
                }),
                texture,
                viewport_size,
                &mut surface_textures,
            )?;
            let buffer = writer.finish();
            let buffer = if let Some(identity) = identity {
                let buffer = Arc::new(Mutex::new(buffer));
                self.video_geometry = Some(VideoGeometry {
                    identity: identity.clone(),
                    bindings,
                    batches,
                    buffer: buffer.clone(),
                });
                FrameBuffer::Shared(buffer)
            } else {
                FrameBuffer::Owned(buffer)
            };
            (command, buffer)
        };

        let instance_buffer_pool = self.instance_buffer_pool.clone();
        #[cfg(target_os = "macos")]
        let surface_frames = Cell::new(
            scene
                .surfaces
                .iter()
                .filter_map(|surface| surface.video_frame.clone())
                .collect::<Vec<_>>(),
        );
        let atlas_frame = self.sprite_atlas.begin_frame();
        let frame_resources = Cell::new(Some((buffer, surface_textures, atlas_frame)));
        let block = RcBlock::new(
            move |_: ptr::NonNull<ProtocolObject<dyn MTLCommandBuffer>>| {
                #[cfg(target_os = "macos")]
                drop(surface_frames.take());
                if let Some((instance_buffer, _surface_textures, atlas_frame)) =
                    frame_resources.take()
                {
                    drop(atlas_frame);
                    instance_buffer.release(&instance_buffer_pool);
                }
            },
        );
        // SAFETY: Metal copies the live block and invokes it once after this frame completes.
        // Its captures own the frame resources and use the pool mutex when returning the buffer.
        unsafe {
            command_buffer.addCompletedHandler(RcBlock::as_ptr(&block));
        }

        Ok(command_buffer)
    }

    /// Renders the scene to a texture and returns the pixel data as an RGBA image.
    /// This does not present the frame to screen - useful for visual testing
    /// where we want to capture what would be rendered without displaying it.
    ///
    /// Note: This requires a layer-backed renderer. For headless rendering,
    /// use `render_scene_to_image()` instead.
    #[cfg(any(test, feature = "test-support"))]
    pub fn render_to_image(&mut self, scene: &Scene) -> Result<RgbaImage> {
        let layer = self
            .layer
            .clone()
            .ok_or_else(|| anyhow::anyhow!("render_to_image requires a layer-backed renderer"))?;
        let viewport_size = layer.drawableSize();
        let viewport_size: Size<DevicePixels> = size(
            (viewport_size.width.ceil() as i32).into(),
            (viewport_size.height.ceil() as i32).into(),
        );
        // Taking a drawable would cost the window one of its few drawables,
        // so render into a texture we own.
        self.render_offscreen(scene, viewport_size)
    }

    /// Renders a scene to an image without requiring a window or CAMetalLayer.
    ///
    /// This is the primary method for headless rendering. It creates an offscreen
    /// texture, renders the scene to it, and returns the pixel data as an RGBA image.
    #[cfg(any(test, feature = "headless-renderer"))]
    pub fn render_scene_to_image(
        &mut self,
        scene: &Scene,
        size: Size<DevicePixels>,
    ) -> Result<RgbaImage> {
        if size.width.0 <= 0 || size.height.0 <= 0 {
            anyhow::bail!("Invalid size for render_scene_to_image: {:?}", size);
        }

        // Headless callers do not have a Cocoa event-loop pool to release
        // autoreleased command buffers and render-pass descriptors.
        objc2::rc::autoreleasepool(|_| self.render_offscreen(scene, size))
    }

    /// Renders a scene into a new offscreen texture of `size` and reads it
    /// back, without presenting anything.
    #[cfg(any(test, feature = "headless-renderer"))]
    fn render_offscreen(&mut self, scene: &Scene, size: Size<DevicePixels>) -> Result<RgbaImage> {
        if size.width.0 <= 0 || size.height.0 <= 0 {
            anyhow::bail!("Invalid size for render_offscreen: {:?}", size);
        }

        let texture_descriptor = MTLTextureDescriptor::new();
        // SAFETY: The dimensions are positive and this descriptor creates a 2D texture.
        unsafe {
            texture_descriptor.setWidth(size.width.0 as usize);
            texture_descriptor.setHeight(size.height.0 as usize);
        }
        texture_descriptor.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
        texture_descriptor.setUsage(MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead);
        // Like the atlas, only Apple GPUs can create shared textures on macOS;
        // Intel Macs cannot, even with unified memory. iOS has no managed storage.
        let uses_shared_storage = cfg!(target_os = "ios") || self.is_apple_gpu;
        texture_descriptor.setStorageMode(if uses_shared_storage {
            MTLStorageMode::Shared
        } else {
            MTLStorageMode::Managed
        });
        let target_texture = self
            .device
            .newTextureWithDescriptor(&texture_descriptor)
            .context("allocating offscreen render target")?;

        let command_buffer = self.render_frame(scene, &target_texture, size)?;

        // Managed textures require an explicit blit synchronize before the CPU
        // can read back the rendered data. Without this, get_bytes returns
        // stale zeros.
        if !uses_shared_storage {
            let blit = command_buffer
                .blitCommandEncoder()
                .context("creating blit command encoder")?;
            blit.synchronizeResource(ProtocolObject::from_ref(&*target_texture));
            blit.endEncoding();
        }

        command_buffer.commit();
        command_buffer.waitUntilCompleted();

        read_texture_to_image(&target_texture)
    }

    /// Renders a scene to a reused offscreen texture without reading pixels
    /// back or blocking on GPU completion.
    ///
    /// This mirrors the CPU cost of presenting a frame to a window (scene
    /// encoding, instance buffer writes, command submission) and is used by
    /// headless benchmark rendering, where the produced pixels are never
    /// inspected.
    #[cfg(any(test, feature = "headless-renderer"))]
    pub fn render_scene(
        &mut self,
        scene: &Scene,
        size: Size<DevicePixels>,
    ) -> Result<Retained<ProtocolObject<dyn MTLCommandBuffer>>> {
        if size.width.0 <= 0 || size.height.0 <= 0 {
            anyhow::bail!("Invalid size for render_scene: {:?}", size);
        }

        objc2::rc::autoreleasepool(|_| {
            let needs_new_target = self.headless_render_target.as_ref().is_none_or(|texture| {
                texture.width() != size.width.0 as usize
                    || texture.height() != size.height.0 as usize
            });
            if needs_new_target {
                let texture_descriptor = MTLTextureDescriptor::new();
                unsafe {
                    texture_descriptor.setWidth(size.width.0 as usize);
                    texture_descriptor.setHeight(size.height.0 as usize);
                }
                texture_descriptor.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
                texture_descriptor
                    .setUsage(MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead);
                texture_descriptor.setStorageMode(MTLStorageMode::Private);
                self.headless_render_target = Some(
                    self.device
                        .newTextureWithDescriptor(&texture_descriptor)
                        .context("allocating headless render target")?,
                );
            }
            let target_texture = self
                .headless_render_target
                .clone()
                .context("retrieving headless render target")?;

            let command_buffer = self.render_frame(scene, &target_texture, size)?;

            // Commit without waiting, mirroring presentation to a real window where
            // the CPU doesn't block on the GPU.
            command_buffer.commit();
            Ok(command_buffer)
        })
    }

    fn draw_primitives_to_texture(
        &mut self,
        scene: &Scene,
        instance_bindings: &InstanceBindings,
        batches: impl Iterator<Item = PrimitiveBatch>,
        texture: &ProtocolObject<dyn MTLTexture>,
        viewport_size: Size<DevicePixels>,
        surface_textures: &mut Vec<CFRetained<CVMetalTexture>>,
    ) -> Result<Retained<ProtocolObject<dyn MTLCommandBuffer>>> {
        let command_queue = self.command_queue.clone();
        let command_buffer = command_queue
            .commandBuffer()
            .context("creating command buffer")?;
        let alpha = if self.opaque { 1. } else { 0. };
        let depth_texture = self.depth_texture_matching(texture)?;

        let command_encoder = new_command_encoder_for_texture(
            &command_buffer,
            texture,
            &depth_texture,
            viewport_size,
            MTLClearColor {
                red: 0.,
                green: 0.,
                blue: 0.,
                alpha,
            },
        )?;
        let depth_scale = quad_depth_scale(scene.quads.len());
        // SAFETY: Metal copies both values, which match every vertex shader's
        // `GlobalInputIndex_ViewportSize` and `GlobalInputIndex_DepthScale` arguments.
        unsafe {
            command_encoder.setVertexBytes_length_atIndex(
                ptr::NonNull::from(&viewport_size).cast(),
                mem::size_of_val(&viewport_size),
                GlobalInputIndex::ViewportSize as usize,
            );
            command_encoder.setVertexBytes_length_atIndex(
                ptr::NonNull::from(&depth_scale).cast(),
                mem::size_of_val(&depth_scale),
                GlobalInputIndex::DepthScale as usize,
            );
            if let Some(background) = &self.background {
                command_encoder.setRenderPipelineState(&self.pipelines().background_pipeline_state);
                command_encoder.setFragmentTexture_atIndex(Some(&background.texture), 0);
                command_encoder.drawPrimitives_vertexStart_vertexCount_instanceCount_baseInstance(
                    MTLPrimitiveType::Triangle,
                    0,
                    3,
                    1,
                    0,
                );
            }
        }

        self.draw_opaque_quads(scene.quads.len(), instance_bindings, &command_encoder);
        command_encoder.setDepthStencilState(Some(&self.pipelines().depth_test_state));

        let mut quad_cursor: u32 = 0;
        let mut path_tile_cursor = 0;
        for batch in batches {
            // Quad shaders assign each quad its own depth.
            // In every other batch type, the depth is fixed to the position of the quad cursor.
            let (znear, zfar) = if matches!(&batch, PrimitiveBatch::Quads(_)) {
                (0.0, 1.0)
            } else {
                let depth = quad_depth(quad_cursor, depth_scale) as f64;
                (depth, depth)
            };
            command_encoder.setViewport(MTLViewport {
                originX: 0.0,
                originY: 0.0,
                width: i32::from(viewport_size.width) as f64,
                height: i32::from(viewport_size.height) as f64,
                znear,
                zfar,
            });

            match batch {
                PrimitiveBatch::Shadows(range) => {
                    self.draw_shadows(range, instance_bindings, &command_encoder)
                }
                PrimitiveBatch::Quads(range) => {
                    quad_cursor += range.len() as u32;
                    self.draw_quads(range, instance_bindings, &command_encoder)
                }
                PrimitiveBatch::Paths(range) => {
                    let tiles_start = path_tile_cursor;
                    path_tile_cursor += scene.paths[range]
                        .iter()
                        .map(PaintedPath::tile_count)
                        .sum::<usize>();
                    self.draw_path_tiles(
                        tiles_start..path_tile_cursor,
                        instance_bindings,
                        &command_encoder,
                    )
                }
                PrimitiveBatch::Underlines(range) => {
                    self.draw_underlines(range, instance_bindings, &command_encoder)
                }
                PrimitiveBatch::MonochromeSprites { texture_id, range } => self
                    .draw_monochrome_sprites(
                        texture_id,
                        range,
                        instance_bindings,
                        &command_encoder,
                    ),
                PrimitiveBatch::PolychromeSprites { texture_id, range } => self
                    .draw_polychrome_sprites(
                        texture_id,
                        range,
                        instance_bindings,
                        &command_encoder,
                    ),
                PrimitiveBatch::Surfaces(range) => {
                    if let Err(error) = self.draw_surfaces(
                        &scene.surfaces[range.clone()],
                        range.start,
                        instance_bindings,
                        &command_encoder,
                        surface_textures,
                    ) {
                        command_encoder.endEncoding();
                        return Err(error);
                    }
                }
                PrimitiveBatch::NativeViews(range) => {
                    self.draw_native_views(range, instance_bindings, &command_encoder)
                }
                PrimitiveBatch::SubpixelSprites { .. } => unreachable!(),
            }
        }

        command_encoder.endEncoding();

        Ok(command_buffer)
    }

    fn matching_descriptor(
        target: &ProtocolObject<dyn MTLTexture>,
    ) -> Retained<MTLTextureDescriptor> {
        let descriptor = MTLTextureDescriptor::new();
        // SAFETY: The size is the size of an existing render target, which the device supports.
        unsafe {
            descriptor.setWidth(target.width());
            descriptor.setHeight(target.height());
        }
        descriptor
    }

    fn depth_texture_matching(
        &mut self,
        target: &ProtocolObject<dyn MTLTexture>,
    ) -> Result<Retained<ProtocolObject<dyn MTLTexture>>> {
        if let Some(depth_texture) = &self.depth_texture
            && depth_texture.width() == target.width()
            && depth_texture.height() == target.height()
        {
            return Ok(depth_texture.clone());
        }
        let descriptor = Self::matching_descriptor(target);
        descriptor.setPixelFormat(MTLPixelFormat::Depth32Float);
        descriptor.setUsage(MTLTextureUsage::RenderTarget);
        // The depth buffer never leaves its render pass, so Apple GPUs can keep
        // it in tile memory without allocating any backing store.
        descriptor.setStorageMode(if self.is_apple_gpu {
            MTLStorageMode::Memoryless
        } else {
            MTLStorageMode::Private
        });
        let depth_texture = self
            .device
            .newTextureWithDescriptor(&descriptor)
            .context("allocating depth texture")?;
        self.depth_texture = Some(depth_texture.clone());
        Ok(depth_texture)
    }

    fn draw_opaque_quads(
        &self,
        quad_count: usize,
        instance_bindings: &InstanceBindings,
        command_encoder: &ProtocolObject<dyn MTLRenderCommandEncoder>,
    ) {
        if quad_count == 0 {
            return;
        }
        let quad_count_value = quad_count as u32;

        command_encoder.setRenderPipelineState(&self.pipelines().opaque_quads_pipeline_state);
        command_encoder.setDepthStencilState(Some(&self.pipelines().depth_write_state));
        // SAFETY: The scene's quads and the copied count match the shader layouts and slots.
        // Metal retains the buffer, and writer.finish publishes its writes.
        unsafe {
            command_encoder.setVertexBuffer_offset_atIndex(
                Some(&instance_bindings.quads.buffer),
                instance_bindings.quads.offset,
                QuadInputIndex::Quads as usize,
            );
            command_encoder.setVertexBytes_length_atIndex(
                ptr::NonNull::from(&quad_count_value).cast(),
                mem::size_of_val(&quad_count_value),
                QuadInputIndex::QuadCount as usize,
            );
            command_encoder.drawPrimitives_vertexStart_vertexCount_instanceCount_baseInstance(
                MTLPrimitiveType::TriangleStrip,
                0,
                4,
                quad_count,
                0,
            );
        }
    }

    fn draw_native_views(
        &self,
        native_views: Range<usize>,
        instance_bindings: &InstanceBindings,
        command_encoder: &ProtocolObject<dyn MTLRenderCommandEncoder>,
    ) {
        if native_views.is_empty() {
            return;
        }

        command_encoder.setRenderPipelineState(&self.pipelines().native_views_pipeline_state);
        // SAFETY: The SurfaceBounds instances match the shader layout and slot.
        // Metal retains the buffer, and writer.finish publishes its writes.
        unsafe {
            command_encoder.setVertexBuffer_offset_atIndex(
                Some(&instance_bindings.native_views.buffer),
                instance_bindings.native_views.offset,
                SurfaceInputIndex::Surfaces as usize,
            );
            command_encoder.drawPrimitives_vertexStart_vertexCount_instanceCount_baseInstance(
                MTLPrimitiveType::TriangleStrip,
                0,
                4,
                native_views.len(),
                native_views.start,
            );
        }
    }

    fn draw_path_tiles(
        &self,
        tiles: Range<usize>,
        instance_bindings: &InstanceBindings,
        command_encoder: &ProtocolObject<dyn MTLRenderCommandEncoder>,
    ) {
        if tiles.is_empty() {
            return;
        }

        command_encoder.setRenderPipelineState(&self.pipelines().path_tiles_pipeline_state);
        // SAFETY: The scene's tile range and its curves and paints match the uploaded shader layouts and slots.
        // Metal retains the buffers, and writer.finish publishes their writes.
        unsafe {
            command_encoder.setVertexBuffer_offset_atIndex(
                Some(&instance_bindings.path_tiles.buffer),
                instance_bindings.path_tiles.offset,
                PathTileInputIndex::Tiles as usize,
            );
            command_encoder.setVertexBuffer_offset_atIndex(
                Some(&instance_bindings.path_paints.buffer),
                instance_bindings.path_paints.offset,
                PathTileInputIndex::Paints as usize,
            );
            command_encoder.setFragmentBuffer_offset_atIndex(
                Some(&instance_bindings.path_tiles.buffer),
                instance_bindings.path_tiles.offset,
                PathTileInputIndex::Tiles as usize,
            );
            command_encoder.setFragmentBuffer_offset_atIndex(
                Some(&instance_bindings.path_curves.buffer),
                instance_bindings.path_curves.offset,
                PathTileInputIndex::Curves as usize,
            );
            command_encoder.setFragmentBuffer_offset_atIndex(
                Some(&instance_bindings.path_paints.buffer),
                instance_bindings.path_paints.offset,
                PathTileInputIndex::Paints as usize,
            );
            command_encoder.drawPrimitives_vertexStart_vertexCount_instanceCount_baseInstance(
                MTLPrimitiveType::TriangleStrip,
                0,
                4,
                tiles.len(),
                tiles.start,
            );
        }
    }

    fn draw_shadows(
        &self,
        shadows: Range<usize>,
        instance_bindings: &InstanceBindings,
        command_encoder: &ProtocolObject<dyn MTLRenderCommandEncoder>,
    ) {
        if shadows.is_empty() {
            return;
        }

        command_encoder.setRenderPipelineState(&self.pipelines().shadows_pipeline_state);
        // SAFETY: The scene's shadow range matches the uploaded shader layouts and slots.
        // Metal retains the buffers, and writer.finish publishes their writes.
        unsafe {
            command_encoder.setVertexBuffer_offset_atIndex(
                Some(&instance_bindings.shadows.buffer),
                instance_bindings.shadows.offset,
                ShadowInputIndex::Shadows as usize,
            );
            command_encoder.setFragmentBuffer_offset_atIndex(
                Some(&instance_bindings.shadows.buffer),
                instance_bindings.shadows.offset,
                ShadowInputIndex::Shadows as usize,
            );
            command_encoder.drawPrimitives_vertexStart_vertexCount_instanceCount_baseInstance(
                MTLPrimitiveType::TriangleStrip,
                0,
                4,
                shadows.len(),
                shadows.start,
            );
        }
    }

    fn draw_quads(
        &self,
        quads: Range<usize>,
        instance_bindings: &InstanceBindings,
        command_encoder: &ProtocolObject<dyn MTLRenderCommandEncoder>,
    ) {
        if quads.is_empty() {
            return;
        }

        command_encoder.setRenderPipelineState(&self.pipelines().quads_pipeline_state);
        // SAFETY: The scene's quad range matches the uploaded shader layouts and slots.
        // Metal retains the buffers, and writer.finish publishes their writes.
        unsafe {
            command_encoder.setVertexBuffer_offset_atIndex(
                Some(&instance_bindings.quads.buffer),
                instance_bindings.quads.offset,
                QuadInputIndex::Quads as usize,
            );
            command_encoder.setFragmentBuffer_offset_atIndex(
                Some(&instance_bindings.quads.buffer),
                instance_bindings.quads.offset,
                QuadInputIndex::Quads as usize,
            );
            command_encoder.drawPrimitives_vertexStart_vertexCount_instanceCount_baseInstance(
                MTLPrimitiveType::TriangleStrip,
                0,
                4,
                quads.len(),
                quads.start,
            );
        }
    }

    fn draw_underlines(
        &self,
        underlines: Range<usize>,
        instance_bindings: &InstanceBindings,
        command_encoder: &ProtocolObject<dyn MTLRenderCommandEncoder>,
    ) {
        if underlines.is_empty() {
            return;
        }

        command_encoder.setRenderPipelineState(&self.pipelines().underlines_pipeline_state);
        // SAFETY: The scene's underline range matches the uploaded shader layouts and slots.
        // Metal retains the buffers, and writer.finish publishes their writes.
        unsafe {
            command_encoder.setVertexBuffer_offset_atIndex(
                Some(&instance_bindings.underlines.buffer),
                instance_bindings.underlines.offset,
                UnderlineInputIndex::Underlines as usize,
            );
            command_encoder.setFragmentBuffer_offset_atIndex(
                Some(&instance_bindings.underlines.buffer),
                instance_bindings.underlines.offset,
                UnderlineInputIndex::Underlines as usize,
            );
            command_encoder.drawPrimitives_vertexStart_vertexCount_instanceCount_baseInstance(
                MTLPrimitiveType::TriangleStrip,
                0,
                4,
                underlines.len(),
                underlines.start,
            );
        }
    }

    fn draw_monochrome_sprites(
        &self,
        texture_id: AtlasTextureId,
        sprites: Range<usize>,
        instance_bindings: &InstanceBindings,
        command_encoder: &ProtocolObject<dyn MTLRenderCommandEncoder>,
    ) {
        if sprites.is_empty() {
            return;
        }

        let Some(texture) = self.sprite_atlas.metal_texture(texture_id) else {
            return;
        };
        let texture_size = size(
            DevicePixels(texture.width() as i32),
            DevicePixels(texture.height() as i32),
        );
        command_encoder.setRenderPipelineState(&self.pipelines().monochrome_sprites_pipeline_state);
        // SAFETY: The scene's sprite range and copied sizes match the shader layouts and slots.
        // Metal retains the buffers and texture, and writer.finish publishes the instance writes.
        unsafe {
            command_encoder.setVertexBuffer_offset_atIndex(
                Some(&instance_bindings.monochrome_sprites.buffer),
                instance_bindings.monochrome_sprites.offset,
                SpriteInputIndex::Sprites as usize,
            );
            command_encoder.setVertexBytes_length_atIndex(
                ptr::NonNull::from(&texture_size).cast(),
                mem::size_of_val(&texture_size),
                SpriteInputIndex::AtlasTextureSize as usize,
            );
            command_encoder.setFragmentBuffer_offset_atIndex(
                Some(&instance_bindings.monochrome_sprites.buffer),
                instance_bindings.monochrome_sprites.offset,
                SpriteInputIndex::Sprites as usize,
            );
            command_encoder.setFragmentTexture_atIndex(
                Some(&texture),
                SpriteInputIndex::AtlasTexture as usize,
            );
            command_encoder.drawPrimitives_vertexStart_vertexCount_instanceCount_baseInstance(
                MTLPrimitiveType::TriangleStrip,
                0,
                4,
                sprites.len(),
                sprites.start,
            );
        }
    }

    fn draw_polychrome_sprites(
        &self,
        texture_id: AtlasTextureId,
        sprites: Range<usize>,
        instance_bindings: &InstanceBindings,
        command_encoder: &ProtocolObject<dyn MTLRenderCommandEncoder>,
    ) {
        if sprites.is_empty() {
            return;
        }

        let Some(texture) = self.sprite_atlas.metal_texture(texture_id) else {
            return;
        };
        let texture_size = size(
            DevicePixels(texture.width() as i32),
            DevicePixels(texture.height() as i32),
        );
        command_encoder.setRenderPipelineState(&self.pipelines().polychrome_sprites_pipeline_state);
        // SAFETY: The scene's sprite range and copied sizes match the shader layouts and slots.
        // Metal retains the buffers and texture, and writer.finish publishes the instance writes.
        unsafe {
            command_encoder.setVertexBuffer_offset_atIndex(
                Some(&instance_bindings.polychrome_sprites.buffer),
                instance_bindings.polychrome_sprites.offset,
                SpriteInputIndex::Sprites as usize,
            );
            command_encoder.setVertexBytes_length_atIndex(
                ptr::NonNull::from(&texture_size).cast(),
                mem::size_of_val(&texture_size),
                SpriteInputIndex::AtlasTextureSize as usize,
            );
            command_encoder.setFragmentBuffer_offset_atIndex(
                Some(&instance_bindings.polychrome_sprites.buffer),
                instance_bindings.polychrome_sprites.offset,
                SpriteInputIndex::Sprites as usize,
            );
            command_encoder.setFragmentTexture_atIndex(
                Some(&texture),
                SpriteInputIndex::AtlasTexture as usize,
            );
            command_encoder.drawPrimitives_vertexStart_vertexCount_instanceCount_baseInstance(
                MTLPrimitiveType::TriangleStrip,
                0,
                4,
                sprites.len(),
                sprites.start,
            );
        }
    }

    fn draw_surfaces(
        &mut self,
        surfaces: &[PaintSurface],
        first_surface: usize,
        instance_bindings: &InstanceBindings,
        command_encoder: &ProtocolObject<dyn MTLRenderCommandEncoder>,
        surface_textures: &mut Vec<CFRetained<CVMetalTexture>>,
    ) -> Result<()> {
        let cache = self
            .core_video_texture_cache
            .clone()
            .context("retrieving CoreVideo Metal texture cache")?;

        // SAFETY: The SurfaceBounds instances match the shader layout and slot.
        // Metal retains the buffers, and writer.finish publishes CPU writes before submission.
        unsafe {
            command_encoder.setVertexBuffer_offset_atIndex(
                Some(&instance_bindings.surfaces.buffer),
                instance_bindings.surfaces.offset,
                SurfaceInputIndex::Surfaces as usize,
            );
        }

        for (index, surface) in surfaces.iter().enumerate() {
            let image_buffer = &surface.image_buffer;
            let texture_size = size(
                DevicePixels::from(CVPixelBufferGetWidth(image_buffer) as i32),
                DevicePixels::from(CVPixelBufferGetHeight(image_buffer) as i32),
            );

            let pixel_format = CVPixelBufferGetPixelFormatType(image_buffer);
            #[cfg(target_os = "macos")]
            if pixel_format == kCVPixelFormatType_32BGRA
                || pixel_format == kCVPixelFormatType_ARGB2101010LEPacked
            {
                let (texture, metal) = match Self::import_bgra_surface(&cache, image_buffer) {
                    Ok(texture) => texture,
                    Err(error) => {
                        if let Some(frame) = &surface.video_frame {
                            frame.reject_import(|| format!("{error:#}"));
                            continue;
                        }
                        return Err(error);
                    }
                };
                command_encoder
                    .setRenderPipelineState(&self.pipelines().bgra_surfaces_pipeline_state);
                let headroom = self.edr_target().map_or(0., |edr| edr.headroom);
                let packed = pixel_format == kCVPixelFormatType_ARGB2101010LEPacked;
                let expand = surface
                    .video_frame
                    .as_ref()
                    .is_some_and(|frame| frame.sdr_to_hdr());
                let params = [
                    if packed { 1.0_f32 } else { 0. },
                    if expand || packed { headroom } else { 0. },
                ];
                unsafe {
                    command_encoder.setFragmentBytes_length_atIndex(
                        ptr::NonNull::from_ref(&params).cast(),
                        mem::size_of_val(&params),
                        SurfaceInputIndex::Color as usize,
                    );
                    command_encoder.setVertexBytes_length_atIndex(
                        ptr::NonNull::from(&texture_size).cast(),
                        mem::size_of_val(&texture_size),
                        SurfaceInputIndex::TextureSize as usize,
                    );
                    command_encoder.setFragmentTexture_atIndex(
                        Some(&metal),
                        SurfaceInputIndex::YTexture as usize,
                    );
                    command_encoder
                        .drawPrimitives_vertexStart_vertexCount_instanceCount_baseInstance(
                            MTLPrimitiveType::TriangleStrip,
                            0,
                            4,
                            1,
                            first_surface + index,
                        );
                }
                surface_textures.push(texture);
                continue;
            }
            #[cfg(target_os = "macos")]
            if let Some(frame) = &surface.video_frame
                && let Some(yuv) = frame.yuv()
            {
                let result = self.draw_yuv_surface(
                    &cache,
                    frame,
                    texture_size,
                    yuv,
                    command_encoder,
                    first_surface + index,
                );
                match result {
                    Ok(textures) => surface_textures.extend(textures),
                    Err(error) => {
                        frame.reject_import(|| format!("{error:#}"));
                        continue;
                    }
                }
                continue;
            }
            let imported = (|| -> Result<(
                CFRetained<CVMetalTexture>,
                CFRetained<CVMetalTexture>,
                Retained<ProtocolObject<dyn MTLTexture>>,
                Retained<ProtocolObject<dyn MTLTexture>>,
            )> {
                anyhow::ensure!(
                    pixel_format == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
                    "unsupported surface pixel format: {pixel_format:#x}"
                );

                let plane_texture = |plane, format| -> Result<CFRetained<CVMetalTexture>> {
                    let width = CVPixelBufferGetWidthOfPlane(image_buffer, plane);
                    let height = CVPixelBufferGetHeightOfPlane(image_buffer, plane);
                    let mut texture = ptr::null_mut();
                    // SAFETY: The buffer has two planes matching these formats and dimensions, and the output pointer is writable.
                    let status = unsafe {
                        CVMetalTextureCache::create_texture_from_image(
                            None,
                            &cache,
                            image_buffer,
                            None,
                            format,
                            width,
                            height,
                            plane,
                            ptr::NonNull::from(&mut texture),
                        )
                    };
                    anyhow::ensure!(
                        status == kCVReturnSuccess,
                        "creating CoreVideo Metal texture for plane {plane}: status {status}"
                    );
                    let texture =
                        ptr::NonNull::new(texture).context("retrieving CoreVideo Metal texture")?;
                    // SAFETY: The successful create call transfers ownership of this non-null texture.
                    Ok(unsafe { CFRetained::from_raw(texture) })
                };
                let y_texture = plane_texture(0, MTLPixelFormat::R8Unorm)?;
                let cb_cr_texture = plane_texture(1, MTLPixelFormat::RG8Unorm)?;
                let y_metal_texture =
                    CVMetalTextureGetTexture(&y_texture).context("retrieving luma Metal texture")?;
                let cb_cr_metal_texture = CVMetalTextureGetTexture(&cb_cr_texture)
                    .context("retrieving chroma Metal texture")?;
                Ok((y_texture, cb_cr_texture, y_metal_texture, cb_cr_metal_texture))
            })();
            let (y_texture, cb_cr_texture, y_metal_texture, cb_cr_metal_texture) = match imported {
                Ok(textures) => textures,
                Err(error) => {
                    #[cfg(target_os = "macos")]
                    if let Some(frame) = &surface.video_frame {
                        frame.reject_import(|| format!("{error:#}"));
                        continue;
                    }
                    return Err(error);
                }
            };
            command_encoder.setRenderPipelineState(&self.pipelines().surfaces_pipeline_state);

            // SAFETY: The size is copied from a live value, and both planes match their shader texture slots.
            // The frame completion handler retains the CoreVideo wrappers until GPU reads finish.
            unsafe {
                command_encoder.setVertexBytes_length_atIndex(
                    ptr::NonNull::from(&texture_size).cast(),
                    mem::size_of_val(&texture_size),
                    SurfaceInputIndex::TextureSize as usize,
                );
                command_encoder.setFragmentTexture_atIndex(
                    Some(&y_metal_texture),
                    SurfaceInputIndex::YTexture as usize,
                );
                command_encoder.setFragmentTexture_atIndex(
                    Some(&cb_cr_metal_texture),
                    SurfaceInputIndex::CbCrTexture as usize,
                );
            }
            surface_textures.extend([y_texture, cb_cr_texture]);

            // SAFETY: This draws one instance within the uploaded scene's surface range.
            unsafe {
                command_encoder.drawPrimitives_vertexStart_vertexCount_instanceCount_baseInstance(
                    MTLPrimitiveType::TriangleStrip,
                    0,
                    4,
                    1,
                    first_surface + index,
                );
            }
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn draw_yuv_surface(
        &mut self,
        cache: &CVMetalTextureCache,
        frame: &video_frame::macos::Frame,
        texture_size: Size<DevicePixels>,
        yuv: Yuv,
        encoder: &ProtocolObject<dyn MTLRenderCommandEncoder>,
        instance: usize,
    ) -> Result<[CFRetained<CVMetalTexture>; 2]> {
        let image: &CVPixelBuffer = frame.image_buffer();
        let formats = match yuv.planes {
            Planes::EightBit | Planes::Yuv420p => {
                [MTLPixelFormat::R8Unorm, MTLPixelFormat::RG8Unorm]
            }
            Planes::TenBit | Planes::Yuv420p10 => {
                [MTLPixelFormat::R16Unorm, MTLPixelFormat::RG16Unorm]
            }
        };
        let import = |plane: usize| -> Result<CFRetained<CVMetalTexture>> {
            let mut texture = ptr::null_mut();
            let status = unsafe {
                CVMetalTextureCache::create_texture_from_image(
                    None,
                    cache,
                    image,
                    None,
                    formats[plane],
                    CVPixelBufferGetWidthOfPlane(image, plane),
                    CVPixelBufferGetHeightOfPlane(image, plane),
                    plane,
                    ptr::NonNull::from(&mut texture),
                )
            };
            anyhow::ensure!(
                status == kCVReturnSuccess,
                "importing CoreVideo plane {plane}: {status}"
            );
            let texture = ptr::NonNull::new(texture).context("retrieving CoreVideo plane")?;
            Ok(unsafe { CFRetained::from_raw(texture) })
        };
        let textures = [import(0)?, import(1)?];
        let planes = [
            CVMetalTextureGetTexture(&textures[0]).context("retrieving luma texture")?,
            CVMetalTextureGetTexture(&textures[1]).context("retrieving chroma texture")?,
        ];
        let hdr = yuv.color.transfer == Transfer::Pq;
        let edr = self.edr_target();
        let (scale, limit) = if hdr && let Some(edr) = edr {
            let peak = [yuv.color.hdr.max_cll, yuv.color.hdr.max_luma]
                .into_iter()
                .find(|v| v.is_finite() && *v > 0.)
                .unwrap_or(10_000.);
            (peak.clamp(203., 10_000.) / 203., edr.headroom)
        } else if hdr {
            ((HDR_LUT_EDGE - 1) as f32, HDR_LUT_EDGE as f32)
        } else if let Some(edr) = edr
            && frame.sdr_to_hdr()
        {
            let gamma = match yuv.color.transfer {
                Transfer::Bt1886 => 2.4,
                Transfer::Gamma22 => 2.2,
                Transfer::Srgb => 0.,
                Transfer::Pq | Transfer::Hlg => unreachable!(),
            };
            (gamma, edr.headroom.min(2.))
        } else {
            (0., 0.)
        };
        let needs_lut = hdr && edr.is_none();
        if needs_lut {
            let transform = HdrToSdr::new(yuv.color.hdr);
            if self
                .hdr_lut
                .as_ref()
                .is_none_or(|(cached, _)| *cached != transform)
            {
                self.hdr_lut = Some((transform, self.make_hdr_lut(transform)?));
            }
        }
        let [red, green, blue] = yuv.conversion();
        let [dx, dy] = yuv.color.chroma_offset;
        let [r, g, b] = match yuv.color.primaries {
            Primaries::Bt601_525 => [
                [0.7758929, 0.0483696, 0.01586, 0.],
                [0.2127372, 0.9353999, 0.0667994, 0.],
                [0.0113699, 0.0162305, 0.9173406, 0.],
            ],
            Primaries::Bt601_625 => [
                [0.8586858, 0.0346562, 0.017835, 0.],
                [0.1413142, 0.9653438, 0.0823832, 0.],
                [0., 0., 0.8997818, 0.],
            ],
            Primaries::Bt709 | Primaries::Bt2020 => [[0.; 4]; 3],
        };
        let uniforms = [
            red,
            green,
            blue,
            [
                -dx / CVPixelBufferGetWidth(image) as f32,
                -dy / CVPixelBufferGetHeight(image) as f32,
                scale,
                limit,
            ],
            r,
            g,
            b,
        ];
        encoder.setRenderPipelineState(&self.pipelines().yuv_pipeline_states[usize::from(hdr)]);
        unsafe {
            encoder.setVertexBytes_length_atIndex(
                ptr::NonNull::from_ref(&texture_size).cast(),
                mem::size_of_val(&texture_size),
                SurfaceInputIndex::TextureSize as usize,
            );
            encoder.setFragmentBytes_length_atIndex(
                ptr::NonNull::from_ref(&uniforms).cast(),
                mem::size_of_val(&uniforms),
                SurfaceInputIndex::Color as usize,
            );
            encoder
                .setFragmentTexture_atIndex(Some(&planes[0]), SurfaceInputIndex::YTexture as usize);
            encoder.setFragmentTexture_atIndex(
                Some(&planes[1]),
                SurfaceInputIndex::CbCrTexture as usize,
            );
            if let Some((_, lut)) = self.hdr_lut.as_ref().filter(|_| needs_lut) {
                encoder.setFragmentTexture_atIndex(Some(lut), SurfaceInputIndex::ToneMap as usize);
            }
            encoder.drawPrimitives_vertexStart_vertexCount_instanceCount_baseInstance(
                MTLPrimitiveType::TriangleStrip,
                0,
                4,
                1,
                instance,
            );
        }
        Ok(textures)
    }

    #[cfg(target_os = "macos")]
    fn make_hdr_lut(
        &self,
        transform: HdrToSdr,
    ) -> Result<Retained<ProtocolObject<dyn MTLTexture>>> {
        let edge = HDR_LUT_EDGE;
        let descriptor = MTLTextureDescriptor::new();
        descriptor.setTextureType(MTLTextureType::Type3D);
        descriptor.setPixelFormat(MTLPixelFormat::RGBA8Unorm);
        descriptor.setUsage(MTLTextureUsage::ShaderRead);
        descriptor.setStorageMode(if self.is_apple_gpu {
            MTLStorageMode::Shared
        } else {
            MTLStorageMode::Managed
        });
        unsafe {
            descriptor.setWidth(edge);
            descriptor.setHeight(edge);
            descriptor.setDepth(edge);
        }
        let texture = self
            .device
            .newTextureWithDescriptor(&descriptor)
            .context("allocating HDR tone map")?;
        let data = transform.lut();
        unsafe {
            texture.replaceRegion_mipmapLevel_slice_withBytes_bytesPerRow_bytesPerImage(
                MTLRegion {
                    origin: MTLOrigin { x: 0, y: 0, z: 0 },
                    size: MTLSize {
                        width: edge,
                        height: edge,
                        depth: edge,
                    },
                },
                0,
                0,
                ptr::NonNull::from_ref(&data[0]).cast(),
                4 * edge,
                4 * edge * edge,
            );
        }
        Ok(texture)
    }

    #[cfg(target_os = "macos")]
    fn import_bgra_surface(
        cache: &CVMetalTextureCache,
        image: &CVPixelBuffer,
    ) -> Result<(
        CFRetained<CVMetalTexture>,
        Retained<ProtocolObject<dyn MTLTexture>>,
    )> {
        let mut texture = ptr::null_mut();
        let status = unsafe {
            CVMetalTextureCache::create_texture_from_image(
                None,
                cache,
                image,
                None,
                if CVPixelBufferGetPixelFormatType(image) == kCVPixelFormatType_ARGB2101010LEPacked
                {
                    MTLPixelFormat::BGR10A2Unorm
                } else {
                    MTLPixelFormat::BGRA8Unorm
                },
                CVPixelBufferGetWidth(image),
                CVPixelBufferGetHeight(image),
                0,
                ptr::NonNull::from(&mut texture),
            )
        };
        anyhow::ensure!(
            status == kCVReturnSuccess,
            "creating BGRA Metal texture: status {status}"
        );
        let texture = ptr::NonNull::new(texture).context("retrieving BGRA CoreVideo texture")?;
        let texture = unsafe { CFRetained::from_raw(texture) };
        let metal = CVMetalTextureGetTexture(&texture).context("retrieving BGRA Metal texture")?;
        Ok((texture, metal))
    }
}

fn new_command_encoder_for_texture(
    command_buffer: &ProtocolObject<dyn MTLCommandBuffer>,
    texture: &ProtocolObject<dyn MTLTexture>,
    depth_texture: &ProtocolObject<dyn MTLTexture>,
    viewport_size: Size<DevicePixels>,
    clear_color: MTLClearColor,
) -> Result<Retained<ProtocolObject<dyn MTLRenderCommandEncoder>>> {
    let render_pass_descriptor = MTLRenderPassDescriptor::new();
    // SAFETY: Index zero is within the render pass's color attachment array.
    let color_attachment = unsafe {
        render_pass_descriptor
            .colorAttachments()
            .objectAtIndexedSubscript(0)
    };
    color_attachment.setTexture(Some(texture));
    color_attachment.setStoreAction(MTLStoreAction::Store);
    color_attachment.setLoadAction(MTLLoadAction::Clear);
    color_attachment.setClearColor(clear_color);

    let depth_attachment = render_pass_descriptor.depthAttachment();
    depth_attachment.setTexture(Some(depth_texture));
    depth_attachment.setLoadAction(MTLLoadAction::Clear);
    depth_attachment.setClearDepth(0.0);
    // The depth buffer is only needed within this pass.
    depth_attachment.setStoreAction(MTLStoreAction::DontCare);

    let command_encoder = command_buffer
        .renderCommandEncoderWithDescriptor(&render_pass_descriptor)
        .context("creating render command encoder")?;
    command_encoder.setViewport(MTLViewport {
        originX: 0.0,
        originY: 0.0,
        width: i32::from(viewport_size.width) as f64,
        height: i32::from(viewport_size.height) as f64,
        znear: 0.0,
        zfar: 1.0,
    });
    Ok(command_encoder)
}

#[cfg(any(test, feature = "headless-renderer"))]
fn read_texture_to_image(texture: &ProtocolObject<dyn MTLTexture>) -> Result<RgbaImage> {
    let width = texture.width() as u32;
    let height = texture.height() as u32;
    let bytes_per_row = width as usize * 4;
    let mut pixels = vec![0u8; height as usize * bytes_per_row];

    let region = MTLRegion {
        origin: MTLOrigin { x: 0, y: 0, z: 0 },
        size: MTLSize {
            width: width as usize,
            height: height as usize,
            depth: 1,
        },
    };
    unsafe {
        texture.getBytes_bytesPerRow_fromRegion_mipmapLevel(
            ptr::NonNull::from(pixels.as_mut_slice()).cast(),
            bytes_per_row,
            region,
            0,
        );
    }

    // Convert BGRA to RGBA (swap B and R channels)
    for chunk in pixels.chunks_exact_mut(4) {
        chunk.swap(0, 2);
    }

    RgbaImage::from_raw(width, height, pixels).context("creating RGBA image from pixel data")
}

fn build_pipeline_state(
    device: &ProtocolObject<dyn MTLDevice>,
    library: &ProtocolObject<dyn MTLLibrary>,
    label: &str,
    vertex_fn_name: &str,
    fragment_fn_name: &str,
    target: (MTLPixelFormat, &MTLFunctionConstantValues),
    blending: bool,
) -> Result<Retained<ProtocolObject<dyn MTLRenderPipelineState>>> {
    let (pixel_format, constants) = target;
    let vertex_fn = library
        .newFunctionWithName(&NSString::from_str(vertex_fn_name))
        .with_context(|| format!("locating vertex function {vertex_fn_name}"))?;
    let fragment_fn = library
        .newFunctionWithName_constantValues_error(&NSString::from_str(fragment_fn_name), constants)
        .with_context(|| format!("locating fragment function {fragment_fn_name}"))?;

    let descriptor = MTLRenderPipelineDescriptor::new();
    descriptor.setLabel(Some(&NSString::from_str(label)));
    descriptor.setVertexFunction(Some(vertex_fn.as_ref()));
    descriptor.setFragmentFunction(Some(fragment_fn.as_ref()));
    // SAFETY: Index zero is within the pipeline's color attachment array.
    let color_attachment = unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) };
    color_attachment.setPixelFormat(pixel_format);
    color_attachment.setBlendingEnabled(blending);
    color_attachment.setRgbBlendOperation(MTLBlendOperation::Add);
    color_attachment.setAlphaBlendOperation(MTLBlendOperation::Add);
    color_attachment.setSourceRGBBlendFactor(MTLBlendFactor::SourceAlpha);
    color_attachment.setSourceAlphaBlendFactor(MTLBlendFactor::One);
    color_attachment.setDestinationRGBBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
    color_attachment.setDestinationAlphaBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
    descriptor.setDepthAttachmentPixelFormat(MTLPixelFormat::Depth32Float);

    device
        .newRenderPipelineStateWithDescriptor_error(&descriptor)
        .with_context(|| format!("creating {label} render pipeline"))
}

fn build_depth_stencil_state(
    device: &ProtocolObject<dyn MTLDevice>,
    write_depth: bool,
) -> Result<Retained<ProtocolObject<dyn MTLDepthStencilState>>> {
    let descriptor = MTLDepthStencilDescriptor::new();
    descriptor.setDepthCompareFunction(MTLCompareFunction::Greater);
    descriptor.setDepthWriteEnabled(write_depth);
    device
        .newDepthStencilStateWithDescriptor(&descriptor)
        .context("creating depth stencil state")
}

#[derive(Clone)]
struct InstanceBinding {
    buffer: Retained<ProtocolObject<dyn MTLBuffer>>,
    offset: usize,
}

struct InstanceBindings {
    quads: InstanceBinding,
    path_tiles: InstanceBinding,
    path_curves: InstanceBinding,
    path_paints: InstanceBinding,
    shadows: InstanceBinding,
    underlines: InstanceBinding,
    monochrome_sprites: InstanceBinding,
    polychrome_sprites: InstanceBinding,
    surfaces: InstanceBinding,
    native_views: InstanceBinding,
}

fn write_instances(scene: &Scene, writer: &mut InstanceBufferWriter) -> Result<InstanceBindings> {
    let mut path_paints = Vec::with_capacity(scene.paths.len());
    let mut path_curves = Vec::new();
    let mut path_tiles = Vec::new();
    for path in &scene.paths {
        path.append_to(&mut path_paints, &mut path_curves, &mut path_tiles);
    }
    Ok(InstanceBindings {
        quads: writer.write(&scene.quads)?,
        path_tiles: writer.write(&path_tiles)?,
        path_curves: writer.write(&path_curves)?,
        path_paints: writer.write(&path_paints)?,
        shadows: writer.write(&scene.shadows)?,
        underlines: writer.write(&scene.underlines)?,
        monochrome_sprites: writer.write(&scene.monochrome_sprites)?,
        polychrome_sprites: writer.write(&scene.polychrome_sprites)?,
        surfaces: writer.write_iter(scene.surfaces.iter().map(|surface| SurfaceBounds {
            bounds: surface.bounds,
            content_mask: surface.content_mask,
        }))?,
        native_views: writer.write_iter(scene.native_views.iter().map(|native_view| {
            SurfaceBounds {
                bounds: native_view.bounds,
                content_mask: native_view.content_mask,
            }
        }))?,
    })
}

struct InstanceBufferWriter {
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    pool: Arc<Mutex<InstanceBufferPool>>,
    unified_memory: bool,
    filled: Vec<(InstanceBuffer, usize)>,
    current: InstanceBuffer,
    offset: usize,
}

impl InstanceBufferWriter {
    fn new(
        device: &ProtocolObject<dyn MTLDevice>,
        pool: &Arc<Mutex<InstanceBufferPool>>,
        unified_memory: bool,
    ) -> Result<Self> {
        let current = pool.lock().acquire(device, unified_memory)?;
        Ok(Self {
            device: device.retain(),
            pool: pool.clone(),
            unified_memory,
            filled: Vec::new(),
            current,
            offset: 0,
        })
    }

    fn allocate<T>(&mut self, count: usize) -> Result<(InstanceBinding, &mut [MaybeUninit<T>])> {
        let size = mem::size_of::<T>() * count;
        let mut offset = self.offset.next_multiple_of(INSTANCE_BUFFER_ALIGNMENT);
        if offset + size > self.current.size {
            self.grow(size)?;
            offset = 0;
        }
        self.offset = offset + size;

        let binding = InstanceBinding {
            buffer: self.current.metal_buffer.clone(),
            offset,
        };
        // SAFETY: The aligned reservation lies within this frame's exclusively owned buffer and does not overlap prior writes.
        let values = unsafe {
            let start = self
                .current
                .metal_buffer
                .contents()
                .as_ptr()
                .cast::<u8>()
                .add(offset);
            slice::from_raw_parts_mut(start.cast::<MaybeUninit<T>>(), count)
        };
        Ok((binding, values))
    }

    fn write<T>(&mut self, values: &[T]) -> Result<InstanceBinding> {
        let (binding, destination) = self.allocate::<T>(values.len())?;
        // SAFETY: The disjoint source and destination hold the same number of T values, and the destination stays MaybeUninit.
        unsafe {
            ptr::copy_nonoverlapping(
                values.as_ptr(),
                destination.as_mut_ptr().cast::<T>(),
                values.len(),
            );
        }
        Ok(binding)
    }

    fn write_iter<T>(
        &mut self,
        values: impl ExactSizeIterator<Item = T>,
    ) -> Result<InstanceBinding> {
        let (binding, destination) = self.allocate::<T>(values.len())?;
        for (slot, value) in destination.iter_mut().zip(values) {
            slot.write(value);
        }
        Ok(binding)
    }

    fn grow(&mut self, required: usize) -> Result<()> {
        let mut pool = self.pool.lock();
        let buffer_size = (pool.buffer_size * 2)
            .max(required.next_power_of_two())
            .min(MAX_INSTANCE_BUFFER_SIZE);
        anyhow::ensure!(
            buffer_size >= required,
            "instance buffer needs {required} bytes, above the maximum of {MAX_INSTANCE_BUFFER_SIZE}"
        );
        anyhow::ensure!(
            buffer_size > self.current.size,
            "frame instance data exceeds the {MAX_INSTANCE_BUFFER_SIZE}-byte maximum"
        );
        if buffer_size != pool.buffer_size {
            log::info!("increased instance buffer size to {buffer_size}");
            pool.reset(buffer_size);
        }
        let buffer = pool.acquire(&self.device, self.unified_memory)?;
        drop(pool);

        let filled = mem::replace(&mut self.current, buffer);
        self.filled.push((filled, self.offset));
        self.offset = 0;
        Ok(())
    }

    fn finish(self) -> InstanceBuffer {
        let Self {
            unified_memory,
            filled,
            current,
            offset,
            ..
        } = self;

        if !unified_memory {
            for (buffer, written) in &filled {
                if *written == 0 {
                    continue;
                }
                buffer.metal_buffer.didModifyRange(NSRange {
                    location: 0,
                    length: *written,
                });
            }
            if offset > 0 {
                current.metal_buffer.didModifyRange(NSRange {
                    location: 0,
                    length: offset,
                });
            }
        }

        // Metal retains encoded resources until the command buffer completes.
        // Only the final, largest buffer is worth keeping in the pool.
        drop(filled);
        current
    }
}

/// Vertex buffer slots bound once per render pass and shared by every
/// pipeline. Each primitive's own slots start after these.
#[repr(C)]
enum GlobalInputIndex {
    ViewportSize = 0,
    DepthScale = 1,
}

#[repr(C)]
enum ShadowInputIndex {
    Shadows = 2,
}

#[repr(C)]
enum QuadInputIndex {
    Quads = 2,
    QuadCount = 3,
}

#[repr(C)]
enum UnderlineInputIndex {
    Underlines = 2,
}

#[repr(C)]
enum SpriteInputIndex {
    Sprites = 2,
    AtlasTextureSize = 3,
    AtlasTexture = 4,
}

#[repr(C)]
enum SurfaceInputIndex {
    Surfaces = 2,
    TextureSize = 3,
    YTexture = 4,
    CbCrTexture = 5,
    Color = 6,
    ToneMap = 7,
}

#[repr(C)]
enum PathTileInputIndex {
    Tiles = 2,
    Curves = 3,
    Paints = 4,
}

#[derive(Clone, Debug, Eq, PartialEq)]
#[repr(C)]
pub struct SurfaceBounds {
    pub bounds: Bounds<ScaledPixels>,
    pub content_mask: ContentMask<ScaledPixels>,
}

#[cfg(any(test, feature = "headless-renderer"))]
pub struct MetalHeadlessRenderer {
    renderer: MetalRenderer,
    /// Frames submitted by `render_scene` whose GPU time hasn't been read yet,
    /// in submission order.
    #[cfg(feature = "bench-support")]
    pending_frames: VecDeque<Retained<ProtocolObject<dyn MTLCommandBuffer>>>,
    #[cfg(feature = "bench-support")]
    gpu_frame_times: Vec<std::time::Duration>,
}

#[cfg(feature = "bench-support")]
impl MetalHeadlessRenderer {
    /// Reads the GPU time of each pending frame that has finished, so the
    /// pending queue doesn't keep growing across a long measurement.
    fn collect_completed_frames(&mut self) -> Result<()> {
        while let Some(command_buffer) = self.pending_frames.front() {
            match command_buffer.status() {
                MTLCommandBufferStatus::Completed => {
                    let start = command_buffer.GPUStartTime();
                    let end = command_buffer.GPUEndTime();
                    // Metal leaves GPUStartTime at 0.0 when GPU timing data is unavailable.
                    if start > 0.0 && end >= start {
                        self.gpu_frame_times
                            .push(std::time::Duration::from_secs_f64(end - start));
                    }
                }
                MTLCommandBufferStatus::Error => {
                    let error = command_buffer
                        .error()
                        .map(|error| error.to_string())
                        .unwrap_or_default();
                    self.pending_frames.pop_front();
                    anyhow::bail!("Metal command buffer failed: {error}");
                }
                _ => break,
            }
            self.pending_frames.pop_front();
        }
        Ok(())
    }
}

#[cfg(any(test, feature = "headless-renderer"))]
impl MetalHeadlessRenderer {
    pub fn new() -> Result<Self> {
        let instance_buffer_pool = Arc::new(Mutex::new(InstanceBufferPool::default()));
        let renderer = MetalRenderer::new_headless(instance_buffer_pool)?;
        Ok(Self {
            renderer,
            #[cfg(feature = "bench-support")]
            pending_frames: VecDeque::new(),
            #[cfg(feature = "bench-support")]
            gpu_frame_times: Vec::new(),
        })
    }
}

#[cfg(any(test, feature = "headless-renderer"))]
impl gpui::PlatformHeadlessRenderer for MetalHeadlessRenderer {
    fn render_scene_to_image(
        &mut self,
        scene: &Scene,
        size: Size<DevicePixels>,
    ) -> anyhow::Result<image::RgbaImage> {
        self.renderer.render_scene_to_image(scene, size)
    }

    fn render_scene(&mut self, scene: &Scene, size: Size<DevicePixels>) -> anyhow::Result<()> {
        let command_buffer = self.renderer.render_scene(scene, size)?;
        #[cfg(feature = "bench-support")]
        {
            self.pending_frames.push_back(command_buffer);
            self.collect_completed_frames()?;
        }
        #[cfg(not(feature = "bench-support"))]
        drop(command_buffer);
        Ok(())
    }

    fn sprite_atlas(&self) -> Arc<dyn gpui::PlatformAtlas> {
        self.renderer.sprite_atlas().clone()
    }

    #[cfg(feature = "bench-support")]
    fn take_gpu_stats(&mut self) -> Result<gpui::GpuStats> {
        for command_buffer in &self.pending_frames {
            command_buffer.waitUntilCompleted();
        }
        self.collect_completed_frames()?;
        Ok(gpui::GpuStats {
            frame_times: mem::take(&mut self.gpu_frame_times),
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::Point;
    use objc2_core_foundation::{CFDictionary, CFType};
    use objc2_core_video::{
        CVPixelBufferCreate, CVPixelBufferGetBaseAddressOfPlane,
        CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
        CVPixelBufferUnlockBaseAddress, kCVPixelBufferIOSurfacePropertiesKey,
    };

    #[cfg(feature = "bench-support")]
    #[test]
    fn headless_renderer_times_each_rendered_frame_on_the_gpu() -> Result<()> {
        use gpui::PlatformHeadlessRenderer as _;

        let bounds = Bounds {
            origin: Point::default(),
            size: size(ScaledPixels(32.0), ScaledPixels(32.0)),
        };
        let mut scene = Scene::default();
        scene.insert_primitive(gpui::Quad {
            bounds,
            content_mask: ContentMask { bounds },
            background: gpui::red().into(),
            ..Default::default()
        });
        scene.finish();

        let mut renderer = MetalHeadlessRenderer::new()?;
        for _ in 0..3 {
            renderer.render_scene(&scene, size(DevicePixels(32), DevicePixels(32)))?;
        }
        renderer.render_scene_to_image(&scene, size(DevicePixels(32), DevicePixels(32)))?;

        assert_eq!(renderer.take_gpu_stats()?.frame_times.len(), 3);
        assert!(renderer.take_gpu_stats()?.frame_times.is_empty());
        Ok(())
    }

    /// An image drawn bigger than it is shows only its own pixels, up to its edges, where
    /// filtering could otherwise blend in the image next to it in the atlas.
    #[test]
    fn headless_renderer_samples_images_only_inside_their_tile() -> Result<()> {
        use gpui::{
            AtlasKey, AtlasTile, Corners, ImageId, PlatformHeadlessRenderer as _, PolychromeSprite,
            RenderImageParams,
        };
        use std::borrow::Cow;

        let mut renderer = MetalHeadlessRenderer::new()?;
        let atlas = renderer.sprite_atlas();
        // A 2x2 image of one BGRA color.
        let insert = |id: usize, bgra: [u8; 4]| -> Result<AtlasTile> {
            let key = AtlasKey::Image(RenderImageParams {
                image_id: ImageId(id),
                frame_index: 0,
            });
            atlas
                .get_or_insert_with(key, &mut || {
                    Ok(Some((
                        size(DevicePixels(2), DevicePixels(2)),
                        Cow::Owned(bgra.repeat(4)),
                    )))
                })?
                .context("the image wasn't added to the atlas")
        };
        let red = insert(1, [0, 0, 255, 255])?;
        let blue = insert(2, [255, 0, 0, 255])?;
        assert_eq!(red.texture_id, blue.texture_id);

        let bounds = Bounds {
            origin: Point::default(),
            size: size(ScaledPixels(64.0), ScaledPixels(64.0)),
        };
        let mut scene = Scene::default();
        scene.insert_primitive(PolychromeSprite {
            order: 0,
            pad: 0,
            tile: red,
            grayscale: false.into(),
            opacity: 1.0,
            bounds,
            content_mask: ContentMask { bounds },
            corner_radii: Corners::default(),
        });
        scene.finish();

        let image =
            renderer.render_scene_to_image(&scene, size(DevicePixels(64), DevicePixels(64)))?;
        for along in [0, 32, 63] {
            for (x, y) in [(along, 0), (along, 63), (0, along), (63, along)] {
                let actual = image.get_pixel(x, y).0;
                assert!(
                    actual
                        .iter()
                        .zip([255, 0, 0, 255])
                        .all(|(actual, expected)| actual.abs_diff(expected) <= 3),
                    "pixel ({x}, {y}) was {actual:?}, expected red"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn render_to_image_rejects_zero_sized_layer() -> Result<()> {
        let mut renderer = MetalRenderer::new(Default::default(), false, false)?;
        for (width, height) in [(0, 0), (0, 64), (64, 0)] {
            renderer.update_drawable_size(size(DevicePixels(width), DevicePixels(height)));
            assert!(renderer.render_to_image(&Scene::default()).is_err());
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn video_scene(transfer: Transfer, primaries: Primaries, planes: Planes) -> Scene {
        use objc2_core_video::kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange;
        use video_frame::macos::{Color, Frame, Hdr10, Matrix, Range};

        // SAFETY: CoreVideo exports the key for the lifetime of the process.
        let attrs = CFDictionary::from_slices(
            &[unsafe { kCVPixelBufferIOSurfacePropertiesKey }],
            &[&*CFDictionary::<CFType, CFType>::empty()],
        );
        let mut buffer = ptr::null_mut();
        // SAFETY: The attribute dictionary and writable output pointer outlive the call.
        let result = unsafe {
            CVPixelBufferCreate(
                None,
                16,
                16,
                match planes {
                    Planes::EightBit | Planes::Yuv420p => {
                        objc2_core_video::kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
                    }
                    Planes::TenBit | Planes::Yuv420p10 => {
                        kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange
                    }
                },
                Some(attrs.as_opaque()),
                ptr::NonNull::from(&mut buffer),
            )
        };
        assert_eq!(result, kCVReturnSuccess);
        // SAFETY: The successful create returns an owned buffer.
        let buffer = unsafe { CFRetained::from_raw(ptr::NonNull::new(buffer).unwrap()) };
        let flags = CVPixelBufferLockFlags::empty();
        // SAFETY: The buffer is locked exclusively while filling its two planes.
        unsafe {
            assert_eq!(
                CVPixelBufferLockBaseAddress(&buffer, flags),
                kCVReturnSuccess
            );
            for plane in 0..2 {
                let base = CVPixelBufferGetBaseAddressOfPlane(&buffer, plane).cast::<u8>();
                let stride = CVPixelBufferGetBytesPerRowOfPlane(&buffer, plane);
                for row in 0..CVPixelBufferGetHeightOfPlane(&buffer, plane) {
                    let codes = if plane == 1 {
                        [512; 4]
                    } else if transfer == Transfer::Pq {
                        [64, 509, 573, 723]
                    } else {
                        [64, 504, 808, 940]
                    };
                    for x in 0..16 {
                        let code: u16 = codes[x / 4];
                        let line = base.add(row * stride);
                        match planes {
                            Planes::EightBit | Planes::Yuv420p => *line.add(x) = (code >> 2) as u8,
                            Planes::TenBit | Planes::Yuv420p10 => {
                                *line.cast::<u16>().add(x) = code << 6
                            }
                        }
                    }
                }
            }
            assert_eq!(
                CVPixelBufferUnlockBaseAddress(&buffer, flags),
                kCVReturnSuccess
            );
        }
        let color = Color {
            primaries,
            matrix: if transfer == Transfer::Pq {
                Matrix::Bt2020
            } else {
                Matrix::Bt709
            },
            transfer,
            range: Range::Limited,
            chroma_offset: [-0.5, 0.],
            hdr: Hdr10 {
                mastering_primaries: [0.; 8],
                min_luma: 0.005,
                max_luma: 1000.,
                max_cll: 1000.,
                max_fall: 400.,
            },
        };
        let frame = Frame::new_yuv(buffer.clone(), color, 0., 1, Arc::default()).unwrap();
        let bounds = Bounds {
            origin: Point::default(),
            size: size(ScaledPixels(16.), ScaledPixels(16.)),
        };
        let mut scene = Scene::default();
        scene.insert_primitive(PaintSurface {
            order: 0,
            bounds,
            content_mask: ContentMask { bounds },
            image_buffer: buffer,
            video_frame: Some(Arc::new(frame)),
        });
        scene.insert_primitive(gpui::Quad {
            bounds: Bounds {
                origin: Point::default(),
                size: size(ScaledPixels(16.), ScaledPixels(4.)),
            },
            content_mask: ContentMask { bounds },
            background: gpui::rgb(0x808080).into(),
            ..Default::default()
        });
        scene.finish();
        scene
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn pq_video_uses_an_extended_drawable_and_restores_sdr() -> Result<()> {
        let mut renderer = MetalRenderer::new(Default::default(), false, true)?;
        renderer.update_drawable_size(size(DevicePixels(16), DevicePixels(16)));
        let scene = video_scene(Transfer::Pq, Primaries::Bt2020, Planes::TenBit);
        let frame = scene.surfaces[0].video_frame.as_ref().unwrap();
        frame.set_sdr_to_hdr(true);
        assert!(!frame.sdr_to_hdr());
        let original = renderer.layer().unwrap().colorspace().unwrap();
        renderer.draw_with_edr(&scene, Some(4.));
        let layer = renderer.layer().unwrap();
        assert_eq!(layer.pixelFormat(), MTLPixelFormat::RGBA16Float);
        assert!(layer.wantsExtendedDynamicRangeContent());
        assert_ne!(layer.colorspace().unwrap(), original);
        renderer.draw_with_edr(&scene, None);
        assert_eq!(
            renderer.layer().unwrap().pixelFormat(),
            MTLPixelFormat::BGRA8Unorm
        );
        renderer.draw_with_edr(&scene, Some(1.));
        assert!(renderer.layer().unwrap().wantsExtendedDynamicRangeContent());
        renderer.draw_with_edr(&Scene::default(), Some(2.));
        assert_eq!(
            renderer.layer().unwrap().pixelFormat(),
            MTLPixelFormat::BGRA8Unorm
        );
        assert!(!renderer.layer().unwrap().wantsExtendedDynamicRangeContent());
        assert_eq!(renderer.layer().unwrap().colorspace().unwrap(), original);
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn edr_pixels(
        renderer: &mut MetalRenderer,
        scene: &Scene,
        headroom: f32,
    ) -> Result<[[half::f16; 4]; 256]> {
        use half::f16;

        let viewport = size(DevicePixels(16), DevicePixels(16));
        renderer.update_drawable_size(viewport);
        renderer.draw_with_edr(scene, Some(headroom));
        let descriptor = MTLTextureDescriptor::new();
        // SAFETY: Both dimensions are nonzero and match the scene.
        unsafe {
            descriptor.setWidth(16);
            descriptor.setHeight(16);
        }
        descriptor.setPixelFormat(MTLPixelFormat::RGBA16Float);
        descriptor.setUsage(MTLTextureUsage::RenderTarget);
        descriptor.setStorageMode(if renderer.is_apple_gpu {
            MTLStorageMode::Shared
        } else {
            MTLStorageMode::Managed
        });
        let texture = renderer
            .device
            .newTextureWithDescriptor(&descriptor)
            .unwrap();
        let command = renderer.render_frame(scene, &texture, viewport)?;
        if !renderer.is_apple_gpu {
            let blit = command.blitCommandEncoder().unwrap();
            blit.synchronizeResource(ProtocolObject::from_ref(&*texture));
            blit.endEncoding();
        }
        command.commit();
        command.waitUntilCompleted();
        assert_eq!(command.status(), MTLCommandBufferStatus::Completed);
        let mut pixels = [[f16::ZERO; 4]; 16 * 16];
        let region = MTLRegion {
            origin: MTLOrigin { x: 0, y: 0, z: 0 },
            size: MTLSize {
                width: 16,
                height: 16,
                depth: 1,
            },
        };
        // SAFETY: This completed RGBA16Float texture fits 16 rows of 16 half4 pixels.
        unsafe {
            texture.getBytes_bytesPerRow_fromRegion_mipmapLevel(
                ptr::NonNull::from(&mut pixels).cast(),
                16 * 8,
                region,
                0,
            );
        }
        Ok(pixels)
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn packed_video_retains_hdr_highlights_after_shader_processing() -> Result<()> {
        use objc2_core_video::{CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow};
        let mut renderer = MetalRenderer::new(Default::default(), false, false)?;
        for (format, white) in [
            (kCVPixelFormatType_ARGB2101010LEPacked, 769_u32 * 0x100401),
            (kCVPixelFormatType_32BGRA, u32::MAX),
        ] {
            let attrs = CFDictionary::from_slices(
                &[unsafe { kCVPixelBufferIOSurfacePropertiesKey }],
                &[&*CFDictionary::<CFType, CFType>::empty()],
            );
            let mut raw = ptr::null_mut();
            let buffer = unsafe {
                assert_eq!(
                    CVPixelBufferCreate(
                        None,
                        16,
                        16,
                        format,
                        Some(attrs.as_opaque()),
                        ptr::NonNull::from(&mut raw)
                    ),
                    kCVReturnSuccess
                );
                let buffer = CFRetained::from_raw(ptr::NonNull::new(raw).unwrap());
                let flags = CVPixelBufferLockFlags::empty();
                assert_eq!(
                    CVPixelBufferLockBaseAddress(&buffer, flags),
                    kCVReturnSuccess
                );
                let base = CVPixelBufferGetBaseAddress(&buffer).cast::<u8>();
                for y in 0..16 {
                    let row = base
                        .add(y * CVPixelBufferGetBytesPerRow(&buffer))
                        .cast::<u32>();
                    for x in 0..16 {
                        row.add(x).write(white);
                    }
                }
                assert_eq!(
                    CVPixelBufferUnlockBaseAddress(&buffer, flags),
                    kCVReturnSuccess
                );
                buffer
            };
            let mut scene = video_scene(Transfer::Srgb, Primaries::Bt709, Planes::EightBit);
            let frame = video_frame::macos::Frame::new(buffer.clone(), Arc::default());
            frame.set_sdr_to_hdr(true);
            scene.surfaces[0].video_frame = Some(Arc::new(frame));
            scene.surfaces[0].image_buffer = buffer;
            let pixels = edr_pixels(&mut renderer, &scene, 2.)?;
            assert!((pixels[8 * 16][0].to_f32() - 2.).abs() < 0.02);
            assert!((pixels[0][0].to_f32() - 0.216).abs() < 0.005);
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn sdr_expansion_is_opt_in_and_only_lifts_highlights() -> Result<()> {
        let mut renderer = MetalRenderer::new(Default::default(), false, false)?;
        for (transfer, primaries, planes, gray) in [
            (Transfer::Bt1886, Primaries::Bt709, Planes::EightBit, 0.192),
            (
                Transfer::Srgb,
                Primaries::Bt601_525,
                Planes::EightBit,
                0.216,
            ),
            (
                Transfer::Gamma22,
                Primaries::Bt601_625,
                Planes::TenBit,
                0.220,
            ),
        ] {
            let scene = video_scene(transfer, primaries, planes);
            let frame = scene.surfaces[0].video_frame.as_ref().unwrap();
            assert!(!has_hdr_video(&scene));
            frame.set_sdr_to_hdr(true);
            assert!(has_hdr_video(&scene));
            for headroom in [1., 1.5, 2., 4.] {
                let pixels = edr_pixels(&mut renderer, &scene, headroom)?;
                let sample = |x: usize| pixels[8 * 16 + x][0].to_f32();
                assert!(sample(1).abs() < 0.002);
                assert!((sample(5) - gray).abs() < 0.006);
                assert!(sample(9) > 0.65 && sample(9) < sample(13));
                assert!((sample(13) - headroom.min(2.)).abs() < 0.012);
                assert!((pixels[0][0].to_f32() - 0.216).abs() < 0.005);
                assert!(renderer.layer().unwrap().wantsExtendedDynamicRangeContent());
                let capture = renderer.render_to_image(&scene)?;
                assert!(capture[(5, 8)][0].abs_diff(128) <= 1);
            }
            renderer.draw_with_edr(&scene, None);
            assert!(!renderer.layer().unwrap().wantsExtendedDynamicRangeContent());
            frame.set_sdr_to_hdr(false);
            renderer.draw_with_edr(&scene, Some(2.));
            assert!(!renderer.layer().unwrap().wantsExtendedDynamicRangeContent());
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn pq_highlights_follow_headroom_while_ui_and_capture_stay_sdr() -> Result<()> {
        let mut renderer = MetalRenderer::new(Default::default(), false, false)?;
        let scene = video_scene(Transfer::Pq, Primaries::Bt2020, Planes::TenBit);
        for headroom in [4., 2., 1., 4.] {
            let pixels = edr_pixels(&mut renderer, &scene, headroom)?;
            let luma = |x: usize| pixels[8 * 16 + x][0].to_f32();
            assert!(luma(1) < 0.001);
            assert!((luma(5) - 100. / 203.).abs() < 0.01);
            if headroom >= 2. {
                assert!((luma(9) - 1.).abs() < 0.015);
            }
            assert!((luma(13) - headroom).abs() < 0.04);
            assert!((pixels[0][0].to_f32() - 0.216).abs() < 0.005);
            let capture = renderer.render_to_image(&scene)?;
            assert!(capture[(0, 0)][0].abs_diff(128) <= 1);
            assert!(capture[(13, 8)][0] > 240);
            assert!(renderer.layer().unwrap().wantsExtendedDynamicRangeContent());
        }
        Ok(())
    }

    #[test]
    fn render_core_video_surface() {
        let surface_properties_key = unsafe { kCVPixelBufferIOSurfacePropertiesKey };
        let attributes = CFDictionary::from_slices(
            &[surface_properties_key],
            &[&*CFDictionary::<CFType, CFType>::empty()],
        );
        let mut image_buffer = ptr::null_mut();
        assert_eq!(
            unsafe {
                CVPixelBufferCreate(
                    None,
                    16,
                    16,
                    kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
                    Some(attributes.as_opaque()),
                    ptr::NonNull::from(&mut image_buffer),
                )
            },
            kCVReturnSuccess
        );
        let image_buffer = ptr::NonNull::new(image_buffer).unwrap();
        let image_buffer = unsafe { CFRetained::from_raw(image_buffer) };
        unsafe {
            assert_eq!(
                CVPixelBufferLockBaseAddress(&image_buffer, CVPixelBufferLockFlags::empty()),
                kCVReturnSuccess
            );
            for plane in 0..2 {
                let bytes = CVPixelBufferGetBaseAddressOfPlane(&image_buffer, plane).cast::<u8>();
                let length = CVPixelBufferGetBytesPerRowOfPlane(&image_buffer, plane)
                    * CVPixelBufferGetHeightOfPlane(&image_buffer, plane);
                slice::from_raw_parts_mut(bytes, length).fill(128);
            }
            assert_eq!(
                CVPixelBufferUnlockBaseAddress(&image_buffer, CVPixelBufferLockFlags::empty()),
                kCVReturnSuccess
            );
        }

        let bounds = Bounds {
            origin: Point::default(),
            size: size(ScaledPixels(16.0), ScaledPixels(16.0)),
        };
        let mut scene = Scene::default();
        scene.insert_primitive(PaintSurface {
            order: 0,
            bounds,
            content_mask: ContentMask { bounds },
            image_buffer: image_buffer.clone(),
            #[cfg(target_os = "macos")]
            video_frame: None,
        });
        drop(image_buffer);
        scene.finish();

        let mut renderer =
            MetalRenderer::new_headless(Arc::new(Mutex::new(InstanceBufferPool::default())))
                .unwrap();
        let image = renderer
            .render_scene_to_image(&scene, size(DevicePixels(16), DevicePixels(16)))
            .unwrap();
        for image::Rgba([red, green, blue, alpha]) in image.pixels() {
            assert!(red.abs_diff(128) <= 2);
            assert!(green.abs_diff(128) <= 2);
            assert!(blue.abs_diff(128) <= 2);
            assert_eq!(*alpha, 255);
        }

        let descriptor = MTLTextureDescriptor::new();
        unsafe {
            descriptor.setWidth(16);
            descriptor.setHeight(16);
        }
        descriptor.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
        descriptor.setUsage(MTLTextureUsage::RenderTarget);
        let uses_shared_storage = cfg!(target_os = "ios") || renderer.is_apple_gpu;
        descriptor.setStorageMode(if uses_shared_storage {
            MTLStorageMode::Shared
        } else {
            MTLStorageMode::Managed
        });
        let target_texture = renderer
            .device
            .newTextureWithDescriptor(&descriptor)
            .unwrap();
        let command_buffer = renderer
            .render_frame(
                &scene,
                &target_texture,
                size(DevicePixels(16), DevicePixels(16)),
            )
            .unwrap();
        if !uses_shared_storage {
            let blit = command_buffer.blitCommandEncoder().unwrap();
            blit.synchronizeResource(ProtocolObject::from_ref(&*target_texture));
            blit.endEncoding();
        }
        drop(scene);
        drop(renderer);
        command_buffer.commit();
        command_buffer.waitUntilCompleted();
        assert_eq!(command_buffer.status(), MTLCommandBufferStatus::Completed);
        assert_eq!(read_texture_to_image(&target_texture).unwrap(), image);
    }
}
