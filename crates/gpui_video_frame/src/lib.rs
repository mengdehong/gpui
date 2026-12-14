#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(target_os = "windows")]
pub mod windows;

use image::RgbaImage;
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
use std::sync::Arc;
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VideoRange {
    #[default]
    Sdr,
    Pq,
    Expand,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Presentation {
    pub range: VideoRange,
    pub sharpen: bool,
}

#[derive(Clone)]
pub enum Target {
    #[cfg(target_os = "linux")]
    DmaBuf(linux::Target),
    #[cfg(target_os = "macos")]
    CoreVideo,
    #[cfg(target_os = "windows")]
    D3d11(windows::Target),
}

#[derive(Clone)]
pub enum SharedFrame {
    #[cfg(target_os = "linux")]
    DmaBuf(Arc<linux::Frame>),
    #[cfg(target_os = "macos")]
    CoreVideo(Arc<macos::Frame>),
    #[cfg(target_os = "windows")]
    D3d11(Arc<windows::Frame>),
}

impl SharedFrame {
    pub fn reject_import(&self, _reason: impl FnOnce() -> String) {
        match *self {
            #[cfg(target_os = "linux")]
            Self::DmaBuf(ref frame) => frame.reject_import(_reason),
            #[cfg(target_os = "macos")]
            Self::CoreVideo(ref frame) => frame.reject_import(_reason),
            #[cfg(target_os = "windows")]
            Self::D3d11(ref frame) => frame.reject_import(_reason),
        }
    }

    pub fn size(&self) -> [u32; 2] {
        match *self {
            #[cfg(target_os = "linux")]
            Self::DmaBuf(ref frame) => [frame.buffer.width, frame.buffer.height],
            #[cfg(target_os = "macos")]
            Self::CoreVideo(ref frame) => frame.size(),
            #[cfg(target_os = "windows")]
            Self::D3d11(ref frame) => frame.size(),
        }
    }
}

#[derive(Debug, Default)]
pub struct ImportFeedback(OnceLock<String>);

impl ImportFeedback {
    pub fn failure(&self) -> Option<&str> {
        self.0.get().map(String::as_str)
    }

    pub fn reject(&self, reason: impl FnOnce() -> String) {
        self.0.get_or_init(reason);
    }
}

pub struct BgraImage(RgbaImage);

impl BgraImage {
    pub fn from_bgra(image: RgbaImage) -> Self {
        Self(image)
    }

    pub fn into_bgra(self) -> RgbaImage {
        self.0
    }

    pub fn into_rgba(mut self) -> RgbaImage {
        for pixel in self.0.pixels_mut() {
            pixel.0.swap(0, 2);
        }
        self.0
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod yuv;

pub fn pq_to_bgra(rgb: [f32; 3]) -> [u8; 4] {
    let [r, g, b] = yuv::HdrToSdr::default().map(rgb).map(yuv::quantize);
    [b, g, r, 255]
}
