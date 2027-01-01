use crate::{hud, windows, Plan, Resolution};
use frost_frame_stats::rolling::{DropStage, Snapshot};
use frost_render::Outcome;
#[path = "diagnostics.rs"]
pub(crate) mod diagnostics;
#[cfg(feature = "large-output-experimental")]
#[path = "optical_capacity.rs"]
pub(crate) mod optical_capacity;
#[path = "rolling_session.rs"]
pub(crate) mod rolling_session;
use frost_vulkan_demo::{adapters::DeviceKey, gpu};
use rolling_session::Tracker;
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
        mpsc, Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub enum CaptureHealth {
    #[default]
    Waiting,
    Live,
    UnchangedPassthrough,
    Reacquiring,
    HiddenTarget,
}
#[derive(Clone, Copy, Default, Debug)]
pub struct Stats {
    /// GUI-selected stable device+driver pin for the current launch.
    pub requested_gpu: Option<DeviceKey>,
    /// Exact Vulkan adapter verified on the opened FG device. None when
    /// opening failed or no device is used; not a claim of generated FPS.
    pub fg_device: Option<DeviceKey>,
    /// A selected spatial device is active only after a checked GPU copy.
    pub scaling_device: Option<DeviceKey>,
    /// Explicit CPU-equivalent fallback for the spatial pilot.
    pub scaling_fallback: Option<&'static str>,
    pub output: Option<Resolution>,
    /// Actual pixels entering the generator, not the output dimensions.
    pub processing: Option<Resolution>,
    /// Captured buffer dimensions before Frost processing.
    pub capture_size: Option<Resolution>,
    pub health: CaptureHealth,
    pub effective_filter: Option<crate::scale::Filter>,
    /// Explicit originals-only fallback; not a measured game/monitor metric.
    pub generation_fallback: Option<&'static str>,
    /// No Frost layer or capture is active: native game is visible after FG retirement.
    /// No capture/copy/physical FPS sample can be inferred from this state.
    pub native_passthrough: bool,
    /// Rolling 1s metrics; actual copies are submissions, never scan-out.
    pub rolling: Option<Snapshot>,
    /// Per-stage measurements sampled only when FROST_DIAGNOSTICS=1.
    pub diagnostics: Option<diagnostics::StageSnapshot>,
    pub capture_samples: u64,
    pub duplicate_samples: u64,
    /// Changes missed between XComposite samples cannot be counted.
    pub source_missed: Option<u64>,
    pub skip_busy: u64,
    pub skip_cut: u64,
    pub skip_deadline: u64,
    pub skip_confidence: u64,
    pub skip_unknown: u64,
    pub skip_backlog: u64,
    pub skip_no_gain: u64,
    pub skip_latency_budget: u64,
    pub skip_source_rate: u64,
    pub skip_budget_unknown: u64,
    pub budget_report: Option<frost_vulkan_demo::live_budget::LiveBudgetReport>,
    /// Real-only Frost copy throughput in the same source/geometry epoch.
    /// It is not the game's un-observed native frame rate.
    pub baseline_fps: Option<f64>,
    pub calibrating_baseline: bool,
    pub processed_copy_fps: Option<f64>,
    /// Matched delayed-original references used only by the async X2 pilot.
    pub baseline_original_latency_p95: Option<Duration>,
    pub processed_original_latency_p95: Option<Duration>,
    pub pilot_lookahead: Option<Duration>,
    /// Original images captured (not necessarily copied). Legacy mode counts
    /// processed originals, not changes missed between XComposite samples.
    pub captured: u64,
    /// Generated images completed by the renderer (some may miss a deadline).
    pub generated_ready: u64,
    /// The X11 copy reply is not a physical scan-out confirmation.
    pub physical_presented: Option<u64>,
    pub source: u64,
    pub generated: u64,
    #[cfg(test)]
    pub distinct: u64,
    #[cfg(test)]
    pub checked_hud: u64,
    pub presented: u64,
    pub skipped: u64,
    pub dropped: u64,
    /// Scheduled/queue rejections and missed copies of known originals.
    pub dropped_originals: u64,
    pub dropped_generations: u64,
    pub elapsed: f64,
    pub gpu_ms: f64,
    pub latency_total_ms: f64,
    pub latency_max_ms: f64,
}

