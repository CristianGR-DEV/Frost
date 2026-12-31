//! Measure this example's own process only. CPU percentage uses ONE logical
//! core (can exceed 100), not total system utilization. Values may be unavailable.
use frost_telemetry::{process::ProcessClock, Reader};
use std::{thread, time::Duration};

fn main() {
    let reader = Reader("/".into());
    let clock = ProcessClock::new();
    let old = clock.sample(&reader);
    thread::sleep(Duration::from_millis(100));
    let next = clock.sample(&reader);
    println!(
        "Process: RSS bytes={:?}; virtual bytes={:?}; threads={:?}",
        next.memory.rss_bytes, next.memory.virtual_bytes, next.memory.threads
    );
    let delta = next.delta_since(old);
    println!(
        "CPU % of one logical core: {:?}",
        delta.and_then(|d| d.cpu_percent_one_core)
    );
    println!(
        "CPU equivalent cores: {:?}",
        delta.and_then(|d| d.cpu_equivalent_cores)
    );
    println!(
        "Storage read bytes/s={:?}; write bytes/s={:?}",
        delta.and_then(|d| d.read_bytes_per_second),
        delta.and_then(|d| d.write_bytes_per_second)
    );
}
