//! Experimental NVIDIA Image Scaling 1.0.3 host configuration (SDR).
//! The formulas are translated from the pinned MIT NVIDIA NIS_Config.h;
//! original source and attribution are in third_party/nis/.
use super::*;
include!(concat!(env!("OUT_DIR"), "/nis_coefficients.rs"));

pub(crate) const COEFFICIENT_BYTES: usize = 1024 * 4;
pub(crate) const SHARED_BYTES: u32 = 22 * 1024; // conservative alignment allowance
pub(crate) const LOCAL_SIZE: u32 = 128;

/// NIS SDR input/output geometry. Fit only, scale range [1x,2x] per axis.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NisConfig {
    pub(crate) geometry: Config,
    pub(crate) words: [u32; 28],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NisMemoryEstimate {
    pub rgb: MemoryEstimate,
    pub coefficient_host_bytes: usize,
}
impl NisMemoryEstimate {
    pub fn total_bytes(self) -> usize {
        self.rgb
            .total_bytes()
            .saturating_add(self.coefficient_host_bytes)
    }
    /// Conservative base-buffer checks; workgroup limits are checked again
    /// on the actual device in the experimental constructor.
    pub fn supports_device(self, device: &DeviceInfo) -> bool {
        let mut logical = self.rgb;
        logical.input_rgb_bytes = logical
            .input_rgb_bytes
            .saturating_add(self.coefficient_host_bytes);
        device.supports_estimate(logical)
    }
}

impl NisConfig {
    pub fn new(input: (u32, u32), output: (u32, u32), sharpness: f32) -> Result<Self, Error> {
        if !sharpness.is_finite() || !(0.0..=1.0).contains(&sharpness) {
            return Err(Error::Sharpness);
        }
        let geometry = Config::new(input, output, Filter::Nearest, Layout::Fit, 0)?;
        let [x, y, rw, rh] = geometry.viewport();
        let (w, h) = input;
        let (ow, oh) = output;
        if rw < w || rh < h || rw > 2 * w || rh > 2 * h {
            return Err(Error::Dimensions);
        }
        // Exact SDR NVScalerUpdateConfig formulas and order of operations.
        let slider = sharpness - 0.5;
        let (max_scale, min_scale, limit_scale) = if slider >= 0.0 {
            (1.25, 1.25, 1.25)
        } else {
            (1.75, 1.0, 1.0)
        };
        let strength_min = (0.4f32 + slider * min_scale * 1.2).max(0.0);
        let strength_max = 1.6f32 + slider * max_scale * 1.8;
        let limit_min = (0.14f32 + slider * limit_scale * 0.32).max(0.1);
        let limit_max = 0.5f32 + slider * limit_scale * 0.6;
        let floats = [
            2.0 * 1127.0 / 1024.0,
            64.0 / 1024.0,
            2.0,
            1.0 / (10.0 - 2.0),
            1.0,
            1.0 / 255.0,
            0.45,
            1.0 / (0.9f32 - 0.45),
            strength_min,
            strength_max - strength_min,
            limit_min,
            limit_max - limit_min,
            w as f32 / rw as f32,
            h as f32 / rh as f32,
            1.0 / ow as f32,
            1.0 / oh as f32,
            1.0 / w as f32,
            1.0 / h as f32,
        ];
        let mut words = [0; 28];
        words[..18].copy_from_slice(&floats.map(f32::to_bits));
        words[18..26].copy_from_slice(&[0, 0, w, h, x, y, rw, rh]);
        // Original SDK reserved words are used only by the Frost SSBO
        // wrapper's bounded absolute RGB8 output addressing.
        words[26] = (ow as f32).to_bits();
        words[27] = (oh as f32).to_bits();
        Ok(Self { geometry, words })
    }
    pub fn input_len(self) -> usize {
        self.geometry.input_len()
    }
    pub fn output_len(self) -> usize {
        self.geometry.output_len()
    }
    pub fn viewport(self) -> [u32; 4] {
        self.geometry.viewport()
    }
    /// Work groups cover complete 32x24 blocks; shader guard clips the last.
    pub fn groups(self) -> [u32; 2] {
        let [_, _, rw, rh] = self.viewport();
        [rw.div_ceil(32), rh.div_ceil(24)]
    }
    pub fn estimate(self) -> NisMemoryEstimate {
        NisMemoryEstimate {
            rgb: self.geometry.estimate(),
            coefficient_host_bytes: COEFFICIENT_BYTES,
        }
    }
}

/// Actual official NIS GPU candidate. Not enabled in production until real
/// Vulkan fixture validation. No fallback to a different algorithm.
pub struct NisScaler {
    config: NisConfig,
    inner: Scaler,
}
impl NisScaler {
    pub fn new(config: NisConfig, device_index: usize) -> Result<Self, Error> {
        // The integration test verifies a normal artifact returns before
        // creating a Vulkan instance, even given an invalid device index.
        if !cfg!(test) {
            return Err(Error::Unsupported);
        }
        Ok(Self {
            config,
            inner: Scaler::new_nis(config, gpu::Selection::FixtureIndex(device_index))?,
        })
    }
    /// Exact pin for isolated GPU fixtures only. NIS remains gated in
    /// production until its independent image-quality validation.
    pub fn new_on(config: NisConfig, key: DeviceKey) -> Result<Self, Error> {
        if !cfg!(test) {
            return Err(Error::Unsupported);
        }
        Ok(Self {
            config,
            inner: Scaler::new_nis(config, gpu::Selection::Pinned(key))?,
        })
    }
    pub fn config(&self) -> NisConfig {
        self.config
    }
    pub fn device_key(&self) -> Option<DeviceKey> {
        self.inner.device_key()
    }

