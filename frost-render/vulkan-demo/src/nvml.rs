//! Opt-in, whole-device NVIDIA utilization. Age is measured from the start
//! of our API read, not the (driver-defined) hardware integration window.
use crate::adapters::DeviceKey;
use std::{
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    time::{Duration, Instant},
};

const PERIOD: Duration = Duration::from_millis(200);
const TTL: Duration = Duration::from_millis(500);
const STARTUP: Duration = Duration::from_millis(600);
type Sample = Option<(Instant, u32)>;
type Pci = (u32, u32, u32, u32);
static ACTIVE: AtomicBool = AtomicBool::new(false);

fn unavailable() -> io::Error {
    io::Error::other("NVML device utilization unavailable or identity mismatch")
}

fn bdf((domain, bus, device, function): Pci) -> io::Result<String> {
    if domain > 65535 || bus > 255 || device > 31 || function > 7 {
        return Err(unavailable());
    }
    Ok(format!("{domain:04x}:{bus:02x}:{device:02x}.{function}"))
}

fn valid_uuid(key: DeviceKey, id: &[u8]) -> bool {
    key.device_uuid != [0; 16]
        && key.driver_uuid != [0; 16]
        && id.eq_ignore_ascii_case(expected_uuid(key).as_bytes())
}

pub(crate) struct Monitor {
    key: DeviceKey,
    cache: Arc<Mutex<Sample>>,
    // Dropping the sender wakes the worker even during its polling interval.
    _cancel: mpsc::Sender<()>,
}

struct Lease;
impl Drop for Lease {
    fn drop(&mut self) {
        ACTIVE.store(false, Ordering::Release);
    }
}

impl Monitor {
    pub fn start(key: DeviceKey, pci: Pci) -> io::Result<Self> {
        let address = bdf(pci)?;
        // Bound even a permanently stuck driver to a single thread. Never unload
        // the library from a different thread while an FFI call may be running.
        ACTIVE
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| io::Error::other("NVML reader already active or still shutting down"))?;
        let lease = Lease;
        let monitor = Self::spawn(key, STARTUP, move || {
            let query = nvml::connect(key, &address)?;
            Ok(move || {
                let _hold = &lease;
                query()
            })
        })?;
        let (value, age) = monitor.sample(key, Instant::now())?;
        eprintln!(
            "NVML PCI={address_copy} scope=device GPU={value}% read_age_ms={} ttl_ms={} poll_ms={}",
            age.as_millis(),
            TTL.as_millis(),
            PERIOD.as_millis(),
            address_copy = bdf(pci)?
        );
        Ok(monitor)
    }
    fn spawn<F, Q>(key: DeviceKey, timeout: Duration, init: F) -> io::Result<Self>
    where
        F: FnOnce() -> io::Result<Q> + Send + 'static,
        Q: FnMut() -> io::Result<u32> + 'static,
    {
        let (tx, rx) = mpsc::channel();
        let (ready, first) = mpsc::sync_channel(1);
        let cache = Arc::new(Mutex::new(None));
        let out = Arc::clone(&cache);
        std::thread::Builder::new()
            .name("frost-nvml".into())
            .spawn(move || {
                let mut query = match init() {
                    Ok(q) => q,
                    Err(e) => {
                        let _ = ready.send(Err(e));
                        return;
                    }
                };
                let mut startup = true;
                while matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)) {
                    let stamp = Instant::now();
                    let result = query().and_then(|v| {
                        if v <= 100 && stamp.elapsed() < TTL {
                            Ok(v)
                        } else {
                            Err(unavailable())
                        }
                    });
                    *out.lock().unwrap() = result.as_ref().ok().map(|v| (stamp, *v));
                    if startup {
                        let failed = result.is_err();
                        if ready.send(result.map(|_| ())).is_err() || failed {
                            return;
                        }
                        startup = false;
                    }
                    if !matches!(
                        rx.recv_timeout(PERIOD),
                        Err(mpsc::RecvTimeoutError::Timeout)
                    ) {
                        break;
                    }
                }
            })?;
        first.recv_timeout(timeout).map_err(|_| {
            io::Error::new(io::ErrorKind::TimedOut, "NVML initial sample timeout")
        })??;
        Ok(Self {
            key,
            cache,
            _cancel: tx,
        })
    }
    pub fn sample(&self, key: DeviceKey, now: Instant) -> io::Result<(u32, Duration)> {
        if key != self.key {
            return Err(unavailable());
        }
        let (at, value) = self
            .cache
            .try_lock()
            .map_err(|_| unavailable())?
            .ok_or_else(unavailable)?;
        let age = now.checked_duration_since(at).ok_or_else(unavailable)?;
        if age >= TTL {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "stale NVML device sample",
            ));
        }
        Ok((value, age))
    }
}
fn expected_uuid(key: DeviceKey) -> String {
    let mut id = String::from("GPU-");
    for (i, byte) in key.device_uuid.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            id.push('-');
        }
        id.push_str(&format!("{byte:02x}"));
    }
    id
}

mod nvml {
    use super::*;
    use libloading::Library;
    use std::ffi::{c_char, c_int, c_uint, c_void, CString};

    type Handle = *mut c_void;
    type Shutdown = unsafe extern "C" fn() -> c_int;
    type Query = unsafe extern "C" fn(Handle, *mut Rates) -> c_int;
    #[repr(C)]
    struct Rates {
        gpu: c_uint,
        memory: c_uint,
    }

