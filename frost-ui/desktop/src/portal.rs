//! A private sd-bus connection owns exactly one portal session. All sd-bus
//! dispatch and all signal callbacks run on this capture thread.
use std::{
    ffi::{c_char, c_int, c_void, CStr, CString},
    os::fd::BorrowedFd,
    ptr::{null, null_mut},
    sync::atomic::{AtomicBool, Ordering},
};
type Ptr = *mut c_void;
type Str = *const c_char;
type Result<T> = std::result::Result<T, String>;
const SERVICE: Str = c"org.freedesktop.portal.Desktop".as_ptr();
const PATH: Str = c"/org/freedesktop/portal/desktop".as_ptr();
const CAST: Str = c"org.freedesktop.portal.ScreenCast".as_ptr();
const SESSION: Str = c"org.freedesktop.portal.Session".as_ptr();
const REQUEST: Str = c"org.freedesktop.portal.Request".as_ptr();
const WINDOW: u32 = 2;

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
    fn sd_bus_slot_unref(slot: Ptr) -> Ptr;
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
        Err(format!(
            "Portal KDE · {}",
            std::io::Error::from_raw_os_error(-n)
        ))
    } else {
        Ok(n)
    }
}
fn require(n: i32) -> Result<()> {
    if check(n)? == 0 {
        Err("Respuesta del portal incompleta".into())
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

// The callback stores one owned message in stable storage until the slot
// is removed. Rewind it before parsing, outside the dispatcher.
struct Signal {
    slot: Ptr,
    reply: Box<Message>,
}
unsafe extern "C" fn receive(msg: Ptr, data: Ptr, _error: Ptr) -> i32 {
    let reply = &mut *data.cast::<Message>();
    if reply.0.is_null() {
        reply.0 = sd_bus_message_ref(msg);
    }
    1
}
impl Drop for Signal {
    fn drop(&mut self) {
        unsafe {
            sd_bus_slot_unref(self.slot);
        }
    }
}
impl Signal {
    unsafe fn new(bus: &Bus, path: Str, interface: Str, name: Str) -> Result<Self> {
        let mut signal = Self {
            slot: null_mut(),
            reply: Box::new(Message(null_mut())),
        };
        check(sd_bus_match_signal(
            bus.0,
            &mut signal.slot,
            SERVICE,
            path,
            interface,
            name,
            receive,
            std::ptr::from_mut(&mut *signal.reply).cast(),
        ))?;
        Ok(signal)
    }
    fn ready(&self) -> bool {
        !self.reply.0.is_null()
    }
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
    unsafe fn window(&self) -> Result<(u32, Option<u64>)> {
        let mut node = 0u32;
        let mut seen = false;
        let mut kind = 0u32;
        let mut serial = None;
        self.dictionary(|key| {
            if key != b"streams" {
                return Ok(false);
            }
            if seen {
                return Err("Flujos duplicados".into());
            }
            seen = true;
            self.enter(b'v', c"a(ua{sv})")?;
            self.enter(b'a', c"(ua{sv})")?;
            self.enter(b'r', c"ua{sv}")?;
            require(sd_bus_message_read(self.0, c"u".as_ptr(), &mut node))?;
            self.dictionary(|prop| {
                match prop {
                    b"source_type" if kind != 0 => return Err("Tipo duplicado".into()),
                    b"source_type" => require(sd_bus_message_read(
                        self.0,
                        c"v".as_ptr(),
                        c"u".as_ptr(),
                        &mut kind,
                    ))?,
                    b"pipewire-serial" => {
                        if serial.is_some() {
                            return Err("Serie duplicada".into());
                        }
                        let mut id = 0u64;
                        require(sd_bus_message_read(
                            self.0,
                            c"v".as_ptr(),
                            c"t".as_ptr(),
                            &mut id,
                        ))?;
                        serial = Some(id)
                    }
                    _ => return Ok(false),
                }
                Ok(true)
            })?;
            self.leave()?;
            if !self.end()? {
                return Err("Selección múltiple rechazada".into());
            }
            self.leave()?;
            self.leave()?;
            Ok(true)
        })?;
        if kind != WINDOW || node == 0 || node == u32::MAX || serial == Some(0) {
            return Err("KDE no confirmó una ventana única".into());
        }
        Ok((node, serial))
    }
}
unsafe fn close(bus: &Bus, path: Str, interface: Str) {
    sd_bus_call_method(
        bus.0,
        SERVICE,
        path,
        interface,
        c"Close".as_ptr(),
        null_mut(),
        null_mut(),
        null(),
    );
}
struct Portal<'a> {
    bus: Bus,
    stop: &'a AtomicBool,
    closed: Option<Signal>,
}
impl Portal<'_> {
    unsafe fn active(&self) -> Result<bool> {
        while check(sd_bus_process(self.bus.0, null_mut()))? > 0 {}
        if self.closed.as_ref().is_some_and(Signal::ready) {
            return Err("KDE cerró la sesión".into());
        }
        Ok(!self.stop.load(Ordering::Acquire))
    }
    unsafe fn request(&self, method: &CStr, session: Str) -> Result<Message> {
        if !self.active()? {
            return Err("Cancelado".into());
        }
        let mut sender: Str = null();
        check(sd_bus_get_unique_name(self.bus.0, &mut sender))?;
        let token = CString::new(format!("frost_{}", method.to_string_lossy())).unwrap();
        let sender = CStr::from_ptr(sender).to_string_lossy()[1..].replace('.', "_");
        let path = CString::new(format!(
            "/org/freedesktop/portal/desktop/request/{sender}/{}",
            token.to_string_lossy()
        ))
        .unwrap();
        let mut signal = Signal::new(&self.bus, path.as_ptr(), REQUEST, c"Response".as_ptr())?;
        let mut reply = Message(null_mut());
        // The varargs encode a{sv} as a count followed by key, signature and value.
        macro_rules! call{($sig:expr,$($arg:expr),*)=>{sd_bus_call_method(self.bus.0,SERVICE,PATH,CAST,method.as_ptr(),null_mut(),&mut reply.0,$sig.as_ptr(),$($arg),*)}}
        let key = c"handle_token".as_ptr();
        let string = c"s".as_ptr();
        let t = token.as_ptr();
        check(if method == c"CreateSession" {
            call!(
                c"a{sv}",
                2u32,
                key,
                string,
                t,
                c"session_handle_token".as_ptr(),
                string,
                t
            )
        } else if method == c"SelectSources" {
            call!(
                c"oa{sv}",
                session,
                3u32,
                key,
                string,
                t,
                c"types".as_ptr(),
                c"u".as_ptr(),
                WINDOW,
                c"multiple".as_ptr(),
                c"b".as_ptr(),
                0i32
            )
        } else {
            call!(c"osa{sv}", session, c"".as_ptr(), 1u32, key, string, t)
        })?;
        let mut actual: Str = null();
        require(sd_bus_message_read(reply.0, c"o".as_ptr(), &mut actual))?;
        if CStr::from_ptr(actual) != path.as_c_str() {
            return Err("Identificador de petición inesperado".into());
        }
        while !signal.ready() {
            if !self.active()? {
                close(&self.bus, actual, REQUEST);
                return Err("Cancelado".into());
            }
            if !signal.ready() {
                check(sd_bus_wait(self.bus.0, 20_000))?;
            }
        }
        let msg = std::mem::replace(&mut *signal.reply, Message(null_mut()));
        check(sd_bus_message_rewind(msg.0, 1))?;
        let mut code = 0u32;
        require(sd_bus_message_read(msg.0, c"u".as_ptr(), &mut code))?;
        match code {
            0 => Ok(msg),
            1 => Err("Selección cancelada".into()),
            _ => Err("KDE rechazó la solicitud".into()),
        }
    }
    unsafe fn run(
        &mut self,
        res: crate::Resolution,
        path: Str,
        frame: impl FnMut(&[u8]),
    ) -> Result<()> {
        self.closed = Some(Signal::new(&self.bus, path, SESSION, c"Closed".as_ptr())?);
        self.request(c"SelectSources", path)?;
        let (node, serial) = self.request(c"Start", path)?.window()?;
        if !self.active()? {
            return Ok(());
        }
        let mut remote = Message(null_mut());
        check(sd_bus_call_method(
            self.bus.0,
            SERVICE,
            PATH,
            CAST,
            c"OpenPipeWireRemote".as_ptr(),
            null_mut(),
            &mut remote.0,
            c"oa{sv}".as_ptr(),
            path,
            0u32,
        ))?;
        let mut fd = -1i32;
        require(sd_bus_message_read(remote.0, c"h".as_ptr(), &mut fd))?;
        if fd < 0 {
            return Err("Descriptor de PipeWire inválido".into());
        }
        // The reply owns the descriptor for the whole synchronous pipeline.
        let mut status = Ok(true);
        let result = crate::stream::stream(
            res,
            BorrowedFd::borrow_raw(fd),
            node,
            serial,
            || {
                status = self.active();
                matches!(status, Ok(true))
            },
            frame,
        );
        status?;
        result
    }
}
pub fn capture(res: crate::Resolution, stop: &AtomicBool, frame: impl FnMut(&[u8])) -> Result<()> {
    if stop.load(Ordering::Acquire) {
        return Ok(());
    }
    unsafe {
        let mut bus = Bus(null_mut());
        check(sd_bus_open_user(&mut bus.0))?;
        check(sd_bus_set_method_call_timeout(bus.0, 2_000_000))?;
        let mut portal = Portal {
            bus,
            stop,
            closed: None,
        };
        let created = portal.request(c"CreateSession", null())?;
        let mut path: Str = null();
        created.dictionary(|key| {
            if key != b"session_handle" {
                return Ok(false);
            }
            require(sd_bus_message_read(
                created.0,
                c"v".as_ptr(),
                c"s".as_ptr(),
                &mut path,
            ))?;
            Ok(true)
        })?;
        if path.is_null()
            || !CStr::from_ptr(path)
                .to_bytes()
                .starts_with(b"/org/freedesktop/portal/desktop/session/")
        {
            return Err("Sesión del portal inválida".into());
        }
        let result = portal.run(res, path, frame);
        portal.closed = None;
        close(&portal.bus, path, SESSION);
        if stop.load(Ordering::Acquire) {
            Ok(())
        } else {
            result
        }
    }
}
