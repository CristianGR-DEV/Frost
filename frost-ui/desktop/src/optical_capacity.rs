//! Experimental attached FG only. Called on the render worker, never from
//! the UI, cadence callbacks or the per-frame budget path.
use crate::{live::GenerationMode, scale::Plan, Resolution};
use frost_vulkan_demo::{
    adapters::DeviceKey,
    capacity::{Grid, Rejection},
    gpu::{self, Gpu, LiveCompletion},
};
use std::error::Error;
type Result<T> = std::result::Result<T, Box<dyn Error>>;

fn parse_key(value: &str) -> Result<DeviceKey> {
    fn uuid(s: &str) -> Result<[u8; 16]> {
        if s.len() != 32 || !s.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err("UUID inválido, se esperan 32 dígitos hexadecimales".into());
        }
        let mut bytes = [0; 16];
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16)?;
        }
        Ok(bytes)
    }
    let (a, b) = value
        .split_once(':')
        .ok_or("Se necesitan UUID de GPU y controlador separados por dos puntos")?;
    Ok(DeviceKey {
        device_uuid: uuid(a)?,
        driver_uuid: uuid(b)?,
    })
}

// Carry the capability with its identity. Another adapter's extension
// must never determine the allocation policy of the selected GPU.
fn select(
    keys: impl IntoIterator<Item = (DeviceKey, bool)>,
    pin: Option<DeviceKey>,
) -> Result<(DeviceKey, bool)> {
    let mut matching = keys
        .into_iter()
        .filter(|(k, _)| pin.is_none_or(|wanted| wanted == *k));
    let (key, deferred) = matching
        .next()
        .ok_or("GPU o controlador solicitado no disponible")?;
    if matching.next().is_some() {
        return Err(
            "Selección Vulkan ambigua. Especifique ambos UUID con FROST_OPTICAL_KEY".into(),
        );
    }
    if key.device_uuid == [0; 16] || key.driver_uuid == [0; 16] {
        return Err("La GPU no proporciona una identidad Vulkan estable".into());
    }
    Ok((key, deferred))
}

