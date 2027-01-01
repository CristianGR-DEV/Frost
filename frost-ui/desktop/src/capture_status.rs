//! User-facing capture health. A lack of changes is not proof of a stalled
//! game: a static scene can legitimately yield identical source frames.
use crate::{
    live::{CaptureHealth, Stats},
    parity_ui::Session,
    Resolution,
};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CaptureState {
    AwaitingFrame,
    Presenting(Resolution),
    InactiveTarget,
    Unchanged,
    Reacquiring,
    UnverifiedFreshness,
}

pub fn attached(state: CaptureState) -> (Session, Option<String>) {
    let (label, detail) = match state {
        CaptureState::AwaitingFrame => (
            "Esperando captura",
            "Frost espera una imagen nueva de la ventana original. La capa no está visible.",
        ),
        CaptureState::Presenting(res) => {
            return (Session::Running(format!("Superposición · {res}")), None)
        }
        CaptureState::InactiveTarget => (
            "Capa suspendida",
            "La ventana original no está enfocada o visible. Vuelve a ella para reanudar.",
        ),
        CaptureState::UnverifiedFreshness => (
            "Sin imágenes nuevas",
            "Frost no ha observado fotogramas nuevos. La escena podría estar quieta. Si una imagen antigua sigue tapando el juego, pulsa Detener.",
        ),
        CaptureState::Reacquiring => (
            "Recuperando captura",
            "Frost deja el juego visible mientras comprueba dos imágenes distintas antes de volver a superponer.",
        ),
        CaptureState::Unchanged => (
            "Sin imágenes nuevas",
            "La capa se retiró para mostrar el juego. Una escena quieta también puede producir este estado. Si hay movimiento y no se logra reanudar, detén Frost.",
        ),
    };
    (Session::Suspended(label.into()), Some(detail.into()))
}

/// The backend owns capture health; the GUI never decides that an unchanged
/// static scene is a crash. Even Live with no actual output stays suspended.
pub fn from_stats(stats: Stats, stale: bool) -> (Session, Option<String>) {
    if stats.native_passthrough {
        return (
            Session::Suspended("Juego original · sin capa".into()),
            Some(format!(
                "{}. Frost deja visible el juego original: no se captura ni se copia. Generados por Frost: 0/s; FPS del juego y del monitor: N/D. El HUD de Frost no está visible. Detén Frost para cambiar los ajustes.",
                stats.generation_fallback.unwrap_or("Generación retirada"),
            )),
        );
    }
    let (mut session, mut detail) = attached(match stats.health {
        CaptureHealth::Waiting => CaptureState::AwaitingFrame,
        CaptureHealth::Live if stale => CaptureState::UnverifiedFreshness,
        CaptureHealth::Live => stats
            .output
            .map_or(CaptureState::AwaitingFrame, CaptureState::Presenting),
        CaptureHealth::UnchangedPassthrough => CaptureState::Unchanged,
        CaptureHealth::Reacquiring => CaptureState::Reacquiring,
        CaptureHealth::HiddenTarget => CaptureState::InactiveTarget,
    });
    if let Some(reason) = stats.generation_fallback {
        let message = format!("Sin generación: {reason}. Se mantienen originales y escalado si la capa está activa.");
        detail = Some(detail.map_or_else(|| message.clone(), |previous| format!("{previous} {message}")));
        if matches!(session, Session::Running(_)) {
            if let Some(res) = stats.output {
                session = Session::Running(format!("Solo originales · {res}"));
            }
        }
    }
    (session, detail)
}

