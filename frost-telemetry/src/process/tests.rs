use super::*;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
static NEXT: AtomicU64 = AtomicU64::new(0);
struct Fixture {
    root: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "frost-process-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        fs::create_dir_all(root.join("proc/self")).unwrap();
        Self { root }
    }
    fn write(&self, file: &str, data: &str) {
        fs::write(self.root.join("proc/self").join(file), data).unwrap();
    }
    fn sample(&self, ms: u64) -> ProcessSample {
        Reader(self.root.clone()).process_sample_at(Duration::from_millis(ms), NonZeroU64::new(100))
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}
fn stat(pid: u32, comm: &str, user: &str, kernel: &str, start: &str) -> String {
    let mut fields = vec!["0"; 19]; // stat fields 4..=22
    fields[10] = user;
    fields[11] = kernel;
    fields[18] = start;
    format!("{pid} ({comm}) S {}\n", fields.join(" "))
}
#[test]
fn status_units_and_missing_fields() {
    let m = parse_status("Name: Frost\nVmRSS:\t2048 kB\nVmSize: 102400 kB\nThreads:\t6\n");
    assert_eq!(
        m,
        ProcessMemory {
            rss_bytes: Some(2097152),
            virtual_bytes: Some(104857600),
            threads: Some(6)
        }
    );
    for input in [
        "VmRSS: 1 MB\nThreads: -1",
        "VmRSS: +1 kB\nThreads: 0",
        "VmRSS: 18446744073709551615 kB\nThreads: 4294967296",
        "VmRSS: 1 kB extra\nThreads: 1 2",
        "VmRSS: 1 kB\nVmRSS: 2 kB",
        "VmSize: 1 kB extra",
    ] {
        let m = parse_status(input);
        assert_eq!(m, ProcessMemory::default(), "{input}");
    }
    assert_eq!(parse_status("VmRSS: 0 kB").rss_bytes, Some(0));
}

#[test]
fn proc_stat_uses_aggregate_utime_stime_even_with_weird_comm() {
    let (id, ticks) = parse_stat(&stat(
        2,
        "frost) worker (one)\nname",
        "4294967297",
        "123",
        "99",
    ));
    assert_eq!(
        id,
        Some(ProcessIdentity {
            pid: 2,
            start_ticks: 99
        })
    );
    assert_eq!(ticks, Some(4294967420));
    let (id, ticks) = parse_stat(&stat(2, "name", "18446744073709551615", "1", "99"));
    assert!(id.is_some());
    assert_eq!(ticks, None);
    let (_, ticks) = parse_stat(&stat(2, "name", "bad", "1", "99"));
    assert_eq!(ticks, None);
    let (id, _) = parse_stat("bad (frost) S 1 2 3");
    assert_eq!(id, None);
    let (id, _) = parse_stat("1 (frost) S 1 2 3");
    assert_eq!(id, None);
}

