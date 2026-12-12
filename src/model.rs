use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Idiom {
    #[default]
    Album,
    Classical,
    Score,
    Compilation,
    Live,
    Single,
    Spoken,
}

impl fmt::Display for Idiom {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Album => "album",
            Self::Classical => "classical",
            Self::Score => "score",
            Self::Compilation => "compilation",
            Self::Live => "live",
            Self::Single => "single",
            Self::Spoken => "spoken",
        };
        f.write_str(s)
    }
}

impl FromStr for Idiom {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "album" => Ok(Self::Album),
            "classical" => Ok(Self::Classical),
            "score" | "ost" | "soundtrack" => Ok(Self::Score),
            "compilation" | "comp" => Ok(Self::Compilation),
            "live" | "set" => Ok(Self::Live),
            "single" => Ok(Self::Single),
            "spoken" | "audiobook" | "podcast" => Ok(Self::Spoken),
            _ => Err(format!("unknown idiom: {s}")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProvenanceSource {
    MusicBrainz,
    AcoustId,
    Local,
    User,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Provenance {
    pub source: ProvenanceSource,
    /// Match confidence in `0.0..=1.0`, if produced by an automated matcher.
    pub confidence: Option<f64>,
}

impl Provenance {
    pub fn is_uncertain(&self, threshold: f64) -> bool {
        self.confidence.is_some_and(|score| score < threshold)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreditRole {
    Artist,
    AlbumArtist,
    Composer,
    OriginalComposer,
    Lyricist,
    Arranger,
    Conductor,
    Performer,
    Producer,
    Engineer,
    Mixer,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Credit {
    pub name: String,
    pub role: CreditRole,
    pub instrument: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioFormat {
    Flac,
    Alac,
    Wav,
    Aiff,
    WavPack,
    Opus,
    Aac,
    Vorbis,
    Mp3,
    Other(String),
}

impl AudioFormat {
    pub fn is_lossless(&self) -> bool {
        matches!(
            self,
            Self::Flac | Self::Alac | Self::Wav | Self::Aiff | Self::WavPack
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idiom_parses_aliases() {
        assert_eq!("ost".parse::<Idiom>().unwrap(), Idiom::Score);
        assert_eq!("Classical".parse::<Idiom>().unwrap(), Idiom::Classical);
        assert!("unknown".parse::<Idiom>().is_err());
    }

    #[test]
    fn provenance_flags_uncertain_below_threshold() {
        let low = Provenance {
            source: ProvenanceSource::MusicBrainz,
            confidence: Some(0.84),
        };
        let high = Provenance {
            source: ProvenanceSource::MusicBrainz,
            confidence: Some(0.96),
        };
        let local = Provenance {
            source: ProvenanceSource::Local,
            confidence: None,
        };
        assert!(low.is_uncertain(0.92));
        assert!(!high.is_uncertain(0.92));
        assert!(!local.is_uncertain(0.92));
    }

    #[test]
    fn audio_format_lossless_classification() {
        assert!(AudioFormat::Flac.is_lossless());
        assert!(AudioFormat::Alac.is_lossless());
        assert!(!AudioFormat::Opus.is_lossless());
        assert!(!AudioFormat::Mp3.is_lossless());
    }
}
