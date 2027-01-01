//! Persistent synchronous RGB8 scaler. Vulkan 1.2 with storageBuffer8BitAccess.
use ash::{vk, Device, Entry, Instance};
use std::io::Cursor;
mod capabilities;
mod identity;
pub use identity::{ComputeLimits, DeviceKey, PinError};
pub mod fsr1_plan;
mod nis;
pub use capabilities::{enumerate_devices, DeviceInfo, DeviceKind, MemoryEstimate};
pub use nis::{NisConfig, NisMemoryEstimate, NisScaler};
mod gpu;
pub use gpu::Scaler;

/// Experimental AMD FSR1 EASU + RCAS. Runs the official licensed FP32
/// shader functions in two passes and takes packed perceptual SDR RGB8.
/// Geometry is Fit only. Recreate on geometry/stops changes.
pub struct Fsr1Scaler {
    config: Config,
    inner: Scaler,
    plan: fsr1_plan::Resources,
    precision: fsr1_plan::Precision,
}
impl Fsr1Scaler {
    /// Legacy numerical fixture constructor; normal builds never open by index.
    /// RCAS attenuation in stops: 0 is maximum, 1 is half; upscaling only.
    pub fn new(
        input: (u32, u32),
        output: (u32, u32),
        stops: u8,
        device_index: usize,
    ) -> Result<Self, Error> {
        Self::new_with_precision(
            input,
            output,
            stops,
            fsr1_plan::Precision::Fp32,
            device_index,
        )
    }

    /// Exact, explicit device+driver pin. No implicit GPU substitution.
    pub fn new_on(
        input: (u32,u32),
        output: (u32,u32),
        stops: u8,
        key: DeviceKey,
    ) -> Result<Self,Error> {
        Self::new_on_with_precision(input,output,stops,fsr1_plan::Precision::Fp32,key)
    }

    pub fn new_on_with_precision(
        input: (u32,u32),
        output: (u32,u32),
        stops: u8,
        precision: fsr1_plan::Precision,
        key: DeviceKey,
    ) -> Result<Self,Error> {
        Self::new_selected(input,output,stops,precision,gpu::Selection::Pinned(key))
    }

    /// Explicitly opt into an 8 B/pixel packed intermediate for lower VRAM
    /// usage. Both shader passes still execute the official FP32 algorithm.
    pub fn new_with_precision(
        input: (u32, u32),
        output: (u32, u32),
        stops: u8,
        precision: fsr1_plan::Precision,
        device_index: usize,
    ) -> Result<Self, Error> {
        Self::new_selected(input,output,stops,precision,gpu::Selection::FixtureIndex(device_index))
    }

    fn new_selected(
        input: (u32,u32),
        output: (u32,u32),
        stops: u8,
        precision: fsr1_plan::Precision,
        selection: gpu::Selection,
    ) -> Result<Self,Error> {
        let plan = fsr1_plan::Resources::plan_with_precision(input, output, stops, precision)?;
        // Pending hardware quality validation. Never select this candidate
        // implicitly, even on a device with insufficient FP32 memory.
        if precision == fsr1_plan::Precision::PackedF16 && !cfg!(test) {
            return Err(Error::Unsupported);
        }
        let mut config = Config::new(input, output, Filter::Nearest, Layout::Fit, 0)?;
        config.0[8] = if precision == fsr1_plan::Precision::PackedF16 {
            2
        } else {
            0
        };
        config.0[9] = u32::from(stops);
        Ok(Self {
            config,
            inner: Scaler::new_inner(config, selection, plan.intermediate_bytes)?,
            plan,
            precision,
        })
    }

    /// Logical resource bytes (before Vulkan alignment/driver overhead).
    pub fn estimate(
        input: (u32, u32),
        output: (u32, u32),
        stops: u8,
        precision: fsr1_plan::Precision,
    ) -> Result<MemoryEstimate, Error> {
        let plan = fsr1_plan::Resources::plan_with_precision(input, output, stops, precision)?;
        let mut estimate = Config::new(input, output, Filter::Nearest, Layout::Fit, 0)?.estimate();
        estimate.intermediate_device_bytes = plan.intermediate_bytes;
        Ok(estimate)
    }

