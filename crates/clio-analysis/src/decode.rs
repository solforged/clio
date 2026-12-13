//! Panic-safe Symphonia audio decoding wired directly into [`Analyzer`].
//!
//! Unlike naive wrappers that trust `codec_params.channels` from container headers
//! before decoding, [`analyze_file`] initializes [`Analyzer`] lazily from the
//! actual decoded [`GenericAudioBufferRef`] channel count and sample rate, and
//! fails with an explicit error if the format changes mid-stream.

use std::fs::File;
use std::path::Path;

use clio_model::AudioFormat;
use serde::{Deserialize, Serialize};
use symphonia::core::audio::GenericAudioBufferRef;
use symphonia::core::codecs::CodecParameters;
use symphonia::core::codecs::audio::{AudioCodecId, AudioDecoderOptions, well_known as codecs};
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;

use crate::AnalysisError;
use crate::analyzer::{Analysis, Analyzer};
use crate::body::BodySummary;

/// Complete acoustic analysis plus verified decoded stream metadata for one file.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TrackAnalysis {
    pub loudness_lufs: Option<f64>,
    /// True peak in dBTP, across every channel.
    pub peak_db: Option<f64>,
    pub dr: Option<u8>,
    pub body: BodySummary,
    pub sample_rate: u32,
    pub channels: u16,
    pub format: AudioFormat,
    pub decoded_frames: u64,
}

impl TrackAnalysis {
    /// Extracts the core acoustic metrics without stream container metadata.
    pub fn into_analysis(self) -> Analysis {
        Analysis {
            loudness_lufs: self.loudness_lufs,
            peak_db: self.peak_db,
            dr: self.dr,
            body: self.body,
        }
    }
}

impl From<TrackAnalysis> for Analysis {
    fn from(value: TrackAnalysis) -> Self {
        value.into_analysis()
    }
}

/// Decodes an audio file from disk with Symphonia and runs streaming analysis.
pub fn analyze_file(path: &Path) -> Result<TrackAnalysis, AnalysisError> {
    let file = File::open(path)?;
    let ext_hint = path.extension().and_then(|e| e.to_str());
    analyze_media_source(Box::new(file), ext_hint)
}

