//! Read-only formatting of the bounded rolling measurements already produced by
//! Frost. No capture, files, identifiers, telemetry transmission or extra I/O.
use crate::live::{CaptureHealth, Stats};
use frost_frame_stats::rolling::{Rate, Snapshot};
use std::time::Duration;

const NA: &str = "N/D";

pub fn rate(value: Rate) -> String {
    if !value.complete {
        return NA.into();
    }
    value
        .per_second
        .filter(|v| v.is_finite() && *v >= 0.)
        .map_or_else(|| NA.into(), |v| format!("{v:.1}"))
}

pub fn millis(value: Option<Duration>) -> String {
    value.map_or_else(
        || NA.into(),
        |v| format!("{:.1} ms", v.as_secs_f64() * 1000.),
    )
}

pub fn total_drops(snapshot: Snapshot) -> String {
    if snapshot.drops.complete {
        snapshot
            .drops
            .capture
            .saturating_add(snapshot.drops.planner)
            .saturating_add(snapshot.drops.renderer)
            .to_string()
    } else {
        NA.into()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub label: &'static str,
    pub value: String,
}

pub struct Details {
    /// Explains why no rows are current, or the actual duration of a rolling
    /// window. A short warm-up window is not represented as a full second.
    pub status: String,
    pub rows: Vec<Row>,
}

// A report describes one decision, not the throughput of the entire session.
fn decision(reason: frost_vulkan_demo::gpu::SkipReason) -> &'static str {
    use frost_vulkan_demo::gpu::SkipReason::*;
    match reason {
        Deadline => "No se alcanzó el plazo. Prueba un porcentaje de proceso menor.",
        Backlog => "Hay trabajo en cola. Prueba un multiplicador menor.",
        SourceRate => "El ritmo de la fuente es bajo. Comprueba la captura sin generación.",
        BudgetUnavailable => "Faltan mediciones para estimar el coste.",
        NoNetGain => "Las copias no mejoraron lo suficiente frente a la referencia sin generación.",
        LatencyBudget => "La latencia supera el límite. Prueba un porcentaje de proceso menor.",
        Repeated => "La imagen se repitió.",
        SceneChange => "Se detectó un cambio de escena.",
        DeviceBusy => "La GPU estaba ocupada. Revisa la carga si se repite.",
        LowConfidence => "La estimación del movimiento no fue fiable.",
    }
}

