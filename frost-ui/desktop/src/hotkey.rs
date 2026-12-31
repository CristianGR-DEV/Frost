//! One optional, user-requested portal session. Never read a keyboard device.
use iced::{futures::channel::mpsc, Subscription};
use std::ffi::CStr;
mod bus;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Key {
    #[default]
    F10,
    F11,
    F12,
}
impl Key {
    pub const ALL: [Key; 3] = [Key::F10, Key::F11, Key::F12];
    pub fn trigger(self) -> &'static CStr {
        match self {
            Self::F10 => c"CTRL+SHIFT+F10",
            Self::F11 => c"CTRL+SHIFT+F11",
            Self::F12 => c"CTRL+SHIFT+F12",
        }
    }
}
impl std::fmt::Display for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.trigger().to_str().unwrap())
    }
}

#[derive(Clone, Debug)]
pub enum Signal {
    Bound(String),
    Down,
    Up,
    Failed(&'static str),
}
#[derive(Clone, Debug, Default)]
pub struct State {
    pub key: Key,
    pub requested: bool,
    pub status: Option<String>,
    epoch: u64,
    held: bool,
    bound: bool,
    binding: Option<String>,
}
impl State {
    pub fn enable(&mut self, enabled: bool) {
        self.epoch = self.epoch.wrapping_add(1);
        self.requested = enabled;
        self.bound = false;
        self.binding = None;
        self.held = false;
        self.status = enabled.then(|| "Esperando permiso del escritorio…".into());
    }
    pub fn accept(&mut self, epoch: u64, event: Signal) -> bool {
        if !self.requested || self.epoch != epoch {
            return false;
        }
        match event {
            Signal::Bound(name) if !name.trim().is_empty() => {
                // A reconfigured chord cannot inherit the held state of the
                // old chord. Duplicate binding notifications do not reset it.
                if self.binding.as_deref() != Some(&name) {
                    self.held = false;
                }
                self.bound = true;
                self.status = Some(format!("Autorizado · {name}"));
                self.binding = Some(name);
            }
            Signal::Bound(_) => self.fail("Sin asignar o en conflicto."),
            Signal::Failed(reason) => self.fail(reason),
            Signal::Down if self.bound && !self.held => {
                self.held = true;
                return true;
            }
            Signal::Up => self.held = false,
            Signal::Down => {}
        }
        false
    }
    fn fail(&mut self, reason: &str) {
        self.enable(false);
        self.status = Some(format!("{reason} Usa Ctrl+Intro en Frost."));
    }
    pub fn subscription(&self) -> Subscription<(u64, Signal)> {
        if self.requested {
            Subscription::run_with((self.epoch, self.key), connect)
        } else {
            Subscription::none()
        }
    }
}
fn send_signal(
    tx: &mut mpsc::Sender<(u64, Signal)>,
    mut event: (u64, Signal),
) -> Result<(), &'static str> {
    // This worker can wait for bounded channel capacity, but never block the
    // GUI. Closing the receiving subscription cancels this wait.
    loop {
        match tx.try_send(event) {
            Ok(()) => return Ok(()),
            Err(e) if e.is_full() => {
                event = e.into_inner();
                std::thread::sleep(std::time::Duration::from_millis(8));
            }
            Err(_) => return Err("Cancelado."),
        }
    }
}
fn connect(&(epoch, key): &(u64, Key)) -> mpsc::Receiver<(u64, Signal)> {
    let (mut tx, rx) = mpsc::channel(16);
    let mut worker = tx.clone();
    if std::thread::Builder::new()
        .name("frost-shortcut".into())
        .spawn(move || {
            if let Err(reason) = bus::run(key, epoch, &mut worker) {
                let _ = send_signal(&mut worker, (epoch, Signal::Failed(reason)));
            }
        })
        .is_err()
    {
        let _ = send_signal(
            &mut tx,
            (epoch, Signal::Failed("No se pudo iniciar el portal.")),
        );
    }
    rx
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn permission_repeat_release_and_stale_events() {
        let mut s = State::default();
        assert!(!s.requested);
        s.enable(true);
        let n = s.epoch;
        assert!(!s.accept(n, Signal::Down));
        assert!(!s.accept(n, Signal::Bound("Ctrl+Shift+F10".into())));
        assert!(s.accept(n, Signal::Down));
        assert!(!s.accept(n, Signal::Down));
        s.accept(n, Signal::Up);
        assert!(s.accept(n, Signal::Down));
        s.enable(false);
        s.enable(true);
        assert!(!s.accept(n, Signal::Down));
        assert!(!s.accept(n, Signal::Bound("old".into())));
        assert!(!s.accept(s.epoch, Signal::Down));
    }
    #[test]
    fn reconfigured_chord_resets_only_previous_binding() {
        let mut s = State::default();
        s.enable(true);
        let n = s.epoch;
        s.accept(n, Signal::Bound("First".into()));
        assert!(s.accept(n, Signal::Down));
        s.accept(n, Signal::Bound("First".into()));
        assert!(!s.accept(n, Signal::Down));
        s.accept(n, Signal::Bound("Second".into()));
        assert!(s.accept(n, Signal::Down));
    }
    #[test]
    fn rejected_or_unassigned_keeps_local_action() {
        for signal in [Signal::Failed("Rechazado"), Signal::Bound(String::new())] {
            let mut s = State::default();
            s.enable(true);
            s.accept(s.epoch, signal);
            assert!(!s.requested && s.status.unwrap().contains("Ctrl+Intro"));
        }
    }
}

#[cfg(test)]
#[test]
#[ignore = "requires private fake portal; run src/hotkey/mock_portal.py with this test executable"]
fn private_portal_client() {
    // The test runner launches a new dbus-daemon via dbus-run-session and a
    // fake portal before setting this marker. Never bind a desktop shortcut.
    let mode = std::env::var("FROST_MOCK_PORTAL_CASE").expect("invoke only through mock_portal.py");
    let mut rx = connect(&(17, Key::F11));
    let until = std::time::Instant::now() + std::time::Duration::from_secs(8);
    let mut state = State::default();
    state.enable(true);
    let mut activated = 0;
    let mut count = 0;
    let mut bound = None;
    if mode == "cancel" {
        std::thread::sleep(std::time::Duration::from_millis(1000));
        drop(rx);
        std::thread::sleep(std::time::Duration::from_millis(600));
        return;
    }
    while std::time::Instant::now() < until {
        let event = match rx.try_recv() {
            Ok((epoch, event)) => {
                assert_eq!(epoch, 17);
                event
            }
            Err(_) => {
                std::thread::sleep(std::time::Duration::from_millis(10));
                continue;
            }
        };
        count += 1;
        if let Signal::Bound(ref name) = event {
            bound = Some(name.clone());
        }
        let failure = matches!(event, Signal::Failed(_));
        if state.accept(state.epoch, event) {
            activated += 1;
        }
        if mode == "success" && count == 5 {
            assert_eq!(bound.as_deref(), Some("Mock Ctrl+Shift+F11"));
            assert_eq!(activated, 2);
            break;
        } else if mode == "denied" && failure {
            assert!(!state.requested && activated == 0 && bound.is_none());
            assert!(state.status.as_deref().unwrap().contains("rechazado"));
            break;
        } else if mode == "unassigned" && bound.is_some() {
            assert_eq!(bound.as_deref(), Some(""));
            assert!(!state.requested && activated == 0);
            break;
        }
    }
    assert!(std::time::Instant::now() < until, "mock timed out: {mode}");
    // The portal should see Session.Close after the subscription terminates.
    drop(rx);
    std::thread::sleep(std::time::Duration::from_millis(600));
}
