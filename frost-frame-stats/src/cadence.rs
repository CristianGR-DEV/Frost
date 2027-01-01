//! Planificación por swapchain, sin reloj interno. Todos los tiempos comparten
//! origen monotónico. Registre cada original en Window::source, y solo llame
//! a Window::submit tras un envío efectivo, con su propio ID y hora.
//! Únicamente Window::feedback confirma presentación o descarte.
//!
//! Al recibir B se programa [A,B), con retardo constante para disponer de B.
//! B abre el intervalo siguiente. Si vence A antes de recibir B, poll puede
//! entregarlo solo (left == right) y se omite la interpolación del par. No hay extrapolación.

//!
//! Integración: guarde las fuentes por timestamp, llame a push antes de poll
//! en cada instante y resuelva los extremos de cada Slot con temporal.
//! En un corte suave use cut=true (conserva el trabajo anterior al corte).
//! Para un salto de escena que invalida texturas use pause antes de push y
//! cancele solicitudes externas antiguas. Para reiniciar el reloj cree otro
//! Planner y cambie la generación de Window. Con GPU ocupada llame a poll_ready
//! con false. La cola solo controla trabajo aún no entregado al consumidor.

pub mod session;
pub mod temporal;
use super::Kind;
use std::{collections::VecDeque, time::Duration};

const SECOND: u128 = 1_000_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    X2,
    X3,
    X4,
    Adaptive { target_fps: u32 },
}

#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub mode: Mode,
    pub refresh_hz: u32,
    pub min_source_fps: u32,
    /// Retardo de reproducción, hasta un segundo. Si no alcanza para
    /// esperar al segundo original se omite la interpolación.
    pub delay: Duration,
    /// Máximo de turnos en espera. Al llenarse se elimina el más antiguo.
    pub capacity: usize,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Slot {
    pub left: Duration,
    pub right: Duration,
    /// Hora prevista de salida. Nunca implica un envío ni una presentación.
    pub due: Duration,
    pub kind: Kind,
    /// Cero para el original izquierdo, (0,1) para un intermedio.
    pub fraction: f64,
}

/// Contadores acumulados del plan, independientes de Stats y del feedback.
#[derive(Default, Debug, Clone, Copy)]
pub struct Counts {
    pub sources: u64,
    pub planned_real: u64,
    pub planned_generated: u64,
    /// Turnos planificados eliminados por saturación, retraso o reinicio.
    pub dropped: u64,
}

/// Why work did not become an output. Rejected slots never enter `Counts::planned_*`
/// and are not included in its `dropped` counter. They are reported separately
/// so a cadence limiter cannot silently omit originals or generated frames.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct DropCounts {
    pub rejected_real: u64,
    pub rejected_generated: u64,
    pub queued_real: u64,
    pub queued_generated: u64,
}

pub struct Planner {
    cfg: Config,
    previous: Option<Duration>,
    last_source: Option<Duration>,
    released: bool,
    last_poll: Option<Duration>,
    last_due: Option<Duration>,
    last_output: Option<Duration>,
    // Instante del próximo turno multiplicado por la frecuencia de la rejilla.
    phase: Option<u128>,
    refresh: (u128, u128),
    enabled: bool,
    delayed_originals_only: bool,
    recent: VecDeque<Duration>,
    queue: VecDeque<Slot>,
    counts: Counts,
    drops: DropCounts,
}

impl Planner {
    /// Frecuencias enteras de 1 a 1000 Hz, cola de 1 a 4096 elementos.
    pub fn new(cfg: Config) -> Option<Self> {
        if !(1..=1000).contains(&cfg.refresh_hz)
            || !(1..=1000).contains(&cfg.min_source_fps)
            || matches!(cfg.mode, Mode::Adaptive { target_fps } if !(1..=1000).contains(&target_fps))
            || cfg.delay > Duration::from_secs(1)
            || !(1..=4096).contains(&cfg.capacity)
        {
            return None;
        }
        Some(Self {
            cfg,
            previous: None,
            last_source: None,
            released: false,
            last_poll: None,
            last_due: None,
            last_output: None,
            phase: None,
            refresh: (cfg.refresh_hz as u128, 1),
            enabled: true,
            delayed_originals_only: false,
            recent: VecDeque::new(),
            queue: VecDeque::new(),
            counts: Counts::default(),
            drops: DropCounts::default(),
        })
    }

    pub fn counts(&self) -> Counts {
        self.counts
    }
    pub fn drop_counts(&self) -> DropCounts {
        self.drops
    }
    pub fn pending(&self) -> usize {
        self.queue.len()
    }

