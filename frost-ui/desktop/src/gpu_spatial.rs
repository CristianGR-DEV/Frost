//! Optional spatial backend wrapper for future GUI integration. Construct once
//! per stable geometry and render into caller-owned RGB8 buffers. Never
//! create Vulkan resources per frame or guess a device. All fallbacks are
//! explicitly authorized and expose the effective mode; FSR1 is not emulated
//! by a different kernel under the FSR1 label.
use frost_render::scaling as cpu;
use frost_vulkan_scale as gpu;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    Fit,
    Integer,
    Stretch,
}
impl Layout {
    fn gpu(self) -> gpu::Layout {
        match self {
            Self::Fit => gpu::Layout::Fit,
            Self::Integer => gpu::Layout::Integer,
            Self::Stretch => gpu::Layout::Stretch,
        }
    }
    fn cpu(self) -> cpu::Layout {
        match self {
            Self::Fit => cpu::Layout::Fit,
            Self::Integer => cpu::Layout::Integer,
            Self::Stretch => cpu::Layout::Stretch,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Nearest {
        layout: Layout,
        gain: u8,
    },
    Bilinear {
        layout: Layout,
        gain: u8,
    },
    /// Perceptual SDR RGB8 only, fit geometry and upscale, RCAS attenuation
    /// is deliberately not treated as the other kernels' sharpening gain.
    Fsr1 {
        rcas_stops: u8,
    },
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fallback {
    Reject,
    CpuEquivalent,
    /// Explicitly allow a different CPU bilinear filter, including for FSR1.
    CpuBilinear,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effective {
    GpuNearest,
    GpuBilinear,
    Fsr1,
    CpuNearest,
    CpuBilinear,
}

#[derive(Clone, Copy, Debug)]
pub struct Request {
    pub input: (u32, u32),
    pub output: (u32, u32),
    pub mode: Mode,
    /// Exact device+driver pin, matching the optical selector's UUID pair.
    /// None means no permission to initialize the GPU at all.
    pub device: Option<gpu::DeviceKey>,
    pub fallback: Fallback,
}
#[derive(Debug)]
pub enum Error {
    Gpu(gpu::Error),
    Cpu(cpu::Error),
    NoDevice,
    FallbackNotEquivalent,
    Length,
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Gpu(e) => write!(f, "Escalado Vulkan: {e:?}"),
            Self::Cpu(e) => write!(f, "Escalado CPU: {e:?}"),
            Self::NoDevice => f.write_str("No se eligió una GPU compatible"),
            Self::FallbackNotEquivalent => {
                f.write_str("FSR1 no tiene un reemplazo CPU equivalente")
            }
            Self::Length => f.write_str("Tamaño RGB8 incorrecto"),
        }
    }
}
impl std::error::Error for Error {}

impl Request {
    fn validate(self) -> Result<gpu::Config, Error> {
        let config = match self.mode {
            Mode::Nearest { layout, gain } => gpu::Config::new(
                self.input,
                self.output,
                gpu::Filter::Nearest,
                layout.gpu(),
                gain.into(),
            ),
            Mode::Bilinear { layout, gain } => gpu::Config::new(
                self.input,
                self.output,
                gpu::Filter::Bilinear,
                layout.gpu(),
                gain.into(),
            ),
            Mode::Fsr1 { rcas_stops } => {
                gpu::fsr1_plan::Resources::plan(self.input, self.output, rcas_stops)
                    .map_err(Error::Gpu)?;
                if self.fallback == Fallback::CpuEquivalent {
                    return Err(Error::FallbackNotEquivalent);
                }
                gpu::Config::new(
                    self.input,
                    self.output,
                    gpu::Filter::Nearest,
                    gpu::Layout::Fit,
                    0,
                )
            }
        };
        config.map_err(Error::Gpu)
    }
    fn cpu_fallback(self) -> Result<Option<(cpu::Plan, Effective)>, Error> {
        if self.fallback == Fallback::Reject {
            return Ok(None);
        }
        let (filter, layout, gain, effective) = match (self.mode, self.fallback) {
            (Mode::Nearest { layout, gain }, Fallback::CpuEquivalent) => {
                (cpu::Filter::Nearest, layout, gain, Effective::CpuNearest)
            }
            (Mode::Nearest { layout, gain } | Mode::Bilinear { layout, gain }, _) => {
                (cpu::Filter::Bilinear, layout, gain, Effective::CpuBilinear)
            }
            (Mode::Fsr1 { .. }, Fallback::CpuBilinear) => (
                cpu::Filter::Bilinear,
                Layout::Fit,
                0,
                Effective::CpuBilinear,
            ),
            (Mode::Fsr1 { .. }, _) => return Err(Error::FallbackNotEquivalent),
        };
        let size = |(w, h): (u32, u32)| (w as usize, h as usize);
        let plan = cpu::Plan::new(
            size(self.input),
            size(self.output),
            filter,
            layout.cpu(),
            f32::from(gain) / 16.,
        )
        .map_err(Error::Cpu)?;
        Ok(Some((plan, effective)))
    }
}

enum Backend {
    Gpu(gpu::Scaler),
    Fsr1(gpu::Fsr1Scaler),
    Cpu(cpu::Plan),
    Unavailable,
}

pub struct SpatialScaler {
    backend: Backend,
    fallback: Option<(cpu::Plan, Effective)>,
    effective: Option<Effective>,
    reason: Option<String>,
    config: gpu::Config,
}
impl SpatialScaler {
    pub fn new(request: Request) -> Result<Self, Error> {
        let config = request.validate()?;
        // Prebuild fallback once. A failed Vulkan render never reconstructs
        // resources or retries a poisoned backend during playback.
        let fallback = request.cpu_fallback()?;
        let gpu = match request.device {
            Some(key) => match request.mode {
                Mode::Fsr1 { rcas_stops } => {
                    gpu::Fsr1Scaler::new_on(request.input, request.output, rcas_stops, key)
                        .map(|scaler| (Backend::Fsr1(scaler), Effective::Fsr1))
                        .map_err(Error::Gpu)
                }
                Mode::Nearest { .. } => gpu::Scaler::new_on(config, key)
                    .map(|scaler| (Backend::Gpu(scaler), Effective::GpuNearest))
                    .map_err(Error::Gpu),
                Mode::Bilinear { .. } => gpu::Scaler::new_on(config, key)
                    .map(|scaler| (Backend::Gpu(scaler), Effective::GpuBilinear))
                    .map_err(Error::Gpu),
            },
            None => Err(Error::NoDevice),
        };
        match gpu {
            Ok((backend, effective)) => Ok(Self {
                backend,
                fallback,
                effective: Some(effective),
                reason: None,
                config,
            }),
            Err(e) => {
                if let Some((cpu, effective)) = fallback {
                    Ok(Self {
                        backend: Backend::Cpu(cpu),
                        fallback: None,
                        effective: Some(effective),
                        reason: Some(e.to_string()),
                        config,
                    })
                } else {
                    Err(e)
                }
            }
        }
    }
    pub fn effective(&self) -> Option<Effective> {
        self.effective
    }
    /// Actual selected GPU identity; CPU/failures must not report the
    /// requested GPU as active.
    pub fn device_key(&self) -> Option<gpu::DeviceKey> {
        match &self.backend {
            Backend::Gpu(g) => g.device_key(),
            Backend::Fsr1(g) => g.device_key(),
            Backend::Cpu(_) | Backend::Unavailable => None,
        }
    }
    pub fn fallback_reason(&self) -> Option<&str> {
        self.reason.as_deref()
    }
    pub fn viewport(&self) -> [u32; 4] {
        self.config.viewport()
    }
    pub fn input_len(&self) -> usize {
        self.config.input_len()
    }
    pub fn output_len(&self) -> usize {
        self.config.output_len()
    }
    pub fn render(&mut self, input: &[u8], output: &mut [u8]) -> Result<(), Error> {
        if input.len() != self.input_len() || output.len() != self.output_len() {
            return Err(Error::Length);
        }
        let error = match &mut self.backend {
            Backend::Gpu(g) => g.render(input, output).map_err(Error::Gpu),
            Backend::Fsr1(g) => g.render(input, output).map_err(Error::Gpu),
            Backend::Cpu(cpu) => return cpu.render(input, output).map_err(Error::Cpu),
            Backend::Unavailable => return Err(Error::NoDevice),
        };
        if let Err(e) = error {
            self.reason = Some(e.to_string());
            self.backend = Backend::Unavailable;
            self.effective = None;
            if let Some((cpu, effective)) = self.fallback.take() {
                self.backend = Backend::Cpu(cpu);
                self.effective = Some(effective);
                if let Backend::Cpu(cpu) = &mut self.backend {
                    return cpu.render(input, output).map_err(Error::Cpu);
                }
            }
            // Caller must not copy partially rendered output on failure.
            return Err(e);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn request(mode: Mode, fallback: Fallback) -> Request {
        Request {
            input: (3, 2),
            output: (6, 6),
            mode,
            device: None,
            fallback,
        }
    }
    #[test]
    fn explicit_cpu_modes_never_initialize_gpu() {
        let r = request(
            Mode::Nearest {
                layout: Layout::Integer,
                gain: 0,
            },
            Fallback::CpuEquivalent,
        );
        let mut s = SpatialScaler::new(r).unwrap();
        assert_eq!(s.effective(), Some(Effective::CpuNearest));
        assert!(s.fallback_reason().is_some());
        assert_eq!(s.viewport(), [0, 1, 6, 4]);
        let rgb: Vec<_> = (0..18).map(|p| p * 7).collect();
        let mut out = vec![0; s.output_len()];
        s.render(&rgb, &mut out).unwrap();
        let mut expected = vec![0; out.len()];
        cpu::Plan::new(
            (3, 2),
            (6, 6),
            cpu::Filter::Nearest,
            cpu::Layout::Integer,
            0.,
        )
        .unwrap()
        .render(&rgb, &mut expected)
        .unwrap();
        assert_eq!(out, expected);
        assert!(matches!(s.render(&rgb[..2], &mut out), Err(Error::Length)));
        assert!(matches!(
            SpatialScaler::new(request(r.mode, Fallback::Reject)),
            Err(Error::NoDevice)
        ));
    }
    #[test]
    fn invalid_pin_fallback_is_explicit_and_never_opens_vulkan() {
        let mode = Mode::Bilinear { layout: Layout::Fit, gain: 0 };
        let invalid = gpu::DeviceKey { device_uuid:[0;16], driver_uuid:[1;16] };
        let reject = Request { device:Some(invalid), ..request(mode,Fallback::Reject) };
        assert!(matches!(SpatialScaler::new(reject),Err(Error::Gpu(gpu::Error::DevicePin(gpu::PinError::Invalid)))));
        let fallback = Request { fallback:Fallback::CpuEquivalent, ..reject };
        let s = SpatialScaler::new(fallback).unwrap();
        assert_eq!(s.effective(),Some(Effective::CpuBilinear));
        assert_eq!(s.device_key(),None);
        assert!(s.fallback_reason().is_some());
    }
    #[test]
    fn fsr1_fallback_is_distinct_and_invalid_requests_rejected() {
        let fsr = Mode::Fsr1 { rcas_stops: 1 };
        assert!(matches!(
            SpatialScaler::new(request(fsr, Fallback::CpuEquivalent)),
            Err(Error::FallbackNotEquivalent)
        ));
        let s = SpatialScaler::new(request(fsr, Fallback::CpuBilinear)).unwrap();
        assert_eq!(s.effective(), Some(Effective::CpuBilinear));
        assert!(s.fallback_reason().is_some());
        assert!(matches!(
            SpatialScaler::new(request(Mode::Fsr1 { rcas_stops: 6 }, Fallback::CpuBilinear)),
            Err(Error::Gpu(gpu::Error::Sharpness))
        ));
        assert!(matches!(
            SpatialScaler::new(Request {
                output: (1, 1),
                ..request(fsr, Fallback::CpuBilinear)
            }),
            Err(Error::Gpu(gpu::Error::Dimensions))
        ));
    }
}
