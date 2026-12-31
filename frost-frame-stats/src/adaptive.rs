//! Recomendaciones locales, sin efectos sobre el sistema, el renderer o Session.
//! Cree Policy solo al activar la adaptación. En OFF o manual descarte la
//! instancia y conserve los ajustes del usuario. Use una instancia por salida.
//!
//! Los umbrales son heurísticos. Se suman tiempos completos y esperas como
//! estimación conservadora por salida, sin descontar posibles solapamientos.
//! No se extrapola una aceleración por reducir la escala ni se garantiza que
//! los FPS de fuente permanezcan iguales. Use ventanas recientes y comparables.
//!
//! Ejemplo de integración con el planificador:
//! ```
//! use frost_frame_stats::{adaptive::*, cadence::Mode};
//! use std::time::Duration;
//! let mut policy = Policy::new(Profile::Performance);
//! let costs = Costs { gpu: Duration::from_millis(3),
//!     capture: Duration::from_millis(1), present: Duration::from_millis(1),
//!     queue: Duration::ZERO };
//! for i in 0..=8 {
//!     let hint = policy.update(Sample { at: Duration::from_millis(i*250),
//!         source_fps: 30., refresh_hz: 60., costs: Some(costs),
//!         memory: None, cut: false });
//!     if let Advice::Generate { mode, flow_percent } = hint {
//!         assert_eq!(mode, Mode::X2);
//!         assert_eq!(flow_percent, 25);
//!     }
//! }
//! ```
//! Conserve el límite de refresco real en Planner (set_refresh_ratio para
//! tasas fraccionarias). Reconfigure solo al cambiar el ajuste aceptado.
//! Ante corte invalide la época también en Session. Un Skip afecta solo a
//! intermedios. Passthrough mantiene los originales sin interpolación.
//! Si se ignora un cambio sugerido, reinicie Policy para volver a evaluar.

pub mod delivered;

use crate::cadence::Mode;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    Performance,
    Quality,
}

/// Tiempos medidos por salida. Si falta una etapa, pase costs=None.
/// gpu incluye el trabajo GPU completo, no solo el cálculo del flujo.
/// Las otras etapas son tiempos adicionales de captura, presentación y cola.
#[derive(Clone, Copy, Debug)]
pub struct Costs {
    pub gpu: Duration,
    pub capture: Duration,
    pub present: Duration,
    pub queue: Duration,
}

