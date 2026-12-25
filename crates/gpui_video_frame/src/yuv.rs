use crate::BgraImage;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Primaries {
    Bt709,
    Bt2020,
    Bt601_525,
    Bt601_625,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transfer {
    Bt1886,
    Pq,
    Hlg,
    Srgb,
    Gamma22,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Matrix {
    Bt709,
    Bt2020,
    Bt601,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Range {
    Limited,
    Full,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Hdr10 {
    pub mastering_primaries: [f32; 8],
    pub min_luma: f32,
    pub max_luma: f32,
    pub max_cll: f32,
    pub max_fall: f32,
}

#[derive(Clone, Copy, Debug)]
pub struct Color {
    pub primaries: Primaries,
    pub transfer: Transfer,
    pub matrix: Matrix,
    pub range: Range,
    pub chroma_offset: [f32; 2],
    pub hdr: Hdr10,
}

impl Color {
    pub fn supports(self, planes: Planes) -> bool {
        match self.transfer {
            Transfer::Pq => planes.is_ten_bit() && self.primaries == Primaries::Bt2020,
            Transfer::Hlg => self.primaries == Primaries::Bt2020,
            Transfer::Bt1886 | Transfer::Srgb | Transfer::Gamma22 => {
                self.primaries != Primaries::Bt2020
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Planes {
    EightBit,
    TenBit,
    Yuv420p,
    Yuv420p10,
}

#[derive(Clone, Copy, Debug)]
pub struct Yuv {
    pub color: Color,
    pub planes: Planes,
    pub pts: f64,
    pub generation: u64,
}

#[derive(Clone, Copy)]
pub struct Plane<'a> {
    pub data: &'a [u8],
    pub stride: usize,
    pub width: usize,
    pub height: usize,
}

pub enum CapturePlanes<'a> {
    BiPlanar([Plane<'a>; 2]),
    TriPlanar([Plane<'a>; 3]),
}

impl Planes {
    pub fn is_ten_bit(self) -> bool {
        matches!(self, Self::TenBit | Self::Yuv420p10)
    }

    pub fn is_three_plane(self) -> bool {
        matches!(self, Self::Yuv420p | Self::Yuv420p10)
    }

    pub fn texture_max(self) -> f32 {
        if self.is_ten_bit() { 65535. } else { 255. }
    }
}

impl Plane<'_> {
    fn component(&self, x: usize, y: usize, channel: usize, channels: usize, depth: Planes) -> f32 {
        let component = x * channels + channel;
        let row = y * self.stride;
        let value = if depth.is_ten_bit() {
            f32::from(u16::from_ne_bytes([
                self.data[row + 2 * component],
                self.data[row + 2 * component + 1],
            ]))
        } else {
            f32::from(self.data[row + component])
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

impl Yuv {
    pub fn conversion(self) -> [[f32; 4]; 3] {
        let (kr, kb) = match self.color.matrix {
            Matrix::Bt601 => (0.299, 0.114),
            Matrix::Bt709 => (0.2126, 0.0722),
            Matrix::Bt2020 => (0.2627, 0.0593),
        };
        let kg = 1. - kr - kb;
        let coefficients = [
            [1., 0., 2. * (1. - kr)],
            [1., -2. * kb * (1. - kb) / kg, -2. * kr * (1. - kr) / kg],
            [1., 2. * (1. - kb), 0.],
        ];
        let (shift, code_max) = match self.planes {
            Planes::EightBit | Planes::Yuv420p => (1., 255.),
            Planes::TenBit => (64., 1023.),
            Planes::Yuv420p10 => (1., 1023.),
        };
        let (y_min, y_span, chroma_neutral, chroma_span) = match self.color.range {
            Range::Limited => {
                let scale = if self.planes.is_ten_bit() { 4. } else { 1. };
                (16. * scale, 219. * scale, 128. * scale, 224. * scale)
            }
            Range::Full => (0., code_max, (code_max + 1.) / 2., code_max),
        };
        let y_scale = self.planes.texture_max() / (y_span * shift);
        let chroma_scale = self.planes.texture_max() / (chroma_span * shift);
        coefficients.map(|[y, cb, cr]| {
            [
                y * y_scale,
                cb * chroma_scale,
                cr * chroma_scale,
                -y_min / y_span - (cb + cr) * chroma_neutral / chroma_span,
            ]
        })
    }

    pub fn capture(
        self,
        planes: CapturePlanes<'_>,
        visible_rect: [u32; 4],
        [width, height]: [u32; 2],
    ) -> Result<BgraImage, String> {
        if width == 0 || height == 0 {
            return Err("视频帧尺寸无效".into());
        }
        let luma = match &planes {
            CapturePlanes::BiPlanar([y, _]) | CapturePlanes::TriPlanar([y, _, _]) => y,
        };
        let validate = |plane: &Plane<'_>, channels: usize| {
            let bytes = if self.planes.is_ten_bit() { 2 } else { 1 };
            let min_row = plane.width.saturating_mul(channels).saturating_mul(bytes);
            if plane.width == 0
                || plane.height == 0
                || plane.stride < min_row
                || plane.data.len()
                    < plane
                        .stride
                        .saturating_mul(plane.height.saturating_sub(1))
                        .saturating_add(min_row)
            {
                return Err("YUV 视频帧的平面无效".to_owned());
            }
            Ok(())
        };
        match &planes {
            CapturePlanes::BiPlanar([y, uv]) => {
                validate(y, 1)?;
                validate(uv, 2)?;
            }
            CapturePlanes::TriPlanar([y, u, v]) => {
                validate(y, 1)?;
                validate(u, 1)?;
                validate(v, 1)?;
            }
        }

        let [rx, ry, rw, rh] = visible_rect;
        let crop_x = (rx as usize).min(luma.width.saturating_sub(1)) as f32;
        let crop_y = (ry as usize).min(luma.height.saturating_sub(1)) as f32;
        let crop_w = if rw == 0 {
            luma.width as f32 - crop_x
        } else {
            (rw as f32).min(luma.width as f32 - crop_x).max(1.)
        };
        let crop_h = if rh == 0 {
            luma.height as f32 - crop_y
        } else {
            (rh as f32).min(luma.height as f32 - crop_y).max(1.)
        };

        let conversion = self.conversion();
        let tone = match self.color.transfer {
            Transfer::Pq => Some(HdrToSdr::new(self.color.hdr)),
            Transfer::Hlg => Some(HdrToSdr::new_hlg()),
            _ => None,
        };
        let [dx, dy] = self.color.chroma_offset;
        let mut image = image::RgbaImage::new(width, height);
        for (x, y, pixel) in image.enumerate_pixels_mut() {
            let u = (crop_x + (x as f32 + 0.5) * crop_w / width as f32) / luma.width as f32;
            let v = (crop_y + (y as f32 + 0.5) * crop_h / height as f32) / luma.height as f32;
            let luma_pos = [u * luma.width as f32 - 0.5, v * luma.height as f32 - 0.5];
            let cu = u - dx / luma.width as f32;
            let cv = v - dy / luma.height as f32;
            let (cb, cr) = match &planes {
                CapturePlanes::BiPlanar([_, uv]) => {
                    let pos = [cu * uv.width as f32 - 0.5, cv * uv.height as f32 - 0.5];
                    (
                        uv.sample(pos, 0, 2, self.planes),
                        uv.sample(pos, 1, 2, self.planes),
                    )
                }
                CapturePlanes::TriPlanar([_, pu, pv]) => {
                    let u_pos = [cu * pu.width as f32 - 0.5, cv * pu.height as f32 - 0.5];
                    let v_pos = [cu * pv.width as f32 - 0.5, cv * pv.height as f32 - 0.5];
                    (
                        pu.sample(u_pos, 0, 1, self.planes),
                        pv.sample(v_pos, 0, 1, self.planes),
                    )
                }
            };
            let signal = [luma.sample(luma_pos, 0, 1, self.planes), cb, cr, 1.];
            let mut rgb = conversion.map(|row| {
                row[0] * signal[0] + row[1] * signal[1] + row[2] * signal[2] + row[3] * signal[3]
            });
            if let Some(tone) = tone {
                rgb = tone.map(rgb);
            }
            let [r, g, b] = rgb.map(quantize);
            *pixel = image::Rgba([b, g, r, 255]);
        }
        Ok(BgraImage::from_bgra(image))
    }
}

pub const HDR_LUT_EDGE: usize = 65;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum HdrKind {
    Pq(u16),
    Hlg,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HdrToSdr(HdrKind);

impl Default for HdrToSdr {
    fn default() -> Self {
        Self(HdrKind::Pq(1000))
    }
}

impl HdrToSdr {
    pub fn new(hdr: Hdr10) -> Self {
        let peak = [hdr.max_luma, hdr.max_cll]
            .into_iter()
            .find(|nits| nits.is_finite() && *nits > 0.)
            .unwrap_or(10_000.);
        Self(HdrKind::Pq(peak.clamp(203., 10_000.).round() as u16))
    }

    pub fn new_hlg() -> Self {
        Self(HdrKind::Hlg)
    }

    pub fn lut(self) -> Vec<u8> {
        let mut data = Vec::with_capacity(HDR_LUT_EDGE.pow(3) * 4);
        let last = (HDR_LUT_EDGE - 1) as f32;
        match self.0 {
            HdrKind::Pq(peak_nits) => {
                let linear = (0..HDR_LUT_EDGE)
                    .map(|index| linearize_pq(peak_nits, index as f32 / last))
                    .collect::<Vec<_>>();
                for blue in &linear {
                    for green in &linear {
                        for red in &linear {
                            let output = map_linear([*red, *green, *blue]);
                            data.extend(output.map(quantize));
                            data.push(255);
                        }
                    }
                }
            }
            HdrKind::Hlg => {
                let scene = (0..HDR_LUT_EDGE)
                    .map(|index| hlg_inverse_oetf(index as f32 / last))
                    .collect::<Vec<_>>();
                for &b in &scene {
                    for &g in &scene {
                        for &r in &scene {
                            let linear_bt2020 = hlg_ootf([r, g, b]);
                            let pq = linear_bt2020.map(linear_to_pq);
                            let values = pq.map(|v| linearize_pq(1000, v));
                            let output = map_linear(values);
                            data.extend(output.map(quantize));
                            data.push(255);
                        }
                    }
                }
            }
        }
        data
    }

    pub fn map(self, rgb: [f32; 3]) -> [f32; 3] {
        match self.0 {
            HdrKind::Pq(peak_nits) => {
                map_linear(rgb.map(|x| linearize_pq(peak_nits, x.clamp(0., 1.))))
            }
            HdrKind::Hlg => {
                let scene = rgb.map(|x| hlg_inverse_oetf(x.clamp(0., 1.)));
                let linear_bt2020 = hlg_ootf(scene);
                let values = linear_bt2020.map(|v| linearize_pq(1000, linear_to_pq(v)));
                map_linear(values)
            }
        }
    }

    pub fn bgra(self, rgb: [f32; 3]) -> [u8; 4] {
        let [r, g, b] = self.map(rgb).map(quantize);
        [b, g, r, 255]
    }
}

fn linearize_pq(peak_nits: u16, value: f32) -> (f32, f32) {
    let peak = f32::from(peak_nits) / REFERENCE_WHITE;
    let signal = pq_to_linear(value).min(peak);
    let peak_pq = linear_to_pq(peak);
    let relative = value.min(peak_pq) / peak_pq;
    let target = linear_to_pq(1.) / peak_pq;
    let knee = 1.5 * target - 0.5;
    let mapped = if relative > knee && knee < 1. {
        let t = (relative - knee) / (1. - knee);
        let t2 = t * t;
        let t3 = t2 * t;
        (2. * t3 - 3. * t2 + 1.) * knee
            + (t3 - 2. * t2 + t) * (1. - knee)
            + (-2. * t3 + 3. * t2) * target
    } else {
        relative
    };
    (signal, pq_to_linear(mapped * peak_pq))
}

fn map_linear(values: [(f32, f32); 3]) -> [f32; 3] {
    let (unmapped_peak, peak) = values
        .into_iter()
        .max_by(|a, b| a.0.total_cmp(&b.0))
        .unwrap_or_default();
    let scale = if unmapped_peak > 0. {
        peak / unmapped_peak
    } else {
        0.
    };
    let blend = 0.9 * (((peak - 0.18).max(1e-6) / peak.max(1.)) / 0.9).powf(0.2);
    let [r, g, b] =
        values.map(|(signal, mapped)| signal * scale * (1. - blend) + mapped * blend);
    let mut rgb = [
        1.660491 * r - 0.587641 * g - 0.072850 * b,
        -0.12455 * r + 1.1329 * g - 0.008349 * b,
        -0.018151 * r - 0.100579 * g + 1.11873 * b,
    ];
    let minimum = rgb.into_iter().fold(f32::INFINITY, f32::min);
    if minimum < 0. {
        let luma = 0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2];
        let amount = (minimum / (minimum - luma)).clamp(0., 1.);
        rgb = rgb.map(|component| component * (1. - amount) + luma * amount);
    }
    let maximum = rgb.into_iter().fold(1., f32::max);
    rgb.map(|component| (component / maximum).clamp(0., 1.).powf(1. / 2.2))
}

const REFERENCE_WHITE: f32 = 203.;
const PQ_PEAK: f32 = 10_000.;
const PQ_M1: f32 = 2610. / 16384.;
const PQ_M2: f32 = 2523. / 32.;
const PQ_C1: f32 = 3424. / 4096.;
const PQ_C2: f32 = 2413. / 128.;
const PQ_C3: f32 = 2392. / 128.;
const HLG_A: f32 = 0.17883277;
const HLG_B: f32 = 0.28466892;
const HLG_C: f32 = 0.55991073;

fn pq_to_linear(value: f32) -> f32 {
    let p = value.powf(1. / PQ_M2);
    ((p - PQ_C1).max(0.) / (PQ_C2 - PQ_C3 * p)).powf(1. / PQ_M1) * (PQ_PEAK / REFERENCE_WHITE)
}

fn linear_to_pq(value: f32) -> f32 {
    let p = (value * (REFERENCE_WHITE / PQ_PEAK)).powf(PQ_M1);
    ((PQ_C1 + PQ_C2 * p) / (1. + PQ_C3 * p)).powf(PQ_M2)
}

fn hlg_inverse_oetf(e: f32) -> f32 {
    if e <= 0.5 {
        e * e / 3.
    } else {
        (((e - HLG_C) / HLG_A).exp() + HLG_B) / 12.
    }
}

fn hlg_ootf(scene: [f32; 3]) -> [f32; 3] {
    let y = (0.2627 * scene[0] + 0.6780 * scene[1] + 0.0593 * scene[2]).max(0.);
    if y <= 0. {
        return [0.; 3];
    }
    let gain = y.powf(0.2) * (1000. / REFERENCE_WHITE);
    scene.map(|c| c * gain)
}

pub(super) fn quantize(value: f32) -> u8 {
    (value.clamp(0., 1.) * 255.).round() as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    const HDR10: Hdr10 = Hdr10 {
        mastering_primaries: [0.; 8],
        min_luma: 0.005,
        max_luma: 1_000.,
        max_cll: 0.,
        max_fall: 0.,
    };

    #[test]
    fn neutral_code_endpoints_match_signal_range() {
        for (planes, range, black, white, neutral, shift) in [
            (Planes::EightBit, Range::Limited, 16., 235., 128., 1.),
            (Planes::EightBit, Range::Full, 0., 255., 128., 1.),
            (Planes::Yuv420p, Range::Limited, 16., 235., 128., 1.),
            (Planes::Yuv420p, Range::Full, 0., 255., 128., 1.),
            (Planes::TenBit, Range::Limited, 64., 940., 512., 64.),
            (Planes::TenBit, Range::Full, 0., 1023., 512., 64.),
            (Planes::Yuv420p10, Range::Limited, 64., 940., 512., 1.),
            (Planes::Yuv420p10, Range::Full, 0., 1023., 512., 1.),
        ] {
            let conversion = Yuv {
                color: Color {
                    primaries: Primaries::Bt709,
                    transfer: Transfer::Bt1886,
                    matrix: Matrix::Bt709,
                    range,
                    chroma_offset: [0.; 2],
                    hdr: HDR10,
                },
                planes,
                pts: 0.,
                generation: 0,
            }
            .conversion();
            let normalize = shift / planes.texture_max();
            for [y, cb, cr, bias] in conversion {
                let chroma = (cb + cr) * neutral * normalize + bias;
                assert!((y * black * normalize + chroma).abs() < 1e-5);
                assert!((y * white * normalize + chroma - 1.).abs() < 1e-5);
            }
        }
    }

    #[test]
    fn hdr_tone_curve_preserves_neutral_black_and_orders_highlights() {
        let tone = HdrToSdr::new(HDR10);
        assert_eq!(tone.map([0.; 3]), [0.; 3]);
        let mid = tone.map([linear_to_pq(100. / REFERENCE_WHITE); 3]);
        let bright = tone.map([linear_to_pq(400. / REFERENCE_WHITE); 3]);
        let peak = tone.map([linear_to_pq(1_000. / REFERENCE_WHITE); 3]);
        for channel in 0..3 {
            assert!(0. < mid[channel] && mid[channel] < bright[channel]);
            assert!(bright[channel] < peak[channel] && peak[channel] <= 1.);
            assert!((mid[channel] - mid[0]).abs() < 1e-5);
        }

        let hlg = HdrToSdr::new_hlg();
        assert_eq!(hlg.map([0.; 3]), [0.; 3]);
        let hlg_mid = hlg.map([0.5; 3]);
        let hlg_peak = hlg.map([1.0; 3]);
        for channel in 0..3 {
            assert!(0. < hlg_mid[channel] && hlg_mid[channel] < hlg_peak[channel]);
            assert!(hlg_peak[channel] <= 1.);
        }
    }
}
