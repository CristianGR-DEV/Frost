mod cadence_ui;
mod capture_status;
mod diagnostics_ui;
mod gpu_choice;
#[cfg(feature = "gpu-scaling-experimental")]
mod gpu_spatial;
#[cfg(any(test, feature = "gpu-scaling-experimental"))]
mod gpu_spatial_worker;
#[cfg(feature = "gpu-scaling-experimental")]
mod gpu_spatial_worker_backend;
mod hotkey;
mod profile_match;
mod render_preferences;
mod scale;
mod settings;
use scale::Plan;
mod hud;
mod hud_layout;
mod live;
mod overlay;
mod parity_ui;
#[cfg(test)]
mod player;
#[cfg(test)]
mod portal;
#[cfg(test)]
mod stream;
mod windows;
mod window_choice;
use cadence_ui::{Launch, Rate, Selection};
use iced::{Element, Size, Subscription, Theme};
use live::{Live, Stats};
use parity_ui as ui;
use std::time::{Duration, Instant};

fn main() -> iced::Result {
    // Read-only physical-adapter discovery, without creating a window or
    // a logical compute device. Useful for testing the same GUI inventory.
    if std::env::args().nth(1).as_deref() == Some("--listar-gpu") {
        let inventory = discover_gpu_inventory();
        for entry in inventory.entries() {
            println!("{} | {} | {}", entry.name,
                entry.kind.unwrap_or("Tipo no disponible"), entry.capabilities.label());
        }
        if let Some(detail) = inventory.detail() {
            eprintln!("{detail}");
        }
        println!("Adaptadores elegibles: {}", inventory.entries().len());
        return Ok(());
    }
    if std::env::var_os("TOKIO_WORKER_THREADS").is_none() {
        std::env::set_var("TOKIO_WORKER_THREADS", "2");
    }
    iced::application(App::boot, App::dispatch, App::view)
        .title("Frost · Interpolación de ventana")
        .window(iced::window::Settings {
            size: Size::new(924., 668.),
            min_size: Some(Size::new(824., 550.)),
            ..Default::default()
        })
        .theme(|_: &App| Theme::Nord)
        .subscription(App::subscription)
        .run()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Resolution {
    width: u16,
    height: u16,
}
impl Resolution {
    const SD: Self = Self {
        width: 640,
        height: 360,
    };
    const HD: Self = Self {
        width: 1280,
        height: 720,
    };
    const FHD: Self = Self {
        width: 1920,
        height: 1080,
    };
    fn pixels(self) -> usize {
        self.width as usize * self.height as usize
    }
}
impl std::fmt::Display for Resolution {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} × {}", self.width, self.height)
    }
}

const OFF: &str = "Desactivado";
// IDs 0–1 are stable for existing profile files. Append only.
const FG: [&str; 5] = [OFF, "Frost óptico", "Fijo ×3", "Fijo ×4", "Adaptativo"];
// IDs 0–3 are stable for existing profile files. Append only.
const SCALE: [&str; 6] = [
    OFF,
    "Vecino más cercano",
    "Entero",
    "Bilineal",
    "Lanczos3 (CPU)",
    "Scale2x (CPU)",
];
const MODE: [&str; 2] = ["Auto · hasta 2×", "Personalizado"];
const SOURCE: [&str; 2] = ["Superponer · X11 / XWayland", "Demo · visor separado"];
const METRICS: [&str; 12] = [
    "Fuente capturada/s",
    "Generados copiados/s",
    "Copias X11 totales/s",
    "Pares omitidos · sesión",
    "Descartes conocidos · 1 s",
    hud_layout::FG_GPU_TIME,
    "CPU",
    hud_layout::AMD_DRM_GPU,
    "RAM",
    hud_layout::AMD_DRM_VRAM,
    hud_layout::AMD_DRM_TEMP,
    "Captura a copia · p50",
];

