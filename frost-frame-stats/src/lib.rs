//! Una instancia por swapchain y ventana fija [inicio, fin). Todos los tiempos
//! son desplazamientos desde el mismo origen monotónico. El llamante dirige
//! los eventos a su ventana y conserva la instancia para feedback tardío.

pub mod adaptive;
pub mod cadence;
pub mod rolling;
pub mod history;

use std::{collections::BTreeMap, time::Duration};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Real,
    Generated,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Feedback {
    /// Instante efectivo de presentación, no el de llegada del feedback.
    Presented(Duration),
    Discarded,
}

/// Identifica un envío incluso si se reutiliza el ID tras recrear la swapchain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubmissionId {
    pub generation: u64,
    pub id: u64,
}

/// Tasas por segundo y separaciones entre eventos consecutivos de cada serie.
#[derive(Debug)]
pub struct Stats {
    pub source_fps: f64,
    pub real_sent_fps: f64,
    pub generated_sent_fps: f64,
    pub sent_fps: f64,
    /// Presentaciones confirmadas de los envíos de esta ventana por segundo.
    /// Sin feedback es None. Con respuestas pendientes la tasa es parcial
    /// y no representa los FPS físicos exactos.
    pub displayed_fps: Option<f64>,
    /// Envíos con presentación confirmada.
    pub confirmed_presented: usize,
    /// Envíos sin confirmación de presentación ni descarte.
    pub pending_feedback: usize,
    pub discarded: usize,
    pub source_gaps: Vec<Duration>,
    pub submission_gaps: Vec<Duration>,
    pub presentation_gaps: Vec<Duration>,
}

struct Submission {
    at: Duration,
    kind: Kind,
    feedback: Option<Feedback>,
}

/// Los métodos de registro devuelven false al rechazar un evento sin cambios.
pub struct Window {
    generation: u64,
    start: Duration,
    end: Duration,
    sources: Vec<Duration>,
    sent: BTreeMap<u64, Submission>,
    send_times: Vec<Duration>,
}

impl Window {
    /// Devuelve None para una ventana vacía o con fin no representable.
    pub fn new(generation: u64, start: Duration, length: Duration) -> Option<Self> {
        if length.is_zero() {
            return None;
        }
        Some(Self {
            generation,
            start,
            end: start.checked_add(length)?,
            sources: Vec::new(),
            sent: BTreeMap::new(),
            send_times: Vec::new(),
        })
    }

    /// Descarta la historia y exige una generación mayor. Conserva la duración.
    pub fn reset(&mut self, generation: u64, start: Duration) -> bool {
        if generation <= self.generation {
            return false;
        }
        match Self::new(generation, start, self.end - self.start) {
            Some(next) => {
                *self = next;
                true
            }
            None => false,
        }
    }

    /// La marca temporal identifica la muestra de fuente. Debe crecer estrictamente.
    pub fn source(&mut self, generation: u64, at: Duration) -> bool {
        if generation != self.generation
            || !(self.start..self.end).contains(&at)
            || self.sources.last() >= Some(&at)
        {
            return false;
        }
        self.sources.push(at);
        true
    }

    /// IDs únicos por ventana y generación. El reloj de envíos crece
    /// estrictamente y es independiente del de fuente.
    pub fn submit(&mut self, key: SubmissionId, at: Duration, kind: Kind) -> bool {
        if key.generation != self.generation
            || !(self.start..self.end).contains(&at)
            || self.send_times.last() >= Some(&at)
            || self.sent.contains_key(&key.id)
        {
            return false;
        }
        self.sent.insert(
            key.id,
            Submission {
                at,
                kind,
                feedback: None,
            },
        );
        self.send_times.push(at);
        true
    }

    /// Acepta un único resultado por envío, en cualquier orden.
    pub fn feedback(&mut self, key: SubmissionId, result: Feedback) -> bool {
        if key.generation != self.generation {
            return false;
        }
        let sent = match self.sent.get_mut(&key.id) {
            Some(s) if s.feedback.is_none() => s,
            _ => return false,
        };
        if matches!(result, Feedback::Presented(t) if t < sent.at) {
            return false;
        }
        sent.feedback = Some(result);
        true
    }

