//! Video profiles and launch settings for the desktop demo.

use prism_sdk::CodecKind;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Resolution {
    Hd,
    FullHd,
    Qhd,
    Uhd,
    Uhd8k,
}

impl Resolution {
    pub(crate) const ALL: [Self; 5] = [Self::Hd, Self::FullHd, Self::Qhd, Self::Uhd, Self::Uhd8k];

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Hd => "720p",
            Self::FullHd => "1080p",
            Self::Qhd => "1440p",
            Self::Uhd => "4K",
            Self::Uhd8k => "8K",
        }
    }

    pub(crate) const fn dimensions(self) -> (u16, u16) {
        match self {
            Self::Hd => (1280, 720),
            Self::FullHd => (1920, 1080),
            Self::Qhd => (2560, 1440),
            Self::Uhd => (3840, 2160),
            Self::Uhd8k => (7680, 4320),
        }
    }

    pub(crate) const fn target_mbps(self) -> u32 {
        match self {
            Self::Hd => 12,
            Self::FullHd => 25,
            Self::Qhd => 32,
            Self::Uhd => 50,
            Self::Uhd8k => 90,
        }
    }
}

#[derive(Clone)]
pub(crate) struct Settings {
    pub(crate) input: Option<String>,
    pub(crate) use_bundled_input: bool,
    pub(crate) resolution: Resolution,
    pub(crate) fps: u16,
    pub(crate) drop_rate: f64,
    pub(crate) software_codec: Option<CodecKind>,
    pub(crate) adaptive: bool,
    pub(crate) screenshot: Option<std::path::PathBuf>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            input: None,
            use_bundled_input: true,
            resolution: Resolution::FullHd,
            fps: 60,
            drop_rate: 0.0,
            software_codec: None,
            adaptive: true,
            screenshot: None,
        }
    }
}

impl Settings {
    pub(crate) const fn codec_label(&self) -> &'static str {
        match self.software_codec {
            None => "HEVC 4:2:2",
            Some(CodecKind::Lossless) => "Lossless",
            Some(CodecKind::Radix10) => "Radix-10",
            Some(CodecKind::SplitBlocks) => "Split Blocks",
            Some(_) => "Raw",
        }
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.software_codec.is_some() && self.resolution != Resolution::FullHd {
            return Err(
                "Software codecs in this demo use 1920 × 1080. Select HEVC for this resolution."
                    .into(),
            );
        }
        Ok(())
    }
}

pub(crate) const HELP: &str = "prism-live-demo [--resolution 720p|1080p|1440p|4k|8k] \
[--codec hevc422|lossless|radix10|split-blocks|raw] [--input FILE|--synthetic] [--drop-rate 0..1] \
[--fps N] [--seconds N] [--adaptive|--fixed-rate] [--screenshot FILE.png]";

pub(crate) fn parse(args: impl IntoIterator<Item = String>) -> Result<(Settings, u64), String> {
    let mut settings = Settings::default();
    let mut seconds = 0;
    let mut args = args.into_iter();
    while let Some(key) = args.next() {
        if key == "--synthetic" {
            settings.input = None;
            settings.use_bundled_input = false;
            continue;
        }
        if matches!(key.as_str(), "--adaptive" | "--fixed-rate") {
            settings.adaptive = key == "--adaptive";
            continue;
        }
        let value = args
            .next()
            .ok_or_else(|| format!("missing value for {key}"))?;
        match key.as_str() {
            "--input" => settings.input = Some(value),
            "--screenshot" => settings.screenshot = Some(value.into()),
            "--resolution" => {
                settings.resolution = Resolution::ALL
                    .into_iter()
                    .find(|profile| profile.label().eq_ignore_ascii_case(&value))
                    .ok_or_else(|| format!("unsupported resolution '{value}'"))?;
            }
            "--codec" => {
                settings.software_codec = match value.as_str() {
                    "hevc422" => None,
                    "lossless" => Some(CodecKind::Lossless),
                    "radix10" => Some(CodecKind::Radix10),
                    "split-blocks" => Some(CodecKind::SplitBlocks),
                    "raw" => Some(CodecKind::Raw),
                    _ => return Err(format!("unsupported codec '{value}'")),
                };
            }
            "--fps" => {
                settings.fps = value.parse().map_err(|_| "invalid --fps".to_owned())?;
                if !(1..=240).contains(&settings.fps) {
                    return Err("--fps must be in 1..=240".into());
                }
            }
            "--drop-rate" => {
                settings.drop_rate = value
                    .parse()
                    .map_err(|_| "invalid --drop-rate".to_owned())?;
                if !(0.0..=1.0).contains(&settings.drop_rate) {
                    return Err("--drop-rate must be in 0..=1".into());
                }
            }
            "--seconds" => seconds = value.parse().map_err(|_| "invalid --seconds".to_owned())?,
            _ => return Err(format!("unknown option '{key}'")),
        }
    }
    settings.validate()?;
    Ok((settings, seconds))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uhd_profiles_select_native_video_dimensions() {
        for (label, expected) in [
            ("1080p", (1920, 1080)),
            ("4k", (3840, 2160)),
            ("8K", (7680, 4320)),
        ] {
            let (settings, _) = parse(["--resolution", label].map(str::to_owned)).unwrap();
            assert_eq!(expected, settings.resolution.dimensions());
            assert_eq!(60, settings.fps);
            assert!(settings.software_codec.is_none());
        }
    }

    #[test]
    fn explicit_synthetic_and_rate_choices_override_previous_choices() {
        let (settings, _) = parse(
            [
                "--input",
                "sample.mp4",
                "--synthetic",
                "--fixed-rate",
                "--adaptive",
            ]
            .map(str::to_owned),
        )
        .unwrap();
        assert!(settings.input.is_none());
        assert!(!settings.use_bundled_input);
        assert!(settings.adaptive);
    }

    #[test]
    fn codec_names_match_the_picker() {
        for (name, label) in [
            ("lossless", "Lossless"),
            ("radix10", "Radix-10"),
            ("split-blocks", "Split Blocks"),
        ] {
            let (settings, _) = parse(["--codec", name].map(str::to_owned)).unwrap();
            assert_eq!(settings.codec_label(), label);
        }
        for name in ["t4", "l3", "l2"] {
            assert!(parse(["--codec", name].map(str::to_owned)).is_err());
        }
    }

    #[test]
    fn software_resolution_and_invalid_drop_rate_are_rejected() {
        assert!(parse(["--codec", "lossless", "--resolution", "4k"].map(str::to_owned)).is_err());
        assert!(parse(["--drop-rate", "NaN"].map(str::to_owned)).is_err());
    }
}
