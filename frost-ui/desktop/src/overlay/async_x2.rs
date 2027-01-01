//! Vulkan owner for the explicit bounded asynchronous X2 pilot.
//! The existing capture owner keeps Planner, X11 Surface, scaling, HUD,
//! evidence and deadline checks. No X11 calls occur on this worker.
use super::{pair_gate::PairGate, pair_transport, *};
use frost_vulkan_demo::{adapters::DeviceKey, capacity::Grid, live_budget::LiveBudgetReport};

pub(super) fn requested() -> bool {
    std::env::var("FROST_ASYNC_X2").as_deref() == Ok("1")
}

pub(super) fn pinned_key(pin: Option<DeviceKey>) -> Result<DeviceKey> {
    let key = match pin {
        Some(key) => key,
        None => std::env::var("FROST_OPTICAL_KEY")
            .map_err(|_| "async X2 requires explicit device and driver UUIDs")?.parse()?,
    };
    if key.device_uuid == [0; 16] || key.driver_uuid == [0; 16] {
        return Err("async X2 requires stable device identity".into());
    }
    Ok(key)
}

/// Total latency includes interpolation lookahead. This pilot does not
/// promise two refresh intervals TOTAL at 30->60; that would be infeasible.
pub(super) fn latency_limit(options: GenerationOptions) -> Result<(Duration, Duration)> {
    if options.mode != GenerationMode::X2
        || options.policy != GenerationPolicy::MaximizeCopies
        || !(1..=360).contains(&options.refresh_hz)
    {
        return Err("async X2 pilot requires X2 and MaximizeCopies".into());
    }
    let period = Duration::from_nanos(1_000_000_000 / u64::from(options.refresh_hz));
    let latency = options
        .delay
        .saturating_add(period * 2)
        .min(Duration::from_millis(100));
    if options.delay.is_zero() || latency <= options.delay {
        return Err("async X2 lookahead/latency configuration invalid".into());
    }
    Ok((period, latency))
}

#[derive(Clone, Copy)]
struct Request {
    origin: Instant,
    size: Resolution,
    ratio: (u32, u32),
    budget: LiveBudgetRequest,
}

#[derive(Clone, Copy)]
pub(super) struct Report {
    pub budget: LiveBudgetReport,
    pub wall: Duration,
    pub reason: Option<gpu::SkipReason>,
}

/// Construct outside the active Surface, retain across capture epochs and
/// do NOT drop inside its loop. Drop performs final join only after the
/// caller's playback function/Surface has unwound; Live's existing outer
/// worker is retained by the UI until then, preventing a second GPU owner.
pub(super) struct Worker {
    key: DeviceKey,
    opened: Arc<AtomicBool>,
    gate: PairGate,
    owner: pair_transport::Owner<Request, Report>,
    final_stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<std::result::Result<(), String>>>,
    retired: bool,
}

