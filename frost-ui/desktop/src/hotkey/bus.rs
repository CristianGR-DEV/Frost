//! Private sd-bus connection. All calls and callbacks run on one worker.
//! The queue outlives the floating matches and is never borrowed during dispatch.
use super::{mpsc, send_signal, Key, Signal};
use std::{
    collections::VecDeque,
    ffi::{c_char, c_int, c_void, CStr, CString},
    ptr::{null, null_mut},
};
type Ptr = *mut c_void;
type Str = *const c_char;
type Result<T> = std::result::Result<T, &'static str>;
const SERVICE: Str = c"org.freedesktop.portal.Desktop".as_ptr();
const PATH: Str = c"/org/freedesktop/portal/desktop".as_ptr();
const API: Str = c"org.freedesktop.portal.GlobalShortcuts".as_ptr();
const SESSION: Str = c"org.freedesktop.portal.Session".as_ptr();
const REQUEST: Str = c"org.freedesktop.portal.Request".as_ptr();
const ID: &CStr = c"toggle";
const FAILED: &str = "Portal de atajos no disponible.";
const BAD: &str = "Respuesta de atajos no válida.";
#[link(name = "systemd")]
extern "C" {
    fn sd_bus_open_user(bus: *mut Ptr) -> c_int;
    fn sd_bus_flush_close_unref(bus: Ptr) -> Ptr;
    fn sd_bus_set_method_call_timeout(bus: Ptr, us: u64) -> c_int;
    fn sd_bus_get_unique_name(bus: Ptr, name: *mut Str) -> c_int;
    fn sd_bus_call_method(
        bus: Ptr,
        service: Str,
        path: Str,
        interface: Str,
        method: Str,
        error: Ptr,
        reply: *mut Ptr,
        sig: Str,
        ...
    ) -> c_int;
    fn sd_bus_match_signal(
        bus: Ptr,
        slot: *mut Ptr,
        sender: Str,
        path: Str,
        interface: Str,
        member: Str,
        callback: unsafe extern "C" fn(Ptr, Ptr, Ptr) -> c_int,
        data: Ptr,
    ) -> c_int;
    fn sd_bus_message_get_sender(m: Ptr) -> Str;
    fn sd_bus_message_get_path(m: Ptr) -> Str;
    fn sd_bus_message_get_member(m: Ptr) -> Str;
    fn sd_bus_process(bus: Ptr, message: *mut Ptr) -> c_int;
    fn sd_bus_wait(bus: Ptr, us: u64) -> c_int;
    fn sd_bus_message_ref(m: Ptr) -> Ptr;
    fn sd_bus_message_unref(m: Ptr) -> Ptr;
    fn sd_bus_message_rewind(m: Ptr, complete: c_int) -> c_int;
    fn sd_bus_message_read(m: Ptr, types: Str, ...) -> c_int;
    fn sd_bus_message_enter_container(m: Ptr, kind: c_char, contents: Str) -> c_int;
    fn sd_bus_message_exit_container(m: Ptr) -> c_int;
    fn sd_bus_message_skip(m: Ptr, types: Str) -> c_int;
    fn sd_bus_message_at_end(m: Ptr, complete: c_int) -> c_int;
}

fn check(n: i32) -> Result<i32> {
    if n < 0 {
        Err(FAILED)
    } else {
        Ok(n)
    }
}
fn require(n: i32) -> Result<()> {
    if n <= 0 {
        Err(BAD)
    } else {
        Ok(())
    }
}
struct Bus(Ptr);
impl Drop for Bus {
    fn drop(&mut self) {
        unsafe {
            sd_bus_flush_close_unref(self.0);
        }
    }
}
struct Message(Ptr);
impl Drop for Message {
    fn drop(&mut self) {
        unsafe {
            sd_bus_message_unref(self.0);
        }
    }
}

type Queue = VecDeque<Message>;
unsafe extern "C" fn enqueue(m: Ptr, data: Ptr, _: Ptr) -> i32 {
    let queue = &mut *data.cast::<Queue>();
    if queue.len() >= 64 {
        return -105;
    }
    queue.push_back(Message(sd_bus_message_ref(m)));
    1
}
impl Message {
    unsafe fn enter(&self, kind: u8, sig: &CStr) -> Result<()> {
        require(sd_bus_message_enter_container(
            self.0,
            kind as c_char,
            sig.as_ptr(),
        ))
    }
    unsafe fn leave(&self) -> Result<()> {
        check(sd_bus_message_exit_container(self.0))?;
        Ok(())
    }
    unsafe fn end(&self) -> Result<bool> {
        Ok(check(sd_bus_message_at_end(self.0, 0))? != 0)
    }
    unsafe fn dictionary(&self, mut visit: impl FnMut(&[u8]) -> Result<bool>) -> Result<()> {
        self.enter(b'a', c"{sv}")?;
        while !self.end()? {
            self.enter(b'e', c"sv")?;
            let mut key: Str = null();
            require(sd_bus_message_read(self.0, c"s".as_ptr(), &mut key))?;
            if !visit(CStr::from_ptr(key).to_bytes())? {
                require(sd_bus_message_skip(self.0, c"v".as_ptr()))?;
            }
            self.leave()?;
        }
        self.leave()
    }

