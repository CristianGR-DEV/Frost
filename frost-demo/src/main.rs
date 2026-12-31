use frost_frame_stats::{Feedback, Kind, Stats, SubmissionId, Window};
use frost_telemetry::Reader;
use std::{env, process::ExitCode, thread, time::Duration};

fn fixture() -> Stats {
    let mut window = Window::new(1, Duration::ZERO, Duration::from_secs(1)).unwrap();
    for id in 0..120 {
        let at = Duration::from_nanos(id * 1_000_000_000 / 120);
        let key = SubmissionId { generation: 1, id };
        let kind = if id % 2 == 0 {
            window.source(1, at);
            Kind::Real
        } else {
            Kind::Generated
        };
        window.submit(key, at, kind);
        let feedback = if id % 12 == 11 {
            Feedback::Discarded
        } else {
            Feedback::Presented(at + Duration::from_millis(2))
        };
        window.feedback(key, feedback);
    }
    window.stats()
}

fn fixture_report() -> String {
    let s = fixture();
    format!(
        "SIMULADO · 1 s · sin medición del juego\n\
         Enviados: {} FPS ({} reales + {} generados)\n\
         Confirmados: {} | Descartados: {} | Pendientes: {}",
        s.sent_fps,
        s.real_sent_fps,
        s.generated_sent_fps,
        s.confirmed_presented,
        s.discarded,
        s.pending_feedback
    )
}

fn metric(value: Option<f64>, unit: &str) -> String {
    match value {
        Some(v) => format!("{v:.2} {unit}"),
        None => "N/D".into(),
    }
}

fn gib(bytes: Option<u64>) -> String {
    metric(bytes.map(|n| n as f64 / 1_073_741_824.0), "GiB")
}

fn gpu_report(
    bdf: Option<&str>,
    read: impl FnOnce(&str) -> Option<frost_telemetry::Gpu>,
) -> Result<String, String> {
    use std::fmt::Write;
    let Some(bdf) = bdf else {
        return Ok("GPU: N/D | VRAM: N/D\nTemperatura GPU: N/D".into());
    };
    let gpu =
        read(bdf).ok_or_else(|| format!("BDF inválido o dispositivo PCI no encontrado: {bdf}"))?;
    let mut report = format!(
        "GPU: {} | VRAM usada/total: {} / {}",
        metric(gpu.busy_percent.map(f64::from), "%"),
        gib(gpu.vram_used),
        gib(gpu.vram_total)
    );
    match gpu.temperatures.as_deref() {
        None | Some([]) => report.push_str("\nTemperatura GPU: N/D"),
        Some(temps) => {
            for t in temps {
                let name = t.label.as_deref().unwrap_or(&t.sensor);
                write!(
                    report,
                    "\n{name}: {}",
                    metric(t.millidegrees_c.map(|v| v as f64 / 1000.0), "°C")
                )
                .unwrap();
            }
        }
    }
    Ok(report)
}

fn snapshot(bdf: Option<&str>) -> Result<(), String> {
    let reader = Reader("/".into());
    let gpu = gpu_report(bdf, |id| reader.gpu(id))?;
    let cpu = reader.cpu().and_then(|first| {
        thread::sleep(Duration::from_millis(100));
        reader.cpu()?.busy_percent_since(first)
    });
    let ram = reader.memory();
    println!(
        "Telemetría real Linux · {}",
        bdf.unwrap_or("solo CPU y RAM")
    );
    println!(
        "CPU: {} | RAM usada/total: {} / {}",
        metric(cpu, "%"),
        gib(ram.used),
        gib(ram.total)
    );
    println!("{gpu}");
    Ok(())
}

fn run(args: &[String]) -> Result<(), String> {
    match args {
        [mode] if mode == "--fixture" => println!("{}", fixture_report()),
        [mode, rest @ ..] if rest.len() <= 1 && (mode == "--snapshot" || mode == "--demo") => {
            snapshot(rest.first().map(String::as_str))?;
            if mode == "--demo" {
                println!("\n{}", fixture_report());
            }
        }
        _ => return Err("Uso: frost-demo --fixture | --snapshot [BDF] | --demo [BDF]".into()),
    }
    Ok(())
}

fn main() -> ExitCode {
    match run(&env::args().skip(1).collect::<Vec<_>>()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("Error: {message}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_bdf_skips_gpu_read() {
        let report = gpu_report(None, |_| panic!("lectura de GPU inesperada")).unwrap();
        assert_eq!(report, "GPU: N/D | VRAM: N/D\nTemperatura GPU: N/D");
    }

    #[test]
    fn simulated_counts() {
        let s = fixture();
        assert_eq!(
            (s.source_fps, s.real_sent_fps, s.generated_sent_fps),
            (60., 60., 60.)
        );
        assert_eq!((s.sent_fps, s.displayed_fps), (120., Some(110.)));
        assert_eq!(
            (s.confirmed_presented, s.discarded, s.pending_feedback),
            (110, 10, 0)
        );
        assert!(fixture_report().starts_with("SIMULADO"));
    }

    #[test]
    fn units_and_missing_values() {
        assert_eq!(gib(Some(1 << 30)), "1.00 GiB");
        assert_eq!(metric(Some(0.), "%"), "0.00 %");
        assert_eq!(metric(Some(42.5), "°C"), "42.50 °C");
        assert_eq!(gib(None), "N/D");
    }
}