impl Worker {
    pub fn spawn(key: DeviceKey, options: GenerationOptions) -> Result<Self> {
        let (_, latency) = latency_limit(options)?;
        let config = LiveBudgetConfig::maximize_delivered_without_counter(latency);
        let (owner, endpoint) = pair_transport::channel::<Request, Report>();
        let final_stop = Arc::new(AtomicBool::new(false));
        let stopping = final_stop.clone();
        let opened = Arc::new(AtomicBool::new(false));
        let opened_on_worker = opened.clone();
        let thread = thread::Builder::new()
            .name("frost-async-optical".into())
            .spawn(move || {
                // Callback lives entirely on the GPU thread. Not a shared Gpu,
                // not a borrowed capture device, and no wait for open on owner.
                let result = gpu::run_on_bounded_deferred_without_counter(key, |device| {
                    if device.adapter().key != key {
                        return Err("Cambió la identidad de la GPU".into());
                    }
                    opened_on_worker.store(true, std::sync::atomic::Ordering::Release);
                    device.set_live();
                    let mut policy = LiveBudgetPolicy::new(config)?;
                    let mut prepared = None;
                    endpoint.serve_fallible(|job, context| -> Result<_> {
                        let started = Instant::now();
                        let tag = job.tag();
                        let extent = (
                            u32::from(context.size.width),
                            u32::from(context.size.height),
                        );
                        if context.origin.checked_add(job.deadline())
                            != Some(context.budget.deadline)
                        {
                            return Err("async X2 deadline clock mismatch".into());
                        }
                        if prepared != Some((tag.epoch, extent)) {
                            // A previous ack is already fence-safe. On every new
                            // epoch discard cache and explicitly reserve 1 slot.
                            device.reset_live_epoch();
                            device.reclaim_live_on_worker(|| stopping.load(Relaxed))?;
                            device.ensure_capacity(extent.0, extent.1, 1, Grid::Native8)?;
                            policy.reset();
                            prepared = Some((tag.epoch, extent));
                        }
                        if job.cancelled() || Instant::now() >= context.budget.deadline {
                            return Ok((
                                None,
                                Report {
                                    budget: LiveBudgetReport {
                                        reason: Some(gpu::SkipReason::Deadline),
                                        ..Default::default()
                                    },
                                    wall: started.elapsed(),
                                    reason: Some(gpu::SkipReason::Deadline),
                                },
                            ));
                        }
                        let batch = device.with_live_budget(
                            job.sources(),
                            (extent.0 as usize, extent.1 as usize),
                            3,
                            &[context.ratio],
                            context.budget,
                            &mut policy,
                        )?;
                        let budget = policy.report();
                        // A timed-out batch can return Skip while its Vulkan
                        // submission still owns mapped memory. Never acknowledge
                        // that job before reclaim. Error retires without ack.
                        device.reclaim_live_on_worker(|| stopping.load(Relaxed))?;
                        let slot = batch
                            .slots
                            .into_iter()
                            .next()
                            .ok_or("async X2 worker returned no slot")?;
                        let pixels = match slot.outcome {
                            Outcome::Generated(p) => Some(p),
                            Outcome::Skip => None,
                        };
                        Ok((
                            pixels,
                            Report {
                                budget,
                                wall: started.elapsed(),
                                reason: slot.skip_reason,
                            },
                        ))
                    })
                })
                .map_err(|e| e.to_string());
                opened_on_worker.store(false, std::sync::atomic::Ordering::Release);
                result
            })?;
        // Reserve conservatively two RGB inputs and one output inside the
        // owner's broader CPU QueueBudget. No implicit QHD allocation.
        Ok(Self {
            key,
            opened,
            gate: PairGate::new(1280 * 720 * 3 * 3),
            owner,
            final_stop,
            thread: Some(thread),
            retired: false,
        })
    }

    pub fn start_epoch(&mut self, size: Resolution) -> bool {
        !self.retired
            && size.width <= 1280
            && size.height <= 720
            && self
                .gate
                .start((size.width.into(), size.height.into()))
                .is_ok()
    }

    pub fn offer_planned(
        &mut self,
        pair: PlannedPair,
        size: Resolution,
        origin: Instant,
        now: Duration,
        pacer: &Pacer,
        budget: &BudgetBridge,
    ) -> std::result::Result<(), gpu::SkipReason> {
        let copy = pacer.copy_worst().ok_or(gpu::SkipReason::BudgetUnavailable)?;
        let capture = pacer.capture_worst().ok_or(gpu::SkipReason::BudgetUnavailable)?;
        let slot = pair.slots.first().ok_or(gpu::SkipReason::BudgetUnavailable)?;
        let reserve = copy.saturating_add(capture).saturating_add(Duration::from_millis(1));
        let deadline = slot.due.checked_sub(reserve).ok_or(gpu::SkipReason::Deadline)?;
        let absolute = origin.checked_add(deadline).ok_or(gpu::SkipReason::Deadline)?;
        let request = budget.request(pacer, absolute, 2);
        self.offer(pair, size, origin, now, deadline, request)
    }

    pub fn retire_playback(
        &mut self,
        cadence: &mut Cadenced,
        budget: &mut Option<BudgetBridge>,
        stats: &mut Stats,
        reason: &'static str,
    ) {
        self.retire();
        // Keep all queued original slots and the matched lookahead. Cancel
        // synthetic reservations only; never join on the capture thread.
        cadence.planner.set_delayed_originals_only(true);
        cadence.intermediate.clear();
        *budget = None;
        stats.calibrating_baseline = false;
        stats.fg_device = None;
        stats.generation_fallback = Some(reason);
        stats.processed_copy_fps = None;
        stats.processed_original_latency_p95 = None;
    }

