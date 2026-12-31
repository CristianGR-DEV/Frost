//! Control de una salida X11 o Wayland. Un único propietario serializa eventos,
//! cambios de época y envíos. Puede transferir Job al renderer y devolverlo
//! por un canal acotado. El renderer consulta Job::cancelled y conserva Job
//! hasta que sea seguro liberar las texturas. La cancelación es cooperativa.
//!
//! 1. Cree Session y llame a start para iniciar, reiniciar, cambiar tamaño,
//!    FPS, modo o refresco. Un corte duro usa cut antes del nuevo original.
//! 2. Entregue originales con source antes de poll. Use el mismo reloj
//!    monotónico por época. El ID de fuente crece dentro de cada época.
//! 3. Llame a poll incluso bajo carga. Devuelva el Job a submit solo cuando
//!    esté listo. La función de envío se ejecuta tras verificar la vigencia.
//!    Si falla el render, basta soltar Job. No presente desde el trabajador.
//! 4. Envíe feedback del compositor con el SubmissionId devuelto. Para tasas
//!    por ventana replique únicamente fuentes, envíos exitosos y feedback
//!    aceptado en crate::Window. Un objetivo previsto nunca confirma salida.
//! 5. stop permite volver a iniciar. close es definitivo. Drene los trabajos
//!    externos cancelados antes de destruir el dispositivo.

use super::{
    temporal::{Request, Source},
    Config, Counts, Kind, Planner,
};
use crate::{Feedback, SubmissionId};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Weak,
    },
    time::Duration,
};

/// Límites globales, incluso entre épocas. Config::capacity acota los turnos.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub jobs: usize,
    pub feedback: usize,
    /// Suma de tamaños declarados de fuentes retenidas, sin memoria interna
    /// del backend ni buffers de salida creados por el trabajador.
    pub source_bytes: usize,
    /// Edad máxima desde el objetivo previsto hasta el envío.
    pub max_lateness: Duration,
}

#[derive(Clone, Copy, Debug)]
pub struct Output {
    pub size: (u32, u32),
    pub config: Config,
    /// Sustituye el refresco entero si se especifica.
    pub refresh: Option<(u32, u32)>,
    pub enabled: bool,
}

/// Totales de sesión. Los descartes del plan, del renderer y del compositor
/// pertenecen a etapas distintas. El feedback perdido queda sin clasificar.
#[derive(Clone, Copy, Debug, Default)]
pub struct Totals {
    pub plan: Counts,
    pub rejected_memory: u64,
    pub render_dropped: u64,
    pub sent_real: u64,
    pub sent_generated: u64,
    pub presented: u64,
    pub discarded: u64,
    pub feedback_lost: u64,
    pub pending_feedback: usize,
}

struct Frame<T> {
    source: Source,
    data: T,
    // Rust destruye los campos en orden. Liberar el presupuesto después de T.
    _reservation: Reservation,
}

struct Reservation {
    bytes: usize,
    used: Arc<AtomicUsize>,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.used.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

/// Trabajo de un solo uso. Solo Session::submit puede convertirlo en envío.
pub struct Job<T> {
    key: SubmissionId,
    request: Request,
    left: Arc<Frame<T>>,
    right: Option<Arc<Frame<T>>>,
    cancel: Arc<AtomicBool>,
}

impl<T> Job<T> {
    pub fn epoch(&self) -> u64 {
        self.key.generation
    }
    pub fn request(&self) -> Request {
        self.request
    }
    pub fn sources(&self) -> (&T, Option<&T>) {
        (&self.left.data, self.right.as_ref().map(|f| &f.data))
    }
    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }
}

struct Ticket {
    cancel: Weak<AtomicBool>,
    target: Duration,
}

pub struct Session<T> {
    limits: Limits,
    output: Option<Output>,
    planner: Option<Planner>,
    epoch: u64,
    closed: bool,
    serial: u64,
    last_source: Option<u64>,
    clock: Option<Duration>,
    last_sent: Option<(u64, Duration)>,
    frames: BTreeMap<Duration, Arc<Frame<T>>>,
    used: Arc<AtomicUsize>,
    jobs: BTreeMap<u64, Ticket>,
    feedback: BTreeMap<u64, Duration>,
    totals: Totals,
}

