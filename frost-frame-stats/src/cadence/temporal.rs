//! Adaptador de planificación a render temporal. Mantenga un registro de
//! fuentes vivas indexado por timestamp, con IDs únicos por generación.
//! Para un Slot real solo hace falta la fuente izquierda. Para uno generado
//! retenga ambos originales hasta terminar su uso. Si falta uno, descarte
//! la solicitud. Nunca reutilice el ID de fuente como ID de envío implícito.
//!
//! Tras renderizar, registre el envío efectivo en Window con su hora y un
//! SubmissionId independiente. El feedback posterior usa ese mismo ID.
//! Ninguna operación de este módulo modifica las estadísticas de Window.

use super::{Kind, Planner, Slot};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Source {
    pub id: u64,
    pub at: Duration,
}

/// Solicitud prevista. right_id ausente indica copia del original (0/1).
/// La fracción de un intermedio es exacta en nanosegundos, sin reducir.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request {
    pub left_id: u64,
    pub right_id: Option<u64>,
    pub numerator: u64,
    pub denominator: u64,
    pub target: Duration,
}

impl Planner {
    /// Convierta el turno de este planificador antes de cambiar de escena.
    /// Comprueba los timestamps de los originales y reconstruye la fracción
    /// desde el tiempo previsto, sin redondear la aproximación f64 de Slot.
    pub fn request(&self, slot: Slot, left: Source, right: Option<Source>) -> Option<Request> {
        if left.at != slot.left || slot.due < left.at {
            return None;
        }
        let mut req = Request {
            left_id: left.id,
            right_id: None,
            numerator: 0,
            denominator: 1,
            target: slot.due,
        };
        if slot.kind == Kind::Generated {
            let b = right?;
            if !self.enabled || self.delayed_originals_only || b.id == left.id || b.at != slot.right {
                return None;
            }
            let sample = slot.due.checked_sub(self.cfg.delay)?;
            if !(left.at < sample && sample < b.at) {
                return None;
            }
            req.right_id = Some(b.id);
            req.numerator = (sample - left.at).as_nanos().try_into().ok()?;
            req.denominator = (b.at - left.at).as_nanos().try_into().ok()?;
        }
        Some(req)
    }
}
