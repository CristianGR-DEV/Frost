//! Renderer preferences are independent of labels and stored option indices.
use crate::cadence_ui::{Launch, Selection, AVAILABLE};
use crate::{
    scale::{Filter, Plan},
    Profile, Resolution, OFF, SCALE, SOURCE,
};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sizing {
    Auto,
    Quarters(u8),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scaling {
    pub filter: Filter,
    pub input: Resolution,
    pub processing_percent: Option<u8>,
    pub sizing: Sizing,
    pub attached: bool,
}
impl Scaling {
    pub fn plan(self) -> Plan {
        if self.attached {
            // Existing fixed profiles keep the old width/height bound until
            // explicitly changed, so ultrawide/windowed content is preserved.
            return match self.processing_percent {
                Some(100) => {
                    Plan::window_processing(crate::scale::ProcessingSize::Native, self.filter)
                }
                Some(q) => {
                    Plan::window_processing(crate::scale::ProcessingSize::Percent(q), self.filter)
                }
                None => Plan::window_request(self.input, self.filter),
            };
        }
        let q = match self.sizing {
            Sizing::Auto => 8.min(Plan::limit(self.input)),
            Sizing::Quarters(q) => q,
        };
        Plan::new(self.input, self.filter, q)
    }
}
impl Profile {
    pub fn generation(&self) -> Selection {
        match self.fg {
            v if v == crate::FG[2] => Selection::X3,
            v if v == crate::FG[3] => Selection::X4,
            v if v == crate::FG[4] => Selection::Adaptive,
            v if v == OFF => Selection::Off,
            _ => Selection::X2,
        }
    }
    pub fn generation_launch(&self) -> Result<Launch, &'static str> {
        use crate::live::{GenerationMode, GenerationOptions, GenerationPolicy};
        let attached = self.source == SOURCE[0];
        let launch =
            self.generation()
                .launch(attached, AVAILABLE, self.pace_limit, self.adaptive_target)?;
        if self.generation_policy != GenerationPolicy::MaximizeCopies
            || self.generation() == Selection::Off
        {
            return Ok(launch);
        }
        if !attached {
            return Err("Priorizar salida requiere una ventana; usa Conservar base para Demo.");
        }
        let mut options = match launch {
            Launch::Legacy { interpolate: true } => {
                GenerationOptions::new(GenerationMode::X2, u32::from(self.pace_limit.value()))
            }
            Launch::Paced(options) => options,
            _ => return Ok(launch),
        };
        options.policy = GenerationPolicy::MaximizeCopies;
        // Backend measures comparable originals in the same live target before FG.
        options.baseline_copies_per_second = None;
        Ok(Launch::Paced(options))
    }
    pub fn scaling(&self) -> Scaling {
        let filter = match self.scale {
            v if v == SCALE[1] => Filter::Nearest,
            v if v == SCALE[2] => Filter::Integer,
            v if v == SCALE[3] => Filter::Bilinear,
            v if v == SCALE[4] => Filter::Lanczos3,
            v if v == SCALE[5] => Filter::Scale2x,
            _ => Filter::Native,
        };
        Scaling {
            filter,
            input: self.resolution,
            processing_percent: self.processing_percent,
            attached: self.source == SOURCE[0],
            sizing: if filter == Filter::Scale2x {
                Sizing::Quarters(8)
            } else if self.custom() {
                Sizing::Quarters(self.factor)
            } else {
                Sizing::Auto
            },
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn maximize_maps_explicit_backend_and_no_cross_session_baseline() {
        let mut p = Profile::new("Prueba");
        assert!(matches!(
            p.generation_launch(),
            Ok(Launch::Legacy { interpolate: true })
        ));
        p.generation_policy = crate::live::GenerationPolicy::MaximizeCopies;
        for fg in [crate::FG[1], crate::FG[2], crate::FG[3], crate::FG[4]] {
            p.fg = fg;
            let Launch::Paced(options) = p.generation_launch().unwrap() else {
                panic!("missing backend policy")
            };
            assert_eq!(
                options.policy,
                crate::live::GenerationPolicy::MaximizeCopies
            );
            assert_eq!(options.baseline_copies_per_second, None);
        }
        p.source = SOURCE[1];
        assert!(p.generation_launch().is_err());
    }
    #[test]
    fn source_capability_blocks_advanced_demo() {
        let mut profile = Profile::new("Prueba");
        profile.fg = OFF;
        assert!(matches!(
            profile.generation_launch(),
            Ok(Launch::Legacy { interpolate: false })
        ));
        profile.source = SOURCE[1];
        for fg in [crate::FG[2], crate::FG[3], crate::FG[4]] {
            profile.fg = fg;
            assert!(profile.generation_launch().is_err());
        }
        profile.fg = crate::FG[1];
        assert!(matches!(
            profile.generation_launch(),
            Ok(Launch::Legacy { interpolate: true })
        ));
        profile.source = SOURCE[0];
        profile.fg = crate::FG[4];
        assert!(matches!(profile.generation_launch(), Ok(Launch::Paced(_))));
    }
}
