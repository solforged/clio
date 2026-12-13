//! Local audio intelligence and cover art extraction for Clio.
//!
//! * [`Analyzer`]: streaming bounded-memory EBU R128 integrated loudness, FIR-drained
//!   true peak, TT DR dynamic range, and 240-bin 3-band [`BodySummary`].
//! * [`decode`]: panic-safe Symphonia file decoding into [`TrackAnalysis`].
//! * [`dr`]: TT DR meter dynamic range calculation.
//! * [`body`]: compact 240-bin 3-band summary with `MBDY\x01` binary codec.
//! * [`art`]: content-addressed cover cache and OKLab/OKLCH clamped cover light extraction.
//! * [`Embedder`] and IEEE 754 binary16 vector helpers for local sonic similarity.

pub mod analyzer;
pub mod art;
pub mod body;
pub mod decode;
pub mod dr;

use thiserror::Error;

pub use analyzer::{Analysis, Analyzer, MAX_CHANNELS, MAX_SAMPLE_RATE, MIN_SAMPLE_RATE};
pub use art::{
    ArtError, COVER_SIZES, CachedCover, CoverLight, cache_cover_bytes, cache_cover_file,
    cover_file, extract_light, extract_light_from_bytes, find_folder_cover,
};
pub use body::{BODY_BINS, BodySummary};
pub use decode::{TrackAnalysis, analyze_file, analyze_media_source};
pub use dr::dynamic_range;

/// Errors returned by audio analysis, decoding, body serialization, or embedding codecs.
#[derive(Debug, Error)]
pub enum AnalysisError {
    #[error("invalid channel count: {0} (supported range: 1..={MAX_CHANNELS})")]
    InvalidChannels(usize),
    #[error(
        "invalid sample rate: {0} Hz (supported range: {MIN_SAMPLE_RATE}..={MAX_SAMPLE_RATE} Hz)"
    )]
    InvalidSampleRate(u32),
    #[error(
        "incomplete interleaved audio frame: {samples} samples is not divisible by {channels} channels"
    )]
    IncompleteFrame { samples: usize, channels: usize },
    #[error("EBU R128 processing error: {0}")]
    R128(String),
    #[error("invalid body summary: {0}")]
    InvalidBody(String),
    #[error(
        "audio stream format changed mid-file: expected {expected_channels}ch @ {expected_sample_rate} Hz, got {actual_channels}ch @ {actual_sample_rate} Hz"
    )]
    FormatChanged {
        expected_channels: usize,
        actual_channels: usize,
        expected_sample_rate: u32,
        actual_sample_rate: u32,
    },
    #[error("audio stream reset mid-file: {reason}")]
    StreamChanged { reason: String },
    #[error("unsupported audio stream: {0}")]
    Unsupported(String),
    #[error("audio decode error: {0}")]
    Decode(String),
    #[error("audio stream contains no decodable frames")]
    EmptyStream,
    #[error("invalid float16 embedding data: {0}")]
    InvalidEmbedding(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

/// Implemented by whichever local audio embedding backend is chosen (for example,
/// a MERT/CLAP GPU sidecar writing `embeddings.f16`).
pub trait Embedder: Send + Sync {
    fn dims(&self) -> usize;
    fn sample_rate(&self) -> u32;
    /// Produces one embedding vector for a mono PCM clip at [`Self::sample_rate`].
    fn embed(&self, mono: &[f32]) -> Result<Vec<f32>, AnalysisError>;

    /// Produces an IEEE 754 binary16-encoded embedding vector (`u16` bit patterns).
    fn embed_f16(&self, mono: &[f32]) -> Result<Vec<u16>, AnalysisError> {
        let vector = self.embed(mono)?;
        if vector.len() != self.dims() {
            return Err(AnalysisError::InvalidEmbedding(format!(
                "expected {} dimensions, got {}",
                self.dims(),
                vector.len()
            )));
        }
        Ok(encode_f16_vec(&vector))
    }
}

/// Converts an `f32` to IEEE 754 binary16 bits using round-to-nearest-even.
pub fn f32_to_f16_bits(value: f32) -> u16 {
    let bits = value.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xff) as i32;
    let frac = bits & 0x007f_ffff;

    if exp == 0xff {
        if frac == 0 {
            return sign | 0x7c00;
        }
        let payload = ((frac >> 13) as u16).max(1);
        return sign | 0x7e00 | payload;
    }

    let unbiased = exp - 127;
    if unbiased > 15 {
        return sign | 0x7c00;
    }
    if unbiased < -25 {
        return sign;
    }
    if unbiased < -14 {
        let sig = frac | 0x0080_0000;
        let shift = (-14 - unbiased) + 13;
        let half = 1u32 << (shift - 1);
        let mask = (1u32 << shift) - 1;
        let rem = sig & mask;
        let mut mant = sig >> shift;
        if rem > half || (rem == half && (mant & 1) != 0) {
            mant += 1;
        }
        return sign | (mant as u16);
    }

    let h_exp = ((unbiased + 15) as u32) << 10;
    let rem = frac & 0x1fff;
    let mut mant = frac >> 13;
    if rem > 0x1000 || (rem == 0x1000 && (mant & 1) != 0) {
        mant += 1;
    }
    sign | ((h_exp + mant) as u16)
}

