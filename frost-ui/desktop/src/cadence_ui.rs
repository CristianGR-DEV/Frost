//! A display-and-input contract for advanced generation. Fidelity labels and
//! backend availability must be enabled together, never via a UI-only switch.
use crate::live::{GenerationMode, GenerationOptions};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Selection {
    Off,
    X2,
    X3,
    X4,
    Adaptive,
}

/// These rates are *software limits/targets*, not detected monitor refresh.
/// Keep values discrete and bounded to the renderer's documented interval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Rate(u16);
impl Rate {
    pub const ALL: [Rate; 8] = [
        Rate(60),
        Rate(75),
        Rate(90),
        Rate(120),
        Rate(144),
        Rate(165),
        Rate(240),
        Rate(360),
    ];
    pub const DEFAULT_LIMIT: Rate = Rate(120);
    pub const DEFAULT_TARGET: Rate = Rate(60);
    pub fn from_u16(fps: u16) -> Option<Self> {
        let parsed = Self(fps);
        Self::ALL.contains(&parsed).then_some(parsed)
    }
    pub fn value(self) -> u16 {
        self.0
    }
}
impl std::fmt::Display for Rate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} FPS", self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Capability {
    pub fixed_advanced: bool,
    pub adaptive: bool,
}
/// The same-window pipeline has independently validated these modes with a
/// synthetic source. Throughput is experimental; limits are not guarantees.
pub const AVAILABLE: Capability = Capability {
    fixed_advanced: true,
    adaptive: true,
};
impl Capability {
    pub fn supports(self, selection: Selection, attached: bool) -> bool {
        match selection {
            Selection::Off | Selection::X2 => true,
            Selection::X3 | Selection::X4 => attached && self.fixed_advanced,
            Selection::Adaptive => attached && self.adaptive,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum Launch {
    Legacy { interpolate: bool },
    Paced(GenerationOptions),
}

impl Launch {
    pub fn interpolate(self) -> bool {
        match self {
            Self::Legacy { interpolate } => interpolate,
            Self::Paced(options) => options.mode != GenerationMode::Off,
        }
    }
    pub fn label(self) -> String {
        match self {
            Self::Legacy { interpolate: false } => "Solo originales".into(),
            Self::Legacy { interpolate: true } => "Fijo ×2".into(),
            Self::Paced(options) => match options.mode {
                GenerationMode::X3 => format!("×3 · límite {} FPS", options.refresh_hz),
                GenerationMode::X4 => format!("×4 · límite {} FPS", options.refresh_hz),
                GenerationMode::Adaptive { target_fps } => {
                    format!("AFG · objetivo {target_fps} FPS")
                }
                GenerationMode::X2 => "Fijo ×2".into(),
                GenerationMode::Off => "Solo originales".into(),
            },
        }
    }
}

impl Selection {
    /// Reject unsupported configurations explicitly: do not fall back to a
    /// different algorithm while continuing to advertise the requested one.
    pub fn launch(
        self,
        attached: bool,
        capability: Capability,
        limit: Rate,
        target: Rate,
    ) -> Result<Launch, &'static str> {
        if !capability.supports(self, attached) {
            return Err(if attached {
                "Cadencia aún no disponible en este motor."
            } else {
                "Cadencia avanzada requiere superponer una ventana X11/XWayland."
            });
        }
        let cap = u32::from(limit.value());
        let (mode, refresh) = match self {
            Selection::Off => return Ok(Launch::Legacy { interpolate: false }),
            // Legacy X2 retains the current unpaced path and does not claim a
            // configurable software cap. The advanced modes use the planner.
            Selection::X2 => return Ok(Launch::Legacy { interpolate: true }),
            Selection::X3 => (GenerationMode::X3, cap),
            Selection::X4 => (GenerationMode::X4, cap),
            Selection::Adaptive => {
                let requested = u32::from(target.value());
                // The rate is a software target/cap, not physical refresh.
                (
                    GenerationMode::Adaptive {
                        target_fps: requested,
                    },
                    requested,
                )
            }
        };
        let options = GenerationOptions::new(mode, refresh);
        if options.planner().is_none() {
            return Err("Cadencia o latencia fuera de los límites.");
        }
        Ok(Launch::Paced(options))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn launch(
        mode: Selection,
        attached: bool,
        capability: Capability,
    ) -> Result<Launch, &'static str> {
        mode.launch(
            attached,
            capability,
            Rate::from_u16(144).unwrap(),
            Rate::from_u16(60).unwrap(),
        )
    }
    #[test]
    fn unavailable_advanced_cadence_rejected_no_legacy_substitution() {
        for mode in [Selection::X3, Selection::X4, Selection::Adaptive] {
            assert!(launch(mode, true, Capability::default()).is_err());
            assert!(launch(
                mode,
                false,
                Capability {
                    fixed_advanced: true,
                    adaptive: true
                }
            )
            .is_err());
        }
        assert!(matches!(
            launch(Selection::Off, false, Capability::default()),
            Ok(Launch::Legacy { interpolate: false })
        ));
        assert!(matches!(
            launch(Selection::X2, false, Capability::default()),
            Ok(Launch::Legacy { interpolate: true })
        ));
    }
    #[test]
    fn each_paced_configuration_is_exact_and_capability_gated() {
        let caps = Capability {
            fixed_advanced: true,
            adaptive: true,
        };
        for (selection, expected_mode, refresh) in [
            (Selection::X3, GenerationMode::X3, 144),
            (Selection::X4, GenerationMode::X4, 144),
            (
                Selection::Adaptive,
                GenerationMode::Adaptive { target_fps: 60 },
                60,
            ),
        ] {
            let Ok(Launch::Paced(options)) = launch(selection, true, caps) else {
                panic!("expected paced launch")
            };
            assert_eq!(options.mode, expected_mode);
            assert_eq!(options.refresh_hz, refresh);
        }
        assert!(launch(
            Selection::X3,
            true,
            Capability {
                fixed_advanced: false,
                adaptive: true
            }
        )
        .is_err());
        assert!(launch(
            Selection::Adaptive,
            true,
            Capability {
                fixed_advanced: true,
                adaptive: false
            }
        )
        .is_err());
    }
    #[test]
    fn rate_validation_rejects_unrepresentable_preferences() {
        for rate in [0, 1, 59, 361, u16::MAX] {
            assert!(Rate::from_u16(rate).is_none());
        }
        assert_eq!(Rate::DEFAULT_LIMIT.value(), 120);
        assert_eq!(Rate::DEFAULT_TARGET.value(), 60);
        assert_eq!(Rate::from_u16(240).unwrap().to_string(), "240 FPS");
    }
}