/// Window generation configuration. Fixed modes remain limited by refresh.
/// The original `start` keeps its legacy immediate X2 pacing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GenerationMode {
    Off,
    X2,
    X3,
    X4,
    Adaptive { target_fps: u32 },
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GenerationPolicy {
    #[default]
    PreserveSource,
    MaximizeCopies,
}
#[derive(Clone, Copy, Debug)]
pub struct GenerationOptions {
    pub mode: GenerationMode,
    pub refresh_hz: u32,
    pub min_source_fps: u32,
    pub delay: Duration,
    /// Optional comparison to an actually measured FG-off copy rate. None
    /// is unknown and must never be treated as evidence of improvement.
    pub baseline_copies_per_second: Option<f64>,
    pub policy: GenerationPolicy,
}
impl GenerationOptions {
    pub fn new(mode: GenerationMode, refresh_hz: u32) -> Self {
        Self {
            mode,
            refresh_hz,
            min_source_fps: 20,
            delay: Duration::from_millis(50),
            baseline_copies_per_second: None,
            policy: GenerationPolicy::PreserveSource,
        }
    }
    pub(crate) fn planner(self) -> Option<frost_frame_stats::cadence::Planner> {
        use frost_frame_stats::cadence::{Config, Mode, Planner};
        if self.refresh_hz > 360
            || self.delay > Duration::from_millis(100)
            || self.min_source_fps > 360
            || matches!(self.mode, GenerationMode::Adaptive { target_fps } if target_fps > 360)
        {
            return None;
        }
        let mode = match self.mode {
            GenerationMode::Off | GenerationMode::X2 => Mode::X2,
            GenerationMode::X3 => Mode::X3,
            GenerationMode::X4 => Mode::X4,
            GenerationMode::Adaptive { target_fps } => Mode::Adaptive { target_fps },
        };
        let mut planner = Planner::new(Config {
            mode,
            refresh_hz: self.refresh_hz,
            min_source_fps: self.min_source_fps,
            delay: self.delay,
            capacity: 24,
        })?;
        planner.set_enabled(self.mode != GenerationMode::Off);
        Some(planner)
    }
}

pub enum Input {
    Window(Box<crate::overlay::Target>),
    #[cfg(test)]
    Portal,
    Pattern,
    #[cfg(test)]
    Player(Arc<crate::player::Player>),
}

type Frame = (Instant, Arc<[u8]>);
struct Frames {
    latest: Arc<Mutex<Option<Frame>>>,
    ready: mpsc::Receiver<()>,
}

pub struct Live {
    pub attached: bool,
    pub plan: Plan,
    pub overlay: hud::Overlay,
    pub interpolate: bool,
    stop: Arc<AtomicBool>,
    stats: Arc<Mutex<Stats>>,
    worker: Option<thread::JoinHandle<Result<(), String>>>,
}

