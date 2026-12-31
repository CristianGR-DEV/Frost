//! Núcleo del modo externo. La interfaz mostrará los segundos de Countdown y
//! llamará a tick con un reloj monotónico, también mientras espera al backend.
//! En Wayland el portal puede solicitar selección y consentimiento. Si no se
//! puede verificar que la fuente autorizada coincide con la elegida, se falla.
//! No se puede inyectar una capa Vulkan en un proceso ya abierto con este flujo.
//! El modo externo usará captura y presentación sin cambiar ajustes del juego.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

pub const DELAY: Duration = Duration::from_secs(5);

/// Clave estable de una instancia de ventana, sin reutilizar tras su cierre.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target(u64);

impl Target {
    pub fn new(key: u64) -> Self {
        Self(key)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
    Window(Target),
    Frost,
    Desktop,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    InvalidFocus,
    BackendUnavailable,
    PermissionDenied,
    WrongTarget,
    Timeout,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Countdown { seconds: u8 },
    Selecting(Target),
    Active(Target),
    Error(Failure),
}

/// Identidad única incluso si se recrea el controlador.
#[derive(Clone, Debug)]
pub struct Session(Arc<()>);

/// El adaptador debe cancelar la solicitud al soltar Request y liberar la
/// fuente al soltar Capture. Tras completar, Request ya no controla la fuente.
pub trait Provider {
    type Request;
    type Capture;
    fn focused(&mut self) -> Focus;
    /// Solo solicita autorización, sin iniciar captura. Devolver un error si
    /// falta el backend o el permiso ya fue denegado. No volver a mirar el foco.
    fn request(&mut self, session: Session, target: Target) -> Result<Self::Request, Failure>;
}

/// El proveedor debe acreditar permiso e identidad real antes de entregar
/// una fuente. No se deben consumir fotogramas hasta entrar en Active.
pub struct Source<C> {
    pub target: Target,
    pub authorized: bool,
    pub capture: C,
}

enum State<P: Provider> {
    Idle,
    Countdown(Instant, u8),
    Selecting(Session, Target, Instant, P::Request),
    Active(Session, Target, P::Capture),
    Error(Failure),
}

pub struct Controller<P: Provider> {
    state: State<P>,
    timeout: Duration,
}

impl<P: Provider> Controller<P> {
    /// El plazo para responder empieza al solicitar autorización.
    pub fn new(timeout: Duration) -> Self {
        Self {
            state: State::Idle,
            timeout,
        }
    }

    pub fn phase(&self) -> Phase {
        match &self.state {
            State::Idle => Phase::Idle,
            State::Countdown(_, seconds) => Phase::Countdown { seconds: *seconds },
            State::Selecting(_, t, ..) => Phase::Selecting(*t),
            State::Active(_, t, _) => Phase::Active(*t),
            State::Error(e) => Phase::Error(*e),
        }
    }

    /// Reiniciar también libera cualquier solicitud o fuente anterior.
    pub fn start(&mut self, now: Instant) {
        self.state = State::Countdown(now, DELAY.as_secs() as u8);
    }

    pub fn stop(&mut self) {
        self.state = State::Idle;
    }
    pub fn cancel(&mut self) {
        self.stop();
    }

    pub fn target_closed(&mut self, session: &Session) {
        match &self.state {
            State::Selecting(s, ..) | State::Active(s, ..) if Arc::ptr_eq(&s.0, &session.0) => {
                self.stop()
            }
            _ => {}
        }
    }

    /// Consultar el foco una vez en el primer tick a partir de los cinco segundos.
    pub fn tick(&mut self, now: Instant, provider: &mut P) {
        match &mut self.state {
            State::Countdown(start, seconds) => {
                let elapsed = now.duration_since(*start);
                if elapsed < DELAY {
                    *seconds = (DELAY.as_secs() - elapsed.as_secs()) as u8;
                    return;
                }
                let target = match provider.focused() {
                    Focus::Window(t) => t,
                    _ => {
                        self.state = State::Error(Failure::InvalidFocus);
                        return;
                    }
                };
                let session = Session(Arc::new(()));
                self.state = match provider.request(session.clone(), target) {
                    Ok(request) => State::Selecting(session, target, now, request),
                    Err(e) => State::Error(e),
                };
            }
            State::Selecting(_, _, since, _) if now.duration_since(*since) >= self.timeout => {
                self.state = State::Error(Failure::Timeout);
            }
            _ => {}
        }
    }