    pub fn render(&mut self, input: &[u8], output: &mut [u8]) -> Result<(), Error> {
        self.inner.render(input, output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn matches_pinned_official_cpp_config_bits() {
        // Captured from NVScalerUpdateConfig in the unmodified official
        // NIS_Config.h (GL-independent C++ reference, no GPU use).
        let qhd_tail = [
            0x3f400000, 0x3f400000, 0x39cccccd, 0x3a360b61, 0x3a088889, 0x3a72b9d6, 0, 0, 1920,
            1080, 0, 0, 2560, 1440,
        ];
        let base = [
            0x400ce000, 0x3d800000, 0x40000000, 0x3e000000, 0x3f800000, 0x3b808081, 0x3ee66666,
            0x400e38e4,
        ];
        for (sharp, reference) in [
            (0., [0, 0x3ccccd00, 0x3dcccccd, 0x3dcccccb]),
            (0.5, [0x3ecccccd, 0x3f99999a, 0x3e0f5c29, 0x3eb851ec]),
            (1., [0x3f933333, 0x3fc99999, 0x3eae147a, 0x3f08f5c3]),
        ] {
            let config = NisConfig::new((1920, 1080), (2560, 1440), sharp).unwrap();
            assert_eq!(config.words[..8], base);
            assert_eq!(config.words[8..12], reference);
            assert_eq!(config.words[12..26], qhd_tail);
        }
        let config = NisConfig::new((800, 600), (1280, 720), 0.37).unwrap();
        assert_eq!(config.words[..8], base);
        assert_eq!(
            config.words[8..12],
            [0x3e79db23, 0x3f724dd3, 0x3dcccccd, 0x3ea4dd2f]
        );
        assert_eq!(
            config.words[12..26],
            [
                0x3f555555, 0x3f555555, 0x3a4ccccd, 0x3ab60b61, 0x3aa3d70a, 0x3ada740e, 0, 0, 800,
                600, 160, 0, 960, 720
            ]
        );
    }
    #[test]
    fn native_and_2x_limits_fit_and_partial_tile_store() {
        assert_eq!(
            NisConfig::new((7, 5), (15, 12), 0.5),
            Err(Error::Dimensions)
        );
        assert_eq!(NisConfig::new((7, 5), (6, 4), 0.5), Err(Error::Dimensions));
        assert_eq!(
            NisConfig::new((7, 5), (8, 7), f32::NAN),
            Err(Error::Sharpness)
        );
        assert_eq!(NisConfig::new((7, 5), (8, 7), 1.01), Err(Error::Sharpness));
        assert!(NisConfig::new((32, 24), (32, 24), 0.0).is_ok());
        let c = NisConfig::new((17, 13), (39, 25), 0.5).unwrap();
        let [x, y, w, h] = c.viewport();
        let [gx, gy] = c.groups();
        assert_eq!((gx, gy), (2, 2));
        let outw = 39usize;
        let outh = 25usize;
        let mut counts = vec![0u8; outw * outh];
        // Model the shader's workgroup distribution and explicit SSBO bounds.
        for by in 0..gy {
            for bx in 0..gx {
                for thread in 0..LOCAL_SIZE {
                    let col = bx * 32 + thread % 32;
                    for k in 0..(32 * 24 / LOCAL_SIZE) {
                        let row = by * 24 + thread / 32 + k * (LOCAL_SIZE / 32);
                        if col < w && row < h {
                            counts[((row + y) * outw as u32 + col + x) as usize] += 1;
                        }
                    }
                }
            }
        }
        for row in 0..outh {
            for col in 0..outw {
                assert_eq!(
                    counts[row * outw + col],
                    u8::from(
                        col >= x as usize
                            && col < (x + w) as usize
                            && row >= y as usize
                            && row < (y + h) as usize
                    )
                );
            }
        }
        assert_eq!(c.estimate().coefficient_host_bytes, 4096);
    }
    #[test]
    fn exact_upstream_filter_tables() {
        assert_eq!(COEFFICIENTS.len(), 1024);
        assert_eq!(&COEFFICIENTS[..8], &[0., 0., 1., 0., 0., 0., 0., 0.]);
        assert_eq!(
            &COEFFICIENTS[256..264],
            &[0.0244, -0.1357, 0.6113, 0.6113, -0.1357, 0.0244, 0., 0.]
        );
        assert_eq!(
            &COEFFICIENTS[512..520],
            &[0., -0.6001, 1.2002, -0.6001, 0., 0., 0., 0.]
        );
        for row in COEFFICIENTS[..512].as_chunks::<8>().0 {
            assert!((row.iter().sum::<f32>() - 1.).abs() <= 0.0002);
        }
        for row in COEFFICIENTS[512..].as_chunks::<8>().0 {
            assert!(row.iter().sum::<f32>().abs() <= 0.001);
        }
    }

    #[test]
    #[ignore = "explicit NIS GPU fixture requires idle Vulkan device"]
    fn real_nis_fixtures() {
        let index = std::env::var("FROST_VK_DEVICE").unwrap().parse().unwrap();
        let (w, h, ow, oh) = (17usize, 13usize, 39usize, 25usize);
        for sharp in [0., 0.5, 1.] {
            let config =
                NisConfig::new((w as u32, h as u32), (ow as u32, oh as u32), sharp).unwrap();
            let [x0, y0, rw, rh] = config.viewport().map(|u| u as usize);
            let mut scaler = NisScaler::new(config, index).unwrap();
            let mut result = vec![171; config.output_len()];
            for rgb in [[0, 0, 0], [255, 255, 255], [43, 107, 223]] {
                let frame = rgb.repeat(w * h);
                scaler.render(&frame, &mut result).unwrap();
                for y in 0..oh {
                    for x in 0..ow {
                        let expected = if (x0..x0 + rw).contains(&x) && (y0..y0 + rh).contains(&y) {
                            rgb
                        } else {
                            [0, 0, 0]
                        };
                        assert!(result[3 * (y * ow + x)..3 * (y * ow + x + 1)]
                            .iter()
                            .zip(expected)
                            .all(|(&a, b)| a.abs_diff(b) <= 2));
                    }
                }
            }
            let grad: Vec<u8> = (0..h)
                .flat_map(|y| {
                    (0..w).flat_map(move |x| {
                        [(x * 255 / (w - 1)) as u8, (y * 255 / (h - 1)) as u8, 95]
                    })
                })
                .collect();
            scaler.render(&grad, &mut result).unwrap();
            let pixel = |x: usize, y: usize| &result[3 * (y * ow + x)..3 * (y * ow + x + 1)];
            assert!(pixel(x0, y0 + rh / 2)[0] < 40 && pixel(x0 + rw - 1, y0 + rh / 2)[0] > 215);
            assert!(pixel(x0 + rw / 2, y0)[1] < 40 && pixel(x0 + rw / 2, y0 + rh - 1)[1] > 215);
            let before = result.clone();
            let inverse: Vec<_> = grad.iter().map(|&x| 255 - x).collect();
            scaler.render(&inverse, &mut result).unwrap();
            assert_ne!(before, result);
            assert_eq!(scaler.render(&grad[1..], &mut result), Err(Error::Length));
            assert_eq!(scaler.render(&grad, &mut result[1..]), Err(Error::Length));
            scaler.render(&grad, &mut result).unwrap();
            assert_eq!(before, result);
            let diagonal: Vec<u8> = (0..h)
                .flat_map(|y| (0..w).flat_map(move |x| [if x > y { 220 } else { 40 }; 3]))
                .collect();
            scaler.render(&diagonal, &mut result).unwrap();
            let mut bilinear = vec![0; config.output_len()];
            frost_render::scaling::Plan::new(
                (w, h),
                (ow, oh),
                frost_render::scaling::Filter::Bilinear,
                frost_render::scaling::Layout::Fit,
                0.,
            )
            .unwrap()
            .render(&diagonal, &mut bilinear)
            .unwrap();
            assert_ne!(result, bilinear);
        }
    }

    #[test]
    #[ignore = "bounded NIS hardware profile requires idle Vulkan device"]
    fn profile_nis() {
        let index = std::env::var("FROST_VK_DEVICE").unwrap().parse().unwrap();
        for (w, h, ow, oh) in [
            (1280, 720, 1920, 1080),
            (1920, 1080, 2560, 1440),
            (1280, 720, 2560, 1440),
        ] {
            let config = NisConfig::new((w, h), (ow, oh), 0.5).unwrap();
            let mut scaler = NisScaler::new(config, index).unwrap();
            let frame: Vec<u8> = (0..config.input_len())
                .map(|i| (i * 37 + i / 17) as u8)
                .collect();
            let mut result = vec![0; config.output_len()];
            scaler.render(&frame, &mut result).unwrap();
            let expected = result.clone();
            let mut total = [0.; 3];
            let mut gpu = [0.; 3];
            for i in 0..3 {
                let t = std::time::Instant::now();
                scaler.render(&frame, &mut result).unwrap();
                total[i] = t.elapsed().as_secs_f64() * 1000.;
                gpu[i] = scaler.inner.dispatch_ms().unwrap();
                assert_eq!(result, expected);
            }
            total.sort_by(f64::total_cmp);
            gpu.sort_by(f64::total_cmp);
            println!(
                "NIS {w}x{h}->{ow}x{oh} GPU {:.3}ms total {:.3}ms logical bytes {}",
                gpu[1],
                total[1],
                config.estimate().total_bytes()
            );
        }
    }
}