#[derive(Clone)]
struct Profile {
    name: String,
    program: String,
    rule: profile_match::Rule,
    automatic: bool,
    fg: &'static str,
    pace_limit: Rate,
    adaptive_target: Rate,
    generation_policy: live::GenerationPolicy,
    scale: &'static str,
    mode: &'static str,
    factor: u8,
    source: &'static str,
    resolution: Resolution,
    processing_percent: Option<u8>,
    hud: bool,
    hud_config: hud_layout::Config,
    metrics: [bool; hud::COUNT],
}
impl Profile {
    fn new(name: &str) -> Self {
        Self {
            name: name.into(),
            program: String::new(),
            rule: profile_match::Rule::Manual,
            automatic: false,
            fg: FG[1],
            pace_limit: Rate::DEFAULT_LIMIT,
            adaptive_target: Rate::DEFAULT_TARGET,
            generation_policy: Default::default(),
            scale: OFF,
            mode: MODE[0],
            factor: 8,
            source: SOURCE[0],
            resolution: Resolution::SD,
            processing_percent: Some(50),
            hud: false,
            hud_config: hud_layout::Config {
                preset: hud_layout::Preset::Off,
                ..Default::default()
            },
            metrics: [true; hud::COUNT],
        }
    }
    fn limit(&self) -> u8 {
        Plan::limit(self.resolution) / self.step() * self.step()
    }
    fn normalize(&mut self) {
        if self.scale == SCALE[5] {
            // Scale2x has no arbitrary ratio. Window geometry is checked by
            // the renderer; Demo's output bound is checked before starting.
            self.factor = 8;
            self.mode = MODE[0];
        } else {
            self.factor = self.factor.clamp(4, self.limit()) / self.step() * self.step();
        }
    }
    fn plan(&self) -> Plan {
        self.scaling().plan()
    }
    fn custom(&self) -> bool {
        self.scale != OFF && self.scale != SCALE[5] && self.mode == MODE[1]
    }
    fn start_error(&self) -> Option<&'static str> {
        self.generation_launch()
            .err()
            .or_else(|| self.scaling_error())
    }
    fn scaling_error(&self) -> Option<&'static str> {
        if self.source == SOURCE[0]
            && self.scale == SCALE[5]
            && self.processing_percent.is_some_and(|q| q != 50)
        {
            return Some(
                "Scale2x necesita Rápida (50%) y dimensiones pares para duplicar exactamente.",
            );
        }
        if self.source == SOURCE[1] && self.scale == SCALE[5] {
            let plan = self.plan();
            if plan.output.width != plan.input.width * 2
                || plan.output.height != plan.input.height * 2
            {
                return Some("Scale2x en el visor necesita 640 × 360 para ampliar 2× dentro del límite de 1080p.");
            }
        }
        None
    }
    fn step(&self) -> u8 {
        if self.scale == SCALE[2] {
            4
        } else {
            1
        }
    }
}
struct App {
    tab: ui::Tab,
    focus_key: Option<ui::FocusKey>,
    native_focus: Option<&'static str>,
    diagnostics_open: bool,
    baseline: Option<diagnostics_ui::Baseline>,
    hud_details: bool,
    hud_preview_detail: bool,
    reduced_motion: bool,
    tab_transition: Option<Instant>,
    transition_progress: f32,
    shortcut: hotkey::State,
    auto_pending: bool,
    auto_active: bool,
    focus: Option<overlay::Deadline>,
    target_window: window_choice::State<overlay::WindowIdentity>,
    countdown: Option<(Instant, bool, bool, Plan)>,
    pending_launch: Option<Launch>,
    active_launch: Option<Launch>,
    stopping: bool,
    live: Option<Live>,
    #[cfg(test)]
    player: Option<std::sync::Arc<player::Player>>,
    stats: Stats,
    capture_freshness: capture_status::Freshness,
    error: Option<String>,
    verify: bool,
    verify_off: bool,
    profiles: Vec<Profile>,
    selected: usize,
    removing: bool,
    meter: hud::Meter,
    hud_preview_key: Option<(hud_layout::Config, hud_layout::Availability, (u32, u32))>,
    hud_preview: Option<(iced::widget::image::Handle, iced::widget::image::Handle)>,
    gpu: gpu_choice::State,
    store: settings::Store,
}
#[derive(Debug, Clone)]
enum Message {
    Tab(ui::Tab),
    FocusCycle(bool),
    FocusActivate,
    FocusText(ui::TextField),
    Diagnostics(bool),
    HudDetails(bool),
    HudPreviewDetail(bool),
    SaveBaseline,
    ClearBaseline,
    ReduceMotion(bool),
    Animate(Instant),
    Shortcut((u64, hotkey::Signal)),
    Authorize(bool),
    Preferred(hotkey::Key),
    WindowToggle,
    WindowRefresh,
    WindowAutomatic,
    WindowSelected(overlay::WindowIdentity),
    WindowInventory(window_choice::Inventory<overlay::WindowIdentity>),
    GpuRefresh,
    GpuInventory(gpu_choice::Inventory),
    GpuSelected(gpu_choice::Choice),
    Automatic(bool),
    Rule(profile_match::Rule),
    Panel(ui::Event),
    Select(usize),
    Add,
    Name(String),
    Program(String),
    Confirm(bool),
    Delete,
    Generation(&'static str),
    PaceLimit(Rate),
    AdaptiveTarget(Rate),
    Policy(live::GenerationPolicy),
    Scale(&'static str),
    Mode(&'static str),
    Factor(u8),
    Resolution(Resolution),
    ProcessingPercent(u8),
    Source(&'static str),
    Hud(bool),
    HudPreset(hud_layout::Preset),
    HudPosition(hud_layout::Position),
    HudScale(u16),
    HudOpacity(u8),
    HudMetric(hud_layout::MetricId, bool),
    HudGraphs(bool),
    Metric(usize, bool),
    Sample(Instant, hud::System),
    Start,
    Cancel,
    Stop,
    Tick(Instant),
}

// This query creates a Vulkan instance and discovers physical devices,
// but no logical device, frame storage or queue work. The native worker
// keeps loader/driver discovery off the event loop, even if a driver stalls.
fn gpu_discovery_task() -> iced::Task<Message> {
    iced::Task::perform(
        async {
            let (send, receive) = iced::futures::channel::oneshot::channel();
            let spawn = std::thread::Builder::new()
                .name("frost-adapter-discovery".into())
                .spawn(move || {
                    let inventory = discover_gpu_inventory();
                    let _ = send.send(inventory);
                });
            match spawn {
                Ok(_) => receive.await.unwrap_or_else(|_| {
                    gpu_choice::Inventory::Failed("Terminó la consulta Vulkan".into())
                }),
                Err(reason) => gpu_choice::Inventory::Failed(reason.to_string()),
            }
        },
        Message::GpuInventory,
    )
}

// Query EWMH clients on a native worker. No window activation or capture;
// a stalled server must not stall Iced's event loop.
fn window_discovery_task() -> iced::Task<Message> {
    iced::Task::perform(
        async {
            let (send, receive) = iced::futures::channel::oneshot::channel();
            let spawn = std::thread::Builder::new()
                .name("frost-window-discovery".into())
                .spawn(move || {
                    let inventory = match overlay::list_windows() {
                        Ok(entries) => window_choice::Inventory::Ready(
                            entries.into_iter().map(|entry| window_choice::Entry {
                                key: entry.identity,
                                label: entry.label,
                            }).collect(),
                        ),
                        Err(reason) => window_choice::Inventory::Failed(reason),
                    };
                    let _ = send.send(inventory);
                });
            match spawn {
                Ok(_) => receive.await.unwrap_or_else(|_| {
                    window_choice::Inventory::Failed("Terminó la consulta de ventanas.".into())
                }),
                Err(reason) => window_choice::Inventory::Failed(reason.to_string()),
            }
        },
        Message::WindowInventory,
    )
}

// The two discovery APIs have different minimum capabilities. Their
// results may overlap, but the shared identity is the exact byte pair.
fn discover_gpu_inventory() -> gpu_choice::Inventory {
    let (optical, mut rejected, optical_ok) = match frost_vulkan_demo::gpu::adapters() {
        Ok((adapters, rejected)) => (
            adapters.into_iter().map(|a| {
                gpu_choice::AdapterEntry::new(a.key, a.name, a.driver)
            }).collect::<Vec<_>>(),
            rejected.into_iter().map(|r| format!("FG: {r}")).collect::<Vec<_>>(),
            true,
        ),
        Err(reason) => (Vec::new(), vec![format!("FG: {reason}")], false),
    };
    #[cfg(feature = "gpu-scaling-experimental")]
    {
        use frost_vulkan_scale as spatial;
        // A tiny valid request checks basic kernel/heap requirements only,
        // not actual geometry, admission, memory use or speed.
        let config = spatial::Config::new(
            (8, 8), (16, 16), spatial::Filter::Bilinear, spatial::Layout::Stretch, 0,
        ).expect("fixed spatial discovery fixture");
        let (scaling, scaling_ok) = match spatial::enumerate_devices() {
            Ok(devices) => {
                let mut entries = Vec::new();
                for a in devices {
                    let supported = a.supports_pinned_config(config, config.estimate());
                    if !supported {
                        rejected.push(format!("Escalado Vulkan: {} · requisitos no satisfechos", a.name));
                    }
                    // Even known-key unsupported observations participate in
                    // identity ambiguity checks, then are filtered.
                    if let Some(key) = a.key {
                        let kind = match a.kind {
                            spatial::DeviceKind::Integrated => Some("Integrada"),
                            spatial::DeviceKind::Discrete => Some("Dedicada"),
                            spatial::DeviceKind::Virtual => Some("Virtual"),
                            _ => None,
                        };
                        entries.push(gpu_choice::AdapterEntry::spatial(
                            frost_vulkan_demo::adapters::DeviceKey {
                                device_uuid: key.device_uuid,
                                driver_uuid: key.driver_uuid,
                            },
                            a.name,
                            kind,
                            supported,
                        ));
                    }
                }
                (entries, true)
            }
            Err(reason) => {
                rejected.push(format!("Escalado Vulkan: {reason:?}"));
                (Vec::new(), false)
            }
        };
        if !optical_ok && !scaling_ok {
            gpu_choice::Inventory::Failed(rejected.join(" · "))
        } else {
            gpu_choice::Inventory::union(optical, scaling, rejected)
        }
    }
    #[cfg(not(feature = "gpu-scaling-experimental"))]
    {
        if optical_ok {
            gpu_choice::Inventory::ready(optical, rejected)
        } else {
            gpu_choice::Inventory::Failed(rejected.join(" · "))
        }
    }
}

// One shared preference; the first spatial pilot is deliberately scaling-only
// with an explicit pin and a supported user-selected filter. Automatic,
// Demo, CPU-only filters and simultaneous FG retain the established path.
fn gpu_stage(
    choice: Option<gpu_choice::Choice>,
    interpolate: bool,
    attached: bool,
    plan: Plan,
) -> Option<gpu_choice::Stage> {
    use crate::scale::Filter;
    if interpolate {
        Some(gpu_choice::Stage::Optical)
    } else if cfg!(feature = "gpu-scaling-experimental")
        && attached
        && choice != Some(gpu_choice::Choice::Automatic)
        && matches!(plan.effective_filter(), Filter::Nearest | Filter::Integer | Filter::Bilinear)
    {
        Some(gpu_choice::Stage::Spatial)
    } else {
        None
    }
}

// The overlay supplies advisory metadata only for the already-pinned
// window. A None result means that the target lost focus or became invalid.
type Identity = (Option<std::path::PathBuf>, Option<String>);
type IdentityReader = fn(&overlay::Target) -> Option<Identity>;
const IDENTITY_READER: Option<IdentityReader> = Some(overlay::Target::identity);

impl App {
    fn legacy_gpu_harness(&self) -> bool {
        if self.verify {
            return true;
        }
        #[cfg(test)]
        {
            // Explicit existing isolated fixture harnesses may use the
            // pre-existing env pin. Normal GUI sessions never use it.
            matches!(self.gpu.inventory, gpu_choice::Inventory::Unscanned)
                && (self.player.is_some()
                    || std::env::var("FROST_VIRTUAL_TEST").as_deref() == Ok("1"))
        }
        #[cfg(not(test))]
        false
    }
    fn auto_requested(&self) -> bool {
        self.selected == 0 && self.profiles[0].automatic && self.profiles[0].source == SOURCE[0]
    }
    fn resolve_profile(&mut self, identity: Option<Identity>) -> Result<(Launch, Plan), String> {
        let (exe, class) = identity.ok_or("La ventana perdió el foco o dejó de ser válida.")?;
        let rules = self
            .profiles
            .iter()
            .enumerate()
            .filter(|(_, p)| p.source == SOURCE[0])
            .map(|(i, p)| (i, p.rule, p.program.as_str()));
        self.selected = match profile_match::choose(rules, exe.as_deref(), class.as_deref()) {
            profile_match::Choice::Match(index) => index,
            profile_match::Choice::Global | profile_match::Choice::Ambiguous => 0,
        };
        self.auto_active = true;
        let p = &self.profiles[self.selected];
        Ok((p.generation_launch()?, p.plan()))
    }
    fn restore_profile(&mut self) {
        if self.auto_active {
            self.selected = 0;
            self.removing = false;
        }
        self.auto_active = false;
        self.auto_pending = false;
    }
}

impl App {
    fn new() -> Self {
        let mut demo = Profile::new("Demo");
        demo.fg = FG[1];
        demo.scale = SCALE[3];
        demo.mode = MODE[1];
        demo.hud = true;
        demo.hud_config.preset = hud_layout::Preset::Fps;
        demo.source = SOURCE[1];
        demo.processing_percent = None;
        Self {
            tab: ui::Tab::Home,
            focus_key: None,
            native_focus: None,
            diagnostics_open: false,
            baseline: None,
            hud_details: false,
            // The overview shows placement, not legible text at ordinary display
            // resolutions. Show the cached close-up first; users may collapse it.
            hud_preview_detail: true,
            reduced_motion: false,
            tab_transition: None,
            transition_progress: 1.,
            shortcut: Default::default(),
            auto_pending: false,
            auto_active: false,
            focus: None,
            target_window: Default::default(),
            countdown: None,
            pending_launch: None,
            active_launch: None,
            stopping: false,
            live: None,
            #[cfg(test)]
            player: None,
            stats: Stats::default(),
            capture_freshness: Default::default(),
            error: None,
            verify: false,
            verify_off: false,
            profiles: vec![Profile::new("Global"), demo],
            selected: 0,
            removing: false,
            meter: hud::Meter::new(),
            hud_preview_key: None,
            hud_preview: None,
            gpu: gpu_choice::State::default(),
            store: settings::Store::default(),
        }
    }
    fn hud_frame_state(&self) -> hud_layout::FrameState {
        use hud_layout::FrameState::*;
        if self.stopping || self.capture_freshness.stale() {
            Paused
        } else if self.live.is_none() {
            if self.countdown.is_some() {
                Waiting
            } else {
                Idle
            }
        } else if matches!(self.stats.health, live::CaptureHealth::Live) {
            Live
        } else if matches!(self.stats.health, live::CaptureHealth::Waiting) {
            Waiting
        } else {
            Paused
        }
    }
    fn panel(&self, res: Resolution, _fg: bool) -> Option<std::sync::Arc<hud::Panel>> {
        let p = &self.profiles[self.selected];
        if !p.hud || self.verify {
            return None;
        }
        self.meter
            .panel(res, p.hud_config, self.stats, self.hud_frame_state())
    }
    fn publish_hud(&self) {
        if let Some(live) = &self.live {
            let panel = self.panel(
                self.stats.output.unwrap_or(live.plan.output),
                live.interpolate,
            );
            *live.overlay.lock().unwrap() = panel;
        }
    }
    fn boot() -> (Self, iced::Task<Message>) {
        let mut app = Self::new();
        let flag = std::env::args().nth(1);
        if matches!(flag.as_deref(), Some("--prueba" | "--prueba-720" | "--prueba-720-off")) {
            app.verify_off = flag.as_deref() == Some("--prueba-720-off");
            if app.verify_off || flag.as_deref() == Some("--prueba-720") {
                app.profiles[1].resolution = Resolution::HD;
            }
            app.profiles[1].scale = OFF;
            app.verify = true;
            app.selected = 1;
            return (app, iced::Task::done(Message::Start));
        }
        app.load_settings(settings::path());
        (app, iced::Task::done(Message::GpuRefresh))
    }
    fn dispatch(&mut self, message: Message) -> iced::Task<Message> {
        self.update(message);
        if self.verify {
            if let Some(error) = &self.error {
                panic!("{error}")
            }
            if self.stats.source >= 40 {
                self.update(Message::Stop);
                let stats = self.stats;
                if self.verify_off {
                    assert_eq!(stats.generated, 0);
                } else {
                    assert_eq!(stats.generated + 1, stats.source);
                }
                assert_eq!(stats.presented, stats.generated + stats.source);
                println!("Comprobación de salida correcta {stats:?}");
                return iced::exit();
            }
            if self.live.is_none() && self.countdown.is_none() {
                panic!("Captura interrumpida")
            }
        }
        let scan = self.gpu.take_refresh().then(gpu_discovery_task);
        let windows = self.target_window.take_refresh().then(window_discovery_task);
        let focus = self.native_focus.take().map(iced::widget::operation::focus);
        iced::Task::batch([scan, windows, focus].into_iter().flatten())
    }
    fn subscription(&self) -> Subscription<Message> {
        // Iced's timer stream samples sysfs/procfs independently of playback.
        let system = iced::time::every(Duration::from_millis(hud::PERIOD_MS))
            .map(|now| Message::Sample(now, hud::System::local()));
        let animate = if self.tab_transition.is_some() && !self.reduced_motion {
            iced::time::every(Duration::from_millis(16)).map(Message::Animate)
        } else {
            Subscription::none()
        };
        let system = Subscription::batch([
            system,
            self.shortcut.subscription().map(Message::Shortcut),
            ui::shortcuts().map(Message::Panel),
            animate,
        ]);
        if self.countdown.is_some() || self.live.is_some() {
            Subscription::batch([
                system,
                iced::time::every(Duration::from_millis(100)).map(Message::Tick),
            ])
        } else {
            system
        }
    }
    fn set_tab(&mut self, tab: ui::Tab) {
        if self.tab == tab {
            return;
        }
        self.tab = tab;
        if self.reduced_motion {
            self.tab_transition = None;
            self.transition_progress = 1.;
        } else {
            self.tab_transition = Some(Instant::now());
            self.transition_progress = 0.;
        }
    }
    fn target_editable(&self) -> bool {
        self.live.is_none()
            && self.countdown.is_none()
            && !self.stopping
            && !self.removing
            && self.profiles[self.selected].source == SOURCE[0]
    }
    fn current_baseline(&self) -> Option<diagnostics_ui::Baseline> {
        let live = self.live.as_ref()?;
        diagnostics_ui::baseline(
            self.stats,
            live.attached,
            live.interpolate,
            self.stopping || self.capture_freshness.stale(),
            self.stats.processing?,
        )
    }
    fn update(&mut self, message: Message) {
        let save = matches!(
            message,
            Message::Preferred(_)
                | Message::Automatic(_)
                | Message::Rule(_)
                | Message::Add
                | Message::Select(_)
                | Message::Name(_)
                | Message::Program(_)
                | Message::Delete
                | Message::Generation(_)
                | Message::PaceLimit(_)
                | Message::AdaptiveTarget(_)
                | Message::Policy(_)
                | Message::Scale(_)
                | Message::Mode(_)
                | Message::Factor(_)
                | Message::Resolution(_)
                | Message::ProcessingPercent(_)
                | Message::Source(_)
                | Message::Hud(_)
                | Message::HudPreset(_)
                | Message::HudPosition(_)
                | Message::HudScale(_)
                | Message::HudOpacity(_)
                | Message::HudMetric(..)
                | Message::HudGraphs(_)
                | Message::Metric(..)
        );
        let publish = matches!(
            message,
            Message::Hud(_)
                | Message::HudPreset(_)
                | Message::HudPosition(_)
                | Message::HudScale(_)
                | Message::HudOpacity(_)
                | Message::HudMetric(..)
                | Message::HudGraphs(_)
                | Message::Metric(..)
                | Message::Sample(..)
                | Message::Select(_)
                | Message::Add
                | Message::Delete
        );
        // An explicit choice during the delay wins without changing the target.
        if matches!(
            message,
            Message::Select(_) | Message::Add | Message::Delete | Message::Automatic(false)
        ) {
            self.auto_pending = false;
            self.auto_active = false;
        }
        let automatic = self.auto_requested() && IDENTITY_READER.is_some();
        let legacy_gpu_harness = self.legacy_gpu_harness();
        // Window selection is session-local and can never change a pending
        // or active capture. Refresh completion may arrive after launch.
        let editable = self.target_editable();
        let p = &mut self.profiles[self.selected];
        match message {
            Message::Tab(tab) => self.set_tab(tab),
            Message::FocusCycle(reverse) => {
                let items = self.ui_snapshot().focus_items();
                if !items.is_empty() {
                    let n = items.len();
                    let current = self
                        .focus_key
                        .and_then(|key| items.iter().position(|(id, _)| *id == key));
                    let next = if reverse {
                        current.map_or(n - 1, |i| (i + n - 1) % n)
                    } else {
                        current.map_or(0, |i| (i + 1) % n)
                    };
                    let key = items[next].0;
                    self.focus_key = Some(key);
                    self.native_focus = Some(match key {
                        ui::FocusKey::Text(field) => field.id(),
                        _ => "frost-no-text-focus",
                    });
                }
            }
            Message::FocusActivate => {
                if let Some(key) = self.focus_key {
                    if let Some((_, event)) = self
                        .ui_snapshot()
                        .focus_items()
                        .into_iter()
                        .find(|(id, _)| *id == key)
                    {
                        if let Some(action) = self.panel_message(event) {
                            self.update(action);
                        }
                    }
                }
                return;
            }
            Message::FocusText(field) => self.native_focus = Some(field.id()),
            Message::Diagnostics(open) => self.diagnostics_open = open,
            Message::HudDetails(open) => self.hud_details = open,
            Message::HudPreviewDetail(open) => self.hud_preview_detail = open,
            Message::SaveBaseline => {
                if let Some(baseline) = self.current_baseline() {
                    self.baseline = Some(baseline);
                }
            }
            Message::ClearBaseline => self.baseline = None,
            Message::ReduceMotion(value) => {
                self.reduced_motion = value;
                if value {
                    self.tab_transition = None;
                    self.transition_progress = 1.;
                }
            }
            Message::Animate(now) => {
                if let Some(start) = self.tab_transition {
                    self.transition_progress =
                        (now.saturating_duration_since(start).as_secs_f32() / 0.14).min(1.);
                    if self.transition_progress >= 1. {
                        self.tab_transition = None;
                    }
                }
            }
            Message::WindowToggle if editable => self.target_window.toggle(),
            Message::WindowRefresh if editable => self.target_window.request_refresh(),
            Message::WindowAutomatic if editable && self.target_window.open => {
                self.target_window.automatic();
                self.error = None;
            }
            Message::WindowSelected(key) if editable => {
                if self.target_window.choose(key) {
                    self.error = None;
                }
            }
            Message::WindowInventory(inventory) => self.target_window.finish_refresh(inventory),
            Message::WindowToggle | Message::WindowRefresh | Message::WindowAutomatic
            | Message::WindowSelected(_) => {}
            Message::GpuRefresh => {
                if self.live.is_none() && self.countdown.is_none() && !self.stopping {
                    self.gpu.request_refresh();
                }
            }
            Message::GpuInventory(inventory) => self.gpu.finish_refresh(inventory),
            Message::GpuSelected(choice) => {
                if self.live.is_none()
                    && self.countdown.is_none()
                    && !self.stopping
                    && !self.gpu.refreshing()
                    && self.gpu.choose(choice)
                {
                    self.store.save_gpu(choice);
                }
            }
            Message::Preferred(key) => {
                if !self.shortcut.requested {
                    self.shortcut.key = key;
                    self.shortcut.status = None;
                }
            }
            Message::Authorize(enable) => self.shortcut.enable(enable),
            Message::Shortcut((epoch, signal)) => {
                if self.shortcut.accept(epoch, signal) {
                    self.update(Message::Panel(ui::Event::Primary));
                }
                return;
            }
            Message::Panel(event) => {
                if !matches!(
                    &event,
                    ui::Event::FocusCycle(_)
                        | ui::Event::FocusActivate
                        | ui::Event::FocusText(_)
                        | ui::Event::Name(_)
                        | ui::Event::Program(_)
                ) {
                    self.focus_key = None;
                    self.native_focus = Some("frost-no-text-focus");
                }
                if let Some(action) = self.panel_message(event) {
                    self.update(action);
                }
                return;
            }
            Message::Automatic(v) => self.profiles[0].automatic = v,
            Message::Rule(rule) => {
                if self.selected >= 2 {
                    p.rule = rule;
                }
            }
            Message::Select(i) => {
                self.selected = i;
                self.removing = false;
            }
            Message::Add => {
                if self.profiles.len() >= settings::LIMIT {
                    return;
                }
                self.selected = self.profiles.len();
                self.profiles.push(Profile::new("Nuevo perfil"));
                self.removing = false;
                self.set_tab(ui::Tab::Profiles);
            }
            Message::Name(s) => {
                if self.selected >= 2 {
                    p.name = s.chars().take(40).collect()
                }
            }
            Message::Program(s) => {
                if self.selected >= 2 {
                    p.program = s.chars().take(1024).collect()
                }
            }
            Message::Confirm(value) => self.removing = value,
            Message::Delete => {
                if self.selected >= 2 && self.removing {
                    self.profiles.remove(self.selected);
                    self.selected = 0;
                    self.removing = false;
                }
            }
            Message::Generation(v) => p.fg = v,
            Message::PaceLimit(v) => p.pace_limit = v,
            Message::AdaptiveTarget(v) => p.adaptive_target = v,
            Message::Policy(v) => p.generation_policy = v,
            Message::Scale(v) => {
                p.scale = v;
                p.normalize();
            }
            Message::Mode(v) => {
                if p.scale != OFF && p.scale != SCALE[5] {
                    p.mode = v
                }
            }
            Message::Factor(v) => {
                if p.custom() {
                    p.factor = v;
                    p.normalize();
                }
            }
            Message::Resolution(v) => {
                p.resolution = v;
                p.processing_percent = None;
                p.normalize();
            }
            Message::ProcessingPercent(percent) => {
                if [50, 67, 75, 85, 100].contains(&percent) {
                    p.processing_percent = Some(percent);
                }
                p.normalize();
            }
            Message::Source(v) => {
                p.source = v;
                p.normalize();
                if v != SOURCE[0] {
                    self.target_window.close();
                }
            }
            Message::Hud(v) => {
                p.hud = v;
                p.hud_config.preset = if v {
                    hud_layout::Preset::Fps
                } else {
                    hud_layout::Preset::Off
                };
            }
            Message::HudPreset(v) => {
                p.hud_config.preset = v;
                p.hud = v != hud_layout::Preset::Off;
            }
            Message::HudPosition(v) => p.hud_config.position = v,
            Message::HudScale(v) => p.hud_config.scale_percent = v.clamp(65, 200),
            Message::HudOpacity(v) => p.hud_config.opacity_percent = v.clamp(20, 100),
            Message::HudMetric(id, v) => p.hud_config.custom.set(id, v),
            Message::HudGraphs(v) => p.hud_config.custom.set_graphs(v),
            Message::Metric(i, v) => p.metrics[i] = v,
            Message::Sample(now, sample) => {
                if let Some(live) = &self.live {
                    self.stats = live.stats();
                    if live.attached {
                        self.capture_freshness.observe(now, self.stats);
                    }
                }
                self.meter.update(sample, now, self.stats);
                if self.live.is_some() {
                    let state = self.hud_frame_state();
                    self.meter.push_history(self.stats, state);
                }
            }
            Message::Start if !self.stopping && self.live.is_none() && self.countdown.is_none() => {
                if let Some(reason) = p.start_error() {
                    self.error = Some(reason.into());
                    return;
                }
                let launch = if self.verify {
                    Launch::Legacy { interpolate: !self.verify_off }
                } else {
                    match p.generation_launch() {
                        Ok(launch) => launch,
                        Err(reason) => {
                            self.error = Some(reason.into());
                            return;
                        }
                    }
                };
                // Automatic profile matching may later pick a CPU-only profile.
                // Recheck the actual launch after matching at countdown expiry.
                let demo = self.verify || p.source == SOURCE[1];
                let plan = p.plan();
                if !legacy_gpu_harness && !automatic {
                    if let Some(stage) = gpu_stage(self.gpu.choice, launch.interpolate(), !demo, plan) {
                        if let Err(reason) = self.gpu.launch_pin_for(stage) {
                            self.error = Some(reason.into());
                            return;
                        }
                    }
                }
                let start = Instant::now();
                self.auto_pending = automatic && !demo;
                let chosen = self.target_window.selected().map(|entry| entry.key.clone());
                eprintln!("FROST_LIFECYCLE event=start target={} fg={} hud={} filter={:?} processing={:?}",
                    if demo { "demo" } else if chosen.is_some() { "explicit" } else { "focused" },
                    launch.label(), p.hud, plan.effective_filter(), p.processing_percent);
                self.target_window.close();
                self.focus = (!demo).then(|| {
                    if let Some(key) = chosen {
                        overlay::Deadline::new_with_selected(start + frost_ui::DELAY, Some(key))
                    } else {
                        overlay::Deadline::new(start + frost_ui::DELAY)
                    }
                });
                self.stats = Stats::default();
                self.capture_freshness.reset();
                self.meter.reset();
                self.error = None;
                self.pending_launch = Some(launch);
                self.active_launch = None;
                self.countdown = Some((start, demo, launch.interpolate(), plan));
            }
            Message::Start => {}
            Message::Cancel | Message::Stop => {
                self.countdown = None;
                self.pending_launch = None;
                self.capture_freshness.reset();
                self.focus = None;
                if let Some(live) = &self.live {
                    live.request_stop();
                    // The validation-only CLI owns its synthetic demo and
                    // expects final counters synchronously, unlike the UI.
                    if self.verify {
                        let mut live = self.live.take().unwrap();
                        live.finish().unwrap();
                        self.stats = live.stats();
                        self.active_launch = None;
                        self.restore_profile();
                        self.stopping = false;
                    } else {
                        // Retain ownership until the motor exits. Never join
                        // a potentially blocked capture/GPU worker in an UI
                        // event handler; Tick polls and joins a finished one.
                        self.stopping = true;
                    }
                } else {
                    self.active_launch = None;
                    self.stopping = false;
                    self.restore_profile();
                }
            }
            Message::Tick(now) => {
                if let Some((start, demo, fg, mut plan)) = self.countdown {
                    if now.duration_since(start) >= frost_ui::DELAY {
                        let mut launch = self
                            .pending_launch
                            .unwrap_or(Launch::Legacy { interpolate: fg });
                        let input = if demo {
                            live::Input::Pattern
                        } else {
                            let Some(result) =
                                self.focus.as_ref().and_then(overlay::Deadline::poll)
                            else {
                                return;
                            };
                            self.focus = None;
                            match result {
                                Ok(t) => {
                                    eprintln!("FROST_LIFECYCLE event=bound same_target=true");
                                    if std::mem::take(&mut self.auto_pending) {
                                        match self.resolve_profile(
                                            IDENTITY_READER.and_then(|read| read(&t)),
                                        ) {
                                            Ok(pair) => (launch, plan) = pair,
                                            Err(reason) => {
                                                self.countdown = None;
                                                self.pending_launch = None;
                                                self.restore_profile();
                                                self.error = Some(reason);
                                                return;
                                            }
                                        }
                                    }
                                    live::Input::Window(Box::new(t))
                                }
                                Err(error) => {
                                    eprintln!("FROST_LIFECYCLE event=bind_refused");
                                    self.auto_pending = false;
                                    self.countdown = None;
                                    self.pending_launch = None;
                                    self.error = Some(error);
                                    return;
                                }
                            }
                        };
                        self.countdown = None;
                        self.pending_launch = None;
                        #[cfg(test)]
                        let input = self
                            .player
                            .clone()
                            .map(live::Input::Player)
                            .unwrap_or(input);
                        // Only the diagnostic harness retains its legacy env
                        // pin. The GUI snapshots the precise Vulkan identity;
                        // the worker must revalidate it before opening.
                        let stage = (!legacy_gpu_harness)
                            .then(|| gpu_stage(self.gpu.choice, launch.interpolate(), !demo, plan))
                            .flatten();
                        let gpu_pin = match stage {
                            None => None,
                            Some(stage) => match self.gpu.launch_pin_for(stage) {
                                Ok(pin) => pin,
                                Err(reason) => {
                                    self.error = Some(reason.into());
                                    self.restore_profile();
                                    return;
                                }
                            },
                        };
                        let result = match launch {
                            Launch::Legacy { interpolate } => {
                                Ok(Live::start_on(input, interpolate, self.verify, plan, gpu_pin))
                            }
                            Launch::Paced(options) => {
                                Live::start_with_on(input, options, self.verify, plan, gpu_pin)
                            }
                        };
                        match result {
                            Ok(live) => {
                                self.active_launch = Some(launch);
                                self.live = Some(live);
                                self.publish_hud();
                            }
                            Err(reason) => {
                                self.error = Some(reason);
                                self.active_launch = None;
                                self.restore_profile();
                            }
                        }
                    }
                }
                if let Some(live) = &mut self.live {
                    self.stats = live.stats();
                    if live.attached {
                        self.capture_freshness.observe(now, self.stats);
                    }
                    if live.finished() {
                        self.error = live.finish().err();
                        eprintln!("FROST_LIFECYCLE event=ended error={}", self.error.is_some());
                        self.stats = live.stats();
                        self.live = None;
                        self.active_launch = None;
                        self.stopping = false;
                        self.capture_freshness.reset();
                        self.restore_profile();
                    }
                }
            }
        }
        if save {
            self.store.save(
                self.shortcut.key,
                &self.profiles,
                if self.auto_active { 0 } else { self.selected },
            );
        }
        if publish {
            self.publish_hud();
        }
        self.refresh_hud_preview();
    }

    // Never rasterize inside view/snapshot. A handle remains stable between
    // actual config, hardware-capability or output-geometry changes.
    fn refresh_hud_preview(&mut self) {
        if self.tab != ui::Tab::Stats {
            return;
        }
        let p = &self.profiles[self.selected];
        let viewport = self.live.as_ref()
            .and_then(|_| self.stats.output)
            .map(|r| (u32::from(r.width), u32::from(r.height)))
            .unwrap_or((1920, 1080));
        let key = (p.hud_config, self.meter.availability(), viewport);
        if self.hud_preview_key == Some(key) {
            return;
        }
        self.hud_preview_key = Some(key);
        self.hud_preview = if p.hud {
            hud::preview(key.0, key.1, key.2).and_then(|preview|
                hud_preview_handle(preview, viewport))
        } else { None };
    }
    fn ui_snapshot(&self) -> ui::Snapshot {
        let p = &self.profiles[self.selected];
        let mut capture_detail = None;
        let session = if self.stopping {
            capture_detail = Some("Retirada solicitada. Frost está liberando la captura; espera antes de iniciar otra. Si tarda, puedes cerrar Frost sin cerrar el juego.".into());
            ui::Session::Stopping
        } else if let Some((start, demo, _, _)) = self.countdown {
            ui::Session::Waiting {
                remaining: frost_ui::DELAY
                    .as_secs()
                    .saturating_sub(start.elapsed().as_secs()),
                demo,
            }
        } else if let Some(live) = &self.live {
            if live.attached {
                let (session, detail) =
                    capture_status::from_stats(self.stats, self.capture_freshness.stale());
                capture_detail = detail;
                session
            } else {
                let status = match self.stats.output {
                    Some(res) if res != live.plan.output => {
                        format!("Sin escalar · {res} (límite de salida)")
                    }
                    _ => format!("Visor · {}", live.plan.output),
                };
                ui::Session::Running(status)
            }
        } else if let Some(error) = &self.error {
            capture_detail = Some(error.chars().take(180).collect());
            ui::Session::Failed(error.chars().take(80).collect())
        } else {
            ui::Session::Idle
        };
        let capture_suspended =
            matches!(session, ui::Session::Suspended(_) | ui::Session::Stopping);
        let filter = match p.scale {
            v if v == SCALE[1] => ui::Filter::Nearest,
            v if v == SCALE[2] => ui::Filter::Integer,
            v if v == SCALE[3] => ui::Filter::Bilinear,
            v if v == SCALE[4] => ui::Filter::Lanczos3,
            v if v == SCALE[5] => ui::Filter::Scale2x,
            _ if p.source == SOURCE[0] => ui::Filter::AutoFit,
            _ => ui::Filter::Off,
        };
        let live = self.live.as_ref();
        let diagnostics = (self.tab == ui::Tab::Stats && self.diagnostics_open)
            .then(|| diagnostics_ui::details(self.stats, live.is_some(), capture_suspended));
        let comparison = (self.tab == ui::Tab::Stats && self.diagnostics_open).then(|| {
            diagnostics_ui::comparison(
                self.baseline,
                self.stats,
                live.is_some_and(|l| l.attached),
                live.is_some_and(|l| l.interpolate),
                capture_suspended,
                self.stats.processing,
            )
        });
        ui::Snapshot {
            tab: self.tab,
            focus: self.focus_key,
            diagnostics_open: self.diagnostics_open,
            diagnostics,
            comparison,
            baseline_saved: self.baseline.is_some(),
            can_save_baseline: self.current_baseline().is_some(),
            hud_details: self.hud_details,
            hud_preview_detail: self.hud_preview_detail,
            reduced_motion: self.reduced_motion,
            transition_progress: self.transition_progress,
            shortcut: self.shortcut.clone(),
            profiles: self.profiles.iter().map(|p| p.name.clone()).collect(),
            selected: self.selected,
            program: p.program.clone(),
            confirming: self.removing,
            storage: self.store.status(),
            rule: p.rule,
            automatic: self.profiles[0].automatic,
            available: IDENTITY_READER.is_some(),
            can_add: self.profiles.len() < settings::LIMIT,
            output: if p.source == SOURCE[1] {
                ui::Output::Demo
            } else {
                ui::Output::Window
            },
            generation: match p.generation() {
                Selection::Off => ui::Generation::Off,
                Selection::X2 => ui::Generation::Optical,
                Selection::X3 => ui::Generation::X3,
                Selection::X4 => ui::Generation::X4,
                Selection::Adaptive => ui::Generation::Adaptive,
            },
            pace_limit: p.pace_limit,
            adaptive_target: p.adaptive_target,
            generation_policy: p.generation_policy,
            target_window: self.target_window.clone(),
            gpu: self.gpu.clone(),
            gpu_storage: self.store.gpu_status(),
            gpu_active: match live {
                None => "Generación · sin sesión".into(),
                Some(_) if self.stats.native_passthrough => "Generación · no aplicada".into(),
                Some(_) if self.stats.generation_fallback.is_some() => "Generación · solo originales".into(),
                Some(live) if !live.interpolate => "Generación · desactivada".into(),
                Some(_) => match self.stats.fg_device {
                    Some(key) => format!("GPU de generación abierta · {}", self.gpu.device_label(key)),
                    None => "Generación · GPU aún no confirmada".into(),
                },
            },
            gpu_scaling: match live {
                None => "Escalado · sin sesión".into(),
                Some(_) if capture_suspended => "Escalado · en pausa".into(),
                Some(_) if self.stats.output.is_none() => "Escalado · esperando salida".into(),
                Some(_) => match (self.stats.effective_filter, self.stats.scaling_device) {
                    (_, Some(key)) => format!("Escalado Vulkan copiado · {}", self.gpu.device_label(key)),
                    (Some(crate::scale::Filter::Native), None) => "Escalado · no necesario".into(),
                    (Some(_), None) => self.stats.scaling_fallback
                        .map_or_else(|| "Escalado · CPU".into(), |reason| format!("Escalado · CPU ({reason})")),
                    (None, None) => "Escalado · backend aún no confirmado".into(),
                },
            },
            active_mode: if live.is_some() && self.stats.native_passthrough {
                Some("Sin captura · sin FG · HUD no visible".into())
            } else if live.is_some() && self.stats.generation_fallback.is_some() {
                Some("Solo originales (sin FG)".into())
            } else {
                self.active_launch.map(Launch::label)
            },
            capture_detail,
            native_passthrough: live.is_some() && self.stats.native_passthrough,
            input: if p.source == SOURCE[1] {
                if p.resolution == Resolution::HD {
                    ui::Input::Hd
                } else {
                    ui::Input::Small
                }
            } else {
                match p.processing_percent {
                    Some(100) => ui::Input::Native,
                    Some(85) => ui::Input::Ultra,
                    Some(75) => ui::Input::Quality,
                    Some(67) => ui::Input::Balanced,
                    Some(50) => ui::Input::Fast,
                    _ if p.resolution == Resolution::HD => ui::Input::Hd,
                    _ => ui::Input::Small,
                }
            },
            effective_processing: self
                .live
                .as_ref()
                .and(self.stats.processing)
                .map(|res| res.to_string()),
            processing_limit: if cfg!(feature = "large-output-experimental") {
                if p.generation() == Selection::Off {
                    "Salida experimental: monitor activo y memoria disponible.".into()
                } else {
                    "FG experimental según GPU y memoria. Salida según monitor y transporte.".into()
                }
            } else {
                format!(
                    "Límite actual del motor: {}.",
                    crate::scale::Scaler::CLIENT_LIMIT
                )
            },
            large_output: cfg!(feature = "large-output-experimental"),
            effective_capture: self
                .live
                .as_ref()
                .and(self.stats.capture_size)
                .map(|res| res.to_string()),
            effective_output: self
                .live
                .as_ref()
                .and(self.stats.output)
                .map(|res| res.to_string()),
            filter,
            size: if p.mode == MODE[1] {
                ui::SizeMode::Custom
            } else {
                ui::SizeMode::Auto
            },
            quarters: p.factor,
            max_quarters: p.limit(),
            planned_output: p.plan().output.to_string(),
            effective_filter: self
                .live
                .as_ref()
                .and(self.stats.effective_filter)
                .map(|filter| filter.to_string()),
            start_error: p.start_error().or_else(|| {
                if self.legacy_gpu_harness() || self.auto_requested() {
                    None
                } else {
                    gpu_stage(
                        self.gpu.choice,
                        p.generation() != Selection::Off,
                        p.source == SOURCE[0],
                        p.plan(),
                    ).and_then(|stage| self.gpu.launch_pin_for(stage).err())
                }
            }),
            scaling_error: p.scaling_error(),
            hud: p.hud,
            hud_config: p.hud_config,
            hud_availability: self.meter.availability(),
            hud_preview: self.hud_preview.clone(),
            hud_preview_viewport: self.hud_preview_key.map(|key| key.2),
            metrics: METRICS
                .iter()
                .enumerate()
                .map(|(i, label)| ui::Metric {
                    label: (*label).into(),
                    enabled: p.metrics[i],
                    value: Some(if live.is_some() && self.stats.native_passthrough && matches!(i, 0..=5 | 11) {
                        if i == 1 { "0".into() } else { "N/D".into() }
                    } else if capture_suspended && matches!(i, 0..=5 | 11) {
                        "En pausa".into()
                    } else {
                        self.meter.value(
                            i,
                            self.stats,
                            self.live.is_some(),
                            self.live.as_ref().is_some_and(|l| l.interpolate),
                        )
                    }),
                })
                .collect(),
            session,
        }
    }

    fn panel_message(&self, event: ui::Event) -> Option<Message> {
        use ui::Event as E;
        Some(match event {
            E::Primary | E::Escape => {
                if event == E::Escape && self.target_editable() && self.target_window.open {
                    return Some(Message::WindowToggle);
                }
                if self.removing && event == E::Escape {
                    return Some(Message::Confirm(false));
                }
                match self.ui_snapshot().action(&event)? {
                    ui::Action::Start => Message::Start,
                    ui::Action::Cancel => Message::Cancel,
                    ui::Action::Stop => Message::Stop,
                }
            }
            E::Tab(v) => Message::Tab(v),
            E::FocusCycle(v) => Message::FocusCycle(v),
            E::FocusActivate => Message::FocusActivate,
            E::FocusText(v) => Message::FocusText(v),
            E::Diagnostics(v) => Message::Diagnostics(v),
            E::HudDetails(v) => Message::HudDetails(v),
            E::HudPreviewDetail(v) => Message::HudPreviewDetail(v),
            E::SaveBaseline => Message::SaveBaseline,
            E::ClearBaseline => Message::ClearBaseline,
            E::ReduceMotion(v) => Message::ReduceMotion(v),
            E::Authorize(v) => Message::Authorize(v),
            E::Preferred(v) => Message::Preferred(v),
            E::WindowToggle => Message::WindowToggle,
            E::WindowRefresh => Message::WindowRefresh,
            E::WindowAutomatic => Message::WindowAutomatic,
            E::WindowSelected(key) => Message::WindowSelected(key),
            E::GpuRefresh => Message::GpuRefresh,
            E::GpuSelected(choice) => Message::GpuSelected(choice),
            E::Rule(v) => Message::Rule(v),
            E::Automatic(v) => Message::Automatic(v),
            E::NextProfile => Message::Select((self.selected + 1) % self.profiles.len()),
            E::Select(i) => Message::Select(i),
            E::Add => Message::Add,
            E::Name(v) => Message::Name(v),
            E::Program(v) => Message::Program(v),
            E::Confirm(v) => Message::Confirm(v),
            E::Delete => Message::Delete,
            E::Output(v) => Message::Source(match v {
                ui::Output::Window => SOURCE[0],
                ui::Output::Demo => SOURCE[1],
            }),
            E::Generation(v) => Message::Generation(match v {
                ui::Generation::Off => OFF,
                ui::Generation::Optical => FG[1],
                ui::Generation::X3 => FG[2],
                ui::Generation::X4 => FG[3],
                ui::Generation::Adaptive => FG[4],
            }),
            E::PaceLimit(v) => Message::PaceLimit(v),
            E::AdaptiveTarget(v) => Message::AdaptiveTarget(v),
            E::Policy(v) => Message::Policy(v),
            E::Filter(v) => Message::Scale(match v {
                ui::Filter::Off | ui::Filter::AutoFit => OFF,
                ui::Filter::Nearest => SCALE[1],
                ui::Filter::Integer => SCALE[2],
                ui::Filter::Bilinear => SCALE[3],
                ui::Filter::Lanczos3 => SCALE[4],
                ui::Filter::Scale2x => SCALE[5],
            }),
            E::Size(v) => Message::Mode(match v {
                ui::SizeMode::Auto => MODE[0],
                ui::SizeMode::Custom => MODE[1],
            }),
            E::Input(v) => match v {
                ui::Input::Native => Message::ProcessingPercent(100),
                ui::Input::Ultra => Message::ProcessingPercent(85),
                ui::Input::Quality => Message::ProcessingPercent(75),
                ui::Input::Balanced => Message::ProcessingPercent(67),
                ui::Input::Fast => Message::ProcessingPercent(50),
                ui::Input::Small => Message::Resolution(Resolution::SD),
                ui::Input::Hd => Message::Resolution(Resolution::HD),
            },
            E::Factor(q) => Message::Factor(q),
            E::Hud(v) => Message::Hud(v),
            E::HudPreset(v) => Message::HudPreset(v),
            E::HudPosition(v) => Message::HudPosition(v),
            E::HudScale(v) => Message::HudScale(v),
            E::HudOpacity(v) => Message::HudOpacity(v),
            E::HudMetric(id, v) => Message::HudMetric(id, v),
            E::HudGraphs(v) => Message::HudGraphs(v),
            E::Metric(i, v) => Message::Metric(i, v),
        })
    }

    fn view(&self) -> Element<'_, Message> {
        ui::view(self.ui_snapshot()).map(Message::Panel)
    }
}
// A small mock viewport, no game pixels, proportional placement and scale.
fn hud_preview_handle(preview: hud::Preview, viewport: (u32,u32))
    -> Option<(iced::widget::image::Handle, iced::widget::image::Handle)>
{
    let (vw, vh) = viewport;
    let r = preview.rect;
    if vw == 0 || vh == 0 || r.width == 0 || r.height == 0
        || r.x.checked_add(r.width)? > vw || r.y.checked_add(r.height)? > vh
        || preview.rgba.len() != (r.width as usize).checked_mul(r.height as usize)?.checked_mul(4)? {
        return None;
    }
    let factor = (480.0 / f64::from(vw)).min(270.0 / f64::from(vh));
    let w = (f64::from(vw)*factor).round().max(1.0) as u32;
    let h = (f64::from(vh)*factor).round().max(1.0) as u32;
    let mut image = Vec::with_capacity((w*h*4) as usize);
    for y in 0..h {
        for x in 0..w {
            let ox = (u64::from(x)*u64::from(vw)/u64::from(w)) as u32;
            let oy = (u64::from(y)*u64::from(vh)/u64::from(h)) as u32;
            let bg = if (x/24 + y/24) % 2 == 0 { 44u16 } else { 51u16 };
            if ox >= r.x && oy >= r.y && ox < r.x+r.width && oy < r.y+r.height {
                let i = (((oy-r.y)*r.width + ox-r.x)*4) as usize;
                let pixel = &preview.rgba[i..i+4];
                let alpha = u16::from(pixel[3]);
                for c in &pixel[..3] {
                    image.push(((u16::from(*c)*alpha+bg*(255-alpha)+127)/255) as u8);
                }
            } else { image.extend_from_slice(&[bg as u8;3]); }
            image.push(255);
        }
    }
    // The close-up is the original panel raster, not a second render.
    let overview = iced::widget::image::Handle::from_rgba(w,h,image);
    let detail = iced::widget::image::Handle::from_rgba(r.width,r.height,preview.rgba);
    Some((overview, detail))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preview_cache_only_changes_on_preview_key() {
        let mut app = App::new();
        app.update(Message::Tab(ui::Tab::Stats));
        app.update(Message::HudPreset(hud_layout::Preset::Custom));
        assert!(app.hud_preview.is_some());
        let key = app.hud_preview_key;
        let handle = app.hud_preview.clone();
        app.refresh_hud_preview();
        assert_eq!(app.hud_preview_key, key);
        assert!(app.hud_preview == handle, "cache must reuse both Iced image handles");
        assert!(app.hud_preview_detail, "the readable detail is visible by default");
        app.update(Message::HudPreviewDetail(false));
        assert!(!app.hud_preview_detail);
        assert!(app.hud_preview == handle, "collapsing detail must not rerender");
        app.update(Message::HudPreviewDetail(true));
        assert!(app.hud_preview_detail);
        assert!(app.hud_preview == handle, "reopening detail must not rerender");
        app.update(Message::HudMetric(hud_layout::MetricId::Ram, true));
        assert_ne!(app.hud_preview_key, key);
        let changed = app.hud_preview_key;
        app.update(Message::Tab(ui::Tab::Home));
        assert_eq!(app.hud_preview_key, changed);
        app.update(Message::HudPreset(hud_layout::Preset::Fps));
        assert_eq!(app.hud_preview_key, changed);
        app.update(Message::Tab(ui::Tab::Stats));
        assert_ne!(app.hud_preview_key, changed);
    }
    fn app_with_fixture_adapter() -> App {
        let mut app = App::new();
        app.gpu.inventory = gpu_choice::Inventory::ready(
            vec![gpu_choice::AdapterEntry::new(
                frost_vulkan_demo::adapters::DeviceKey {
                    device_uuid: [1; 16],
                    driver_uuid: [2; 16],
                },
                "GPU de prueba".into(),
                "controlador de prueba".into(),
            )],
            Vec::new(),
        );
        app
    }

    #[test]
    fn window_picker_controller_locked_during_session() {
        let mut app = App::new();
        app.update(Message::WindowToggle);
        assert!(app.target_window.open && app.target_window.refreshing());
        assert_eq!(
            app.panel_message(ui::Event::Escape).map(|event| matches!(event, Message::WindowToggle)),
            Some(true),
        );
        app.update(Message::WindowToggle);
        assert!(!app.target_window.open);
        // No real X11 or GPU work: set only the session state.
        app.countdown = Some((Instant::now(), false, false, Plan::native(Resolution::SD)));
        app.update(Message::WindowToggle);
        assert!(!app.target_window.open);
        app.update(Message::Cancel);
        assert!(app.countdown.is_none());
        app.update(Message::WindowToggle);
        assert!(app.target_window.open);
        app.update(Message::Source(SOURCE[1]));
        assert!(!app.target_window.open);
        app.update(Message::WindowToggle);
        assert!(!app.target_window.open);
    }

    #[test]
    fn gpu_stage_requires_explicit_pin_for_spatial_only_pilot() {
        use crate::scale::{Filter, ProcessingSize};
        let key = frost_vulkan_demo::adapters::DeviceKey {
            device_uuid: [1; 16],
            driver_uuid: [2; 16],
        };
        let pin = Some(gpu_choice::Choice::Pinned(key));
        let auto = Some(gpu_choice::Choice::Automatic);
        let bilinear = Plan::window_processing(ProcessingSize::Percent(50), Filter::Bilinear);
        let unsupported = Plan::window_processing(ProcessingSize::Percent(50), Filter::Lanczos3);
        assert_eq!(gpu_stage(pin, true, true, bilinear), Some(gpu_choice::Stage::Optical));
        assert_eq!(gpu_stage(auto, false, true, bilinear), None);
        assert_eq!(gpu_stage(pin, false, false, bilinear), None);
        assert_eq!(gpu_stage(pin, false, true, unsupported), None);
        assert_eq!(
            gpu_stage(pin, false, true, bilinear),
            cfg!(feature = "gpu-scaling-experimental").then_some(gpu_choice::Stage::Spatial),
        );
    }

    #[test]
    fn unavailable_gpu_refuses_fg_but_not_cpu_scaling() {
        let mut app = App::new();
        app.gpu.inventory = gpu_choice::Inventory::ready(Vec::new(), Vec::new());
        assert!(app.ui_snapshot().start_error.is_some());
        app.update(Message::Start);
        assert!(app.countdown.is_none());
        app.update(Message::Generation(OFF));
        assert!(app.ui_snapshot().start_error.is_none());
        app.update(Message::Start);
        assert!(app.countdown.is_some());
        app.update(Message::Cancel);
    }

    #[test]
    fn gpu_choice_locked_until_countdown_cancelled() {
        let mut app = app_with_fixture_adapter();
        let key = app.gpu.inventory.entries()[0].key;
        let choice = gpu_choice::Choice::Pinned(key);
        app.update(Message::Start);
        assert!(app.countdown.is_some());
        app.update(Message::GpuSelected(choice));
        assert_eq!(app.gpu.choice, Some(gpu_choice::Choice::Automatic));
        app.update(Message::GpuRefresh);
        assert!(!app.gpu.refreshing());
        app.update(Message::Cancel);
        app.update(Message::GpuSelected(choice));
        assert_eq!(app.gpu.choice, Some(choice));
        app.update(Message::GpuRefresh);
        assert!(app.gpu.refreshing());
    }

    #[test]
    fn stop_does_not_block_ui_or_allow_overlapping_sessions() {
        let mut a = app_with_fixture_adapter();
        a.update(Message::Select(1)); // Next Start may arm Demo, never capture here.
        let (live, release) = Live::blocked_worker_for_test();
        a.live = Some(live);
        a.active_launch = Some(Launch::Legacy { interpolate: true });
        let before = Instant::now();
        a.update(Message::Stop);
        assert!(before.elapsed() < Duration::from_secs(1));
        assert!(a.stopping && a.live.is_some());
        assert!(!a.live.as_ref().unwrap().finished());
        assert_eq!(a.ui_snapshot().session, ui::Session::Stopping);
        assert!(a.panel_message(ui::Event::Primary).is_none());
        assert!(matches!(
            a.panel_message(ui::Event::Escape),
            Some(Message::Stop)
        ));
        a.update(Message::Start);
        a.update(Message::Tick(Instant::now()));
        assert!(a.countdown.is_none() && a.stopping);
        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while a.live.is_some() && Instant::now() < deadline {
            a.update(Message::Tick(Instant::now()));
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(a.live.is_none() && !a.stopping && a.error.is_none());
        assert!(matches!(a.ui_snapshot().session, ui::Session::Idle));
        a.update(Message::Start);
        assert!(a.countdown.is_some());
        a.update(Message::Cancel);
    }

    #[test]
    fn hotkey_routes_once_without_opening_a_portal_or_capturing() {
        let mut a = app_with_fixture_adapter();
        a.update(Message::Select(1)); // Demo snapshots its own source.
        a.update(Message::Authorize(true));
        assert!(a.shortcut.requested);
        assert!(a.countdown.is_none());
        a.update(Message::Shortcut((1, hotkey::Signal::Down)));
        assert!(a.countdown.is_none()); // Before permission, never start.
        a.update(Message::Shortcut((1, hotkey::Signal::Bound("Test".into()))));
        a.update(Message::Shortcut((1, hotkey::Signal::Down)));
        assert!(a.countdown.is_some() && a.focus.is_none());
        a.update(Message::Shortcut((1, hotkey::Signal::Down)));
        assert!(a.countdown.is_some()); // Holding the chord must not cancel.
        a.update(Message::Shortcut((1, hotkey::Signal::Up)));
        a.update(Message::Shortcut((1, hotkey::Signal::Down)));
        assert!(a.countdown.is_none() && a.live.is_none());
        a.update(Message::Authorize(false));
        a.update(Message::Shortcut((1, hotkey::Signal::Down)));
        assert!(a.countdown.is_none()); // Retired session cannot start.
        a.update(Message::Panel(ui::Event::Primary));
        assert!(a.countdown.is_some()); // Local fallback still works.
        a.update(Message::Cancel);
    }

    #[test]
    fn panel_automatic_selection_requires_valid_focus() {
        use profile_match::Rule;
        let mut a = app_with_fixture_adapter();
        a.update(Message::Add);
        a.update(Message::Program("game".into()));
        a.update(Message::Rule(Rule::Executable));
        a.update(Message::Generation(OFF));
        a.update(Message::Hud(true));
        a.update(Message::Select(0));
        a.update(Message::Automatic(true));
        assert!(a.ui_snapshot().available);
        assert!(a.auto_requested() && a.countdown.is_none() && a.live.is_none());
        assert!(a.resolve_profile(None).is_err());
        assert_eq!(a.selected, 0);
        assert!(a.live.is_none() && a.focus.is_none());
        let (launch, _) = a
            .resolve_profile(Some((Some("/opt/game".into()), None)))
            .unwrap();
        assert!(!launch.interpolate() && a.ui_snapshot().hud);
        assert_eq!(a.selected, 2);
        a.update(Message::Stop);
        assert_eq!(a.selected, 0);
        a.update(Message::Select(2));
        assert!(!a.auto_requested());
        a.update(Message::Select(0));
        a.update(Message::Start);
        assert!(a.auto_pending && a.focus.is_some());
        a.update(Message::Cancel);
        assert!(!a.auto_pending && a.focus.is_none());
    }
    #[test]
    fn panel_ambiguous_profiles_use_global() {
        let mut a = app_with_fixture_adapter();
        for _ in 0..2 {
            a.update(Message::Add);
            a.update(Message::Program("Game".into()));
            a.update(Message::Rule(profile_match::Rule::Class));
        }
        a.update(Message::Select(0));
        a.resolve_profile(Some((None, Some("Game".into()))))
            .unwrap();
        assert_eq!(a.selected, 0);
    }

    #[test]
    fn panel_routes_preferences_and_hud() {
        use ui::Event as E;
        let mut a = app_with_fixture_adapter();
        for event in [
            E::Add,
            E::Name("Prueba".into()),
            E::Program("juego".into()),
            E::Output(ui::Output::Demo),
            E::Input(ui::Input::Hd),
            E::Filter(ui::Filter::Bilinear),
            E::Size(ui::SizeMode::Custom),
            E::Factor(5),
            E::Generation(ui::Generation::Off),
            E::Hud(true),
            E::Metric(0, false),
        ] {
            a.update(Message::Panel(event));
        }
        let s = a.ui_snapshot();
        assert_eq!(s.profiles[s.selected], "Prueba");
        assert_eq!(s.program, "juego");
        assert_eq!(s.planned_output, "1600 × 900");
        assert_eq!(s.generation, ui::Generation::Off);
        assert!(s.hud && !s.metrics[0].enabled);
        a.update(Message::Panel(E::Confirm(true)));
        a.update(Message::Panel(E::Escape));
        assert!(!a.removing);
        a.update(Message::Panel(E::NextProfile));
        assert_eq!(a.selected, 0);
    }

    #[test]
    fn panel_keeps_start_target_and_cancels_deadline() {
        use ui::Event as E;
        let mut a = app_with_fixture_adapter();
        a.update(Message::Panel(E::Primary));
        assert!(a.focus.is_some());
        a.update(Message::Panel(E::Select(1)));
        assert!(matches!(
            a.ui_snapshot().session,
            ui::Session::Waiting { demo: false, .. }
        ));
        a.update(Message::Panel(E::Escape));
        assert!(a.focus.is_none() && a.countdown.is_none());
        a.update(Message::Panel(E::Primary));
        assert!(a.focus.is_none());
        assert!(matches!(
            a.ui_snapshot().session,
            ui::Session::Waiting { demo: true, .. }
        ));
        a.update(Message::Panel(E::Primary));
        assert!(a.countdown.is_none());
    }
    #[test]
    fn profiles_are_independent() {
        let mut a = app_with_fixture_adapter();
        a.update(Message::Add);
        a.update(Message::Name("Test".into()));
        a.update(Message::Program("game".into()));
        a.update(Message::Hud(true));
        a.update(Message::Metric(0, false));
        assert_eq!(a.profiles[2].name, "Test");
        assert_eq!(a.profiles[2].program, "game");
        assert!(!a.profiles[0].hud);
        assert!(a.profiles[0].metrics[0]);
        a.update(Message::Confirm(true));
        a.update(Message::Delete);
        assert_eq!(a.profiles.len(), 2);
        assert_eq!(a.selected, 0);
        a.update(Message::Confirm(true));
        a.update(Message::Delete);
        assert_eq!(a.profiles.len(), 2);
    }
    #[test]
    fn advanced_generation_snapshots_real_launch_and_rejects_demo() {
        use crate::live::GenerationMode;
        let mut a = app_with_fixture_adapter();
        for (ui_mode, expected) in [
            (ui::Generation::X3, GenerationMode::X3),
            (ui::Generation::X4, GenerationMode::X4),
            (
                ui::Generation::Adaptive,
                GenerationMode::Adaptive { target_fps: 60 },
            ),
        ] {
            a.update(Message::Panel(ui::Event::Generation(ui_mode)));
            a.update(Message::Panel(ui::Event::PaceLimit(
                Rate::from_u16(144).unwrap(),
            )));
            a.update(Message::Panel(ui::Event::AdaptiveTarget(
                Rate::from_u16(60).unwrap(),
            )));
            a.update(Message::Start);
            let Some(Launch::Paced(options)) = a.pending_launch else {
                panic!("real paced launch required")
            };
            assert_eq!(options.mode, expected);
            assert_eq!(
                options.refresh_hz,
                if ui_mode == ui::Generation::Adaptive {
                    60
                } else {
                    144
                }
            );
            a.update(Message::Generation(OFF));
            assert!(matches!(a.pending_launch, Some(Launch::Paced(_))));
            a.update(Message::Cancel);
            assert!(a.pending_launch.is_none() && a.live.is_none());
        }
        a.update(Message::Panel(ui::Event::Generation(
            ui::Generation::Adaptive,
        )));
        a.update(Message::Panel(ui::Event::Output(ui::Output::Demo)));
        assert!(a.ui_snapshot().action(&ui::Event::Primary).is_none());
        a.update(Message::Start);
        assert!(a.countdown.is_none() && a.live.is_none());
        a.update(Message::Generation(FG[1]));
        a.update(Message::Start);
        assert!(matches!(
            a.pending_launch,
            Some(Launch::Legacy { interpolate: true })
        ));
        a.update(Message::Cancel);
    }

    #[test]
    fn cpu_scalers_route_without_silent_substitution() {
        use crate::scale::Filter as EngineFilter;
        let mut a = app_with_fixture_adapter();
        a.update(Message::Panel(ui::Event::Output(ui::Output::Demo)));
        a.update(Message::Panel(ui::Event::Filter(ui::Filter::Lanczos3)));
        assert_eq!(
            a.profiles[0].plan().effective_filter(),
            EngineFilter::Lanczos3
        );
        assert_eq!(a.ui_snapshot().filter, ui::Filter::Lanczos3);
        a.update(Message::Panel(ui::Event::Filter(ui::Filter::Scale2x)));
        let plan = a.profiles[0].plan();
        assert_eq!(plan.effective_filter(), EngineFilter::Scale2x);
        assert_eq!(plan.output, Resolution::HD);
        assert!(!a.profiles[0].custom());
        a.update(Message::Panel(ui::Event::Input(ui::Input::Hd)));
        assert!(a.profiles[0].start_error().is_some());
        assert!(a.ui_snapshot().action(&ui::Event::Primary).is_none());
        a.update(Message::Start);
        assert!(a.countdown.is_none() && a.live.is_none());
        a.update(Message::Panel(ui::Event::Output(ui::Output::Window)));
        assert!(a.profiles[0].start_error().is_none());
        // The focused window may be QHD (exact HD doubling) even though the
        // Demo viewer is limited to 1080p. An integer filter request at HD
        // cannot be erased by the Demo's FHD bound either.
        assert_eq!(
            a.profiles[0].plan().effective_filter(),
            EngineFilter::Scale2x
        );
        a.update(Message::Panel(ui::Event::Filter(ui::Filter::Integer)));
        assert_eq!(
            a.profiles[0].plan().effective_filter(),
            EngineFilter::Integer
        );
    }

    #[test]
    fn scale_constraints() {
        let mut a = app_with_fixture_adapter();
        a.update(Message::Mode(MODE[1]));
        assert!(!a.profiles[0].custom());
        a.update(Message::Scale(SCALE[3]));
        a.update(Message::Mode(MODE[1]));
        a.update(Message::Factor(11));
        assert_eq!(a.profiles[0].factor, 11);
        a.update(Message::Scale(SCALE[2]));
        assert_eq!(a.profiles[0].factor, 8);
    }
    #[test]
    fn cancel_ignores_late_tick() {
        let mut app = app_with_fixture_adapter();
        app.update(Message::Start);
        assert!(app.focus.is_some());
        assert!(app.countdown.is_some());
        app.update(Message::Cancel);
        app.update(Message::Tick(Instant::now() + Duration::from_secs(6)));
        assert!(app.countdown.is_none() && app.live.is_none() && app.focus.is_none());
    }

    #[test]
    fn start_snapshots_source_and_waits() {
        let mut app = app_with_fixture_adapter();
        app.update(Message::Source(SOURCE[1]));
        app.update(Message::Start);
        let (start, demo, fg, plan) = app.countdown.unwrap();
        assert!(demo && fg);
        assert_eq!(plan, Plan::native(Resolution::SD));
        app.update(Message::Resolution(Resolution::HD));
        app.update(Message::Source(SOURCE[0]));
        app.update(Message::Tick(start + Duration::from_millis(4999)));
        assert_eq!(
            app.countdown,
            Some((start, true, true, Plan::native(Resolution::SD)))
        );
        assert!(app.live.is_none());
        app.update(Message::Stop);
        assert!(app.countdown.is_none());
    }
    #[test]
    fn hud_switches_and_selection() {
        let mut app = app_with_fixture_adapter();
        assert!(app.panel(Resolution::SD, true).is_none());
        app.update(Message::Hud(true));
        assert!(app.panel(Resolution::SD, true).is_some());
        for i in 0..hud::COUNT {
            app.update(Message::Metric(i, false));
        }
        assert!(app.panel(Resolution::SD, true).is_some()); // Mandatory authentic/copy metrics remain.
        app.update(Message::Metric(7, true));
        assert!(app.panel(Resolution::SD, true).is_some());
        app.update(Message::Hud(false));
        assert!(app.panel(Resolution::SD, true).is_none());
    }

    #[test]
    #[ignore = "requiere un servidor X11 virtual aislado"]
    fn virtual_hud() {
        assert_eq!(std::env::var("FROST_VIRTUAL_TEST").as_deref(), Ok("1"));
        let mut app = app_with_fixture_adapter();
        app.update(Message::Select(1));
        app.update(Message::Generation(OFF));
        assert_eq!(app.profiles[1].source, SOURCE[1]);
        app.update(Message::Start);
        app.update(Message::Tick(Instant::now() + frost_ui::DELAY));
        let sample = |app: &mut App| {
            let start = Instant::now();
            let count = app.stats.source;
            while app.stats.source < count + 5 {
                std::thread::sleep(Duration::from_millis(20));
                app.update(Message::Tick(Instant::now()));
                assert!(
                    app.live.is_some() && start.elapsed() < Duration::from_secs(3),
                    "{:?}",
                    app.error
                );
            }
            app.update(Message::Sample(Instant::now(), hud::System::local()));
        };
        sample(&mut app);
        assert_eq!(app.stats.output, Some(Resolution::HD));
        assert!(app.stats.checked_hud >= 3);
        app.update(Message::Hud(false));
        sample(&mut app);
        let before = app.stats.checked_hud;
        sample(&mut app);
        assert_eq!(before, app.stats.checked_hud);
        app.update(Message::Hud(true));
        for i in 0..hud::COUNT {
            app.update(Message::Metric(i, i == 7));
        }
        sample(&mut app);
        assert!(app.stats.checked_hud > before);
        app.update(Message::Stop);
        let stop_deadline = Instant::now() + Duration::from_secs(3);
        while app.live.is_some() && Instant::now() < stop_deadline {
            app.update(Message::Tick(Instant::now()));
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(app.live.is_none() && !app.stopping);
        println!("HUD activado, desactivado y solo GPU: {:?}", app.stats);

        // Independent comparison against a clean source with a known color.
        for res in [Resolution::SD, Resolution::HD] {
            let mut view = windows::Preview::new(res, true).unwrap();
            let input = vec![42; res.pixels() * 3];
            let panel = app.panel(res, false).unwrap();
            view.present_with_hud(&input, Some(&panel)).unwrap();
            let image = view.read_rgba().unwrap();
            let changed = image
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|px| px[..3] != [42; 3])
                .count();
            assert!(changed > 1000 && changed < res.pixels() / 10);
            assert!(input.iter().all(|&b| b == 42));
            view.present(&input).unwrap();
            assert!(view
                .read_rgba()
                .unwrap()
                .as_chunks::<4>()
                .0
                .iter()
                .all(|px| px[..3] == [42; 3]));
            println!("{res}: {changed} píxeles de HUD, originales intactos");
        }
    }
    #[test]
    fn scaling_is_snapshotted_at_start() {
        let mut app = app_with_fixture_adapter();
        app.update(Message::Scale(SCALE[3]));
        assert_eq!(
            app.profiles[0].plan(),
            Plan::window_processing(
                crate::scale::ProcessingSize::Percent(50),
                crate::scale::Filter::Bilinear
            )
        );
        app.update(Message::Source(SOURCE[1]));
        assert_eq!(app.profiles[0].plan().output, Resolution::HD);
        app.update(Message::Mode(MODE[1]));
        app.update(Message::Factor(5));
        app.update(Message::Start);
        app.update(Message::Resolution(Resolution::HD));
        let plan = app.countdown.unwrap().3;
        assert_eq!(plan.input, Resolution::SD);
        assert_eq!(
            plan.output,
            Resolution {
                width: 800,
                height: 450
            }
        );
        app.update(Message::Factor(16));
        assert_eq!(app.profiles[0].plan().output, Resolution::FHD);
        app.update(Message::Scale(SCALE[2]));
        assert_eq!(app.profiles[0].plan(), Plan::native(Resolution::HD));
        app.update(Message::Cancel);
    }
}