pub(crate) fn open(render: impl FnOnce(&mut Gpu) -> Result<()>) -> Result<()> {
    open_on(None, render)
}
fn launch_pin(explicit: Option<DeviceKey>, legacy: impl FnOnce() -> Result<Option<DeviceKey>>) -> Result<Option<DeviceKey>> {
    match explicit {
        Some(key) => Ok(Some(key)),
        None => legacy(),
    }
}
pub(crate) fn open_on(explicit: Option<DeviceKey>, render: impl FnOnce(&mut Gpu) -> Result<()>) -> Result<()> {
    // The GUI pin wins, even when a stale/malformed expert environment
    // value is present. Never mutate the process environment.
    let pin = launch_pin(explicit, || {
        std::env::var_os("FROST_OPTICAL_KEY")
            .map(|v| parse_key(v.to_str().ok_or("FROST_OPTICAL_KEY no es texto válido")?))
            .transpose()
    })?;
    let (list, rejected) = gpu::adapters()?;
    if list.is_empty() {
        return Err(format!(
            "Sin adaptadores Vulkan compatibles. {}",
            rejected.join(", ")
        )
        .into());
    }
    let (key, deferred) = select(list.iter().map(|a| (a.key, a.memory_budget_supported)), pin)?;
    let start = |device: &mut Gpu| -> Result<()> {
        if device.adapter().key != key {
            return Err("Cambió la identidad de la GPU".into());
        }
        render(device)
    };
    // Both overlay loops call prepare before using a new surface, including
    // the first small frame. Do not retry an allocation or callback failure.
    if deferred {
        gpu::run_on_deferred(key, None, start)
    } else {
        gpu::run_on(key, None, start)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Request {
    input: Resolution,
    slots: u32,
}
fn request(source: Resolution, plan: Plan, mode: GenerationMode) -> Result<Option<Request>> {
    if source != plan.output
        || plan.input.width == 0
        || plan.input.height == 0
        || plan.input.width > source.width
        || plan.input.height > source.height
    {
        return Err("Cambió la geometría de captura o procesamiento".into());
    }
    let slots = match mode {
        GenerationMode::Off => return Ok(None),
        GenerationMode::X2 => 1,
        GenerationMode::X3 => 2,
        GenerationMode::X4 | GenerationMode::Adaptive { .. } => gpu::MAX_SLOTS as u32,
    };
    Ok(Some(Request {
        input: plan.input,
        slots,
    }))
}

// Returning false leaves the old surface retired. Retry only from the outer
// acquisition loop, allowing focus, cancellation and pending fences to settle.
fn admit(req: Request, ready: bool, reserve: impl FnOnce(Request) -> Result<()>) -> Result<bool> {
    if !ready {
        return Ok(false);
    }
    match reserve(req) {
        Ok(()) => Ok(true),
        Err(e) if e.downcast_ref::<Rejection>() == Some(&Rejection::InFlight) => Ok(false),
        Err(e) => Err(format!(
            "No se pudo preparar FG {}×{}, {} intermedios. {e}",
            req.input.width, req.input.height, req.slots
        )
        .into()),
    }
}

fn require_budget(bytes: u64, mapped: u64, supported: bool) -> Result<()> {
    if bytes > mapped && !supported {
        return Err("No se puede ampliar FG sin VK_EXT_memory_budget".into());
    }
    Ok(())
}

pub(crate) fn prepare(
    device: &mut Gpu,
    source: Resolution,
    plan: Plan,
    mode: GenerationMode,
) -> Result<bool> {
    let Some(req) = request(source, plan, mode)? else {
        return Ok(true);
    };
    device.reset_live_epoch();
    let ready = device.poll_live_completion()? != LiveCompletion::InFlightDiscarded;
    admit(req, ready, |req| {
        let (w, h) = (u32::from(req.input.width), u32::from(req.input.height));
        // Both existing overlay branches use InterpolationOptions::default().
        // Derive this from flow.grid if a non-default flow mode is wired later.
        let grid = Grid::Native8;
        let layout = device.adapter().capacity(w, h, req.slots, grid)?;
        require_budget(
            layout.buffer_bytes,
            device.mapped_bytes(),
            device.adapter().memory_budget_supported,
        )?;
        device.ensure_capacity(w, h, req.slots, grid)?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scale::{Filter, ProcessingSize};
    use frost_vulkan_demo::capacity::{self, Limits};
    fn key(x: u8) -> DeviceKey {
        DeviceKey {
            device_uuid: [x; 16],
            driver_uuid: [8; 16],
        }
    }
    #[test]
    fn exact_key_only() {
        let a = key(1);
        let b = key(2);
        let devices = [(b, true), (a, false)];
        assert_eq!(select(devices, Some(a)).unwrap(), (a, false));
        assert_eq!(select(devices, Some(b)).unwrap(), (b, true));
        assert_eq!(select([(a, false)], None).unwrap(), (a, false));
        assert_eq!(select([(b, true)], None).unwrap(), (b, true));
        assert!(select(devices, None).is_err());
        assert!(select([(a, false), (a, true)], Some(a)).is_err());
        assert!(select([(key(0), true)], None).is_err());
        let changed = DeviceKey {
            driver_uuid: [9; 16],
            ..a
        };
        assert!(select([(changed, true)], Some(a)).is_err());
        assert_eq!(
            parse_key(&format!("{}:{}", "01".repeat(16), "08".repeat(16))).unwrap(),
            a
        );
        assert!(parse_key("0").is_err());
        assert!(parse_key("no:hex").is_err());
    }
    #[test]
    fn transport_and_optical_are_independent() {
        let uhd = Resolution {
            width: 3840,
            height: 2160,
        };
        let eight = Resolution {
            width: 7680,
            height: 4320,
        };
        let limits = Limits {
            storage_range: 128 << 20,
            max_allocation: 1 << 30,
            max_dispatch: [65535; 3],
            coherent_heap_size: 2 << 30,
            coherent_budget_remaining: Some(1 << 30),
        };
        for (source, percent) in [(uhd, 50), (eight, 25)] {
            let plan = Plan::window_processing(ProcessingSize::Percent(percent), Filter::Bilinear)
                .resolve_window(source)
                .unwrap();
            let req = request(source, plan, GenerationMode::X4).unwrap().unwrap();
            assert_eq!(req.input, Resolution::FHD);
            assert_eq!(req.slots, 3);
            for (mode, count) in [
                (GenerationMode::X2, 1),
                (GenerationMode::X3, 2),
                (GenerationMode::Adaptive { target_fps: 120 }, 3),
            ] {
                assert_eq!(request(source, plan, mode).unwrap().unwrap().slots, count);
            }
            assert_eq!(plan.output, source);
            assert!(request(source, plan, GenerationMode::Off)
                .unwrap()
                .is_none());
            assert!(request(Resolution::FHD, plan, GenerationMode::X2).is_err());
            assert!(plan.validate_transport(source, true, 4u64 << 30).is_ok());
            assert!(plan.validate_transport(source, true, 1024).is_err());
        }
        assert_eq!(
            capacity::checked(3840, 2160, 2, Grid::Native8, limits)
                .unwrap()
                .buffer_bytes,
            116_121_856
        );
        assert_eq!(
            capacity::checked(3840, 2160, 3, Grid::Native8, limits),
            Err(Rejection::StorageRange)
        );
        let huge = Limits {
            storage_range: 1 << 30,
            ..limits
        };
        assert_eq!(
            capacity::checked(7680, 4320, 3, Grid::Native8, huge)
                .unwrap()
                .buffer_bytes,
            597_197_056
        );
        assert_eq!(
            capacity::checked(
                7680,
                4320,
                3,
                Grid::Native8,
                Limits {
                    coherent_budget_remaining: Some(128 << 20),
                    ..huge
                }
            ),
            Err(Rejection::MemoryBudget)
        );
    }
    #[test]
    fn first_surface_and_slot_growth_respect_budget_and_fences() {
        use capacity::{plan_reservation, ReservationPlan};
        let limits = Limits {
            storage_range: 32 << 20,
            max_allocation: 32 << 20,
            max_dispatch: [65535; 3],
            coherent_heap_size: 64 << 20,
            coherent_budget_remaining: Some(10 << 20),
        };
        let plan = |slots, mapped, pending| {
            plan_reservation((1280, 720), slots, Grid::Native8, limits, mapped, pending)
        };
        let ReservationPlan::Grow(first) = plan(1, 0, false).unwrap() else {
            panic!("a deferred device starts without mapped frames");
        };
        let bytes = first.buffer_bytes;
        assert_eq!(bytes, 9_216_256);
        assert_eq!(plan(1, bytes, true), Err(Rejection::InFlight));
        assert_eq!(plan(3, bytes, true), Err(Rejection::InFlight));
        assert_eq!(plan(1, bytes, false), Ok(ReservationPlan::Reuse(first)));
        assert_eq!(plan(3, bytes, false), Err(Rejection::MemoryBudget));
        assert_eq!(
            plan_reservation((2560, 1440), 3, Grid::Native8, limits, 0, false),
            Err(Rejection::StorageRange)
        );
    }

    #[test]
    fn reacquiring_a_surface_reuses_storage() {
        use capacity::{plan_reservation, ReservationPlan};
        let limits = Limits {
            storage_range: 1 << 30,
            max_allocation: 1 << 30,
            max_dispatch: [65535; 3],
            coherent_heap_size: 2 << 30,
            coherent_budget_remaining: Some(1 << 30),
        };
        let mut bytes = 66_355_456;
        let mut growths = 0;
        for extent in [(3840, 2160), (3840, 2160), (1920, 1080), (3840, 2160)] {
            if let ReservationPlan::Grow(layout) =
                plan_reservation(extent, 3, Grid::Native8, limits, bytes, false).unwrap()
            {
                growths += 1;
                bytes = layout.buffer_bytes;
            }
        }
        assert_eq!(growths, 1);
        assert_eq!(bytes, 149_299_456);
    }
    #[test]
    fn growth_needs_measurable_budget_and_reuse_does_not() {
        assert!(require_budget(65, 64, false).is_err());
        assert!(require_budget(65, 64, true).is_ok());
        assert!(require_budget(64, 64, false).is_ok());
        assert!(require_budget(32, 64, false).is_ok());
    }
    #[test]
    fn failed_preparation_never_publishes_new_plan() {
        let old = Request {
            input: Resolution::FHD,
            slots: 1,
        };
        let next = Request {
            input: Resolution {
                width: 3840,
                height: 2160,
            },
            slots: 3,
        };
        let mut active = old;
        assert!(!admit(next, false, |_| panic!("pending fence")).unwrap());
        for failure in [
            Rejection::InFlight,
            Rejection::MemoryBudget,
            Rejection::MappedRange,
        ] {
            let ready = admit(next, true, |_| Err(failure.into()));
            if matches!(ready, Ok(true)) {
                active = next
            }
            if failure == Rejection::InFlight {
                assert!(!ready.unwrap())
            } else {
                assert!(ready.is_err())
            }
            assert_eq!(active, old);
        }
        assert!(admit(next, true, |r| {
            assert_eq!(r, next);
            Ok(())
        })
        .unwrap());
    }
}


#[test]
fn explicit_gui_pin_does_not_consult_legacy_environment() {
    let key = DeviceKey { device_uuid: [1;16], driver_uuid: [2;16] };
    assert_eq!(launch_pin(Some(key), || panic!("stale environment was read")).unwrap(), Some(key));
    assert_eq!(launch_pin(None, || Ok(Some(key))).unwrap(), Some(key));
    assert!(launch_pin(None, || Err("invalid legacy pin".into())).is_err());
}
