use crate::yuv;

pub use yuv::{
    Color, HDR_LUT_EDGE, Hdr10, HdrToSdr, Matrix, Planes, Primaries, Range, Transfer, Yuv,
};

use std::{
    slice,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use objc2_core_foundation::CFRetained;
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetBaseAddressOfPlane,
    CVPixelBufferGetBytesPerRow, CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferGetHeight,
    CVPixelBufferGetHeightOfPlane, CVPixelBufferGetPixelFormatType, CVPixelBufferGetPlaneCount,
    CVPixelBufferGetWidth, CVPixelBufferGetWidthOfPlane, CVPixelBufferLockBaseAddress,
    CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress, kCVReturnSuccess,
};

use crate::{BgraImage, ImportFeedback};

#[derive(Debug)]
pub struct Frame {
    image_buffer: CFRetained<CVPixelBuffer>,
    feedback: Arc<ImportFeedback>,
    yuv: Option<Yuv>,
    sdr_to_hdr: AtomicBool,
}

unsafe impl Send for Frame {}
unsafe impl Sync for Frame {}

impl Frame {
    pub fn new(image_buffer: CFRetained<CVPixelBuffer>, feedback: Arc<ImportFeedback>) -> Self {
        Self {
            image_buffer,
            feedback,
            yuv: None,
            sdr_to_hdr: AtomicBool::new(false),
        }
    }

    pub fn new_yuv(
        image_buffer: CFRetained<CVPixelBuffer>,
        color: Color,
        pts: f64,
        generation: u64,
        feedback: Arc<ImportFeedback>,
    ) -> Option<Self> {
        let (planes, range) = match CVPixelBufferGetPixelFormatType(&image_buffer) {
            objc2_core_video::kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange => {
                (Planes::EightBit, Range::Limited)
            }
            objc2_core_video::kCVPixelFormatType_420YpCbCr8BiPlanarFullRange => {
                (Planes::EightBit, Range::Full)
            }
            objc2_core_video::kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange => {
                (Planes::TenBit, Range::Limited)
            }
            objc2_core_video::kCVPixelFormatType_420YpCbCr10BiPlanarFullRange => {
                (Planes::TenBit, Range::Full)
            }
            _ => return None,
        };
        if color.range != range || CVPixelBufferGetPlaneCount(&image_buffer) != 2 {
            return None;
        }
        let supported = match color.transfer {
            Transfer::Pq => planes == Planes::TenBit && color.primaries == Primaries::Bt2020,
            Transfer::Hlg => false,
            Transfer::Bt1886 | Transfer::Srgb | Transfer::Gamma22 => {
                color.primaries != Primaries::Bt2020
            }
        };
        if !supported {
            return None;
        }
        let yuv = Yuv {
            color,
            pts,
            generation,
            planes,
        };
        Some(Self {
            image_buffer,
            feedback,
            yuv: Some(yuv),
            sdr_to_hdr: AtomicBool::new(false),
        })
    }

    pub fn packed_pq(&self) -> bool {
        self.yuv.is_none()
            && CVPixelBufferGetPixelFormatType(&self.image_buffer)
                == objc2_core_video::kCVPixelFormatType_ARGB2101010LEPacked
    }

    pub fn set_sdr_to_hdr(&self, enabled: bool) {
        if self
            .yuv
            .is_none_or(|yuv| yuv.color.transfer != Transfer::Pq)
            && !self.packed_pq()
        {
            self.sdr_to_hdr.store(enabled, Ordering::Relaxed);
        }
    }

    pub fn sdr_to_hdr(&self) -> bool {
        self.sdr_to_hdr.load(Ordering::Relaxed)
    }

    pub fn yuv(&self) -> Option<Yuv> {
        self.yuv
    }

    pub fn image_buffer(&self) -> &CFRetained<CVPixelBuffer> {
        &self.image_buffer
    }

    pub fn size(&self) -> [u32; 2] {
        [
            CVPixelBufferGetWidth(&self.image_buffer) as u32,
            CVPixelBufferGetHeight(&self.image_buffer) as u32,
        ]
    }