/// The backend watchdog can expose the source even if the capture thread is
/// stalled. Guard the UI label independently: if no observed counters change,
/// never infer a running capture from a stale Live snapshot alone. The result
/// is only a freshness warning, not proof of game failure or an unmapped layer.
#[derive(Default)]
pub struct Freshness {
    last: Option<((u64, u64, u64), Instant)>,
    stale: bool,
}
impl Freshness {
    const UI_LIMIT: Duration = Duration::from_millis(350);
    pub fn reset(&mut self) {
        *self = Self::default();
    }
    pub fn observe(&mut self, now: Instant, stats: Stats) {
        if stats.health != CaptureHealth::Live || stats.output.is_none() {
            self.reset();
            return;
        }
        let progress = (stats.captured, stats.source, stats.presented);
        if let Some((old, before)) = self.last {
            if old == progress && now >= before {
                self.stale = now.duration_since(before) >= Self::UI_LIMIT;
                return;
            }
        }
        self.last = Some((progress, now));
        self.stale = false;
    }
    pub fn stale(&self) -> bool {
        self.stale
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn no_new_frames_is_not_a_crash_or_active_overlay() {
        let (session, Some(detail)) = attached(CaptureState::Unchanged) else {
            panic!("detail required")
        };
        assert_eq!(session, Session::Suspended("Sin imágenes nuevas".into()));
        assert!(detail.contains("escena quieta"));
        assert!(detail.contains("retiró"));
        assert!(detail.contains("reanudar"));
    }
    #[test]
    fn stale_backend_output_is_never_labelled_active() {
        let mut stats = Stats::default();
        stats.health = CaptureHealth::UnchangedPassthrough;
        stats.output = Some(Resolution::HD); // older output value must not win
        assert!(
            matches!(from_stats(stats, false), (Session::Suspended(label), Some(_)) if label == "Sin imágenes nuevas")
        );
        stats.health = CaptureHealth::Reacquiring;
        assert!(
            matches!(from_stats(stats, false), (Session::Suspended(label), Some(_)) if label == "Recuperando captura")
        );
        stats.health = CaptureHealth::HiddenTarget;
        assert!(
            matches!(from_stats(stats, false), (Session::Suspended(label), Some(_)) if label == "Capa suspendida")
        );
        stats.health = CaptureHealth::Live;
        assert!(matches!(
            from_stats(stats, false),
            (Session::Running(_), None)
        ));
        stats.output = None;
        assert!(matches!(
            from_stats(stats, false),
            (Session::Suspended(_), Some(_))
        ));
    }

    #[test]
    fn stale_live_heartbeat_warns_even_when_backend_tick_is_blocked() {
        let now = Instant::now();
        let mut stats = Stats::default();
        stats.health = CaptureHealth::Live;
        stats.output = Some(Resolution::HD);
        stats.captured = 20;
        let mut freshness = Freshness::default();
        freshness.observe(now, stats);
        freshness.observe(now + Duration::from_millis(349), stats);
        assert!(!freshness.stale());
        freshness.observe(now + Duration::from_millis(350), stats);
        assert!(freshness.stale());
        let (session, Some(detail)) = from_stats(stats, freshness.stale()) else {
            panic!("expected freshness warning")
        };
        assert!(matches!(session, Session::Suspended(_)));
        assert!(detail.contains("podría estar quieta"));
        assert!(!detail.contains("se retiró")); // UI cannot prove unmap.
        stats.captured += 1;
        freshness.observe(now + Duration::from_millis(400), stats);
        assert!(!freshness.stale());
        stats.health = CaptureHealth::HiddenTarget;
        freshness.observe(now + Duration::from_millis(500), stats);
        assert!(!freshness.stale());
    }

    #[test]
    fn originals_fallback_reason_visible_without_diagnostics() {
        let mut stats = Stats::default();
        stats.generation_fallback = Some("Presupuesto CPU insuficiente");
        stats.health = CaptureHealth::Live;
        stats.output = Some(Resolution::HD);
        let (session, detail) = from_stats(stats, false);
        assert!(matches!(session, Session::Running(label) if label.contains("Solo originales")));
        assert!(detail.unwrap().contains("Presupuesto CPU insuficiente"));
        let (session, detail) = from_stats(stats, true);
        assert!(matches!(session, Session::Suspended(_)));
        assert!(detail.unwrap().contains("Presupuesto CPU insuficiente"));
    }

    #[test]
    fn native_passthrough_never_claims_stalled_game_or_active_copy() {
        let stats = Stats {
            native_passthrough: true,
            generation_fallback: Some("No se puede medir la carga de la GPU seleccionada"),
            ..Stats::default()
        };
        let (session, Some(detail)) = from_stats(stats, false) else { panic!("detail") };
        assert_eq!(session, Session::Suspended("Juego original · sin capa".into()));
        assert!(detail.contains("no se captura ni se copia"));
        assert!(detail.contains("No se puede medir la carga"));
        assert!(detail.contains("Generados por Frost: 0/s"));
        assert!(detail.contains("FPS del juego y del monitor: N/D"));
        assert!(!detail.contains("Sin imágenes nuevas"));
    }

    #[test]
    fn startup_focus_and_active_output_are_distinct() {
        assert!(
            matches!(attached(CaptureState::AwaitingFrame), (Session::Suspended(label), Some(_)) if label == "Esperando captura")
        );
        assert!(
            matches!(attached(CaptureState::InactiveTarget), (Session::Suspended(label), Some(_)) if label == "Capa suspendida")
        );
        assert_eq!(
            attached(CaptureState::Presenting(Resolution::HD)),
            (Session::Running("Superposición · 1280 × 720".into()), None)
        );
    }
}