    /// Peek at queued planned slots for renderer batching. This does not consume
    /// slots or imply submission/presentation: only poll makes a slot due.
    pub fn queued(&self) -> impl Iterator<Item = Slot> + '_ {
        self.queue.iter().copied()
    }

    /// Invalida referencias y turnos pendientes. Conserva relojes y contadores.
    /// Reinicia la ventana móvil de un segundo, limitada a la frecuencia
    /// efectiva redondeada hacia arriba durante cada tramo continuo.
    pub fn pause(&mut self) {
        while let Some(slot) = self.queue.pop_front() {
            self.drop_slot(slot.kind);
        }
        self.previous = None;
        self.released = false;
        self.phase = None;
        self.last_due = self.last_output;
        self.recent.clear();
    }

    /// Un cambio válido vacía la cola y requiere una nueva pareja.
    pub fn set_refresh(&mut self, hz: u32) -> bool {
        self.set_refresh_ratio(hz, 1)
    }

    /// Frecuencia racional entre 1 y 1000 Hz, por ejemplo 60000/1001.
    /// La rejilla acumula unidades enteras y redondea solo al emitir cada turno.
    pub fn set_refresh_ratio(&mut self, numerator: u32, denominator: u32) -> bool {
        let (n, d) = (numerator as u128, denominator as u128);
        if d == 0 || n < d || n > 1000 * d {
            return false;
        }
        if n * self.refresh.1 != self.refresh.0 * d {
            self.pause();
            self.refresh = (n, d);
        }
        true
    }

    /// Off conserva solo originales sin retardo de interpolación, limitados
    /// por el refresco. Cada transición invalida la cola y la pareja actual.
    pub fn set_enabled(&mut self, enabled: bool) {
        if enabled != self.enabled {
            self.pause();
            self.enabled = enabled;
        }
    }

    /// Matched delayed-original baseline for an explicit experiment. Keep
    /// the identical lookahead and owner cadence, but never schedule new
    /// synthetic turns. Switching preserves already queued originals.
    /// This is deliberately separate from Off (immediate originals).
    pub fn set_delayed_originals_only(&mut self, only: bool) {
        self.delayed_originals_only = only;
        if only {
            // Retire only synthetic reservations. Originals and source time
            // remain untouched, including a capture at the transition.
            for index in (0..self.queue.len()).rev() {
                if self.queue[index].kind == Kind::Generated {
                    self.retract(index);
                }
            }
        }
    }

    /// Earliest planned original deadline, including the fallback release
    /// of the newest source even before its next neighbour has arrived.
    /// This is a conservative planning deadline, not actual display feedback.
    pub fn next_original_deadline(&self) -> Option<Duration> {
        let queued = self.queue.iter().find(|slot| slot.kind == Kind::Real).map(|s| s.due);
        let release = self.pending_original_sample()
            .and_then(|(_, sample)| sample.checked_add(self.cfg.delay));
        match (queued, release) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn pending_original_sample(&self) -> Option<(Duration, Duration)> {
        let a = self.previous?;
        if self.released {
            return None;
        }
        let (n, _) = self.rate();
        let offset = self.phase.map_or(0, |tick| (tick / n).saturating_sub(a.as_nanos()));
        let sample = a.checked_add(Duration::from_nanos(u64::try_from(offset).ok()?))?;
        Some((a, sample))
    }

    fn rate(&self) -> (u128, u128) {
        let (n, d) = self.refresh;
        if let Mode::Adaptive { target_fps } = self.cfg.mode {
            if self.enabled && (target_fps as u128) * d < n {
                return (target_fps as u128, 1);
            }
        }
        (n, d)
    }

    /// Añade un original. cut indica discontinuidad entre el anterior y este.
    /// Rechaza duplicados, retrocesos y desbordamientos sin alterar el estado.
    /// En modo adaptativo el primer turno de cada intervalo usa A. Si no hay
    /// turno se omite A. El resto interpola en la rejilla del objetivo efectivo.
    pub fn push(&mut self, at: Duration, cut: bool) -> bool {
        if self.last_source >= Some(at)
            || (self.enabled && at.checked_add(self.cfg.delay).is_none())
        {
            return false;
        }
        self.last_source = Some(at);
        self.counts.sources += 1;
        if !self.enabled {
            self.schedule(at, at, at, Kind::Real);
            return true;
        }
        let Some(a) = self.previous.replace(at) else {
            return true;
        };
        if std::mem::take(&mut self.released) {
            self.phase = None;
            return true;
        }
        let span = (at - a).as_nanos();
        let (hz, den) = self.refresh;
        let factor = match self.cfg.mode {
            Mode::X2 => 2,
            Mode::X3 => 3,
            Mode::X4 => 4,
            Mode::Adaptive { .. } => 1,
        };
        // Tolerancia de 1 ns al cuantizar períodos fraccionarios.
        if cut || span > SECOND.div_ceil(self.cfg.min_source_fps as u128) || at - a > self.cfg.delay
        {
            self.phase = None;
            self.schedule(a, at, a, Kind::Real);
        } else if factor > 1 && (span + 1) * hz >= factor * SECOND * den {
            self.phase = None;
            for i in 0..factor {
                let t = a + Duration::from_nanos((span * i / factor) as u64);
                self.schedule(a, at, t, if i == 0 { Kind::Real } else { Kind::Generated });
            }
        } else {
            let (r, d) = self.rate();
            let mut tick = self.phase.unwrap_or(a.as_nanos() * r);
            let mut kind = Kind::Real;
            while tick / r < at.as_nanos() {
                let t = a + Duration::from_nanos((tick / r - a.as_nanos()) as u64);
                self.schedule(a, at, t, kind);
                kind = Kind::Generated;
                tick += SECOND * d;
            }
            if kind == Kind::Real {
                // No refresh-grid turn could fit inside this source interval.
                self.reject_slot(Kind::Real);
            }
            self.phase = Some(tick);
        }
        true
    }

    fn reject_slot(&mut self, kind: Kind) {
        match kind {
            Kind::Real => self.drops.rejected_real += 1,
            Kind::Generated => self.drops.rejected_generated += 1,
        }
    }
    fn drop_slot(&mut self, kind: Kind) {
        self.counts.dropped += 1;
        match kind {
            Kind::Real => self.drops.queued_real += 1,
            Kind::Generated => self.drops.queued_generated += 1,
        }
    }
    /// Cancel a not-yet-consumed slot. It remains counted as planned+dropped,
    /// but it no longer reserves output space in the refresh limiter.
    fn retract(&mut self, index: usize) {
        let slot = self.queue.remove(index).unwrap();
        self.drop_slot(slot.kind);
        if let Some(i) = self.recent.iter().position(|t| *t == slot.due) {
            self.recent.remove(i);
        }
        if self.last_due == Some(slot.due) {
            self.last_due = self.recent.back().copied().max(self.last_output);
        }
    }

    fn schedule(&mut self, left: Duration, right: Duration, sample: Duration, kind: Kind) {
        if self.delayed_originals_only && kind == Kind::Generated {
            return; // No generated slot was planned, reserved or dropped.
        }
        let due = if self.enabled {
            sample + self.cfg.delay
        } else {
            sample
        };
        let (n, d) = self.rate();
        let spacing = Duration::from_nanos((SECOND * d / n) as u64);
        // If a jittered original needs a turn reserved by a pending generated
        // frame, cancel the synthetic turn, not the original. Already polled
        // work is irrevocable, and one original never evicts another for spacing.
        while self
            .last_due
            .is_some_and(|last| due.saturating_sub(last) < spacing)
        {
            if kind == Kind::Real
                && self.queue.back().is_some_and(|slot| {
                    slot.kind == Kind::Generated && Some(slot.due) == self.last_due
                })
            {
                self.retract(self.queue.len() - 1);
            } else {
                self.reject_slot(kind);
                return;
            }
        }
        // The truncation to ns cannot create an extra turn in a second.
        while self
            .recent
            .front()
            .is_some_and(|t| due.saturating_sub(*t) >= Duration::from_secs(1))
        {
            self.recent.pop_front();
        }
        if self.recent.len() >= n.div_ceil(d) as usize {
            let victim = (kind == Kind::Real)
                .then(|| {
                    self.queue.iter().rposition(|slot| {
                        slot.kind == Kind::Generated && self.recent.contains(&slot.due)
                    })
                })
                .flatten();
            if let Some(i) = victim {
                self.retract(i);
            } else {
                self.reject_slot(kind);
                return;
            }
        }
        if self.queue.len() == self.cfg.capacity {
            // Prefer queued originals under pressure. A newest real can replace
            // an older real only if no synthetic turn remains available.
            if let Some(i) = self
                .queue
                .iter()
                .position(|slot| slot.kind == Kind::Generated)
            {
                self.retract(i);
            } else if kind == Kind::Real {
                self.retract(0);
            } else {
                self.reject_slot(kind);
                return;
            }
        }
        self.recent.push_back(due);
        self.last_due = Some(due);
        match kind {
            Kind::Real => self.counts.planned_real += 1,
            Kind::Generated => self.counts.planned_generated += 1,
        }
        self.queue.push_back(Slot {
            left,
            right,
            due,
            kind,
            fraction: if kind == Kind::Real {
                0.0
            } else {
                (sample - left).as_secs_f64() / (right - left).as_secs_f64()
            },
        });
    }

    /// Si el consumidor está ocupado descarta el turno vencido, sin
    /// bloquear ni reintentar. No equivale a feedback de presentación.
    pub fn poll_ready(&mut self, now: Duration, ready: bool) -> Option<Slot> {
        let slot = self.poll(now)?;
        if ready {
            Some(slot)
        } else {
            self.drop_slot(slot.kind);
            None
        }
    }

    /// Devuelve como máximo el turno vencido más reciente. Caduca tras
    /// un período de refresco. Un reloj regresivo no consume turnos.
    pub fn poll(&mut self, now: Duration) -> Option<Slot> {
        if self.last_poll > Some(now) {
            return None;
        }
        self.last_poll = Some(now);
        // Sin B disponible, liberar A una vez al vencer su retardo.
        // Si hay una rejilla adaptativa, respetar su próximo turno.
        if let Some((a, sample)) = self.pending_original_sample() {
            if sample.checked_add(self.cfg.delay).is_some_and(|due| due <= now) {
                self.schedule(a, a, sample, Kind::Real);
                self.released = true;
            }
        }
        let mut ready = None;
        while self.queue.front().is_some_and(|s| s.due <= now) {
            let slot = self.queue.pop_front().unwrap();
            if (now - slot.due).as_nanos() * self.refresh.0 >= SECOND * self.refresh.1
                || (slot.kind == Kind::Generated
                    && ready.is_some_and(|old: Slot| old.kind == Kind::Real))
            {
                self.drop_slot(slot.kind);
            } else if let Some(old) = ready.replace(slot) {
                self.drop_slot(old.kind);
            }
        }
        if let Some(slot) = ready {
            self.last_output = Some(slot.due);
        }
        ready
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }
    fn config(mode: Mode) -> Config {
        Config {
            mode,
            refresh_hz: 144,
            min_source_fps: 20,
            delay: ms(50),
            capacity: 256,
        }
    }

    fn simulate(mode: Mode, base: u64, refresh: u32, expected: usize) {
        let mut p = Planner::new(Config {
            refresh_hz: refresh,
            ..config(mode)
        })
        .unwrap();
        for i in 0..=base {
            assert!(p.push(Duration::from_nanos(i * 1_000_000_000 / base), false));
        }
        let c = p.counts();
        assert_eq!(c.sources, base + 1); // El extremo derecho abre el segundo siguiente.
        assert_eq!(c.planned_real, base);
        assert_eq!(c.planned_generated, expected as u64 - base);
        assert_eq!(p.pending(), expected);
        for i in 0..expected {
            let due = p.queue.front().unwrap().due;
            let ideal = ms(50) + Duration::from_nanos((i * 1_000_000_000 / expected) as u64);
            assert!(due.abs_diff(ideal) <= Duration::from_nanos(1));
            let slot = p.poll(due).unwrap();
            assert!(p.poll(due).is_none());
            match slot.kind {
                Kind::Real => assert_eq!(slot.fraction, 0.0),
                Kind::Generated => {
                    assert!(slot.fraction > 0.0 && slot.fraction < 1.0);
                    let sample = slot.left + (slot.right - slot.left).mul_f64(slot.fraction);
                    assert_eq!(sample + ms(50), due);
                }
            }
        }
        assert_eq!(p.counts().dropped, 0);
    }

    #[test]
    fn matched_baseline_keeps_delay_and_originals_across_transition() {
        let mut p = Planner::new(Config {
            mode: Mode::X2, refresh_hz: 60, min_source_fps: 20,
            delay: ms(50), capacity: 24,
        }).unwrap();
        p.set_delayed_originals_only(true);
        assert!(p.push(ms(0), false));
        assert_eq!(p.next_original_deadline(), Some(ms(50)));
        assert!(p.push(ms(40), false));
        assert_eq!(p.counts().planned_generated, 0);
        assert!(p.poll(ms(49)).is_none());
        let a = p.poll(ms(50)).unwrap();
        assert_eq!(a.kind, Kind::Real);
        assert_eq!(a.left, ms(0));
        assert!(p.poll(ms(70)).is_none());
        assert_eq!(p.next_original_deadline(), Some(ms(90)));
        // Switch only synthetic scheduling. Original B is still pending.
        p.set_delayed_originals_only(false);
        assert!(p.push(ms(80), false));
        assert_eq!(p.counts().planned_generated, 1);
        assert_eq!(p.poll(ms(90)).unwrap().left, ms(40));
        let slot = p.queued().find(|s| s.kind == Kind::Generated).unwrap();
        assert_eq!(slot.due, ms(110));
        assert_eq!(p.next_original_deadline(), Some(ms(130)));
        p.set_delayed_originals_only(true);
        assert!(p.poll(ms(110)).is_none());
        assert_eq!(p.poll(ms(130)).unwrap().left, ms(80));
        assert_eq!(p.drop_counts().queued_real, 0);
        assert_eq!(p.drop_counts().rejected_real, 0);
        assert_eq!(p.drop_counts().queued_generated, 1);
    }

    #[test]
    fn fixed_and_adaptive() {
        simulate(Mode::X2, 30, 60, 60);
        simulate(Mode::X3, 30, 90, 90);
        simulate(Mode::X4, 30, 120, 120);
        simulate(Mode::Adaptive { target_fps: 144 }, 60, 144, 144);
        simulate(Mode::Adaptive { target_fps: 180 }, 60, 120, 120);
        simulate(Mode::X4, 30, 75, 75);
    }

    #[test]
    fn jitter_cut_and_minimum() {
        let mut p = Planner::new(Config {
            delay: ms(100),
            ..config(Mode::X2)
        })
        .unwrap();
        for t in [0, 17, 40] {
            assert!(p.push(ms(t), false));
        }
        assert!(!p.push(ms(40), false));
        assert!(!p.push(ms(30), false));
        assert!(p.push(ms(60), true));
        assert!(p.push(ms(120), false));
        assert!(p.push(ms(140), false));
        assert_eq!(p.counts().planned_generated, 3);
        assert_eq!(p.counts().planned_real, 5);
        for n in [100, 117, 140, 160, 220] {
            assert_eq!(p.poll(ms(n)).unwrap().kind, Kind::Real);
        }
        assert_eq!(p.poll(ms(230)).unwrap().fraction, 0.5);
    }

    #[test]
    fn pause_and_refresh() {
        let mut p = Planner::new(config(Mode::X4)).unwrap();
        p.push(ms(0), false);
        p.push(ms(40), false);
        assert_eq!(p.pending(), 4);
        p.pause();
        assert_eq!(p.pending(), 0);
        p.push(ms(500), false);
        assert_eq!(p.pending(), 0);
        p.push(ms(540), false);
        assert!(!p.set_refresh(0));
        assert!(p.set_refresh(50));
        assert_eq!(p.counts().dropped, 8);
        p.push(ms(580), false);
        p.push(ms(620), false);
        assert_eq!(p.pending(), 2);
        assert_eq!(p.poll(ms(630)).unwrap().kind, Kind::Real);
        assert_eq!(p.poll(ms(650)).unwrap().fraction, 0.5);
    }

    #[test]
    fn bounded_queue_and_expiry() {
        let mut p = Planner::new(Config {
            capacity: 2,
            ..config(Mode::X4)
        })
        .unwrap();
        p.push(ms(0), false);
        p.push(ms(40), false);
        assert_eq!(p.counts().dropped, 2);
        assert!(p.poll(ms(69)).is_none());
        assert!(p.poll(ms(68)).is_none());
        assert_eq!(p.poll(ms(81)).unwrap().due, ms(80));
        assert_eq!(p.counts().dropped, 3);
        p.push(ms(80), false);
        assert!(p.poll(ms(200)).is_none());
        assert_eq!(p.counts().dropped, 8);
        assert_eq!(p.pending(), 0);
    }
}

#[cfg(test)]
#[test]
fn short_delay_releases_original_once() {
    let mut p = Planner::new(Config {
        mode: Mode::X2,
        refresh_hz: 120,
        min_source_fps: 20,
        delay: Duration::ZERO,
        capacity: 2,
    })
    .unwrap();
    for i in 0..4 {
        let t = Duration::from_millis(i * 33);
        assert!(p.push(t, false));
        let slot = p.poll(t).unwrap();
        assert_eq!((slot.left, slot.right, slot.kind), (t, t, Kind::Real));
        assert!(p.poll(t).is_none());
    }
    assert_eq!(p.counts().planned_generated, 0);
    assert_eq!(p.counts().dropped, 0);
}

#[cfg(test)]
mod realtime;