impl Live {
    pub fn start(input: Input, interpolate: bool, verify: bool, plan: Plan) -> Self {
        Self::start_on(input, interpolate, verify, plan, None)
    }
    pub fn start_on(input: Input, interpolate: bool, verify: bool, plan: Plan,
        pin: Option<DeviceKey>) -> Self {
        Self::spawn(input, interpolate, verify, plan, None, pin)
    }
    /// Opt-in, paced same-window generation. Advanced cadence is intentionally
    /// not advertised for Demo/preview; a non-window input is rejected.
    pub fn start_with(
        input: Input,
        options: GenerationOptions,
        verify: bool,
        plan: Plan,
    ) -> Result<Self, String> {
        Self::start_with_on(input, options, verify, plan, None)
    }
    pub fn start_with_on(input: Input, options: GenerationOptions, verify: bool,
        plan: Plan, pin: Option<DeviceKey>) -> Result<Self, String> {
        if options.planner().is_none() {
            return Err("Cadencia o latencia fuera de los límites".into());
        }
        if !matches!(input, Input::Window(_)) {
            if options.policy == GenerationPolicy::MaximizeCopies
                && options.mode != GenerationMode::Off
            {
                return Err("Priorizar copias requiere superposición en una ventana".into());
            }
            if matches!(options.mode, GenerationMode::Off | GenerationMode::X2) {
                return Ok(Self::start_on(
                    input,
                    options.mode == GenerationMode::X2,
                    verify,
                    plan,
                    pin,
                ));
            }
            return Err("Cadencia avanzada requiere superponer una ventana X11/XWayland".into());
        }
        Ok(Self::spawn(
            input,
            options.mode != GenerationMode::Off,
            verify,
            plan,
            Some(options),
            pin,
        ))
    }
    fn spawn(
        input: Input,
        interpolate: bool,
        verify: bool,
        plan: Plan,
        options: Option<GenerationOptions>,
        pin: Option<DeviceKey>,
    ) -> Self {
        let res = plan.input;
        let stop = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(Mutex::new(Stats { requested_gpu: pin, ..Stats::default() }));
        let cancel = stop.clone();
        let data = stats.clone();
        let overlay = hud::Overlay::default();
        let hud = overlay.clone();
        let attached = matches!(input, Input::Window(_));
        let worker = thread::spawn(move || {
            if let Input::Window(target) = input {
                return if let Some(options) = options {
                    target.run_with_on(&cancel, &data, &hud, plan, options, pin)
                } else {
                    target.run_on(&cancel, &data, &hud, plan, interpolate, pin)
                };
            }

            let origin = Instant::now();
            // A single producer slot bounds latency. Never accumulate an unbounded video queue.
            let (send, ready) = mpsc::sync_channel(1);
            let latest = Arc::new(Mutex::new(None));
            let recv = Frames {
                latest: latest.clone(),
                ready,
            };
            let flag = cancel.clone();
            let dropped = Arc::new(AtomicU64::new(0));
            let lost = dropped.clone();
            let readback = verify;
            #[cfg(test)]
            let readback = readback
                || matches!(input, Input::Pattern)
                || matches!(&input, Input::Player(player) if player.readback);
            let producer = thread::spawn(move || {
                // Do not let a static screen or repeated compositor frames occupy the slot.
                let mut last: Option<Arc<[u8]>> = None;
                let frame = |rgba: &[u8]| {
                    if flag.load(Relaxed) || last.as_deref() == Some(rgba) {
                        return;
                    }
                    let now = Instant::now();
                    let pixels = Arc::<[u8]>::from(rgba);
                    last = Some(pixels.clone());
                    // A wakeup is already queued for a pending frame. Replace
                    // that frame instead of displaying stale content under load.
                    let replaced = latest.lock().unwrap().replace((now, pixels));
                    if replaced.is_some() {
                        lost.fetch_add(1, Relaxed);
                    } else {
                        let _ = send.try_send(());
                    }
                };
                match input {
                    Input::Pattern => windows::synthetic(res, &flag, frame),
                    Input::Window(_) => unreachable!(),
                    #[cfg(test)]
                    Input::Portal => crate::portal::capture(res, &flag, frame),
                    #[cfg(test)]
                    Input::Player(player) => player.capture(&flag, frame),
                }
            });
            let render = |device: Option<&mut gpu::Gpu>| {
                playback(
                    device,
                    recv,
                    &cancel,
                    &data,
                    &dropped,
                    Options {
                        verify,
                        hud,
                        readback,
                        plan,
                        origin,
                    },
                )
            };
            // The attached spatial worker may have retired asynchronously
            // and still own the GPU. Demo must obey the same process gate.
            let spatial_busy = {
                #[cfg(feature = "gpu-scaling-experimental")]
                { crate::overlay::spatial_gate().busy() }
                #[cfg(not(feature = "gpu-scaling-experimental"))]
                { false }
            };
            let result = if interpolate && spatial_busy {
                if verify {
                    Err("Trabajador de escalado GPU aún retirándose; verificación no disponible".into())
                } else {
                    data.lock().unwrap().generation_fallback = Some("Trabajador de escalado GPU aún retirándose");
                    render(None)
                }
            } else if interpolate {
                // Only recover before playback starts. Do not retry the
                // callback or mask a failed X2 verification as a success.
                let mut pending = Some(render);
                let start = |gpu: &mut gpu::Gpu| {
                    if pin.is_some_and(|key| gpu.adapter().key != key) {
                        return Err("Cambió la identidad de la GPU".into());
                    }
                    gpu.set_live();
                    pending.take().expect("single playback")(Some(gpu))
                };
                let result = if let Some(key) = pin {
                    gpu::run_on(key, None, start)
                } else {
                    gpu::run(start)
                };
                match (result, pending) {
                    (Err(reason), Some(originals)) if !verify => {
                        eprintln!("FG desactivada, se conservan originales y escalado: {reason}");
                        data.lock().unwrap().generation_fallback = Some("Generación no disponible al abrir Vulkan");
                        originals(None)
                    }
                    (result, _) => result,
                }
            } else {
                render(None)
            };
            cancel.store(true, Relaxed);
            let source = producer.join().map_err(|_| "Falló la captura")?;
            result.map_err(|e| e.to_string())?;
            source
        });
        Self {
            attached,
            plan,
            overlay,
            interpolate,
            stop,
            stats,
            worker: Some(worker),
        }
    }
    #[cfg(test)]
    pub(crate) fn blocked_worker_for_test() -> (Self, mpsc::Sender<()>) {
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let (release, wait) = mpsc::channel::<()>();
        let worker = thread::spawn(move || {
            wait.recv_timeout(Duration::from_secs(3))
                .map_err(|_| "Fixture timeout".to_owned())?;
            if !worker_stop.load(Relaxed) {
                return Err("Fixture no recibió Detener".into());
            }
            Ok(())
        });
        (
            Self {
                attached: false,
                plan: Plan::native(Resolution::SD),
                overlay: hud::Overlay::default(),
                interpolate: false,
                stop,
                stats: Arc::new(Mutex::new(Stats::default())),
                worker: Some(worker),
            },
            release,
        )
    }
    pub fn stats(&self) -> Stats {
        *self.stats.lock().unwrap()
    }
    pub fn finished(&self) -> bool {
        self.worker
            .as_ref()
            .is_none_or(|worker| worker.is_finished())
    }
    /// Cancellation is independent of GPU/X11 blocking. The UI retains this
    /// worker until finished before joining it or starting another session.
    pub fn request_stop(&self) {
        self.stop.store(true, Relaxed);
    }
    pub fn finish(&mut self) -> Result<(), String> {
        self.request_stop();
        let Some(worker) = self.worker.take() else {
            return Ok(());
        };
        worker.join().map_err(|_| "Falló el motor")?
    }
}
impl Drop for Live {
    fn drop(&mut self) {
        self.request_stop();
        if let Some(worker) = self.worker.take() {
            // Closing the entire app must not freeze its UI on a GPU fence.
            // All X11 resources belong to worker; its watchdog sees stop,
            // drops the opaque layer independently, and worker owns cleanup.
            // In normal UI Stop, always retain Live until finished instead.
            if worker.is_finished() {
                let _ = worker.join();
            }
        }
    }
}