/// Widens an IEEE 754 binary16 bit pattern to an exact `f32`.
pub fn f16_bits_to_f32(bits: u16) -> f32 {
    let sign = u32::from(bits & 0x8000) << 16;
    let exp = u32::from((bits >> 10) & 0x1f);
    let frac = u32::from(bits & 0x03ff);

    let f32_bits = if exp == 0 {
        if frac == 0 {
            sign
        } else {
            let lz = frac.leading_zeros() - 22;
            let norm_frac = (frac << (lz + 1)) & 0x03ff;
            let f32_exp = (127 - 15 - lz) << 23;
            sign | f32_exp | (norm_frac << 13)
        }
    } else if exp == 31 {
        if frac == 0 {
            sign | 0x7f80_0000
        } else {
            sign | 0x7fc0_0000 | (frac << 13)
        }
    } else {
        let f32_exp = (exp + (127 - 15)) << 23;
        sign | f32_exp | (frac << 13)
    };
    f32::from_bits(f32_bits)
}

/// Encodes a slice of `f32` embedding components into IEEE 754 binary16 lanes.
pub fn encode_f16_vec(values: &[f32]) -> Vec<u16> {
    values.iter().copied().map(f32_to_f16_bits).collect()
}

/// Decodes IEEE 754 binary16 lanes back into `f32` embedding components.
pub fn decode_f16_vec(bits: &[u16]) -> Vec<f32> {
    bits.iter().copied().map(f16_bits_to_f32).collect()
}

/// Packs an `f32` vector into contiguous little-endian IEEE 754 binary16 bytes.
pub fn pack_f16_le(values: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(values.len() * 2);
    for &value in values {
        out.extend_from_slice(&f32_to_f16_bits(value).to_le_bytes());
    }
    out
}

/// Unpacks contiguous little-endian IEEE 754 binary16 bytes into `f32` values.
pub fn unpack_f16_le(bytes: &[u8]) -> Result<Vec<f32>, AnalysisError> {
    let (chunks, rem) = bytes.as_chunks::<2>();
    if !rem.is_empty() {
        return Err(AnalysisError::InvalidEmbedding(format!(
            "odd byte length: {}",
            bytes.len()
        )));
    }
    Ok(chunks
        .iter()
        .map(|&chunk| f16_bits_to_f32(u16::from_le_bytes(chunk)))
        .collect())
}

