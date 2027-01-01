//! Panel de Frost. El controlador conserva los perfiles, el reloj y la sesión.
use crate::hud_layout::{Config as HudConfig, MetricId, Position, Preset};
use crate::{
    cadence_ui::{Rate, Selection, AVAILABLE},
    diagnostics_ui::{Details, Row as DiagnosticRow},
    gpu_choice::{Choice as GpuChoice, State as GpuState},
    hotkey,
    profile_match::Rule,
    overlay::WindowIdentity,
    window_choice::{Inventory as WindowInventory, State as WindowState},
};
use iced::{
    keyboard::{self, key::Named, Key},
    widget::{button, column, container, row, scrollable, text, text_input, Column},
    Alignment, Color, Element, Fill, Length, Theme,
};

macro_rules! options {
 ($name:ident {$($item:ident=>$label:literal),+})=>{
 #[derive(Debug,Clone,Copy,PartialEq,Eq)]
 pub enum $name {$($item),+}
 impl $name {const ALL:&'static[Self]=&[$(Self::$item),+];}
 impl std::fmt::Display for $name {
 fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result{f.write_str(match self{$(Self::$item=>$label),+})}
 }
 };
}
options!(Output{Window=>"X11 / XWayland",Demo=>"Visor de prueba"});
options!(Generation{Off=>"Desactivado",Optical=>"Frost ×2",X3=>"Fijo ×3 (exp.)",X4=>"Fijo ×4 (exp.)",Adaptive=>"Adaptativo (exp.)"});
impl Generation {
    fn selection(self) -> Selection {
        match self {
            Self::Off => Selection::Off,
            Self::Optical => Selection::X2,
            Self::X3 => Selection::X3,
            Self::X4 => Selection::X4,
            Self::Adaptive => Selection::Adaptive,
        }
    }
    fn choices(window: bool) -> Vec<Self> {
        Self::ALL
            .iter()
            .copied()
            .filter(|v| AVAILABLE.supports(v.selection(), window))
            .collect()
    }
}
options!(Filter{Off=>"Sin escalado", AutoFit=>"Automático", Nearest=>"Vecino cercano",Integer=>"Entero",Bilinear=>"Bilineal",Lanczos3=>"Lanczos3 (CPU)",Scale2x=>"Scale2x (CPU)"});
impl Filter {
    fn choices(window: bool) -> Vec<Self> {
        Self::ALL
            .iter()
            .copied()
            .filter(|f| {
                if window {
                    *f != Self::Off
                } else {
                    *f != Self::AutoFit
                }
            })
            .collect()
    }
}
options!(SizeMode{Auto=>"Auto · hasta 2×",Custom=>"Personalizado"});
options!(Input{Small=>"360p",Hd=>"720p",Native=>"Nativa · 100%",Ultra=>"Ultra · 85%",Quality=>"Calidad · 75%",Balanced=>"Equilibrada · 67%",Fast=>"Rápida · 50%"});
impl Input {
    fn choices(window: bool) -> &'static [Self] {
        if window {
            &[
                Self::Native,
                Self::Ultra,
                Self::Quality,
                Self::Balanced,
                Self::Fast,
            ]
        } else {
            &[Self::Small, Self::Hd]
        }
    }
}
options!(Tab{Home=>"Inicio",Stats=>"Estadísticas",Profiles=>"Perfiles",Advanced=>"Avanzado"});
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextField {
    Name,
    Program,
}
impl TextField {
    pub fn id(self) -> &'static str {
        match self {
            Self::Name => "frost-profile-name",
            Self::Program => "frost-profile-program",
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusKey {
    Primary,
    WindowToggle,
    WindowRefresh,
    WindowAutomatic,
    WindowEntry(usize),
    Policy(crate::live::GenerationPolicy),
    Tab(Tab),
    Generation(Generation),
    Gpu(GpuChoice),
    GpuRefresh,
    Filter(Filter),
    Input(Input),
    Output(Output),
    Target(bool),
    Limit(bool),
    Factor(bool),
    Size(SizeMode),
    Hud(bool),
    HudPreset(Preset),
    HudPosition(Position),
    HudScale(bool),
    HudOpacity(bool),
    HudMetric(MetricId),
    HudGraphs,
    Diagnostics,
    HudDetails,
    HudPreviewDetail,
    Metric(usize),
    BaselineSave,
    BaselineClear,
    Profile(usize),
    Add,
    Rule(Rule),
    AutoProfile,
    Text(TextField),
    Delete,
    Confirm(bool),
    Hotkey,
    Preferred(hotkey::Key),
    Motion,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Tab(Tab),
    FocusCycle(bool),
    FocusActivate,
    FocusText(TextField),
    Diagnostics(bool),
    HudDetails(bool),
    HudPreviewDetail(bool),
    SaveBaseline,
    ClearBaseline,
    ReduceMotion(bool),
    Authorize(bool),
    Preferred(hotkey::Key),
    Rule(Rule),
    Automatic(bool),
    Select(usize),
    Add,
    Name(String),
    Program(String),
    Confirm(bool),
    Delete,
    Output(Output),
    Generation(Generation),
    PaceLimit(Rate),
    AdaptiveTarget(Rate),
    Policy(crate::live::GenerationPolicy),
    GpuSelected(GpuChoice),
    GpuRefresh,
    WindowToggle,
    WindowRefresh,
    WindowAutomatic,
    WindowSelected(WindowIdentity),
    Filter(Filter),
    Size(SizeMode),
    Input(Input),
    Factor(u8),
    Hud(bool),
    HudPreset(Preset),
    HudPosition(Position),
    HudScale(u16),
    HudOpacity(u8),
    HudMetric(MetricId, bool),
    HudGraphs(bool),
    Metric(usize, bool),
    Primary,
    Escape,
    NextProfile,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Session {
    Idle,
    Waiting { remaining: u64, demo: bool },
    Running(String),
    Suspended(String),
    Stopping,
    Failed(String),
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Start,
    Cancel,
    Stop,
}

pub struct Metric {
    pub label: String,
    pub value: Option<String>,
    pub enabled: bool,
}
pub struct Snapshot {
    pub tab: Tab,
    pub focus: Option<FocusKey>,
    pub diagnostics_open: bool,
    pub diagnostics: Option<Details>,
    pub comparison: Option<(String, Vec<DiagnosticRow>)>,
    pub baseline_saved: bool,
    pub can_save_baseline: bool,
    pub hud_details: bool,
    pub hud_preview_detail: bool,
    pub reduced_motion: bool,
    pub transition_progress: f32,
    pub shortcut: hotkey::State,
    pub rule: Rule,
    pub automatic: bool,
    pub available: bool,
    pub storage: &'static str,
    pub can_add: bool,
    pub profiles: Vec<String>,
    pub selected: usize,
    pub program: String,
    pub confirming: bool,
    pub output: Output,
    pub generation: Generation,
    pub pace_limit: Rate,
    pub adaptive_target: Rate,
    pub generation_policy: crate::live::GenerationPolicy,
    pub target_window: WindowState<WindowIdentity>,
    pub gpu: GpuState,
    pub gpu_storage: &'static str,
    pub gpu_active: String,
    pub gpu_scaling: String,
    pub active_mode: Option<String>,
    /// Visible reason when the attached overlay has not received fresh data,
    /// lost its target, or otherwise cannot safely present its latest image.
    pub capture_detail: Option<String>,
    /// A native refusal creates no layer or frame samples. Keep it visible
    /// outside the scrolling settings cards on every tab.
    pub native_passthrough: bool,
    pub input: Input,
    pub effective_processing: Option<String>,
    pub effective_capture: Option<String>,
    pub processing_limit: String,
    pub large_output: bool,
    pub effective_output: Option<String>,
    pub filter: Filter,
    pub size: SizeMode,
    pub quarters: u8,
    pub max_quarters: u8,
    pub planned_output: String,
    pub effective_filter: Option<String>,
    pub start_error: Option<&'static str>,
    pub scaling_error: Option<&'static str>,
    pub hud: bool,
    pub hud_config: HudConfig,
    pub hud_availability: crate::hud_layout::Availability,
    pub hud_preview: Option<(iced::widget::image::Handle, iced::widget::image::Handle)>,
    pub hud_preview_viewport: Option<(u32,u32)>,
    pub metrics: Vec<Metric>,
    pub session: Session,
}
impl Snapshot {
    fn gpu_editable(&self) -> bool {
        matches!(self.session, Session::Idle | Session::Failed(_)) && !self.gpu.refreshing()
    }
    fn window_editable(&self) -> bool {
        self.output == Output::Window
            && matches!(self.session, Session::Idle | Session::Failed(_))
            && !self.confirming
    }
    pub fn action(&self, event: &Event) -> Option<Action> {
        match (&self.session, event) {
            (Session::Waiting { .. }, Event::Primary | Event::Escape) => Some(Action::Cancel),
            (Session::Running(_) | Session::Suspended(_), Event::Primary | Event::Escape) => {
                Some(Action::Stop)
            }
            (Session::Stopping, Event::Escape) => Some(Action::Stop),
            (Session::Idle | Session::Failed(_), Event::Primary)
                if !self.confirming && self.start_error.is_none() =>
            {
                Some(Action::Start)
            }
            _ => None,
        }
    }
    pub fn focus_items(&self) -> Vec<(FocusKey, Event)> {
        let mut items = Vec::new();
        if self.action(&Event::Primary).is_some() {
            items.push((FocusKey::Primary, Event::Primary));
        }
        if self.window_editable() {
            items.push((FocusKey::WindowToggle, Event::WindowToggle));
            if self.target_window.open {
                items.push((FocusKey::WindowAutomatic, Event::WindowAutomatic));
                if !self.target_window.refreshing() {
                    items.push((FocusKey::WindowRefresh, Event::WindowRefresh));
                    items.extend(self.target_window.entries().iter().enumerate().map(|(i, entry)| {
                        (FocusKey::WindowEntry(i), Event::WindowSelected(entry.key.clone()))
                    }));
                }
            }
        }
        items.extend(
            Tab::ALL
                .iter()
                .copied()
                .map(|t| (FocusKey::Tab(t), Event::Tab(t))),
        );
        let window = self.output == Output::Window;
        match self.tab {
            Tab::Home => {
                if self.output == Output::Window && self.generation != Generation::Off {
                    for p in [
                        crate::live::GenerationPolicy::PreserveSource,
                        crate::live::GenerationPolicy::MaximizeCopies,
                    ] {
                        items.push((FocusKey::Policy(p), Event::Policy(p)));
                    }
                }

                items.extend(
                    Generation::choices(window)
                        .into_iter()
                        .map(|v| (FocusKey::Generation(v), Event::Generation(v))),
                );
                if window && self.generation == Generation::Adaptive {
                    add_rate_items(&mut items, self.adaptive_target, true);
                }
                items.extend(
                    Filter::choices(window)
                        .into_iter()
                        .map(|v| (FocusKey::Filter(v), Event::Filter(v))),
                );
                items.extend(
                    Input::choices(window)
                        .iter()
                        .copied()
                        .map(|v| (FocusKey::Input(v), Event::Input(v))),
                );
                items.extend(
                    Output::ALL
                        .iter()
                        .copied()
                        .map(|v| (FocusKey::Output(v), Event::Output(v))),
                );
                if self.gpu_editable() {
                    let mut choices = vec![GpuChoice::Automatic];
                    choices.extend(self.gpu.inventory.entries().iter().map(|a| GpuChoice::Pinned(a.key)));
                    items.extend(choices.into_iter().map(|v| (FocusKey::Gpu(v), Event::GpuSelected(v))));
                    items.push((FocusKey::GpuRefresh, Event::GpuRefresh));
                }
            }
            Tab::Stats => {
                items.push((
                    FocusKey::Diagnostics,
                    Event::Diagnostics(!self.diagnostics_open),
                ));
                if self.diagnostics_open {
                    if self.can_save_baseline {
                        items.push((FocusKey::BaselineSave, Event::SaveBaseline));
                    }
                    if self.baseline_saved {
                        items.push((FocusKey::BaselineClear, Event::ClearBaseline));
                    }
                }
                items.extend(
                    Preset::ALL
                        .into_iter().filter(|p| *p != Preset::Custom).chain([Preset::Custom])
                        .map(|p| (FocusKey::HudPreset(p), Event::HudPreset(p))),
                );
                if self.hud {
                    items.push((FocusKey::HudDetails, Event::HudDetails(!self.hud_details)));
                    if self.hud_details {
                        items.extend(
                            Position::ALL
                                .into_iter()
                                .map(|p| (FocusKey::HudPosition(p), Event::HudPosition(p))),
                        );
                        for up in [false, true] {
                            items.push((
                                FocusKey::HudScale(up),
                                Event::HudScale(if up {
                                    self.hud_config.scale_percent.saturating_add(10).min(200)
                                } else {
                                    self.hud_config.scale_percent.saturating_sub(10).max(65)
                                }),
                            ));
                            items.push((
                                FocusKey::HudOpacity(up),
                                Event::HudOpacity(if up {
                                    self.hud_config.opacity_percent.saturating_add(10).min(100)
                                } else {
                                    self.hud_config.opacity_percent.saturating_sub(10).max(20)
                                }),
                            ));
                        }
                    }
                    if self.hud_config.preset == Preset::Custom {
                        items.extend(custom_choices(self.hud_availability).map(|id| (
                            FocusKey::HudMetric(id),
                            Event::HudMetric(id, !self.hud_config.custom.contains(id)),
                        )));
                        items.push((FocusKey::HudGraphs, Event::HudGraphs(!self.hud_config.custom.graphs())));
                    }
                    if self.hud_preview.is_some() {
                        items.push((FocusKey::HudPreviewDetail, Event::HudPreviewDetail(!self.hud_preview_detail)));
                    }
                }
            }
            Tab::Profiles => {
                items.extend(
                    self.profiles
                        .iter()
                        .enumerate()
                        .map(|(i, _)| (FocusKey::Profile(i), Event::Select(i))),
                );
                if self.can_add {
                    items.push((FocusKey::Add, Event::Add));
                }
                if self.selected >= 2 {
                    items.push((
                        FocusKey::Text(TextField::Name),
                        Event::FocusText(TextField::Name),
                    ));
                    items.extend(
                        Rule::ALL
                            .into_iter()
                            .map(|v| (FocusKey::Rule(v), Event::Rule(v))),
                    );
                    if self.rule != Rule::Manual {
                        items.push((
                            FocusKey::Text(TextField::Program),
                            Event::FocusText(TextField::Program),
                        ));
                    }
                    if self.confirming {
                        items.push((FocusKey::Confirm(false), Event::Confirm(false)));
                        items.push((FocusKey::Delete, Event::Delete));
                    } else {
                        items.push((FocusKey::Confirm(true), Event::Confirm(true)));
                    }
                } else if self.selected == 0 && window && self.available {
                    items.push((FocusKey::AutoProfile, Event::Automatic(!self.automatic)));
                }
            }
            Tab::Advanced => {
                if window && matches!(self.generation, Generation::X3 | Generation::X4) {
                    add_rate_items(&mut items, self.pace_limit, false);
                }
                if !window && !matches!(self.filter, Filter::Off | Filter::Scale2x) {
                    items.extend(
                        SizeMode::ALL
                            .iter()
                            .copied()
                            .map(|v| (FocusKey::Size(v), Event::Size(v))),
                    );
                    if let Some((q, max, step)) = self.factor() {
                        if q > 4 {
                            items.push((FocusKey::Factor(false), Event::Factor(q - step)));
                        }
                        if q < max {
                            items.push((FocusKey::Factor(true), Event::Factor(q + step)));
                        }
                    }
                }
                items.push((FocusKey::Hotkey, Event::Authorize(!self.shortcut.requested)));
                if !self.shortcut.requested {
                    items.extend(
                        hotkey::Key::ALL
                            .into_iter()
                            .map(|v| (FocusKey::Preferred(v), Event::Preferred(v))),
                    );
                }
                items.push((FocusKey::Motion, Event::ReduceMotion(!self.reduced_motion)));
            }
        }
        items
    }
    fn factor(&self) -> Option<(u8, u8, u8)> {
        if self.output != Output::Demo
            || matches!(self.filter, Filter::Off | Filter::Scale2x)
            || self.size != SizeMode::Custom
        {
            return None;
        }
        let step = if self.filter == Filter::Integer { 4 } else { 1 };
        let max = self.max_quarters / step * step;
        (max > 4).then(|| (self.quarters.clamp(4, max) / step * step, max, step))
    }
}
pub fn shortcuts() -> iced::Subscription<Event> {
    keyboard::listen().filter_map(shortcut)
}
pub fn shortcut(event: keyboard::Event) -> Option<Event> {
    let keyboard::Event::KeyPressed {
        key,
        modifiers,
        repeat: false,
        ..
    } = event
    else {
        return None;
    };
    match key.as_ref() {
        Key::Named(Named::Escape) => Some(Event::Escape),
        Key::Named(Named::Tab) => Some(Event::FocusCycle(modifiers.shift())),
        Key::Named(Named::Enter) if modifiers.control() => Some(Event::Primary),
        Key::Named(Named::Enter) | Key::Named(Named::Space) => Some(Event::FocusActivate),
        Key::Character("n") if modifiers.control() => Some(Event::Add),
        Key::Character("p") if modifiers.control() => Some(Event::NextProfile),
        _ => None,
    }
}
const ICE: Color = Color::from_rgb8(135, 222, 239);
const PALE: Color = Color::from_rgb8(193, 205, 220);
const AMBER: Color = Color::from_rgb8(255, 208, 142);
const BG: Color = Color::from_rgb8(20, 27, 38);
const SURFACE: Color = Color::from_rgb8(31, 42, 57);
const LINE: Color = Color::from_rgb8(54, 68, 87);
const INK: Color = Color::from_rgb8(231, 238, 246);
type View = Element<'static, Event>;
fn note(s: impl Into<String>) -> View {
    text(s.into()).size(12).color(PALE).into()
}
fn mix(a: Color, b: Color, t: f32) -> Color {
    let t = t.clamp(0., 1.);
    Color {
        r: a.r + (b.r - a.r) * t,
        g: a.g + (b.g - a.g) * t,
        b: a.b + (b.b - a.b) * t,
        a: 1.,
    }
}
fn surface(progress: f32) -> container::Style {
    container::Style::default()
        .background(mix(BG, SURFACE, 0.84 + progress * 0.16))
        .border(iced::Border {
            color: LINE,
            width: 1.,
            radius: 11.into(),
        })
}
fn card(title: &'static str, body: Column<'static, Event>, progress: f32) -> View {
    container(column![text(title).size(17).color(INK), body.spacing(8)].spacing(10))
        .padding(13)
        .width(Fill)
        .style(move |_| surface(progress))
        .into()
}
fn control_style(
    selected: bool,
    focused: bool,
    primary: bool,
    status: button::Status,
) -> button::Style {
    let chosen = selected || primary;
    let (active, hover, pressed, ink) = if chosen {
        (
            ICE,
            Color::from_rgb8(167, 235, 248),
            Color::from_rgb8(111, 194, 211),
            BG,
        )
    } else {
        (
            Color::from_rgb8(39, 51, 67),
            Color::from_rgb8(54, 70, 89),
            Color::from_rgb8(31, 45, 59),
            INK,
        )
    };
    let (fill, text_color) = match status {
        button::Status::Active => (active, ink),
        button::Status::Hovered => (hover, ink),
        button::Status::Pressed => (pressed, ink),
        button::Status::Disabled => (
            Color::from_rgb8(34, 42, 54),
            Color::from_rgb8(125, 139, 155),
        ),
    };
    button::Style {
        background: Some(fill.into()),
        text_color,
        border: iced::Border {
            color: if focused {
                Color::WHITE
            } else if chosen {
                ICE
            } else {
                LINE
            },
            width: if focused { 2. } else { 1. },
            radius: 8.into(),
        },
        ..button::Style::default()
    }
}
fn control(
    s: &Snapshot,
    key: FocusKey,
    label: impl Into<String>,
    selected: bool,
    event: Option<Event>,
) -> View {
    let focused = s.focus == Some(key);
    button(text(label.into()).size(14).center().width(Fill))
        .padding([7, 8])
        .width(Fill)
        .style(move |_, status| control_style(selected, focused, false, status))
        .on_press_maybe(event)
        .into()
}
fn primary(s: &Snapshot, caption: &'static str) -> View {
    let enabled = s.action(&Event::Primary).is_some();
    let focused = s.focus == Some(FocusKey::Primary);
    button(text(caption).size(17).center().width(Fill))
        .width(158)
        .height(44)
        .style(move |_, status| control_style(true, focused, true, status))
        .on_press_maybe(enabled.then_some(Event::Primary))
        .into()
}
fn window_picker_button(s: &Snapshot) -> View {
    let caption = if s.target_window.open && s.window_editable() {
        "Ocultar selector"
    } else if s.target_window.selected().is_some() {
        "Cambiar ventana"
    } else {
        "Elegir ventana"
    };
    let focused = s.focus == Some(FocusKey::WindowToggle);
    button(text(caption).size(14).center().width(Fill))
        .width(151)
        .height(44)
        .style(move |_, status| control_style(false, focused, false, status))
        .on_press_maybe(s.window_editable().then_some(Event::WindowToggle))
        .into()
}

fn window_picker(s: &Snapshot) -> View {
    let state = &s.target_window;
    let selected = state.selected();
    let mut body = column![
        note(selected.map_or_else(
            || "Destino actual: Automático (ventana enfocada al llegar a cero).".into(),
            |entry| format!("Destino actual: {}", entry.label)
        )),
        row![
            control(s, FocusKey::WindowAutomatic, "Automático", selected.is_none(), Some(Event::WindowAutomatic)),
            control(s, FocusKey::WindowRefresh,
                if state.refreshing() { "Buscando ventanas…" } else { "Actualizar lista" },
                false,
                (!state.refreshing()).then_some(Event::WindowRefresh))
        ].spacing(6),
    ].spacing(6);
    if state.refreshing() {
        body = body.push(note("Consultando ventanas X11 y XWayland…"));
    } else {
        match &state.inventory {
            WindowInventory::Ready(entries) if !entries.is_empty() => {
                let mut list = column![].spacing(5);
                for (i, entry) in entries.iter().enumerate() {
                    list = list.push(control(
                        s, FocusKey::WindowEntry(i), entry.label.clone(),
                        selected.is_some_and(|x| x.key == entry.key),
                        Some(Event::WindowSelected(entry.key.clone())),
                    ));
                }
                // Independent bounded scroll keeps controls adjacent to the
                // launch action, even with many open windows.
                let height = (entries.len().min(4) * 38).max(38) as f32;
                body = body.push(scrollable(list).width(Fill).height(Length::Fixed(height)));
            }
            WindowInventory::Failed(reason) => {
                body = body.push(text(reason.clone()).size(13).color(AMBER));
            }
            _ => body = body.push(note("No hay ventanas compatibles. Abre el juego y actualiza la lista.")),
        }
    }
    body = body.push(note("Frost conserva la elección hasta cambiarla. Si la ventana se cierra, no se sustituirá por otra."));
    card("Elegir ventana", body, s.transition_progress)
}

fn rate_step(rate: Rate, forward: bool) -> Option<Rate> {
    let index = Rate::ALL.iter().position(|v| *v == rate)?;
    let next = if forward {
        index.checked_add(1)?
    } else {
        index.checked_sub(1)?
    };
    Rate::ALL.get(next).copied()
}
fn add_rate_items(items: &mut Vec<(FocusKey, Event)>, rate: Rate, target: bool) {
    for forward in [false, true] {
        if let Some(v) = rate_step(rate, forward) {
            items.push((
                if target {
                    FocusKey::Target(forward)
                } else {
                    FocusKey::Limit(forward)
                },
                if target {
                    Event::AdaptiveTarget(v)
                } else {
                    Event::PaceLimit(v)
                },
            ));
        }
    }
}
fn rate_control(s: &Snapshot, rate: Rate, target: bool) -> View {
    row![
        text(if target {
            "Objetivo"
        } else {
            "Límite software"
        })
        .size(13)
        .color(PALE)
        .width(Fill),
        container(control(
            s,
            if target {
                FocusKey::Target(false)
            } else {
                FocusKey::Limit(false)
            },
            "−",
            false,
            rate_step(rate, false).map(|v| if target {
                Event::AdaptiveTarget(v)
            } else {
                Event::PaceLimit(v)
            })
        ))
        .width(39),
        text(rate.to_string())
            .size(14)
            .color(ICE)
            .width(78)
            .align_x(iced::alignment::Horizontal::Center),
        container(control(
            s,
            if target {
                FocusKey::Target(true)
            } else {
                FocusKey::Limit(true)
            },
            "+",
            false,
            rate_step(rate, true).map(|v| if target {
                Event::AdaptiveTarget(v)
            } else {
                Event::PaceLimit(v)
            })
        ))
        .width(39),
    ]
    .spacing(6)
    .align_y(Alignment::Center)
    .into()
}
fn generation_label(v: Generation) -> &'static str {
    match v {
        Generation::Off => "Off",
        Generation::Optical => "2×",
        Generation::X3 => "3×",
        Generation::X4 => "4×",
        Generation::Adaptive => "AFG",
    }
}
fn filter_label(v: Filter) -> &'static str {
    match v {
        Filter::Off => "Off",
        Filter::AutoFit => "Auto",
        Filter::Nearest => "Vecino",
        Filter::Integer => "Entero",
        Filter::Bilinear => "Bilineal",
        Filter::Lanczos3 => "Lanczos3",
        Filter::Scale2x => "Scale2x",
    }
}
fn metric_row(label: impl Into<String>, value: impl Into<String>) -> View {
    row![
        text(label.into()).size(13).color(PALE).width(Fill),
        text(value.into()).size(14).color(ICE)
    ]
    .spacing(8)
    .align_y(Alignment::Center)
    .into()
}
// The controller supplies an 80-character title and up to 180 characters of
// detail. Only translate known causes. Keep the original in Destino.
fn rejection_hint(reason: &str) -> Option<&'static str> {
    let cause = reason
        .strip_prefix("No se pudo preparar FG ")
        .and_then(|s| s.split_once(" intermedios. "))
        .map_or(reason, |(_, cause)| cause);
    if let Some(code) = cause.strip_prefix("Vulkan frame layout rejected: ") {
        return match code {
            "StorageRange" => Some("El lote supera el tamaño de búfer de la GPU. Prueba menos intermedios o un porcentaje menor."),
            "DispatchLimit" => Some("La tarea supera el límite de cálculo de la GPU. Reduce el porcentaje de proceso."),
            "AllocationLimit" => Some("La reserva supera el límite por asignación de la GPU."),
            "MemoryBudget" => Some("La memoria disponible para la generación es insuficiente."),
            "HeapCapacity" => Some("La reserva supera la capacidad de memoria compatible de la GPU."),
            _ => None,
        };
    }
    let kind = cause
        .strip_prefix("Resolución no disponible: ")
        .or_else(|| cause.strip_prefix("Capacidad de salida: "))
        .or_else(|| cause.strip_prefix("Memoria insuficiente para esta resolución: "))
        .and_then(|s| s.split_ascii_whitespace().next());
    match kind {
        Some("OpticalDimensions") => Some("El tamaño de proceso supera el límite de generación. Reduce el porcentaje o desactívala."),
        Some("ProcessingGeometry" | "InvalidRatio") => Some("Tamaño de proceso no válido. Elige otro porcentaje."),
        Some("FrameBytes" | "CacheBudget" | "CpuBudget") => Some("La imagen supera el presupuesto de memoria. Prueba una ventana menor."),
        Some("TransportDimensions") => Some("Tamaño de salida no admitido por el destino; revisa los límites de la ventana y el monitor."),
        Some("RequestLimit") => Some("La transferencia supera el tamaño de petición admitido por X11."),
        Some("TransportRate") => Some("La transferencia solicitada supera el caudal permitido."),
        Some("RuntimeDeadline") => Some("El procesamiento superó el tiempo disponible para este fotograma."),
        _ => match cause {
            "No se puede ampliar FG sin VK_EXT_memory_budget" => Some("Falta VK_EXT_memory_budget para ampliar la reserva de generación."),
            "No se pudo determinar presupuesto de memoria disponible" => Some("Frost no pudo consultar la memoria disponible del sistema."),
            "GPU load monitor unavailable" => Some("No se puede medir la carga de la GPU seleccionada."),
            "Sin ventana activa X11 o XWayland" | "Activa una ventana X11 o XWayland antes de llegar a cero" =>
                Some("No había una ventana X11 o XWayland activa al terminar los 5 s."),
            "La ventana perdió el foco o dejó de ser válida." =>
                Some("La ventana perdió el foco o dejó de estar disponible. Vuelve a iniciar y mantenla activa."),
            "Detección tardía. Vuelve a iniciar." =>
                Some("Frost no pudo identificar la ventana a tiempo. Pulsa Reintentar."),
            _ if cause.starts_with("La ventana debe caber entera en un monitor activo") =>
                Some("Coloca la ventana completa en un solo monitor activo."),
            _ if cause.starts_with("Selección Vulkan ambigua.") =>
                Some("Hay varias GPU Vulkan compatibles. Elige la GPU de Frost en Inicio."),
            _ if cause.starts_with("ambiguous Vulkan identity:") =>
                Some("La identidad Vulkan está duplicada. Frost no puede elegir la GPU de forma inequívoca."),
            _ if cause.starts_with("requested Vulkan device/driver unavailable:") =>
                Some("La GPU o el controlador seleccionados ya no están disponibles."),
            _ if cause.ends_with(": no per-device load counter, supply a LoadMonitor") =>
                Some("Falta el contador de carga de la GPU seleccionada."),
            _ if cause.starts_with("no compatible coherent heap for ") =>
                Some("No se encontró memoria compatible para la reserva de generación."),
            _ => None,
        },
    }
}