type ResultBox = Result<(), Box<dyn std::error::Error>>;
struct Options {
    hud: hud::Overlay,
    verify: bool,
    readback: bool,
    plan: Plan,
    origin: Instant,
}
fn playback(
    mut device: Option<&mut gpu::Gpu>,
    frames: Frames,
    stop: &AtomicBool,
    shared: &Mutex<Stats>,
    dropped: &AtomicU64,
    Options {
        hud,
        verify,
        readback,
        plan,
        origin,
    }: Options,
) -> ResultBox {
    let res = plan.input;
    let mut preview: Option<windows::Preview> = None;
    let mut previous: Option<(Instant, Vec<u8>)> = None;
    let mut panel: Option<Arc<hud::Panel>> = None;
    let initial = *shared.lock().unwrap();
    let mut stats = Stats {
        requested_gpu: initial.requested_gpu,
        fg_device: device.as_deref().map(|g| g.adapter().key),
        generation_fallback: initial.generation_fallback,
        ..Stats::default()
    };
    let mut tracker = Tracker::default();
    let mut first = None;
    while !stop.load(Relaxed) {
        if let Some(view) = &preview {
            if !view.open()? {
                break;
            }
        }
        let (at, rgba) = match frames.ready.recv_timeout(Duration::from_millis(30)) {
            Ok(()) => frames
                .latest
                .lock()
                .unwrap()
                .take()
                .expect("frame before wakeup"),
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(_) => {
                // Refresh or remove the HUD even on a paused source. An
                // overlay-only repaint is not a new video presentation.
                let next = hud.lock().unwrap().clone();
                let changed = match (&panel, &next) {
                    (Some(a), Some(b)) => !Arc::ptr_eq(a, b),
                    (None, None) => false,
                    _ => true,
                };
                if changed {
                    if let (Some(view), Some((_, rgb))) = (&mut preview, &previous) {
                        view.present_with_hud(rgb, next.as_deref())?;
                    }
                    panel = next;
                }
                let now = origin.elapsed();
                if tracker.due(now) {
                    stats.rolling = tracker.sample(now, false);
                    *shared.lock().unwrap() = stats;
                }
                continue;
            }
        };
        if rgba.len() != res.pixels() * 4 {
            return Err("Tamaño de captura incorrecto".into());
        }

        let mut rgb = vec![0; res.pixels() * 3];
        for (src, dst) in rgba
            .as_chunks::<4>()
            .0
            .iter()
            .zip(rgb.as_chunks_mut::<3>().0)
        {
            dst.copy_from_slice(&src[..3])
        }

        if previous.as_ref().is_some_and(|(_, last)| *last == rgb) {
            continue;
        }
        let source_at = at.saturating_duration_since(origin);
        tracker.capture(source_at);
        if verify && rgb != windows::pattern(res, stats.source as usize * 2) {
            return Err("La captura difiere del patrón".into());
        }
        if preview.is_none() {
            let view = windows::Preview::scaled(plan, readback)?;
            stats.output = Some(view.size());
            stats.processing = Some(res);
            stats.capture_size = Some(res);
            stats.effective_filter =
                Some(if view.size() == plan.output && plan.output != plan.input {
                    plan.effective_filter()
                } else {
                    crate::scale::Filter::Native
                });
            preview = Some(view)
        }
        let view = preview.as_mut().unwrap();
        panel = hud.lock().unwrap().clone();
        let start = first.get_or_insert(at);
        if let (Some((before, last)), Some(gpu)) = (&previous, device.as_deref_mut()) {
            let interval = at.duration_since(*before);
            if interval <= Duration::from_millis(200) {
                let (out, ms) =
                    gpu.midpoint(last, &rgb, res.width as usize, res.height as usize, 3)?;
                stats.gpu_ms += ms;
                if ms > 0. {
                    tracker.gpu_ms(origin.elapsed(), ms);
                }
                match out {
                    Outcome::Generated(mid) => {
                        let generated_id = tracker.generated(origin.elapsed());
                        if verify && mid != windows::pattern(res, stats.source as usize * 2 - 1) {
                            return Err("Intermedio incorrecto".into());
                        }
                        if stop.load(Relaxed) {
                            break;
                        }
                        #[cfg(test)]
                        if &mid != last && mid != rgb {
                            stats.distinct += 1;
                        }
                        stats.generated_ready += 1;
                        stats.generated += 1;
                        view.present_with_hud(&mid, panel.as_deref())?;
                        if let Some(id) = generated_id {
                            tracker.copy_generated(id, origin.elapsed(), source_at);
                        }
                        stats.presented += 1;
                        // Pace relative to the input clock. Subtract time already spent
                        // waiting in the queue, doing GPU work and copying the midpoint.
                        let half = (interval / 2).min(Duration::from_millis(40));
                        let delay = (half + Duration::from_secs_f64(ms / 1000.))
                            .saturating_sub(at.elapsed());
                        if !delay.is_zero() {
                            thread::sleep(delay.min(half));
                        }
                    }
                    Outcome::Skip => stats.skipped += 1,
                }
            } else {
                stats.skipped += 1
            }
        }
        // Finish a pair already in flight so Stop reports every successful copy.
        view.present_with_hud(&rgb, panel.as_deref())?;
        tracker.copy_original(origin.elapsed(), source_at);
        #[cfg(test)]
        if readback && panel.is_some() {
            stats.checked_hud += 1;
        }
        stats.presented += 1;
        stats.health = CaptureHealth::Live;
        stats.source += 1;
        // The producer replacement counter reports capture losses actually seen,
        // not guessed changes between source samples.
        stats.captured = stats.source + dropped.load(Relaxed);
        // Includes queueing, interpolation and the optional test readback.
        let latency = at.elapsed().as_secs_f64() * 1000.;
        stats.latency_total_ms += latency;
        stats.latency_max_ms = stats.latency_max_ms.max(latency);
        stats.elapsed = start.elapsed().as_secs_f64();
        let drops = dropped.load(Relaxed);
        let now = origin.elapsed();
        tracker.dropped(now, DropStage::Capture, drops.saturating_sub(stats.dropped));
        tracker.backlog(now, usize::from(frames.latest.lock().unwrap().is_some()));
        stats.dropped = drops;
        stats.dropped_originals = stats.dropped;
        stats.rolling = tracker.sample(now, false);
        *shared.lock().unwrap() = stats;
        previous = Some((at, rgb));
        if verify && stats.source == 40 {
            // Keep the windows alive for the GUI's Stop message.
            while !stop.load(Relaxed) {
                thread::sleep(Duration::from_millis(5));
            }
        }
    }
    stats.rolling = tracker.sample(origin.elapsed(), true);
    *shared.lock().unwrap() = stats;
    Ok(())
}

