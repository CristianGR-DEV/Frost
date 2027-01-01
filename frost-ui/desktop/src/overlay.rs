//! X11-only, focused at expiry, fixed EWMH client. Never read pixels from the root,
//! a frame window, another client or the composited desktop.
#[cfg(feature = "large-output-experimental")]
use crate::live::optical_capacity::open_on as open_optical;
use crate::{
    hud,
    live::{
        diagnostics::{Diagnostics, Pacer, Stage},
        rolling_session::Tracker,
        CaptureHealth, GenerationMode, GenerationOptions, GenerationPolicy, Stats,
    },
    scale::{memory, Plan, Scaler},
    Resolution,
};
use frost_frame_stats::{
    cadence::{temporal::Source, Planner, Slot},
    rolling::{
        reference::{Calibration, Evidence},
        DropStage,
    },
    Kind, SubmissionId,
};
use frost_render::Outcome;
#[cfg(not(feature = "large-output-experimental"))]
fn open_optical(pin: Option<DeviceKey>, render: impl FnOnce(&mut gpu::Gpu) -> Result<()>) -> Result<()> {
    match pin {
        Some(key) => gpu::run_on(key, None, render),
        None => gpu::run(render),
    }
}
use frost_vulkan_demo::{
    adapters::DeviceKey,
    gpu,
    live_budget::{
        BudgetInputs, CostEstimate, DeliveryEvidence, DeliveryMetric, DeliveryRate,
        LiveBudgetConfig, LiveBudgetPolicy, LiveBudgetRequest,
    },
};
use std::collections::VecDeque;
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
#[cfg(feature = "large-output-experimental")]
use x11rb::protocol::randr::{ConnectionExt as _, NotifyMask};
use x11rb::{
    connection::Connection,
    protocol::{
        composite::{ConnectionExt as _, Redirect},
        shape::{ConnectionExt as _, SK, SO},
        xproto::*,
        Event,
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

// The asynchronous route requires its own compile-time and runtime opt-in.
#[cfg(any(test, feature = "async-x2-experimental"))]
#[allow(dead_code)]
mod pair_gate;
#[cfg(any(test, feature = "async-x2-experimental"))]
#[allow(dead_code)]
mod pair_transport;
#[cfg(feature = "async-x2-experimental")]
mod async_x2;
mod capture_governor;
#[cfg(feature = "native-flow-capture-experimental")]
mod native_capture;
#[cfg(feature = "native-pair-worker-experimental")]
mod native_worker;

#[cfg(feature = "gpu-scaling-experimental")]
pub(crate) fn spatial_gate() -> &'static crate::gpu_spatial_worker::Gate {
    static GATE: std::sync::OnceLock<crate::gpu_spatial_worker::Gate> = std::sync::OnceLock::new();
    GATE.get_or_init(Default::default)
}

// Only explicit FG admission/memory errors may switch to originals after
// startup. Capture, target identity, and other runtime errors remain fatal.
#[derive(Debug)]
struct FgFallback {
    label: &'static str,
    detail: String,
}
impl std::fmt::Display for FgFallback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.label, self.detail)
    }
}
impl std::error::Error for FgFallback {}
fn memory_fallback(detail: impl std::fmt::Display) -> Box<dyn std::error::Error> {
    Box::new(FgFallback { label: "Presupuesto CPU de generación insuficiente", detail: detail.to_string() })
}

// Typed fallback after a live overlay requires a confirmed hide first.
// Any hide failure is deliberately generic and cannot start another layer.
fn retire_fg_failure(
    reason: Box<dyn std::error::Error>,
    hide: impl FnOnce() -> Result<()>,
) -> Box<dyn std::error::Error> {
    if reason.downcast_ref::<FgFallback>().is_some() {
        if let Err(error) = hide() {
            return format!("No se pudo retirar la capa; no se reinicia la captura: {error}").into();
        }
    }
    reason
}

#[test]
fn runtime_fallback_requires_confirmed_hide() {
    let ordinary: Box<dyn std::error::Error> = "capture failed".into();
    let error = retire_fg_failure(ordinary, || panic!("ordinary errors do not restart"));
    assert_eq!(error.to_string(), "capture failed");
    let retired = retire_fg_failure(memory_fallback("queue full"), || Ok(()));
    assert!(retired.downcast_ref::<FgFallback>().is_some());
    let refused = retire_fg_failure(memory_fallback("queue full"), || Err("X11 failed".into()));
    assert!(refused.downcast_ref::<FgFallback>().is_none());
    assert!(refused.to_string().contains("no se reinicia"));
}

#[cfg(feature = "async-x2-experimental")]
#[derive(Debug)]
struct AsyncSurfacePaused;
#[cfg(feature = "async-x2-experimental")]
impl std::fmt::Display for AsyncSurfacePaused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Captura pausada hasta recuperar la misma ventana")
    }
}
#[cfg(feature = "async-x2-experimental")]
impl std::error::Error for AsyncSurfacePaused {}

#[cfg(feature = "async-x2-experimental")]
fn async_transition(stopping: bool, alive: bool, invalidated: bool, same_rect: bool) -> bool {
    !stopping && alive && (invalidated || !same_rect)
}

#[cfg(all(test, feature = "async-x2-experimental"))]
#[test]
fn async_focus_transition_restarts_only_live_invalidated_target() {
    assert!(async_transition(false, true, true, true)); // focus already restored
    assert!(async_transition(false, true, false, false)); // Alt+Tab or geometry
    assert!(!async_transition(true, true, true, false)); // explicit stop
    assert!(!async_transition(false, false, true, false)); // destroyed target
    assert!(!async_transition(false, true, false, true)); // stale capture, no transition
}

enum CadenceBackend<'a> {
    Synchronous(&'a mut gpu::Gpu),
    #[cfg(feature = "async-x2-experimental")]
    Asynchronous(&'a mut async_x2::Worker),
}
impl CadenceBackend<'_> {
    fn is_async(&self) -> bool {
        match self {
            Self::Synchronous(_) => false,
            #[cfg(feature = "async-x2-experimental")]
            Self::Asynchronous(_) => true,
        }
    }
}

// No overlay remains when the async owner retires. Preserve accumulated
// counters and requested adapter, but do not report an active FG device.
fn clear_async_live_state(stats: &mut Stats) {
    stats.output = None;
    stats.processing = None;
    stats.capture_size = None;
    stats.effective_filter = None;
    stats.health = CaptureHealth::HiddenTarget;
    stats.rolling = None;
    stats.calibrating_baseline = false;
    stats.baseline_fps = None;
    stats.processed_copy_fps = None;
    stats.baseline_original_latency_p95 = None;
    stats.processed_original_latency_p95 = None;
    stats.pilot_lookahead = None;
    stats.fg_device = None;
    stats.budget_report = None;
    stats.diagnostics = None;
}

// Test the *requested* filter, not the resolved filter: FG may internally
// process at 50% and bilinearly restore the window size even with "Sin ampliación".
fn native_fg_fallback(plan: Plan, fallback: Option<&'static str>) -> bool {
    fallback.is_some() && plan.effective_filter() == crate::scale::Filter::Native
}

const NATIVE_FLOW_UNAVAILABLE: &str =
    "FG retirada: procesamiento reducido sin reconstrucción nativa";
const NATIVE_NO_PROCESSING: &str =
    "Juego nativo sin capa: HUD de Frost no disponible sin procesamiento";

// Compare the requested filter, before resolve_window converts a reduced
// Native plan to Bilinear. Never disguise reduced RGB as original pixels.
fn native_flow_unavailable(requested: Plan, resolved: Plan) -> bool {
    requested.effective_filter() == crate::scale::Filter::Native
        && resolved.input != resolved.output
}
fn native_flow_error() -> Box<dyn std::error::Error> {
    Box::new(FgFallback {
        label: NATIVE_FLOW_UNAVAILABLE,
        detail: "La escala de flujo reducida aún no conserva originales a resolución nativa".into(),
    })
}

#[test]
fn native_flow_guard_does_not_change_requested_profile() {
    use crate::scale::{Filter, ProcessingSize};
    let size = Resolution { width: 1920, height: 1080 };
    let reduced = Plan::window_processing(ProcessingSize::Percent(50), Filter::Native);
    let unchanged = reduced;
    let resolved = reduced.resolve_window(size).unwrap();
    assert_eq!(resolved.input, Resolution { width: 960, height: 540 });
    assert_eq!(resolved.effective_filter(), Filter::Bilinear);
    assert!(native_flow_unavailable(reduced, resolved));
    assert_eq!(reduced, unchanged);
    let full = Plan::window_processing(ProcessingSize::Percent(100), Filter::Native);
    assert!(!native_flow_unavailable(full, full.resolve_window(size).unwrap()));
    let scaled = Plan::window_processing(ProcessingSize::Percent(50), Filter::Bilinear);
    assert!(!native_flow_unavailable(scaled, scaled.resolve_window(size).unwrap()));
    assert!(native_flow_error().downcast_ref::<FgFallback>().is_some());
}

fn native_retirement(
    plan: Plan,
    fallback: Option<&'static str>,
    hide: impl FnOnce() -> Result<()>,
) -> Result<()> {
    if native_fg_fallback(plan, fallback) {
        let reason = Box::new(FgFallback {
            label: fallback.expect("explicit retirement"),
            detail: "Se retira la capa sin copiar originales".into(),
        });
        return Err(retire_fg_failure(reason, hide));
    }
    Ok(())
}

#[test]
fn native_retirement_respects_the_requested_filter() {
    use crate::scale::{Filter, ProcessingSize};
    let native = Plan::window_processing(ProcessingSize::Percent(50), Filter::Native);
    let scaled = Plan::window_processing(ProcessingSize::Percent(50), Filter::Bilinear);
    assert!(!native_fg_fallback(native, None));
    assert!(native_fg_fallback(native, Some("no gain")));
    assert!(!native_fg_fallback(scaled, Some("no gain")));
    assert!(native_retirement(scaled, Some("no gain"), || panic!("keep scaling")).is_ok());
    let refused = native_retirement(native, Some("no gain"), || Err("X11 failed".into())).unwrap_err();
    assert!(refused.downcast_ref::<FgFallback>().is_none());
    let retired = native_retirement(native, Some("no gain"), || Ok(())).unwrap_err();
    assert_eq!(retired.downcast_ref::<FgFallback>().unwrap().label, "no gain");
}