    struct Driver {
        _lib: Library,
        shutdown: Shutdown,
    }
    impl Drop for Driver {
        fn drop(&mut self) {
            unsafe {
                (self.shutdown)();
            }
        }
    }

    fn check(status: c_int) -> io::Result<()> {
        if status == 0 {
            Ok(())
        } else {
            Err(io::Error::other(format!("NVML status {status}")))
        }
    }

    // PCI tuple must come from the selected Vulkan adapter, never from user text.
    // Resolve once. Require full UUID equality even if PCI lookup succeeded.
    pub(super) fn connect(
        key: DeviceKey,
        address: &str,
    ) -> io::Result<impl Fn() -> io::Result<u32>> {
        let bdf = CString::new(address).map_err(|_| unavailable())?;
        let mut handle: Handle = std::ptr::null_mut();
        let mut uuid = [0u8; 96];
        // NVML stable C ABI. Library remains loaded until after shutdown.
        let (driver, query) = unsafe {
            let lib = Library::new("libnvidia-ml.so.1").map_err(io::Error::other)?;
            let init = *lib
                .get::<unsafe extern "C" fn(c_uint) -> c_int>(b"nvmlInitWithFlags\0")
                .map_err(io::Error::other)?;
            let shutdown = *lib
                .get::<Shutdown>(b"nvmlShutdown\0")
                .map_err(io::Error::other)?;
            let lookup = *lib
                .get::<unsafe extern "C" fn(*const c_char, *mut Handle) -> c_int>(
                    b"nvmlDeviceGetHandleByPciBusId_v2\0",
                )
                .map_err(io::Error::other)?;
            let get_id = *lib
                .get::<unsafe extern "C" fn(Handle, *mut c_char, c_uint) -> c_int>(
                    b"nvmlDeviceGetUUID\0",
                )
                .map_err(io::Error::other)?;
            let query = *lib
                .get::<Query>(b"nvmlDeviceGetUtilizationRates\0")
                .map_err(io::Error::other)?;
            check(init(1))?; // NVML_INIT_FLAG_NO_GPUS
            let driver = Driver {
                _lib: lib,
                shutdown,
            };
            check(lookup(bdf.as_ptr(), &mut handle))?;
            if handle.is_null() {
                return Err(unavailable());
            }
            check(get_id(
                handle,
                uuid.as_mut_ptr().cast(),
                uuid.len() as c_uint,
            ))?;
            (driver, query)
        };
        let end = uuid.iter().position(|b| *b == 0).ok_or_else(unavailable)?;
        if !valid_uuid(key, &uuid[..end]) {
            return Err(unavailable());
        }
        Ok(move || {
            let _keep_alive = &driver;
            let mut rates = Rates {
                gpu: u32::MAX,
                memory: u32::MAX,
            };
            check(unsafe { query(handle, &mut rates) })?;
            Ok(rates.gpu)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const KEY: DeviceKey = DeviceKey {
        device_uuid: [0xab; 16],
        driver_uuid: [1; 16],
    };
    #[test]
    fn pci_and_full_uuid() {
        assert_eq!(bdf((0, 1, 0, 0)).unwrap(), "0000:01:00.0");
        assert!(bdf((0, 1, 32, 0)).is_err());
        assert!(valid_uuid(KEY, b"GPU-ABABABAB-abab-abab-abab-abababababab"));
        assert!(!valid_uuid(
            KEY,
            b"GPU-abababab-abab-abab-abab-abababababac"
        ));
        assert!(!valid_uuid(
            KEY,
            b"MIG-abababab-abab-abab-abab-abababababab"
        ));
    }
    #[test]
    fn scope_age_and_contention() {
        let (tx, _) = mpsc::channel();
        let now = Instant::now();
        let m = Monitor {
            key: KEY,
            cache: Arc::new(Mutex::new(Some((now, 0)))),
            _cancel: tx,
        };
        assert_eq!(m.sample(KEY, now).unwrap().0, 0);
        assert!(m.sample(KEY, now + TTL).is_err());
        assert!(m
            .sample(
                DeviceKey {
                    driver_uuid: [2; 16],
                    ..KEY
                },
                now
            )
            .is_err());
        let _guard = m.cache.lock().unwrap();
        assert!(m.sample(KEY, now).is_err());
    }
    #[test]
    fn invalid_and_failed_reads_are_not_idle() {
        assert!(Monitor::spawn(KEY, STARTUP, || Ok(|| Ok(101))).is_err());
        assert!(Monitor::spawn(KEY, STARTUP, || Ok(|| Err(unavailable()))).is_err());
        let (tx, rx) = mpsc::channel();
        let m = Monitor::spawn(KEY, STARTUP, move || {
            let mut count = 0;
            Ok(move || {
                count += 1;
                if count == 1 {
                    Ok(42)
                } else {
                    if count == 3 {
                        let _ = tx.send(());
                    }
                    Err(unavailable())
                }
            })
        })
        .unwrap();
        rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(m.sample(KEY, Instant::now()).is_err());
    }
    #[test]
    fn timeout_and_cancellation() {
        let (tx, rx) = mpsc::channel();
        assert!(
            Monitor::spawn(KEY, Duration::from_millis(15), move || Ok(move || rx
                .recv()
                .map_err(|_| unavailable())))
            .is_err()
        );
        drop(tx);
        let (tx, rx) = mpsc::channel::<()>();
        let m = Monitor::spawn(KEY, STARTUP, move || {
            Ok(move || {
                let _keep = &tx;
                Ok(50)
            })
        })
        .unwrap();
        drop(m);
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }
}