fn processing_hint(s: &Snapshot) -> String {
    let limit = if !s.large_output {
        s.processing_limit.as_str()
    } else if s.generation == Generation::Off {
        "La salida depende del transporte y la memoria disponible."
    } else {
        "La generación depende de la GPU y la memoria disponible."
    };
    format!("La salida tiene el tamaño de la ventana y el porcentaje define cuánto procesa Frost en cada eje. {limit}")
}

fn target_hint(window: bool, experimental: bool) -> &'static str {
    match (window, experimental) {
        (false, _) => "El visor de prueba usa imágenes propias.",
        (true, true) => "Tienes 5 s para enfocar una ventana X11 o XWayland dentro de un solo monitor activo. Wayland nativo no está disponible.",
        (true, false) => "Tienes 5 s para enfocar una ventana X11 o XWayland. Wayland nativo no está disponible.",
    }
}

fn failure_status<'a>(s: &'a Snapshot, error: &'a str) -> &'a str {
    if let Some(reason) = s.start_error {
        return reason;
    }
    rejection_hint(s.capture_detail.as_deref().unwrap_or(error)).unwrap_or(error)
}

fn glance(s: &Snapshot) -> View {
    let mut r = row![].spacing(10);
    for (i, label) in [
        (0, "Capturados/s"),
        (1, "Generados copiados/s"),
        (2, "Copias X11/s"),
    ] {
        let v = s
            .metrics
            .get(i)
            .and_then(|m| m.value.as_deref())
            .unwrap_or("N/D");
        let shown = if v.parse::<f64>().is_ok() { v } else if s.native_passthrough { "N/D" } else { "—" };
        r = r.push(
            container(
                column![
                    text(label).size(12).color(PALE),
                    text(shown.to_owned()).size(24).color(ICE)
                ]
                .spacing(2),
            )
            .width(Fill),
        );
    }
    container(column![r, note("Las copias X11 suman originales y generados. Frost no mide los FPS físicos del monitor.")].spacing(4))
        .padding(12)
        .width(Fill)
        .style(|_| surface(1.))
        .into()
}
fn gpu_selector(s: &Snapshot) -> View {
    let editable = s.gpu_editable();
    let mut choices = vec![(GpuChoice::Automatic, "Automática".to_owned())];
    choices.extend(
        s.gpu.inventory.entries().iter().map(|adapter| (
            GpuChoice::Pinned(adapter.key),
            format!(
                "{} · {}{}",
                adapter.label(),
                adapter.capabilities.label(),
                adapter.kind.map_or_else(String::new, |k| format!(" · {k}")),
            )
        )),
    );
    let mut rows = column![].spacing(5);
    for group in choices.chunks(2) {
        let mut line = row![].spacing(5);
        for (choice, label) in group {
            line = line.push(control(
                s, FocusKey::Gpu(*choice), label.clone(),
                s.gpu.choice == Some(*choice),
                editable.then_some(Event::GpuSelected(*choice)),
            ));
        }
        rows = rows.push(line);
    }
    let mut body = column![
        row![
            text(s.gpu.status()).size(14).color(ICE).width(Fill),
            container(control(
                s,
                FocusKey::GpuRefresh,
                if s.gpu.refreshing() { "Consultando…" } else { "Actualizar" },
                false,
                editable.then_some(Event::GpuRefresh),
            )).width(122),
        ].spacing(8).align_y(Alignment::Center),
        rows,
        note(s.gpu_active.clone()),
        note(s.gpu_scaling.clone()),
        note(if cfg!(feature = "gpu-scaling-experimental") {
            "Escalado Vulkan experimental: elige GPU, FG Off y Vecino, Entero o Bilineal. Automática y FG + escalado usan CPU para escalar."
        } else {
            "Escalado por CPU en esta compilación."
        }),
        note("Elegir la GPU de Frost no cambia la del juego. El HUD AMD DRM no mide necesariamente la GPU elegida."),
        note(s.gpu_storage),
    ].spacing(5);
    if let Some(detail) = s.gpu.inventory.detail() {
        body = body.push(text(detail).size(12).color(AMBER));
    }
    if !matches!(s.session, Session::Idle | Session::Failed(_)) {
        body = body.push(note("Detén Frost antes de cambiar la GPU."));
    }
    card("GPU de Frost · todos los perfiles", body, s.transition_progress)
}
fn home(s: &Snapshot) -> View {
    let window = s.output == Output::Window;
    let mut generations = row![].spacing(5);
    for v in Generation::choices(window) {
        generations = generations.push(control(
            s,
            FocusKey::Generation(v),
            generation_label(v),
            s.generation == v,
            Some(Event::Generation(v)),
        ));
    }
    let gen_note = match s.generation {
        Generation::Off => "Solo imágenes originales.",
        Generation::Optical => "Fijo 2× · Vulkan, rendimiento según carga.",
        Generation::X3 | Generation::X4 => {
            "Experimental · multiplicador solicitado; puede entregar menos copias."
        }
        Generation::Adaptive => "Experimental · ajusta intermedios al objetivo; no garantiza FPS.",
    };
    let mut gen = column![generations, note(gen_note)];
    if window && s.generation == Generation::Adaptive {
        gen = gen.push(rate_control(s, s.adaptive_target, true));
    }
    if !window && !Generation::choices(window).contains(&s.generation) {
        gen = gen.push(
            text("Selecciona Off o 2× para el visor.")
                .size(13)
                .color(AMBER),
        );
    }
    if window && s.generation != Generation::Off {
        use crate::live::GenerationPolicy::*;
        gen = gen.push(
            row![
                control(
                    s,
                    FocusKey::Policy(PreserveSource),
                    "Conservar base",
                    s.generation_policy == PreserveSource,
                    Some(Event::Policy(PreserveSource))
                ),
                control(
                    s,
                    FocusKey::Policy(MaximizeCopies),
                    "Priorizar salida",
                    s.generation_policy == MaximizeCopies,
                    Some(Event::Policy(MaximizeCopies))
                )
            ]
            .spacing(5),
        );
        gen=gen.push(note(if s.generation_policy==MaximizeCopies {"Experimental · mide base sin FG y admite competir por GPU si gana copias. No garantiza FPS."}else{"Conservar base evita generar con GPU ocupada."}));
    }
    let generation = card("Generación", gen, s.transition_progress);
    let choices = Filter::choices(window);
    let mut filters = column![].spacing(5);
    for group in choices.chunks(3) {
        let mut line = row![].spacing(5);
        for &v in group {
            line = line.push(control(
                s,
                FocusKey::Filter(v),
                filter_label(v),
                s.filter == v,
                Some(Event::Filter(v)),
            ));
        }
        filters = filters.push(line);
    }
    let scale_note = match s.filter {
        Filter::AutoFit => "Ajuste automático a la ventana; no cambia el juego.",
        Filter::Off => "Sin ampliación en el visor.",
        Filter::Nearest => "Vecino cercano · bordes duros.",
        Filter::Integer => {
            if window {
                "Entero si encaja; vecino cercano si no."
            } else {
                "Ampliación en múltiplos enteros."
            }
        }
        Filter::Bilinear => "Interpolación bilineal.",
        Filter::Lanczos3 => "Lanczos3 · CPU, puede reducir FPS.",
        Filter::Scale2x => "Scale2x · CPU, píxel art y 2× exacto.",
    };
    let mut scale = column![filters, note(scale_note)];
    if let Some(error) = s.scaling_error {
        scale = scale.push(text(error).size(12).color(AMBER));
    }
    if let Some(filter) = &s.effective_filter {
        scale = scale.push(metric_row("Aplicado", filter.clone()));
    }
    let scaling = card("Escalado", scale, s.transition_progress);
    let mut input_controls = column![].spacing(5);
    for group in Input::choices(window).chunks(3) {
        let mut r = row![].spacing(5);
        for &v in group {
            r = r.push(control(
                s,
                FocusKey::Input(v),
                v.to_string(),
                s.input == v,
                Some(Event::Input(v)),
            ));
        }
        input_controls = input_controls.push(r);
    }
    if window && matches!(s.input, Input::Small | Input::Hd) {
        input_controls = input_controls.push(note(format!(
            "Perfil anterior: {}. Elige un porcentaje para actualizarlo.",
            s.input
        )));
    } else {
        input_controls = input_controls.push(note(if window {
            processing_hint(s)
        } else {
            "El visor de pruebas admite 360p y 720p.".into()
        }));
    }
    if matches!(s.session, Session::Running(_)) {
        if let Some(size) = &s.effective_capture {
            input_controls = input_controls.push(metric_row("Fuente capturada", size.clone()));
        }
        if let Some(size) = &s.effective_processing {
            input_controls = input_controls.push(metric_row("Proceso real", size.clone()));
        }
        if let Some(size) = &s.effective_output {
            input_controls = input_controls.push(metric_row("Salida de ventana", size.clone()));
        }
    }
    let input = card(
        "Resolución de proceso",
        input_controls,
        s.transition_progress,
    );
    let mut capture = column![
        row![
            control(
                s,
                FocusKey::Output(Output::Window),
                "Ventana",
                window,
                Some(Event::Output(Output::Window))
            ),
            control(
                s,
                FocusKey::Output(Output::Demo),
                "Demo",
                !window,
                Some(Event::Output(Output::Demo))
            )
        ]
        .spacing(5),
        note(if window && s.target_window.selected().is_some() {
            "Frost utilizará solo la ventana elegida; la captura espera a que esté activa y visible."
        } else {
            target_hint(window, s.large_output)
        })
    ];
    if window {
        if let Some(entry) = s.target_window.selected() {
            capture = capture.push(note(format!("Ventana elegida · {}", entry.label)));
        }
    }
    if let Some(detail) = &s.capture_detail {
        capture = capture.push(text(detail.clone()).size(13).color(AMBER));
    }
    let capture = card("Destino", capture, s.transition_progress);
    column![
        row![generation, scaling].spacing(10),
        row![input, capture].spacing(10),
        gpu_selector(s),
        glance(s)
    ]
    .spacing(10)
    .into()
}
fn stats(s: &Snapshot) -> View {
    let mut detail=column![control(s,FocusKey::Diagnostics,if s.diagnostics_open{"Ocultar detalle"}else{"Ver diagnóstico local"},s.diagnostics_open,Some(Event::Diagnostics(!s.diagnostics_open))),note("La captura cuenta imágenes distintas de la ventana y la generación crea intermedios. Frost no mide los FPS internos del juego.")];
    if let Some(diag) = &s.diagnostics {
        if matches!(s.session, Session::Running(_)) {
            if let Some(mode) = &s.active_mode {
                detail = detail.push(metric_row("Modo solicitado", mode.clone()));
            }
            if let (Some(input), Some(output)) = (&s.effective_processing, &s.effective_output) {
                detail = detail.push(metric_row("Proceso real", input.clone()));
                detail = detail.push(metric_row("Salida real", output.clone()));
            }
        }
        detail = detail.push(text(diag.status.clone()).size(13).color(INK));
        for r in &diag.rows {
            detail = detail.push(metric_row(r.label, r.value.clone()));
        }
        detail = detail.push(text("Referencia A/B manual").size(15).color(INK));
        detail = detail.push(control(
            s,
            FocusKey::BaselineSave,
            "Guardar medición sin FG",
            false,
            s.can_save_baseline.then_some(Event::SaveBaseline),
        ));
        if s.baseline_saved {
            detail = detail.push(control(
                s,
                FocusKey::BaselineClear,
                "Borrar referencia",
                false,
                Some(Event::ClearBaseline),
            ));
        }
        if let Some((desc, rows)) = &s.comparison {
            detail = detail.push(note(desc.clone()));
            for row in rows {
                detail = detail.push(metric_row(row.label, row.value.clone()));
            }
        }
        detail = detail.push(note(
            "Solo memoria local: no guarda imágenes, rutas ni transmite datos.",
        ));
    }
    let diagnostics = card("Medición", detail, s.transition_progress);
    let mut hud = column![text("Presets").size(15).color(INK)];
    let presets: Vec<_> = Preset::ALL.into_iter().filter(|p| *p != Preset::Custom).collect();
    for group in presets.chunks(2) {
        let mut r = row![].spacing(5);
        for &p in group {
            r = r.push(control(
                s,
                FocusKey::HudPreset(p),
                preset_caption(p, s.hud_availability),
                s.hud_config.preset == p,
                Some(Event::HudPreset(p)),
            ));
        }
        hud = hud.push(r);
    }
    hud = hud.push(text("Configuración personalizada").size(15).color(INK));
    hud = hud.push(control(s, FocusKey::HudPreset(Preset::Custom), "Personalizado", s.hud_config.preset == Preset::Custom, Some(Event::HudPreset(Preset::Custom))));
    hud = hud.push(note(
        "Sobre la ventana original · fuente capturada y copias X11. Frost no mide los FPS físicos.",
    ));

    if s.hud {
        hud = hud.push(control(
            s,
            FocusKey::HudDetails,
            if s.hud_details {
                "Cerrar apariencia"
            } else {
                "Posición, tamaño y opacidad"
            },
            s.hud_details,
            Some(Event::HudDetails(!s.hud_details)),
        ));
        if s.hud_details {
            for group in Position::ALL.chunks(2) {
                let mut r = row![].spacing(4);
                for &p in group {
                    r = r.push(control(
                        s,
                        FocusKey::HudPosition(p),
                        p.label(),
                        s.hud_config.position == p,
                        Some(Event::HudPosition(p)),
                    ));
                }
                hud = hud.push(r);
            }
            hud = hud.push(
                row![
                    control(
                        s,
                        FocusKey::HudScale(false),
                        "−",
                        false,
                        Some(Event::HudScale(
                            s.hud_config.scale_percent.saturating_sub(10).max(65)
                        ))
                    ),
                    text(format!("Tamaño {}%", s.hud_config.scale_percent)).size(13),
                    control(
                        s,
                        FocusKey::HudScale(true),
                        "+",
                        false,
                        Some(Event::HudScale(
                            s.hud_config.scale_percent.saturating_add(10).min(200)
                        ))
                    )
                ]
                .spacing(5)
                .align_y(Alignment::Center),
            );
            hud = hud.push(
                row![
                    control(
                        s,
                        FocusKey::HudOpacity(false),
                        "−",
                        false,
                        Some(Event::HudOpacity(
                            s.hud_config.opacity_percent.saturating_sub(10).max(20)
                        ))
                    ),
                    text(format!("Opacidad {}%", s.hud_config.opacity_percent)).size(13),
                    control(
                        s,
                        FocusKey::HudOpacity(true),
                        "+",
                        false,
                        Some(Event::HudOpacity(
                            s.hud_config.opacity_percent.saturating_add(10).min(100)
                        ))
                    )
                ]
                .spacing(5)
                .align_y(Alignment::Center),
            );
        }
        if s.hud_config.preset == Preset::Custom {
            hud = hud.push(note("Selecciona varias estadísticas: todas aparecen juntas."));
            let choices: Vec<_> = custom_choices(s.hud_availability).collect();
            for group in choices.chunks(2) {
                let mut r = row![].spacing(5);
                for &id in group {
                    let on = s.hud_config.custom.contains(id);
                    r = r.push(control(s, FocusKey::HudMetric(id),
                        format!("{} {}", if on { "✓" } else { "+" }, id.label()),
                        on, Some(Event::HudMetric(id, !on))));
                }
                hud = hud.push(r);
            }
            let graphs = s.hud_config.custom.graphs();
            hud = hud.push(control(s, FocusKey::HudGraphs,
                if graphs { "✓ Gráficas" } else { "+ Gráficas" },
                graphs, Some(Event::HudGraphs(!graphs))));
        }
        // One cached representation, after the controls of the selected mode.
        hud = hud.push(text("Vista previa · Ejemplo (datos simulados)").size(15).color(INK));
        if let Some((w,h)) = s.hud_preview_viewport {
            hud = hud.push(note(format!("Ventana representada: {w} × {h}")));
        }
        if let Some((overview, detail)) = &s.hud_preview {
            hud = hud.push(iced::widget::image(overview.clone()).width(Fill));
            hud = hud.push(control(s, FocusKey::HudPreviewDetail,
                if s.hud_preview_detail { "Ocultar detalle" } else { "Ver detalle ampliado" },
                s.hud_preview_detail, Some(Event::HudPreviewDetail(!s.hud_preview_detail))));
            if s.hud_preview_detail {
                hud = hud.push(text("Detalle ampliado · mismo ejemplo").size(14).color(INK));
                hud = hud.push(iced::widget::image(detail.clone()).width(Fill));
            }
        } else {
            hud = hud.push(note("No hay métricas disponibles o el HUD no cabe en esta ventana."));
        }
        hud = hud.push(note("Los sensores no disponibles se omiten; los datos reales solo aparecen durante una sesión."));
    }
    let hud = card("HUD", hud, s.transition_progress);
    column![glance(s), row![diagnostics, hud].spacing(10)]
        .spacing(10)
        .into()
}
fn preset_caption(preset: Preset, availability: crate::hud_layout::Availability) -> String {
    if preset == Preset::Off { return preset.label().into(); }
    let mask = preset.metrics(Default::default());
    let count = custom_choices(availability).filter(|id| mask.contains(*id)).count();
    format!("{} · {}{}", preset.label(), count,
        if mask.graphs() { " + gráficas" } else { "" })
}
fn custom_choices(availability: crate::hud_layout::Availability) -> impl Iterator<Item=MetricId> {
    MetricId::ALL.into_iter().filter(move |id| availability.supports(*id))
}
fn profiles(s: &Snapshot) -> View {
    let mut list = column![].spacing(5);
    for (i, name) in s.profiles.iter().enumerate() {
        let name = if name.trim().is_empty() {
            "Sin nombre".into()
        } else if name.chars().count() > 23 {
            format!("{}…", name.chars().take(22).collect::<String>())
        } else {
            name.clone()
        };
        list = list.push(control(
            s,
            FocusKey::Profile(i),
            name,
            i == s.selected,
            Some(Event::Select(i)),
        ));
    }
    let selection = container(
        column![
            scrollable(list).height(Length::Fixed(240.)),
            control(
                s,
                FocusKey::Add,
                "+ Crear perfil",
                false,
                s.can_add.then_some(Event::Add)
            )
        ]
        .spacing(8),
    )
    .width(210)
    .padding(10)
    .style(|_| surface(1.));
    let mut edit = column![text(
        s.profiles
            .get(s.selected)
            .cloned()
            .unwrap_or_else(|| "Global".into())
    )
    .size(21)
    .color(INK)];
    if s.selected >= 2 {
        edit = edit.push(note("Nombre del perfil"));
        edit = edit.push(
            text_input("Nombre", &s.profiles[s.selected])
                .id(TextField::Name.id())
                .size(15)
                .padding(9)
                .on_input(Event::Name),
        );
        edit = edit.push(note("Coincidencia"));
        let mut rules = row![].spacing(5);
        for v in Rule::ALL {
            rules = rules.push(control(
                s,
                FocusKey::Rule(v),
                v.to_string(),
                s.rule == v,
                Some(Event::Rule(v)),
            ));
        }
        edit = edit.push(rules);
        if s.rule != Rule::Manual {
            edit = edit.push(
                text_input(
                    if s.rule == Rule::Class {
                        "Clase WM_CLASS exacta"
                    } else {
                        "Ruta o ejecutable exacto"
                    },
                    &s.program,
                )
                .id(TextField::Program.id())
                .size(15)
                .padding(9)
                .on_input(Event::Program),
            );
            edit = edit.push(note(
                "Coincidencia exacta al iniciar desde Global; nunca autoriza captura.",
            ));
        } else {
            edit = edit.push(note("El perfil se elige manualmente."));
        }
        if s.confirming {
            edit = edit.push(note("¿Eliminar este perfil?"));
            edit = edit.push(
                row![
                    control(
                        s,
                        FocusKey::Confirm(false),
                        "Volver",
                        false,
                        Some(Event::Confirm(false))
                    ),
                    control(s, FocusKey::Delete, "Eliminar", false, Some(Event::Delete))
                ]
                .spacing(5),
            );
        } else {
            edit = edit.push(control(
                s,
                FocusKey::Confirm(true),
                "Eliminar perfil",
                false,
                Some(Event::Confirm(true)),
            ));
        }
    } else if s.selected == 0 && s.output == Output::Window {
        edit = edit.push(note("Global es la configuración base para ventanas."));
        if s.available {
            edit = edit.push(control(
                s,
                FocusKey::AutoProfile,
                if s.automatic {
                    "Perfil automático activo"
                } else {
                    "Activar perfil automático"
                },
                s.automatic,
                Some(Event::Automatic(!s.automatic)),
            ));
        }
        edit=edit.push(note("Al iniciar, usa una coincidencia única por ruta, nombre o clase. Sin coincidencia se conserva Global."));
    } else {
        edit = edit.push(note(
            "Perfil base: conserva su nombre y no se puede eliminar.",
        ));
    }
    edit = edit.push(note(s.storage));
    row![
        selection,
        card("Configuración del perfil", edit, s.transition_progress)
    ]
    .spacing(10)
    .into()
}
fn advanced(s: &Snapshot) -> View {
    let window = s.output == Output::Window;
    let mut settings = column![];
    if window && matches!(s.generation, Generation::X3 | Generation::X4) {
        settings = settings
            .push(rate_control(s, s.pace_limit, false))
            .push(note(
                "Límite software de copias; independiente del refresco físico.",
            ));
    } else if window && s.generation == Generation::Adaptive {
        settings = settings.push(note("El objetivo AFG se cambia en Inicio."));
    } else {
        settings = settings.push(note(
            "Los modos actuales no usan un límite fijo de software configurable.",
        ));
    }
    if !window && !matches!(s.filter, Filter::Off | Filter::Scale2x) {
        settings = settings.push(note("Tamaño del visor"));
        settings = settings.push(
            row![
                control(
                    s,
                    FocusKey::Size(SizeMode::Auto),
                    "Auto",
                    s.size == SizeMode::Auto,
                    Some(Event::Size(SizeMode::Auto))
                ),
                control(
                    s,
                    FocusKey::Size(SizeMode::Custom),
                    "Personalizado",
                    s.size == SizeMode::Custom,
                    Some(Event::Size(SizeMode::Custom))
                )
            ]
            .spacing(5),
        );
        if let Some((q, max, step)) = s.factor() {
            settings = settings.push(
                row![
                    control(
                        s,
                        FocusKey::Factor(false),
                        "−",
                        false,
                        (q > 4).then(|| Event::Factor(q - step))
                    ),
                    text(format!("{:.2}× · {}", q as f32 / 4., s.planned_output))
                        .size(14)
                        .color(ICE)
                        .width(Fill)
                        .align_x(iced::alignment::Horizontal::Center),
                    control(
                        s,
                        FocusKey::Factor(true),
                        "+",
                        false,
                        (q < max).then(|| Event::Factor(q + step))
                    )
                ]
                .spacing(5)
                .align_y(Alignment::Center),
            );
        }
    } else if window {
        settings = settings.push(note("El tamaño de la ventana determina la salida."));
    }
    settings = settings.push(note(
        "Wayland nativo, sincronía física, nitidez y filtros FSR/NIS: todavía no disponibles aquí.",
    ));
    let rendering = card("Motor y salida", settings, s.transition_progress);
    let mut keys = column![control(
        s,
        FocusKey::Hotkey,
        if s.shortcut.requested {
            "Retirar permiso"
        } else {
            "Solicitar atajo global"
        },
        s.shortcut.requested,
        Some(Event::Authorize(!s.shortcut.requested))
    )];
    if !s.shortcut.requested {
        keys = keys.push(note("Combinación preferida: Ctrl + Shift +"));
        let mut choices = row![].spacing(5);
        for v in hotkey::Key::ALL {
            choices = choices.push(control(
                s,
                FocusKey::Preferred(v),
                match v {
                    hotkey::Key::F10 => "F10",
                    hotkey::Key::F11 => "F11",
                    hotkey::Key::F12 => "F12",
                },
                s.shortcut.key == v,
                Some(Event::Preferred(v)),
            ));
        }
        keys = keys.push(choices);
    }
    keys = keys.push(note(s.shortcut.status.clone().unwrap_or_else(|| {
        "Permiso por sesión. El escritorio decide la combinación final.".into()
    })));
    keys = keys.push(note(
        "Ctrl+Intro · acción principal; Esc · cancelar/detener.",
    ));
    let keyboard = card("Atajo global", keys, s.transition_progress);
    let motion = card(
        "Interfaz",
        column![
            control(
                s,
                FocusKey::Motion,
                if s.reduced_motion {
                    "Movimiento reducido activo"
                } else {
                    "Activar movimiento reducido"
                },
                s.reduced_motion,
                Some(Event::ReduceMotion(!s.reduced_motion))
            ),
            note("Transiciones breves solo al navegar. Sin animación permanente.")
        ],
        s.transition_progress,
    );
    column![row![rendering, keyboard].spacing(10), motion]
        .spacing(10)
        .into()
}

