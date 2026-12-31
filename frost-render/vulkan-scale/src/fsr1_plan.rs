//! Resource planning for experimental official FP32 FSR1 shader integration.
use crate::{Config, Error, Filter, Layout};

/// Storage precision of the EASU → RCAS intermediate. Shader arithmetic remains
/// FP32 in both cases. PackedF16 uses core packHalf2x16, not shaderFloat16.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Precision {
    #[default]
    Fp32,
    PackedF16,
}

impl Precision {
    pub fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Fp32 => 16,
            Self::PackedF16 => 8,
        }
    }
}

/// EASU → RCAS geometry. RGB8 input, RGBA32F or packed RGBA16F intermediate,
/// RGB8 output. The intermediate excludes the letterbox bars.
#[derive(Debug, PartialEq, Eq)]
pub struct Resources {
    pub viewport: [u32; 4],
    pub groups_per_pass: [u32; 2],
    pub intermediate_bytes: usize,
    pub rcas_stops: u8,
}

impl Resources {
    /// Fit only. Stops are attenuation, not the native scaler's gain.
    /// This prototype limits attenuation to 0..=4 and refuses reductions.
    pub fn plan(input: (u32, u32), output: (u32, u32), stops: u8) -> Result<Self, Error> {
        Self::plan_with_precision(input, output, stops, Precision::Fp32)
    }

    pub fn plan_with_precision(
        input: (u32, u32),
        output: (u32, u32),
        stops: u8,
        precision: Precision,
    ) -> Result<Self, Error> {
        if stops > 4 {
            return Err(Error::Sharpness);
        }
        let viewport = Config::new(input, output, Filter::Nearest, Layout::Fit, 0)?.viewport();
        let [_, _, width, height] = viewport;
        if width < input.0 || height < input.1 {
            return Err(Error::Dimensions);
        }
        // 12 EASU and 5 RCAS logical samples per active output pixel.
        let pixels = width * height;
        let intermediate_bytes = pixels as usize * precision.bytes_per_pixel();
        if pixels * 17 > 160_000_000 || intermediate_bytes > 128 * 1024 * 1024 {
            return Err(Error::WorkBudget);
        }
        Ok(Self {
            viewport,
            groups_per_pass: [width.div_ceil(8), height.div_ceil(8)],
            intermediate_bytes,
            rcas_stops: stops,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn intermediate_excludes_bars() {
        let r = Resources::plan((640, 480), (2560, 1440), 1).unwrap();
        assert_eq!(r.viewport, [320, 0, 1920, 1440]);
        assert_eq!(r.intermediate_bytes, 1920 * 1440 * 16);
        let packed =
            Resources::plan_with_precision((640, 480), (2560, 1440), 1, Precision::PackedF16)
                .unwrap();
        assert_eq!(packed.viewport, r.viewport);
        assert_eq!(packed.groups_per_pass, r.groups_per_pass);
        assert_eq!(packed.intermediate_bytes, r.intermediate_bytes / 2);
        // Same work-budget guard in both modes.
        assert_eq!(
            Resources::plan_with_precision((4096, 4096), (4096, 4096), 1, Precision::PackedF16),
            Err(Error::WorkBudget)
        );
        assert_eq!(r.groups_per_pass, [240, 180]);
        assert_eq!(
            Resources::plan((8, 8), (9, 9), 0).unwrap().groups_per_pass,
            [2, 2]
        );
        assert_eq!(Resources::plan((8, 8), (7, 7), 0), Err(Error::Dimensions));
        assert_eq!(Resources::plan((8, 8), (9, 9), 5), Err(Error::Sharpness));
        assert_eq!(
            Resources::plan((1280, 720), (4096, 4096), 0),
            Err(Error::WorkBudget)
        );
    }
}
