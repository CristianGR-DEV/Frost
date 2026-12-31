//! Read-only inventory example: no Vulkan initialization or DRM device opens.
//! `--metrics` explicitly samples the reported sensors as well; on some
//! drivers, reading live sensor attributes can wake a suspended GPU.
use frost_telemetry::{devices::Select, Reader};

fn main() {
    let reader = Reader("/".into());
    let inv = reader.gpu_inventory();
    let sample = std::env::args().skip(1).any(|s| s == "--metrics");
    println!(
        "Inventory complete: {} ({} devices)",
        inv.complete,
        inv.devices.len()
    );
    for device in &inv.devices {
        println!(
            "{:?}; vendor={:04x?}; device={:04x?}; driver={:?}; kind={:?}; VRAM bytes={:?}",
            device.id,
            device.vendor_id,
            device.device_id,
            device.driver,
            device.kind,
            device.vram_total
        );
        for node in &device.nodes {
            println!("  {} {:?}", node.path().display(), node.major_minor);
        }
        if sample {
            println!("  metrics: {:?}", reader.gpu_metrics_for(device));
        }
    }
    println!("Auto selection: {:?}", inv.select(Select::Auto));
}
