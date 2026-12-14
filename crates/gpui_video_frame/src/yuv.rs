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

#[derive(Clone, Copy, Debug)]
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Planes {
    EightBit,
    TenBit,
}

#[derive(Clone, Copy, Debug)]
pub struct Yuv {
    pub color: Color,
    pub planes: Planes,
    pub pts: f64,
    pub generation: u64,
}

impl Planes {
    pub fn texture_max(self) -> f32 {
        match self {
            Self::EightBit => 255.,
            Self::TenBit => 65535.,
        }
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
            Planes::EightBit => (1., 255.),
            Planes::TenBit => (64., 1023.),
        };
        let (y_min, y_span, chroma_neutral, chroma_span) = match self.color.range {
            Range::Limited => {
                let scale = if self.planes == Planes::EightBit {
                    1.
                } else {
                    4.
                };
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
}

pub const HDR_LUT_EDGE: usize = 65;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HdrToSdr(u16);

impl Default for HdrToSdr {
    fn default() -> Self {
        Self(1000)
    }
}

impl HdrToSdr {
    pub fn new(hdr: Hdr10) -> Self {
        let peak = [hdr.max_luma, hdr.max_cll]
            .into_iter()
            .find(|nits| nits.is_finite() && *nits > 0.)
            .unwrap_or(10_000.);
        Self(peak.clamp(203., 10_000.).round() as u16)
    }

    pub fn lut(self) -> Vec<u8> {
        let mut data = Vec::with_capacity(HDR_LUT_EDGE.pow(3) * 4);
        let last = (HDR_LUT_EDGE - 1) as f32;
        let linear = (0..HDR_LUT_EDGE)
            .map(|index| self.linearize(index as f32 / last))
            .collect::<Vec<_>>();
        for blue in &linear {
            for green in &linear {
                for red in &linear {
                    let output = self.map_linear([*red, *green, *blue]);
                    data.extend(output.map(quantize));
                    data.push(255);
                }
            }
        }
        data
    }

    pub fn map(self, rgb: [f32; 3]) -> [f32; 3] {
        self.map_linear(rgb.map(|x| self.linearize(x.clamp(0., 1.))))
    }

    fn linearize(self, value: f32) -> (f32, f32) {
        let peak = f32::from(self.0) / REFERENCE_WHITE;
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

    fn map_linear(self, values: [(f32, f32); 3]) -> [f32; 3] {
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
}

const REFERENCE_WHITE: f32 = 203.;
const PQ_PEAK: f32 = 10_000.;
const PQ_M1: f32 = 2610. / 16384.;
const PQ_M2: f32 = 2523. / 32.;
const PQ_C1: f32 = 3424. / 4096.;
const PQ_C2: f32 = 2413. / 128.;
const PQ_C3: f32 = 2392. / 128.;

fn pq_to_linear(value: f32) -> f32 {
    let p = value.powf(1. / PQ_M2);
    ((p - PQ_C1).max(0.) / (PQ_C2 - PQ_C3 * p)).powf(1. / PQ_M1) * (PQ_PEAK / REFERENCE_WHITE)
}

fn linear_to_pq(value: f32) -> f32 {
    let p = (value * (REFERENCE_WHITE / PQ_PEAK)).powf(PQ_M1);
    ((PQ_C1 + PQ_C2 * p) / (1. + PQ_C3 * p)).powf(PQ_M2)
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
        for (planes, range, black, white, neutral) in [
            (Planes::EightBit, Range::Limited, 16., 235., 128.),
            (Planes::EightBit, Range::Full, 0., 255., 128.),
            (Planes::TenBit, Range::Limited, 64., 940., 512.),
            (Planes::TenBit, Range::Full, 0., 1023., 512.),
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
            let normalize = if planes == Planes::TenBit { 64. } else { 1. } / planes.texture_max();
            for [y, cb, cr, bias] in conversion {
                let chroma = (cb + cr) * neutral * normalize + bias;
                assert!((y * black * normalize + chroma).abs() < 1e-6);
                assert!((y * white * normalize + chroma - 1.).abs() < 1e-6);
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
    }
}