    pub fn drain(
        &mut self,
        cadence: &mut Cadenced,
        budget: &mut Option<BudgetBridge>,
        pacer: &mut Pacer,
        tracker: &mut Tracker,
        stats: &mut Stats,
        diag: &mut Diagnostics,
        now: Duration,
    ) {
        match self.poll(now, |s| cadence.slot_pending(s)) {
            pair_transport::Poll::Empty => {}
            pair_transport::Poll::Disconnected => {
                self.retire_playback(cadence, budget, stats,
                    "FG asíncrona no disponible; originales con escalado");
            }
            pair_transport::Poll::Finished { ready, report, .. } => {
                if let Some(report) = report {
                    diag.busy(report.budget.busy_percent);
                    diag.record(Stage::GpuWall, report.wall);
                    if let Some(gpu) = report.budget.gpu_time.filter(|v| !v.is_zero()) {
                        if report.budget.completed {
                            pacer.gpu(report.budget.wall, gpu);
                            let ms = gpu.as_secs_f64()*1000.;
                            tracker.gpu_ms(now, ms);
                            stats.gpu_ms += ms;
                        }
                    }
                    if let Some(b) = budget.as_mut() {
                        b.report(now, report.budget);
                    }
                    stats.budget_report = Some(report.budget);
                    if let Some(reason) = report.reason.or(report.budget.reason) {
                        note_skip_reason(stats, reason);
                    }
                    if matches!(report.budget.reason,
                        Some(gpu::SkipReason::NoNetGain | gpu::SkipReason::LatencyBudget)) {
                        self.retire_playback(cadence, budget, stats,
                            "FG asíncrona retirada: ganancia o latencia insuficiente");
                        return;
                    }
                }
                match ready {
                    Ok(ready) => {
                        cadence.accept_generated(ready.tag.slot, ready.pixels, now,
                            stats, Some(tracker));
                    }
                    Err(super::pair_gate::Reject::EndpointDuplicate) =>
                        note_skip_reason(stats, gpu::SkipReason::Repeated),
                    Err(super::pair_gate::Reject::Expired) => {
                        if report.is_none_or(|r| r.reason != Some(gpu::SkipReason::Deadline)) {
                            note_skip_reason(stats, gpu::SkipReason::Deadline);
                        }
                    }
                    Err(_) => {}
                }
            }
        }
    }

    pub fn retire(&mut self) {
        self.retired = true;
        self.final_stop.store(true, Relaxed);
        self.owner.shutdown_discard(&mut self.gate);
    }

    pub fn opened_key(&self) -> Option<DeviceKey> {
        (!self.retired && self.opened.load(std::sync::atomic::Ordering::Acquire)
            && self.thread.as_ref().is_some_and(|thread| !thread.is_finished())).then_some(self.key)
    }
    pub fn retired(&self) -> bool {
        self.retired
    }
    pub fn in_flight(&self) -> bool {
        self.gate.in_flight()
    }

    pub fn offer(
        &mut self,
        pair: PlannedPair,
        size: Resolution,
        origin: Instant,
        now: Duration,
        deadline: Duration,
        budget: LiveBudgetRequest,
    ) -> std::result::Result<(), gpu::SkipReason> {
        if self.retired || pair.slots.len() != 1 || pair.ratios.len() != 1 {
            return Err(gpu::SkipReason::BudgetUnavailable);
        }
        let job = self
            .gate
            .try_start(pair.slots[0], now, deadline, pair.left, pair.right)
            .map_err(|why| match why {
                super::pair_gate::Reject::Busy => gpu::SkipReason::Backlog,
                super::pair_gate::Reject::Expired => gpu::SkipReason::Deadline,
                _ => gpu::SkipReason::BudgetUnavailable,
            })?;
        let request = Request {
            origin,
            size,
            ratio: pair.ratios[0],
            budget,
        };
        match self.owner.try_submit(&mut self.gate, job, origin, request) {
            Ok(()) => Ok(()),
            Err(pair_transport::OfferError::Full) => Err(gpu::SkipReason::Backlog),
            Err(pair_transport::OfferError::Disconnected) => {
                self.retire();
                Err(gpu::SkipReason::BudgetUnavailable)
            }
        }
    }

