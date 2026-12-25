use std::{
    os::fd::OwnedFd,
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex, PoisonError, TryLockError,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

pub use drm_fourcc::DrmFourcc;
use smallvec::SmallVec;

use crate::{
    BgraImage, ImportFeedback, VideoRange,
    yuv::{Hdr10, Plane, Yuv},
};

#[derive(Clone, Debug)]
pub struct Target {
    pub render_node: PathBuf,
    pub device_uuid: [u8; 16],
    pub vendor_id: u32,
    pub hdr: bool,
    pub direct_yuv: bool,
    pub ten_bit_yuv: bool,
    pub opaque_fd: bool,
    pub rgba16f: bool,
    pub export_sync_fd: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BufferFormat {
    Rgba8Unorm,
    Rgb10a2Unorm,
    Rgba16Float,
}

impl BufferFormat {
    pub fn drm_fourcc(self) -> Option<DrmFourcc> {
        match self {
            Self::Rgba8Unorm => Some(DrmFourcc::Abgr8888),
            Self::Rgb10a2Unorm => Some(DrmFourcc::Abgr2101010),
            Self::Rgba16Float => Some(DrmFourcc::Abgr16161616f),
        }
    }

    pub fn bytes_per_pixel(self) -> u32 {
        match self {
            Self::Rgba8Unorm | Self::Rgb10a2Unorm => 4,
            Self::Rgba16Float => 8,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ExternalMemory {
    DmaBuf {
        modifier: u64,
        stride: u32,
        offset: u32,
    },
    OpaqueFd {
        allocation_size: u64,
        dedicated: bool,
    },
}

pub struct Buffer {
    pub slot_id: u64,
    pub format: BufferFormat,
    pub memory: ExternalMemory,
    pub fd: OwnedFd,
    pub width: u32,
    pub height: u32,
    release_fd: Mutex<Option<OwnedFd>>,
}

impl Buffer {
    pub const FORMAT: DrmFourcc = DrmFourcc::Abgr8888;
    pub const MODIFIER: u64 = 0;

    pub fn new(
        slot_id: u64,
        format: BufferFormat,
        memory: ExternalMemory,
        fd: OwnedFd,
        width: u32,
        height: u32,
    ) -> Self {
        Self {
            slot_id,
            format,
            memory,
            fd,
            width,
            height,
            release_fd: Mutex::new(None),
        }
    }

    pub fn format(ten_bit: bool) -> DrmFourcc {
        if ten_bit {
            DrmFourcc::Abgr2101010
        } else {
            Self::FORMAT
        }
    }

    pub fn set_release_sync(&self, fd: OwnedFd) {
        *self
            .release_fd
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(fd);
    }

    pub fn take_release_sync(&self) -> Option<OwnedFd> {
        self.release_fd
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}

pub struct Frame {
    pub buffer: Arc<Buffer>,
    pub range: VideoRange,
    pub mirrored: bool,
    pub hdr: Option<Hdr10>,
    pub ready: Option<OwnedFd>,
    pub import_feedback: Arc<ImportFeedback>,
    ready_consumed: AtomicBool,
    gpu_uses: Mutex<usize>,
    idle: Condvar,
}

impl Frame {
    pub fn new(
        buffer: Arc<Buffer>,
        ready: Option<OwnedFd>,
        import_feedback: Arc<ImportFeedback>,
    ) -> Self {
        Self {
            buffer,
            range: VideoRange::Sdr,
            mirrored: false,
            hdr: None,
            ready,
            import_feedback,
            ready_consumed: AtomicBool::new(false),
            gpu_uses: Mutex::new(0),
            idle: Condvar::new(),
        }
    }

    pub fn reject_import(&self, reason: impl FnOnce() -> String) {
        self.import_feedback.reject(reason);
    }

    pub fn clone_pending_ready(&self) -> Option<std::io::Result<OwnedFd>> {
        if self.ready_consumed.load(Ordering::Acquire) {
            return None;
        }
        self.ready.as_ref().map(OwnedFd::try_clone)
    }

    pub fn mark_ready_consumed(&self) {
        self.ready_consumed.store(true, Ordering::Release);
    }

    pub fn try_gpu_use(self: Arc<Self>) -> Option<GpuUse> {
        {
            let mut uses = match self.gpu_uses.try_lock() {
                Ok(uses) => uses,
                Err(TryLockError::Poisoned(error)) => error.into_inner(),
                Err(TryLockError::WouldBlock) => return None,
            };
            *uses += 1;
        }
        Some(GpuUse(self))
    }

    pub fn gpu_use(self: Arc<Self>) -> GpuUse {
        *self.gpu_uses.lock().unwrap_or_else(PoisonError::into_inner) += 1;
        GpuUse(self)
    }

    pub fn readback<T>(&self, timeout: Duration, read: impl FnOnce() -> T) -> Option<T> {
        let (uses, _) = self
            .idle
            .wait_timeout_while(
                self.gpu_uses.lock().unwrap_or_else(PoisonError::into_inner),
                timeout,
                |uses| *uses != 0,
            )
            .unwrap_or_else(PoisonError::into_inner);
        let result = (*uses == 0).then(read);
        drop(uses);
        result
    }
}

pub struct GpuUse(Arc<Frame>);

impl GpuUse {
    pub fn frame(&self) -> &Frame {
        &self.0
    }
}

impl Drop for GpuUse {
    fn drop(&mut self) {
        let mut uses = self
            .0
            .gpu_uses
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *uses -= 1;
        if *uses == 0 {
            self.0.idle.notify_all();
        }
    }
}

pub struct DmaObject {
    pub fd: OwnedFd,
    pub size: u64,
    pub modifier: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DmaPlaneLayout {
    pub object_index: u8,
    pub offset: u32,
    pub stride: u32,
}

pub struct DmaSurface {
    pub surface_id: u64,
    pub coded_size: [u32; 2],
    pub format: DrmFourcc,
    pub objects: SmallVec<[DmaObject; 4]>,
    pub planes: SmallVec<[DmaPlaneLayout; 4]>,
}

pub enum DecodedSourceKind<'a> {
    DmaBuf(&'a Arc<DmaSurface>),
    Software2Plane([Plane<'a>; 2]),
    Software3Plane([Plane<'a>; 3]),
}

pub trait DecodedSource: Send + Sync {
    fn source(&self) -> Option<DecodedSourceKind<'_>>;
    fn capture(
        &self,
        yuv: Yuv,
        visible_rect: [u32; 4],
        output: [u32; 2],
    ) -> Result<BgraImage, String>;
}

pub struct Decoded {
    pub source: Box<dyn DecodedSource>,
    pub coded_size: [u32; 2],
    pub visible_rect: [u32; 4],
    pub output_size: [u32; 2],
    pub yuv: Yuv,
    pub mirrored: bool,
    pub range: VideoRange,
    pub ready: Option<OwnedFd>,
    pub feedback: Arc<ImportFeedback>,
    ready_consumed: AtomicBool,
}

impl Decoded {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        source: Box<dyn DecodedSource>,
        coded_size: [u32; 2],
        visible_rect: [u32; 4],
        output_size: [u32; 2],
        yuv: Yuv,
        mirrored: bool,
        range: VideoRange,
        ready: Option<OwnedFd>,
        feedback: Arc<ImportFeedback>,
    ) -> Self {
        Self {
            source,
            coded_size,
            visible_rect,
            output_size,
            yuv,
            mirrored,
            range,
            ready,
            feedback,
            ready_consumed: AtomicBool::new(false),
        }
    }

    pub fn reject_import(&self, reason: impl FnOnce() -> String) {
        self.feedback.reject(reason);
    }

    pub fn clone_pending_ready(&self) -> Option<std::io::Result<OwnedFd>> {
        if self.ready_consumed.load(Ordering::Acquire) {
            return None;
        }
        self.ready.as_ref().map(OwnedFd::try_clone)
    }

    pub fn mark_ready_consumed(&self) {
        self.ready_consumed.store(true, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_report_only_the_first_import_failure_to_their_pool() {
        let fd = || std::fs::File::open("/dev/null").unwrap().into();
        let buffer = Arc::new(Buffer::new(
            1,
            BufferFormat::Rgba8Unorm,
            ExternalMemory::DmaBuf {
                modifier: 0,
                stride: 4,
                offset: 0,
            },
            fd(),
            1,
            1,
        ));
        let feedback = Arc::<ImportFeedback>::default();
        let first = Frame::new(buffer.clone(), Some(fd()), feedback.clone());
        let next = Frame::new(buffer.clone(), Some(fd()), feedback.clone());
        let other_feedback = Arc::<ImportFeedback>::default();
        let other = Frame::new(buffer, Some(fd()), other_feedback.clone());

        assert_eq!(feedback.failure(), None);
        first.reject_import(|| "sync import failed".into());
        next.reject_import(|| "buffer import failed".into());
        other.reject_import(|| "texture import failed".into());

        assert_eq!(feedback.failure(), Some("sync import failed"));
        assert_eq!(other_feedback.failure(), Some("texture import failed"));
    }

    #[test]
    fn screenshot_excludes_gpu_copy_until_readback_finishes() {
        let fd = || std::fs::File::open("/dev/null").unwrap().into();
        let buffer = Arc::new(Buffer::new(
            1,
            BufferFormat::Rgba8Unorm,
            ExternalMemory::DmaBuf {
                modifier: 0,
                stride: 4,
                offset: 0,
            },
            fd(),
            1,
            1,
        ));
        let frame = Arc::new(Frame::new(buffer, Some(fd()), Arc::default()));
        let gpu_use = frame.clone().try_gpu_use().unwrap();
        assert_eq!(frame.readback(Duration::ZERO, || ()), None);
        drop(gpu_use);
        assert_eq!(
            frame.readback(Duration::ZERO, || frame.clone().try_gpu_use().is_none()),
            Some(true),
        );
        assert!(frame.try_gpu_use().is_some());
    }
}