fn persistent_native_status(s: &Snapshot) -> Option<&str> {
    if s.native_passthrough && matches!(s.session, Session::Suspended(_)) {
        s.capture_detail.as_deref()
    } else { None }
}

pub fn view(s: Snapshot) -> View {
    let window = s.output == Output::Window;
    let warn = matches!(
        s.session,
        Session::Suspended(_) | Session::Failed(_) | Session::Stopping
    ) || (matches!(s.session, Session::Idle) && s.start_error.is_some());
    let (status, caption) = match &s.session {
        Session::Idle => (
            if let Some(reason) = s.start_error {
                reason.to_owned()
            } else if window {
                if let Some(entry) = s.target_window.selected() {
                    let mut short = entry.label.chars().take(36).collect::<String>();
                    if entry.label.chars().count() > 36 {
                        short.push('…');
                    }
                    format!("Ventana · {short}")
                } else {
                    "Enfoca la ventana durante los 5 s".into()
                }
            } else {
                "El visor se abrirá en 5 s".into()
            },
            "Iniciar",
        ),
        Session::Waiting { remaining: 0, demo } => (
            if *demo {
                "Iniciando visor…"
            } else {
                "Verificando la ventana…"
            }
            .into(),
            "Cancelar",
        ),
        Session::Waiting { remaining, demo } => (
            format!(
                "{} · {remaining} s",
                if *demo {
                    "Preparando visor"
                } else if s.target_window.selected().is_some() {
                    "Preparando ventana elegida"
                } else {
                    "Enfoca la ventana"
                }
            ),
            "Cancelar",
        ),
        Session::Running(label) | Session::Suspended(label) => (label.clone(), "Detener"),
        Session::Stopping => ("Liberando captura…".into(), "Deteniendo…"),
        Session::Failed(error) => (failure_status(&s, error).to_owned(), "Reintentar"),
    };
    let selected = s
        .profiles
        .get(s.selected)
        .map(|p| p.as_str())
        .unwrap_or("Global");
    let name = if selected.chars().count() > 20 {
        format!("{}…", selected.chars().take(19).collect::<String>())
    } else {
        selected.into()
    };
    let header = row![
        column![
            row![
                text("◆").size(15).color(ICE),
                text("Frost").size(29).color(INK)
            ]
            .spacing(8)
            .align_y(Alignment::Center),
            note(format!("Perfil · {name}"))
        ]
        .spacing(2)
        .width(Length::FillPortion(2)),
        column![
            text(status).size(15).color(if warn { AMBER } else { INK }),
            note(
                if matches!(s.session, Session::Waiting { .. }) && !s.confirming {
                    "Esc en Frost · cancelar"
                } else if matches!(
                    s.session,
                    Session::Running(_) | Session::Suspended(_) | Session::Stopping
                ) {
                    "Motor: cambios en el siguiente inicio"
                } else {
                    "Ctrl+Intro · acción principal"
                }
            )
        ]
        .spacing(4)
        .width(Length::FillPortion(3)),
        window_picker_button(&s),
        primary(&s, caption)
    ]
    .spacing(14)
    .align_y(Alignment::Center);
    let mut nav = row![].spacing(6);
    for &tab in Tab::ALL {
        nav = nav.push(control(
            &s,
            FocusKey::Tab(tab),
            tab.to_string(),
            s.tab == tab,
            Some(Event::Tab(tab)),
        ));
    }
    let body = match s.tab {
        Tab::Home => home(&s),
        Tab::Stats => stats(&s),
        Tab::Profiles => profiles(&s),
        Tab::Advanced => advanced(&s),
    };
    let mut layout = column![header].spacing(11);
    if let Some(detail) = persistent_native_status(&s) {
        layout = layout.push(container(column![
            text("Frost no está aplicando una capa al juego").size(14).color(AMBER),
            text(detail.to_owned()).size(12).color(INK),
        ].spacing(3)).padding(8).width(Fill).style(|_| surface(1.)));
    }
    if s.window_editable() && s.target_window.open {
        layout = layout.push(window_picker(&s));
    }
    container(
        layout.push(nav).push(
            scrollable(container(body).width(Fill)).width(Fill).height(Fill)
        ),
    )
    .width(Fill)
    .height(Fill)
    .padding(14)
    .style(|_| container::Style::default().background(BG).color(INK))
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> Snapshot {
        Snapshot {
            tab: Tab::Home,
            focus: None,
            diagnostics_open: false,
            diagnostics: None,
            comparison: None,
            baseline_saved: false,
            can_save_baseline: false,
            hud_details: false,
            hud_preview_detail: false,
            reduced_motion: false,
            transition_progress: 1.,
            shortcut: Default::default(),
            rule: Rule::Manual,
            automatic: false,
            available: false,
            storage: "Guardado local automático.",
            can_add: true,
            profiles: vec!["Global".into(), "Demo".into(), "Visor".into()],
            selected: 2,
            program: "prueba".into(),
            confirming: false,
            output: Output::Demo,
            generation: Generation::Optical,
            pace_limit: Rate::DEFAULT_LIMIT,
            adaptive_target: Rate::DEFAULT_TARGET,
            generation_policy: Default::default(),
            target_window: Default::default(),
            gpu: GpuState::default(),
            gpu_storage: "Preferencia global guardada localmente.",
            gpu_active: "Generación · sin sesión".into(),
            gpu_scaling: "Escalado · sin sesión".into(),
            active_mode: None,
            capture_detail: None,
            native_passthrough: false,
            input: Input::Small,
            effective_processing: None,
            effective_capture: None,
            processing_limit: "Límite actual del motor: 2560 × 1440.".into(),
            large_output: false,
            effective_output: None,
            filter: Filter::Bilinear,
            size: SizeMode::Custom,
            quarters: 7,
            max_quarters: 12,
            effective_filter: None,
            start_error: None,
            scaling_error: None,
            planned_output: "1120 × 630".into(),
            hud: true,
            hud_config: HudConfig::default(),
            hud_availability: Default::default(),
            hud_preview: None,
            hud_preview_viewport: None,
            metrics: [
                "FPS fuente",
                "FPS generados",
                "Copias/s · X11",
                "CPU",
                "RAM",
                crate::hud_layout::AMD_DRM_GPU,
                crate::hud_layout::AMD_DRM_VRAM,
            ]
            .into_iter()
            .map(|label| Metric {
                label: label.into(),
                enabled: true,
                value: None,
            })
            .collect(),
            session: Session::Idle,
        }
    }
    #[test]
    fn gpu_controls_are_only_editable_when_idle() {
        use frost_vulkan_demo::adapters::DeviceKey;
        let mut s = fixture();
        let pin = DeviceKey { device_uuid: [1; 16], driver_uuid: [2; 16] };
        s.gpu.inventory = crate::gpu_choice::Inventory::ready(
            vec![crate::gpu_choice::AdapterEntry::new(pin, "Intel".into(), "Driver".into())],
            Vec::new(),
        );
        assert!(s.focus_items().contains(&(FocusKey::Gpu(GpuChoice::Pinned(pin)), Event::GpuSelected(GpuChoice::Pinned(pin)))));
        assert!(s.focus_items().contains(&(FocusKey::GpuRefresh, Event::GpuRefresh)));
        s.session = Session::Running("Prueba".into());
        assert!(!s.gpu_editable());
        assert!(!s.focus_items().iter().any(|(key, _)| matches!(key, FocusKey::Gpu(_) | FocusKey::GpuRefresh)));
        let _ = view(s);
    }
    #[test]
    fn custom_combines_visible_choices_without_opening_details() {
        let mut s = fixture();
        s.tab = Tab::Stats;
        s.hud = true;
        s.hud_details = false;
        s.hud_config.preset = Preset::Custom;
        s.hud_config.custom.set(MetricId::Ram, true);
        let items = s.focus_items();
        assert!(items.contains(&(FocusKey::HudMetric(MetricId::Source),
            Event::HudMetric(MetricId::Source, false))));
        assert!(items.contains(&(FocusKey::HudMetric(MetricId::Ram),
            Event::HudMetric(MetricId::Ram, false))));
        assert!(items.iter().any(|(key, _)| *key == FocusKey::HudGraphs));
        assert!(!items.iter().any(|(key, _)| matches!(key,
            FocusKey::HudMetric(MetricId::Physical | MetricId::Gpu))));
    }
    #[test]
    fn native_refusal_is_persistent_on_every_tab() {
        for tab in Tab::ALL {
            let mut s = fixture();
            s.native_passthrough = true;
            s.session = Session::Suspended("Juego original · sin capa".into());
            s.capture_detail = Some("Límite 1280×720. HUD no visible. FPS N/D, nuevos 0.".into());
            s.tab = *tab;
            assert_eq!(persistent_native_status(&s), s.capture_detail.as_deref());
            let _ = view(s);
        }
        assert!(persistent_native_status(&fixture()).is_none());
    }

    #[test]
    fn action_tracks_host_session() {
        let mut s = fixture();
        assert_eq!(s.action(&Event::Primary), Some(Action::Start));
        s.confirming = true;
        assert_eq!(s.action(&Event::Primary), None);
        s.confirming = false;
        s.session = Session::Waiting {
            remaining: 3,
            demo: true,
        };
        assert_eq!(s.action(&Event::Escape), Some(Action::Cancel));
        s.session = Session::Running("Visor".into());
        assert_eq!(s.action(&Event::Primary), Some(Action::Stop));
        assert_eq!(s.action(&Event::Escape), Some(Action::Stop));
        s.session = Session::Suspended("Sin imágenes nuevas".into());
        s.capture_detail = Some("La capa está retirada; el juego sigue visible.".into());
        assert_eq!(s.action(&Event::Primary), Some(Action::Stop));
        assert_eq!(s.action(&Event::Escape), Some(Action::Stop));
        s.session = Session::Stopping;
        assert_eq!(s.action(&Event::Primary), None);
        assert_eq!(s.action(&Event::Escape), Some(Action::Stop));
        let _ = view(s);
    }
    #[test]
    fn factor_depends_on_output_and_filter() {
        let mut s = fixture();
        assert_eq!(s.factor(), Some((7, 12, 1)));
        s.filter = Filter::Integer;
        assert_eq!(s.factor(), Some((4, 12, 4)));
        s.max_quarters = 6;
        assert_eq!(s.factor(), None);
        s.max_quarters = 12;
        s.output = Output::Window;
        assert_eq!(s.factor(), None);
    }
    #[test]
    fn cadence_modes_require_attached_pipeline() {
        assert_eq!(
            Generation::choices(false),
            vec![Generation::Off, Generation::Optical]
        );
        assert!(Generation::choices(true).contains(&Generation::X3));
        assert!(Generation::choices(true).contains(&Generation::X4));
        assert!(Generation::choices(true).contains(&Generation::Adaptive));
    }
    #[test]
    fn attached_and_demo_filters_are_explicit() {
        assert!(Filter::choices(true).contains(&Filter::AutoFit));
        assert!(!Filter::choices(true).contains(&Filter::Off));
        assert!(Filter::choices(false).contains(&Filter::Off));
        assert!(!Filter::choices(false).contains(&Filter::AutoFit));
        assert!(Filter::choices(true).contains(&Filter::Lanczos3));
        assert!(Filter::choices(false).contains(&Filter::Scale2x));
        let mut s = fixture();
        s.filter = Filter::Scale2x;
        assert!(s.factor().is_none());
        s.start_error = Some("No cabe 2× en el visor.");
        assert!(s.action(&Event::Primary).is_none());
        s.session = Session::Running("Prueba".into());
        assert_eq!(s.action(&Event::Primary), Some(Action::Stop));
    }
    #[test]
    fn capacity_refusal_preserves_profile_and_retry() {
        let mut s = fixture();
        s.output = Output::Window;
        s.input = Input::Native;
        s.session = Session::Failed("No se pudo preparar FG".into());
        s.capture_detail = Some("No se pudo preparar FG 3840×2160, 3 intermedios. Vulkan frame layout rejected: StorageRange".into());
        assert!(failure_status(&s, "Error").contains("búfer"));
        assert_eq!(s.action(&Event::Primary), Some(Action::Start));
        s.start_error = Some("Corrige el perfil");
        assert_eq!(failure_status(&s, "Error"), "Corrige el perfil");
        assert_eq!(s.action(&Event::Primary), None);
        assert_eq!(s.input, Input::Native);
        assert!(s.effective_output.is_none());
    }

    #[test]
    fn distinguish_capacity_memory_and_incomplete_errors() {
        for (error, hint) in [
            ("Resolución no disponible: TransportDimensions { requested:", "monitor"),
            ("Memoria insuficiente para esta resolución: CpuBudget { needed:", "presupuesto"),
            ("No se pudo determinar presupuesto de memoria disponible", "consultar"),
            ("No se pudo preparar FG 800×600, 1 intermedios. No se puede ampliar FG sin VK_EXT_memory_budget", "Falta VK_EXT"),
            ("Vulkan frame layout rejected: MemoryBudget", "insuficiente"),
            ("Vulkan frame layout rejected: DispatchLimit", "cálculo"),
            ("Vulkan frame layout rejected: AllocationLimit", "asignación"),
            ("La ventana debe caber entera en un monitor activo", "monitor"),
        ] {
            assert!(rejection_hint(error).unwrap().contains(hint));
        }
        for error in [
            "GPU no disponible",
            "Resolución no disponible: FutureError",
            "No se pudo preparar FG 800×600, 2 intermedios. Vulkan frame layout rejected: Mem",
        ] {
            assert_eq!(failure_status(&fixture(), error), error);
        }
    }

    #[test]
    fn identity_and_focus_failures_do_not_suggest_resizing() {
        for (error, hint) in [
            (
                "Selección Vulkan ambigua. Especifique ambos UUID con FROST_OPTICAL_KEY",
                "varias GPU",
            ),
            ("ambiguous Vulkan identity: DeviceKey", "duplicada"),
            (
                "requested Vulkan device/driver unavailable: DeviceKey",
                "controlador",
            ),
            (
                "GPU: no per-device load counter, supply a LoadMonitor",
                "contador",
            ),
            ("Sin ventana activa X11 o XWayland", "XWayland"),
            ("La ventana perdió el foco o dejó de ser válida.", "foco"),
            ("Detección tardía. Vuelve a iniciar.", "tiempo"),
        ] {
            let message = rejection_hint(error).unwrap();
            assert!(message.contains(hint) && !message.contains("Reduce"));
        }
    }

    #[test]
    fn experimental_output_does_not_repeat_a_legacy_limit() {
        let mut s = fixture();
        s.large_output = true;
        s.processing_limit = "límite heredado".into();
        for mode in [Generation::Off, Generation::Optical] {
            s.generation = mode;
            let hint = processing_hint(&s);
            assert!(!hint.contains("heredado") && !hint.contains("pantalla"));
            assert_eq!(hint.contains("GPU"), mode != Generation::Off);
        }
        assert!(target_hint(true, true).contains("monitor activo"));
        assert!(!target_hint(true, false).contains("monitor activo"));
        for experimental in [false, true] {
            let warning = target_hint(true, experimental);
            assert!(
                warning.contains("XWayland")
                    && warning.contains("Wayland nativo no está disponible")
            );
            assert!(!target_hint(false, experimental).contains("Wayland"));
        }
    }

    #[test]
    fn window_picker_available_only_for_idle_window_sessions() {
        let mut s = fixture();
        assert!(!s.focus_items().iter().any(|(key, _)| *key == FocusKey::WindowToggle));
        s.output = Output::Window;
        assert!(s.focus_items().contains(&(FocusKey::WindowToggle, Event::WindowToggle)));
        s.target_window.toggle();
        assert!(s.focus_items().contains(&(FocusKey::WindowAutomatic, Event::WindowAutomatic)));
        assert!(!s.focus_items().contains(&(FocusKey::WindowRefresh, Event::WindowRefresh)));
        assert!(s.target_window.take_refresh());
        s.target_window.finish_refresh(WindowInventory::Ready(vec![]));
        assert!(s.focus_items().contains(&(FocusKey::WindowRefresh, Event::WindowRefresh)));
        for session in [Session::Waiting { remaining: 5, demo: false },
            Session::Running("En curso".into()), Session::Suspended("En pausa".into()), Session::Stopping] {
            s.session = session;
            assert!(!s.focus_items().iter().any(|(key, _)| matches!(key, FocusKey::WindowToggle | FocusKey::WindowRefresh | FocusKey::WindowAutomatic | FocusKey::WindowEntry(_))));
        }
    }

    #[test]
    fn transport_and_validity_rejections_are_never_mislabeled_as_minimum() {
        let reason = "Resolución no disponible: TransportDimensions { requested: 3840 × 2160 }";
        assert!(!rejection_hint(reason).unwrap().contains("mínimo"));
        let selected = "La ventana seleccionada se cerró o cambió de identidad; vuelve a seleccionarla.";
        assert_eq!(failure_status(&fixture(), selected), selected);
        assert!(rejection_hint(selected).is_none());
    }

    #[test]
    fn build_both_views() {
        let _ = view(fixture());
        let mut s = fixture();
        s.output = Output::Window;
        s.selected = 0;
        s.session = Session::Waiting {
            remaining: 5,
            demo: false,
        };
        let _ = view(s);
    }
}