pub fn details(stats: Stats, active: bool, suspended: bool) -> Details {
    let pending = |status: &str| Details {
        status: if active {
            stats.generation_fallback.map_or_else(|| status.into(), |reason| {
                format!("{status} · Sin generación: {reason}. Se mantienen originales y escalado.")
            })
        } else { status.into() },
        rows: vec![Row {
            label: "FPS físicos del monitor",
            value: NA.into(),
        }],
    };
    if !active {
        return pending("En reposo · inicia Frost para medir una sesión.");
    }
    if suspended
        || matches!(
            stats.health,
            CaptureHealth::UnchangedPassthrough
                | CaptureHealth::Reacquiring
                | CaptureHealth::HiddenTarget
        )
    {
        return pending("En pausa · las mediciones anteriores no están vigentes.");
    }
    if stats.health != CaptureHealth::Live {
        return pending("Esperando imágenes nuevas.");
    }
    let Some(s) = stats.rolling else {
        return pending("Midiendo · aún no hay una ventana de datos.");
    };
    let drops = |v: u64| {
        if s.drops.complete {
            v.to_string()
        } else {
            NA.into()
        }
    };
    let confirmed = if s.feedback.complete {
        rate(s.confirmed)
    } else {
        // Partial compositor feedback must not be presented as complete FPS.
        NA.into()
    };
    let mut details = Details {
        status: format!(
            "Ventana medida: {:.2} s · objetivo 1 s",
            s.span.as_secs_f64()
        ),
        rows: [
            ("Fuente capturada/s", rate(s.source)),
            ("Generados listos/s", rate(s.generated)),
            ("Originales copiados/s", rate(s.real_submitted)),
            ("Generados copiados/s", rate(s.generated_submitted)),
            ("Copias X11 totales/s", rate(s.submitted)),
            ("Descartes captura", drops(s.drops.capture)),
            ("Descartes planificación", drops(s.drops.planner)),
            ("Descartes render", drops(s.drops.renderer)),
            (
                "Cola actual",
                s.backlog.map_or_else(|| NA.into(), |n| n.to_string()),
            ),
            ("FG Vulkan · lote p50", millis(s.gpu_time.p50)),
            ("FG Vulkan · lote p95", millis(s.gpu_time.p95)),
            (
                "Captura a copia · p50",
                millis(s.capture_to_submit.samples.p50),
            ),
            (
                "Captura a copia · p95",
                millis(s.capture_to_submit.samples.p95),
            ),
            ("Presentaciones confirmadas/s", confirmed),
            ("FPS físicos del monitor", NA.into()),
            ("FPS juego (render real)", NA.into()),
        ]
        .into_iter()
        .map(|(label, value)| Row { label, value })
        .collect(),
    };
    if let Some(reason) = stats.generation_fallback {
        details.status.push_str(" · Sin generación: ");
        details.status.push_str(reason);
        details.status.push_str(". Se mantienen originales y escalado.");
    }
    if stats.calibrating_baseline {
        details
            .status
            .push_str(" · Midiendo la referencia sin generación.");
    } else if let Some(report) = stats.budget_report {
        if s.span >= Duration::from_secs(1)
            && measured(s.source).is_some_and(|fps| fps > 0.)
            && measured(s.generated_submitted) == Some(0.)
        {
            details
                .status
                .push_str(" · En este intervalo hubo imágenes nuevas y ninguna copia generada.");
        }
        if let Some(reason) = report.reason {
            details.status.push_str(" · Último informe de generación. ");
            details.status.push_str(decision(reason));
        }
        if report.completed && !report.wall.is_zero() {
            details.rows.push(Row {
                label: "Último lote · tiempo total",
                value: millis(Some(report.wall)),
            });
        }
    }
    for (label, value) in [
        ("Muestras captura · sesión", stats.capture_samples),
        ("Muestras repetidas · sesión", stats.duplicate_samples),
        ("Omisión GPU ocupada · sesión", stats.skip_busy),
        ("Omisión corte · sesión", stats.skip_cut),
        ("Omisión plazo · sesión", stats.skip_deadline),
        ("Omisión confianza · sesión", stats.skip_confidence),
        ("Omisión cola · sesión", stats.skip_backlog),
        ("Omisión sin ganancia · sesión", stats.skip_no_gain),
        ("Omisión latencia · sesión", stats.skip_latency_budget),
        ("Omisión ritmo fuente · sesión", stats.skip_source_rate),
        (
            "Presupuesto desconocido · sesión",
            stats.skip_budget_unknown,
        ),
        ("Omisión no clasificada · sesión", stats.skip_unknown),
    ] {
        details.rows.push(Row {
            label,
            value: value.to_string(),
        });
    }
    details.rows.push(Row {
        label: "Imágenes no observadas",
        value: stats
            .source_missed
            .map_or_else(|| NA.into(), |v| v.to_string()),
    });
    details.rows.push(Row {
        label: "Referencia sin FG · misma sesión",
        value: if stats.calibrating_baseline {
            "Midiendo".into()
        } else {
            stats
                .baseline_fps
                .map_or_else(|| NA.into(), |v| format!("{v:.1} copias/s"))
        },
    });
    details.rows.push(Row {
        label: "Copias con FG · evidencia",
        value: stats
            .processed_copy_fps
            .map_or_else(|| NA.into(), |v| format!("{v:.1} copias/s")),
    });
    if let Some(d) = stats.diagnostics {
        for (label, load) in [
            ("FG carga de admisión", d.gpu_busy_percent),
            ("AMD DRM carga contextual", d.amd_drm_busy_percent),
        ] {
            details.rows.push(Row {
                label,
                value: load.map_or_else(|| NA.into(), |v| format!("{v} %")),
            });
        }
        for (label, timing) in [
            ("Captura · media", d.capture),
            ("Lectura · media", d.readback),
            ("Conversión · media", d.convert),
            ("FG llamada Vulkan · media", d.gpu_wall),
            ("Escalado · media", d.scale),
            ("Carga · media", d.upload),
            ("Copia X11 · media", d.present),
        ] {
            details.rows.push(Row {
                label,
                value: timing
                    .mean_ms()
                    .map_or_else(|| NA.into(), |v| format!("{v:.2} ms")),
            });
        }
    } else {
        details.rows.push(Row {
            label: "Traza detallada local",
            value: "N/D (FROST_DIAGNOSTICS=1 al iniciar)".into(),
        });
    }
    details
}

/// Explicit user-saved local reference. No window identity, path, title, pixel
/// data or timestamp is retained. It is not a game benchmark or an automatic
/// comparison across unrelated scenes.
#[derive(Clone, Copy, Debug)]
pub struct Baseline {
    pub source: f64,
    pub copies: f64,
    pub input: crate::Resolution,
    pub output: crate::Resolution,
    pub filter: Option<crate::scale::Filter>,
}

fn measured(rate: Rate) -> Option<f64> {
    rate.complete
        .then_some(rate.per_second)
        .flatten()
        .filter(|v| v.is_finite() && *v >= 0.)
}

