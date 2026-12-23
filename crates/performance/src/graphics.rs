use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Scaler {
    Auto,
    Integer,
    Fit,
    Fill,
    Stretch,
}

impl Scaler {
    pub const ALL: &[Self] = &[
        Self::Auto,
        Self::Integer,
        Self::Fit,
        Self::Fill,
        Self::Stretch,
    ];
    pub fn argument(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Integer => "integer",
            Self::Fit => "fit",
            Self::Fill => "fill",
            Self::Stretch => "stretch",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Filter {
    Linear,
    Nearest,
    Fsr,
    Nis,
    Pixel,
    Sgsr,
}

impl Filter {
    pub const ALL: &[Self] = &[
        Self::Linear,
        Self::Nearest,
        Self::Fsr,
        Self::Nis,
        Self::Pixel,
        Self::Sgsr,
    ];
    pub fn argument(self) -> &'static str {
        match self {
            Self::Linear => "linear",
            Self::Nearest => "nearest",
            Self::Fsr => "fsr",
            Self::Nis => "nis",
            Self::Pixel => "pixel",
            Self::Sgsr => "sgsr",
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct NestedCapabilities {
    pub render_size: bool,
    pub scalers: Vec<Scaler>,
    pub filters: Vec<Filter>,
}

impl NestedCapabilities {
    /// The caller validates that this launch path starts a dedicated compositor.
    pub fn from_help(help: &str, dedicated_compositor: bool) -> Self {
        if !dedicated_compositor {
            return Self::default();
        }
        let setting = |flag| help.lines().find(|line| has_token(line, flag));
        let scalers = setting("--scaler")
            .map(|line| {
                Scaler::ALL
                    .iter()
                    .copied()
                    .filter(|option| has_token(line, option.argument()))
                    .collect()
            })
            .unwrap_or_default();
        let filters = setting("--filter")
            .map(|line| {
                Filter::ALL
                    .iter()
                    .copied()
                    .filter(|option| has_token(line, option.argument()))
                    .collect()
            })
            .unwrap_or_default();
        Self {
            render_size: ["-w", "-h", "-W", "-H"]
                .into_iter()
                .all(|flag| setting(flag).is_some()),
            scalers,
            filters,
        }
    }
}

fn has_token(line: &str, token: &str) -> bool {
    line.split(|value: char| !(value.is_ascii_alphanumeric() || value == '-'))
        .any(|item| item == token)
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct LaunchGraphics {
    pub render_percent: Option<u8>,
    pub scaler: Option<Scaler>,
    pub filter: Option<Filter>,
}

impl LaunchGraphics {
    pub fn arguments(
        &self,
        caps: &NestedCapabilities,
        output_width: u32,
        output_height: u32,
    ) -> Result<Vec<String>, String> {
        let mut args = Vec::new();
        if let Some(percent) = self.render_percent {
            if !caps.render_size {
                return Err("dedicated game's render size is unavailable".into());
            }
            if !(25..=100).contains(&percent)
                || !(256..=16384).contains(&output_width)
                || !(256..=16384).contains(&output_height)
            {
                return Err("invalid game render percentage or display dimensions".into());
            }
            let size = |value: u32| ((value * u32::from(percent) + 50) / 100).next_multiple_of(2);
            args.extend([
                "-w".into(),
                size(output_width).to_string(),
                "-h".into(),
                size(output_height).to_string(),
                "-W".into(),
                output_width.to_string(),
                "-H".into(),
                output_height.to_string(),
            ]);
        }
        if let Some(scaler) = self.scaler {
            if !caps.scalers.contains(&scaler) {
                return Err("scaler is unavailable on this launch path".into());
            }
            args.extend(["-S".into(), scaler.argument().into()]);
        }
        if let Some(filter) = self.filter {
            if !caps.filters.contains(&filter) {
                return Err("render filter is unavailable on this launch path".into());
            }
            args.extend(["-F".into(), filter.argument().into()]);
        }
        Ok(args)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_help_options_and_computes_independent_dimensions() {
        let help = "-w width\n-h height\n-W output width\n-H output height\n-S, --scaler (auto, integer, fit, fill, stretch)\n-F, --filter (linear, nearest, fsr, nis)";
        let settings = LaunchGraphics {
            render_percent: Some(75),
            scaler: Some(Scaler::Fit),
            filter: Some(Filter::Fsr),
        };
        assert!(settings
            .arguments(&NestedCapabilities::from_help(help, false), 1920, 1080)
            .is_err());
        let capabilities = NestedCapabilities::from_help(help, true);
        assert!(!capabilities.filters.contains(&Filter::Sgsr));
        assert_eq!(
            settings.arguments(&capabilities, 1920, 1080).unwrap(),
            ["-w", "1440", "-h", "810", "-W", "1920", "-H", "1080", "-S", "fit", "-F", "fsr"]
        );
    }
}
