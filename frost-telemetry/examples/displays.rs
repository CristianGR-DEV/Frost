//! Read-only connector inventory. No EDID identity fields or bytes are printed.
use frost_telemetry::Reader;

fn main() {
    let inv = Reader("/".into()).display_inventory();
    println!(
        "Connectors complete: {} ({})",
        inv.complete,
        inv.connectors.len()
    );
    for c in inv.connectors {
        println!("{}-{} {:?}; status={:?}; encoder={:?}; advertised resolutions={:?}; HDR advertised={:?}; active metadata={:?}", c.id.card_index,c.id.name,c.role,c.connection,c.encoder_enabled,c.advertised_resolutions().collect::<Vec<_>>(),c.advertised_hdr,c.active);
    }
}