    /// Atribuye resultados a la ventana del envío, incluso si se presentó
    /// después del cierre. Sin feedback, displayed_fps es None.
    pub fn stats(&self) -> Stats {
        fn gaps(times: &[Duration]) -> Vec<Duration> {
            times.windows(2).map(|w| w[1] - w[0]).collect()
        }
        let rate = |n: usize| n as f64 / (self.end - self.start).as_secs_f64();
        let mut displayed = Vec::new();
        let mut real = 0;
        let mut discarded = 0;
        for s in self.sent.values() {
            if s.kind == Kind::Real {
                real += 1;
            }
            match s.feedback {
                Some(Feedback::Presented(t)) => displayed.push(t),
                Some(Feedback::Discarded) => discarded += 1,
                None => (),
            }
        }
        displayed.sort_unstable();
        Stats {
            source_fps: rate(self.sources.len()),
            real_sent_fps: rate(real),
            generated_sent_fps: rate(self.sent.len() - real),
            sent_fps: rate(self.sent.len()),
            displayed_fps: (discarded + displayed.len() > 0).then_some(rate(displayed.len())),
            confirmed_presented: displayed.len(),
            pending_feedback: self.sent.len() - displayed.len() - discarded,
            discarded,
            source_gaps: gaps(&self.sources),
            submission_gaps: gaps(&self.send_times),
            presentation_gaps: gaps(&displayed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Duration as D;

    fn key(id: u64) -> SubmissionId {
        SubmissionId { generation: 1, id }
    }
    fn window() -> Window {
        Window::new(1, D::ZERO, D::from_secs(1)).unwrap()
    }

    #[test]
    fn alternating_frames() {
        let mut w = window();
        for i in 0..120 {
            let at = D::from_nanos(i * 1_000_000_000 / 120);
            let kind = if i % 2 == 0 {
                assert!(w.source(1, at));
                Kind::Real
            } else {
                Kind::Generated
            };
            assert!(w.submit(key(i), at, kind));
            let result = if i % 12 == 11 {
                Feedback::Discarded
            } else {
                Feedback::Presented(at + D::from_millis(2))
            };
            assert!(w.feedback(key(i), result));
        }
        let s = w.stats();
        assert_eq!((s.confirmed_presented, s.pending_feedback), (110, 0));
        assert_eq!(
            (s.source_fps, s.real_sent_fps, s.generated_sent_fps),
            (60., 60., 60.)
        );
        assert_eq!(
            (s.sent_fps, s.displayed_fps, s.discarded),
            (120., Some(110.), 10)
        );
        assert_eq!(
            (
                s.source_gaps.len(),
                s.submission_gaps.len(),
                s.presentation_gaps.len()
            ),
            (59, 119, 109)
        );
        assert!(s
            .source_gaps
            .iter()
            .all(|d| (16_666_666..=16_666_667).contains(&d.as_nanos())));
        assert!(s
            .submission_gaps
            .iter()
            .all(|d| (8_333_333..=8_333_334).contains(&d.as_nanos())));
        assert_eq!(
            s.presentation_gaps
                .iter()
                .filter(|d| **d > D::from_millis(10))
                .count(),
            9
        );
    }

    #[test]
    fn zero_generation_and_window_edges() {
        let mut w = Window::new(1, D::from_secs(1), D::from_millis(500)).unwrap();
        assert!(!w.source(1, D::ZERO));
        assert!(w.source(1, D::from_secs(1)));
        assert!(w.submit(key(0), D::from_secs(1), Kind::Real));
        assert!(!w.submit(key(1), D::from_millis(1500), Kind::Generated));
        let s = w.stats();
        assert_eq!((s.confirmed_presented, s.pending_feedback), (0, 1));
        assert_eq!(
            (
                s.source_fps,
                s.sent_fps,
                s.generated_sent_fps,
                s.displayed_fps
            ),
            (2., 2., 0., None)
        );
        assert!(w.feedback(key(0), Feedback::Discarded));
        assert_eq!(w.stats().displayed_fps, Some(0.));
    }

    #[test]
    fn duplicates_and_late_feedback() {
        let mut w = window();
        let ms = D::from_millis;
        assert!(w.source(1, ms(1)));
        assert!(!w.source(1, ms(1)));
        assert!(w.submit(key(1), ms(2), Kind::Real));
        assert!(!w.submit(key(1), ms(3), Kind::Generated));
        assert!(!w.submit(key(2), ms(1), Kind::Real));
        assert!(w.submit(key(2), ms(5), Kind::Generated));
        assert!(!w.feedback(key(3), Feedback::Discarded));
        assert!(!w.feedback(key(2), Feedback::Presented(ms(4))));
        assert!(w.feedback(key(2), Feedback::Presented(ms(1010))));
        assert!(!w.feedback(key(2), Feedback::Discarded));
        let s = w.stats();
        assert_eq!(s.displayed_fps, Some(1.));
        assert_eq!((s.confirmed_presented, s.pending_feedback), (1, 1));
        assert!(w.feedback(key(1), Feedback::Presented(ms(990))));
        assert_eq!(w.stats().presentation_gaps, vec![ms(20)]);
    }

    #[test]
    fn recreation_isolates_reused_ids() {
        let mut w = window();
        assert!(w.source(1, D::ZERO));
        assert!(w.submit(key(7), D::ZERO, Kind::Real));
        assert!(w.reset(2, D::ZERO));
        assert!(!w.reset(1, D::ZERO));
        assert_eq!(w.stats().source_fps, 0.);
        let new = SubmissionId {
            generation: 2,
            id: 7,
        };
        assert!(w.submit(new, D::ZERO, Kind::Real));
        assert!(!w.feedback(key(7), Feedback::Discarded));
        assert_eq!(w.stats().displayed_fps, None);
        assert!(w.feedback(new, Feedback::Presented(D::ZERO)));
    }
}