#[test]
fn request_stop_and_drop_do_not_join_blocked_worker() {
    // Simulate renderer waiting on an external API, no capture or GPU.
    let stop = Arc::new(AtomicBool::new(false));
    let (release, wait) = mpsc::channel::<()>();
    let (done, completed) = mpsc::channel::<()>();
    let worker_stop = stop.clone();
    let worker = thread::spawn(move || {
        wait.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(worker_stop.load(Relaxed));
        let _ = done.send(());
        Ok(())
    });
    let live = Live {
        attached: false,
        plan: Plan::native(Resolution::SD),
        overlay: hud::Overlay::default(),
        interpolate: false,
        stop: stop.clone(),
        stats: Arc::new(Mutex::new(Stats::default())),
        worker: Some(worker),
    };
    live.request_stop();
    assert!(stop.load(Relaxed));
    assert!(!live.finished());
    drop(live); // must not join worker still waiting for test release
    release.send(()).unwrap();
    completed.recv_timeout(Duration::from_secs(2)).unwrap();
}

#[test]
#[ignore = "abre el selector de KDE y cancela sin elegir fuente"]
fn cancel_chooser() {
    let mut session = Live::start(Input::Portal, false, false, Plan::native(Resolution::SD));
    thread::sleep(Duration::from_millis(1300));
    let before = Instant::now();
    session.finish().unwrap();
    println!("Cancelación en {:?}", before.elapsed());
    assert_eq!(session.stats().source, 0);
    assert!(before.elapsed() < Duration::from_secs(2));
}

