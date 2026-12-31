//! Feature-gated adapter for the actual selected Vulkan scaling backend.
use crate::{
    gpu_spatial as spatial, gpu_spatial_worker as worker,
    scale::{Filter, Plan},
};
use frost_vulkan_demo::adapters::DeviceKey;
struct Backend(spatial::SpatialScaler);
impl worker::Backend<DeviceKey> for Backend {
    fn render(
        &mut self,
        src: &[u8],
        dst: &mut [u8],
    ) -> Result<worker::Effective<DeviceKey>, String> {
        self.0.render(src, dst).map_err(|e| e.to_string())?;
        if let Some(key) = self.0.device_key() {
            Ok(worker::Effective::Gpu(DeviceKey {
                device_uuid: key.device_uuid,
                driver_uuid: key.driver_uuid,
            }))
        } else {
            match self.0.effective() {
                Some(spatial::Effective::CpuNearest | spatial::Effective::CpuBilinear) => {
                    Ok(worker::Effective::Cpu)
                }
                _ => Err("spatial backend has no verified effective identity".into()),
            }
        }
    }
}
/// Scaling-only pilot. CPU equivalent fallback is intentionally handled by the
/// capture owner so it can retain its original independent fail-open path.
pub fn start(
    gate: &worker::Gate,
    plan: Plan,
    pin: DeviceKey,
    staging_limit: usize,
) -> Result<worker::Worker<DeviceKey>, String> {
    let mode = match plan.effective_filter() {
        Filter::Nearest => spatial::Mode::Nearest {
            layout: spatial::Layout::Stretch,
            gain: 0,
        },
        Filter::Integer => spatial::Mode::Nearest {
            layout: spatial::Layout::Integer,
            gain: 0,
        },
        Filter::Bilinear => spatial::Mode::Bilinear {
            layout: spatial::Layout::Stretch,
            gain: 0,
        },
        _ => return Err("selected filter has no GPU spatial pilot path".into()),
    };
    let size = |r: crate::Resolution| (u32::from(r.width), u32::from(r.height));
    let input = size(plan.input);
    let output = size(plan.output);
    let spec = worker::Spec {
        input,
        output,
        expected: pin,
        allow_cpu: false,
        staging_limit,
    };
    let request = spatial::Request {
        input,
        output,
        mode,
        device: Some(frost_vulkan_scale::DeviceKey {
            device_uuid: pin.device_uuid,
            driver_uuid: pin.driver_uuid,
        }),
        fallback: spatial::Fallback::Reject,
    };
    worker::Worker::start(gate, spec, move || {
        spatial::SpatialScaler::new(request)
            .map(Backend)
            .map_err(|e| e.to_string())
    })
}
