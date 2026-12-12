use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rusty_chromaprint::{Configuration, FingerprintCompressor, Fingerprinter};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::path::Path;
use symphonia::core::codecs::CodecParameters;
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use thiserror::Error;

/// Standard AcoustID window: fingerprint up to the first 120 seconds of audio.
const MAX_FINGERPRINT_SECS: u64 = 120;

#[derive(Debug, Error)]
pub enum FingerprintError {
    #[error("failed to open audio file: {0}")]
    Io(#[from] std::io::Error),
    #[error("audio decode error: {0}")]
    Decode(String),
    #[error("audio too short or silent to fingerprint")]
    EmptyFingerprint,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioFingerprint {
    pub duration_secs: u32,
    pub compressed_b64: String,
}

/// Computes an AcoustID-compatible Chromaprint fingerprint in-process using Symphonia + rusty-chromaprint.
pub fn fingerprint_file(path: &Path) -> Result<AudioFingerprint, FingerprintError> {
    let file = File::open(path)?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }

    let mut format = symphonia::default::get_probe()
        .probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|e| FingerprintError::Decode(e.to_string()))?;

    let track = format
        .first_track_known_codec(TrackType::Audio)
        .ok_or_else(|| FingerprintError::Decode("no supported audio track".into()))?;
    let Some(CodecParameters::Audio(params)) = &track.codec_params else {
        return Err(FingerprintError::Decode("missing audio parameters".into()));
    };

    let sample_rate = params
        .sample_rate
        .ok_or_else(|| FingerprintError::Decode("missing sample rate".into()))?;
    let channels = params
        .channels
        .as_ref()
        .map(|c| c.count() as u32)
        .unwrap_or(2);
    let track_id = track.id;
    let total_frames_hint = track.num_frames;

    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(params, &AudioDecoderOptions::default())
        .map_err(|e| FingerprintError::Decode(e.to_string()))?;

    let config = Configuration::preset_test2();
    let mut fp = Fingerprinter::new(&config);
    fp.start(sample_rate, channels)
        .map_err(|e| FingerprintError::Decode(format!("chromaprint reset failed: {e:?}")))?;

    let max_frames = u64::from(sample_rate) * MAX_FINGERPRINT_SECS;
    let mut decoded_frames: u64 = 0;
    let mut scratch: Vec<i16> = Vec::new();

    while decoded_frames < max_frames {
        let packet = match format.next_packet() {
            Ok(Some(p)) => p,
            Ok(None) => break,
            Err(SymError::ResetRequired) => break,
            Err(e) => return Err(FingerprintError::Decode(e.to_string())),
        };
        if packet.track_id != track_id {
            continue;
        }
        match decoder.decode(&packet) {
            Ok(buf) => {
                let frames = buf.frames() as u64;
                if frames == 0 {
                    continue;
                }
                buf.copy_to_vec_interleaved::<i16>(&mut scratch);
                let remaining_frames = max_frames.saturating_sub(decoded_frames);
                let take_samples = (remaining_frames * u64::from(channels)) as usize;
                let slice = &scratch[..scratch.len().min(take_samples)];
                fp.consume(slice);
                decoded_frames += frames;
            }
            Err(SymError::DecodeError(_)) => continue,
            Err(e) => return Err(FingerprintError::Decode(e.to_string())),
        }
    }

    fp.finish();
    let raw_fp = fp.fingerprint();
    if raw_fp.is_empty() {
        return Err(FingerprintError::EmptyFingerprint);
    }

    let compressed = FingerprintCompressor::from(&config).compress(raw_fp);
    let compressed_b64 = URL_SAFE_NO_PAD.encode(compressed);

    let duration_frames = total_frames_hint.unwrap_or(decoded_frames);
    let duration_secs = (duration_frames / u64::from(sample_rate).max(1)) as u32;

    Ok(AudioFingerprint {
        duration_secs: duration_secs.max(1),
        compressed_b64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::TempDir;

    #[test]
    fn fingerprints_synthesized_wav_in_process() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("tone.wav");

        let sample_rate: u32 = 44_100;
        let secs: u32 = 5;
        let num_frames = sample_rate * secs;
        let data_len = num_frames * 4;
        let riff_len = 36 + data_len;

        let mut f = File::create(&path).unwrap();
        f.write_all(b"RIFF").unwrap();
        f.write_all(&riff_len.to_le_bytes()).unwrap();
        f.write_all(b"WAVE").unwrap();
        f.write_all(b"fmt ").unwrap();
        f.write_all(&16u32.to_le_bytes()).unwrap();
        f.write_all(&1u16.to_le_bytes()).unwrap();
        f.write_all(&2u16.to_le_bytes()).unwrap();
        f.write_all(&sample_rate.to_le_bytes()).unwrap();
        f.write_all(&(sample_rate * 4).to_le_bytes()).unwrap();
        f.write_all(&4u16.to_le_bytes()).unwrap();
        f.write_all(&16u16.to_le_bytes()).unwrap();
        f.write_all(b"data").unwrap();
        f.write_all(&data_len.to_le_bytes()).unwrap();

        let mut pcm = Vec::with_capacity(data_len as usize);
        for i in 0..num_frames {
            let t = f64::from(i) / f64::from(sample_rate);
            // Modulated chord so Chromaprint extracts clear spectral transitions.
            let freq = if i < num_frames / 2 { 440.0 } else { 554.37 };
            let sample = ((t * freq * std::f64::consts::TAU).sin() * 14000.0
                + (t * (freq * 1.5) * std::f64::consts::TAU).sin() * 7000.0)
                as i16;
            pcm.extend_from_slice(&sample.to_le_bytes());
            pcm.extend_from_slice(&sample.to_le_bytes());
        }
        f.write_all(&pcm).unwrap();
        drop(f);

        let fp = fingerprint_file(&path).unwrap();
        assert_eq!(fp.duration_secs, 5);
        assert!(fp.compressed_b64.len() > 16);
    }
}