/// Local, opt-in, cumulative for one Surface. Never presentation feedback.
#[derive(Clone,Copy,Debug,Default)]
pub(crate) struct HudTransportStats {
    pub reserved_bytes:u64,
    pub save_on_video_ns:u64,
    pub attempts:u64,
    pub committed:u64,
    pub failed:u64,
    pub unchanged:u64,
    pub deferred:u64,
    pub sent_bytes:u64,
    pub checked_bytes:u64,
    pub committed_bytes:u64,
    pub sent_bands:u64,
    pub checked_bands:u64,
    pub restore_ns:u64,
    pub save_next_ns:u64,
    pub blend_ns:u64,
    pub pack_ns:u64,
    pub upload_ns:u64,
    pub copy_ns:u64,
    pub total_ns:u64,
}
impl HudTransportStats {
    pub(crate) fn add(&mut self, other:Self){
        self.attempts=self.attempts.saturating_add(other.attempts);
        self.committed=self.committed.saturating_add(other.committed);
        self.failed=self.failed.saturating_add(other.failed);
        self.unchanged=self.unchanged.saturating_add(other.unchanged);
        self.deferred=self.deferred.saturating_add(other.deferred);
        self.sent_bytes=self.sent_bytes.saturating_add(other.sent_bytes);
        self.checked_bytes=self.checked_bytes.saturating_add(other.checked_bytes);
        self.committed_bytes=self.committed_bytes.saturating_add(other.committed_bytes);
        self.sent_bands=self.sent_bands.saturating_add(other.sent_bands);
        self.checked_bands=self.checked_bands.saturating_add(other.checked_bands);
        self.restore_ns=self.restore_ns.saturating_add(other.restore_ns);
        self.save_next_ns=self.save_next_ns.saturating_add(other.save_next_ns);
        self.blend_ns=self.blend_ns.saturating_add(other.blend_ns);
        self.pack_ns=self.pack_ns.saturating_add(other.pack_ns);
        self.upload_ns=self.upload_ns.saturating_add(other.upload_ns);
        self.copy_ns=self.copy_ns.saturating_add(other.copy_ns);
        self.total_ns=self.total_ns.saturating_add(other.total_ns);
    }
}