pub fn baseline(
    stats: Stats,
    attached: bool,
    generating: bool,
    suspended: bool,
    input: crate::Resolution,
) -> Option<Baseline> {
    if !attached || generating || suspended || stats.health != CaptureHealth::Live {
        return None;
    }
    let snap = stats.rolling?;
    if snap.span < Duration::from_millis(950)
        || !snap.generated.complete
        || !snap.generated_submitted.complete
        || snap.generated.count != 0
        || snap.generated_submitted.count != 0
    {
        return None;
    }
    Some(Baseline {
        source: measured(snap.source)?,
        copies: measured(snap.submitted)?,
        input,
        output: stats.output?,
        filter: stats.effective_filter,
    })
}

pub fn comparison(
    saved: Option<Baseline>,
    stats: Stats,
    attached: bool,
    generating: bool,
    suspended: bool,
    current_input: Option<crate::Resolution>,
) -> (String, Vec<Row>) {
    let Some(base) = saved else {
        return ("Para comparar, mide la misma escena con generación desactivada y guarda una referencia desde esta pantalla.".into(), Vec::new());
    };
    let mut rows = vec![
        Row {
            label: "Referencia sin FG · fuente/s",
            value: format!("{:.1}", base.source),
        },
        Row {
            label: "Referencia sin FG · copias/s",
            value: format!("{:.1}", base.copies),
        },
    ];
    let comparable = attached
        && generating
        && !suspended
        && stats.health == CaptureHealth::Live
        && current_input == Some(base.input)
        && stats.output == Some(base.output)
        && stats.effective_filter == base.filter;
    if comparable {
        if let Some(snap) = stats
            .rolling
            .filter(|s| s.span >= Duration::from_millis(950))
        {
            if let (Some(source), Some(generated), Some(copies)) = (
                measured(snap.source),
                measured(snap.generated_submitted),
                measured(snap.submitted),
            ) {
                rows.push(Row {
                    label: "Con FG · fuente capturada/s",
                    value: format!("{source:.1}"),
                });
                rows.push(Row {
                    label: "Con FG · generados copiados/s",
                    value: format!("{generated:.1}"),
                });
                rows.push(Row {
                    label: "Con FG · copias X11 totales/s",
                    value: format!("{copies:.1}"),
                });
                rows.push(Row {
                    label: "Cambio observado · copias/s",
                    value: format!("{:+.1}", copies - base.copies),
                });
                return ("Referencia manual previa. Compara la misma escena y ajustes; esto no mide FPS internos del juego ni refresco físico.".into(), rows);
            }
        }
    }
    ("Referencia guardada. Para comparar, activa FG con la misma resolución de proceso, salida y filtro; espera al menos 1 s de captura activa.".into(), rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use frost_frame_stats::rolling::{Drops, Latency, Percentiles};
    fn full_rate(n: usize) -> Rate {
        Rate {
            count: n,
            complete: true,
            per_second: Some(n as f64),
        }
    }
    fn value<'a>(details: &'a Details, label: &str) -> &'a str {
        &details
            .rows
            .iter()
            .find(|r| r.label == label)
            .unwrap()
            .value
    }
    #[test]
    fn explain_last_decision_only_with_current_data() {
        let mut stats = Stats {
            health: CaptureHealth::Live,
            rolling: Some(Snapshot::default()),
            budget_report: Some(frost_vulkan_demo::live_budget::LiveBudgetReport {
                reason: Some(frost_vulkan_demo::gpu::SkipReason::Deadline),
                wall: Duration::from_millis(12),
                ..Default::default()
            }),
            ..Default::default()
        };
        let d = details(stats, true, false);
        assert!(d.status.contains("plazo"));
        assert!(!d.rows.iter().any(|r| r.label.contains("Último lote")));
        assert!(!details(stats, true, true).status.contains("plazo"));
        stats.budget_report.as_mut().unwrap().completed = true;
        assert_eq!(
            value(&details(stats, true, false), "Último lote · tiempo total"),
            "12.0 ms"
        );
        let window = stats.rolling.as_mut().unwrap();
        window.span = Duration::from_secs(1);
        window.source = full_rate(30);
        window.generated_submitted = full_rate(0);
        assert!(details(stats, true, false).status.contains("ninguna copia"));
        stats.rolling.as_mut().unwrap().generated_submitted.complete = false;
        assert!(!details(stats, true, false).status.contains("ninguna copia"));
        stats.calibrating_baseline = true;
        assert!(!details(stats, true, false).status.contains("plazo"));
    }
    #[test]
    fn distinct_rolling_rates_and_no_physical_measurement() {
        let mut stats = Stats::default();
        stats.health = CaptureHealth::Live;
        stats.presented = 9_999; // cumulative counter must never become FPS
        let mut snapshot = Snapshot {
            span: Duration::from_secs(1),
            source: full_rate(30),
            generated: full_rate(27),
            real_submitted: full_rate(29),
            generated_submitted: full_rate(23),
            submitted: full_rate(52),
            drops: Drops {
                capture: 1,
                planner: 2,
                renderer: 4,
                complete: true,
            },
            backlog: Some(3),
            gpu_time: Percentiles {
                p50: Some(Duration::from_micros(4500)),
                ..Default::default()
            },
            capture_to_submit: Latency {
                missing: 0,
                samples: Percentiles {
                    p95: Some(Duration::from_millis(28)),
                    ..Default::default()
                },
            },
            ..Default::default()
        };
        stats.rolling = Some(snapshot);
        let d = details(stats, true, false);
        assert_eq!(value(&d, "Fuente capturada/s"), "30.0");
        assert_eq!(value(&d, "Generados listos/s"), "27.0");
        assert_eq!(value(&d, "Originales copiados/s"), "29.0");
        assert_eq!(value(&d, "Generados copiados/s"), "23.0");
        assert_eq!(value(&d, "Copias X11 totales/s"), "52.0");
        assert_eq!(value(&d, "FG Vulkan · lote p50"), "4.5 ms");
        assert_eq!(value(&d, "Captura a copia · p95"), "28.0 ms");
        assert_eq!(value(&d, "FPS físicos del monitor"), "N/D");
        assert_eq!(value(&d, "Presentaciones confirmadas/s"), "N/D");
        assert_eq!(value(&d, "Cola actual"), "3");
        assert_eq!(total_drops(snapshot), "7");
        snapshot.source.complete = false;
        snapshot.drops.complete = false;
        snapshot.backlog = None;
        stats.rolling = Some(snapshot);
        let d = details(stats, true, false);
        assert_eq!(value(&d, "Fuente capturada/s"), "N/D");
        assert_eq!(value(&d, "Descartes captura"), "N/D");
        assert_eq!(value(&d, "Cola actual"), "N/D");
        assert_eq!(total_drops(snapshot), "N/D");
    }
    #[test]
    fn baseline_needs_explicit_actual_off_session_and_compatible_comparison() {
        use crate::{scale::Filter, Resolution};
        let mut stats = Stats::default();
        stats.health = CaptureHealth::Live;
        stats.output = Some(Resolution::HD);
        stats.effective_filter = Some(Filter::Bilinear);
        stats.rolling = Some(Snapshot {
            span: Duration::from_secs(1),
            source: full_rate(50),
            generated: full_rate(0),
            generated_submitted: full_rate(0),
            submitted: full_rate(50),
            ..Default::default()
        });
        assert!(baseline(stats, true, true, false, Resolution::SD).is_none());
        assert!(baseline(stats, false, false, false, Resolution::SD).is_none());
        assert!(baseline(stats, true, false, true, Resolution::SD).is_none());
        let saved = baseline(stats, true, false, false, Resolution::SD).unwrap();
        stats.rolling = Some(Snapshot {
            span: Duration::from_secs(1),
            source: full_rate(40),
            generated: full_rate(40),
            generated_submitted: full_rate(40),
            submitted: full_rate(80),
            ..Default::default()
        });
        let (note, rows) = comparison(Some(saved), stats, true, true, false, Some(Resolution::SD));
        assert!(note.contains("no mide FPS internos"));
        assert!(rows
            .iter()
            .any(|r| r.label == "Cambio observado · copias/s" && r.value == "+30.0"));
        let (_, wrong) = comparison(Some(saved), stats, true, true, false, Some(Resolution::HD));
        assert_eq!(wrong.len(), 2);
        let (_, paused) = comparison(Some(saved), stats, true, true, true, Some(Resolution::SD));
        assert_eq!(paused.len(), 2);
    }

    #[test]
    fn hidden_or_suspended_never_reuses_old_rates() {
        let mut stats = Stats::default();
        stats.health = CaptureHealth::Live;
        stats.rolling = Some(Snapshot {
            source: full_rate(30),
            ..Default::default()
        });
        for (active, suspended, health) in [
            (false, false, CaptureHealth::Live),
            (true, true, CaptureHealth::Live),
            (true, false, CaptureHealth::UnchangedPassthrough),
            (true, false, CaptureHealth::Reacquiring),
            (true, false, CaptureHealth::HiddenTarget),
        ] {
            stats.health = health;
            let d = details(stats, active, suspended);
            assert_eq!(d.rows.len(), 1);
            assert_eq!(value(&d, "FPS físicos del monitor"), "N/D");
        }
        stats.health = CaptureHealth::Live;
        stats.rolling = None;
        assert!(details(stats, true, false).status.contains("Midiendo"));
    }
}