    pub fn precision(&self) -> fsr1_plan::Precision {
        self.precision
    }

    pub fn input_len(&self) -> usize {
        self.config.input_len()
    }

    pub fn output_len(&self) -> usize {
        self.config.output_len()
    }

    pub fn resources(&self) -> &fsr1_plan::Resources {
        &self.plan
    }

    pub fn device_key(&self) -> Option<DeviceKey> {
        self.inner.device_key()
    }

    pub fn render(&mut self, input: &[u8], output: &mut [u8]) -> Result<(), Error> {
        self.inner.render(input, output)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filter {
    Nearest,
    Bilinear,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    Fit,
    Integer,
    Stretch,
}
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Dimensions,
    IntegerTooSmall,
    Sharpness,
    Length,
    WorkBudget,
    Unsupported,
    Unavailable,
    LoaderUnavailable(String),
    LoaderVersionUnsupported(u32),
    DevicePin(PinError),
    Shader,
    Poisoned,
    Vulkan(vk::Result),
}
impl From<vk::Result> for Error {
    fn from(v: vk::Result) -> Self {
        Self::Vulkan(v)
    }
}

/// Load Vulkan only when its optional capabilities are requested. The
/// caller must retain the Entry until its instance and devices are gone.
fn load_entry() -> Result<Entry, Error> {
    // SAFETY: ash owns the dynamic library and returns a fallible entry.
    let entry = unsafe { Entry::load() }
        .map_err(|reason| Error::LoaderUnavailable(reason.to_string()))?;
    let version = unsafe { entry.try_enumerate_instance_version() }?
        .unwrap_or(vk::API_VERSION_1_0);
    if version < vk::API_VERSION_1_2 {
        return Err(Error::LoaderVersionUnsupported(version));
    }
    Ok(entry)
}

/// Validated push constants. Gain is in sixteenths from 0 to 16 inclusive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config([u32; 10]);

impl Config {
    pub fn new(
        input: (u32, u32),
        output: (u32, u32),
        filter: Filter,
        layout: Layout,
        gain: u32,
    ) -> Result<Self, Error> {
        let (w, h) = input;
        let (ow, oh) = output;
        if [w, h, ow, oh].iter().any(|d| !(1..=4096).contains(d)) {
            return Err(Error::Dimensions);
        }
        if gain > 16 {
            return Err(Error::Sharpness);
        }
        let (x, y) = match layout {
            Layout::Integer => {
                let k = (ow / w).min(oh / h);
                if k == 0 {
                    return Err(Error::IntegerTooSmall);
                }
                (w * k, h * k)
            }
            Layout::Fit if ow * h <= oh * w => (ow, ((ow * h + w / 2) / w).max(1)),
            Layout::Fit => (((oh * w + h / 2) / h).max(1), oh),
            Layout::Stretch => output,
        };
        // At most 4096² * 20 taps, including recomputation of neighbors.
        let taps = if filter == Filter::Nearest { 1 } else { 4 };
        if x * y * taps * if gain == 0 { 1 } else { 5 } > 160_000_000 {
            return Err(Error::WorkBudget);
        }
        Ok(Self([
            w,
            h,
            ow,
            oh,
            (ow - x) / 2,
            (oh - y) / 2,
            x,
            y,
            u32::from(filter == Filter::Bilinear),
            gain,
        ]))
    }
    pub fn input_len(self) -> usize {
        (self.0[0] * self.0[1] * 3) as usize
    }
    pub fn output_len(self) -> usize {
        (self.0[2] * self.0[3] * 3) as usize
    }
    pub fn estimate(self) -> MemoryEstimate {
        MemoryEstimate {
            input_rgb_bytes: self.input_len(),
            output_rgb_bytes: self.output_len(),
            intermediate_device_bytes: 0,
        }
    }
    pub fn viewport(self) -> [u32; 4] {
        self.0[4..8].try_into().unwrap()
    }
    fn check(self, input: &[u8], output: &[u8]) -> Result<(), Error> {
        if input.len() != self.input_len() || output.len() != self.output_len() {
            Err(Error::Length)
        } else {
            Ok(())
        }
    }
}
#[cfg(test)]
#[cfg(test)]
mod fsr1_reference;
#[cfg(test)]
mod tests;
