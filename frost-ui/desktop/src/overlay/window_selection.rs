//! Window choices are short-lived X11 client identities, not titles or saved
//! XIDs. A connection subscribes to DestroyNotify before taking the snapshot,
//! and remains alive for the lifetime of every identity from that scan.
use super::{Display, Resolution, Result, Target};
use std::{
    collections::HashSet,
    fmt,
    sync::{Arc, Mutex},
};
use x11rb::{
    connection::Connection,
    protocol::{shape::ConnectionExt as _, xproto::*, Event},
};

const STALE: &str =
    "La ventana seleccionada se cerró o cambió de identidad; vuelve a seleccionarla.";
const MAX_CLIENTS: usize = 512;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Evidence {
    // Additional advisory ICCCM/EWMH metadata, never title. The authoritative
    // lifetime check is the subscription of the original X11 connection.
    pid: Option<u32>,
    class: Vec<u8>,
}

struct Candidate {
    evidence: Evidence,
    label: String,
}

struct Watch {
    display: Display,
    retired: HashSet<Window>,
    tracked: HashSet<Window>,
    failed: bool,
}
impl Watch {
    fn attach(&mut self, id: Window) -> Result<()> {
        self.display
            .c
            .change_window_attributes(
                id,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
            )?
            .check()?;
        self.tracked.insert(id);
        Ok(())
    }

    fn drain(&mut self) -> Result<()> {
        // A round trip ensures already-sent DestroyNotify events have reached
        // this connection, even if an XID has since been reused by its owner.
        self.display.c.get_input_focus()?.reply()?;
        self.poll_pending()
    }

    fn poll_pending(&mut self) -> Result<()> {
        if self.failed {
            return Err(STALE.into());
        }
        // Bound both the retained watch and the work per observation. If a
        // hostile/unusually busy server floods this read, fail closed.
        for _ in 0..4096 {
            let Some(event) = self.display.c.poll_for_event()? else {
                return Ok(());
            };
            match event {
                Event::DestroyNotify(event) if self.tracked.contains(&event.window) => {
                    self.retired.insert(event.window);
                }
                Event::Error(e) => return Err(format!("X11: {:?}", e.error_kind).into()),
                _ => {}
            }
        }
        self.failed = true;
        Err("Demasiados eventos X11; vuelve a seleccionar la ventana.".into())
    }

    fn alive(&mut self, id: Window) -> Result<()> {
        if let Err(reason) = self.drain() {
            self.failed = true;
            return Err(reason);
        }
        if !self.tracked.contains(&id) || self.retired.contains(&id) {
            return Err(STALE.into());
        }
        Ok(())
    }
}