    pub fn poll(
        &mut self,
        now: Duration,
        pending: impl FnOnce(Slot) -> bool,
    ) -> pair_transport::Poll<Report> {
        let result = self.owner.try_poll(&mut self.gate, now, pending);
        if matches!(result, pair_transport::Poll::Disconnected) {
            self.retire();
        }
        result
    }
}

/// Final owner-side guard. A generated slot's target is not a completion
/// deadline: reserve at most one software-refresh interval for its copy,
/// while preserving the measured next-original copy and capture reserve.
pub(super) fn output_deadline(
    cadence: &Cadenced,
    slot: Slot,
    size: Resolution,
    surface_epoch: u64,
    origin: Instant,
    options: GenerationOptions,
    pacer: &Pacer,
    cancelled: bool,
) -> Option<Instant> {
    use frost_vulkan_demo::live_budget::{CurrentOutput, UsefulOutput};
    let Ok((period, _)) = latency_limit(options) else { return None };
    let Some(slot_deadline) = slot.due.checked_add(period).and_then(|t| origin.checked_add(t))
        else { return None };
    let Some(next_original_deadline) = cadence.planner.next_original_deadline()
        .and_then(|t| origin.checked_add(t)) else { return None };
    let Some(capture) = pacer.capture_worst() else { return None };
    let copy = pacer.copy_worst();
    let now = Instant::now();
    let size = (usize::from(size.width), usize::from(size.height));
    let output = UsefulOutput {
        epoch: surface_epoch,
        size,
        slot_deadline,
        next_original_deadline,
        generated_copy_cost: copy,
        original_copy_cost: copy,
        safety_margin: capture.saturating_add(Duration::from_millis(1)),
    };
    output.permit(CurrentOutput {
        epoch: surface_epoch,
        size,
        cancelled,
        original_ready: next_original_deadline <= now,
    }, now).ok()?;
    // Existing admission reserves the generated copy cost at the start.
    // Carry the corresponding absolute completion deadline through upload.
    copy_completion_deadline(output)
}

fn copy_completion_deadline(output: frost_vulkan_demo::live_budget::UsefulOutput) -> Option<Instant> {
    output.latest_copy_start().ok()?.checked_add(output.generated_copy_cost?)
}

#[cfg(test)]
#[test]
fn absolute_completion_deadline_preserves_original_reserve() {
    use frost_vulkan_demo::live_budget::UsefulOutput;
    let base = Instant::now();
    let ms = Duration::from_millis;
    let output = UsefulOutput {
        epoch: 1, size: (64,48), slot_deadline: base + ms(90),
        next_original_deadline: base + ms(80), generated_copy_cost: Some(ms(5)),
        original_copy_cost: Some(ms(7)), safety_margin: ms(3),
    };
    assert_eq!(copy_completion_deadline(output), Some(base + ms(70)));
    let output = UsefulOutput { slot_deadline: base + ms(60), ..output };
    assert_eq!(copy_completion_deadline(output), Some(base + ms(60)));
    let output = UsefulOutput { generated_copy_cost: None, ..output };
    assert!(copy_completion_deadline(output).is_none());
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.retire();
        if let Some(thread) = self.thread.take() {
            // Caller only drops Worker after Surface/capture loop has
            // retired. This may block on driver teardown, never on a live
            // compositor/capture thread; the outer Live stays unfinished.
            match thread.join() {
                Ok(Ok(())) => {}
                Ok(Err(reason)) => eprintln!("FROST_ASYNC_X2 stopped: {reason}"),
                Err(_) => eprintln!("FROST_ASYNC_X2 worker failed"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lookahead_is_included_in_absolute_cap() {
        let mut options = GenerationOptions::new(GenerationMode::X2, 60);
        assert!(latency_limit(options).is_err());
        options.policy = GenerationPolicy::MaximizeCopies;
        let (period, cap) = latency_limit(options).unwrap();
        assert_eq!(options.delay, Duration::from_millis(50));
        assert_eq!(cap, options.delay + period * 2);
        options.delay = Duration::from_millis(100);
        assert!(latency_limit(options).is_err());
    }
}