#[test]
fn process_cpu_can_exceed_one_core_and_io_is_storage_only() {
    let f = Fixture::new();
    f.write("status", "VmRSS: 1024 kB\nVmSize: 65536 kB\nThreads: 4\n");
    f.write("stat", &stat(1, "frost", "70", "30", "50"));
    f.write(
        "io",
        "rchar: 99999999\nwchar: 88888888\nread_bytes: 4096\nwrite_bytes: 8192\n",
    );
    let old = f.sample(1000);
    f.write("stat", &stat(1, "frost", "210", "90", "50"));
    f.write(
        "io",
        "rchar: 99999999\nwchar: 88888888\nread_bytes: 8192\nwrite_bytes: 16384\n",
    );
    let current = f.sample(2000);
    let delta = current.delta_since(old).unwrap();
    assert_eq!(delta.cpu_percent_one_core, Some(200.));
    assert_eq!(delta.cpu_equivalent_cores, Some(2.));
    assert_eq!(delta.read_bytes_per_second, Some(4096.));
    assert_eq!(delta.write_bytes_per_second, Some(8192.));
    assert_eq!(current.memory.rss_bytes, Some(1048576));
    assert_eq!(current.memory.threads, Some(4));
}
#[test]
fn counters_reset_clock_identity_and_tick_frequency_are_distinct() {
    let f = Fixture::new();
    f.write("stat", &stat(10, "frost", "70", "30", "100"));
    f.write("io", "read_bytes: 100\nwrite_bytes: 100\n");
    let old = f.sample(1000);
    f.write("stat", &stat(10, "frost", "10", "20", "100"));
    f.write("io", "read_bytes: 50\nwrite_bytes: 100\n");
    let current = f.sample(2000);
    let d = current.delta_since(old).unwrap();
    assert_eq!(d.cpu_percent_one_core, None);
    assert_eq!(d.read_bytes_per_second, None);
    assert_eq!(d.write_bytes_per_second, Some(0.));
    assert!(old.delta_since(old).is_none());
    assert!(old.delta_since(current).is_none());
    f.write("stat", &stat(10, "frost", "200", "100", "101"));
    assert!(f.sample(2000).delta_since(old).is_none());
    f.write("stat", &stat(11, "frost", "200", "100", "100"));
    assert!(f.sample(2000).delta_since(old).is_none());
    f.write("stat", &stat(10, "frost", "200", "100", "100"));
    let no_rate = Reader(f.root.clone()).process_sample_at(Duration::from_secs(2), None);
    assert_eq!(no_rate.delta_since(old).unwrap().cpu_percent_one_core, None);
    let other_rate =
        Reader(f.root.clone()).process_sample_at(Duration::from_secs(2), NonZeroU64::new(250));
    assert_eq!(
        other_rate.delta_since(old).unwrap().cpu_percent_one_core,
        None
    );
}
#[test]
fn proc_self_only_bounds_and_link_confinement() {
    let f = Fixture::new();
    let unrelated = f.root.join("proc/456");
    fs::create_dir(&unrelated).unwrap();
    fs::write(unrelated.join("status"), "VmRSS: 999999 kB\nThreads: 99\n").unwrap();
    let m = f.sample(1000);
    assert_eq!(m.memory, ProcessMemory::default());
    assert!(m.identity.is_none());
    assert!(m.io.read_bytes.is_none());
    std::os::unix::fs::symlink(unrelated.join("status"), f.root.join("proc/self/status")).unwrap();
    f.write("stat", &"0".repeat(STAT_MAX as usize + 1));
    f.write("io", &"0".repeat(IO_MAX as usize + 1));
    let m = f.sample(2000);
    assert_eq!(m.memory, ProcessMemory::default());
    assert!(m.identity.is_none());
    assert!(m.cpu_ticks.is_none());
    assert_eq!(m.io, ProcessIo::default());
    fs::remove_dir_all(f.root.join("proc/self")).unwrap();
    std::os::unix::fs::symlink(f.root.join("outside"), f.root.join("proc/self")).unwrap();
    fs::create_dir(f.root.join("outside")).unwrap();
    fs::write(f.root.join("outside/status"), "VmRSS: 99999 kB").unwrap();
    assert_eq!(f.sample(3000).memory, ProcessMemory::default());
}
#[test]
fn malformed_io_values_no_zeros_or_overflow() {
    assert_eq!(parse_io("rchar: 99\nwchar: 100\n"), ProcessIo::default());
    assert_eq!(
        parse_io("read_bytes: 0\nwrite_bytes: 18446744073709551615\n"),
        ProcessIo {
            read_bytes: Some(0),
            write_bytes: Some(u64::MAX)
        }
    );
    assert_eq!(
        parse_io("read_bytes: -1\nwrite_bytes: 18446744073709551616\n"),
        ProcessIo::default()
    );
    assert_eq!(
        parse_io("read_bytes: 1\nread_bytes: 2\nwrite_bytes: 10 kB\n"),
        ProcessIo::default()
    );
}