    pub fn reject_import(&self, reason: impl FnOnce() -> String) {
        self.feedback.reject(reason);
    }

    pub fn capture(&self) -> Result<BgraImage, String> {
        self.capture_within(self.size())
    }

    pub fn capture_within(&self, [max_width, max_height]: [u32; 2]) -> Result<BgraImage, String> {
        let [width, height] = self.size();
        if width == 0 || height == 0 || max_width == 0 || max_height == 0 {
            return Err("视频帧尺寸无效".into());
        }
        let ratio = (f64::from(max_width) / f64::from(width))
            .min(f64::from(max_height) / f64::from(height))
            .min(1.);
        let output_width = ((f64::from(width) * ratio).round() as u32).max(1);
        let output_height = ((f64::from(height) * ratio).round() as u32).max(1);
        if let Some(yuv) = self.yuv {
            return self.capture_yuv(yuv, [output_width, output_height]);
        }
        let buffer = &self.image_buffer;
        let lock = CVPixelBufferLockFlags::ReadOnly;
        let status = unsafe { CVPixelBufferLockBaseAddress(buffer, lock) };
        if status != kCVReturnSuccess {
            return Err(format!("无法读取 CoreVideo 视频帧（{status}）"));
        }
        let stride = CVPixelBufferGetBytesPerRow(buffer);
        let base = CVPixelBufferGetBaseAddress(buffer).cast::<u8>();
        let mut image = image::RgbaImage::new(output_width, output_height);
        let row_bytes = width as usize * 4;
        let readable = !base.is_null() && stride >= row_bytes;
        if readable {
            let output_row_bytes = output_width as usize * 4;
            for (row, output) in image
                .as_mut()
                .chunks_exact_mut(output_row_bytes)
                .enumerate()
            {
                let source_y = row * height as usize / output_height as usize;
                let input =
                    unsafe { slice::from_raw_parts(base.add(source_y * stride), row_bytes) };
                if self.packed_pq() {
                    for (column, pixel) in output.chunks_exact_mut(4).enumerate() {
                        let i = column * width as usize / output_width as usize * 4;
                        let value = u32::from_le_bytes([
                            input[i],
                            input[i + 1],
                            input[i + 2],
                            input[i + 3],
                        ]);
                        let rgb =
                            [20, 10, 0].map(|shift| ((value >> shift) & 1023_u32) as f32 / 1023.);
                        pixel.copy_from_slice(&crate::pq_to_bgra(rgb));
                    }
                } else if output_width == width {
                    output.copy_from_slice(input);
                    for alpha in output.iter_mut().skip(3).step_by(4) {
                        *alpha = 255;
                    }
                } else {
                    for (column, pixel) in output.chunks_exact_mut(4).enumerate() {
                        let offset = column * width as usize / output_width as usize * 4;
                        pixel.copy_from_slice(&[
                            input[offset],
                            input[offset + 1],
                            input[offset + 2],
                            255,
                        ]);
                    }
                }
            }
        }
        let status = unsafe { CVPixelBufferUnlockBaseAddress(buffer, lock) };
        if !readable || status != kCVReturnSuccess {
            return Err(format!("无法读取 CoreVideo 视频帧（{status}）"));
        }
        Ok(BgraImage::from_bgra(image))
    }

    fn capture_yuv(&self, yuv: Yuv, output: [u32; 2]) -> Result<BgraImage, String> {
        let buffer = &self.image_buffer;
        let flags = CVPixelBufferLockFlags::ReadOnly;
        let status = unsafe { CVPixelBufferLockBaseAddress(buffer, flags) };
        if status != kCVReturnSuccess {
            return Err(format!("无法读取 CoreVideo 视频帧（{status}）"));
        }
        let result = yuv_image(buffer, yuv, output);
        let status = unsafe { CVPixelBufferUnlockBaseAddress(buffer, flags) };
        if status != kCVReturnSuccess {
            return Err(format!("无法释放 CoreVideo 视频帧读取锁（{status}）"));
        }
        result
    }
}