impl<T> Session<T> {
    /// Inicialmente detenida. Ninguna cola puede superar 4096 entradas.
    pub fn new(limits: Limits) -> Option<Self> {
        if !(1..=4096).contains(&limits.jobs)
            || !(1..=4096).contains(&limits.feedback)
            || limits.source_bytes == 0
            || limits.max_lateness.is_zero()
        {
            return None;
        }
        Some(Self {
            limits,
            output: None,
            planner: None,
            epoch: 0,
            closed: false,
            serial: 0,
            last_source: None,
            clock: None,
            last_sent: None,
            frames: BTreeMap::new(),
            used: Arc::new(AtomicUsize::new(0)),
            jobs: BTreeMap::new(),
            feedback: BTreeMap::new(),
            totals: Totals::default(),
        })
    }

    pub fn epoch(&self) -> Option<u64> {
        self.output.map(|_| self.epoch)
    }
    pub fn bytes(&self) -> usize {
        self.used.load(Ordering::Acquire)
    }
    pub fn pending(&self) -> usize {
        self.planner.as_ref().map_or(0, Planner::pending)
    }

    /// Rechaza una configuración inválida sin interrumpir la época vigente.
    pub fn start(&mut self, output: Output) -> Option<u64> {
        if self.closed || output.size.0 == 0 || output.size.1 == 0 {
            return None;
        }
        let epoch = self.epoch.checked_add(1)?;
        let mut p = Planner::new(output.config)?;
        if let Some((n, d)) = output.refresh {
            if !p.set_refresh_ratio(n, d) {
                return None;
            }
        }
        p.set_enabled(output.enabled);
        self.stop();
        p.counts = self.totals.plan;
        self.epoch = epoch;
        self.output = Some(output);
        self.planner = Some(p);
        Some(epoch)
    }

    pub fn cut(&mut self) -> Option<u64> {
        self.start(self.output?)
    }

    pub fn stop(&mut self) {
        if let Some(mut p) = self.planner.take() {
            p.pause();
            self.totals.plan = p.counts();
        }
        self.output = None;
        self.frames.clear();
        self.last_source = None;
        self.last_sent = None;
        self.clock = None;
        self.totals.feedback_lost += self.feedback.len() as u64;
        self.feedback.clear();
        self.reap(None);
    }

    pub fn close(&mut self) {
        self.stop();
        self.closed = true;
    }

    // Los trabajos cancelados siguen reservando capacidad hasta que su
    // propietario los suelta. Se contabiliza cada baja una sola vez.
    fn reap(&mut self, now: Option<Duration>) {
        self.jobs.retain(|_, ticket| {
            let Some(flag) = ticket.cancel.upgrade() else {
                self.totals.render_dropped += 1;
                return false;
            };
            if now.is_none_or(|t| t.saturating_sub(ticket.target) > self.limits.max_lateness) {
                flag.store(true, Ordering::Release);
            }
            true
        });
    }

    pub fn in_flight(&mut self) -> usize {
        self.reap(self.clock);
        self.jobs.len()
    }

    pub fn totals(&mut self) -> Totals {
        self.reap(self.clock);
        let mut t = self.totals;
        if let Some(p) = &self.planner {
            t.plan = p.counts();
        }
        t.pending_feedback = self.feedback.len();
        t
    }

    fn prune(&mut self) {
        let Some(p) = &self.planner else { return };
        let mut keep = BTreeSet::new();
        if !p.released {
            keep.extend(p.previous);
        }
        for slot in &p.queue {
            keep.insert(slot.left);
            if slot.kind == Kind::Generated {
                keep.insert(slot.right);
            }
        }
        self.frames.retain(|t, _| keep.contains(t));
    }

    /// Devuelve la fuente al llamante si no la admite. El tamaño declarado
    /// debe incluir todos los buffers retenidos por el recurso. Las capturas
    /// pueden llegar con retraso si sus timestamps mantienen el orden de fuente.
    pub fn source(&mut self, epoch: u64, source: Source, data: T, bytes: usize) -> Result<(), T> {
        if self.epoch() != Some(epoch) || self.last_source >= Some(source.id) || bytes == 0 {
            return Err(data);
        }
        if bytes > self.limits.source_bytes - self.bytes() {
            self.totals.rejected_memory += 1;
            return Err(data);
        }
        if !self.planner.as_mut().unwrap().push(source.at, false) {
            return Err(data);
        }
        self.clock = self.clock.max(Some(source.at));
        self.last_source = Some(source.id);
        self.used.fetch_add(bytes, Ordering::AcqRel);
        self.frames.insert(
            source.at,
            Arc::new(Frame {
                source,
                data,
                _reservation: Reservation {
                    bytes,
                    used: self.used.clone(),
                },
            }),
        );
        self.prune();
        Ok(())
    }

