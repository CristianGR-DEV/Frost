//! Process-only measurements from Linux `/proc/self/{status,stat,io}`.
//! No process enumeration, other process metadata, monitoring thread or GPU
//! activity. Sample in a telemetry loop, not in capture/render code. All reads
//! are bounded. Values are optional and samples are not an atomic kernel snapshot.
//!
//! CPU accounting uses aggregate process utime+stime from proc stat (in units
//! of `_SC_CLK_TCK`) and caller-supplied monotonic wall time. It is intentionally
//! **percentage of one logical CPU**, not percentage of total system capacity:
//! 200% corresponds to two CPU equivalents. System CPU uses Reader::cpu separately.

use super::Reader;
use std::{
    fs::{self, File},
    io::Read,
    num::NonZeroU64,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const STATUS_MAX: u64 = 32 * 1024;
const STAT_MAX: u64 = 16 * 1024;
const IO_MAX: u64 = 4096;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProcessMemory {
    /// Resident memory from VmRSS; physical residency accounting, not unique RSS.
    pub rss_bytes: Option<u64>,
    /// Address-space size (VmSize), not physical memory consumption.
    pub virtual_bytes: Option<u64>,
    pub threads: Option<u32>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProcessIo {
    /// Bytes actually fetched from the storage layer, not merely read() bytes.
    pub read_bytes: Option<u64>,
    /// Bytes attributed to storage writes (kernel accounting, not fsync proof).
    pub write_bytes: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcessIdentity {
    pub pid: u32,
    /// Start-time counter in kernel clock ticks since boot. Used only to reject
    /// comparisons across reused process identities.
    pub start_ticks: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct ProcessSample {
    /// Elapsed time since a single caller-defined monotonic origin.
    pub at: Duration,
    pub identity: Option<ProcessIdentity>,
    pub memory: ProcessMemory,
    pub io: ProcessIo,
    pub cpu_ticks: Option<u64>,
    pub ticks_per_second: Option<NonZeroU64>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ProcessDelta {
    pub interval: Duration,
    /// Process CPU usage relative to ONE logical core; >100 is valid.
    pub cpu_percent_one_core: Option<f64>,
    /// CPU-seconds per monotonic wall second. Numerically % / 100.
    pub cpu_equivalent_cores: Option<f64>,
    pub read_bytes_per_second: Option<f64>,
    pub write_bytes_per_second: Option<f64>,
}

impl ProcessSample {
    /// An absent or changed identity, backwards/zero wall interval, or counter
    /// reset cannot be treated as zero activity. Independent unavailable counters
    /// suppress their own rate, not other correctly measured rates.
    pub fn delta_since(self, old: Self) -> Option<ProcessDelta> {
        if self.identity? != old.identity? {
            return None;
        }
        let interval = self.at.checked_sub(old.at)?;
        if interval.is_zero() {
            return None;
        }
        let rate = |next: Option<u64>, previous: Option<u64>| {
            Some(next?.checked_sub(previous?)? as f64 / interval.as_secs_f64())
        };
        let cores = if self.ticks_per_second == old.ticks_per_second {
            self.ticks_per_second.and_then(|hz| {
                rate(self.cpu_ticks, old.cpu_ticks).map(|ticks| ticks / hz.get() as f64)
            })
        } else {
            None
        };
        Some(ProcessDelta {
            interval,
            cpu_percent_one_core: cores.map(|c| 100. * c),
            cpu_equivalent_cores: cores,
            read_bytes_per_second: rate(self.io.read_bytes, old.io.read_bytes),
            write_bytes_per_second: rate(self.io.write_bytes, old.io.write_bytes),
        })
    }
}

/// Obtain Linux's documented tick frequency without assuming USER_HZ=100. No
/// new dependency: `_SC_CLK_TCK` is constant 2 in Linux glibc/musl sysconf ABI.
/// If no positive value is provided, CPU percentages remain unavailable.
pub fn ticks_per_second() -> Option<NonZeroU64> {
    #[cfg(target_os = "linux")]
    {
        use std::os::raw::{c_int, c_long};
        unsafe extern "C" {
            fn sysconf(name: c_int) -> c_long;
        }
        const SC_CLK_TCK: c_int = 2;
        // SAFETY: Linux libc's sysconf accepts this constant and returns a
        // scalar. No pointer, external memory or mutable configuration.
        let ticks = unsafe { sysconf(SC_CLK_TCK) };
        NonZeroU64::new(ticks.try_into().ok()?)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Convenience monotonic origin and a single sysconf query. Call `sample` at
/// a low reporting cadence. This type does not create or poll a thread.
pub struct ProcessClock {
    origin: Instant,
    tick_rate: Option<NonZeroU64>,
}
impl Default for ProcessClock {
    fn default() -> Self {
        Self::new()
    }
}
impl ProcessClock {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
            tick_rate: ticks_per_second(),
        }
    }
    pub fn sample(&self, reader: &Reader) -> ProcessSample {
        reader.process_sample_at(self.origin.elapsed(), self.tick_rate)
    }
}

fn unique_field<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let mut values = text.lines().filter_map(|line| line.strip_prefix(key));
    let first = values.next()?;
    if values.next().is_some() {
        None
    } else {
        Some(first)
    }
}
fn numeric(s: &str) -> Option<u64> {
    let text = s.trim();
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}
fn kib_bytes(s: &str) -> Option<u64> {
    let mut fields = s.split_whitespace();
    let bytes = numeric(fields.next()?)?.checked_mul(1024)?;
    if fields.next() != Some("kB") || fields.next().is_some() {
        return None;
    }
    Some(bytes)
}
pub fn parse_status(text: &str) -> ProcessMemory {
    ProcessMemory {
        rss_bytes: unique_field(text, "VmRSS:").and_then(kib_bytes),
        virtual_bytes: unique_field(text, "VmSize:").and_then(kib_bytes),
        threads: unique_field(text, "Threads:")
            .and_then(numeric)
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| *n > 0),
    }
}
pub fn parse_io(text: &str) -> ProcessIo {
    ProcessIo {
        read_bytes: unique_field(text, "read_bytes:").and_then(numeric),
        write_bytes: unique_field(text, "write_bytes:").and_then(numeric),
    }
}

// The comm (field 2) is parenthesized and can contain spaces, ')' or newline.
// Find the final closing parenthesis before the remaining stat fields. Linux
// /proc/pid/stat aggregates the process, unlike /proc/pid/task/tid/stat.
fn parse_stat(text: &str) -> (Option<ProcessIdentity>, Option<u64>) {
    let Some(open) = text.find('(') else {
        return (None, None);
    };
    let Some(close) = text.rfind(')') else {
        return (None, None);
    };
    if close <= open || !text[close + 1..].starts_with(' ') {
        return (None, None);
    }
    let Some(pid) = numeric(&text[..open])
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| *n > 0)
    else {
        return (None, None);
    };
    let mut fields = text[close + 1..].split_whitespace();
    let Some(state) = fields.next() else {
        return (None, None);
    };
    if state.len() != 1 || !state.as_bytes()[0].is_ascii_alphabetic() {
        return (None, None);
    }
    // Iterator now starts at field 4. Skip to fields 14/15, then 22.
    let user = fields.nth(10).and_then(numeric);
    let system = fields.next().and_then(numeric);
    let start = fields.nth(6).and_then(numeric);
    let identity = start.map(|start_ticks| ProcessIdentity { pid, start_ticks });
    let ticks = user.zip(system).and_then(|(u, s)| u.checked_add(s));
    (identity, ticks)
}

fn self_dir(reader: &Reader) -> Option<PathBuf> {
    let root = fs::canonicalize(&reader.0).ok()?;
    let proc_path = root.join("proc");
    if fs::canonicalize(&proc_path).ok()? != proc_path {
        return None;
    }
    let target = fs::canonicalize(proc_path.join("self")).ok()?;
    // The real proc/self is a PID symlink. An isolated fixture can use a
    // plain `self` directory; never traverse a path outside the supplied proc.
    if target.parent() != Some(proc_path.as_path()) || !target.is_dir() {
        return None;
    }
    let name = target.file_name()?.to_str()?;
    if root == Path::new("/") {
        if numeric(name) != Some(u64::from(std::process::id())) {
            return None;
        }
    } else if name != "self" && numeric(name).is_none() {
        return None;
    }
    Some(target)
}
fn read_self(dir: &Path, name: &str, max: u64) -> Option<String> {
    let path = fs::canonicalize(dir.join(name)).ok()?;
    if path.parent() != Some(dir) || path.file_name()?.to_str()? != name || !path.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    File::open(path)
        .ok()?
        .take(max.checked_add(1)?)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > max {
        return None;
    }
    String::from_utf8(bytes).ok()
}

impl Reader {
    /// Sample only proc/self using explicit monotonic time and known ticks/sec.
    /// For production, keep a ProcessClock and call clock.sample(&reader).
    pub fn process_sample_at(&self, at: Duration, tick_rate: Option<NonZeroU64>) -> ProcessSample {
        let mut sample = ProcessSample {
            at,
            identity: None,
            memory: ProcessMemory::default(),
            io: ProcessIo::default(),
            cpu_ticks: None,
            ticks_per_second: tick_rate,
        };
        let Some(dir) = self_dir(self) else {
            return sample;
        };
        if let Some(text) = read_self(&dir, "status", STATUS_MAX) {
            sample.memory = parse_status(&text);
        }
        if let Some(text) = read_self(&dir, "io", IO_MAX) {
            sample.io = parse_io(&text);
        }
        if let Some(text) = read_self(&dir, "stat", STAT_MAX) {
            (sample.identity, sample.cpu_ticks) = parse_stat(&text);
        }
        sample
    }
}

#[cfg(test)]
mod tests;