/// A session-only handle. Equality is exact inventory lifetime + XID; a new
/// scan must not silently replace an existing choice, even with equal labels.
#[derive(Clone)]
pub struct WindowIdentity {
    window: Window,
    evidence: Evidence,
    watch: Arc<Mutex<Watch>>,
}
impl fmt::Debug for WindowIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WindowIdentity")
            .field("window", &self.window)
            .finish_non_exhaustive()
    }
}
impl PartialEq for WindowIdentity {
    fn eq(&self, other: &Self) -> bool {
        self.window == other.window && Arc::ptr_eq(&self.watch, &other.watch)
    }
}
impl Eq for WindowIdentity {}
impl WindowIdentity {
    pub(super) fn matches(&self, display: &Display) -> bool {
        display
            .candidate(self.window)
            .is_ok_and(|candidate| candidate.evidence == self.evidence)
            && self
                .watch
                .lock()
                .is_ok_and(|mut watch| watch.alive(self.window).is_ok())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowEntry {
    pub identity: WindowIdentity,
    pub label: String,
}

fn normal_title(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .chars()
        .take(100)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_owned()
}

// EWMH HIDDEN sometimes lags behind the active XWayland client.
// This is an inventory label only: the capture path separately verifies
// focus, actual map state, identity, geometry and stacking before reading.
fn inventory_visible(viewable: bool, hidden_hint: bool, exact_active: bool) -> bool {
    viewable && (!hidden_hint || exact_active)
}

#[test]
fn stale_hidden_label_requires_real_viewability_and_active_identity() {
    assert!(inventory_visible(true, true, true));
    assert!(!inventory_visible(true, true, false));
    assert!(!inventory_visible(false, true, true));
    assert!(!inventory_visible(false, false, true));
    assert!(inventory_visible(true, false, false));
}

fn label(title: &str, id: Window, size: Resolution, visible: bool) -> String {
    format!(
        "{title} · {size} · 0x{id:x}{}",
        if visible { "" } else { " (oculta)" }
    )
}

fn atom_values(property: GetPropertyReply, kind: Atom) -> Result<Vec<u32>> {
    if property.type_ == 0 && property.value.is_empty() {
        return Ok(Vec::new());
    }
    if property.type_ != kind || property.format != 32 || property.bytes_after != 0 {
        return Err("Metadatos X11 incompletos o incompatibles".into());
    }
    let values = property.value32().ok_or("Metadatos X11 inválidos")?;
    Ok(values.collect())
}

impl Display {
    // Read properties of EWMH clients only. This never redirects or reads
    // pixels, does not move, map or focus windows, and accepts hidden/minimized
    // normal clients for later foreground presentation.
    fn candidate(&self, id: Window) -> Result<Candidate> {
        if id <= 1 || id == self.root {
            return Err("No es una ventana".into());
        }
        let pid = atom_values(
            self.c
                .get_property(false, id, self.a._NET_WM_PID, AtomEnum::CARDINAL, 0, 1)?
                .reply()?,
            AtomEnum::CARDINAL.into(),
        )?
        .into_iter()
        .next()
        .filter(|&p| p > 1);
        let mut bytes = self
            .c
            .get_property(false, id, self.a._NET_WM_NAME, self.a.UTF8_STRING, 0, 256)?
            .reply()?
            .value;
        if bytes.is_empty() {
            bytes = self
                .c
                .get_property(false, id, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 256)?
                .reply()?
                .value;
        }
        let title = normal_title(&bytes);
        if pid == Some(std::process::id())
            || title.is_empty()
            || title.starts_with("Frost ·")
            || title.starts_with("Frost -")
        {
            return Err("Ventana no seleccionable (Frost o ventana auxiliar)".into());
        }
        let kind = atom_values(
            self.c
                .get_property(false, id, self.a._NET_WM_WINDOW_TYPE, AtomEnum::ATOM, 0, 32)?
                .reply()?,
            AtomEnum::ATOM.into(),
        )?;
        let state = atom_values(
            self.c
                .get_property(false, id, self.a._NET_WM_STATE, AtomEnum::ATOM, 0, 128)?
                .reply()?,
            AtomEnum::ATOM.into(),
        )?;
        let transient = atom_values(
            self.c
                .get_property(false, id, self.a.WM_TRANSIENT_FOR, AtomEnum::WINDOW, 0, 1)?
                .reply()?,
            AtomEnum::WINDOW.into(),
        )?;
        // ICCCM applications may omit _NET_WM_WINDOW_TYPE. Skip-taskbar
        // and skip-pager are only auxiliary-window hints in that case.
        // An explicitly NORMAL client remains selectable even if it is
        // skipped by the taskbar/pager (e.g. a fullscreen game). Keep the
        // non-normal primary type and transient/other checks strict.
        if kind
            .first()
            .is_some_and(|&t| t != self.a._NET_WM_WINDOW_TYPE_NORMAL)
            || (kind.is_empty()
                && (state.contains(&self.a._NET_WM_STATE_SKIP_TASKBAR)
                    || state.contains(&self.a._NET_WM_STATE_SKIP_PAGER)))
            || !transient.is_empty()
        {
            return Err("Activa una ventana normal X11 o XWayland (no un menú o diálogo)".into());
        }
        let attr = self.c.get_window_attributes(id)?.reply()?;
        if attr.class != WindowClass::INPUT_OUTPUT || attr.override_redirect {
            return Err("Ventana auxiliar o de entrada no seleccionable".into());
        }
        let g = self.c.get_geometry(id)?.reply()?;
        let size = Resolution {
            width: g.width,
            height: g.height,
        };
        super::validate_client_geometry(g.root, self.root, g.border_width, g.depth, size)?;
        if self.c.shape_query_extents(id)?.reply()?.bounding_shaped {
            return Err("La ventana tiene una región no rectangular".into());
        }
        let class = self
            .c
            .get_property(false, id, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256)?
            .reply()?;
        // A malformed or truncated class cannot be evidence; refuse it rather
        // than normalizing it or accidentally accepting a changed identity.
        if class.bytes_after != 0 || (class.type_ != 0 && class.format != 8) {
            return Err("Clase de ventana X11 incompleta".into());
        }
        Ok(Candidate {
            evidence: Evidence {
                pid,
                class: class.value,
            },
            label: label(
                &title,
                id,
                size,
                inventory_visible(
                    attr.map_state == MapState::VIEWABLE,
                    state.contains(&self.a._NET_WM_STATE_HIDDEN),
                    state.contains(&self.a._NET_WM_STATE_HIDDEN)
                        && attr.map_state == MapState::VIEWABLE
                        && self.windows(self.a._NET_ACTIVE_WINDOW).is_ok_and(|active| active == [id]),
                ),
            ),
        })
    }

    pub(super) fn identify_client(&self, id: Window) -> Result<()> {
        self.candidate(id).map(|_| ())
    }
}

/// Enumerate only managed X11/XWayland clients, on a background GUI task.
/// Each selected token retains the original watch connection. No persistent
/// XID or title is ever written to disk.
pub fn list_windows() -> std::result::Result<Vec<WindowEntry>, String> {
    list().map_err(|e| e.to_string())
}
fn list() -> Result<Vec<WindowEntry>> {
    let mut watch = Watch {
        display: Display::connect()?,
        tracked: HashSet::new(),
        retired: HashSet::new(),
        failed: false,
    };
    let ids = watch.display.windows(watch.display.a._NET_CLIENT_LIST)?;
    if ids.len() > MAX_CLIENTS {
        return Err("Demasiadas ventanas X11 para una selección inequívoca".into());
    }
    let mut candidates = Vec::new();
    for id in ids {
        if watch.tracked.contains(&id) || id <= 1 || id == watch.display.root {
            continue;
        }
        // Subscribe first; a window disappearing while inspecting properties
        // is omitted. Never make a later client inherit this subscription.
        if watch.attach(id).is_ok() {
            if let Ok(candidate) = watch.display.candidate(id) {
                candidates.push((id, candidate));
            } else {
                watch.tracked.remove(&id);
                // Only this connection's own mask is removed; other clients
                // and the WM retain all of their subscriptions.
                if let Ok(cookie) = watch.display.c.change_window_attributes(
                    id,
                    &ChangeWindowAttributesAux::new().event_mask(EventMask::NO_EVENT),
                ) {
                    cookie.ignore_error();
                }
            }
        }
    }
    watch.drain()?;
    // Only IDs still in the WM's current client list may be presented.
    let actual = watch.display.windows(watch.display.a._NET_CLIENT_LIST)?;
    watch.drain()?;
    candidates.retain(|(id, _)| actual.contains(id) && !watch.retired.contains(id));
    let watch = Arc::new(Mutex::new(watch));
    // StructureNotify also includes resize/map events. Drain them periodically
    // without server round trips so a retained selection cannot accumulate them
    // indefinitely. Weak ownership ends the observer when inventory + selected
    // tokens are dropped; no detached watcher can keep a server connection alive.
    let weak = Arc::downgrade(&watch);
    std::thread::Builder::new()
        .name("frost-window-watch".into())
        .spawn(move || loop {
            let Some(watch) = weak.upgrade() else {
                return;
            };
            if let Ok(mut state) = watch.try_lock() {
                if state.poll_pending().is_err() {
                    state.failed = true;
                    return;
                }
            }
            drop(watch);
            std::thread::sleep(std::time::Duration::from_millis(100));
        })?;
    let mut entries: Vec<_> = candidates
        .into_iter()
        .map(|(window, candidate)| WindowEntry {
            identity: WindowIdentity {
                window,
                evidence: candidate.evidence,
                watch: watch.clone(),
            },
            label: candidate.label,
        })
        .collect();
    entries.sort_by(|a, b| a.label.cmp(&b.label));
    Ok(entries)
}

impl Target {
    pub(super) fn selected(display: Display, identity: WindowIdentity) -> Result<Self> {
        // Watcher and Target have independent X11 connections. Subscribe on
        // the new connection FIRST and then validate the original watch so
        // there is no unobserved lifetime gap between selection and capture.
        let id = identity.window;
        let mut watch = identity.watch.lock().map_err(|_| STALE)?;
        if watch.display.root != display.root {
            return Err(STALE.into());
        }
        // Do not convert an invalid selected client into the focused one.
        let mut target = Self::bind(display, id, true).map_err(|e| {
            // Keep geometry/type errors actionable, rather than describing
            // every failure as a closed client. Confirm watcher first.
            if watch.alive(id).is_err() {
                STALE.to_owned()
            } else {
                e.to_string()
            }
        })?;
        let observed = target.d.candidate(id).map_err(|e| {
            if watch.alive(id).is_err() {
                STALE.to_owned()
            } else {
                e.to_string()
            }
        })?;
        watch.alive(id).map_err(|_| STALE)?;
        if observed.evidence != identity.evidence || !target.events()? {
            return Err(STALE.into());
        }
        // Keep the original lifetime witness as a further safety check
        // while transferring the Target into the live worker.
        target.selection = Some(identity.clone());
        Ok(target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn label_is_readable_but_not_identity() {
        let title = normal_title(b"Game\nTitle");
        assert_eq!(title, "Game Title");
        let text = label(
            &title,
            42,
            Resolution {
                width: 1920,
                height: 1080,
            },
            false,
        );
        assert!(text.contains("1920"));
        assert!(text.contains("1080"));
        assert!(text.contains("0x2a"));
        assert!(text.contains("oculta"));
        assert_eq!(
            normal_title("🎮".repeat(200).as_bytes()).chars().count(),
            100
        );
    }
}