    /// Descarta turnos vencidos si no hay capacidad o el backend está ocupado.
    pub fn poll(&mut self, now: Duration, ready: bool) -> Option<Job<T>> {
        if self.clock > Some(now) {
            return None;
        }
        self.clock = Some(now);
        self.reap(Some(now));
        let p = self.planner.as_mut()?;
        let available = ready && self.jobs.len() < self.limits.jobs && self.serial < u64::MAX;
        let before = p.counts.dropped;
        let slot = p.poll_ready(now, available);
        if slot.is_none() && before == p.counts.dropped && !p.released {
            return None;
        }
        let job = slot.and_then(|s| {
            if now - s.due > self.limits.max_lateness {
                return None;
            }
            let left = self.frames.get(&s.left)?.clone();
            let right = if s.kind == Kind::Generated {
                Some(self.frames.get(&s.right)?.clone())
            } else {
                None
            };
            let request = p.request(s, left.source, right.as_ref().map(|f| f.source))?;
            self.serial += 1;
            let key = SubmissionId {
                generation: self.epoch,
                id: self.serial,
            };
            let cancel = Arc::new(AtomicBool::new(false));
            self.jobs.insert(
                key.id,
                Ticket {
                    cancel: Arc::downgrade(&cancel),
                    target: s.due,
                },
            );
            Some(Job {
                key,
                request,
                left,
                right,
                cancel,
            })
        });
        if slot.is_some() && job.is_none() {
            self.totals.render_dropped += 1;
        }
        self.prune();
        job
    }

    /// Consume el resultado en el hilo propietario. Use el instante de envío
    /// actual. La operación síncrona debe devolver true solo si el backend
    /// aceptó el envío. Un resultado inválido nunca ejecuta la operación.
    pub fn submit(
        &mut self,
        job: Job<T>,
        now: Duration,
        send: impl FnOnce(SubmissionId, &Job<T>) -> bool,
    ) -> Option<SubmissionId> {
        let key = job.key;
        let ticket = self.jobs.get(&key.id)?;
        if !ticket.cancel.ptr_eq(&Arc::downgrade(&job.cancel)) {
            return None;
        }
        self.jobs.remove(&key.id);
        if self.epoch() != Some(key.generation)
            || job.cancelled()
            || self.clock > Some(now)
            || now < job.request.target
            || now - job.request.target > self.limits.max_lateness
            || self
                .last_sent
                .is_some_and(|(id, t)| key.id <= id || now <= t)
        {
            self.totals.render_dropped += 1;
            return None;
        }
        self.clock = Some(now);
        self.reap(Some(now));
        if !send(key, &job) {
            self.totals.render_dropped += 1;
            return None;
        }
        self.last_sent = Some((key.id, now));
        for (_, older) in self.jobs.range(..key.id) {
            if let Some(flag) = older.cancel.upgrade() {
                flag.store(true, Ordering::Release);
            }
        }
        if job.right.is_some() {
            self.totals.sent_generated += 1;
        } else {
            self.totals.sent_real += 1;
        }
        if self.feedback.len() == self.limits.feedback {
            self.feedback.pop_first();
            self.totals.feedback_lost += 1;
        }
        self.feedback.insert(key.id, now);
        Some(key)
    }

    /// Solo una confirmación por envío. Al saturarse la tabla se olvida el
    /// más antiguo sin atribuirle presentación ni descarte.
    pub fn feedback(&mut self, key: SubmissionId, feedback: Feedback) -> bool {
        if self.epoch() != Some(key.generation) {
            return false;
        }
        let Some(&sent) = self.feedback.get(&key.id) else {
            return false;
        };
        match feedback {
            Feedback::Presented(t) if t < sent => return false,
            Feedback::Presented(_) => self.totals.presented += 1,
            Feedback::Discarded => self.totals.discarded += 1,
        }
        self.feedback.remove(&key.id);
        true
    }
}

impl<T> Drop for Session<T> {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests;