    /// Descarta respuestas obsoletas, incluso si el nuevo objetivo es el mismo.
    pub fn complete(
        &mut self,
        now: Instant,
        session: &Session,
        result: Result<Source<P::Capture>, Failure>,
    ) {
        let State::Selecting(current, target, since, _) = &self.state else {
            return;
        };
        if !Arc::ptr_eq(&current.0, &session.0) {
            return;
        }
        self.state = if now.duration_since(*since) >= self.timeout {
            State::Error(Failure::Timeout)
        } else {
            match result {
                Err(e) => State::Error(e),
                Ok(src) if !src.authorized => State::Error(Failure::PermissionDenied),
                Ok(src) if src.target != *target => State::Error(Failure::WrongTarget),
                Ok(src) => State::Active(current.clone(), *target, src.capture),
            }
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;
    const A: Target = Target(1);
    const B: Target = Target(2);

    struct Mock {
        focus: Focus,
        calls: usize,
        requests: Vec<(Session, Target)>,
        error: Option<Failure>,
        resource: Rc<()>,
    }
    impl Provider for Mock {
        type Request = Rc<()>;
        type Capture = Rc<()>;
        fn focused(&mut self) -> Focus {
            self.calls += 1;
            self.focus
        }
        fn request(&mut self, s: Session, t: Target) -> Result<Rc<()>, Failure> {
            self.requests.push((s, t));
            match self.error {
                Some(e) => Err(e),
                None => Ok(self.resource.clone()),
            }
        }
    }
    impl Mock {
        fn source(&self, target: Target, authorized: bool) -> Result<Source<Rc<()>>, Failure> {
            Ok(Source {
                target,
                authorized,
                capture: self.resource.clone(),
            })
        }
    }
    fn setup() -> (Controller<Mock>, Mock, Instant) {
        let now = Instant::now();
        let mut c = Controller::new(Duration::from_secs(2));
        assert_eq!(c.phase(), Phase::Idle);
        c.start(now);
        (
            c,
            Mock {
                focus: Focus::Window(A),
                calls: 0,
                requests: vec![],
                error: None,
                resource: Rc::new(()),
            },
            now,
        )
    }

    #[test]
    fn exact_countdown_and_locked_focus() {
        let (mut c, mut p, t) = setup();
        for i in 0..5 {
            c.tick(t + Duration::from_secs(i), &mut p);
            assert_eq!(
                c.phase(),
                Phase::Countdown {
                    seconds: 5 - i as u8
                }
            );
        }
        let end = t + Duration::from_secs(5);
        c.tick(end - Duration::from_nanos(1), &mut p);
        assert_eq!(p.calls, 0);
        p.focus = Focus::Window(B);
        c.tick(end, &mut p);
        c.tick(end, &mut p);
        assert_eq!(c.phase(), Phase::Selecting(B));
        assert_eq!(p.requests.len(), 1);
        assert_eq!(p.requests[0].1, B);
        let s = &p.requests[0].0.clone();
        c.complete(end, s, p.source(B, true));
        p.focus = Focus::Window(A);
        c.tick(end + DELAY, &mut p);
        assert_eq!(c.phase(), Phase::Active(B));
        assert_eq!(p.calls, 1);
        assert_eq!(Rc::strong_count(&p.resource), 2);
        c.target_closed(s);
        assert_eq!(c.phase(), Phase::Idle);
        assert_eq!(Rc::strong_count(&p.resource), 1);
    }

    #[test]
    fn cancel_before_focus() {
        let (mut c, mut p, t) = setup();
        c.cancel();
        c.tick(t + DELAY, &mut p);
        assert_eq!(p.calls, 0);
        assert_eq!(c.phase(), Phase::Idle);
    }

    #[test]
    fn invalid_focus_never_requests() {
        for focus in [Focus::None, Focus::Desktop, Focus::Frost] {
            let (mut c, mut p, t) = setup();
            p.focus = focus;
            c.tick(t + DELAY, &mut p);
            assert_eq!(c.phase(), Phase::Error(Failure::InvalidFocus));
            assert!(p.requests.is_empty());
        }
    }

    #[test]
    fn unavailable_or_denied() {
        for e in [Failure::BackendUnavailable, Failure::PermissionDenied] {
            let (mut c, mut p, t) = setup();
            p.error = Some(e);
            c.tick(t + DELAY, &mut p);
            assert_eq!(c.phase(), Phase::Error(e));
        }
    }

    #[test]
    fn verify_source() {
        for (target, allowed, e) in [
            (B, true, Failure::WrongTarget),
            (A, false, Failure::PermissionDenied),
        ] {
            let (mut c, mut p, t) = setup();
            c.tick(t + DELAY, &mut p);
            c.complete(t + DELAY, &p.requests[0].0, p.source(target, allowed));
            assert_eq!(c.phase(), Phase::Error(e));
            assert_eq!(Rc::strong_count(&p.resource), 1);
        }
    }

    #[test]
    fn cancelled_session_cannot_affect_restart() {
        let (mut c, mut p, t) = setup();
        c.tick(t + DELAY, &mut p);
        c.cancel();
        assert_eq!(Rc::strong_count(&p.resource), 1);
        c.start(t + DELAY);
        let end = t + DELAY + DELAY;
        c.tick(end, &mut p);
        c.complete(end, &p.requests[0].0, p.source(A, true));
        c.target_closed(&p.requests[0].0);
        assert_eq!(c.phase(), Phase::Selecting(A));
        c.complete(end, &p.requests[1].0, p.source(A, true));
        assert_eq!(c.phase(), Phase::Active(A));
        c.stop();
        assert_eq!(Rc::strong_count(&p.resource), 1);
    }

    #[test]
    fn timeout_even_without_tick() {
        for tick in [true, false] {
            let (mut c, mut p, t) = setup();
            c.tick(t + DELAY, &mut p);
            let deadline = t + DELAY + Duration::from_secs(2);
            if tick {
                c.tick(deadline, &mut p);
            }
            c.complete(deadline, &p.requests[0].0, p.source(A, true));
            assert_eq!(c.phase(), Phase::Error(Failure::Timeout));
            assert_eq!(Rc::strong_count(&p.resource), 1);
        }
    }
}