/// Computes cosine similarity directly over two little-endian IEEE 754 binary16 vectors.
pub fn cosine_similarity_f16(a_le: &[u8], b_le: &[u8]) -> Result<f32, AnalysisError> {
    let (a_chunks, a_rem) = a_le.as_chunks::<2>();
    let (b_chunks, b_rem) = b_le.as_chunks::<2>();
    if !a_rem.is_empty() || !b_rem.is_empty() {
        return Err(AnalysisError::InvalidEmbedding(
            "float16 byte slice length must be even".into(),
        ));
    }
    if a_chunks.len() != b_chunks.len() {
        return Err(AnalysisError::InvalidEmbedding(format!(
            "dimension mismatch: {} vs {}",
            a_chunks.len(),
            b_chunks.len()
        )));
    }
    let (mut dot, mut norm_a, mut norm_b) = (0.0f64, 0.0f64, 0.0f64);
    for (&ca, &cb) in a_chunks.iter().zip(b_chunks.iter()) {
        let va = f64::from(f16_bits_to_f32(u16::from_le_bytes(ca)));
        let vb = f64::from(f16_bits_to_f32(u16::from_le_bytes(cb)));
        if !va.is_finite() || !vb.is_finite() {
            return Err(AnalysisError::InvalidEmbedding(
                "non-finite value in float16 embedding".into(),
            ));
        }
        dot += va * vb;
        norm_a += va * va;
        norm_b += vb * vb;
    }
    let denom = (norm_a * norm_b).sqrt();
    if denom == 0.0 {
        Ok(0.0)
    } else {
        Ok((dot / denom).clamp(-1.0, 1.0) as f32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn f16_bit_conversion_roundtrips_every_non_nan_value() {
        for bits in 0..=u16::MAX {
            let exp = (bits >> 10) & 0x1f;
            let frac = bits & 0x03ff;
            let f = f16_bits_to_f32(bits);
            if exp == 31 && frac != 0 {
                assert!(f.is_nan(), "expected NaN for {bits:#06x}");
                let back = f32_to_f16_bits(f);
                assert_eq!((back >> 10) & 0x1f, 31);
                assert_ne!(back & 0x03ff, 0);
            } else {
                assert_eq!(f32_to_f16_bits(f), bits, "mismatch for {bits:#06x} ({f})");
            }
        }
    }

    #[test]
    fn f16_pack_unpack_and_cosine_similarity() {
        let a = [1.0f32, 0.5, -0.25, 0.0];
        let b = [1.0f32, 0.5, -0.25, 0.0];
        let c = [-1.0f32, -0.5, 0.25, 0.0];
        let pa = pack_f16_le(&a);
        let pb = pack_f16_le(&b);
        let pc = pack_f16_le(&c);
        assert_eq!(unpack_f16_le(&pa).unwrap(), a);
        assert!((cosine_similarity_f16(&pa, &pb).unwrap() - 1.0).abs() < 1e-6);
        assert!((cosine_similarity_f16(&pa, &pc).unwrap() + 1.0).abs() < 1e-6);
        assert!(unpack_f16_le(&[0, 1, 2]).is_err());
        assert!(cosine_similarity_f16(&pa, &pa[..4]).is_err());
    }

    #[test]
    fn embedder_default_embed_f16_validates_dimensions() {
        struct StubEmbedder {
            dims: usize,
            actual: usize,
        }
        impl Embedder for StubEmbedder {
            fn dims(&self) -> usize {
                self.dims
            }
            fn sample_rate(&self) -> u32 {
                24_000
            }
            fn embed(&self, _mono: &[f32]) -> Result<Vec<f32>, AnalysisError> {
                Ok(vec![0.25; self.actual])
            }
        }

        let ok = StubEmbedder { dims: 4, actual: 4 };
        let encoded = ok.embed_f16(&[0.0; 16]).unwrap();
        assert_eq!(decode_f16_vec(&encoded), vec![0.25; 4]);

        let bad = StubEmbedder { dims: 4, actual: 3 };
        assert!(matches!(
            bad.embed_f16(&[0.0; 16]),
            Err(AnalysisError::InvalidEmbedding(_))
        ));
    }
}