#[derive(Clone, Copy, Debug)]
pub struct Memory {
    pub used_bytes: u64,
    pub budget_bytes: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct Sample {
    pub at: Duration,
    /// Solo originales observados, nunca la tasa prevista o generada.
    pub source_fps: f64,
    /// Objetivo limitado por el refresco físico, entre 1 y 1000 Hz.
    pub refresh_hz: f64,
    pub costs: Option<Costs>,
    /// Sin telemetría de memoria se limita la escala al 50 %.
    pub memory: Option<Memory>,
    pub cut: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Advice {
    Passthrough,
    /// Omitir intermedios hasta la siguiente muestra, sin reiniciar la sesión.
    Skip,
    /// Factor máximo sujeto al refresco y porcentaje lineal del flujo.
    Generate {
        mode: Mode,
        flow_percent: u8,
    },
}

const PERFORMANCE: &[(u8, u8)] = &[(2, 25), (2, 50), (3, 50), (4, 50)];
const QUALITY: &[(u8, u8)] = &[(2, 50), (2, 75), (2, 100), (3, 100), (4, 100)];
const RISE: Duration = Duration::from_secs(2);
const FALL: Duration = Duration::from_millis(500);
const COOLDOWN: Duration = Duration::from_secs(3);

/// Estado de histéresis. Muestree cada 100–500 ms con reloj monotónico.
/// Más de un segundo sin muestras válidas exige volver a estabilizarse.
/// Subir requiere 2 s de margen y al menos 3 s entre cambios ascendentes.
/// Tras retrocesos rápidos la espera aumenta hasta 24 s.
pub struct Policy {
    steps: &'static [(u8, u8)],
    level: usize,
    last: Option<Duration>,
    refresh: Option<f64>,
    baseline: f64,
    good: Option<Duration>,
    bad: Option<Duration>,
    resume: Duration,
    retry: Duration,
    hold: Duration,
    last_advice: Advice,
}

impl Policy {
    pub fn new(profile: Profile) -> Self {
        Self {
            steps: match profile {
                Profile::Performance => PERFORMANCE,
                Profile::Quality => QUALITY,
            },
            level: 0,
            last: None,
            refresh: None,
            baseline: 0.,
            good: None,
            bad: None,
            resume: Duration::ZERO,
            retry: COOLDOWN,
            hold: Duration::ZERO,
            last_advice: Advice::Passthrough,
        }
    }

    fn change(&mut self, level: usize, s: Sample) {
        // Un ascenso que fracasa antes de estabilizarse puede indicar que
        // generar aumenta el coste observado. Espaciar los nuevos intentos.
        if level < self.level {
            self.retry = if s.at < self.resume {
                (self.retry * 2).min(Duration::from_secs(24))
            } else {
                COOLDOWN
            };
        }
        let wait = if level < self.level {
            self.retry
        } else {
            COOLDOWN
        };
        let until = s.at.saturating_add(wait);
        self.resume = if s.cut { until } else { self.resume.max(until) };
        self.level = level;
        self.baseline = if level == 0 { 0. } else { s.source_fps };
        self.good = None;
        self.bad = None;
    }

    fn current(&self) -> Advice {
        if self.level == 0 {
            return Advice::Passthrough;
        }
        let (factor, flow_percent) = self.steps[self.level - 1];
        let mode = match factor {
            2 => Mode::X2,
            3 => Mode::X3,
            _ => Mode::X4,
        };
        Advice::Generate { mode, flow_percent }
    }

    /// Solo devuelve una sugerencia. Una muestra repetida o regresiva no
    /// avanza los temporizadores. Un corte siempre invalida la historia.
    pub fn update(&mut self, s: Sample) -> Advice {
        if !s.cut && self.last >= Some(s.at) {
            return self.last_advice;
        }
        self.last_advice = self.evaluate(s);
        self.last_advice
    }

    fn evaluate(&mut self, s: Sample) -> Advice {
        if s.cut {
            self.hold = Duration::ZERO;
            self.last = Some(s.at);
            self.refresh = None;
            self.change(0, s);
            self.retry = COOLDOWN;
            return Advice::Passthrough;
        }

        let gap = self.last.is_some_and(|t| s.at - t > Duration::from_secs(1));
        self.last = Some(s.at);
        let fps = s.source_fps;
        let hz = s.refresh_hz;
        let changed = self.refresh.is_some_and(|old| (hz - old).abs() > 0.01);
        self.refresh = Some(hz);
        let mem = match s.memory {
            None => 0.,
            Some(m) if m.budget_bytes > 0 => m.used_bytes as f64 / m.budget_bytes as f64,
            Some(_) => 1.,
        };
        let Some(c) = s.costs else {
            self.change(0, s);
            return Advice::Passthrough;
        };
        let queue = c.queue.as_secs_f64();
        let cost = c.gpu.as_secs_f64() + c.capture.as_secs_f64() + c.present.as_secs_f64() + queue;
        let load = |factor: u8| cost * (fps * factor as f64).min(hz);
        if gap
            || changed
            || !(20.0..=1000.).contains(&fps)
            || !(1.0..=1000.).contains(&hz)
            || fps < self.baseline * 0.88
            || hz <= fps * 1.02
            || c.gpu.is_zero()
            || mem >= 0.95
            || load(2) >= 1.
            || queue * hz >= 1.
        {
            self.change(0, s);
            return Advice::Passthrough;
        }

        // La pérdida de telemetría no habilita escalas grandes.
        if s.memory.is_none() && self.level > 0 && self.steps[self.level - 1].1 > 50 {
            self.change(1, s);
        }
        let (factor, _) = if self.level == 0 {
            (2, 0)
        } else {
            self.steps[self.level - 1]
        };
        let pressure = load(factor) >= 0.80 || queue * hz >= 0.40 || mem >= 0.88;
        let redundant = factor > 2 && hz <= fps * (factor - 1) as f64;
        if pressure {
            self.hold = s.at.saturating_add(FALL);
        }
        if pressure || redundant {
            self.good = None;
            if self.level == 0 {
                return Advice::Passthrough;
            }
            if s.at - *self.bad.get_or_insert(s.at) >= FALL {
                self.change(self.level - 1, s);
            }
            return if s.at < self.hold && self.level > 0 {
                Advice::Skip
            } else {
                self.current()
            };
        }
        self.bad = None;
        if self.level > 0 && s.at < self.hold {
            return Advice::Skip;
        }

        let can_rise = self.steps.get(self.level).is_some_and(|&(next, scale)| {
            let useful = if next == 2 {
                hz >= fps * 1.12
            } else {
                hz >= fps * (next - 1) as f64 * 1.05
            };
            useful
                && fps >= 22.
                && load(next) <= 0.60
                && queue * hz <= 0.20
                && mem <= 0.78
                && (s.memory.is_some() || scale <= 50)
        });
        if can_rise {
            if s.at - *self.good.get_or_insert(s.at) >= RISE && s.at >= self.resume {
                self.change(self.level + 1, s);
            }
        } else {
            self.good = None;
        }
        self.current()
    }
}

#[cfg(test)]
mod tests;
