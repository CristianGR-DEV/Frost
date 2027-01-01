mod nvml;
pub mod adapters;
#[path = "../capacity_prototype.rs"]
pub mod capacity;
pub mod gpu;
pub mod live_budget;

#[cfg(feature = "native-pair-experimental")]
pub mod native_pair;