// Both openers invoke the callback synchronously, only after device setup.
// Once playback starts, propagate every error without restarting capture.
fn finish_open(
    started: bool,
    result: Result<()>,
    originals: impl FnOnce(&'static str) -> Result<()>,
) -> Result<()> {
    match result {
        Err(reason) => {
            let label = if !started {
                if reason.to_string().contains("GPU load monitor unavailable") {
                    "No se puede medir la carga de la GPU seleccionada"
                } else {
                    "Generación no disponible al abrir Vulkan"
                }
            } else if let Some(fallback) = reason.downcast_ref::<FgFallback>() {
                fallback.label
            } else {
                return Err(reason);
            };
            eprintln!("{label}. Se mantiene el juego original; escalado solo si se aplica una capa. {reason}");
            originals(label)
        }
        Ok(()) => Ok(()),
    }
}

fn play_optical_or_originals(
    pin: Option<DeviceKey>,
    render: impl FnOnce(&mut gpu::Gpu) -> Result<()>,
    originals: impl FnOnce(&'static str) -> Result<()>,
) -> Result<()> {
    let mut started = false;
    let result = open_optical(pin, |device| {
        if pin.is_some_and(|key| key != device.adapter().key) {
            return Err("Cambió la identidad de la GPU".into());
        }
        started = true;
        device.set_live();
        render(device)
    });
    finish_open(started, result, originals)
}

#[test]
fn only_admission_failure_starts_originals() {
    let mut calls = 0;
    let result = finish_open(false, Err("counter unavailable".into()), |_| {
        calls += 1;
        Ok(())
    });
    assert!(result.is_ok());
    assert_eq!(calls, 1);
    let result = finish_open(true, Err("capture failed".into()), |_| panic!("restarted"));
    assert_eq!(result.unwrap_err().to_string(), "capture failed");
    assert!(finish_open(true, Ok(()), |_| panic!("restarted")).is_ok());
    let result = finish_open(false, Err("no GPU".into()), |_| Err("surface failed".into()));
    assert_eq!(result.unwrap_err().to_string(), "surface failed");
    assert!(finish_open(true, Err(memory_fallback("queue full")), |reason| {
        assert_eq!(reason, "Presupuesto CPU de generación insuficiente");
        Ok(())
    }).is_ok());
}

x11rb::atom_manager! { Atoms: Cookies{
    _NET_CLIENT_LIST, _NET_ACTIVE_WINDOW, _NET_WM_NAME, UTF8_STRING,
    _NET_WM_PID,_NET_WM_STATE,_NET_WM_STATE_SKIP_TASKBAR,_NET_WM_STATE_SKIP_PAGER,_NET_WM_STATE_HIDDEN,
    _NET_WM_WINDOW_TYPE,_NET_WM_WINDOW_TYPE_NORMAL,_NET_WM_WINDOW_TYPE_TOOLTIP,WM_TRANSIENT_FOR,
}}
use std::sync::mpsc;
mod window_selection;
pub use window_selection::{list_windows, WindowEntry, WindowIdentity};

// The GUI may be busy rendering when the countdown expires. Only this
// one-shot worker samples the target. Dropping it cancels without capturing.
pub struct Deadline {
    _cancel: mpsc::Sender<()>,
    result: mpsc::Receiver<std::result::Result<Target, String>>,
}
impl Deadline {
    pub fn new(end: Instant) -> Self {
        Self::new_with_selected(end, None)
    }
    pub fn new_with_selected(end: Instant, selected: Option<WindowIdentity>) -> Self {
        let (cancel, timer) = mpsc::channel();
        let (send, result) = mpsc::channel();
        thread::spawn(move || {
            let expired = |at: Instant| {
                matches!(
                    timer.recv_timeout(at.saturating_duration_since(Instant::now())),
                    Err(mpsc::RecvTimeoutError::Timeout)
                )
            };
            let lead = if selected.is_some() {
                Duration::from_millis(200)
            } else {
                Duration::from_secs(1)
            };
            if !expired(end.checked_sub(lead).unwrap_or(end)) {
                return;
            }
            // Prepare the lifetime witness before expiry, on the very same
            // connection that will bind and capture the automatic target.
            let target = match selected {
                Some(identity) => {
                    let display = Display::connect();
                    if !expired(end) { return; }
                    display.and_then(|display| Target::selected(display, identity))
                }
                None => {
                    let armed = Display::connect().and_then(AutoSnapshot::arm);
                    if !expired(end) { return; }
                    armed.and_then(|armed| armed.finish(Some(end)))
                }
            }.map_err(|e| e.to_string());
            let _ = send.send(target);
        });
        Self {
            _cancel: cancel,
            result,
        }
    }
    pub fn poll(&self) -> Option<std::result::Result<Target, String>> {
        match self.result.try_recv() {
            Ok(v) => Some(v),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(_) => Some(Err("Falló la detección de ventana".into())),
        }
    }
}
struct Display {
    c: RustConnection,
    root: Window,
    a: Atoms,
    screen: usize,
}
impl Display {
    fn connect() -> Result<Self> {
        let (c, screen) = x11rb::connect(None)?;
        let root = c.setup().roots[screen].root;
        let a = Atoms::new(&c)?.reply()?;
        Ok(Self { c, root, a, screen })
    }
    fn windows(&self, property: Atom) -> Result<Vec<Window>> {
        let r = self
            .c
            .get_property(false, self.root, property, AtomEnum::WINDOW, 0, 4096)?
            .reply()?;
        if r.type_ == 0 && r.value.is_empty() {
            return Ok(Vec::new());
        }
        if r.type_ != AtomEnum::WINDOW.into() || r.format != 32 || r.bytes_after != 0 {
            return Err("Lista EWMH de ventanas incompleta o inválida".into());
        }
        let values = r.value32().ok_or("Lista EWMH de ventanas inválida")?.collect();
        Ok(values)
    }

    fn focused_client(&self, deadline: Option<Instant>) -> Result<Window> {
        check_snapshot_time(deadline, Instant::now())?;
        let active = self.windows(self.a._NET_ACTIVE_WINDOW)?;
        // Bound both sides of the actual active-property round trip. A
        // queued/stalled request cannot silently sample a later window.
        check_snapshot_time(deadline, Instant::now())?;
        let &[id] = active.as_slice() else {
            return Err("Sin ventana activa X11 o XWayland".into());
        };
        // EWMH identifies the actual managed client, not the WM frame or a
        // small focused child. Never search arbitrary siblings or the root.
        if id <= 1 || id == self.root || !self.windows(self.a._NET_CLIENT_LIST)?.contains(&id) {
            return Err("Activa una ventana X11 o XWayland antes de llegar a cero".into());
        }
        Ok(id)
    }

}

fn check_snapshot_time(deadline: Option<Instant>, observed: Instant) -> Result<()> {
    if deadline.is_some_and(|end| observed.saturating_duration_since(end) > Duration::from_millis(50)) {
        return Err("Detección tardía. Vuelve a iniciar.".into());
    }
    Ok(())
}

/// One bounded, private connection witnesses existing client lifetimes before
/// the timer expires. The active property is not sampled until expiry. A new
/// or reused XID without a continuous witness is never substituted.
struct AutoSnapshot {
    d: Display,
    watched: Vec<Window>,
}
impl AutoSnapshot {
    fn arm(d: Display) -> Result<Self> {
        let mut clients = d.windows(d.a._NET_CLIENT_LIST)?;
        if clients.len() > 512 {
            return Err("Demasiadas ventanas X11 para una detección inequívoca.".into());
        }
        clients.sort_unstable();
        clients.dedup();
        let mut watched = Vec::with_capacity(clients.len());
        for id in clients {
            if id <= 1 || id == d.root { continue; }
            // Destruction before a successful subscription is not witnessed;
            // refuse that ID rather than trying to subscribe at expiry.
            if d.c.change_window_attributes(id, &ChangeWindowAttributesAux::new()
                .event_mask(EventMask::STRUCTURE_NOTIFY))?.check().is_ok() {
                watched.push(id);
            }
        }
        Ok(Self { d, watched })
    }

    fn finish(self, deadline: Option<Instant>) -> Result<Target> {
        let id = self.d.focused_client(deadline)?;
        if !self.watched.contains(&id) {
            return Err("La ventana activa cambió durante la preparación; vuelve a iniciar.".into());
        }
        // The snapshot and client-list round trips synchronize already-sent
        // events. Refuse a destroyed ID even if its number is reused, and
        // bound the work if a busy server inundates this connection.
        let mut drained = false;
        for _ in 0..4096 {
            match self.d.c.poll_for_event()? {
                Some(Event::DestroyNotify(event)) if event.window == id => {
                    return Err("La ventana activa se cerró durante la detección; vuelve a iniciar.".into());
                }
                Some(Event::Error(e)) => return Err(format!("X11: {:?}", e.error_kind).into()),
                Some(_) => {}
                None => { drained = true; break; }
            }
        }
        if !drained {
            return Err("Demasiados eventos X11; vuelve a iniciar.".into());
        }
        // Drop only this connection's subscriptions to other clients before
        // handing it to the capture worker. Keep the chosen subscription
        // continuously through bind and all subsequent pixel checks.
        for other in self.watched.into_iter().filter(|&other| other != id) {
            if let Ok(cookie) = self.d.c.change_window_attributes(other,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::NO_EVENT)) {
                cookie.ignore_error();
            }
        }
        let target = Target::bind(self.d, id, false)?;
        match target.checked_rect(None)? {
            Ok(_) if target.events()? => Ok(target),
            Ok(_) => Err("La ventana activa se cerró durante la detección.".into()),
            Err(reason) => Err(reason.detail().into()),
        }
    }
}

// ICCCM WM_CLASS: exactly instance and class, each NUL-terminated. Avoid
// normalization/substring matching. A malformed property supplies no hint.
fn exact_class(raw: &[u8]) -> Option<String> {
    let mut fields = raw.strip_suffix(&[0])?.split(|&b| b == 0);
    let instance = std::str::from_utf8(fields.next()?).ok()?;
    let class = std::str::from_utf8(fields.next()?).ok()?;
    if instance.is_empty()
        || class.is_empty()
        || fields.next().is_some()
        || instance.contains(char::is_control)
        || class.contains(char::is_control)
    {
        return None;
    }
    Some(class.to_owned())
}

pub struct Target {
    pin: Option<DeviceKey>,
    explicit: bool,
    selection: Option<WindowIdentity>,
    dead: std::cell::Cell<bool>,
    invalidated: std::cell::Cell<bool>,
    redirected: std::cell::Cell<bool>,
    d: Display,
    id: Window,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rect {
    x: i16,
    y: i16,
    size: Resolution,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NotVisible {
    ActiveClient,
    InputFocus,
    Hidden,
    TooSmall(Resolution),
    NonRectangular,
    OtherScreen,
    UnmanagedFrame,
    Covered,
}
impl NotVisible {
    fn may_wait(self) -> bool {
        matches!(self, Self::ActiveClient | Self::InputFocus | Self::Hidden | Self::Covered)
    }

    fn detail(self) -> String {
        match self {
            Self::ActiveClient => "La ventana perdió el foco activo de X11/XWayland.".into(),
            Self::InputFocus => "El foco de entrada no está en el cliente X11 activo; vuelve al juego antes de que termine la cuenta atrás.".into(),
            Self::Hidden => "La ventana está oculta o no visible; restáurala antes de iniciar.".into(),
            Self::TooSmall(size) => format!("El cliente mide {size}; el mínimo es 160 × 90."),
            Self::NonRectangular => "La ventana tiene una región no rectangular.".into(),
            Self::OtherScreen => "La ventana no está en la pantalla X11 seleccionada.".into(),
            Self::UnmanagedFrame => "No se pudo identificar el marco del cliente X11.".into(),
            Self::Covered => "Otra ventana X11 tapa el cliente; cierra el menú o vuelve al juego.".into(),
        }
    }
}

fn validate_client_geometry(root: Window, expected_root: Window, border: u16, depth: u8,
    size: Resolution) -> Result<()>
{
    if border != 0 || !matches!(depth, 24 | 32) || root != expected_root {
        return Err(format!("Formato de cliente X11 incompatible ({size}, profundidad {depth}, borde {border})").into());
    }
    #[cfg(not(feature = "large-output-experimental"))]
    if size.width > Scaler::CLIENT_LIMIT.width || size.height > Scaler::CLIENT_LIMIT.height {
        return Err(format!("Ventana {size} supera el límite actual de salida {}", Scaler::CLIENT_LIMIT).into());
    }
    if size.width < 160 || size.height < 90 {
        return Err(NotVisible::TooSmall(size).detail().into());
    }
    Ok(())
}

impl Target {
    #[cfg(test)]
    fn focused(d: Display) -> Result<Self> {
        AutoSnapshot::arm(d)?.finish(None)
    }

    fn bind(d: Display, id: Window, explicit: bool) -> Result<Self> {
        if id <= 1 || id == d.root || !d.windows(d.a._NET_CLIENT_LIST)?.contains(&id) {
            return Err("El cliente X11 ya no está en la lista de ventanas.".into());
        }
        // StructureNotify belongs only to our own connection. Destruction
        // invalidates this binding permanently, even if X reuses the number.
        d.c.change_window_attributes(
            id,
            &ChangeWindowAttributesAux::new()
                .event_mask(EventMask::STRUCTURE_NOTIFY | EventMask::FOCUS_CHANGE),
        )?
        .check()?;
        d.identify_client(id)?;
        let screen = &d.c.setup().roots[d.screen];
        let visual = screen
            .allowed_depths
            .iter()
            .flat_map(|depth| depth.visuals.iter())
            .find(|v| v.visual_id == screen.root_visual)
            .ok_or("Visual ausente")?;
        if screen.root_depth != 24
            || d.c.setup().image_byte_order != ImageOrder::LSB_FIRST
            || (visual.red_mask, visual.green_mask, visual.blue_mask) != (0xff0000, 0xff00, 0xff)
            || !d
                .c
                .setup()
                .pixmap_formats
                .iter()
                .any(|f| f.depth == 24 && f.bits_per_pixel == 32)
        {
            return Err("Se necesita X11 BGRX de 24 bits".into());
        }
        let version = d.c.shape_query_version()?.reply()?;
        if (version.major_version, version.minor_version) < (1, 1) {
            return Err("XShape sin región de entrada".into());
        }
        d.c.composite_query_version(0, 4)?.reply()?;
        #[cfg(feature = "large-output-experimental")]
        {
            // RandR topology changes invalidate a surface before any remap.
            d.c.randr_query_version(1, 5)?.reply()?;
            d.c.randr_select_input(
                d.root,
                NotifyMask::SCREEN_CHANGE | NotifyMask::CRTC_CHANGE | NotifyMask::OUTPUT_CHANGE,
            )?
            .check()?;
        }
        Ok(Self {
            pin: None,
            explicit,
            selection: None,
            d,
            id,
            dead: std::cell::Cell::new(false),
            invalidated: std::cell::Cell::new(false),
            redirected: std::cell::Cell::new(false),
        })
    }
    /// Read exact profile hints only for the already bound, still-valid
    /// target. These client properties are advisory, not authentication and
    /// never grant capture permission. No scanning other windows or paths.
    pub fn identity(&self) -> Option<(Option<std::path::PathBuf>, Option<String>)> {
        use std::{fs, os::unix::fs::MetadataExt};
        let valid = || {
            if self.events().ok() != Some(true) {
                return false;
            }
            if self.explicit {
                // An explicitly selected client can be hidden/unfocused. Its
                // advisory profile metadata remains attributable to that exact
                // live client; this grants no capture while backgrounded.
                return self.selection.as_ref().is_some_and(|identity| identity.matches(&self.d))
                    && self.d.windows(self.d.a._NET_CLIENT_LIST)
                    .is_ok_and(|clients| clients.contains(&self.id))
                    && self.events().ok() == Some(true);
            }
            !self.invalidated.get() && self.rect(None).ok().flatten().is_some()
        };
        if !valid() {
            return None;
        }
        let class = self
            .d
            .c
            .get_property(false, self.id, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .and_then(|property| {
                if property.format == 8 && property.bytes_after == 0 {
                    exact_class(&property.value)
                } else {
                    None
                }
            });
        let pid = || {
            self.d
                .c
                .get_property(
                    false,
                    self.id,
                    self.d.a._NET_WM_PID,
                    AtomEnum::CARDINAL,
                    0,
                    1,
                )
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .and_then(|property| {
                    if property.bytes_after != 0 || property.format != 32 {
                        return None;
                    }
                    let mut values = property.value32()?;
                    let pid = values.next()?;
                    (pid > 1 && pid != std::process::id() && values.next().is_none()).then_some(pid)
                })
        };
        let exe = pid().and_then(|id| {
            let proc = std::path::PathBuf::from(format!("/proc/{id}"));
            // Client PID is an advisory property. Restrict its executable hint
            // to same-owner, live procfs entries; path is never executed/opened.
            if fs::metadata(&proc).ok()?.uid() != fs::metadata("/proc/self").ok()?.uid() {
                return None;
            }
            let path = fs::read_link(proc.join("exe")).ok()?;
            (path.is_absolute()
                && !path.as_os_str().as_encoded_bytes().ends_with(b" (deleted)")
                && pid() == Some(id))
            .then_some(path)
        });
        valid().then_some((exe, class))
    }

    fn events(&self) -> Result<bool> {
        if self.dead.get() {
            return Ok(false);
        }
        while let Some(event) = self.d.c.poll_for_event()? {
            match event {
                Event::DestroyNotify(e) if e.window == self.id => {
                    self.dead.set(true);
                    if self.explicit {
                        return Err("La ventana seleccionada se cerró; vuelve a seleccionarla.".into());
                    }
                    return Ok(false);
                }
                Event::ConfigureNotify(e) if e.window == self.id => self.invalidated.set(true),
                Event::UnmapNotify(e) if e.window == self.id => self.invalidated.set(true),
                Event::FocusOut(e) if e.event == self.id => self.invalidated.set(true),
                #[cfg(feature = "large-output-experimental")]
                Event::RandrScreenChangeNotify(_) | Event::RandrNotify(_) => {
                    self.invalidated.set(true)
                }
                Event::Error(e) => return Err(format!("X11: {:?}", e.error_kind).into()),
                _ => {}
            }
        }
        Ok(true)
    }
    #[cfg(feature = "large-output-experimental")]
    fn monitor_extent(&self, rect: Rect) -> Result<Resolution> {
        let reply = self.d.c.randr_get_monitors(self.d.root, true)?.reply()?;
        let contains = |m: &x11rb::protocol::randr::MonitorInfo| {
            let (x, y) = (i32::from(rect.x), i32::from(rect.y));
            x >= i32::from(m.x)
                && y >= i32::from(m.y)
                && x + i32::from(rect.size.width) <= i32::from(m.x) + i32::from(m.width)
                && y + i32::from(rect.size.height) <= i32::from(m.y) + i32::from(m.height)
        };
        let m = reply
            .monitors
            .iter()
            .filter(|m| contains(m))
            .min_by_key(|m| u32::from(m.width) * u32::from(m.height))
            .ok_or("La ventana debe caber entera en un monitor activo; no se recorta ni estira")?;
        Ok(Resolution {
            width: m.width,
            height: m.height,
        })
    }
    #[cfg(feature = "large-output-experimental")]
    fn memory_allowance() -> Result<u64> {
        let mem = std::fs::read_to_string("/proc/meminfo")?;
        let available = mem.lines()
            .find(|line| line.starts_with("MemAvailable:"))
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|kb| kb.parse::<u64>().ok())
            .and_then(|kb| kb.checked_mul(1024))
            .ok_or("No se pudo determinar presupuesto de memoria disponible")?;
        Ok(available / 8)
    }

    #[cfg(feature = "large-output-experimental")]
    fn validate_geometry(&self, rect: Rect, plan: Plan, fg: bool) -> Result<Plan> {
        let monitor = self.monitor_extent(rect)?;
        let actual = plan.resolve_window(rect.size)?;
        actual.validate_transport(monitor, fg, Self::memory_allowance()?)?;
        Ok(actual)
    }

    fn cadence_memory(&self, rect: Rect, plan: Plan, options: GenerationOptions)
        -> Result<(Plan, memory::QueueBudget)>
    {
        let actual = plan.resolve_window(rect.size)?;
        let slots = cadence_batch_slots(options.mode);
        #[cfg(feature = "large-output-experimental")]
        let queue = {
            let monitor = self.monitor_extent(rect)?;
            let allowance = Self::memory_allowance()?;
            // If scaling alone cannot fit, do not report an FG-only fallback.
            actual.validate_transport(monitor, false, allowance)?;
            actual.transport_budget(monitor, Some(slots), allowance)
                .map_err(memory_fallback)?
                .ok_or("Falta presupuesto de cola")?
        };
        #[cfg(not(feature = "large-output-experimental"))]
        let queue = memory::QueueBudget::select(
            memory::rgb_bytes(actual.input.width.into(), actual.input.height.into())?,
            slots, None,
        ).map_err(memory_fallback)?;
        Ok((actual, queue))
    }

    // One automatic Composite redirect per selected target/connection, even
    // when an explicit FG admission failure starts the originals-only path.
    fn redirect_once(&self) -> Result<()> {
        if !self.redirected.get() {
            self.d.c.composite_redirect_window(self.id, Redirect::AUTOMATIC)?.check()?;
            self.redirected.set(true);
        }
        Ok(())
    }

    // Release only Frost's own automatic Composite redirect. This route
    // creates no overlay, captures no pixels and polls target lifetime only.
    fn keep_native_visible(
        &self,
        stop: &AtomicBool,
        shared: &Mutex<Stats>,
        reason: &'static str,
    ) -> Result<()> {
        if self.redirected.get() {
            self.d.c.composite_unredirect_window(self.id, Redirect::AUTOMATIC)?.check()?;
            self.redirected.set(false);
        }
        eprintln!("FROST_LIFECYCLE event=native_passthrough reason={reason:?} capture=false hud=false fg=false");
        let mut state = shared.lock().unwrap();
        clear_async_live_state(&mut state);
        state.requested_gpu = self.pin;
        state.scaling_device = None;
        state.scaling_fallback = None;
        state.generation_fallback = Some(reason);
        state.native_passthrough = true;
        drop(state);
        while !stop.load(Relaxed) && self.events()? {
            thread::sleep(Duration::from_millis(50));
        }
        Ok(())
    }

    fn rect(&self, layer: Option<Window>) -> Result<Option<Rect>> {
        Ok(self.checked_rect(layer)?.ok())
    }

    fn checked_rect(&self, layer: Option<Window>) -> Result<std::result::Result<Rect, NotVisible>> {
        let d = &self.d;
        if d.windows(d.a._NET_ACTIVE_WINDOW)? != [self.id] {
            return Ok(Err(NotVisible::ActiveClient));
        }
        let mut focus = d.c.get_input_focus()?.reply()?.focus;
        for _ in 0..16 {
            if focus == self.id {
                break;
            }
            if focus <= 1 || focus == d.root {
                return Ok(Err(NotVisible::InputFocus));
            }
            focus = d.c.query_tree(focus)?.reply()?.parent;
        }
        if focus != self.id {
            return Ok(Err(NotVisible::InputFocus));
        }
        let attr = d.c.get_window_attributes(self.id)?.reply()?;
        if attr.map_state != MapState::VIEWABLE || attr.override_redirect {
            return Ok(Err(NotVisible::Hidden));
        }
        let g = d.c.get_geometry(self.id)?.reply()?;
        let size = Resolution { width: g.width, height: g.height };
        if g.width < 160 || g.height < 90 {
            return Ok(Err(NotVisible::TooSmall(size)));
        }
        validate_client_geometry(g.root, d.root, g.border_width, g.depth, size)?;
        if d.c.shape_query_extents(self.id)?.reply()?.bounding_shaped {
            return Ok(Err(NotVisible::NonRectangular));
        }
        let pos = d.c.translate_coordinates(self.id, d.root, 0, 0)?.reply()?;
        if !pos.same_screen {
            return Ok(Err(NotVisible::OtherScreen));
        }
        // Walk from the client through any WM frame. Refuse to cover an
        // overlapping X11 popup even when it does not take input focus.
        let mut frame = self.id;
        for _ in 0..16 {
            let parent = d.c.query_tree(frame)?.reply()?.parent;
            if parent == d.root {
                break;
            }
            frame = parent;
        }
        let stack = d.c.query_tree(d.root)?.reply()?.children;
        let Some(index) = stack.iter().position(|&w| w == frame) else {
            return Ok(Err(NotVisible::UnmanagedFrame));
        };
        for &w in &stack[index + 1..] {
            if Some(w) == layer {
                continue;
            }
            let Ok(a) = d.c.get_window_attributes(w)?.reply() else {
                return Ok(Err(NotVisible::Covered));
            };
            if a.class == WindowClass::INPUT_ONLY || a.map_state != MapState::VIEWABLE {
                continue;
            }
            let Ok(other) = d.c.get_geometry(w)?.reply() else {
                return Ok(Err(NotVisible::Covered));
            };
            let overlaps = |x: i16, width: u16, y: i16, length: u16| {
                i32::from(x) < i32::from(y) + i32::from(length) + 2 * i32::from(other.border_width)
                    && i32::from(y) < i32::from(x) + i32::from(width)
            };
            if overlaps(pos.dst_x, g.width, other.x, other.width)
                && overlaps(pos.dst_y, g.height, other.y, other.height)
            {
                return Ok(Err(NotVisible::Covered));
            }
        }
        Ok(Ok(Rect {
            x: pos.dst_x,
            y: pos.dst_y,
            size: Resolution {
                width: g.width,
                height: g.height,
            },
        }))
    }
}

// XPresent (notably fullscreen XWayland/GLX) can replace a redirected
// pixmap when a client flips. A named handle from startup can freeze forever.
// Each capture owns its current named handle only through GetImage.
struct NamedPixmap<'a> {
    connection: &'a RustConnection,
    id: Pixmap,
}
impl<'a> NamedPixmap<'a> {
    fn current(connection: &'a RustConnection, client: Window) -> Result<Self> {
        let id = connection.generate_id()?;
        connection
            .composite_name_window_pixmap(client, id)?
            .check()?;
        Ok(Self { connection, id })
    }
}
impl Drop for NamedPixmap<'_> {
    fn drop(&mut self) {
        if let Ok(cookie) = self.connection.free_pixmap(self.id) {
            cookie.ignore_error();
        }
        let _ = self.connection.flush();
    }
}

const STALE_LIMIT: Duration = Duration::from_millis(200);
#[derive(Default)]
struct WatchState {
    active: AtomicBool,
    stop: AtomicBool,
    tripped: AtomicBool,
    pulse: AtomicU64,
    displayed: AtomicU64,
}
impl WatchState {
    fn expired(&self, now: u64) -> bool {
        self.active.load(std::sync::atomic::Ordering::Acquire)
            && [self.pulse.load(Relaxed), self.displayed.load(Relaxed)]
                .into_iter()
                .any(|stamp| now.saturating_sub(stamp) >= STALE_LIMIT.as_millis() as u64)
    }

    fn retire(&self, now: u64, stopping: bool) -> bool {
        if stopping || self.expired(now) {
            self.tripped.store(true, Relaxed);
        }
        self.tripped.load(Relaxed)
    }

    fn tick(
        &self,
        now: u64,
        stopping: bool,
        shared: Option<&Mutex<Stats>>,
        hide: impl FnOnce(),
    ) -> bool {
        if !self.retire(now, stopping) {
            return false;
        }
        // Repeat on every tick, even after reporting, to cover late X11 maps.
        hide();
        if let Some(shared) = shared {
            let Ok(mut stats) = shared.try_lock() else {
                return false;
            };
            stats.health = if stopping {
                CaptureHealth::HiddenTarget
            } else {
                CaptureHealth::UnchangedPassthrough
            };
            stats.output = None;
            stats.processing = None;
            stats.capture_size = None;
            stats.effective_filter = None;
            stats.rolling = None;
        }
        true
    }
}

fn motion_ready(warmup: &mut Option<Instant>, now: Instant) -> bool {
    if warmup.is_some_and(|last| now.saturating_duration_since(last) < STALE_LIMIT) {
        *warmup = None;
        true
    } else {
        *warmup = Some(now);
        false
    }
}

struct Watchdog {
    state: Arc<WatchState>,
    start: Instant,
    worker: Option<thread::JoinHandle<()>>,
    cancel: Option<Arc<AtomicBool>>,
}
impl Watchdog {
    fn new(
        window: Window,
        shared: Option<Arc<Mutex<Stats>>>,
        cancel: Option<Arc<AtomicBool>>,
    ) -> Result<Self> {
        // Independent X11 connection can expose the source even if the capture
        // worker is blocked in readback, scaling or GPU fence. Only owns the
        // ID of this Frost-created overlay, never the source or another window.
        let (connection, _) = x11rb::connect(None)?;
        let state = Arc::new(WatchState::default());
        let start = Instant::now();
        let guard = state.clone();
        let stopping = cancel.clone();
        let worker = thread::spawn(move || {
            let mut pending = shared.as_deref();
            while !guard.stop.load(Relaxed) {
                let elapsed = start.elapsed().as_millis() as u64;
                let stopping = stopping.as_ref().is_some_and(|stop| stop.load(Relaxed));
                if guard.tick(elapsed, stopping, pending, || {
                    if let Ok(cookie) = connection.unmap_window(window) {
                        cookie.ignore_error();
                        let _ = connection.flush();
                    }
                }) {
                    pending = None;
                }
                thread::sleep(Duration::from_millis(10));
            }
        });
        Ok(Self {
            state,
            start,
            worker: Some(worker),
            cancel,
        })
    }
    fn touch(&self) {
        self.state
            .pulse
            .store(self.start.elapsed().as_millis() as u64, Relaxed);
    }
    fn arm(&self, frame: Instant) {
        self.displayed(frame);
        self.state.active.store(true, std::sync::atomic::Ordering::Release);
    }
    fn displayed(&self, frame: Instant) {
        let stamp = frame.saturating_duration_since(self.start).as_millis() as u64;
        self.state.displayed.store(stamp, Relaxed);
    }
    fn tripped(&self) -> bool {
        self.state.retire(
            self.start.elapsed().as_millis() as u64,
            self.cancel.as_ref().is_some_and(|stop| stop.load(Relaxed)),
        )
    }
    fn allows(&self, frame: Instant, now: Instant) -> bool {
        if now.saturating_duration_since(frame) >= STALE_LIMIT {
            self.state.tripped.store(true, Relaxed);
        }
        !self.tripped()
    }
    fn ready(&self) {
        self.state.active.store(false, Relaxed);
        self.touch();
    }
}
#[cfg(test)]
mod watchdog_tests {
    use super::*;

    #[test]
    fn hide_precedes_stats_and_retries_without_waiting() {
        let state = WatchState::default();
        let shared = Mutex::new(Stats::default());
        let locked = shared.lock().unwrap();
        let mut hides = 0;
        assert!(!state.tick(0, true, Some(&shared), || hides += 1));
        assert_eq!(hides, 1);
        drop(locked);
        assert!(state.tick(1, true, Some(&shared), || {
            assert!(shared.try_lock().is_ok());
            hides += 1;
        }));
        assert_eq!(hides, 2);
        assert_eq!(shared.lock().unwrap().health, CaptureHealth::HiddenTarget);
    }

    #[test]
    fn fresh_source_cannot_renew_old_output_or_revive_surface() {
        let state = WatchState::default();
        let limit = STALE_LIMIT.as_millis() as u64;
        state.pulse.store(limit - 1, Relaxed);
        state.active.store(true, std::sync::atomic::Ordering::Release);
        assert!(!state.retire(limit - 1, false));
        assert!(state.retire(limit, false));
        state.displayed.store(limit, Relaxed);
        assert!(state.retire(limit, false));
    }

    #[test]
    fn retired_surface_stays_hidden_while_replacement_waits_for_motion() {
        let old = WatchState::default();
        let next = WatchState::default();
        let limit = STALE_LIMIT.as_millis() as u64;
        old.active.store(true, std::sync::atomic::Ordering::Release);
        let mut hides = 0;
        let mut warmup = None;
        let start = Instant::now();
        assert!(!motion_ready(&mut warmup, start));
        for n in 1..=5 {
            assert!(old.tick(n * limit, false, None, || hides += 1));
            assert!(!next.retire(n * limit, false));
        }
        assert_eq!(hides, 5);
        let resumed = start + Duration::from_millis(5 * limit);
        assert!(!motion_ready(&mut warmup, resumed));
        assert!(motion_ready(&mut warmup, resumed + Duration::from_millis(30)));
        next.pulse.store(5 * limit + 30, Relaxed);
        next.displayed.store(5 * limit + 30, Relaxed);
        next.active.store(true, std::sync::atomic::Ordering::Release);
        for i in 2..=20 {
            let now = 5 * limit + i * 30;
            assert!(!next.retire(now, false));
            next.pulse.store(now, Relaxed);
            next.displayed.store(now, Relaxed);
        }
        assert!(old.retire(9 * limit, false));
    }

    #[test]
    fn stale_first_map_is_refused_and_recovery_needs_two_recent_changes() {
        let start = Instant::now();
        let watch = Watchdog {
            state: Arc::new(WatchState::default()),
            start,
            worker: None,
            cancel: None,
        };
        assert!(!watch.allows(start, start + STALE_LIMIT));
        assert!(!watch.allows(start + STALE_LIMIT, start + STALE_LIMIT));
        let mut warmup = None;
        assert!(!motion_ready(&mut warmup, start));
        assert!(!motion_ready(&mut warmup, start + STALE_LIMIT));
        assert!(motion_ready(&mut warmup, start + STALE_LIMIT + Duration::from_millis(1)));
        assert!(warmup.is_none());
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.state.active.store(false, Relaxed);
        self.state.stop.store(true, Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

mod hud_delta;
use hud_delta::Repaint;
#[cfg(feature = "shm-capture-experimental")]
mod shm_capture;

struct Surface<'a> {
    target: &'a Target,
    rect: Rect,
    window: Window,
    watch: Option<Watchdog>,
    health: CaptureHealth,
    warmup: Option<Instant>,
    buffer: Pixmap,
    gc: Gcontext,
    scaler: Scaler,
    sample_x: Vec<usize>,
    upload: Vec<u8>,
    hud_cache: hud_delta::Cache,
    #[cfg(feature = "shm-capture-experimental")]
    shm: Option<shm_capture::Capture<'a>>,
    mapped: bool,
}
impl Drop for Surface<'_> {
    fn drop(&mut self) {
        // Stop/join watchdog before destroying or potentially reusing its ID.
        self.watch.take();
        let c = &self.target.d.c;
        let _ = c.destroy_window(self.window);
        let _ = c.free_gc(self.gc);
        let _ = c.free_pixmap(self.buffer);
        let _ = c.flush();
        #[cfg(feature = "shm-capture-experimental")]
        drop(self.shm.take());
        let metrics = &self.hud_cache.stats;
        if metrics.attempts != 0 || metrics.save_on_video_ns != 0 {
            use std::io::Write;
            let _ = writeln!(std::io::stderr(), "FROST_HUD {metrics:?}");
        }
    }
}
impl<'a> Surface<'a> {
    #[cfg(test)]
    fn new(
        target: &'a Target,
        rect: Rect,
        plan: Plan,
        require_motion: bool,
        shared: Option<Arc<Mutex<Stats>>>,
        cancel: Option<Arc<AtomicBool>>,
        fg: bool,
    ) -> Result<Option<Self>> {
        Self::new_validated(target, rect, plan, require_motion, shared, cancel, fg, None)
    }
    fn new_validated(
        target: &'a Target,
        rect: Rect,
        plan: Plan,
        require_motion: bool,
        shared: Option<Arc<Mutex<Stats>>>,
        cancel: Option<Arc<AtomicBool>>,
        fg: bool,
        validated: Option<Plan>,
    ) -> Result<Option<Self>> {
        let d = &target.d;
        let c = &d.c;
        let a = &d.a;
        let size = rect.size;
        let _source_depth = {
            let source = NamedPixmap::current(c, target.id)?;
            let g = c.get_geometry(source.id)?.reply()?;
            if (g.width, g.height) != (size.width, size.height) {
                return Ok(None);
            }
            g.depth
        };
        // Validate processing and output dimensions/filters before allocating
        // overlay X resources. Unsupported modes leave the game visible.
        let resolved = if let Some(validated) = validated {
            if validated.output != size {
                return Ok(None);
            }
            validated
        } else {
            #[cfg(feature = "large-output-experimental")]
            { target.validate_geometry(rect, plan, fg)? }
            #[cfg(not(feature = "large-output-experimental"))]
            { plan.resolve_window(size)? }
        };
        let scaler = Scaler::attached(resolved)?;
        // Fail before creating any overlay X resources if host allocation fails.
        let upload_bytes = size.pixels().checked_mul(4).ok_or("Tamaño de salida desbordado")?;
        let upload = crate::scale::zeroed_vec(upload_bytes, 0u8)?;
        #[cfg(feature = "shm-capture-experimental")]
        let shm = if shm_capture::enabled() {
            match shm_capture::Capture::open(
                c,
                d.screen,
                target.id,
                size.width,
                size.height,
                _source_depth,
            ) {
                Ok(capture) => {
                    eprintln!("FROST_X11_CAPTURE mit-shm");
                    Some(capture)
                }
                Err(reason) => {
                    eprintln!("FROST_X11_CAPTURE get-image: {reason}");
                    None
                }
            }
        } else {
            None
        };
        let window = c.generate_id()?;
        let buffer = c.generate_id()?;
        let gc = c.generate_id()?;
        c.create_window(
            24,
            window,
            d.root,
            rect.x,
            rect.y,
            size.width,
            size.height,
            0,
            WindowClass::INPUT_OUTPUT,
            c.setup().roots[d.screen].root_visual,
            &CreateWindowAux::new()
                .override_redirect(1)
                .background_pixel(0),
        )?
        .check()?;
        // Never map until input transparency has been acknowledged.
        c.shape_rectangles(
            SO::SET,
            SK::INPUT,
            ClipOrdering::UNSORTED,
            window,
            0,
            0,
            &[],
        )?
        .check()?;
        if !c
            .shape_get_rectangles(window, SK::INPUT)?
            .reply()?
            .rectangles
            .is_empty()
        {
            return Err("Entrada X11 no transparente".into());
        }
        c.change_property32(
            PropMode::REPLACE,
            window,
            a.WM_TRANSIENT_FOR,
            AtomEnum::WINDOW,
            &[target.id],
        )?
        .check()?;
        c.change_property32(
            PropMode::REPLACE,
            window,
            a._NET_WM_WINDOW_TYPE,
            AtomEnum::ATOM,
            &[a._NET_WM_WINDOW_TYPE_TOOLTIP],
        )?
        .check()?;
        c.change_property32(
            PropMode::REPLACE,
            window,
            a._NET_WM_STATE,
            AtomEnum::ATOM,
            &[a._NET_WM_STATE_SKIP_TASKBAR, a._NET_WM_STATE_SKIP_PAGER],
        )?
        .check()?;
        c.create_pixmap(24, buffer, window, size.width, size.height)?
            .check()?;
        c.create_gc(gc, window, &CreateGCAux::new().graphics_exposures(0))?
            .check()?;
        Ok(Some(Self {
            target,
            rect,
            window,
            watch: Some(Watchdog::new(window, shared, cancel)?),
            health: if require_motion {
                CaptureHealth::Reacquiring
            } else {
                CaptureHealth::Waiting
            },
            warmup: None,
            buffer,
            gc,
            sample_x: (0..usize::from(scaler.plan.input.width))
                .map(|x| {
                    4 * ((2 * x + 1) * usize::from(size.width)
                        / (2 * usize::from(scaler.plan.input.width)))
                })
                .collect(),
            scaler,
            upload,
            hud_cache: hud_delta::Cache::new(hud_delta::allowed(target, rect, resolved, fg)),
            #[cfg(feature = "shm-capture-experimental")]
            shm,
            mapped: false,
        }))
    }
    #[cfg(test)]
    fn read(&mut self) -> Result<Vec<u8>> {
        let mut rgb = Vec::new();
        self.read_changed(None, &mut rgb, None)?;
        Ok(rgb)
    }
    fn read_changed(
        &mut self,
        previous: Option<&[u8]>,
        rgb: &mut Vec<u8>,
        mut diag: Option<&mut Diagnostics>,
    ) -> Result<bool> {
        let started = diag.as_ref().and_then(|d| d.begin());
        let size = self.rect.size;
        let c = &self.target.d.c;
        let source = NamedPixmap::current(c, self.target.id)?;
        let geometry = c.get_geometry(source.id)?.reply()?;
        // NameWindowPixmap and GetGeometry are round trips. If destruction
        // preceded this name (even after the previous loop's poll), the
        // subscribed DestroyNotify is now observable. Do not read pixels
        // from a re-used XID; if destroyed afterward, this named pixmap still
        // references only the original client's storage.
        if !self.target.events()? {
            return Err("La ventana original se cerró durante la captura.".into());
        }
        if (geometry.width, geometry.height) != (size.width, size.height)
            || !matches!(geometry.depth, 24 | 32)
        {
            return Err("La ventana cambió de tamaño al capturar; vuelve a iniciar".into());
        }
        let read_started = diag.as_ref().and_then(|d| d.begin());
        let input = self.scaler.plan.input;
        let sample_x = &self.sample_x;
        let mut consume = |raw: &[u8]| -> Result<bool> {
            if let Some(d) = diag.as_deref_mut() {
                d.stage(Stage::Readback, read_started);
            }
            if raw.len() != size.pixels() * 4 {
                return Err("Captura X11 incompleta".into());
            }
            let convert_started = diag.as_ref().and_then(|d| d.begin());
            let changed = decode_rgb_if_changed(raw, size, input, sample_x, previous, rgb)?;
            if let Some(d) = diag.as_deref_mut() {
                d.stage(Stage::Convert, convert_started);
                d.stage(Stage::Capture, started);
            }
            Ok(changed)
        };
        #[cfg(feature = "shm-capture-experimental")]
        if let Some(shm) = self.shm.as_mut() {
            match shm.read(
                source.id,
                size.width,
                size.height,
                geometry.depth,
                &mut consume,
            ) {
                Ok(result) => return result,
                Err(reason) => {
                    // Nothing decoded from this failed segment. Retire it
                    // and use the same current named pixmap via GetImage.
                    drop(self.shm.take());
                    eprintln!("FROST_X11_CAPTURE get-image: {reason}");
                }
            }
        }
        let raw = c
            .get_image(
                ImageFormat::Z_PIXMAP,
                source.id,
                0,
                0,
                size.width,
                size.height,
                u32::MAX,
            )?
            .reply()?
            .data;
        consume(&raw)
    }
    fn watch_tripped(&self) -> bool {
        self.watch.as_ref().is_some_and(Watchdog::tripped)
    }
    fn hide_for_fallback(&mut self) -> Result<()> {
        // Latch the existing independent watchdog before any X round-trip.
        // Do not wait/retry in a loop; if the server responds with an error
        // the typed fallback is rejected and normal teardown still runs.
        if let Some(watch) = &self.watch {
            watch.state.tripped.store(true, Relaxed);
        }
        if self.mapped {
            self.target.d.c.unmap_window(self.window)?.check()?;
            self.mapped = false;
        }
        Ok(())
    }
    fn observe_source(&mut self, changed: bool) -> Result<bool> {
        if self.watch_tripped() {
            self.target.d.c.unmap_window(self.window)?.check()?;
            self.mapped = false;
            self.health = CaptureHealth::UnchangedPassthrough;
            return Ok(false);
        }
        if self.health == CaptureHealth::Reacquiring {
            if !changed {
                return Ok(false);
            }
            let now = Instant::now();
            if !motion_ready(&mut self.warmup, now) {
                return Ok(false);
            }
            self.watch.as_ref().unwrap().ready();
            self.health = CaptureHealth::Waiting;
        }
        if changed {
            self.watch.as_ref().unwrap().touch();
        }
        Ok(true)
    }
    #[cfg(test)]
    fn show(&mut self, rgb: &[u8], panel: Option<&hud::Panel>) -> Result<bool> {
        self.show_measured(Instant::now(), rgb, panel, None)
    }
    fn show_measured(
        &mut self,
        frame: Instant,
        rgb: &[u8],
        panel: Option<&hud::Panel>,
        diag: Option<&mut Diagnostics>,
    ) -> Result<bool> {
        self.show_pixels(frame, rgb, panel, diag, false, None)
    }
    fn show_pixels(
        &mut self,
        frame: Instant,
        rgb: &[u8],
        panel: Option<&hud::Panel>,
        mut diag: Option<&mut Diagnostics>,
        prescaled: bool,
        copy_deadline: Option<Instant>,
    ) -> Result<bool> {
        let within_deadline = || copy_deadline.is_none_or(|d| Instant::now() < d);
        // Generated output cannot become the initial visible frame.
        // Spatial's already verified source remains the sole exception.
        if copy_deadline.is_some() && !prescaled && !self.mapped {
            return Ok(false);
        }
        let c = &self.target.d.c;
        let size = self.rect.size;
        if self.watch_tripped()
            || self.target.rect(Some(self.window))? != Some(self.rect)
            || !self.target.events()?
            || self.target.invalidated.get()
        {
            return Ok(false);
        }
        let scale_started = diag.as_ref().and_then(|d| d.begin());
        self.hud_cache.commit(false);
        if !within_deadline() { return Ok(false); }
        if prescaled {
            if rgb.len() != size.pixels() * 3 || self.upload.len() != size.pixels() * 4 {
                return Err("Tamaño RGB de escalado incorrecto".into());
            }
            for (&[r, g, b], pixel) in rgb.as_chunks::<3>().0.iter().zip(self.upload.as_chunks_mut::<4>().0) {
                *pixel = [b, g, r, 0];
            }
        } else {
            self.scaler.write(rgb, &mut self.upload)?;
        }
        let next = panel.and_then(|p| p.paint_bounds(size));
        let saving = next.and_then(|_| diag.as_ref().and_then(|d| d.begin()));
        let saved = self.hud_cache.save_video(size, &self.upload, next);
        let overhead = saving.map(|t| t.elapsed()).unwrap_or_default();
        if let Some(panel) = panel {
            panel.paint(size, &mut self.upload)
        }
        if let (Some(d), Some(start)) = (diag.as_deref_mut(), scale_started) {
            d.record(Stage::Scale, start.elapsed().saturating_sub(overhead));
            let m = &mut self.hud_cache.stats;
            m.save_on_video_ns = m.save_on_video_ns.saturating_add(
                u64::try_from(overhead.as_nanos()).unwrap_or(u64::MAX));
        }
        if !within_deadline() { return Ok(false); }
        let upload_started = diag.as_ref().and_then(|d| d.begin());
        if saved {
            if !self.checked_frame()? {
                return Ok(false);
            }
        } else {
            crate::windows::upload(c, self.buffer, self.gc, size, &self.upload)?;
        }
        if let Some(d) = diag.as_deref_mut() {
            d.stage(Stage::Upload, upload_started);
        }
        if self.watch_tripped()
            || self.target.rect(Some(self.window))? != Some(self.rect)
            || !self.target.events()?
            || self.target.invalidated.get()
        {
            return Ok(false);
        }
        let watch = self.watch.as_ref().unwrap();
        if !within_deadline() || !watch.allows(frame, Instant::now()) {
            return Ok(false);
        }
        let present_started = diag.as_ref().and_then(|d| d.begin());
        if !self.mapped {
            c.change_window_attributes(
                self.window,
                &ChangeWindowAttributesAux::new().background_pixmap(self.buffer),
            )?
            .check()?;
            if !within_deadline() { return Ok(false); }
            // Exactly once on the unmapped spatial path, whose owner just
            // freshly re-read and matched the source sequence. Initialization
            // may have taken >200ms. Ongoing duplicate reads never touch the
            // pulse; a frozen/static stream still reveals the source at 200ms.
            if prescaled { watch.touch(); }
            watch.arm(frame);
            if !within_deadline() || !watch.allows(frame, Instant::now()) {
                return Ok(false);
            }
            c.map_window(self.window)?.check()?;
            self.mapped = true;
        }
        if !within_deadline() || !watch.allows(frame, Instant::now()) {
            return Ok(false);
        }
        c.copy_area(
            self.buffer,
            self.window,
            self.gc,
            0,
            0,
            0,
            0,
            size.width,
            size.height,
        )?
        .check()?;
        // A checked X copy is not a physical presentation. Revalidate timed
        // output before credit, including window identity and time consumed by
        // the additional roundtrip. The caller hides late/invalid overlays.
        if copy_deadline.is_some() && (!self.target.events()?
            || self.target.invalidated.get()
            || self.target.rect(Some(self.window))? != Some(self.rect))
        {
            return Ok(false);
        }
        if !within_deadline() || !watch.allows(frame, Instant::now()) {
            return Ok(false);
        }
        watch.displayed(frame);
        if let Some(d) = diag.as_deref_mut() {
            d.stage(Stage::Present, present_started);
        }
        #[cfg(test)]
        if tests::record_copy() {
            // Read only our own overlay. Compare RGB, ignoring X11 padding.
            let check = c
                .get_image(
                    ImageFormat::Z_PIXMAP,
                    self.window,
                    0,
                    0,
                    size.width,
                    size.height,
                    u32::MAX,
                )?
                .reply()?
                .data;
            assert_eq!(check.len(), self.upload.len());
            assert!(check
                .chunks_exact(4)
                .zip(self.upload.chunks_exact(4))
                .all(|(a, b)| a[..3] == b[..3]));
        }
        if !within_deadline() || self.watch_tripped() { return Ok(false); }
        self.hud_cache.commit(saved);
        self.health = CaptureHealth::Live;
        Ok(true)
    }
}

impl Target {
    #[cfg(feature = "large-output-experimental")]
    fn prepare_optical(
        &self,
        rect: Rect,
        plan: Plan,
        mode: GenerationMode,
        device: &mut gpu::Gpu,
        stop: &AtomicBool,
    ) -> Result<bool> {
        if stop.load(Relaxed)
            || !crate::live::optical_capacity::prepare(device, rect.size, plan, mode)
                .map_err(|detail| FgFallback {
                    label: "Capacidad óptica no disponible",
                    detail: detail.to_string(),
                })?
        {
            return Ok(false);
        }
        // Allocation may have outlived focus, topology or the target itself.
        Ok(!stop.load(Relaxed)
            && self.events()?
            && !self.invalidated.get()
            && self.rect(None)? == Some(rect))
    }

    // Focus may change between deadline selection and worker startup.
    // Keep the selected XID and validate it before opening any GPU resources.
    fn wait_for_target(
        &self,
        stop: &AtomicBool,
        stats: &Mutex<Stats>,
        plan: Plan,
    ) -> Result<bool> {
        let mut last_wait = None;
        let mut last_log = Instant::now();
        while !stop.load(Relaxed) && self.events()? {
            match self.checked_rect(None)? {
                Ok(rect) => {
                    eprintln!("FROST_LIFECYCLE event=target_ready dimensions={} resumed={}", rect.size, last_wait.is_some());
                    #[cfg(feature = "large-output-experimental")]
                    self.validate_geometry(rect, plan, false)?;
                    #[cfg(not(feature = "large-output-experimental"))]
                    plan.resolve_window(rect.size)?;
                    return Ok(!stop.load(Relaxed));
                }
                Err(reason) if reason.may_wait() => {
                    if last_wait.is_none() || (last_wait != Some(reason) && last_log.elapsed() >= Duration::from_secs(1)) {
                        eprintln!("FROST_LIFECYCLE event=target_wait reason={reason:?}");
                        last_wait = Some(reason);
                        last_log = Instant::now();
                    }
                }
                Err(reason) => {
                    eprintln!("FROST_LIFECYCLE event=target_refused reason={reason:?}");
                    return Err(reason.detail().into());
                },
            }
            stats.lock().unwrap().health = CaptureHealth::HiddenTarget;
            thread::sleep(Duration::from_millis(25));
        }
        Ok(false)
    }

    pub fn run(
        self,
        stop: &Arc<AtomicBool>,
        stats: &Arc<Mutex<Stats>>,
        hud: &hud::Overlay,
        plan: Plan,
        fg: bool,
    ) -> std::result::Result<(), String> {
        self.run_on(stop, stats, hud, plan, fg, None)
    }
    pub fn run_on(mut self, stop: &Arc<AtomicBool>, stats: &Arc<Mutex<Stats>>,
        hud: &hud::Overlay, plan: Plan, fg: bool, pin: Option<DeviceKey>) -> std::result::Result<(), String> {
        self.pin = pin;
        if (fg || self.explicit) && !self
            .wait_for_target(stop, stats, plan)
            .map_err(|e| e.to_string())?
        {
            return Ok(());
        }
        #[cfg(feature = "gpu-scaling-experimental")]
        if fg && spatial_gate().busy() {
            return self.play(stop, stats, hud, plan, false, None, None,
                Some("Trabajador de escalado GPU aún retirándose"))
                .map_err(|e| e.to_string());
        }
        let result = if fg {
            #[cfg(test)]
            if pin.is_none() && std::env::var("FROST_OVERLAY_VK").as_deref() != Ok("1") {
                return self
                    .play(stop, stats, hud, plan, true, None, None, None)
                    .map_err(|e| e.to_string());
            }
            {
                play_optical_or_originals(
                    pin,
                    |device| self.play(stop, stats, hud, plan, true, Some(device), None, None),
                    |reason| self.play(stop, stats, hud, plan, false, None, None, Some(reason)),
                )
            }
        } else {
            self.play(stop, stats, hud, plan, false, None, None, None)
        };
        result.map_err(|e| e.to_string())
    }
    pub fn run_with(
        self,
        stop: &Arc<AtomicBool>,
        stats: &Arc<Mutex<Stats>>,
        hud: &hud::Overlay,
        plan: Plan,
        options: GenerationOptions,
    ) -> std::result::Result<(), String> {
        self.run_with_on(stop, stats, hud, plan, options, None)
    }
    pub fn run_with_on(mut self, stop: &Arc<AtomicBool>, stats: &Arc<Mutex<Stats>>,
        hud: &hud::Overlay, plan: Plan, options: GenerationOptions, pin: Option<DeviceKey>) -> std::result::Result<(), String> {
        self.pin = pin;
        if options.mode == GenerationMode::Off {
            return self.run_on(stop, stats, hud, plan, false, pin);
        }
        if !self
            .wait_for_target(stop, stats, plan)
            .map_err(|e| e.to_string())?
        {
            return Ok(());
        }
        #[cfg(feature = "gpu-scaling-experimental")]
        if spatial_gate().busy() {
            return self.play(stop, stats, hud, plan, false, None, None,
                Some("Trabajador de escalado GPU aún retirándose"))
                .map_err(|e| e.to_string());
        }
        #[cfg(feature = "async-x2-experimental")]
        if async_x2::requested() && options.mode == GenerationMode::X2
            && options.policy == GenerationPolicy::MaximizeCopies
        {
            loop {
            // Validate the SAME bound target before creating any GPU owner.
            // The previous worker must already have been dropped here.
            let rect = loop {
                if stop.load(Relaxed) || !self.events().map_err(|e| e.to_string())? {
                    return Ok(());
                }
                match self.checked_rect(None).map_err(|e| e.to_string())? {
                    Ok(rect) => break rect,
                    Err(reason) if reason.may_wait() => {}
                    Err(reason) => return Err(reason.detail()),
                }
                stats.lock().unwrap().health = CaptureHealth::HiddenTarget;
                thread::sleep(Duration::from_millis(25));
            };
            // The second focus wait can outlive a monitor or memory
            // change. Recheck the current rect and transport budget before
            // creating/allocating the async GPU worker.
            let requested = plan.resolve_window(rect.size)?;
            if native_flow_unavailable(plan, requested) {
                return self.keep_native_visible(stop, stats, NATIVE_FLOW_UNAVAILABLE)
                    .map_err(|e| e.to_string());
            }
            let resolved = self.validate_geometry(rect, plan, false).map_err(|e| e.to_string())?;
            if stop.load(Relaxed) {
                return Ok(());
            }
            eprintln!("FROST_LIFECYCLE event=route route=async_x2 source={} processing={} output={}", rect.size, resolved.input, resolved.output);
            if resolved.input.width > 1280 || resolved.input.height > 720 {
                eprintln!("FROST_LIFECYCLE event=fg_refused reason=async_geometry_limit limit=1280x720 processing={}", resolved.input);
                return self.play(stop, stats, hud, plan, false, None, None,
                    Some("FG asíncrona requiere procesamiento de hasta 1280×720"))
                    .map_err(|e| e.to_string());
            }
            let mut worker = match async_x2::pinned_key(pin).and_then(|key| async_x2::Worker::spawn(key, options)) {
                Ok(worker) => worker,
                Err(reason) => {
                    eprintln!("FROST_ASYNC_X2 unavailable: {reason}");
                    return self.play(stop, stats, hud, plan, false, None, None,
                        Some("FG asíncrona no disponible"))
                        .map_err(|e| e.to_string());
                }
            };
            let result = self.play_cadenced(stop, stats, hud, plan, options,
                CadenceBackend::Asynchronous(&mut worker));
            // Surface and capture loop have now unwound, including typed
            // memory fallback. Publish hidden status even on an early error
            // before a potentially slow worker teardown. Only HERE join.
            {
                let mut state = stats.lock().unwrap();
                clear_async_live_state(&mut state);
                if let Err(reason) = &result {
                    if let Some(fallback) = reason.downcast_ref::<FgFallback>() {
                        state.generation_fallback = Some(fallback.label);
                    }
                }
            }
            drop(worker);
            if result.as_ref().err().is_some_and(|e| e.downcast_ref::<AsyncSurfacePaused>().is_some()) {
                eprintln!("FROST_LIFECYCLE event=paused route=async_x2 old_worker_joined=true same_target=true");
                // No capture/FG while unfocused; reacquire only the existing
                // target after full teardown, then start a fresh admission epoch.
                continue;
            }
            return finish_open(true, result, |reason|
                self.play(stop, stats, hud, plan, false, None, None, Some(reason)))
                .map_err(|e| e.to_string());
            }
        }
        if options.mode == GenerationMode::X2 && options.policy == GenerationPolicy::MaximizeCopies
        {
            #[cfg(test)]
            if pin.is_none() && std::env::var("FROST_OVERLAY_VK").as_deref() != Ok("1") {
                return self
                    .play(stop, stats, hud, plan, true, None, Some(options), None)
                    .map_err(|e| e.to_string());
            }
            return play_optical_or_originals(
                pin,
                |device| self.play(stop, stats, hud, plan, true, Some(device), Some(options), None),
                |reason| self.play(stop, stats, hud, plan, false, None, None, Some(reason)),
            )
            .map_err(|e| e.to_string());
        }
        let result = play_optical_or_originals(
            pin,
            |device| self.play_cadenced(stop, stats, hud, plan, options, CadenceBackend::Synchronous(device)),
            |reason| self.play(stop, stats, hud, plan, false, None, None, Some(reason)),
        );
        result.map_err(|e| e.to_string())
    }

    fn play_cadenced(
        &self,
        stop: &Arc<AtomicBool>,
        shared: &Arc<Mutex<Stats>>,
        hud: &hud::Overlay,
        plan: Plan,
        options: GenerationOptions,
        mut backend: CadenceBackend<'_>,
    ) -> Result<()> {
        if !self.events()? {
            return Ok(());
        }
        self.redirect_once()?;
        let mut stats = Stats {
            requested_gpu: self.pin,
            fg_device: match &backend {
                CadenceBackend::Synchronous(device) => Some(device.adapter().key),
                #[cfg(feature = "async-x2-experimental")]
                CadenceBackend::Asynchronous(worker) => worker.opened_key(),
            },
            ..Stats::default()
        };
        let clock = Instant::now();
        let mut require_motion = false;
        let mut surface_epoch = 0u64;
        while !stop.load(Relaxed) && self.events()? {
            let Some(rect) = self.rect(None)? else {
                {
                    let mut state = shared.lock().unwrap();
                    state.output = None;
                    state.processing = None;
                    state.capture_size = None;
                    state.effective_filter = None;
                    state.rolling = None;
                    state.health = CaptureHealth::HiddenTarget;
                }
                thread::sleep(Duration::from_millis(25));
                continue;
            };
            self.invalidated.set(false);
            if native_flow_unavailable(plan, plan.resolve_window(rect.size)?) {
                return Err(native_flow_error());
            }
            let (resolved, queue_budget) = self.cadence_memory(rect, plan, options)?;
            #[cfg(feature = "large-output-experimental")]
            match &mut backend {
                CadenceBackend::Synchronous(device) => {
                    if !self.prepare_optical(rect, resolved, options.mode, device, stop)? {
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                }
                #[cfg(feature = "async-x2-experimental")]
                CadenceBackend::Asynchronous(_) => {
                    if resolved.input.width > 1280 || resolved.input.height > 720 {
                        return Err(memory_fallback("async X2 pilot geometry exceeds bounded processing"));
                    }
                }
            }
            let Some(mut view) = Surface::new_validated(
                self,
                rect,
                plan,
                require_motion,
                Some(shared.clone()),
                Some(stop.clone()),
                true,
                Some(resolved),
            )?
            else {
                thread::sleep(Duration::from_millis(10));
                continue;
            };
            surface_epoch = surface_epoch.saturating_add(1);
            let async_mode = backend.is_async();
            let mut diag = match &backend {
                CadenceBackend::Synchronous(_) => Diagnostics::new("cadenced", surface_epoch, &stats),
                #[cfg(feature = "async-x2-experimental")]
                CadenceBackend::Asynchronous(_) => Diagnostics::new_pinned("async_x2", surface_epoch, &stats),
            };
            let mut budget = match &backend {
                CadenceBackend::Synchronous(_) => BudgetBridge::new(Some(options), surface_epoch == 1),
                #[cfg(feature = "async-x2-experimental")]
                CadenceBackend::Asynchronous(_) => BudgetBridge::matched_async(options),
            };
            stats.pilot_lookahead = async_mode.then_some(options.delay);
            #[cfg(feature = "async-x2-experimental")]
            let mut trial_original_drops = None;
            #[cfg(feature = "async-x2-experimental")]
            let mut trial_started_at: Option<Duration> = None;
            let mut pacer = Pacer::default();
            stats.budget_report = None;
            let mut scratch = Vec::new();
            let internal = view.scaler.plan.input;
            let mut cadence = Cadenced::new_with_budget(options, internal, queue_budget)
                .ok_or("Cadencia inválida")?;
            #[cfg(feature = "async-x2-experimental")]
            if let CadenceBackend::Asynchronous(worker) = &mut backend {
                if !worker.start_epoch(internal) {
                    return Err(retire_fg_failure(
                        memory_fallback("async X2 worker payload reservation declined"),
                        || view.hide_for_fallback(),
                    ));
                }
            }
            if let Some(b) = &budget {
                if b.collecting() {
                    if async_mode {
                        cadence.planner.set_delayed_originals_only(true);
                    } else {
                        cadence.planner.set_enabled(false);
                    }
                }
                b.publish(&mut stats);
            } else {
                stats.calibrating_baseline = false;
                stats.baseline_fps = None;
                stats.processed_copy_fps = None;
            }
            let epoch = Instant::now();
            // Pilot only. Keep the existing capture path when not opted in or
            // when the selected target exceeds our explicitly bounded poll cap.
            let governor_requested = async_mode
                && std::env::var("FROST_CAPTURE_GOVERNOR").as_deref() == Ok("1");
            if governor_requested && options.refresh_hz > 120 {
                return Err(retire_fg_failure(
                    Box::new(FgFallback {
                        label: "FG retirada: piloto de captura limitado a 120 Hz de objetivo",
                        detail: "No se reduce silenciosamente una tasa de salida superior".into(),
                    }),
                    || view.hide_for_fallback(),
                ));
            }
            // Probe up to 240 polls/s even at a 60 Hz output target: the
            // source capture can be faster than the target. No native FPS claim.
            let mut governor = governor_requested.then(|| capture_governor::CaptureGovernor::new(0, 120));
            let mut pressure_since: Option<Duration> = None;
            let ns = |t: Duration| u64::try_from(t.as_nanos()).unwrap_or(u64::MAX);
            if governor.is_some() {
                eprintln!("FROST_CAPTURE_GOVERNOR pilot: up to 240 polls/s, target <=120Hz");
            }
            let mut tracker = Tracker::default();
            let mut seen_drops = (0, 0);
            let real_before = stats.dropped_originals;
            let gen_before = stats.dropped_generations;
            let mut last_panel: Option<Arc<hud::Panel>> = None;
            let mut displayed: Option<Arc<[u8]>> = None;
            // Never play stale generations across loss of focus or geometry changes.
            'surface: while !stop.load(Relaxed)
                && self.events()?
                && !self.invalidated.get()
                && !view.watch_tripped()
                && self.rect(Some(view.window))? == Some(rect)
            {
                let before_poll = epoch.elapsed();
                let output_due = cadence.next_due().is_some_and(|due| due <= before_poll);
                let attempted = governor.as_mut().is_none_or(|g|
                    g.begin_if_output_not_due(ns(before_poll), output_due));
                let changed = if attempted {
                    let sample_started = Instant::now();
                    let changed = view.read_changed(
                        cadence.frames.back().map(|(_, last)| last.as_ref()),
                        &mut scratch,
                        Some(&mut diag),
                    )?;
                    pacer.sampled(sample_started.elapsed());
                    let at = epoch.elapsed();
                    stats.capture_samples += 1;
                    if !changed {
                        stats.duplicate_samples += 1;
                    }
                    if let Some(g) = governor.as_mut() {
                        g.finish(ns(at), changed.then(|| ns(at)));
                        // Initial probe costs are not a failure. Only sustained
                        // measured pressure after warmup retires the pilot.
                        if at >= Duration::from_secs(1)
                            && g.pressure() == capture_governor::Pressure::CaptureOverBudget
                        {
                            let since = *pressure_since.get_or_insert(at);
                            if at.saturating_sub(since) >= Duration::from_millis(500) {
                                return Err(retire_fg_failure(
                                    Box::new(FgFallback {
                                        label: "FG retirada: captura fuera de presupuesto",
                                        detail: "El piloto no puede mantener el sondeo sin sobrecarga".into(),
                                    }),
                                    || view.hide_for_fallback(),
                                ));
                            }
                        } else {
                            pressure_since = None;
                        }
                    }
                    changed
                } else {
                    false // not a capture, not a duplicate, no freshness credit
                };
                let at = epoch.elapsed();
                if !view.observe_source(changed)? {
                    if view.watch_tripped() {
                        break 'surface;
                    }
                    displayed = None;
                    last_panel = None;
                    #[cfg(feature = "async-x2-experimental")]
                    if let CadenceBackend::Asynchronous(worker) = &mut backend {
                        if budget.as_ref().is_some_and(|b| !b.collecting()) || worker.in_flight() {
                            worker.retire_playback(&mut cadence, &mut budget, &mut stats,
                                "FG asíncrona retirada al interrumpirse la captura");
                        }
                    }
                    native_retirement(plan, stats.generation_fallback, || view.hide_for_fallback())?;
                    cadence.planner.pause();
                    cadence.intermediate.clear();
                    if changed {
                        stats.captured += 1;
                        tracker.capture(at);
                        cadence.frames.clear();
                        cadence
                            .frames
                            .push_back((at, std::mem::take(&mut scratch).into()));
                    }
                    let (real, gen) = cadence.drop_counts();
                    stats.dropped_originals = real_before + real;
                    stats.dropped_generations = gen_before + gen;
                    stats.dropped = stats.dropped_originals + stats.dropped_generations;
                    record_cadence_drops(&cadence, &mut tracker, at, &mut seen_drops);
                    stats.output = None;
                    stats.processing = None;
                    stats.capture_size = None;
                    stats.effective_filter = None;
                    stats.health = view.health;
                    // Passthrough and watchdog warm-up are not verified OFF.
                    if budget.as_ref().is_some_and(BudgetBridge::collecting) {
                        if !tracker.reset(epoch.elapsed()) {
                            return Err("No se pudo descartar una medición incompleta".into());
                        }
                        stats.rolling = None;
                    } else {
                        stats.rolling = tracker.sample(at, false);
                    }
                    stats.diagnostics = diag.sample(&stats, false);
                    *shared.lock().unwrap() = stats;
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                if changed {
                    match &mut backend {
                        CadenceBackend::Synchronous(device) => {
                            let mut reasons = Vec::new();
                            let mut report = None;
                            if let Some((before, _)) = cadence.frames.back() {
                                pacer.source(at.saturating_sub(*before));
                            }
                            let ingested = cadence.ingest(
                                at,
                                std::mem::take(&mut scratch),
                                |a, b, ratios, due| {
                                    let started = Instant::now();
                                    let begun = diag.begin();
                                    let batch = if let Some(budget) = &mut budget {
                                        let deadline = epoch + due.unwrap_or(at);
                                        let request = budget.request(&pacer, deadline, ratios.len() + 1);
                                        let result = device.with_live_budget(
                                            (a, b),
                                            (internal.width.into(), internal.height.into()),
                                            3,
                                            ratios,
                                            request,
                                            &mut budget.policy,
                                        )?;
                                        let actual = budget.policy.report();
                                        diag.busy(actual.busy_percent);
                                        report = Some(actual);
                                        result
                                    } else {
                                        device.with_confidence(
                                            a,
                                            b,
                                            (internal.width.into(), internal.height.into()),
                                            3,
                                            ratios,
                                            gpu::InterpolationOptions::default(),
                                        )?
                                    };
                                    diag.stage(Stage::GpuWall, begun);
                                    let ms = batch.gpu_ms;
                                    if ms > 0. {
                                        pacer.gpu(started.elapsed(), Duration::from_secs_f64(ms / 1000.));
                                    }
                                    Ok((
                                        batch
                                            .slots
                                            .into_iter()
                                            .map(|slot| {
                                                if let Some(reason) = slot.skip_reason {
                                                    reasons.push(reason);
                                                }
                                                slot.outcome
                                            })
                                            .collect(),
                                        ms,
                                    ))
                                },
                                &mut stats,
                                Some(&mut tracker),
                                || epoch.elapsed(),
                            );
                            if let Err(reason) = ingested {
                                let error = retire_fg_failure(reason, || view.hide_for_fallback());
                                if let Some(fallback) = error.downcast_ref::<FgFallback>() {
                                    // Only after hide; never contend with the watchdog.
                                    if let Ok(mut state) = shared.try_lock() {
                                        state.output = None;
                                        state.processing = None;
                                        state.capture_size = None;
                                        state.effective_filter = None;
                                        state.rolling = None;
                                        state.health = CaptureHealth::Reacquiring;
                                        state.generation_fallback = Some(fallback.label);
                                    }
                                }
                                return Err(error);
                            }
                            if let Some(report) = report {
                                if let Some(b) = &mut budget {
                                    b.report(epoch.elapsed(), report);
                                }
                                stats.budget_report = Some(report);
                            }
                            for reason in reasons {
                                note_skip_reason(&mut stats, reason);
                            }
                        }
                        #[cfg(feature = "async-x2-experimental")]
                        CadenceBackend::Asynchronous(worker) => {
                            if let Some((before, _)) = cadence.frames.back() {
                                pacer.source(at.saturating_sub(*before));
                            }
                            let pair = cadence.plan_ingest(at, std::mem::take(&mut scratch),
                                &mut stats, Some(&mut tracker));
                            if cadence.memory_pressure() {
                                worker.retire();
                                return Err(retire_fg_failure(
                                    memory_fallback("async cadence original queue full"),
                                    || view.hide_for_fallback(),
                                ));
                            }
                            if let Some(pair) = pair {
                                if let Some(b) = &budget {
                                    if !b.collecting() && !worker.retired() {
                                        if let Err(reason) = worker.offer_planned(
                                            pair, internal, epoch, at, &pacer, b,
                                        ) {
                                            note_skip_reason(&mut stats, reason);
                                            // try_send disconnection already retires transport;
                                            // also retire planner/evidence, not endless dead jobs.
                                            if worker.retired() {
                                                worker.retire_playback(&mut cadence, &mut budget, &mut stats,
                                                    "FG asíncrona no disponible; originales con escalado");
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                #[cfg(feature = "async-x2-experimental")]
                if let CadenceBackend::Asynchronous(worker) = &mut backend {
                    if !worker.retired() {
                        worker.drain(&mut cadence, &mut budget, &mut pacer, &mut tracker,
                            &mut stats, &mut diag, epoch.elapsed());
                    }
                }
                native_retirement(plan, stats.generation_fallback, || view.hide_for_fallback())?;
                let panel = hud.lock().unwrap().clone();
                let changed = match (&last_panel, &panel) {
                    (Some(a), Some(b)) => !Arc::ptr_eq(a, b),
                    (None, None) => false,
                    _ => true,
                };
                let mut acknowledge_panel = true;
                let now = epoch.elapsed();
                #[allow(unused_mut)]
                let mut due = cadence.next_frame(now);
                #[allow(unused_mut)]
                let mut guarded_drop = false;
                #[allow(unused_mut)]
                let mut generated_deadline: Option<Instant> = None;
                #[cfg(feature = "async-x2-experimental")]
                if async_mode {
                    if let Some(frame) = due.as_ref().filter(|f| f.slot.kind == Kind::Generated) {
                        // Compare pixels BEFORE the final fresh deadline
                        // check; a full RGB comparison can itself consume
                        // a meaningful part of a low-resource copy budget.
                        let repeated = displayed.as_deref() == Some(frame.pixels.as_ref());
                        if !repeated {
                            generated_deadline = async_x2::output_deadline(
                                &cadence, frame.slot, internal, surface_epoch, epoch, options,
                                &pacer, stop.load(Relaxed) || self.invalidated.get() || view.watch_tripped(),
                            );
                        }
                        if generated_deadline.is_none() {
                            cadence.extra_generated += 1;
                            note_skip_reason(&mut stats, if repeated {
                                gpu::SkipReason::Repeated
                            } else {
                                gpu::SkipReason::Deadline
                            });
                            due = None;
                            guarded_drop = true;
                            acknowledge_panel = false;
                        }
                    }
                }
                if let Some(frame) = due {
                    let kind = frame.slot.kind;
                    let source_at = if kind == Kind::Real { frame.slot.left } else { frame.slot.right };
                    let pixels = frame.pixels;
                    let id = frame.id;
                    let copied = Instant::now();
                    if stop.load(Relaxed)
                        || !view.show_pixels(
                            epoch + source_at,
                            &pixels,
                            panel.as_deref(),
                            Some(&mut diag),
                            false,
                            generated_deadline,
                        )?
                    {
                        if async_mode {
                            match kind {
                                Kind::Real => cadence.extra_real += 1,
                                Kind::Generated => cadence.extra_generated += 1,
                            }
                        }
                        if generated_deadline.is_some() && !stop.load(Relaxed) {
                            // Even if the server copied some pixels before expiry,
                            // never count the frame and do not leave it covering the game.
                            return Err(retire_fg_failure(
                                Box::new(FgFallback {
                                    label: "FG retirada: copia generada fuera de plazo o no válida",
                                    detail: "No se acredita una copia tardía como mejora".into(),
                                }),
                                || view.hide_for_fallback(),
                            ));
                        }
                        break 'surface;
                    }
                    pacer.copied(copied.elapsed());
                    match kind {
                        Kind::Real => {
                            tracker.copy_original(epoch.elapsed(), source_at);
                            stats.source += 1;
                            let elapsed =
                                epoch.elapsed().saturating_sub(source_at).as_secs_f64() * 1000.;
                            stats.latency_total_ms += elapsed;
                            stats.latency_max_ms = stats.latency_max_ms.max(elapsed);
                        }
                        Kind::Generated => {
                            if let Some(id) = id {
                                tracker.copy_generated(id, epoch.elapsed(), source_at);
                            }
                            stats.generated += 1;
                            #[cfg(test)]
                            if displayed.as_deref() != Some(pixels.as_ref()) {
                                stats.distinct += 1;
                            }
                        }
                    }
                    stats.presented += 1;
                    if stats.presented == 1 {
                        eprintln!("FROST_LIFECYCLE event=first_checked_copy route=cadenced hud={} physical=false", panel.is_some());
                    }
                    if kind == Kind::Generated && stats.generated == 1 {
                        eprintln!("FROST_LIFECYCLE event=first_generated_copy route=cadenced physical=false");
                    }
                    stats.output = Some(rect.size);
                    stats.processing = Some(internal);
                    stats.capture_size = Some(rect.size);
                    stats.effective_filter = Some(view.scaler.plan.effective_filter());
                    stats.health = view.health;
                    displayed = Some(pixels);
                } else if changed && !guarded_drop {
                    if displayed.is_some() {
                        match view.repaint(panel.as_deref(), &diag)? {
                            Repaint::Done => {}
                            Repaint::Deferred => acknowledge_panel = false,
                            Repaint::Retire => break 'surface,
                        }
                    } else {
                        acknowledge_panel = false;
                    }
                }
                stats.elapsed = clock.elapsed().as_secs_f64();
                let (real, gen) = cadence.drop_counts();
                stats.dropped_originals = real_before + real;
                stats.dropped_generations = gen_before + gen;
                stats.dropped = stats.dropped_originals + stats.dropped_generations;
                #[cfg(feature = "async-x2-experimental")]
                if trial_original_drops.is_some_and(|baseline| real > baseline) {
                    if let CadenceBackend::Asynchronous(worker) = &mut backend {
                        if !worker.retired() {
                            worker.retire_playback(&mut cadence, &mut budget, &mut stats,
                                "FG asíncrona retirada: pérdida conocida de original");
                        }
                    }
                }
                let now = epoch.elapsed();
                record_cadence_drops(&cadence, &mut tracker, now, &mut seen_drops);
                tracker.backlog(now, cadence.planner.pending());
                if let Some(b) = &mut budget {
                    if b.sample(now, &mut tracker, &mut stats)? {
                        if async_mode {
                            // Keep the delayed-original lookahead and all
                            // queued originals across the matched baseline.
                            cadence.planner.set_delayed_originals_only(false);
                            #[cfg(feature = "async-x2-experimental")]
                            {
                                trial_original_drops = Some(cadence.drop_counts().0);
                                trial_started_at = Some(now);
                            }
                        } else {
                            cadence.planner.set_enabled(true);
                        }
                        cadence.intermediate.clear();
                        match &mut backend {
                            CadenceBackend::Synchronous(device) => { device.reset_live_epoch(); }
                            #[cfg(feature = "async-x2-experimental")]
                            CadenceBackend::Asynchronous(_) => {}
                        }
                    }
                    b.publish(&mut stats);
                } else {
                    stats.rolling = tracker.sample(now, false);
                }
                #[cfg(feature = "async-x2-experimental")]
                if now >= Duration::from_secs(8) && budget.as_ref().is_some_and(|b| b.collecting()) {
                    if let CadenceBackend::Asynchronous(worker) = &mut backend {
                        if !worker.retired() {
                            worker.retire_playback(&mut cadence, &mut budget, &mut stats,
                                "FG asíncrona retirada: referencia no disponible en ocho segundos; originales con retardo");
                        }
                    }
                }
                #[cfg(feature = "async-x2-experimental")]
                if trial_started_at.is_some_and(|start| now.saturating_sub(start) >= Duration::from_secs(5)) {
                    // Initial admission is bounded in time, not just attempts.
                    // Continue only with an actual, current, clean improvement.
                    let verified = async_x2::latency_limit(options).ok().is_some_and(|(_, cap)| {
                        budget.as_ref().is_some_and(|b| b.baseline.zip(b.processed)
                            .is_some_and(|(base, out)| out.fps >= base.fps * 1.2
                                && out.latency_p95.is_some_and(|p95| p95 <= cap)))
                    });
                    if !verified {
                        if let CadenceBackend::Asynchronous(worker) = &mut backend {
                            if !worker.retired() {
                                worker.retire_playback(&mut cadence, &mut budget, &mut stats,
                                    "FG asíncrona retirada: mejora no verificada en cinco segundos");
                            }
                        }
                    }
                }
                native_retirement(plan, stats.generation_fallback, || view.hide_for_fallback())?;
                #[cfg(feature = "async-x2-experimental")]
                if let CadenceBackend::Asynchronous(worker) = &backend {
                    stats.fg_device = worker.opened_key();
                }
                stats.diagnostics = diag.sample(&stats, false);
                *shared.lock().unwrap() = stats;
                if acknowledge_panel { last_panel = panel; }
                // No sleep beyond the next deadline. GPU dispatch and sampling may still
                // overrun it; Planner discards expired slots instead of a catch-up burst.
                let sleep = cadence.next_due().map_or(Duration::from_millis(2), |when| {
                    when.saturating_sub(epoch.elapsed())
                        .min(Duration::from_millis(2))
                });
                let sleep = governor.as_ref().map_or(sleep, |g| {
                    sleep.min(Duration::from_nanos(g.next_due()).saturating_sub(epoch.elapsed()))
                });
                if !sleep.is_zero() {
                    thread::sleep(sleep);
                }
            }
            // Count pending slots abandoned by an invalidated surface, not reuse them.
            require_motion = view.watch_tripped()
                || matches!(
                    view.health,
                    CaptureHealth::UnchangedPassthrough | CaptureHealth::Reacquiring
                );
            // Destroy the old overlay before publishing stats or waiting on a
            // contended lock. Its watchdog must never report into a new epoch.
            drop(view);
            if require_motion {
                stats.output = None;
                stats.processing = None;
                stats.capture_size = None;
                stats.effective_filter = None;
                stats.health = CaptureHealth::Reacquiring;
            }
            cadence.planner.pause();
            match &mut backend {
                CadenceBackend::Synchronous(device) => { device.reset_live_epoch(); }
                #[cfg(feature = "async-x2-experimental")]
                CadenceBackend::Asynchronous(worker) => worker.retire(),
            }
            let (real, gen) = cadence.drop_counts();
            stats.dropped_originals = real_before + real;
            stats.dropped_generations = gen_before + gen;
            stats.dropped = stats.dropped_originals + stats.dropped_generations;
            let now = epoch.elapsed();
            record_cadence_drops(&cadence, &mut tracker, now, &mut seen_drops);
            tracker.backlog(now, 0);
            stats.rolling = tracker.sample(now, true);
            stats.diagnostics = diag.sample(&stats, true);
            // One surface per worker. The caller must fully join the old
            // GPU owner before re-entering the same bound target.
            if async_mode {
                clear_async_live_state(&mut stats);
                *shared.lock().unwrap() = stats;
                #[cfg(feature = "async-x2-experimental")]
                {
                    if stop.load(Relaxed) { return Ok(()); }
                    let alive = self.events()?;
                    if !alive { return Ok(()); }
                    if async_transition(false, alive, self.invalidated.get(), self.rect(None)? == Some(rect)) {
                        return Err(Box::new(AsyncSurfacePaused));
                    }
                    // A watchdog or failed presentation is not permission to
                    // spin up another blind trial while the same surface is stale.
                    return Err(Box::new(FgFallback {
                        label: "FG pausada por captura inestable; se conserva el juego original",
                        detail: "La capa asíncrona se retiró sin cambio de foco o geometría".into(),
                    }));
                }
                #[cfg(not(feature = "async-x2-experimental"))]
                return Ok(());
            }
            *shared.lock().unwrap() = stats;
        }
        Ok(())
    }

    #[cfg(feature = "gpu-scaling-experimental")]
    fn start_spatial(&self, rect: Rect, resolved: Plan, pin: DeviceKey)
        -> Result<crate::gpu_spatial_worker::Worker<DeviceKey>>
    {
        let input = memory::rgb_bytes(resolved.input.width.into(), resolved.input.height.into())?;
        let output = memory::rgb_bytes(resolved.output.width.into(), resolved.output.height.into())?;
        let staging = input.checked_add(output).ok_or("Memoria de escalado desbordada")?;
        // Worker RGB buffers and two GPU mapped RGB buffers. This is a
        // conservative payload admission, not a driver/VRAM usage measurement.
        let reserve = staging.checked_mul(2).ok_or("Memoria de escalado desbordada")?;
        let allowance = Self::memory_allowance()?.checked_sub(reserve)
            .ok_or("Presupuesto de escalado GPU insuficiente")?;
        resolved.validate_transport(self.monitor_extent(rect)?, false, allowance)?;
        Ok(crate::gpu_spatial_worker_backend::start(spatial_gate(), resolved, pin, usize::try_from(staging)?)?)
    }

    fn play(
        &self,
        stop: &Arc<AtomicBool>,
        shared: &Arc<Mutex<Stats>>,
        hud: &hud::Overlay,
        plan: Plan,
        fg: bool,
        mut device: Option<&mut gpu::Gpu>,
        options: Option<GenerationOptions>,
        fallback: Option<&'static str>,
    ) -> Result<()> {
        if !self.events()? {
            return Ok(());
        }
        if plan.effective_filter() == crate::scale::Filter::Native && !fg {
            return self.keep_native_visible(stop, shared, fallback.unwrap_or(NATIVE_NO_PROCESSING));
        }
        self.redirect_once()?;
        let mut stats = Stats { requested_gpu: self.pin,
            fg_device: device.as_deref().map(|g| g.adapter().key),
            generation_fallback: fallback, ..Stats::default() };
        if fallback.is_some() {
            *shared.lock().unwrap() = stats;
        }
        let mut start = None;
        let mut require_motion = false;
        let mut surface_epoch = 0u64;
        #[cfg(feature = "gpu-scaling-experimental")]
        let mut spatial_disabled = false;
        while !stop.load(Relaxed) && self.events()? {
            let Some(rect) = self.rect(None)? else {
                {
                    let mut s = shared.lock().unwrap();
                    s.output = None;
                    s.processing = None;
                    s.capture_size = None;
                    s.effective_filter = None;
                    s.rolling = None;
                    s.diagnostics = None;
                    s.health = CaptureHealth::HiddenTarget;
                }
                thread::sleep(Duration::from_millis(25));
                continue;
            };
            self.invalidated.set(false);
            if native_flow_unavailable(plan, plan.resolve_window(rect.size)?) {
                return Err(native_flow_error());
            }
            #[cfg(feature = "large-output-experimental")]
            let resolved = self.validate_geometry(rect, plan, false)?;
            #[cfg(not(feature = "large-output-experimental"))]
            let resolved = plan.resolve_window(rect.size)?;
            #[cfg(feature = "large-output-experimental")]
            if let Some(g) = device.as_deref_mut() {
                if !self.prepare_optical(rect, resolved, GenerationMode::X2, g, stop)? {
                    thread::sleep(Duration::from_millis(10));
                    continue;
                }
            }
            let Some(mut view) = Surface::new_validated(
                self,
                rect,
                plan,
                require_motion,
                Some(shared.clone()),
                Some(stop.clone()),
                fg,
                Some(resolved),
            )?
            else {
                thread::sleep(Duration::from_millis(10));
                continue;
            };
            surface_epoch = surface_epoch.saturating_add(1);
            let internal = view.scaler.plan.input;
            #[cfg(feature = "gpu-scaling-experimental")]
            let mut spatial_worker = if !fg && fallback.is_none() && !spatial_disabled
                && resolved.input != resolved.output && self.pin.is_some()
            {
                match self.start_spatial(rect, resolved, self.pin.unwrap()) {
                    Ok(worker) => Some(worker),
                    Err(reason) => {
                        eprintln!("FROST_SPATIAL unavailable: {reason}");
                        stats.scaling_fallback = Some("Escalado GPU no disponible; CPU equivalente");
                        spatial_disabled = true;
                        None
                    }
                }
            } else { None };
            let mut previous: Option<(Instant, Vec<u8>)> = None;
            let mut scratch = Vec::new();
            let epoch = Instant::now();
            #[cfg(feature = "gpu-scaling-experimental")]
            let mut spatial_ready = false;
            #[cfg(feature = "gpu-scaling-experimental")]
            let mut spatial_copy_max: Option<Duration> = None;
            let mut tracker = Tracker::default();
            let mut pacer = Pacer::default();
            let mut last_panel: Option<Arc<hud::Panel>> = None;
            let maximize = options.is_some_and(|o| o.policy == GenerationPolicy::MaximizeCopies);
            let mut budget = BudgetBridge::new(options, surface_epoch == 1);
            stats.budget_report = None;
            if let Some(b) = &budget {
                b.publish(&mut stats);
            } else {
                stats.calibrating_baseline = false;
                stats.baseline_fps = None;
                stats.processed_copy_fps = None;
            }
            let diagnostic_mode = if !fg { "off" } else if maximize { "x2_maximize" } else { "x2" };
            #[cfg(feature = "gpu-scaling-experimental")]
            let mut diag = if self.pin.is_some() {
                // Requested GPU remains explicit even when the effective
                // spatial backend falls back to CPU; never read another GPU.
                Diagnostics::new_pinned(diagnostic_mode, surface_epoch, &stats)
            } else {
                Diagnostics::new(diagnostic_mode, surface_epoch, &stats)
            };
            #[cfg(not(feature = "gpu-scaling-experimental"))]
            let mut diag = Diagnostics::new(diagnostic_mode, surface_epoch, &stats);
            while !stop.load(Relaxed)
                && self.events()?
                && !self.invalidated.get()
                && !view.watch_tripped()
                && self.rect(Some(view.window))? == Some(rect)
            {
                let begin = Instant::now();
                let changed = view.read_changed(
                    previous.as_ref().map(|(_, last)| last.as_slice()),
                    &mut scratch,
                    Some(&mut diag),
                )?;
                pacer.sampled(begin.elapsed());
                let at = Instant::now();
                let source_at = at.saturating_duration_since(epoch);
                stats.capture_samples += 1;
                if changed {
                    tracker.capture(source_at);
                    stats.captured += 1;
                } else {
                    stats.duplicate_samples += 1;
                }
                if !view.observe_source(changed)? {
                    if view.watch_tripped() {
                        break;
                    }
                    if changed {
                        if let Some((_, old)) = previous.replace((at, std::mem::take(&mut scratch)))
                        {
                            scratch = old;
                        }
                    }
                    stats.output = None;
                    stats.processing = None;
                    stats.capture_size = None;
                    stats.effective_filter = None;
                    stats.health = view.health;
                    // Passthrough and watchdog warm-up are not verified OFF.
                    if budget.as_ref().is_some_and(BudgetBridge::collecting) {
                        if !tracker.reset(epoch.elapsed()) {
                            return Err("No se pudo descartar una medición incompleta".into());
                        }
                        stats.rolling = None;
                    } else {
                        stats.rolling = tracker.sample(epoch.elapsed(), false);
                    }
                    stats.diagnostics = diag.sample(&stats, false);
                    *shared.lock().unwrap() = stats;
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                #[cfg(feature = "gpu-scaling-experimental")]
                if let Some(worker) = &mut spatial_worker {
                    use crate::gpu_spatial_worker::{copy_tail, can_copy, Effective, Poll};
                    match worker.poll(surface_epoch, Instant::now()) {
                        Poll::Idle => spatial_ready = true,
                        Poll::Initializing if !spatial_ready && epoch.elapsed() >= Duration::from_secs(2) => {
                            view.hide_for_fallback()?;
                            spatial_disabled = true;
                            stats.scaling_device = None;
                            stats.scaling_fallback = Some("Inicio de escalado GPU tardío; CPU equivalente");
                            break;
                        }
                        Poll::Output(out) => {
                            let source_at = out.stamp.captured.saturating_duration_since(epoch);
                            let panel = hud.lock().unwrap().clone();
                            let copied = Instant::now();
                            let tail = copy_tail(view.upload.len(), spatial_copy_max);
                            if !can_copy(out.stamp, surface_epoch, stats.captured, copied, tail)
                                || stop.load(Relaxed)
                                || !view.show_pixels(out.stamp.verified, &out.pixels,
                                    panel.as_deref(), Some(&mut diag), true, Some(out.stamp.deadline))?
                            {
                                // Reject a superseded source or deadline miss even if
                                // an upload/map had already started. Do not count it.
                                view.hide_for_fallback()?;
                                spatial_disabled = true;
                                stats.scaling_device = None;
                                stats.scaling_fallback = Some("Escalado GPU fuera de plazo; CPU equivalente");
                                stats.dropped_originals += 1;
                                stats.dropped = stats.dropped_originals + stats.dropped_generations;
                                tracker.dropped(epoch.elapsed(), DropStage::Renderer, 1);
                                break;
                            }
                            let cost = copied.elapsed();
                            spatial_copy_max = Some(spatial_copy_max.map_or(cost, |old| old.max(cost)));
                            pacer.copied(cost);
                            stats.scaling_device = match out.effective { Effective::Gpu(key) => Some(key), Effective::Cpu => None };
                            stats.output = Some(rect.size);
                            stats.processing = Some(internal);
                            stats.capture_size = Some(rect.size);
                            stats.effective_filter = Some(view.scaler.plan.effective_filter());
                            stats.health = view.health;
                            stats.presented += 1;
                            stats.source += 1;
                            tracker.copy_original(epoch.elapsed(), source_at);
                            let delay = out.stamp.captured.elapsed().as_secs_f64() * 1000.;
                            stats.latency_total_ms += delay;
                            stats.latency_max_ms = stats.latency_max_ms.max(delay);
                            stats.elapsed = start.get_or_insert(out.stamp.captured).elapsed().as_secs_f64();
                            tracker.backlog(epoch.elapsed(), 0);
                            last_panel = panel;
                            if !worker.recycle(out) { return Err("Búfer de escalado GPU no recuperable".into()); }
                            stats.rolling = tracker.sample(epoch.elapsed(), false);
                            stats.diagnostics = diag.sample(&stats, false);
                            *shared.lock().unwrap() = stats;
                        }
                        Poll::ExpiredPending | Poll::Discarded | Poll::Failed(_) => {
                            // Explicitly reveal original before starting equivalent CPU scaling.
                            // A detached Vulkan worker cannot hold the X owner or next GPU launch.
                            view.hide_for_fallback()?;
                            spatial_disabled = true;
                            stats.scaling_device = None;
                            stats.scaling_fallback = Some("Escalado GPU tardío o fallido; CPU equivalente");
                            break;
                        }
                        _ => {}
                    }
                }
                #[cfg(feature = "gpu-scaling-experimental")]
                if let Some(worker) = &mut spatial_worker {
                    use crate::gpu_spatial_worker::{Offer, Stamp};
                    if changed {
                        if let Some((before, _)) = &previous { pacer.source(at.duration_since(*before)); }
                    }
                    // While GPU opens, native source stays visible. Keep latest
                    // genuine source and re-verify unchanged pixels on each read.
                    // On ready, the latest static source can be submitted once.
                    let offer = worker.offer(stats.captured);
                    let candidate = if changed { Some((at, scratch.as_slice())) }
                        else { previous.as_ref().map(|(t,p)|(*t,p.as_slice())) };
                    let accepted = match (offer, candidate) {
                        (Offer::WaitForInit | Offer::AlreadyHandled, _) => true,
                        (Offer::Submit, Some((captured, rgb))) => {
                            let deadline = at + pacer.measured_period().unwrap_or(Duration::from_millis(33)).min(STALE_LIMIT / 2);
                            worker.submit(Stamp { epoch: surface_epoch, sequence: stats.captured,
                                captured, verified: at, deadline }, rgb, Instant::now())
                        }
                        (Offer::Submit, None) => true,
                        (Offer::Retire, _) => false,
                    };
                    if !accepted {
                        // New original while GPU is busy: never leave a stale layer
                        // obscuring it. Retire this worker (late replies discarded)
                        // and switch to explicitly identified CPU-equivalent scaling.
                        view.hide_for_fallback()?;
                        spatial_disabled = true;
                        stats.scaling_device = None;
                        stats.scaling_fallback = Some("Escalado GPU no sigue los originales; CPU equivalente");
                        stats.skip_busy += 1;
                        if worker.pending() {
                            stats.dropped_originals += 1;
                            stats.dropped = stats.dropped_originals + stats.dropped_generations;
                            tracker.dropped(epoch.elapsed(), DropStage::Renderer, 1);
                        }
                        break;
                    }
                    if changed {
                        if let Some((_, old)) = previous.replace((at, std::mem::take(&mut scratch))) { scratch = old; }
                    }
                    // Only checked output replies increment source/presented.
                    stats.rolling = tracker.sample(epoch.elapsed(), false);
                    stats.diagnostics = diag.sample(&stats, false);
                    *shared.lock().unwrap() = stats;
                    thread::sleep(Duration::from_millis(1));
                    continue;
                }
                let panel = hud.lock().unwrap().clone();
                if !changed {
                    if let Some((before, _)) = &previous {
                        let panel_changed = match (&last_panel, &panel) {
                            (Some(a), Some(b)) => !Arc::ptr_eq(a, b),
                            (None, None) => false,
                            _ => true,
                        };
                        // No HUD-only repaint when health is waiting or stale.
                        if panel_changed && view.health == CaptureHealth::Live {
                            match view.repaint(panel.as_deref(), &diag)? {
                                Repaint::Done => last_panel = panel,
                                Repaint::Deferred => {}
                                Repaint::Retire => break,
                            }
                        }
                        let now = epoch.elapsed();
                        if tracker.due(now) || diag.due() {
                            // Even an unchanged poll can be the first fresh
                            // report after 500 ms. Never consume it as HUD only.
                            if let Some(b) = &mut budget {
                                if b.sample(now, &mut tracker, &mut stats)? {
                                    if let Some(g) = device.as_deref_mut() {
                                        g.reset_live_epoch();
                                    }
                                }
                                b.publish(&mut stats);
                            } else {
                                stats.rolling = tracker.sample(now, false);
                            }
                            stats.diagnostics = diag.sample(&stats, false);
                            *shared.lock().unwrap() = stats;
                        }
                        #[allow(unused_mut)]
                        let mut wait = pacer.poll_delay(before.elapsed(), true);
                        #[cfg(feature = "gpu-scaling-experimental")]
                        if spatial_worker.is_some() { wait = wait.min(Duration::from_millis(1)); }
                        if !wait.is_zero() {
                            thread::sleep(wait);
                        }
                    }
                    continue;
                }
                let rgb = std::mem::take(&mut scratch);
                if let Some((before, last)) = &previous {
                    let interval = at.duration_since(*before);
                    pacer.source(interval);
                    if fg && !budget.as_mut().is_some_and(BudgetBridge::defer_direct) {
                        let outcome = if interval > Duration::from_millis(200)
                            || (!maximize && !pacer.can_dispatch(at.elapsed()))
                        {
                            stats.skip_deadline += 1;
                            stats.skipped += 1;
                            None
                        } else if let Some(g) = device.as_deref_mut() {
                            let started = Instant::now();
                            let stamp = diag.begin();
                            // Same shader/threshold as legacy; precise result reason
                            // from confidence wrapper, not guessed from duration.
                            let batch = if let Some(b) = &mut budget {
                                let deadline =
                                    at + pacer.measured_period().unwrap_or(Duration::ZERO);
                                let request = b.request(&pacer, deadline, 2);
                                let result = g.midpoint_with_budget(
                                    last,
                                    &rgb,
                                    (internal.width.into(), internal.height.into()),
                                    3,
                                    request,
                                    &mut b.policy,
                                )?;
                                let report = b.policy.report();
                                if matches!(report.reason, Some(gpu::SkipReason::NoNetGain | gpu::SkipReason::LatencyBudget)) {
                                    native_retirement(plan, Some("FG retirada: ganancia o latencia insuficiente"), || view.hide_for_fallback())?;
                                }
                                diag.busy(report.busy_percent);
                                b.report(epoch.elapsed(), report);
                                stats.budget_report = Some(report);
                                result
                            } else {
                                g.with_confidence(
                                    last,
                                    &rgb,
                                    (internal.width.into(), internal.height.into()),
                                    3,
                                    &[(1, 2)],
                                    gpu::InterpolationOptions::default(),
                                )?
                            };
                            let wall = started.elapsed();
                            diag.stage(Stage::GpuWall, stamp);
                            let gpu_ms = batch.gpu_ms;
                            let slot = batch
                                .slots
                                .into_iter()
                                .next()
                                .ok_or("Falta fotograma intermedio")?;
                            if gpu_ms > 0. {
                                pacer.gpu(wall, Duration::from_secs_f64(gpu_ms / 1000.));
                                tracker.gpu_ms(epoch.elapsed(), gpu_ms);
                                stats.gpu_ms += gpu_ms;
                            }
                            if let Some(reason) = slot.skip_reason {
                                note_skip_reason(&mut stats, reason);
                            }
                            Some(slot.outcome)
                        } else {
                            #[cfg(test)]
                            {
                                Some(
                                    frost_render::midpoint(
                                        last,
                                        &rgb,
                                        internal.width.into(),
                                        internal.height.into(),
                                        3,
                                    )
                                    .map_err(|_| "CPU")?,
                                )
                            }
                            #[cfg(not(test))]
                            {
                                return Err("GPU no disponible".into());
                            }
                        };
                        if let Some(out) = outcome {
                            match out {
                                Outcome::Generated(mid) => {
                                    let id = tracker.generated(epoch.elapsed());
                                    stats.generated_ready += 1;
                                    // A late intermediate has no value if it delays
                                    // the original. Never queue a catch-up burst.
                                    if !pacer.can_show_generated(at.elapsed()) {
                                        stats.skip_deadline += 1;
                                        stats.skipped += 1;
                                        stats.dropped_generations += 1;
                                        tracker.dropped(epoch.elapsed(), DropStage::Renderer, 1);
                                    } else {
                                        let t = Instant::now();
                                        if stop.load(Relaxed)
                                            || !view.show_measured(
                                                at,
                                                &mid,
                                                panel.as_deref(),
                                                Some(&mut diag),
                                            )?
                                        {
                                            break;
                                        }
                                        let cost = t.elapsed();
                                        pacer.copied(cost);
                                        #[cfg(test)]
                                        if &mid != last && mid != rgb {
                                            stats.distinct += 1;
                                        }
                                        if let Some(id) = id {
                                            tracker.copy_generated(id, epoch.elapsed(), source_at);
                                        }
                                        stats.generated += 1;
                                        stats.presented += 1;
                                        let wait = pacer.wait_after_generated(at.elapsed(), cost);
                                        if !wait.is_zero() {
                                            thread::sleep(wait);
                                        }
                                    }
                                }
                                Outcome::Skip => stats.skipped += 1,
                            }
                        }
                    }
                }
                let copy_started = Instant::now();
                if stop.load(Relaxed)
                    || !view.show_measured(at, &rgb, panel.as_deref(), Some(&mut diag))?
                {
                    break;
                }
                pacer.copied(copy_started.elapsed());
                stats.output = Some(rect.size);
                stats.processing = Some(internal);
                stats.capture_size = Some(rect.size);
                stats.effective_filter = Some(view.scaler.plan.effective_filter());
                stats.health = view.health;
                stats.presented += 1;
                stats.source += 1;
                if stats.source == 1 {
                    eprintln!("FROST_LIFECYCLE event=first_checked_copy route=legacy hud={} physical=false", panel.is_some());
                }
                tracker.copy_original(epoch.elapsed(), source_at);
                let delay = at.elapsed().as_secs_f64() * 1000.;
                stats.latency_total_ms += delay;
                stats.latency_max_ms = stats.latency_max_ms.max(delay);
                stats.elapsed = start.get_or_insert(at).elapsed().as_secs_f64();
                tracker.backlog(epoch.elapsed(), 0);
                let now = epoch.elapsed();
                if let Some(b) = &mut budget {
                    if b.sample(now, &mut tracker, &mut stats)? {
                        if let Some(g) = device.as_deref_mut() {
                            g.reset_live_epoch();
                        }
                    }
                    b.publish(&mut stats);
                } else {
                    stats.rolling = tracker.sample(now, false);
                }
                stats.dropped = stats.dropped_originals + stats.dropped_generations;
                stats.diagnostics = diag.sample(&stats, false);
                *shared.lock().unwrap() = stats;
                if let Some((_, old)) = previous.replace((at, rgb)) {
                    scratch = old;
                }
                last_panel = panel;
                let wait = pacer.poll_delay(at.elapsed(), false);
                if !wait.is_zero() {
                    thread::sleep(wait);
                }
            }
            require_motion = view.watch_tripped()
                || matches!(
                    view.health,
                    CaptureHealth::UnchangedPassthrough | CaptureHealth::Reacquiring
                );
            // Destroy the old overlay before publishing stats or waiting on a
            // contended lock. Its watchdog must never report into a new epoch.
            drop(view);
            #[cfg(feature = "gpu-scaling-experimental")]
            {
                if spatial_worker.is_some() {
                    stats.scaling_device = None;
                    stats.output = None;
                    stats.processing = None;
                    stats.capture_size = None;
                    stats.effective_filter = None;
                    stats.health = CaptureHealth::Reacquiring;
                }
                drop(spatial_worker);
            }
            if require_motion {
                stats.output = None;
                stats.processing = None;
                stats.capture_size = None;
                stats.effective_filter = None;
                stats.health = CaptureHealth::Reacquiring;
            }
            if let Some(g) = device.as_deref_mut() {
                if maximize {
                    g.reset_live_epoch();
                }
            }
            stats.rolling = tracker.sample(epoch.elapsed(), true);
            stats.diagnostics = diag.sample(&stats, true);
            *shared.lock().unwrap() = stats;
        }
        Ok(())
    }
}

struct BudgetBridge {
    policy: LiveBudgetPolicy,
    baseline: Option<DeliveryRate>,
    processed: Option<DeliveryRate>,
    serial: u64,
    calibration: Calibration,
    first_trial_source: bool,
    trial_started: Option<Duration>,
    last_evidence: Option<Duration>,
    strict_delayed: bool,
    processed_original_latency: Option<Duration>,
}
impl BudgetBridge {
    fn new(options: Option<GenerationOptions>, _baseline_valid: bool) -> Option<Self> {
        if options?.policy != GenerationPolicy::MaximizeCopies {
            return None;
        }
        // A scalar cannot prove epoch, clean source or independent windows.
        // Never import a saved FPS number into this same-surface comparison.
        Some(Self {
            policy: LiveBudgetPolicy::new(LiveBudgetConfig::maximize_delivered())
                .expect("fixed valid policy"),
            baseline: None,
            processed: None,
            serial: 1,
            calibration: Calibration::default(),
            first_trial_source: false,
            trial_started: None,
            last_evidence: None,
            strict_delayed: false,
            processed_original_latency: None,
        })
    }
    #[cfg(feature = "async-x2-experimental")]
    fn matched_async(options: GenerationOptions) -> Option<Self> {
        let mut bridge = Self::new(Some(options), false)?;
        bridge.strict_delayed = true;
        Some(bridge)
    }

    fn collecting(&self) -> bool {
        self.baseline.is_none()
    }
    fn publish(&self, stats: &mut Stats) {
        stats.calibrating_baseline = self.collecting();
        stats.baseline_fps = self.baseline.map(|b| b.fps);
        stats.processed_copy_fps = self.processed.map(|b| b.fps);
        stats.baseline_original_latency_p95 = self.baseline.and_then(|b| b.latency_p95);
        stats.processed_original_latency_p95 = self.processed_original_latency;
    }
    fn report(&mut self, now: Duration, report: frost_vulkan_demo::live_budget::LiveBudgetReport) {
        if matches!(
            report.reason,
            Some(gpu::SkipReason::NoNetGain | gpu::SkipReason::LatencyBudget)
        ) {
            // Deliberate backoff is not a processed trial observation. After
            // policy cooldown a real GPU submission starts a fresh window.
            self.trial_started = None;
            self.processed = None;
            self.processed_original_latency = None;
            self.last_evidence = None;
        } else if report.dispatched && self.trial_started.is_none() {
            self.trial_started = Some(now);
            self.last_evidence = None;
        }
    }
    /// Called only on the active surface, after draining capture, copy and
    /// drop events. During collection the planner is disabled, or the direct
    /// X2 dispatch gate is closed. No HUD repaint enters the submit ring.
    fn sample(
        &mut self,
        now: Duration,
        tracker: &mut Tracker,
        stats: &mut Stats,
    ) -> Result<bool> {
        if !self.collecting() {
            let fresh = tracker.due(now);
            stats.rolling = tracker.sample(now, false);
            if fresh {
                if tracker.sampled_at(now) {
                    self.observe(now, stats.rolling);
                } else if self.strict_delayed {
                    self.processed = None;
                    self.processed_original_latency = None;
                }
            }
            return Ok(false);
        }
        let (snapshot, evidence) = tracker.sample_off(now, &mut self.calibration);
        stats.rolling = snapshot;
        let Evidence::Ready(reference) = evidence else {
            return Ok(false);
        };
        // The asynchronous pilot uses a matched delayed-original baseline.
        // Compare original-only capture-to-copy latency, never a percentile
        // diluted by a generated frame's newer capture timestamp.
        let baseline_latency = if self.strict_delayed {
            let Some(latency) = snapshot
                .filter(|s| s.real_submitted.complete && s.real_capture_to_submit.missing == 0)
                .and_then(|s| s.real_capture_to_submit.samples.p95)
            else {
                return Ok(false);
            };
            Some(latency)
        } else {
            None
        };
        // A matched delayed baseline retains pending original captures.
        // Resetting this tracker's capture epoch would reject their later
        // real copies (capture timestamp before new epoch). Full post-dispatch
        // windows below keep baseline and trial measurements independent.
        if !self.strict_delayed && !tracker.reset(now) {
            return Err("No se pudo iniciar una época de medición".into());
        }
        self.baseline = Some(DeliveryRate {
            serial: 1,
            fps: reference.copies_per_second,
            window: reference.window,
            metric: DeliveryMetric::SuccessfulCopies,
            latency_p95: baseline_latency,
        });
        self.trial_started = None;
        self.processed = None;
        self.processed_original_latency = None;
        self.last_evidence = None;
        self.first_trial_source = true;
        stats.rolling = None;
        Ok(true)
    }

    // Only the direct X2 path needs this guard. Cadenced playback resets
    // its source pair automatically when set_enabled(true) takes effect.
    fn defer_direct(&mut self) -> bool {
        self.collecting() || std::mem::take(&mut self.first_trial_source)
    }

    fn observe(
        &mut self,
        now: Duration,
        snapshot: Option<frost_frame_stats::rolling::Snapshot>,
    ) -> bool {
        let Some(s) = snapshot.filter(|s| {
            s.span >= Duration::from_secs(1) && s.submitted.complete && s.source.complete
        }) else {
            if self.strict_delayed {
                self.processed = None;
                self.processed_original_latency = None;
            }
            return false;
        };
        let Some(fps) = s.submitted.per_second else {
            if self.strict_delayed {
                self.processed = None;
                self.processed_original_latency = None;
            }
            return false;
        };
        // Only a full post-dispatch window qualifies as active evidence. A
        // deliberate OFF/calibration/cooldown sample cannot trigger NoNetGain.
        let Some(trial) = self.trial_started else {
            return false;
        };
        if now.saturating_sub(trial) < s.span
            || self
                .last_evidence
                .is_some_and(|last| now.saturating_sub(last) < s.span)
        {
            return false;
        }
        let latency = if self.strict_delayed {
            let real = s.real_capture_to_submit.samples.p95;
            let aggregate = s.capture_to_submit.samples.p95;
            let Some((real, aggregate)) = real.zip(aggregate).filter(|_| {
                s.real_submitted.complete
                    && s.generated_submitted.complete
                    && s.generated_submitted.count > 0
                    && s.real_capture_to_submit.missing == 0
                    && s.capture_to_submit.missing == 0
                    && s.drops.complete
            }) else {
                // Incomplete/zero-generated observations cannot certify gain.
                // Discard older good evidence rather than reusing it.
                self.processed = None;
                self.processed_original_latency = None;
                self.last_evidence = Some(now);
                return false;
            };
            let attributed = self.baseline.is_some_and(|base| {
                s.real_submitted.per_second.is_some_and(|originals| {
                    let rates = [fps, base.fps, originals];
                    rates.iter().all(|v| v.is_finite() && *v > 0.)
                        && s.submitted.count == s.real_submitted.count.saturating_add(s.generated_submitted.count)
                        && fps >= 1.2 * base.fps.max(originals)
                })
            });
            if !attributed {
                self.processed = None;
                self.processed_original_latency = None;
                self.last_evidence = Some(now);
                return false;
            }
            self.processed_original_latency = Some(real);
            Some(real.max(aggregate))
        } else {
            s.capture_to_submit.samples.p95
        };
        self.serial = self.serial.saturating_add(1);
        self.processed = Some(DeliveryRate {
            serial: self.serial,
            fps,
            window: s.span,
            metric: DeliveryMetric::SuccessfulCopies,
            latency_p95: latency,
        });
        self.last_evidence = Some(now);
        false
    }
    fn request(&self, pacer: &Pacer, deadline: Instant, copies: usize) -> LiveBudgetRequest {
        let estimated = pacer
            .measured_costs(copies)
            .map(|(total, gpu, tail)| CostEstimate { total, gpu, tail });
        LiveBudgetRequest {
            deadline,
            inputs: BudgetInputs {
                source_period: pacer.measured_period(),
                estimated,
                backlog: 0,
                delivery: DeliveryEvidence {
                    baseline: self.baseline,
                    processed: self.processed,
                },
            },
            options: gpu::InterpolationOptions::default(),
        }
    }
}

fn note_skip_reason(stats: &mut Stats, reason: gpu::SkipReason) {
    #[allow(unreachable_patterns)]
    match reason {
        gpu::SkipReason::DeviceBusy => stats.skip_busy += 1,
        gpu::SkipReason::SceneChange => stats.skip_cut += 1,
        gpu::SkipReason::LowConfidence => stats.skip_confidence += 1,
        gpu::SkipReason::Deadline => stats.skip_deadline += 1,
        gpu::SkipReason::Backlog => stats.skip_backlog += 1,
        gpu::SkipReason::NoNetGain => stats.skip_no_gain += 1,
        gpu::SkipReason::LatencyBudget => stats.skip_latency_budget += 1,
        gpu::SkipReason::SourceRate => stats.skip_source_rate += 1,
        gpu::SkipReason::BudgetUnavailable => stats.skip_budget_unknown += 1,
        _ => stats.skip_unknown += 1,
    }
}

fn record_cadence_drops(
    cadence: &Cadenced,
    tracker: &mut Tracker,
    now: Duration,
    seen: &mut (u64, u64),
) {
    let d = cadence.planner.drop_counts();
    let planner = d.queued_real + d.queued_generated + d.rejected_real + d.rejected_generated;
    let renderer = cadence.extra_real + cadence.extra_generated;
    tracker.dropped(now, DropStage::Planner, planner.saturating_sub(seen.0));
    tracker.dropped(now, DropStage::Renderer, renderer.saturating_sub(seen.1));
    *seen = (planner, renderer);
}
/// Avoid allocating or converting/writing RGB when the sampled image is
/// unchanged. Compare actual displayed channels, not X11 padding bytes.
fn decode_rgb_if_changed(
    raw: &[u8],
    size: Resolution,
    small: Resolution,
    sample_x: &[usize],
    previous: Option<&[u8]>,
    rgb: &mut Vec<u8>,
) -> Result<bool> {
    let rows = || {
        (0..small.height as usize).map(|y| {
            let sy = (2 * y + 1) * size.height as usize / (2 * small.height as usize);
            &raw[4 * sy * size.width as usize..][..4 * size.width as usize]
        })
    };
    if let Some(prev) = previous.filter(|p| p.len() == small.pixels() * 3) {
        let same = if small == size {
            prev.as_chunks::<3>()
                .0
                .iter()
                .zip(raw.as_chunks::<4>().0)
                .all(|(&[r, g, b], p)| p[0] == b && p[1] == g && p[2] == r)
        } else {
            rows()
                .zip(prev.chunks_exact(small.width as usize * 3))
                .all(|(row, old)| {
                    sample_x
                        .iter()
                        .zip(old.as_chunks::<3>().0)
                        .all(|(&i, &[r, g, b])| row[i] == b && row[i + 1] == g && row[i + 2] == r)
                })
        };
        if same {
            return Ok(false);
        }
    }
    let needed = small.pixels().checked_mul(3).ok_or("Tamaño RGB desbordado")?;
    if rgb.capacity() < needed {
        rgb.try_reserve_exact(needed - rgb.len())?;
    }
    rgb.resize(needed, 0);
    if small == size {
        for (p, &[b, g, r, _]) in rgb
            .as_chunks_mut::<3>()
            .0
            .iter_mut()
            .zip(raw.as_chunks::<4>().0)
        {
            *p = [r, g, b];
        }
    } else {
        for (row, dst) in rows().zip(rgb.chunks_exact_mut(small.width as usize * 3)) {
            for (&i, p) in sample_x.iter().zip(dst.as_chunks_mut::<3>().0) {
                *p = [row[i + 2], row[i + 1], row[i]];
            }
        }
    }
    Ok(true)
}

// Own the source pixels only as long as a pending planned slot can need them.
// This also bounds GPU output cache memory even at high source/refresh rates.
struct Cadenced {
    planner: Planner,
    frames: VecDeque<(Duration, Arc<[u8]>)>,
    intermediate: VecDeque<Intermediate>,
    extra_real: u64,
    extra_generated: u64,
    budget: memory::QueueBudget,
    image_bytes: usize,
    memory_pressure: bool,
}
struct Intermediate {
    // Match the exact slot, not only its deadline.
    slot: Slot,
    pixels: Arc<[u8]>,
    id: Option<SubmissionId>,
}
/// Existing Planner slots and immutable sources; no render has run.
struct PlannedPair {
    left: Arc<[u8]>,
    right: Arc<[u8]>,
    slots: Vec<Slot>,
    ratios: Vec<(u32, u32)>,
    // Legacy dispatch deadline; the asynchronous worker must reserve its
    // own generated-copy time instead.
    synchronous_deadline: Option<Duration>,
}

struct DueFrame {
    slot: Slot,
    pixels: Arc<[u8]>,
    id: Option<SubmissionId>,
}

fn cadence_batch_slots(mode: GenerationMode) -> u32 {
    match mode {
        GenerationMode::Off | GenerationMode::X2 => 1,
        GenerationMode::X3 => 2,
        GenerationMode::X4 | GenerationMode::Adaptive { .. } => 3,
    }
}

impl Cadenced {
    #[cfg(test)]
    fn new(options: GenerationOptions, size: Resolution) -> Option<Self> {
        let pixels = memory::rgb_bytes(size.width.into(), size.height.into()).ok()?;
        let budget = memory::QueueBudget::select(pixels, cadence_batch_slots(options.mode), None).ok()?;
        Self::new_with_budget(options, size, budget)
    }
    fn new_with_budget(options: GenerationOptions, size: Resolution, budget: memory::QueueBudget) -> Option<Self> {
        let pixels = size.pixels().checked_mul(3)?;
        if pixels == 0 || pixels as u64 != budget.image_bytes
            || budget.queue_images < 2+cadence_batch_slots(options.mode) as usize {
            return None;
        }
        Some(Self {
            planner: options.planner()?,
            frames: VecDeque::new(),
            intermediate: VecDeque::new(),
            extra_real: 0,
            extra_generated: 0,
            budget,
            image_bytes: pixels,
            memory_pressure: false,
        })
    }

    fn memory_pressure(&self) -> bool { self.memory_pressure }

    // Purge obsolete slots first, then discard oldest processed work rather
    // than make the original-frame queue grow. Inserting a new original
    // must not evict another pending original: request fail-open instead.
    fn reserve_cache_slot(&mut self) -> bool {
        self.prune();
        while !self.budget.has_slot(self.frames.len(), self.intermediate.len()) {
            if self.intermediate.pop_front().is_none() {
                return false;
            }
        }
        true
    }
    fn drop_counts(&self) -> (u64, u64) {
        let d = self.planner.drop_counts();
        (
            self.extra_real + d.rejected_real + d.queued_real,
            self.extra_generated + d.rejected_generated + d.queued_generated,
        )
    }
    #[cfg(test)]
    fn dropped(&self) -> u64 {
        let (a, b) = self.drop_counts();
        a + b
    }
    fn next_due(&self) -> Option<Duration> {
        self.planner.queued().next().map(|s| s.due)
    }
    /// Register capture and schedule without waiting for interpolation.
    fn plan_ingest(
        &mut self,
        now: Duration,
        rgb: Vec<u8>,
        stats: &mut Stats,
        tracker: Option<&mut Tracker>,
    ) -> Option<PlannedPair> {
        if self.frames.back().is_some_and(|(_, p)| p.as_ref() == rgb) {
            return None;
        }
        if rgb.len() != self.image_bytes {
            return None;
        }
        if !self.reserve_cache_slot() {
            self.memory_pressure = true;
            return None;
        }
        let previous = self.frames.back().cloned();
        if !self.planner.push(now, false) {
            return None;
        }
        stats.captured += 1;
        if let Some(t) = tracker {
            t.capture(now);
        }
        let rgb: Arc<[u8]> = rgb.into();
        self.frames.push_back((now, rgb.clone()));
        let pair = previous.and_then(|(before, last)| {
            // Planner limits due times by refresh, rejects slow pairs, and may give
            // non-multiple adaptive fractions. Dispatch at most three slots together.
            let pending: Vec<Slot> = self
                .planner
                .queued()
                .filter(|s| s.kind == Kind::Generated && s.left == before && s.right == now)
                .collect();
            let n = pending.len();
            let max = n.min(gpu::MAX_SLOTS);
            let mut slots = Vec::with_capacity(max);
            let mut ratios = Vec::with_capacity(max);
            for i in 0..max {
                // If adaptive target exceeds the supported multiplier, choose
                // evenly spaced interior slots. Missing planned slots will drop.
                let slot = pending[i * n / max];
                let req = self.planner.request(
                    slot,
                    Source { id: 1, at: before },
                    Some(Source { id: 2, at: now }),
                );
                if let Some(req) = req {
                    if let Ok(frac) = gpu::planner_fraction(req.numerator, req.denominator) {
                        if ratios.last() != Some(&frac) {
                            slots.push(slot);
                            ratios.push(frac);
                        }
                    }
                }
            }
            if ratios.is_empty() {
                return None;
            }
            let synchronous_deadline = self
                .planner
                .queued()
                .find(|s| s.kind == Kind::Real)
                .map(|s| s.due)
                .or_else(|| slots.first().map(|s| s.due));
            Some(PlannedPair { left: last, right: rgb, slots, ratios, synchronous_deadline })
        });
        self.prune();
        pair
    }

    fn slot_pending(&self, slot: Slot) -> bool {
        slot.kind == Kind::Generated && self.planner.queued().any(|s| s == slot)
    }

    /// The caller checks epoch and deadline for async results with PairGate.
    /// A consumed/preempted slot, duplicate result or malformed image never
    /// enters the owner's intermediate cache.
    fn accept_generated(
        &mut self,
        slot: Slot,
        pixels: Arc<[u8]>,
        done: Duration,
        stats: &mut Stats,
        tracker: Option<&mut Tracker>,
    ) -> bool {
        if pixels.len() != self.image_bytes
            || !self.slot_pending(slot)
            || self.intermediate.iter().any(|f| f.slot == slot)
        {
            return false;
        }
        if !self.reserve_cache_slot() {
            return false;
        }
        stats.generated_ready += 1;
        let id = tracker.and_then(|t| t.generated(done));
        self.intermediate.push_back(Intermediate { slot, pixels, id });
        self.prune();
        true
    }

    /// Existing synchronous API uses the same planning and commit steps.
    /// This refactor does not enable any asynchronous GPU or counter mode.
    fn ingest(
        &mut self,
        now: Duration,
        rgb: Vec<u8>,
        mut render: impl FnMut(
            &[u8],
            &[u8],
            &[(u32, u32)],
            Option<Duration>,
        ) -> Result<(Vec<Outcome>, f64)>,
        stats: &mut Stats,
        mut tracker: Option<&mut Tracker>,
        completed: impl Fn() -> Duration,
    ) -> Result<()> {
        let Some(pair) = self.plan_ingest(now, rgb, stats, tracker.as_deref_mut()) else {
            if self.memory_pressure() {
                return Err(memory_fallback("La cola de originales está llena"));
            }
            return Ok(());
        };
        let (out, ms) = render(
            &pair.left,
            &pair.right,
            &pair.ratios,
            pair.synchronous_deadline,
        )?;
        if out.len() != pair.slots.len() {
            return Err("Número de fotogramas generado incorrecto".into());
        }
        stats.gpu_ms += ms;
        let done = completed();
        if ms > 0. {
            if let Some(t) = tracker.as_deref_mut() {
                t.gpu_ms(done, ms);
            }
        }
        let mut skip = false;
        for (slot, out) in pair.slots.into_iter().zip(out) {
            match out {
                Outcome::Generated(p) => {
                    if !self.accept_generated(slot, p.into(), done, stats, tracker.as_deref_mut()) {
                        skip = true;
                    }
                }
                Outcome::Skip => skip = true,
            }
        }
        if skip {
            stats.skipped += 1;
        }
        Ok(())
    }
    fn prune(&mut self) {
        let newest = self.frames.back().map(|(at, _)| *at);
        self.frames.retain(|(at, _)| {
            newest == Some(*at)
                || self
                    .planner
                    .queued()
                    .any(|s| s.kind == Kind::Real && s.left == *at)
        });
        self.intermediate.retain(|frame| {
            self.planner.queued().any(|s| s == frame.slot)
        });
        debug_assert!(self.frames.len()+self.intermediate.len() <= self.budget.queue_images);
    }
    /// Exact slot metadata remains available to a future UsefulOutput check.
    fn next_frame(&mut self, now: Duration) -> Option<DueFrame> {
        let slot = self.planner.poll(now)?;
        let frame = match slot.kind {
            Kind::Real => self
                .frames
                .iter()
                .find(|(at, _)| *at == slot.left)
                .map(|(_, p)| DueFrame { slot, pixels: p.clone(), id: None }),
            Kind::Generated => self
                .intermediate
                .iter()
                .find(|f| f.slot == slot)
                .map(|f| DueFrame { slot, pixels: f.pixels.clone(), id: f.id }),
        };
        self.prune();
        if frame.is_none() {
            match slot.kind {
                Kind::Real => self.extra_real += 1,
                Kind::Generated => self.extra_generated += 1,
            }
        }
        frame
    }

    fn next(
        &mut self,
        now: Duration,
        _stats: &mut Stats,
    ) -> Option<(Kind, Duration, Arc<[u8]>, Option<SubmissionId>)> {
        self.next_frame(now).map(|f| {
            let at = if f.slot.kind == Kind::Real { f.slot.left } else { f.slot.right };
            (f.slot.kind, at, f.pixels, f.id)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{App, Message};
    fn create(d: &Display, title: &str) -> Window {
        let id = d.c.generate_id().unwrap();
        d.c.create_window(
            24,
            id,
            d.root,
            50,
            50,
            400,
            200,
            0,
            WindowClass::INPUT_OUTPUT,
            d.c.setup().roots[d.screen].root_visual,
            &CreateWindowAux::new()
                .background_pixel(0x123456)
                .event_mask(
                    EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::KEY_PRESS,
                ),
        )
        .unwrap()
        .check()
        .unwrap();
        d.c.change_property8(
            PropMode::REPLACE,
            id,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            title.as_bytes(),
        )
        .unwrap()
        .check()
        .unwrap();
        d.c.map_window(id).unwrap().check().unwrap();
        thread::sleep(Duration::from_millis(250));
        id
    }
    fn layer(d: &Display, id: Window) -> Option<Window> {
        d.c.query_tree(d.root)
            .unwrap()
            .reply()
            .unwrap()
            .children
            .into_iter()
            .find(|&w| {
                d.c.get_property(false, w, d.a.WM_TRANSIENT_FOR, AtomEnum::WINDOW, 0, 1)
                    .unwrap()
                    .reply()
                    .ok()
                    .and_then(|v| v.value32()?.next())
                    == Some(id)
            })
    }
    fn geometry(d: &Display, id: Window) -> (i16, i16, u16, u16) {
        let pos =
            d.c.translate_coordinates(id, d.root, 0, 0)
                .unwrap()
                .reply()
                .unwrap();
        let g = d.c.get_geometry(id).unwrap().reply().unwrap();
        (pos.dst_x, pos.dst_y, g.width, g.height)
    }
    fn wait(app: &mut App, predicate: impl Fn(&App) -> bool) {
        let now = Instant::now();
        loop {
            thread::sleep(Duration::from_millis(15));
            app.update(Message::Tick(Instant::now()));
            if predicate(app) {
                return;
            }
            assert!(
                now.elapsed() < Duration::from_secs(3),
                "timeout {:?} {:?}",
                app.error,
                app.stats
            );
        }
    }
    fn finish_countdown(app: &mut App) {
        let start = app.countdown.unwrap().0;
        while start.elapsed() < frost_ui::DELAY {
            assert!(app.live.is_none());
            thread::sleep(Duration::from_millis(25));
        }
        wait(app, |a| a.stats.source > 0);
    }
    #[cfg(feature = "shm-capture-experimental")]
    #[test]
    #[ignore = "solo KWin virtual privado; comparar FROST_X11_SHM=0/1"]
    fn virtual_shm_capture_parity() {
        let home = std::env::var("HOME").unwrap();
        assert!(home.starts_with("/tmp/frost-kwin."));
        assert_eq!(std::env::var("XDG_RUNTIME_DIR").unwrap(), home);
        assert_eq!(std::env::var("FROST_VIRTUAL_TEST").as_deref(), Ok("1"));
        assert_eq!(std::env::var("LIBGL_ALWAYS_SOFTWARE").as_deref(), Ok("1"));
        let enabled = match std::env::var("FROST_X11_SHM").as_deref() {
            Ok("0") => false,
            Ok("1") => true,
            _ => panic!("fixture requires explicit FROST_X11_SHM=0/1"),
        };
        let d = Display::connect().unwrap();
        let id = create(&d, "FrostTestShmParity");
        let size = Resolution { width: 401, height: 201 };
        d.c.configure_window(id, &ConfigureWindowAux::new()
            .width(u32::from(size.width)).height(u32::from(size.height)))
            .unwrap().check().unwrap();
        let begin = Instant::now();
        while geometry(&d, id).2 != size.width || geometry(&d, id).3 != size.height {
            assert!(begin.elapsed() < Duration::from_secs(2), "odd client geometry not applied");
            thread::sleep(Duration::from_millis(10));
        }
        let target = Target::focused(Display::connect().unwrap()).unwrap();
        assert_eq!(target.id, id);
        target.d.c.composite_redirect_window(id, Redirect::AUTOMATIC)
            .unwrap().check().unwrap();
        let rect = target.rect(None).unwrap().unwrap();
        assert_eq!(rect.size, size);
        let stop = Arc::new(AtomicBool::new(false));
        let mut view = Surface::new(&target, rect, Plan::native(size), false, None, Some(stop.clone()), false)
            .unwrap().unwrap();
        assert_eq!(view.scaler.plan.input, size);
        assert_eq!(view.shm.is_some(), enabled, "unexpected X11 capture transport at open");

        let gc = d.c.generate_id().unwrap();
        d.c.create_gc(gc, id, &CreateGCAux::new()).unwrap().check().unwrap();
        let fill = |color: u32, x, y, width, height| {
            d.c.change_gc(gc, &ChangeGCAux::new().foreground(color)).unwrap().check().unwrap();
            d.c.poly_fill_rectangle(id, gc, &[Rectangle { x, y, width, height }])
                .unwrap().check().unwrap();
        };
        let paint = |color: u32| {
            fill(color, 0, 0, size.width, size.height);
            fill(0x11a5ef, size.width as i16 - 1, size.height as i16 - 1, 1, 1);
        };
        let reference = || {
            // Keep the source static during both reads. Sample only our
            // fresh named pixmap via the conventional reply-based route.
            let c = &target.d.c;
            let source = NamedPixmap::current(c, id).unwrap();
            let raw = c.get_image(ImageFormat::Z_PIXMAP, source.id, 0, 0,
                size.width, size.height, u32::MAX).unwrap().reply().unwrap().data;
            assert_eq!(raw.len(), size.pixels() * 4);
            raw.chunks_exact(4).flat_map(|p| [p[2], p[1], p[0]]).collect::<Vec<_>>()
        };
        let assert_frame = |rgb: &[u8], color: [u8; 3]| {
            assert_eq!(rgb.len(), size.pixels() * 3);
            assert!(rgb[..rgb.len() - 3].chunks_exact(3).all(|p| p == color));
            assert_eq!(&rgb[rgb.len() - 3..], &[0x11, 0xa5, 0xef]);
            assert_eq!(rgb, reference().as_slice());
        };
        paint(0x193b7d);
        let first = view.read().unwrap();
        assert_frame(&first, [0x19, 0x3b, 0x7d]);
        assert_eq!(view.shm.is_some(), enabled, "first read fell back");
        let mut scratch = Vec::new();
        assert!(!view.read_changed(Some(&first), &mut scratch, None).unwrap());
        assert_eq!(view.shm.is_some(), enabled, "unchanged read fell back");

        paint(0xc41289);
        assert!(view.read_changed(Some(&first), &mut scratch, None).unwrap());
        assert_ne!(scratch, first);
        assert_frame(&scratch, [0xc4, 0x12, 0x89]);
        assert_eq!(view.shm.is_some(), enabled, "changed read fell back");

        assert!(view.observe_source(true).unwrap());
        assert!(view.show(&scratch, None).unwrap());
        let cover = view.window;
        let mapped = || d.c.get_window_attributes(cover).unwrap().reply().unwrap().map_state == MapState::VIEWABLE;
        assert!(mapped());
        stop.store(true, Relaxed);
        let stopping = Instant::now();
        while mapped() {
            assert!(stopping.elapsed() < STALE_LIMIT, "stop did not promptly unmap");
            thread::sleep(Duration::from_millis(5));
        }
        drop(view);
        assert!(layer(&d, id).is_none());
        d.c.free_gc(gc).unwrap().check().unwrap();
        d.c.destroy_window(id).unwrap().check().unwrap();
        println!("FROST_SHM_PARITY route={} 401x201 exact BGR-to-RGB, last pixel, unchanged, changed, stop and cleanup",
            if enabled { "mit-shm" } else { "get-image" });
    }

    #[cfg(feature = "shm-capture-experimental")]
    #[test]
    #[ignore = "solo KWin virtual privado; microprueba secuencial de captura"]
    fn virtual_shm_capture_microbench() {
        const WARMUP: usize = 8;
        const SAMPLES: usize = 32;
        let home = std::env::var("HOME").unwrap();
        assert!(home.starts_with("/tmp/frost-kwin."));
        assert_eq!(std::env::var("XDG_RUNTIME_DIR").unwrap(), home);
        assert_eq!(std::env::var("FROST_VIRTUAL_TEST").as_deref(), Ok("1"));
        assert_eq!(std::env::var("LIBGL_ALWAYS_SOFTWARE").as_deref(), Ok("1"));
        let enabled = match std::env::var("FROST_X11_SHM").as_deref() {
            Ok("0") => false,
            Ok("1") => true,
            _ => panic!("fixture requires explicit FROST_X11_SHM=0/1"),
        };
        let route = if enabled { "mit-shm" } else { "get-image" };

        // This is the app-side process high-water mark, not total server
        // memory or PSS. Each A/B block runs in a fresh test process.
        fn rss() -> (u64, u64) {
            let status = std::fs::read_to_string("/proc/self/status").unwrap();
            let kib = |key| {
                let mut fields = status.lines().find(|line| line.starts_with(key))
                    .unwrap().split_whitespace();
                let _ = fields.next().unwrap();
                let value = fields.next().unwrap().parse::<u64>().unwrap();
                assert_eq!(fields.next(), Some("kB"));
                value
            };
            (kib("VmRSS:"), kib("VmHWM:"))
        }

        let (rss_before, hwm_before) = rss();
        let d = Display::connect().unwrap();
        let id = create(&d, "FrostTestShmCaptureBenchmark");
        let size = Resolution { width: 1280, height: 720 };
        assert_eq!(size.width % 2, 0);
        d.c.configure_window(id, &ConfigureWindowAux::new()
            .width(u32::from(size.width)).height(u32::from(size.height)))
            .unwrap().check().unwrap();
        let begin = Instant::now();
        loop {
            let (_, _, w, h) = geometry(&d, id);
            if (w, h) == (size.width, size.height) { break; }
            assert!(begin.elapsed() < Duration::from_secs(2), "720p client geometry not applied");
            thread::sleep(Duration::from_millis(10));
        }
        let target = Target::focused(Display::connect().unwrap()).unwrap();
        assert_eq!(target.id, id);
        target.d.c.composite_redirect_window(id, Redirect::AUTOMATIC)
            .unwrap().check().unwrap();
        let rect = target.rect(None).unwrap().unwrap();
        assert_eq!(rect.size, size);
        let mut view = Surface::new(&target, rect, Plan::native(size), false, None, None, false)
            .unwrap().unwrap();
        assert_eq!(view.scaler.plan.input, size);
        assert_eq!(view.shm.is_some(), enabled);

        let gc = d.c.generate_id().unwrap();
        d.c.create_gc(gc, id, &CreateGCAux::new()).unwrap().check().unwrap();
        let half = size.width / 2;
        let fill = |color: [u8; 3], x| {
            let value = u32::from_be_bytes([0, color[0], color[1], color[2]]);
            d.c.change_gc(gc, &ChangeGCAux::new().foreground(value)).unwrap().check().unwrap();
            d.c.poly_fill_rectangle(id, gc, &[Rectangle {
                x, y: 0, width: half, height: size.height
            }]).unwrap().check().unwrap();
        };
        let mut previous = Vec::with_capacity(size.pixels() * 3);
        let mut scratch = Vec::with_capacity(size.pixels() * 3);
        let mut diag = Diagnostics::for_capture_benchmark();
        let mut measured = Vec::with_capacity(SAMPLES);
        for i in 0..WARMUP + SAMPLES {
            // Different left/right colors every sample. Every block uses
            // the same deterministic sequence; draw and server checks
            // complete before timing begins.
            let i = i as u8;
            let left = [17u8.wrapping_add(i.wrapping_mul(37)),
                        91u8.wrapping_add(i.wrapping_mul(13)),
                        203u8.wrapping_add(i.wrapping_mul(29))];
            let right = [left[2] ^ 0x5a, left[0] ^ 0xa5, left[1] ^ 0xdd];
            fill(left, 0);
            fill(right, half as i16);
            let start = Instant::now();
            let changed = view.read_changed(
                (!previous.is_empty()).then_some(previous.as_slice()),
                &mut scratch,
                Some(&mut diag),
            ).unwrap();
            let wall_ms = start.elapsed().as_secs_f64() * 1000.;
            let [capture, readback, convert] = diag.take_capture_benchmark_sample();
            assert_eq!([capture.count, readback.count, convert.count], [1; 3]);
            assert!(changed);
            assert_eq!(view.shm.is_some(), enabled, "capture transport changed during block");

            // Check every returned RGB pixel once, outside measured time.
            // Avoid an extra GetImage here: the odd-size test already checks
            // independent route parity, and that would bias this benchmark.
            assert_eq!(scratch.len(), size.pixels() * 3);
            for row in scratch.chunks_exact(usize::from(size.width) * 3) {
                let (l, r) = row.split_at(usize::from(half) * 3);
                assert!(l.chunks_exact(3).all(|p| p == left));
                assert!(r.chunks_exact(3).all(|p| p == right));
            }
            if usize::from(i) >= WARMUP {
                measured.push([wall_ms, capture.total_ms, readback.total_ms, convert.total_ms]);
            }
            std::mem::swap(&mut previous, &mut scratch);
        }
        assert_eq!(measured.len(), SAMPLES);
        let (rss_after, hwm_after) = rss();
        // No overlay was mapped: only the capture/read/CPU conversion path.
        assert!(!view.mapped);
        drop(view);
        assert!(layer(&d, id).is_none());
        d.c.free_gc(gc).unwrap().check().unwrap();
        d.c.destroy_window(id).unwrap().check().unwrap();

        // Emit after all timings so printing and parsing cannot bias samples.
        println!(concat!("FROST_SHM_BENCH_META {{\"route\":\"{}\",\"width\":{},\"height\":{},",
            "\"warmup\":{},\"samples\":{},\"rss_before_kib\":{},\"hwm_before_kib\":{},",
            "\"rss_after_kib\":{},\"hwm_after_kib\":{}}}"),
            route, size.width, size.height, WARMUP, SAMPLES,
            rss_before, hwm_before, rss_after, hwm_after);
        for (i, [wall, capture, readback, convert]) in measured.into_iter().enumerate() {
            println!(concat!("FROST_SHM_BENCH_SAMPLE {{\"index\":{},\"wall_ms\":{:.6},",
                "\"capture_ms\":{:.6},\"readback_ms\":{:.6},\"convert_ms\":{:.6}}}"),
                i, wall, capture, readback, convert);
        }
    }

    #[test]
    #[ignore = "solo KWin virtual privado"]
    fn virtual_capture_watchdog() {
        let home = std::env::var("HOME").unwrap();
        assert!(home.starts_with("/tmp/frost-kwin."));
        assert_eq!(std::env::var("XDG_RUNTIME_DIR").unwrap(), home);
        assert_eq!(std::env::var("FROST_VIRTUAL_TEST").as_deref(), Ok("1"));
        let d = Display::connect().unwrap();
        let id = create(&d, "FrostTestWatchdog");
        let target = Target::focused(Display::connect().unwrap()).unwrap();
        target
            .d
            .c
            .composite_redirect_window(id, Redirect::AUTOMATIC)
            .unwrap()
            .check()
            .unwrap();
        let rect = target.rect(None).unwrap().unwrap();
        let mut view = Surface::new(
            &target,
            rect,
            Plan::native(rect.size),
            false,
            None,
            None,
            false,
        )
        .unwrap()
        .unwrap();
        let first = view.read().unwrap();
        assert!(view.observe_source(true).unwrap());
        assert!(view.show(&first, None).unwrap());
        let cover = view.window;
        let mapped = || {
            d.c.get_window_attributes(cover)
                .unwrap()
                .reply()
                .unwrap()
                .map_state
                == MapState::VIEWABLE
        };
        assert!(mapped());
        // Simulate capture/render worker stalled, with no heartbeat and no
        // calls into Surface. The independent watcher must reveal source.
        thread::sleep(STALE_LIMIT + Duration::from_millis(60));
        assert!(view.watch_tripped());
        assert!(!mapped());
        assert!(!view.show(&first, None).unwrap()); // old worker cannot Remap stale output
        assert!(!view.observe_source(false).unwrap());
        assert_eq!(view.health, CaptureHealth::UnchangedPassthrough);
        let gc = d.c.generate_id().unwrap();
        d.c.create_gc(gc, id, &CreateGCAux::new().foreground(0xff0011))
            .unwrap()
            .check()
            .unwrap();
        let draw = |color| {
            d.c.change_gc(gc, &ChangeGCAux::new().foreground(color))
                .unwrap();
            d.c.poly_fill_rectangle(
                id,
                gc,
                &[Rectangle {
                    x: 0,
                    y: 0,
                    width: 40,
                    height: 40,
                }],
            )
            .unwrap()
            .check()
            .unwrap();
        };
        drop(view);
        assert!(layer(&d, id).is_none());
        let stop = Arc::new(AtomicBool::new(false));
        let mut view = Surface::new(
            &target,
            rect,
            Plan::native(rect.size),
            true,
            None,
            Some(stop.clone()),
            false,
        )
        .unwrap()
        .unwrap();
        let cover = view.window;
        let mapped = || {
            d.c.get_window_attributes(cover)
                .unwrap()
                .reply()
                .unwrap()
                .map_state
                == MapState::VIEWABLE
        };
        draw(0xff0011);
        let second = view.read().unwrap();
        assert_ne!(first, second);
        assert!(!view.observe_source(true).unwrap());
        assert_eq!(view.health, CaptureHealth::Reacquiring);
        assert!(!mapped());
        draw(0x0011ff);
        let third = view.read().unwrap();
        assert_ne!(second, third);
        assert!(view.observe_source(true).unwrap());
        assert!(view.show(&third, None).unwrap());
        assert!(mapped());
        assert_eq!(view.health, CaptureHealth::Live);
        stop.store(true, Relaxed);
        let stopping = Instant::now();
        while mapped() {
            assert!(
                stopping.elapsed() < STALE_LIMIT,
                "stop did not promptly unmap"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!view.show(&third, None).unwrap());
        drop(view);
        assert!(layer(&d, id).is_none());
        d.c.destroy_window(id).unwrap().check().unwrap();
        println!(
            "stalled worker unmap, stale remap refused, two-change resume and fresh pixels OK"
        );
    }

    #[test]
    #[ignore = "solo GL software KWin virtual privado"]
    fn virtual_gl_capture_health() {
        use std::process::{Child, Command, Stdio};
        struct Fixture(Child);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let home = std::env::var("HOME").unwrap();
        assert!(home.starts_with("/tmp/frost-kwin."));
        assert_eq!(std::env::var("XDG_RUNTIME_DIR").unwrap(), home);
        assert_eq!(std::env::var("FROST_VIRTUAL_TEST").as_deref(), Ok("1"));
        assert_eq!(std::env::var("LIBGL_ALWAYS_SOFTWARE").as_deref(), Ok("1"));
        for full in [false, true] {
            let mut command = Command::new("nice");
            command.args(["-n", "19", "glxgears", "-geometry", "480x240+20+40"]);
            if full {
                command.arg("-fullscreen");
            }
            let fixture = Fixture(
                command
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap(),
            );
            let begin = Instant::now();
            let target = loop {
                if let Ok(target) = Display::connect().and_then(Target::focused) {
                    break target;
                }
                assert!(
                    begin.elapsed() < Duration::from_secs(5),
                    "GL fixture did not map fullscreen={full}"
                );
                thread::sleep(Duration::from_millis(20));
            };
            let id = target.id;
            let d = Display::connect().unwrap();
            let rect = target.rect(None).unwrap().unwrap();
            let name =
                d.c.get_property(false, id, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 100)
                    .unwrap()
                    .reply()
                    .unwrap()
                    .value;
            assert!(String::from_utf8_lossy(&name)
                .to_lowercase()
                .contains("glxgears"));
            let mut session = crate::Live::start(
                crate::live::Input::Window(Box::new(target)),
                false,
                false,
                // This fixture tests an explicitly requested scaling layer,
                // not Native + FG Off (which now leaves the game untouched).
                Plan::window_processing(crate::scale::ProcessingSize::Percent(50), crate::scale::Filter::Bilinear),
            );
            let t = Instant::now();
            while session.stats().source < 8 && t.elapsed() < Duration::from_secs(3) {
                assert!(
                    !session.finished(),
                    "GL capture stopped {:?}",
                    session.stats()
                );
                thread::sleep(Duration::from_millis(20));
            }
            let measured = session.stats();
            assert!(
                measured.source >= 8 && measured.captured >= 8,
                "GL fixture stale {measured:?}"
            );
            println!(
                "GL own fullscreen={full}, size={:?}, captured={}, copied={}, health={:?}",
                rect.size, measured.captured, measured.source, measured.health
            );
            if !full {
                // Resize only our fixture. Ensure fresh name/geometry and no
                // stale opaque overlay after the transition.
                d.c.configure_window(id, &ConfigureWindowAux::new().width(560u32).height(280u32))
                    .unwrap()
                    .check()
                    .unwrap();
                let begin = Instant::now();
                let expected = Resolution {
                    width: 560,
                    height: 280,
                };
                while session.stats().output != Some(expected)
                    && begin.elapsed() < Duration::from_secs(3)
                    && !session.finished()
                {
                    thread::sleep(Duration::from_millis(20));
                }
                if session.finished() {
                    let err = session.finish();
                    assert!(err.is_err());
                    assert!(layer(&d, id).is_none());
                    println!("GL resize fail-closed {err:?}");
                    drop(fixture);
                    continue;
                }
                assert_eq!(session.stats().output, Some(expected));
            }
            session.finish().unwrap();
            assert!(layer(&d, id).is_none());
            drop(fixture);
        }
    }

    #[cfg(feature = "large-output-experimental")]
    #[test]
    #[ignore = "one frame, private software KWin only (4K)"]
    fn virtual_uhd_transport() {
        use crate::scale::{Filter, ProcessingSize};
        let home = std::env::var("HOME").unwrap();
        assert!(home.starts_with("/tmp/frost-kwin."));
        assert_eq!(std::env::var("XDG_RUNTIME_DIR").unwrap(), home);
        assert_eq!(std::env::var("FROST_VIRTUAL_TEST").as_deref(), Ok("1"));
        assert_eq!(std::env::var("LIBGL_ALWAYS_SOFTWARE").as_deref(), Ok("1"));
        let d = Display::connect().unwrap();
        let size = Resolution {
            width: 3840,
            height: 2160,
        };
        assert_eq!(
            (
                d.c.setup().roots[d.screen].width_in_pixels,
                d.c.setup().roots[d.screen].height_in_pixels
            ),
            (size.width, size.height)
        );
        let id = create(&d, "Frost private UHD fixture");
        let fullscreen =
            d.c.intern_atom(false, b"_NET_WM_STATE_FULLSCREEN")
                .unwrap()
                .reply()
                .unwrap()
                .atom;
        let event = ClientMessageEvent::new(32, id, d.a._NET_WM_STATE, [1, fullscreen, 0, 1, 0]);
        d.c.send_event(
            false,
            d.root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            event,
        )
        .unwrap()
        .check()
        .unwrap();
        let started = Instant::now();
        while geometry(&d, id).2 != size.width || geometry(&d, id).3 != size.height {
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "fullscreen fixture did not resize"
            );
            thread::sleep(Duration::from_millis(25));
        }
        let gc = d.c.generate_id().unwrap();
        d.c.create_gc(gc, id, &CreateGCAux::new().foreground(0x1267a9))
            .unwrap()
            .check()
            .unwrap();
        d.c.poly_fill_rectangle(
            id,
            gc,
            &[Rectangle {
                x: 0,
                y: 0,
                width: size.width,
                height: size.height,
            }],
        )
        .unwrap()
        .check()
        .unwrap();
        d.c.change_gc(gc, &ChangeGCAux::new().foreground(0xd02541))
            .unwrap()
            .check()
            .unwrap();
        d.c.poly_fill_rectangle(
            id,
            gc,
            &[Rectangle {
                x: 1200,
                y: 600,
                width: 640,
                height: 400,
            }],
        )
        .unwrap()
        .check()
        .unwrap();
        thread::sleep(Duration::from_millis(50));
        let target = Target::focused(Display::connect().unwrap()).unwrap();
        let rect = target.rect(None).unwrap().unwrap();
        assert_eq!(rect.size, size);
        assert_eq!(target.monitor_extent(rect).unwrap(), size);
        target
            .d
            .c
            .composite_redirect_window(id, Redirect::AUTOMATIC)
            .unwrap()
            .check()
            .unwrap();
        assert!(target.events().unwrap());
        target.invalidated.set(false);
        let plan = Plan::window_processing(ProcessingSize::Percent(50), Filter::Bilinear);
        let mut view = Surface::new(&target, rect, plan, false, None, None, false)
            .unwrap()
            .unwrap();
        assert_eq!(view.scaler.plan.input, Resolution::FHD);
        let begun = Instant::now();
        let pixels = view.read().unwrap();
        let capture = begun.elapsed();
        assert_eq!(pixels.len(), Resolution::FHD.pixels() * 3);
        assert_eq!(&pixels[0..3], &[0x12, 0x67, 0xa9]);
        assert!(view.observe_source(true).unwrap());
        let shown = Instant::now();
        let displayed = view.show(&pixels, None).unwrap();
        assert!(
            displayed,
            "4K copy fail-open: invalidated={} tripped={} mapped={} rect={:?} elapsed={:?}",
            target.invalidated.get(),
            view.watch_tripped(),
            view.mapped,
            target.rect(Some(view.window)),
            shown.elapsed()
        );
        let copy = shown.elapsed();
        for (x, y, want) in [
            (100, 100, [0xa9, 0x67, 0x12]),
            (1500, 800, [0x41, 0x25, 0xd0]),
        ] {
            let got =
                d.c.get_image(ImageFormat::Z_PIXMAP, view.window, x, y, 1, 1, u32::MAX)
                    .unwrap()
                    .reply()
                    .unwrap()
                    .data;
            assert_eq!(got[..3], want);
        }
        println!(
            "4K selected -> FHD processing -> 4K copied: capture {:?}, scale/upload/copy {:?}",
            capture, copy
        );
        drop(view);
        assert!(layer(&d, id).is_none());
    }

    #[test]
    #[ignore = "solo KWin virtual privado"]
    fn virtual_advanced_scaling() {
        use crate::scale::Filter;
        let home = std::env::var("HOME").unwrap();
        assert!(home.starts_with("/tmp/frost-kwin."));
        assert_eq!(std::env::var("XDG_RUNTIME_DIR").unwrap(), home);
        assert_eq!(std::env::var("FROST_VIRTUAL_TEST").as_deref(), Ok("1"));
        let d = Display::connect().unwrap();
        let id = create(&d, "FrostTestAdvancedScale");
        let input = Resolution {
            width: 200,
            height: 100,
        };
        let size = Resolution {
            width: 400,
            height: 200,
        };
        // Draw a distinguishable 2x2 logical image in the center of the own client.
        let gc = d.c.generate_id().unwrap();
        d.c.create_gc(gc, id, &CreateGCAux::new().foreground(0xda7c11))
            .unwrap()
            .check()
            .unwrap();
        d.c.poly_fill_rectangle(
            id,
            gc,
            &[
                Rectangle {
                    x: 90,
                    y: 90,
                    width: 2,
                    height: 2,
                },
                Rectangle {
                    x: 92,
                    y: 92,
                    width: 2,
                    height: 2,
                },
            ],
        )
        .unwrap()
        .check()
        .unwrap();
        for (f, kernel) in [
            (Filter::Scale2x, frost_render::scaling::Filter::Scale2x),
            (Filter::Lanczos3, frost_render::scaling::Filter::Lanczos3),
        ] {
            let target = Target::focused(Display::connect().unwrap()).unwrap();
            let mut session = crate::Live::start(
                crate::live::Input::Window(Box::new(target)),
                false,
                false,
                Plan::new(input, f, 8),
            );
            let t = Instant::now();
            while session.stats().source == 0 {
                assert!(!session.finished(), "{:?}", session.stats());
                assert!(t.elapsed() < Duration::from_secs(2));
                thread::sleep(Duration::from_millis(5));
            }
            let stats = session.stats();
            assert_eq!(stats.effective_filter, Some(f));
            assert_eq!(stats.output, Some(size));
            let layer_id = layer(&d, id).unwrap();
            let read = |window| {
                d.c.get_image(
                    ImageFormat::Z_PIXMAP,
                    window,
                    0,
                    0,
                    size.width,
                    size.height,
                    u32::MAX,
                )
                .unwrap()
                .reply()
                .unwrap()
                .data
            };
            let rgb = read(id);
            let mut source = Vec::with_capacity(input.pixels() * 3);
            for y in 0..input.height as usize {
                for x in 0..input.width as usize {
                    let offset = (2 * y + 1) * size.width as usize * 4 + (2 * x + 1) * 4;
                    source.extend_from_slice(&[rgb[offset + 2], rgb[offset + 1], rgb[offset]]);
                }
            }
            let mut expected = vec![0; size.pixels() * 3];
            frost_render::scaling::Plan::new(
                (200, 100),
                (400, 200),
                kernel,
                frost_render::scaling::Layout::Stretch,
                0.,
            )
            .unwrap()
            .render(&source, &mut expected)
            .unwrap();
            assert!(read(layer_id)
                .chunks_exact(4)
                .zip(expected.chunks_exact(3))
                .all(|(a, b)| a[..3] == [b[2], b[1], b[0]]));
            session.finish().unwrap();
            assert!(layer(&d, id).is_none());
            assert_eq!(d.c.get_input_focus().unwrap().reply().unwrap().focus, id);
        }
        // Resize away from exact 2x and make sure no fake Scale2x gets silently applied.
        d.c.configure_window(id, &ConfigureWindowAux::new().width(402u32))
            .unwrap()
            .check()
            .unwrap();
        thread::sleep(Duration::from_millis(250));
        let target = Target::focused(Display::connect().unwrap()).unwrap();
        let mut session = crate::Live::start(
            crate::live::Input::Window(Box::new(target)),
            false,
            false,
            Plan::new(input, Filter::Scale2x, 8),
        );
        let t = Instant::now();
        while !session.finished() {
            assert!(t.elapsed() < Duration::from_secs(2));
            thread::sleep(Duration::from_millis(5));
        }
        assert!(session.finish().unwrap_err().contains("Scale2x"));
        assert!(layer(&d, id).is_none());
        d.c.destroy_window(id).unwrap().check().unwrap();
    }

    #[test]
    fn startup_visibility_waits_only_for_transient_reasons() {
        for reason in [NotVisible::ActiveClient, NotVisible::InputFocus,
            NotVisible::Hidden, NotVisible::Covered] {
            assert!(reason.may_wait());
        }
        for reason in [NotVisible::TooSmall(Resolution { width: 100, height: 50 }),
            NotVisible::NonRectangular, NotVisible::OtherScreen, NotVisible::UnmanagedFrame] {
            assert!(!reason.may_wait());
        }
    }

    #[test]
    fn client_geometry_errors_are_actual_and_distinct() {
        let hd = Resolution { width: 1920, height: 1080 };
        assert!(validate_client_geometry(8, 8, 0, 24, hd).is_ok());
        assert!(validate_client_geometry(8, 8, 0, 24, Resolution { width: 160, height: 90 }).is_ok());
        for (width, height) in [(159, 90), (160, 89)] {
            let size = Resolution { width, height };
            let error = validate_client_geometry(8, 8, 0, 24, size).unwrap_err().to_string();
            assert!(error.contains(&size.to_string()) && error.contains("160 × 90"));
        }
        let tiny = Resolution { width: 100, height: 50 };
        let reason = validate_client_geometry(8, 8, 0, 24, tiny).unwrap_err().to_string();
        assert!(reason.contains("100 × 50") && reason.contains("160 × 90"));
        let wrong = validate_client_geometry(8, 8, 1, 24, hd).unwrap_err().to_string();
        assert!(wrong.contains("Formato") && !wrong.contains("mínimo"));
        for cause in [NotVisible::ActiveClient, NotVisible::InputFocus, NotVisible::Hidden,
            NotVisible::NonRectangular, NotVisible::OtherScreen,
            NotVisible::UnmanagedFrame, NotVisible::Covered]
        {
            assert!(!cause.detail().contains("mínimo"));
        }
    }

    #[test]
    fn auto_snapshot_rejects_late_roundtrip() {
        let end = Instant::now();
        assert!(check_snapshot_time(Some(end), end).is_ok());
        assert!(check_snapshot_time(Some(end), end + Duration::from_millis(50)).is_ok());
        assert!(check_snapshot_time(Some(end), end + Duration::from_millis(51)).is_err());
        assert!(check_snapshot_time(None, end + Duration::from_secs(1)).is_ok());
    }

    #[test]
    #[ignore = "solo KWin virtual privado"]
    fn virtual_window_selection() {
        let home = std::env::var("HOME").unwrap();
        assert!(home.starts_with("/tmp/frost-kwin."));
        assert_eq!(std::env::var("XDG_RUNTIME_DIR").unwrap(), home);
        assert_eq!(std::env::var("FROST_VIRTUAL_TEST").as_deref(), Ok("1"));
        let d = Display::connect().unwrap();
        let a = create(&d, "FrostTestExplicitWindowA");
        d.c.change_property8(PropMode::REPLACE, a, AtomEnum::WM_CLASS, AtomEnum::STRING,
            b"fixture\0FrostExactA\0").unwrap().check().unwrap();
        let b = create(&d, "FrostTestExplicitWindowB");
        d.c.change_property32(PropMode::REPLACE, b, d.a._NET_WM_WINDOW_TYPE,
            AtomEnum::ATOM, &[d.a._NET_WM_WINDOW_TYPE_NORMAL]).unwrap().check().unwrap();
        // A genuine NORMAL client may request omission from the pager.
        // Request the WM state through EWMH, rather than forging the
        // WM-owned property, and wait for the real acknowledgement.
        let skip_pager = ClientMessageEvent::new(32, b, d.a._NET_WM_STATE,
            [1, d.a._NET_WM_STATE_SKIP_PAGER, 0, 1, 0]);
        d.c.send_event(false, d.root, EventMask::SUBSTRUCTURE_NOTIFY | EventMask::SUBSTRUCTURE_REDIRECT,
            skip_pager).unwrap().check().unwrap();
        let start = Instant::now();
        loop {
            let state = d.c.get_property(false, b, d.a._NET_WM_STATE, AtomEnum::ATOM, 0, 128)
                .unwrap().reply().unwrap();
            if state.value32().is_some_and(|mut values|
                values.any(|v| v == d.a._NET_WM_STATE_SKIP_PAGER)) { break; }
            assert!(start.elapsed() < Duration::from_secs(2), "private WM did not acknowledge B skip-pager");
            thread::sleep(Duration::from_millis(10));
        }
        let kind = d.c.get_property(false, b, d.a._NET_WM_WINDOW_TYPE, AtomEnum::ATOM, 0, 32)
            .unwrap().reply().unwrap();
        assert_eq!(kind.value32().and_then(|mut values| values.next()),
            Some(d.a._NET_WM_WINDOW_TYPE_NORMAL));
        assert_eq!(d.c.get_input_focus().unwrap().reply().unwrap().focus, b);
        // Minimize the first client through the private WM, rather than
        // forcibly unmapping a managed window and causing withdrawal.
        let change_state = d.c.intern_atom(false, b"WM_CHANGE_STATE").unwrap().reply().unwrap().atom;
        let hidden = d.c.intern_atom(false, b"_NET_WM_STATE_HIDDEN").unwrap().reply().unwrap().atom;
        let iconify = ClientMessageEvent::new(32, a, change_state, [3,0,0,0,0]);
        d.c.send_event(false, d.root, EventMask::SUBSTRUCTURE_NOTIFY | EventMask::SUBSTRUCTURE_REDIRECT, iconify)
            .unwrap().check().unwrap();
        let start = Instant::now();
        loop {
            let state = d.c.get_property(false, a, d.a._NET_WM_STATE, AtomEnum::ATOM, 0, 128)
                .unwrap().reply().unwrap();
            if state.value32().is_some_and(|mut values| values.any(|v| v == hidden)) { break; }
            assert!(start.elapsed() < Duration::from_secs(2), "private WM did not minimize A");
            thread::sleep(Duration::from_millis(10));
        }
        let pick = |entries: Vec<WindowEntry>, title: &str| entries.into_iter()
            .find(|e| e.label.starts_with(title)).expect("client in inventory");
        let listed = list_windows().unwrap();
        let entry = pick(listed.clone(), "FrostTestExplicitWindowA");
        let skip_pager_entry = pick(listed, "FrostTestExplicitWindowB");
        assert!(Target::selected(Display::connect().unwrap(), skip_pager_entry.identity).is_ok());
        let refreshed = pick(list_windows().unwrap(), "FrostTestExplicitWindowA");
        assert_ne!(entry.identity, refreshed.identity, "a different scan has a different lifetime");
        let token = entry.identity.clone();
        let old = token.clone();
        let automatic = Deadline::new(Instant::now() + Duration::from_millis(300));
        let explicit = Deadline::new_with_selected(Instant::now() + Duration::from_millis(300), Some(token));
        let poll = |deadline: &Deadline| {
            let begin = Instant::now();
            loop {
                if let Some(result) = deadline.poll() { return result.unwrap(); }
                assert!(begin.elapsed() < Duration::from_secs(3));
                thread::sleep(Duration::from_millis(10));
            }
        };
        let focused = poll(&automatic);
        assert_eq!(focused.id, b);
        let target = poll(&explicit);
        assert_eq!(target.id, a);
        assert!(target.rect(None).unwrap().is_none());
        assert_eq!(target.identity(), Some((None, Some("FrostExactA".into()))));
        assert!(layer(&d, a).is_none() && layer(&d, b).is_none());
        // Exactly the chosen old client may acquire focus, even if its title
        // changed. A title never serves as identity evidence.
        d.c.change_property8(PropMode::REPLACE, a, AtomEnum::WM_NAME, AtomEnum::STRING,
            b"New title, same client").unwrap().check().unwrap();
        // Restore only the selected A in this private virtual session.
        let activate = ClientMessageEvent::new(32, a, d.a._NET_ACTIVE_WINDOW, [2,0,0,0,0]);
        d.c.send_event(false, d.root, EventMask::SUBSTRUCTURE_NOTIFY | EventMask::SUBSTRUCTURE_REDIRECT, activate)
            .unwrap().check().unwrap();
        let start = Instant::now();
        while target.rect(None).unwrap().is_none() {
            assert!(start.elapsed() < Duration::from_secs(3), "chosen client never focused");
            thread::sleep(Duration::from_millis(10));
        }
        let rect = target.rect(None).unwrap().unwrap();
        assert_eq!(rect.size, Resolution { width: 400, height: 200 });
        assert!(Target::selected(Display::connect().unwrap(), old.clone()).is_ok());
        // Same live Target is retained across an Alt+Tab to B and back to A.
        for (next, should_show) in [(b, false), (a, true)] {
            let activate = ClientMessageEvent::new(32, next, d.a._NET_ACTIVE_WINDOW, [2,0,0,0,0]);
            d.c.send_event(false, d.root, EventMask::SUBSTRUCTURE_NOTIFY | EventMask::SUBSTRUCTURE_REDIRECT,
                activate).unwrap().check().unwrap();
            let start = Instant::now();
            loop {
                assert!(target.events().unwrap());
                if target.rect(None).unwrap().is_some() == should_show { break; }
                assert!(start.elapsed() < Duration::from_secs(3), "focus transition incomplete");
                thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(target.id, a);
            assert_eq!(target.selection.as_ref(), Some(&old));
            assert!(layer(&d, b).is_none());
        }
        // An unfocused popup overlaps the accurately sized client. Its
        // startup rejection must be occlusion, never a false size minimum.
        let popup = d.c.generate_id().unwrap();
        d.c.create_window(24, popup, d.root, rect.x + 10, rect.y + 10, 50, 50, 0,
            WindowClass::INPUT_OUTPUT, d.c.setup().roots[d.screen].root_visual,
            &CreateWindowAux::new().override_redirect(1)).unwrap().check().unwrap();
        d.c.map_window(popup).unwrap().check().unwrap();
        let start = Instant::now();
        loop {
            if target.checked_rect(None).unwrap() == Err(NotVisible::Covered) { break; }
            assert!(start.elapsed() < Duration::from_secs(2), "private popup never covered target");
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(d.c.get_input_focus().unwrap().reply().unwrap().focus, a);
        assert!(!NotVisible::Covered.detail().contains("mínimo"));
        d.c.destroy_window(popup).unwrap().check().unwrap();
        let auto_armed = AutoSnapshot::arm(Display::connect().unwrap()).unwrap();
        assert!(auto_armed.watched.contains(&a));
        // Destroy old candidate then reuse the exact XID from its owning
        // connection (legal after DestroyWindow), with identical advisory
        // class and title. The original observation must reject it.
        d.c.destroy_window(a).unwrap().check().unwrap();
        d.c.create_window(24, a, d.root, 50, 50, 400, 200, 0, WindowClass::INPUT_OUTPUT,
            d.c.setup().roots[d.screen].root_visual, &CreateWindowAux::new()
                .background_pixel(0x123456)).unwrap().check().unwrap();
        d.c.change_property8(PropMode::REPLACE, a, AtomEnum::WM_NAME,
            AtomEnum::STRING, b"FrostTestExplicitWindowA").unwrap().check().unwrap();
        d.c.change_property8(PropMode::REPLACE, a, AtomEnum::WM_CLASS,
            AtomEnum::STRING, b"fixture\0FrostExactA\0").unwrap().check().unwrap();
        d.c.map_window(a).unwrap().check().unwrap();
        thread::sleep(Duration::from_millis(250));
        let stale = match Target::selected(Display::connect().unwrap(), old) {
            Ok(_) => panic!("a reused XID inherited a destroyed identity"),
            Err(reason) => reason.to_string(),
        };
        assert!(stale.contains("cerró") || stale.contains("identidad"), "{stale}");
        // The replacement is genuinely active, with the same XID. Even in
        // auto mode the prearmed connection must remember destruction.
        let activate = ClientMessageEvent::new(32, a, d.a._NET_ACTIVE_WINDOW, [2,0,0,0,0]);
        d.c.send_event(false, d.root, EventMask::SUBSTRUCTURE_NOTIFY | EventMask::SUBSTRUCTURE_REDIRECT,
            activate).unwrap().check().unwrap();
        let start = Instant::now();
        while d.windows(d.a._NET_ACTIVE_WINDOW).unwrap() != [a] {
            assert!(start.elapsed() < Duration::from_secs(3), "private replacement never active");
            thread::sleep(Duration::from_millis(10));
        }
        let auto_stale = match auto_armed.finish(None) {
            Ok(_) => panic!("automatic snapshot inherited a destroyed identity"),
            Err(reason) => reason.to_string(),
        };
        assert!(auto_stale.contains("cerró"), "{auto_stale}");
        assert!(layer(&d, a).is_none());
        let fresh = pick(list_windows().unwrap(), "FrostTestExplicitWindowA");
        assert!(Target::selected(Display::connect().unwrap(), fresh.identity).is_ok());
        d.c.destroy_window(a).unwrap().check().unwrap();
        d.c.destroy_window(b).unwrap().check().unwrap();
    }

    #[test]
    #[ignore = "solo KWin virtual privado"]
    fn virtual_identity() {
        let home = std::env::var("HOME").unwrap();
        assert!(home.starts_with("/tmp/frost-kwin."));
        assert_eq!(std::env::var("XDG_RUNTIME_DIR").unwrap(), home);
        assert_eq!(std::env::var("FROST_VIRTUAL_TEST").as_deref(), Ok("1"));
        let d = Display::connect().unwrap();
        let id = create(&d, "FrostTestIdentity");
        d.c.change_property8(
            PropMode::REPLACE,
            id,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            b"test-bin\0FrostExactClass\0",
        )
        .unwrap()
        .check()
        .unwrap();
        let target = Target::focused(Display::connect().unwrap()).unwrap();
        assert_eq!(
            target.identity(),
            Some((None, Some("FrostExactClass".into())))
        );
        let other = create(&d, "FrostTestIdentityOther");
        assert!(target.identity().is_none());
        assert!(layer(&d, id).is_none() && layer(&d, other).is_none());
        d.c.destroy_window(other).unwrap().check().unwrap();
        d.c.destroy_window(id).unwrap().check().unwrap();
    }

    #[test]
    #[ignore = "solo KWin virtual privado"]
    fn virtual_overlay() {
        assert_eq!(std::env::var("FROST_VIRTUAL_TEST").as_deref(), Ok("1"));
        assert_eq!(
            std::env::var("XDG_RUNTIME_DIR").unwrap(),
            std::env::var("HOME").unwrap()
        );
        assert!(std::env::var("HOME")
            .unwrap()
            .starts_with("/tmp/frost-kwin."));
        let d = Display::connect().unwrap();
        let a = create(&d, "FrostTestA");
        assert_eq!(d.c.get_input_focus().unwrap().reply().unwrap().focus, a);
        let mut app = App::new();
        app.update(Message::Start);
        app.update(Message::Cancel);
        app.update(Message::Tick(Instant::now() + frost_ui::DELAY));
        assert!(app.focus.is_none() && app.live.is_none() && layer(&d, a).is_none());
        app.update(Message::Hud(true));
        app.update(Message::Start);
        thread::sleep(Duration::from_secs(3));
        app.update(Message::Tick(Instant::now()));
        assert!(app.live.is_none() && layer(&d, a).is_none());
        let id = create(&d, "FrostTestOwn");
        assert_eq!(d.c.get_input_focus().unwrap().reply().unwrap().focus, id);
        assert!(layer(&d, id).is_none());
        // Deliberately stall GUI ticks past the deadline and focus C.
        // Sampling at the next GUI refresh would choose C instead of B.
        let end = app.countdown.unwrap().0 + frost_ui::DELAY;
        thread::sleep((end + Duration::from_millis(200)).saturating_duration_since(Instant::now()));
        let late = create(&d, "FrostTestLate");
        assert_eq!(d.c.get_input_focus().unwrap().reply().unwrap().focus, late);
        wait(&mut app, |a| a.live.is_some());
        thread::sleep(Duration::from_millis(100));
        assert!(layer(&d, late).is_none() && layer(&d, id).is_none() && layer(&d, a).is_none());
        d.c.destroy_window(late).unwrap().check().unwrap();
        wait(&mut app, |a| a.stats.source > 0);
        assert!(layer(&d, a).is_none());
        println!("A {a} at Start, B {id} at 5s, only B mapped");
        d.c.destroy_window(a).unwrap().check().unwrap();
        let overlay = layer(&d, id).unwrap();
        let (x, y, w, h) = geometry(&d, id);
        assert_eq!(geometry(&d, overlay), (x, y, w, h));
        assert!(!d.windows(d.a._NET_CLIENT_LIST).unwrap().contains(&overlay));
        assert!(
            d.c.get_window_attributes(overlay)
                .unwrap()
                .reply()
                .unwrap()
                .override_redirect
        );
        assert_eq!(d.c.get_input_focus().unwrap().reply().unwrap().focus, id);
        assert!(d
            .c
            .shape_get_rectangles(overlay, SK::INPUT)
            .unwrap()
            .reply()
            .unwrap()
            .rectangles
            .is_empty());
        let pixel = |drawable, x, y| {
            d.c.get_image(ImageFormat::Z_PIXMAP, drawable, x, y, 1, 1, u32::MAX)
                .unwrap()
                .reply()
                .unwrap()
                .data[..3]
                .to_vec()
        };
        // Sample the flat top padding, away from rounded corners and text.
        // The default HUD blends BGR [28, 19, 13] at 82% over the source.
        assert_eq!(pixel(overlay, 24, 12), [38, 25, 14]);
        assert_eq!(pixel(id, 24, 12), [0x56, 0x34, 0x12]);
        thread::sleep(Duration::from_millis(120));
        app.update(Message::Tick(Instant::now()));
        assert_eq!(app.stats.source, 1, "HUD leaked into source");
        let gc = d.c.generate_id().unwrap();
        d.c.create_gc(gc, id, &CreateGCAux::new().foreground(0x203040))
            .unwrap()
            .check()
            .unwrap();
        for x in [20, 22, 24] {
            d.c.poly_fill_rectangle(
                id,
                gc,
                &[Rectangle {
                    x,
                    y: 150,
                    width: 40,
                    height: 30,
                }],
            )
            .unwrap()
            .check()
            .unwrap();
            thread::sleep(Duration::from_millis(90));
        }
        wait(&mut app, |a| a.stats.generated > 0);
        println!(
            "overlay {overlay} geometry {:?}, HUD isolated, {:?}",
            geometry(&d, overlay),
            app.stats
        );
        let pointer = d.c.query_pointer(d.root).unwrap().reply().unwrap();
        println!(
            "pointer {} {} child {}",
            pointer.root_x, pointer.root_y, pointer.child
        );
        assert_eq!(pointer.child, id);
        let button = ButtonPressEvent {
            response_type: BUTTON_PRESS_EVENT,
            detail: 1,
            sequence: 0,
            time: 0,
            root: d.root,
            event: id,
            child: 0,
            root_x: pointer.root_x,
            root_y: pointer.root_y,
            event_x: 100,
            event_y: 100,
            state: 0u16.into(),
            same_screen: true,
        };
        d.c.send_event(true, 0u32, EventMask::BUTTON_PRESS, button)
            .unwrap()
            .check()
            .unwrap();
        let mut routed = false;
        while let Some(event) = d.c.poll_for_event().unwrap() {
            if let Event::ButtonPress(_) = event {
                routed = true
            }
        }
        println!("PointerWindow delivery {routed}");
        assert!(routed);
        assert_eq!(d.c.get_input_focus().unwrap().reply().unwrap().focus, id);
        d.c.configure_window(
            id,
            &ConfigureWindowAux::new()
                .x(120)
                .y(180)
                .width(460)
                .height(240),
        )
        .unwrap()
        .check()
        .unwrap();
        thread::sleep(Duration::from_millis(300));
        let moved = geometry(&d, id);
        assert_ne!(moved.0, x);
        assert_eq!((moved.2, moved.3), (460, 240));
        assert_eq!(geometry(&d, layer(&d, id).unwrap()), moved);
        println!("click-through OK; moved and resized {:?}", moved);
        let popup = d.c.generate_id().unwrap();
        d.c.create_window(
            24,
            popup,
            d.root,
            moved.0 + 10,
            moved.1 + 10,
            50,
            50,
            0,
            WindowClass::INPUT_OUTPUT,
            d.c.setup().roots[d.screen].root_visual,
            &CreateWindowAux::new().override_redirect(1),
        )
        .unwrap()
        .check()
        .unwrap();
        d.c.map_window(popup).unwrap().check().unwrap();
        wait(&mut app, |_| layer(&d, id).is_none());
        assert_eq!(d.c.get_input_focus().unwrap().reply().unwrap().focus, id);
        d.c.destroy_window(popup).unwrap().check().unwrap();
        wait(&mut app, |_| layer(&d, id).is_some());
        println!("unfocused popup hide/restore OK");
        let other = create(&d, "FrostTestFocus");
        wait(&mut app, |_| layer(&d, id).is_none());
        assert_eq!(d.c.get_input_focus().unwrap().reply().unwrap().focus, other);
        assert!(layer(&d, other).is_none());
        d.c.destroy_window(other).unwrap().check().unwrap();
        wait(&mut app, |_| layer(&d, id).is_some());
        app.update(Message::Stop);
        wait(&mut app, |a| a.live.is_none() && layer(&d, id).is_none());
        assert_eq!(geometry(&d, id), moved);
        app.update(Message::Start);
        finish_countdown(&mut app);
        d.c.destroy_window(id).unwrap().check().unwrap();
        wait(&mut app, |a| a.live.is_none() && layer(&d, id).is_none());
        let own = create(&d, "Frost · Interpolación de ventana");
        assert!(Target::focused(Display::connect().unwrap()).is_err());
        assert!(layer(&d, own).is_none());
        d.c.destroy_window(own).unwrap().check().unwrap();
        let tiny = create(&d, "FrostTestTiny");
        d.c.configure_window(tiny, &ConfigureWindowAux::new().width(100).height(50))
            .unwrap()
            .check()
            .unwrap();
        thread::sleep(Duration::from_millis(150));
        assert!(Target::focused(Display::connect().unwrap()).is_err());
        assert!(layer(&d, tiny).is_none());
        println!("focus hide/restore, stop, restart and close OK");
    }

    static COPIES: Mutex<Option<Vec<Instant>>> = Mutex::new(None);
    pub(super) fn record_copy() -> bool {
        let mut guard = COPIES.lock().unwrap();
        if let Some(times) = guard.as_mut() {
            times.push(Instant::now());
            return times.len() <= 5;
        }
        true
    }

    #[test]
    fn exact_window_class_hint() {
        assert_eq!(
            exact_class(b"game-bin\0GameClass\0").as_deref(),
            Some("GameClass")
        );
        for malformed in [
            b"game-bin\0GameClass".as_slice(),
            b"game-bin\0GameClass\0extra\0",
            b"\0GameClass\0",
            b"game\0\x0aGameClass\0",
            b"game\0\xff\0",
        ] {
            assert!(exact_class(malformed).is_none());
        }
    }
    #[test]
    fn duplicate_readback_skips_rgb_conversion_and_preserves_scratch() {
        let res = Resolution {
            width: 2,
            height: 2,
        };
        let raw = [
            10, 20, 30, 1, 40, 50, 60, 2, 70, 80, 90, 3, 100, 110, 120, 4,
        ];
        let previous = [30, 20, 10, 60, 50, 40, 90, 80, 70, 120, 110, 100];
        let mut scratch = vec![5; 12];
        let ptr = scratch.as_ptr();
        assert!(!decode_rgb_if_changed(
            &raw,
            res,
            res,
            &[0, 4],
            Some(&previous),
            &mut scratch
        ).unwrap());
        assert_eq!(scratch, [5; 12]);
        assert_eq!(scratch.as_ptr(), ptr);
        let mut another = raw;
        another[15] = 99; // X11 padding is not image content
        assert!(!decode_rgb_if_changed(
            &another,
            res,
            res,
            &[0, 4],
            Some(&previous),
            &mut scratch
        ).unwrap());
        another[2] = 31;
        assert!(decode_rgb_if_changed(
            &another,
            res,
            res,
            &[0, 4],
            Some(&previous),
            &mut scratch
        ).unwrap());
        assert_eq!(scratch[0], 31);
        assert_eq!(scratch.as_ptr(), ptr);
        let small = Resolution {
            width: 1,
            height: 1,
        };
        assert!(!decode_rgb_if_changed(
            &raw,
            res,
            small,
            &[4],
            Some(&[120, 110, 100]),
            &mut scratch
        ).unwrap());
    }
    #[test]
    fn budget_bridge_keeps_baseline_unknown_until_real_copy_evidence() {
        let mut options = GenerationOptions::new(GenerationMode::X2, 120);
        options.policy = GenerationPolicy::MaximizeCopies;
        let mut bridge = BudgetBridge::new(Some(options), true).unwrap();
        assert!(bridge.baseline.is_none() && bridge.processed.is_none() && bridge.collecting());
        let p = Pacer::default();
        let req = bridge.request(&p, Instant::now(), 2);
        assert!(req.inputs.estimated.is_none() && req.inputs.source_period.is_none());
        options.baseline_copies_per_second = Some(50.);
        assert!(BudgetBridge::new(Some(options), true).unwrap().collecting());
        assert!(BudgetBridge::new(Some(options), false).unwrap().collecting());
        let sample = |fps: f64, generated: u64| {
            use frost_frame_stats::rolling::{Latency, Percentiles, Rate, Snapshot};
            let real = (fps as u64).saturating_sub(generated);
            let rate = |n: u64| Rate {
                count: n as usize,
                per_second: Some(n as f64),
                complete: true,
            };
            Snapshot {
                span: Duration::from_secs(1),
                source: rate(real),
                generated: rate(generated),
                real_submitted: rate(real),
                generated_submitted: rate(generated),
                submitted: rate(fps as u64),
                capture_to_submit: Latency {
                    missing: 0,
                    samples: Percentiles {
                        samples: fps as usize,
                        p50: Some(Duration::from_millis(2)),
                        p95: Some(Duration::from_millis(2)),
                        p99: Some(Duration::from_millis(2)),
                    },
                },
                ..Default::default()
            }
        };
        let secs = |n: u64| Duration::from_millis(n);
        let mut tracker = Tracker::default();
        let mut stats = Stats::default();
        // 50 observed captures but only 48 successful original copies/s.
        // Include the boundary at 2000 ms. It belongs to the next window.
        for i in 0..=100 {
            let at = secs(i * 20);
            assert!(tracker.capture(at));
            if i % 50 < 48 {
                assert!(tracker.copy_original(at, at));
            }
            if i == 50 || i == 75 {
                assert!(!bridge.sample(at, &mut tracker, &mut stats).unwrap());
                assert!(bridge.collecting());
                assert!(!bridge.sample(at, &mut tracker, &mut stats).unwrap());
            }
        }
        assert!(bridge.sample(secs(2000), &mut tracker, &mut stats).unwrap());
        assert!(stats.rolling.is_none());
        assert!(!bridge.collecting());
        assert_eq!(bridge.baseline.unwrap().fps, 48.);
        assert_eq!(bridge.baseline.unwrap().metric, DeliveryMetric::SuccessfulCopies);
        assert!(bridge.defer_direct());
        assert!(!bridge.defer_direct());
        // Baseline-only sample cannot suppress the initial active trial.
        assert!(!bridge.observe(secs(2000), Some(sample(50., 0))));
        assert!(bridge.processed.is_none());
        bridge.report(
            secs(2000),
            frost_vulkan_demo::live_budget::LiveBudgetReport {
                dispatched: true,
                ..Default::default()
            },
        );
        assert!(!bridge.observe(secs(2500), Some(sample(60., 10))));
        assert!(bridge.processed.is_none());
        assert!(!bridge.observe(secs(3000), Some(sample(80., 40))));
        let actual = bridge.processed.unwrap();
        assert_eq!(actual.fps, 80.);
        assert_eq!(actual.latency_p95, Some(secs(2)));
        assert_eq!(actual.metric, DeliveryMetric::SuccessfulCopies);
        bridge.observe(secs(3500), Some(sample(60., 20)));
        assert_eq!(bridge.processed.unwrap().serial, actual.serial);
        bridge.report(
            secs(3600),
            frost_vulkan_demo::live_budget::LiveBudgetReport {
                reason: Some(gpu::SkipReason::NoNetGain),
                ..Default::default()
            },
        );
        assert!(bridge.processed.is_none());
        bridge.observe(secs(4000), Some(sample(50., 0)));
        assert!(bridge.processed.is_none());
    }
    #[cfg(feature = "async-x2-experimental")]
    #[test]
    fn matched_async_reference_preserves_pending_original_captures() {
        let ms = Duration::from_millis;
        let mut options = GenerationOptions::new(GenerationMode::X2, 60);
        options.policy = GenerationPolicy::MaximizeCopies;
        let mut bridge = BudgetBridge::matched_async(options).unwrap();
        let mut tracker = Tracker::default();
        let mut stats = Stats::default();
        let mut ready = false;
        for t in (0..=2000).step_by(10) {
            if t % 20 == 0 {
                assert!(tracker.capture(ms(t)));
            }
            if t >= 50 && (t - 50) % 20 == 0 {
                // Capture and successful original copy are separate times.
                assert!(tracker.copy_original(ms(t), ms(t - 50)));
            }
            if t % 500 == 0 {
                ready |= bridge.sample(ms(t), &mut tracker, &mut stats).unwrap();
            }
        }
        assert!(ready);
        assert_eq!(bridge.baseline.unwrap().latency_p95, Some(ms(50)));
        // A pending real capture from BEFORE the baseline/FG transition is
        // still a valid real copy, not silently discarded from rolling stats.
        assert!(tracker.copy_original(ms(2010), ms(1960)));
    }

    #[cfg(feature = "async-x2-experimental")]
    #[test]
    fn strict_async_evidence_never_hides_original_latency_or_stale_gain() {
        use frost_frame_stats::rolling::{Drops, Latency, Percentiles, Rate, Snapshot};
        let ms = Duration::from_millis;
        let mut options = GenerationOptions::new(GenerationMode::X2, 60);
        options.policy = GenerationPolicy::MaximizeCopies;
        let mut bridge = BudgetBridge::matched_async(options).unwrap();
        bridge.baseline = Some(DeliveryRate {
            serial: 1, fps: 50., window: ms(1000),
            metric: DeliveryMetric::SuccessfulCopies, latency_p95: Some(ms(50)),
        });
        bridge.report(ms(0), frost_vulkan_demo::live_budget::LiveBudgetReport {
            dispatched: true, ..Default::default()
        });
        let rate = |n: usize| Rate { count: n, per_second: Some(n as f64), complete: true };
        let latency = |value| Latency {
            missing: 0,
            samples: Percentiles { samples: 40, p95: Some(ms(value)), ..Default::default() },
        };
        let mut snapshot = Snapshot {
            span: ms(1000), source: rate(40), real_submitted: rate(40),
            generated_submitted: rate(40), submitted: rate(80),
            real_capture_to_submit: latency(60), capture_to_submit: latency(50),
            drops: Drops { complete: true, ..Default::default() },
            ..Default::default()
        };
        bridge.observe(ms(1000), Some(snapshot));
        assert_eq!(bridge.processed.unwrap().latency_p95, Some(ms(60)));
        assert_eq!(bridge.processed_original_latency, Some(ms(60)));
        // A faster source alone must not qualify: 30 baseline to 50+1
        // is not a 20% generation-attributable gain.
        bridge.baseline.as_mut().unwrap().fps = 30.;
        snapshot.real_submitted = rate(50);
        snapshot.source = rate(50);
        snapshot.generated_submitted = rate(1);
        snapshot.submitted = rate(51);
        bridge.observe(ms(2000), Some(snapshot));
        assert!(bridge.processed.is_none());
        // 50 baseline to 40+40 is still a genuine net gain.
        bridge.baseline.as_mut().unwrap().fps = 50.;
        snapshot.real_submitted = rate(40);
        snapshot.source = rate(40);
        snapshot.generated_submitted = rate(40);
        snapshot.submitted = rate(80);
        bridge.observe(ms(3000), Some(snapshot));
        assert_eq!(bridge.processed.unwrap().fps, 80.);
        // A strong native FPS alone is not evidence that FG improved output.
        snapshot.generated_submitted = rate(0);
        snapshot.real_submitted = rate(80);
        snapshot.source = rate(80);
        bridge.observe(ms(4000), Some(snapshot));
        assert!(bridge.processed.is_none());
        assert!(bridge.processed_original_latency.is_none());
    }

    #[test]
    fn cadence_batches_and_expires() {
        let size = Resolution {
            width: 2,
            height: 2,
        };
        let options = GenerationOptions::new(GenerationMode::X4, 120);
        let mut c = Cadenced::new(options, size).unwrap();
        let mut stats = Stats::default();
        let a = vec![0; 12];
        let b = vec![100; 12];
        c.ingest(
            Duration::ZERO,
            a,
            |_, _, _, _| panic!("no pair"),
            &mut stats,
            None,
            || Duration::ZERO,
        )
        .unwrap();
        c.ingest(
            Duration::from_millis(40),
            b,
            |_, _, f, _| {
                assert_eq!(f, &[(1, 4), (1, 2), (3, 4)]);
                Ok((
                    f.iter()
                        .map(|(n, d)| Outcome::Generated(vec![(100 * n / d) as u8; 12]))
                        .collect(),
                    1.,
                ))
            },
            &mut stats,
            None,
            || Duration::from_millis(40),
        )
        .unwrap();
        for (now, kind, v) in [
            (50, Kind::Real, 0),
            (60, Kind::Generated, 25),
            (70, Kind::Generated, 50),
            (80, Kind::Generated, 75),
            (90, Kind::Real, 100),
        ] {
            let (got, _, rgb, _) = c.next(Duration::from_millis(now), &mut stats).unwrap();
            assert_eq!(got, kind);
            assert_eq!(rgb[0], v);
            assert!(c.next(Duration::from_millis(now), &mut stats).is_none());
        }
        assert_eq!(
            (stats.captured, stats.generated_ready, c.dropped()),
            (2, 3, 0)
        );
        assert!(stats.physical_presented.is_none());
    }

    #[test]
    fn cadence_memory_admission_never_evicts_pending_originals_to_fit() {
        let options = GenerationOptions::new(GenerationMode::X2, 60);
        let size = Resolution { width: 2, height: 2 };
        let queue = memory::QueueBudget::select(12, 1, Some(120)).unwrap();
        assert_eq!(queue.queue_images, 3);
        let mut c = Cadenced::new_with_budget(options, size, queue).unwrap();
        let mut stats = Stats::default();
        c.planner.set_enabled(false);
        for (now, value) in [(0,1),(40,2),(80,3)] {
            c.plan_ingest(Duration::from_millis(now), vec![value;12], &mut stats, None);
        }
        assert_eq!(c.frames.len(), 3);
        assert_eq!(c.frames.front().unwrap().1[0], 1);
        assert_eq!(c.frames.back().unwrap().1[0], 3);
        let failure = c.ingest(Duration::from_millis(120), vec![4;12],
            |_,_,_,_| panic!("No allocation/renderer after original queue is full"),
            &mut stats, None, || Duration::from_millis(120)).unwrap_err();
        assert!(failure.downcast_ref::<FgFallback>().is_some());
        assert!(c.memory_pressure());
        assert_eq!(c.frames.len(), 3);
        assert_eq!(c.frames.front().unwrap().1[0], 1);
        assert_eq!(c.frames.back().unwrap().1[0], 3);
        assert_eq!(stats.captured, 3);
    }

    #[test]
    fn cadence_memory_discards_generated_before_pending_originals() {
        let options = GenerationOptions::new(GenerationMode::X2, 60);
        let size = Resolution { width: 2, height: 2 };
        let queue = memory::QueueBudget::select(12, 1, Some(120)).unwrap();
        let mut c = Cadenced::new_with_budget(options, size, queue).unwrap();
        let mut stats = Stats::default();
        let ms = Duration::from_millis;
        c.plan_ingest(ms(0), vec![1;12], &mut stats, None);
        let pair = c.plan_ingest(ms(40), vec![2;12], &mut stats, None).unwrap();
        assert_eq!(pair.slots.len(), 1);
        assert!(c.accept_generated(pair.slots[0], Arc::from(vec![9;12]), ms(50), &mut stats, None));
        assert_eq!(c.frames.len(), 2);
        assert_eq!(c.intermediate.len(), 1);
        c.plan_ingest(ms(80), vec![3;12], &mut stats, None);
        assert_eq!(c.frames.len(), 3);
        assert!(c.intermediate.is_empty());
        assert_eq!(c.frames.front().unwrap().1[0], 1);
        assert_eq!(c.frames.back().unwrap().1[0], 3);
        assert!(!c.memory_pressure());
    }

    #[test]
    fn cadence_plan_and_commit_keep_exact_slot_identity() {
        let ms = Duration::from_millis;
        let mut cadence = Cadenced::new(
            GenerationOptions::new(GenerationMode::X2, 60),
            Resolution { width: 2, height: 2 },
        ).unwrap();
        let mut stats = Stats::default();
        assert!(cadence.plan_ingest(ms(0), vec![0;12], &mut stats, None).is_none());
        let pair = cadence.plan_ingest(ms(40), vec![100;12], &mut stats, None).unwrap();
        assert_eq!(pair.ratios, [(1,2)]);
        let slot = pair.slots[0];
        let mut wrong = slot;
        wrong.left = ms(1); // same deadline, different source pair
        let image: Arc<[u8]> = Arc::from(vec![50;12]);
        assert!(!cadence.accept_generated(wrong, image.clone(), ms(55), &mut stats, None));
        assert!(!cadence.accept_generated(slot, Arc::from([1]), ms(55), &mut stats, None));
        let a = cadence.next_frame(ms(50)).unwrap();
        assert_eq!((a.slot.kind, a.pixels[0]), (Kind::Real, 0));
        assert!(cadence.accept_generated(slot, image.clone(), ms(55), &mut stats, None));
        assert!(!cadence.accept_generated(slot, image.clone(), ms(56), &mut stats, None));
        assert_eq!(stats.generated_ready, 1);
        let mid = cadence.next_frame(ms(70)).unwrap();
        assert_eq!((mid.slot, mid.pixels[0]), (slot, 50));
        assert!(!cadence.accept_generated(slot, image, ms(71), &mut stats, None));
        let b = cadence.next_frame(ms(90)).unwrap();
        assert_eq!((b.slot.kind, b.pixels[0]), (Kind::Real, 100));
        assert_eq!(cadence.drop_counts(), (0, 0));
    }

    #[test]
    fn cadence_split_owner_keeps_originals_without_renderer_result() {
        let ms = Duration::from_millis;
        let mut cadence = Cadenced::new(
            GenerationOptions::new(GenerationMode::X2, 60),
            Resolution { width: 2, height: 2 },
        ).unwrap();
        let mut stats = Stats::default();
        assert!(cadence.plan_ingest(ms(0), vec![0;12], &mut stats, None).is_none());
        let pair = cadence.plan_ingest(ms(40), vec![100;12], &mut stats, None).unwrap();
        // Keep immutable pair references as a worker would; never render.
        let a = cadence.next_frame(ms(50)).unwrap();
        assert_eq!((a.slot.kind, a.pixels[0]), (Kind::Real, 0));
        assert!(cadence.next_frame(ms(70)).is_none());
        let b = cadence.next_frame(ms(90)).unwrap();
        assert_eq!((b.slot.kind, b.pixels[0]), (Kind::Real, 100));
        assert_eq!(cadence.drop_counts(), (0, 1));
        assert_eq!(pair.left[0], 0);
        assert_eq!(pair.right[0], 100);
        assert!(!cadence.accept_generated(pair.slots[0], Arc::from(vec![50;12]), ms(91), &mut stats, None));
        assert_eq!(stats.generated_ready, 0);
    }

    #[test]
    fn cadence_owner_keeps_originals_with_fake_transport_in_flight() {
        use super::{pair_gate::PairGate, pair_transport::{self, Poll}};
        use std::sync::mpsc;
        let ms = Duration::from_millis;
        let mut cadence = Cadenced::new(
            GenerationOptions::new(GenerationMode::X2, 60),
            Resolution { width: 2, height: 2 },
        ).unwrap();
        let mut stats = Stats::default();
        assert!(cadence.plan_ingest(ms(0), vec![0;12], &mut stats, None).is_none());
        let pair = cadence.plan_ingest(ms(40), vec![100;12], &mut stats, None).unwrap();
        let slot = pair.slots[0];
        let mut gate = PairGate::new(36);
        gate.start((2,2)).unwrap();
        let (mut owner, endpoint) = pair_transport::channel::<(), u32>();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let worker = thread::spawn(move || endpoint.serve_with_clock(
            |job, ()| {
                assert_eq!(job.sources(), (&[0;12][..], &[100;12][..]));
                entered_tx.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(3)).unwrap();
                (Some(vec![50;12]), 17)
            }, |_| ms(55),
        ));
        let job = gate.try_start(slot, ms(40), ms(65), pair.left, pair.right).unwrap();
        owner.try_submit(&mut gate, job, Instant::now(), ()).unwrap();
        entered_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(matches!(owner.try_poll(&mut gate, ms(50), |s| cadence.slot_pending(s)), Poll::Empty));
        let a = cadence.next_frame(ms(50)).unwrap();
        assert_eq!((a.slot.kind, a.pixels[0]), (Kind::Real, 0));
        assert!(cadence.next_frame(ms(70)).is_none());
        let b = cadence.next_frame(ms(90)).unwrap();
        assert_eq!((b.slot.kind, b.pixels[0]), (Kind::Real, 100));
        assert_eq!(cadence.drop_counts(), (0, 1));
        release_tx.send(()).unwrap();
        let limit = Instant::now() + Duration::from_secs(3);
        loop {
            match owner.try_poll(&mut gate, ms(90), |s| cadence.slot_pending(s)) {
                Poll::Empty => {
                    assert!(Instant::now() < limit);
                    thread::yield_now();
                }
                Poll::Finished {
                    ready: Err(super::pair_gate::Reject::Expired),
                    report: Some(17),
                    ..
                } => break,
                _ => panic!("late result was accepted"),
            }
        }
        assert!(!gate.in_flight());
        assert_eq!(stats.generated_ready, 0);
        assert!(cadence.intermediate.is_empty());
        owner.shutdown(&mut gate);
        worker.join().unwrap();
    }

    #[test]
    fn cadence_rejects_non_window_and_bounds() {
        assert!(GenerationOptions::new(GenerationMode::X3, 0)
            .planner()
            .is_none());
        assert!(
            GenerationOptions::new(GenerationMode::Adaptive { target_fps: 361 }, 240)
                .planner()
                .is_none()
        );
        assert!(crate::Live::start_with(
            crate::live::Input::Pattern,
            GenerationOptions::new(GenerationMode::X4, 120),
            false,
            Plan::native(Resolution::SD)
        )
        .is_err());
    }

    // Positive end-to-end gate: a real private KWin/XWayland server, a
    // known-capable explicit device and actual changing source are required.
    // Any fallback, missing visible layer/HUD, or zero distinct generated
    // frames fails this fixture; tests above are not substitutes.
    #[cfg(feature = "async-x2-experimental")]
    #[test]
    #[ignore = "private KWin only; explicit idle Vulkan adapter and FROST_ASYNC_X2=1"]
    fn virtual_explicit_async_hud_focus_resume() {
        let home = std::env::var("HOME").unwrap();
        assert!(home.starts_with("/tmp/frost-kwin."));
        assert_eq!(std::env::var("XDG_RUNTIME_DIR").unwrap(), home);
        assert_eq!(std::env::var("FROST_VIRTUAL_TEST").as_deref(), Ok("1"));
        assert_eq!(std::env::var("FROST_OVERLAY_VK").as_deref(), Ok("1"));
        assert!(async_x2::requested());
        let pin = async_x2::pinned_key(None).expect("explicit known capable device UUID+driver");
        let d = Display::connect().unwrap();
        let id = create(&d, "FrostTestAsyncSelected");
        let other = create(&d, "FrostTestAsyncOther");
        let entry = list_windows().unwrap().into_iter().find(|e| e.label.starts_with("FrostTestAsyncSelected")).unwrap();
        let token = entry.identity;
        let deadline = Deadline::new_with_selected(Instant::now() + Duration::from_millis(100), Some(token.clone()));
        let start = Instant::now();
        let target = loop {
            if let Some(result) = deadline.poll() { break result.unwrap(); }
            assert!(start.elapsed() < Duration::from_secs(3));
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(target.id, id);
        let activate = |window| {
            let event = ClientMessageEvent::new(32, window, d.a._NET_ACTIVE_WINDOW, [2,0,0,0,0]);
            d.c.send_event(false, d.root, EventMask::SUBSTRUCTURE_NOTIFY | EventMask::SUBSTRUCTURE_REDIRECT,
                event).unwrap().check().unwrap();
        };
        activate(id);
        let size = Resolution { width:400, height:200 };
        let mut options = GenerationOptions::new(GenerationMode::X2, 60);
        options.policy = GenerationPolicy::MaximizeCopies;
        let mut session = crate::Live::start_with_on(crate::live::Input::Window(Box::new(target)), options,
            false, Plan::native(size), Some(pin)).unwrap();
        let mut app = App::new();
        app.update(Message::Hud(true));
        let panel = app.panel(size, true).expect("enabled HUD");
        *session.overlay.lock().unwrap() = Some(panel);
        let pix = d.c.generate_id().unwrap();
        let gc = d.c.generate_id().unwrap();
        d.c.create_pixmap(24, pix, id, size.width, size.height).unwrap().check().unwrap();
        d.c.create_gc(gc, pix, &CreateGCAux::new()).unwrap().check().unwrap();
        let paint = |i: u32| {
            for (color, x, y, width, height) in [(0x123456,0,0,400,200), (0xabcdef,(i%100) as i16,120,100,60)] {
                d.c.change_gc(gc,&ChangeGCAux::new().foreground(color)).unwrap();
                d.c.poly_fill_rectangle(pix,gc,&[Rectangle{x,y,width,height}]).unwrap();
            }
            d.c.copy_area(pix,id,gc,0,0,0,0,size.width,size.height).unwrap().check().unwrap();
        };
        for phase in 0..2 {
            let begin = Instant::now();
            let mut observed = false;
            for i in 0..600 {
                let due = begin + Duration::from_secs_f64(i as f64/30.);
                thread::sleep(due.saturating_duration_since(Instant::now()));
                paint(i);
                assert!(!session.finished(), "session ended at phase {phase}: {:?}", session.stats());
                let stats = session.stats();
                if stats.generated > 10 && stats.distinct > 5 && stats.source > 10 {
                    let surface = layer(&d,id).expect("actual overlay");
                    assert_eq!(geometry(&d,surface),geometry(&d,id));
                    let pixel = |drawable| d.c.get_image(ImageFormat::Z_PIXMAP, drawable, 24,12,1,1,u32::MAX)
                        .unwrap().reply().unwrap().data[..3].to_vec();
                    assert_eq!(pixel(id), [0x56,0x34,0x12]);
                    assert_ne!(pixel(surface), pixel(id), "HUD pixel must differ at configured top-left padding");
                    assert!(layer(&d,other).is_none());
                    observed = true;
                    break;
                }
            }
            assert!(observed, "no distinct generated frames / visible HUD: {:?}",session.stats());
            if phase == 0 {
                activate(other);
                let start = Instant::now();
                while layer(&d,id).is_some() {
                    assert!(!session.finished(), "Alt+Tab stopped session");
                    assert!(start.elapsed() < Duration::from_secs(3));
                    thread::sleep(Duration::from_millis(10));
                }
                assert!(!session.finished() && layer(&d,other).is_none());
                assert!(token.matches(&d));
                activate(id);
                // Fresh worker admission epoch must resume automatically.
                let start = Instant::now();
                while session.stats().generated != 0 {
                    assert!(!session.finished());
                    assert!(start.elapsed() < Duration::from_secs(3));
                    paint(0);
                    thread::sleep(Duration::from_millis(10));
                }
            }
        }
        session.finish().unwrap();
        assert!(layer(&d,id).is_none() && layer(&d,other).is_none());
        d.c.free_pixmap(pix).unwrap().check().unwrap();
        d.c.destroy_window(id).unwrap().check().unwrap();
        d.c.destroy_window(other).unwrap().check().unwrap();
    }

    #[test]
    #[ignore = "private KWin virtual only, explicit Vulkan opt-in"]
    fn virtual_advanced_cadence() {
        let home = std::env::var("HOME").unwrap();
        assert!(home.starts_with("/tmp/frost-kwin."));
        assert_eq!(std::env::var("XDG_RUNTIME_DIR").unwrap(), home);
        assert_eq!(std::env::var("FROST_VIRTUAL_TEST").as_deref(), Ok("1"));
        assert_eq!(std::env::var("FROST_OVERLAY_VK").as_deref(), Ok("1"));
        let d = Display::connect().unwrap();
        let id = create(&d, "FrostTestAdvanced");
        let size = Resolution::HD;
        let (w, h) = (size.width, size.height);
        d.c.configure_window(
            id,
            &ConfigureWindowAux::new()
                .x(10)
                .y(50)
                .width(u32::from(w))
                .height(u32::from(h)),
        )
        .unwrap()
        .check()
        .unwrap();
        thread::sleep(Duration::from_millis(300));
        let pix = d.c.generate_id().unwrap();
        let gc = d.c.generate_id().unwrap();
        d.c.create_pixmap(24, pix, id, w, h)
            .unwrap()
            .check()
            .unwrap();
        d.c.create_gc(gc, id, &CreateGCAux::new().foreground(0xffffff))
            .unwrap()
            .check()
            .unwrap();
        for (mode, refresh, source) in [
            (GenerationMode::X2, 60, 30),
            (GenerationMode::X3, 90, 30),
            (GenerationMode::X4, 120, 30),
            (GenerationMode::Adaptive { target_fps: 60 }, 60, 24),
        ] {
            *COPIES.lock().unwrap() = Some(Vec::new());
            let target = Target::focused(Display::connect().unwrap()).unwrap();
            let mut session = crate::Live::start_with(
                crate::live::Input::Window(Box::new(target)),
                GenerationOptions::new(mode, refresh),
                false,
                Plan::native(size),
            )
            .unwrap();
            let begin = Instant::now();
            let count = source * 4;
            for i in 0..count {
                let deadline = begin + Duration::from_secs_f64(i as f64 / source as f64);
                thread::sleep(deadline.saturating_duration_since(Instant::now()));
                for (color, x, width) in [(0x123456, 0, w), (0xabcdef, 100 + i as i16 * 2, 200)] {
                    d.c.change_gc(gc, &ChangeGCAux::new().foreground(color))
                        .unwrap();
                    d.c.poly_fill_rectangle(
                        pix,
                        gc,
                        &[Rectangle {
                            x,
                            y: 0,
                            width,
                            height: h,
                        }],
                    )
                    .unwrap();
                }
                d.c.copy_area(pix, id, gc, 0, 0, 0, 0, w, h)
                    .unwrap()
                    .check()
                    .unwrap();
                assert!(!session.finished(), "session ended {:?}", session.stats());
            }
            thread::sleep(Duration::from_millis(120));
            let stop = Instant::now();
            session.finish().unwrap();
            let stats = session.stats();
            let times = COPIES.lock().unwrap().take().unwrap();
            assert!(times.len() > 10);
            let seconds = times.last().unwrap().duration_since(times[0]).as_secs_f64();
            println!("{mode:?} source={source} Hz actual copies/s={:.2}, emitted={count}, stop={:?}, {stats:?}",(times.len()-1) as f64/seconds,stop.elapsed());
            assert_eq!(stats.presented, stats.source + stats.generated);
            assert_eq!(stats.presented, times.len() as u64);
            assert!(
                stats.generated > 10
                    && stats.generated_ready >= stats.generated
                    && stats.distinct > 5
            );
            assert!(stats.source <= stats.captured && stats.physical_presented.is_none());
            assert!(stats.gpu_ms > 0. && layer(&d, id).is_none());
            assert_eq!(d.c.get_input_focus().unwrap().reply().unwrap().focus, id);
        }
        d.c.free_pixmap(pix).unwrap().check().unwrap();
        d.c.destroy_window(id).unwrap().check().unwrap();
    }

    #[test]
    #[ignore = "private KWin virtual only, explicit Vulkan opt-in"]
    fn virtual_cadence() {
        let home = std::env::var("HOME").unwrap();
        assert!(home.starts_with("/tmp/frost-kwin."));
        assert_eq!(std::env::var("XDG_RUNTIME_DIR").unwrap(), home);
        assert_eq!(std::env::var("FROST_VIRTUAL_TEST").as_deref(), Ok("1"));
        let vk = std::env::var("FROST_OVERLAY_VK").as_deref() == Ok("1");
        let d = Display::connect().unwrap();
        let id = create(&d, "FrostTestCadence");
        let mut app = App::new();
        app.update(Message::Resolution(Resolution::HD));
        if !vk {
            app.update(Message::Generation(crate::OFF));
        }
        let gc = d.c.generate_id().unwrap();
        d.c.create_gc(gc, id, &CreateGCAux::new().foreground(0xFFFFFF))
            .unwrap()
            .check()
            .unwrap();
        for size in [Resolution::HD, Resolution::FHD, Scaler::CLIENT_LIMIT] {
            *COPIES.lock().unwrap() = Some(Vec::new());
            d.c.configure_window(
                id,
                &ConfigureWindowAux::new()
                    .x(10)
                    .y(50)
                    .width(u32::from(size.width))
                    .height(u32::from(size.height)),
            )
            .unwrap()
            .check()
            .unwrap();
            thread::sleep(Duration::from_millis(250));
            let (x, y, w, h) = geometry(&d, id);
            assert_eq!((w, h), (size.width, size.height));
            app.update(Message::Start);
            finish_countdown(&mut app);
            let surface = layer(&d, id).unwrap();
            assert_eq!(geometry(&d, surface), (x, y, w, h));
            assert_eq!(d.c.get_input_focus().unwrap().reply().unwrap().focus, id);
            // Double buffer so the sampler never observes the clear between drawings.
            let pix = d.c.generate_id().unwrap();
            d.c.create_pixmap(24, pix, id, w, h)
                .unwrap()
                .check()
                .unwrap();
            let begin = Instant::now();
            let n = if vk { 315 } else { 45 };
            for i in 0..n {
                let deadline = begin + Duration::from_secs_f64(i as f64 / 30.);
                thread::sleep(deadline.saturating_duration_since(Instant::now()));
                for (color, x, width) in [(0x123456, 0, w), (0xabcdef, 100 + (i % 200) * 4, 200)] {
                    d.c.change_gc(gc, &ChangeGCAux::new().foreground(color))
                        .unwrap();
                    d.c.poly_fill_rectangle(
                        pix,
                        gc,
                        &[Rectangle {
                            x,
                            y: 0,
                            width,
                            height: h,
                        }],
                    )
                    .unwrap();
                }
                d.c.copy_area(pix, id, gc, 0, 0, 0, 0, w, h)
                    .unwrap()
                    .check()
                    .unwrap();
                app.update(Message::Tick(Instant::now()));
                assert!(app.live.is_some(), "{:?}", app.error);
            }
            let source_hz = (n - 1) as f64 / begin.elapsed().as_secs_f64();
            // Drain the final frame but do not deliberately cross the static
            // passthrough threshold before measuring the active output.
            thread::sleep(Duration::from_millis(70));
            app.update(Message::Tick(Instant::now()));
            let output = app.stats.output;
            let stop = Instant::now();
            app.update(Message::Stop);
            wait(&mut app, |a| a.live.is_none() && layer(&d, id).is_none());
            let stopped = stop.elapsed();
            assert_eq!(geometry(&d, id), (x, y, w, h));
            d.c.free_pixmap(pix).unwrap().check().unwrap();
            let stats = app.stats;
            let times = COPIES.lock().unwrap().take().unwrap();
            let mut deltas: Vec<_> = times
                .windows(2)
                .map(|p| (p[1] - p[0]).as_secs_f64() * 1000.)
                .collect();
            deltas.sort_by(f64::total_cmp);
            let secs = (*times.last().unwrap() - times[0]).as_secs_f64();
            println!("client={size} Vulkan={vk} emitted={n} Hz={source_hz:.2} duration={secs:.3} processed/s={:.2} copies/s={:.2} gap p50/p95={:.2}/{:.2}ms latency avg={:.2}ms stop={stopped:?} {stats:?}",(stats.source-1) as f64/secs,(times.len()-1) as f64/secs,deltas[deltas.len()/2],deltas[deltas.len()*95/100],stats.latency_total_ms/stats.source as f64);
            assert_eq!(output, Some(size));
            assert_eq!(stats.presented, stats.source + stats.generated);
            assert_eq!(stats.presented, times.len() as u64);
            assert!(stats.source > 10 && stopped < Duration::from_secs(2));
            if vk {
                assert!(stats.gpu_ms > 0. && stats.distinct > 0);
            }
        }
    }
}