/// Decodes an audio stream from any Symphonia [`MediaSource`] and runs streaming analysis.
pub fn analyze_media_source(
    source: Box<dyn MediaSource>,
    ext_hint: Option<&str>,
) -> Result<TrackAnalysis, AnalysisError> {
    let mss = MediaSourceStream::new(source, Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = ext_hint {
        hint.with_extension(ext);
    }

    let mut format = symphonia::default::get_probe()
        .probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(map_sym_err)?;

    let track = format
        .first_track_known_codec(TrackType::Audio)
        .ok_or_else(|| AnalysisError::Unsupported("no supported audio track".into()))?;
    let Some(CodecParameters::Audio(params)) = &track.codec_params else {
        return Err(AnalysisError::Unsupported(
            "missing audio codec parameters".into(),
        ));
    };

    let track_id = track.id;
    let audio_format = audio_format_of(params.codec, ext_hint);
    let header_rate = params.sample_rate;
    let header_channels = params.channels.as_ref().map(|c| c.count());

    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(params, &AudioDecoderOptions::default())
        .map_err(map_sym_err)?;

    let mut state = StreamState::default();
    let mut last_decode_error: Option<String> = None;

    loop {
        let packet = match format.next_packet() {
            Ok(Some(packet)) => packet,
            Ok(None) => break,
            Err(SymError::ResetRequired) => {
                return Err(AnalysisError::StreamChanged {
                    reason: "container stream reset mid-file".into(),
                });
            }
            Err(e) => return Err(map_sym_err(e)),
        };

        if packet.track_id != track_id {
            continue;
        }

        let buf = match decoder.decode(&packet) {
            Ok(buf) => buf,
            // Skip isolated damaged packets in lossy streams instead of panicking.
            Err(SymError::DecodeError(msg)) => {
                last_decode_error = Some(msg.to_string());
                continue;
            }
            Err(SymError::ResetRequired) => {
                return Err(AnalysisError::StreamChanged {
                    reason: "decoder reset required mid-file".into(),
                });
            }
            Err(e) => return Err(map_sym_err(e)),
        };

        state.push_buffer(buf)?;
    }

    state.finish(
        audio_format,
        header_channels,
        header_rate,
        last_decode_error,
    )
}

#[derive(Default)]
struct StreamState {
    analyzer: Option<Analyzer>,
    scratch: Vec<f32>,
    decoded_frames: u64,
}

impl StreamState {
    fn push_buffer(&mut self, buf: GenericAudioBufferRef<'_>) -> Result<(), AnalysisError> {
        let frames = buf.frames();
        if frames == 0 {
            return Ok(());
        }

        let actual_channels = buf.spec().channels().count();
        let actual_planes = buf.num_planes();
        if actual_channels != actual_planes {
            return Err(AnalysisError::Decode(format!(
                "decoded buffer channel mismatch: spec reports {actual_channels}, planes={actual_planes}"
            )));
        }
        let actual_rate = buf.spec().rate();

        let active = match &mut self.analyzer {
            Some(active) => {
                if active.channels() != actual_channels || active.sample_rate() != actual_rate {
                    return Err(AnalysisError::FormatChanged {
                        expected_channels: active.channels(),
                        actual_channels,
                        expected_sample_rate: active.sample_rate(),
                        actual_sample_rate: actual_rate,
                    });
                }
                active
            }
            None => {
                let created = Analyzer::new(actual_channels, actual_rate)?;
                self.analyzer.insert(created)
            }
        };

        buf.copy_to_vec_interleaved::<f32>(&mut self.scratch);
        active.push(&self.scratch)?;
        self.decoded_frames = self.decoded_frames.saturating_add(frames as u64);
        Ok(())
    }

    fn finish(
        self,
        format: AudioFormat,
        header_channels: Option<usize>,
        header_rate: Option<u32>,
        last_decode_error: Option<String>,
    ) -> Result<TrackAnalysis, AnalysisError> {
        let analyzer = match self.analyzer {
            Some(analyzer) => analyzer,
            None => {
                if let Some(err) = last_decode_error {
                    return Err(AnalysisError::Decode(err));
                }
                match (header_channels, header_rate) {
                    (Some(channels), Some(rate)) => Analyzer::new(channels, rate)?,
                    _ => return Err(AnalysisError::EmptyStream),
                }
            }
        };

        let sample_rate = analyzer.sample_rate();
        let channels = u16::try_from(analyzer.channels())
            .map_err(|_| AnalysisError::InvalidChannels(analyzer.channels()))?;
        let analysis = analyzer.finish();
        Ok(TrackAnalysis {
            loudness_lufs: analysis.loudness_lufs,
            peak_db: analysis.peak_db,
            dr: analysis.dr,
            body: analysis.body,
            sample_rate,
            channels,
            format,
            decoded_frames: self.decoded_frames,
        })
    }
}

fn audio_format_of(id: AudioCodecId, ext_hint: Option<&str>) -> AudioFormat {
    match id {
        codecs::CODEC_ID_FLAC => AudioFormat::Flac,
        codecs::CODEC_ID_ALAC => AudioFormat::Alac,
        codecs::CODEC_ID_WAVPACK => AudioFormat::WavPack,
        codecs::CODEC_ID_MONKEYS_AUDIO => AudioFormat::Ape,
        codecs::CODEC_ID_OPUS => AudioFormat::Opus,
        codecs::CODEC_ID_AAC => AudioFormat::Aac,
        codecs::CODEC_ID_VORBIS => AudioFormat::Vorbis,
        codecs::CODEC_ID_MP1 | codecs::CODEC_ID_MP2 | codecs::CODEC_ID_MP3 => AudioFormat::Mp3,
        id if id >= codecs::CODEC_ID_PCM_S32LE && id < codecs::CODEC_ID_VORBIS => {
            if ext_hint
                .is_some_and(|e| e.eq_ignore_ascii_case("aiff") || e.eq_ignore_ascii_case("aif"))
            {
                AudioFormat::Aiff
            } else {
                AudioFormat::Wav
            }
        }
        other => AudioFormat::Other(other.to_string()),
    }
}

fn map_sym_err(error: SymError) -> AnalysisError {
    match error {
        SymError::IoError(e) => AnalysisError::Io(e),
        SymError::Unsupported(s) => AnalysisError::Unsupported(s.to_string()),
        other => AnalysisError::Decode(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BODY_BINS;
    use std::io::Write;
    use symphonia::core::audio::{AudioBuffer, AudioMut, AudioSpec, Channels};
    use tempfile::TempDir;

    fn sine_i16(
        channels: usize,
        sample_rate: u32,
        seconds: usize,
        hz: f64,
        amplitude: f64,
    ) -> Vec<i16> {
        let frames = sample_rate as usize * seconds;
        let mut out = Vec::with_capacity(frames * channels);
        for frame in 0..frames {
            let value = amplitude
                * (std::f64::consts::TAU * hz * frame as f64 / f64::from(sample_rate)).sin();
            let sample = (value * 32_768.0).round().clamp(-32_768.0, 32_767.0) as i16;
            for _ in 0..channels {
                out.push(sample);
            }
        }
        out
    }

    fn write_wav_pcm16(path: &Path, channels: u16, sample_rate: u32, interleaved: &[i16]) {
        let block_align = channels * 2;
        let byte_rate = sample_rate * u32::from(block_align);
        let data_len = (interleaved.len() * 2) as u32;
        let riff_len = 36 + data_len;

        let mut f = File::create(path).unwrap();
        f.write_all(b"RIFF").unwrap();
        f.write_all(&riff_len.to_le_bytes()).unwrap();
        f.write_all(b"WAVE").unwrap();
        f.write_all(b"fmt ").unwrap();
        f.write_all(&16u32.to_le_bytes()).unwrap();
        f.write_all(&1u16.to_le_bytes()).unwrap(); // PCM
        f.write_all(&channels.to_le_bytes()).unwrap();
        f.write_all(&sample_rate.to_le_bytes()).unwrap();
        f.write_all(&byte_rate.to_le_bytes()).unwrap();
        f.write_all(&block_align.to_le_bytes()).unwrap();
        f.write_all(&16u16.to_le_bytes()).unwrap();
        f.write_all(b"data").unwrap();
        f.write_all(&data_len.to_le_bytes()).unwrap();
        for &sample in interleaved {
            f.write_all(&sample.to_le_bytes()).unwrap();
        }
    }

    fn flac_crc8(data: &[u8]) -> u8 {
        let mut crc = 0u8;
        for &byte in data {
            crc ^= byte;
            for _ in 0..8 {
                crc = if (crc & 0x80) != 0 {
                    (crc << 1) ^ 0x07
                } else {
                    crc << 1
                };
            }
        }
        crc
    }

    fn flac_crc16(data: &[u8]) -> u16 {
        let mut crc = 0u16;
        for &byte in data {
            crc ^= u16::from(byte) << 8;
            for _ in 0..8 {
                crc = if (crc & 0x8000) != 0 {
                    (crc << 1) ^ 0x8005
                } else {
                    crc << 1
                };
            }
        }
        crc
    }

    fn push_flac_utf8_number(out: &mut Vec<u8>, value: u32) {
        if value < 0x80 {
            out.push(value as u8);
        } else if value < 0x800 {
            out.push(0xc0 | ((value >> 6) as u8));
            out.push(0x80 | ((value & 0x3f) as u8));
        } else {
            out.push(0xe0 | ((value >> 12) as u8));
            out.push(0x80 | (((value >> 6) & 0x3f) as u8));
            out.push(0x80 | ((value & 0x3f) as u8));
        }
    }

    /// Writes a standards-compliant RFC 9639 FLAC using verbatim 16-bit subframes,
    /// optionally corrupting specific frame indices with an invalid subframe padding bit.
    fn write_flac_verbatim_pcm16_with_corrupt_frames(
        path: &Path,
        channels: u16,
        sample_rate: u32,
        interleaved: &[i16],
        corrupt_frames: &[usize],
    ) {
        assert!(channels == 1 || channels == 2);
        let sr_code: u8 = match sample_rate {
            44_100 => 0x09,
            48_000 => 0x0a,
            _ => panic!("test helper supports 44100 or 48000 Hz"),
        };
        let ch = usize::from(channels);
        let total_frames = interleaved.len() / ch;
        let block_size: usize = 4096;

        let mut out = Vec::new();
        out.extend_from_slice(b"fLaC");
        // STREAMINFO (last metadata block = 0x80, length = 34)
        out.extend_from_slice(&[0x80, 0x00, 0x00, 0x22]);
        let min_block = total_frames.min(block_size).max(16) as u16;
        let max_block = block_size as u16;
        out.extend_from_slice(&min_block.to_be_bytes());
        out.extend_from_slice(&max_block.to_be_bytes());
        out.extend_from_slice(&[0; 6]); // min/max frame size unknown
        let packed: u64 = (u64::from(sample_rate) << 44)
            | (u64::from(channels - 1) << 41)
            | (15u64 << 36)
            | (total_frames as u64);
        out.extend_from_slice(&packed.to_be_bytes());
        out.extend_from_slice(&[0; 16]); // unset MD5

        for (frame_idx, chunk) in interleaved.chunks(block_size * ch).enumerate() {
            let n = chunk.len() / ch;
            let frame_start = out.len();
            out.push(0xff);
            out.push(0xf8); // fixed blocksize
            let bs_code: u8 = if n == 4096 { 0x0c } else { 0x07 };
            out.push((bs_code << 4) | sr_code);
            let ch_assign: u8 = if channels == 1 { 0x00 } else { 0x01 };
            out.push((ch_assign << 4) | (0x04 << 1)); // 16-bit
            push_flac_utf8_number(&mut out, frame_idx as u32);
            if bs_code == 0x07 {
                out.extend_from_slice(&((n - 1) as u16).to_be_bytes());
            }
            let crc8 = flac_crc8(&out[frame_start..]);
            out.push(crc8);

            // One verbatim 16-bit subframe per channel (stays byte-aligned).
            // Setting bit 7 (0x82) violates RFC 9639 subframe padding while
            // preserving frame framing CRCs, triggering SymError::DecodeError.
            let subframe_header = if corrupt_frames.contains(&frame_idx) {
                0x82
            } else {
                0x02
            };
            for c in 0..ch {
                out.push(subframe_header);
                for frame in chunk.chunks_exact(ch) {
                    out.extend_from_slice(&frame[c].to_be_bytes());
                }
            }

            let crc16 = flac_crc16(&out[frame_start..]);
            out.extend_from_slice(&crc16.to_be_bytes());
        }

        std::fs::write(path, out).unwrap();
    }

    fn write_flac_verbatim_pcm16(
        path: &Path,
        channels: u16,
        sample_rate: u32,
        interleaved: &[i16],
    ) {
        write_flac_verbatim_pcm16_with_corrupt_frames(
            path,
            channels,
            sample_rate,
            interleaved,
            &[],
        );
    }

    #[test]
    fn analyzes_synthesized_wav_file_accurately() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("tone.wav");
        let pcm = sine_i16(2, 48_000, 3, 1000.0, 0.1);
        write_wav_pcm16(&path, 2, 48_000, &pcm);

        let result = analyze_file(&path).unwrap();
        assert_eq!(result.format, AudioFormat::Wav);
        assert_eq!(result.channels, 2);
        assert_eq!(result.sample_rate, 48_000);
        assert_eq!(result.decoded_frames, 48_000 * 3);
        assert!((result.loudness_lufs.unwrap() + 20.0).abs() < 0.15);
        assert!((result.peak_db.unwrap() + 20.0).abs() < 0.1);
        assert_eq!(result.dr, Some(0));
        assert_eq!(result.body.length_ms, 3000);
        assert_eq!(result.body.loudness.len(), BODY_BINS);
    }

    #[test]
    fn analyzes_synthesized_flac_file_matching_pcm_analyzer() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("tone.flac");
        let pcm = sine_i16(1, 44_100, 3, 1000.0, 0.1);
        write_flac_verbatim_pcm16(&path, 1, 44_100, &pcm);

        let decoded = analyze_file(&path).unwrap();
        assert_eq!(decoded.format, AudioFormat::Flac);
        assert_eq!(decoded.channels, 1);
        assert_eq!(decoded.sample_rate, 44_100);
        assert_eq!(decoded.decoded_frames, 44_100 * 3);
        assert!((decoded.loudness_lufs.unwrap() + 23.0).abs() < 0.15);
        assert!((decoded.peak_db.unwrap() + 20.0).abs() < 0.1);
        assert_eq!(decoded.dr, Some(0));

        // Direct PCM analysis of the exact same samples agrees tightly.
        let mut direct = Analyzer::new(1, 44_100).unwrap();
        let f32_samples: Vec<f32> = pcm.iter().map(|&s| f32::from(s) / 32_768.0).collect();
        direct.push(&f32_samples).unwrap();
        let direct = direct.finish();
        assert!((decoded.loudness_lufs.unwrap() - direct.loudness_lufs.unwrap()).abs() < 1e-4);
        assert!((decoded.peak_db.unwrap() - direct.peak_db.unwrap()).abs() < 1e-4);
        assert_eq!(decoded.body, direct.body);
    }

    #[test]
    fn analyzes_empty_valid_wav_without_panicking() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("empty.wav");
        write_wav_pcm16(&path, 1, 44_100, &[]);

        let result = analyze_file(&path).unwrap();
        assert_eq!(result.decoded_frames, 0);
        assert_eq!(result.channels, 1);
        assert_eq!(result.sample_rate, 44_100);
        assert_eq!(result.loudness_lufs, None);
        assert_eq!(result.peak_db, None);
        assert_eq!(result.dr, None);
        assert_eq!(result.body.loudness, vec![0; BODY_BINS]);
    }

    #[test]
    fn rejects_corrupt_or_missing_files_cleanly() {
        let dir = TempDir::new().unwrap();
        assert!(matches!(
            analyze_file(&dir.path().join("missing.wav")),
            Err(AnalysisError::Io(_))
        ));

        let corrupt = dir.path().join("broken.flac");
        std::fs::write(&corrupt, b"not a valid audio stream").unwrap();
        assert!(analyze_file(&corrupt).is_err());
    }

    #[test]
    fn skips_damaged_mid_stream_flac_frame_and_fails_when_all_frames_damaged() {
        let dir = TempDir::new().unwrap();

        // Mid-stream corrupted subframe (frame index 10 of 33) is skipped cleanly.
        let partial = dir.path().join("mid-corrupt.flac");
        let pcm = sine_i16(1, 44_100, 3, 1000.0, 0.1);
        write_flac_verbatim_pcm16_with_corrupt_frames(&partial, 1, 44_100, &pcm, &[10]);
        let res = analyze_file(&partial).unwrap();
        assert_eq!(res.format, AudioFormat::Flac);
        assert_eq!(res.decoded_frames, (44_100 * 3 - 4096) as u64);
        assert!((res.loudness_lufs.unwrap() + 23.0).abs() < 0.25);
        assert!((res.peak_db.unwrap() + 20.0).abs() < 0.15);

        // When every frame in a valid container fails decoding, surface Decode error
        // instead of silently returning empty silence.
        let all_bad = dir.path().join("all-corrupt.flac");
        let one_block = sine_i16(1, 44_100, 1, 1000.0, 0.1);
        write_flac_verbatim_pcm16_with_corrupt_frames(
            &all_bad,
            1,
            44_100,
            &one_block[..4096],
            &[0],
        );
        assert!(matches!(
            analyze_file(&all_bad),
            Err(AnalysisError::Decode(_))
        ));
    }

    #[test]
    fn mid_stream_channel_or_rate_change_returns_explicit_error() {
        let mut state = StreamState::default();

        let mono_spec = AudioSpec::new(48_000, Channels::Discrete(1));
        let mut mono = AudioBuffer::<f32>::new(mono_spec, 16);
        mono.render_silence(Some(16));
        state
            .push_buffer(GenericAudioBufferRef::F32(&mono))
            .unwrap();

        let stereo_spec = AudioSpec::new(48_000, Channels::Discrete(2));
        let mut stereo = AudioBuffer::<f32>::new(stereo_spec, 16);
        stereo.render_silence(Some(16));
        assert!(matches!(
            state.push_buffer(GenericAudioBufferRef::F32(&stereo)),
            Err(AnalysisError::FormatChanged {
                expected_channels: 1,
                actual_channels: 2,
                expected_sample_rate: 48_000,
                actual_sample_rate: 48_000,
            })
        ));

        let rate_spec = AudioSpec::new(44_100, Channels::Discrete(1));
        let mut rate_buf = AudioBuffer::<f32>::new(rate_spec, 16);
        rate_buf.render_silence(Some(16));
        assert!(matches!(
            state.push_buffer(GenericAudioBufferRef::F32(&rate_buf)),
            Err(AnalysisError::FormatChanged {
                expected_channels: 1,
                actual_channels: 1,
                expected_sample_rate: 48_000,
                actual_sample_rate: 44_100,
            })
        ));
    }

    #[test]
    fn first_packet_channel_count_overrides_wrong_header_assumption() {
        let mut state = StreamState::default();
        let mono_spec = AudioSpec::new(44_100, Channels::Discrete(1));
        let mut mono = AudioBuffer::<f32>::new(mono_spec, 3); // odd sample count!
        mono.resize_with_silence(3);
        mono.copy_from_slice_interleaved(&[0.25f32, -0.25, 0.25]);
        state
            .push_buffer(GenericAudioBufferRef::F32(&mono))
            .unwrap();

        // Even if container headers claimed 2 channels, the decoded buffer's
        // true channel count (1) was used and never triggered an odd-frame panic.
        let result = state
            .finish(AudioFormat::Mp3, Some(2), Some(44_100), None)
            .unwrap();
        assert_eq!(result.channels, 1);
        assert_eq!(result.sample_rate, 44_100);
        assert_eq!(result.decoded_frames, 3);
    }
}
