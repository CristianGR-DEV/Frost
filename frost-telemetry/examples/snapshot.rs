use frost_telemetry::Reader;
fn main() {
    let Some(bdf) = std::env::args().nth(1) else {
        eprintln!("Uso: snapshot DDDD:BB:SS.F");
        std::process::exit(2)
    };
    let r = Reader("/".into());
    let start = r.cpu();
    std::thread::sleep(std::time::Duration::from_millis(250));
    let cpu = r.cpu().and_then(|end| end.busy_percent_since(start?));
    println!(
        "CPU % {cpu:.2?}\nRAM (bytes) {:?}\nGPU {bdf} {:?}",
        r.memory(),
        r.gpu(&bdf)
    );
}