    unsafe fn string(&self, sig: &CStr) -> Result<CString> {
        let mut p: Str = null();
        require(sd_bus_message_read(self.0, sig.as_ptr(), &mut p))?;
        Ok(CStr::from_ptr(p).to_owned())
    }
    unsafe fn variant_string(&self) -> Result<CString> {
        let mut p: Str = null();
        require(sd_bus_message_read(
            self.0,
            c"v".as_ptr(),
            c"s".as_ptr(),
            &mut p,
        ))?;
        Ok(CStr::from_ptr(p).to_owned())
    }
    unsafe fn shortcuts(&self) -> Result<String> {
        self.enter(b'a', c"(sa{sv})")?;
        let mut description = String::new();
        while !self.end()? {
            self.enter(b'r', c"sa{sv}")?;
            let id = self.string(c"s")?;
            self.dictionary(|key| {
                if id.as_c_str() != ID || key != b"trigger_description" {
                    return Ok(false);
                }
                description = self
                    .variant_string()?
                    .to_string_lossy()
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(72)
                    .collect();
                Ok(true)
            })?;
            self.leave()?;
        }
        self.leave()?;
        Ok(description)
    }
}
struct Connection {
    // Field order matters: release bus + floating callbacks before their data.
    bus: Bus,
    queue: Box<Queue>,
    owner: Option<CString>,
    session: Option<CString>,
}
impl Drop for Connection {
    fn drop(&mut self) {
        if let Some(path) = &self.session {
            unsafe { self.close(path, SESSION) }
        }
    }
}
type Sender = mpsc::Sender<(u64, Signal)>;
impl Connection {
    unsafe fn close(&self, path: &CStr, interface: Str) {
        if let Some(owner) = &self.owner {
            sd_bus_call_method(
                self.bus.0,
                owner.as_ptr(),
                path.as_ptr(),
                interface,
                c"Close".as_ptr(),
                null_mut(),
                null_mut(),
                null(),
            );
        }
    }
    unsafe fn listen(&mut self, path: Str, interface: Str, member: &CStr) -> Result<()> {
        check(sd_bus_match_signal(
            self.bus.0,
            null_mut(),
            SERVICE,
            path,
            interface,
            member.as_ptr(),
            enqueue,
            std::ptr::from_mut(&mut *self.queue).cast(),
        ))?;
        Ok(())
    }
    unsafe fn next(&mut self, tx: &Sender) -> Result<Message> {
        while !tx.is_closed() {
            if let Some(msg) = self.queue.pop_front() {
                let from = sd_bus_message_get_sender(msg.0);
                if from.is_null() || self.owner.as_deref() != Some(CStr::from_ptr(from)) {
                    continue;
                }
                check(sd_bus_message_rewind(msg.0, 1))?;
                let member = sd_bus_message_get_member(msg.0);
                if member.is_null() || sd_bus_message_get_path(msg.0).is_null() {
                    return Err(BAD);
                }
                if CStr::from_ptr(member) == c"Closed" {
                    return Err("El escritorio cerró el atajo.");
                }
                return Ok(msg);
            }
            if check(sd_bus_process(self.bus.0, null_mut()))? == 0 {
                check(sd_bus_wait(self.bus.0, 250_000))?;
            }
        }
        Err("Cancelado.")
    }
    unsafe fn request(&mut self, tx: &Sender, key: Key, bind: bool) -> Result<Message> {
        if tx.is_closed() {
            return Err("Cancelado.");
        }
        let mut unique: Str = null();
        check(sd_bus_get_unique_name(self.bus.0, &mut unique))?;
        if unique.is_null() {
            return Err(BAD);
        }
        let unique = CStr::from_ptr(unique).to_str().map_err(|_| BAD)?;
        let sender = unique
            .strip_prefix(':')
            .filter(|s| !s.is_empty())
            .ok_or(BAD)?
            .replace('.', "_");
        let token = if bind { c"frost_bind" } else { c"frost_create" };
        let path = CString::new(format!(
            "/org/freedesktop/portal/desktop/request/{sender}/{}",
            token.to_string_lossy()
        ))
        .map_err(|_| BAD)?;
        self.listen(path.as_ptr(), REQUEST, c"Response")?;
        let mut reply = Message(null_mut());
        let k = c"handle_token".as_ptr();
        let s = c"s".as_ptr();
        let t = token.as_ptr();
        // sd-bus variadic arrays start with a u32 element count.
        if bind {
            check(sd_bus_call_method(
                self.bus.0,
                self.owner.as_ref().ok_or(BAD)?.as_ptr(),
                PATH,
                API,
                c"BindShortcuts".as_ptr(),
                null_mut(),
                &mut reply.0,
                c"oa(sa{sv})sa{sv}".as_ptr(),
                self.session.as_ref().ok_or(BAD)?.as_ptr(),
                1u32,
                ID.as_ptr(),
                2u32,
                c"description".as_ptr(),
                s,
                c"Iniciar, cancelar o detener Frost".as_ptr(),
                c"preferred_trigger".as_ptr(),
                s,
                key.trigger().as_ptr(),
                c"".as_ptr(),
                1u32,
                k,
                s,
                t,
            ))?;
        } else {
            check(sd_bus_call_method(
                self.bus.0,
                SERVICE,
                PATH,
                API,
                c"CreateSession".as_ptr(),
                null_mut(),
                &mut reply.0,
                c"a{sv}".as_ptr(),
                2u32,
                k,
                s,
                t,
                c"session_handle_token".as_ptr(),
                s,
                t,
            ))?;
            let owner = sd_bus_message_get_sender(reply.0);
            if owner.is_null() {
                return Err(BAD);
            }
            self.owner = Some(CStr::from_ptr(owner).to_owned());
        }
        if reply.string(c"o")? != path {
            return Err(BAD);
        }
        loop {
            let msg = match self.next(tx) {
                Ok(m) => m,
                Err(e) => {
                    self.close(&path, REQUEST);
                    return Err(e);
                }
            };
            if CStr::from_ptr(sd_bus_message_get_path(msg.0)) != path.as_c_str() {
                continue;
            }
            let mut code = 0u32;
            require(sd_bus_message_read(msg.0, c"u".as_ptr(), &mut code))?;
            return match code {
                0 => Ok(msg),
                1 => Err("Permiso cancelado."),
                _ => Err("Atajo rechazado o en conflicto."),
            };
        }
    }
}
pub(super) fn run(key: Key, epoch: u64, tx: &mut Sender) -> Result<()> {
    // SAFETY: private connection, no cross-thread C pointers, owned messages
    // and C strings copied before the corresponding message is dropped.
    unsafe {
        let mut bus = Bus(null_mut());
        check(sd_bus_open_user(&mut bus.0))?;
        check(sd_bus_set_method_call_timeout(bus.0, 2_000_000))?;
        let mut c = Connection {
            bus,
            queue: Box::default(),
            owner: None,
            session: None,
        };
        let create = c.request(tx, key, false)?;
        create.dictionary(|k| {
            if k != b"session_handle" {
                return Ok(false);
            }
            c.session = Some(create.variant_string()?);
            Ok(true)
        })?;
        let session = c.session.clone().ok_or(BAD)?;
        c.listen(session.as_ptr(), SESSION, c"Closed")?;
        for member in [c"Activated", c"Deactivated", c"ShortcutsChanged"] {
            c.listen(PATH, API, member)?;
        }
        let bind = c.request(tx, key, true)?;
        let mut assigned = String::new();
        bind.dictionary(|k| {
            if k != b"shortcuts" {
                return Ok(false);
            }
            bind.enter(b'v', c"a(sa{sv})")?;
            assigned = bind.shortcuts()?;
            bind.leave()?;
            Ok(true)
        })?;
        // Bounded backpressure instead of losing a press/release or leaving
        // the UI displaying an active shortcut after a full queue.
        send_signal(tx, (epoch, Signal::Bound(assigned)))?;
        loop {
            let m = c.next(tx)?;
            if CStr::from_ptr(sd_bus_message_get_path(m.0)) != CStr::from_ptr(PATH)
                || m.string(c"o")? != session
            {
                continue;
            }
            let member = CStr::from_ptr(sd_bus_message_get_member(m.0));
            let event = if member == c"ShortcutsChanged" {
                Signal::Bound(m.shortcuts()?)
            } else {
                if m.string(c"s")?.as_c_str() != ID {
                    continue;
                }
                if member == c"Activated" {
                    Signal::Down
                } else if member == c"Deactivated" {
                    Signal::Up
                } else {
                    continue;
                }
            };
            send_signal(tx, (epoch, event))?;
        }
    }
}