struct Plane<'a> {
    data: &'a [u8],
    stride: usize,
    width: usize,
    height: usize,
}

impl Plane<'_> {
    fn component(&self, x: usize, y: usize, channel: usize, channels: usize, depth: Planes) -> f32 {
        let component = x * channels + channel;
        let row = y * self.stride;
        let value = match depth {
            Planes::EightBit | Planes::Yuv420p => f32::from(self.data[row + component]),
            Planes::TenBit | Planes::Yuv420p10 => f32::from(u16::from_ne_bytes([
                self.data[row + 2 * component],
                self.data[row + 2 * component + 1],
            ])),
        };
        value / depth.texture_max()
    }

    fn sample(&self, position: [f32; 2], channel: usize, channels: usize, depth: Planes) -> f32 {
        let x = position[0].clamp(0., (self.width - 1) as f32);
        let y = position[1].clamp(0., (self.height - 1) as f32);
        let x0 = x as usize;
        let y0 = y as usize;
        let x1 = (x0 + 1).min(self.width - 1);
        let y1 = (y0 + 1).min(self.height - 1);
        let f = x.fract();
        let top = self.component(x0, y0, channel, channels, depth) * (1. - f)
            + self.component(x1, y0, channel, channels, depth) * f;
        let bottom = self.component(x0, y1, channel, channels, depth) * (1. - f)
            + self.component(x1, y1, channel, channels, depth) * f;
        top * (1. - y.fract()) + bottom * y.fract()
    }
}

fn yuv_image(
    buffer: &CVPixelBuffer,
    yuv: Yuv,
    [width, height]: [u32; 2],
) -> Result<BgraImage, String> {
    let plane = |index, channels| {
        let stride = CVPixelBufferGetBytesPerRowOfPlane(buffer, index);
        let width = CVPixelBufferGetWidthOfPlane(buffer, index);
        let height = CVPixelBufferGetHeightOfPlane(buffer, index);
        let base = CVPixelBufferGetBaseAddressOfPlane(buffer, index).cast::<u8>();
        let bytes = if yuv.planes == Planes::EightBit { 1 } else { 2 };
        if width == 0 || height == 0 || base.is_null() || stride < width * channels * bytes {
            return Err("YUV 视频帧的平面无效".to_owned());
        }
        let data = unsafe { slice::from_raw_parts(base, stride * height) };
        Ok(Plane {
            data,
            stride,
            width,
            height,
        })
    };
    let luma = plane(0, 1)?;
    let chroma = plane(1, 2)?;
    let conversion = yuv.conversion();
    let tone = (yuv.color.transfer == Transfer::Pq).then(|| HdrToSdr::new(yuv.color.hdr));
    let mut image = image::RgbaImage::new(width, height);
    for (x, y, pixel) in image.enumerate_pixels_mut() {
        let u = (x as f32 + 0.5) / width as f32;
        let v = (y as f32 + 0.5) / height as f32;
        let luma_position = [u * luma.width as f32 - 0.5, v * luma.height as f32 - 0.5];
        let [dx, dy] = yuv.color.chroma_offset;
        let chroma_position = [
            (u - dx / luma.width as f32) * chroma.width as f32 - 0.5,
            (v - dy / luma.height as f32) * chroma.height as f32 - 0.5,
        ];
        let signal = [
            luma.sample(luma_position, 0, 1, yuv.planes),
            chroma.sample(chroma_position, 0, 2, yuv.planes),
            chroma.sample(chroma_position, 1, 2, yuv.planes),
        ];
        let rgb = conversion
            .map(|[y, cb, cr, bias]| y * signal[0] + cb * signal[1] + cr * signal[2] + bias);
        let [r, g, b] = tone.map_or(rgb, |tone| tone.map(rgb)).map(yuv::quantize);
        *pixel = image::Rgba([b, g, r, 255]);
    }
    Ok(BgraImage::from_bgra(image))
}
