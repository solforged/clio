//! Streaming bounded-memory EBU R128 loudness, FIR-drained true peak,
//! TT DR dynamic range, and 240-bin body summary.

use ebur128::{EbuR128, Mode};
use serde::{Deserialize, Serialize};

use crate::AnalysisError;
use crate::body::{BODY_BINS, BodyAccumulator, BodySummary};
use crate::dr::DrAccumulator;

/// Minimum supported sample rate for EBU R128 analysis (Hz).
///
/// `ebur128` 0.1.x accepts 16–17 Hz in `EbuR128::new` but allocates a 6-frame
/// ring buffer while requiring 8 frames per 400 ms gating block, which panics
/// on push/drain. Every rate in `18..=2_822_400` satisfies `audio_data_frames >= needed_frames`.
pub const MIN_SAMPLE_RATE: u32 = 18;
/// Maximum supported sample rate for EBU R128 analysis (Hz).
pub const MAX_SAMPLE_RATE: u32 = 2_822_400;
/// Maximum supported channel count for EBU R128 analysis.
pub const MAX_CHANNELS: usize = 64;

/// One complete track's acoustic analysis. Silence and ungated short clips have
/// no integrated loudness; silence also has no finite peak or DR.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Analysis {
    pub loudness_lufs: Option<f64>,
    /// True peak in dBTP, across every channel.
    pub peak_db: Option<f64>,
    pub dr: Option<u8>,
    pub body: BodySummary,
}

/// Incremental analysis without retaining source PCM. R128 uses a bounded
/// histogram; DR retains only three-second RMS/peak statistics, and the body
/// adaptively merges energy bins to keep its storage bounded.
pub struct Analyzer {
    channels: usize,
    sample_rate: u32,
    r128: EbuR128,
    dr: DrAccumulator,
    body: BodyAccumulator,
}

impl Analyzer {
    /// Creates an analyzer for a fixed interleaved PCM format.
    ///
    /// Returns [`AnalysisError::InvalidChannels`] or [`AnalysisError::InvalidSampleRate`]
    /// if the channel count or sample rate is unsupported.
    pub fn new(channels: usize, sample_rate: u32) -> Result<Self, AnalysisError> {
        if channels == 0 || channels > MAX_CHANNELS {
            return Err(AnalysisError::InvalidChannels(channels));
        }
        if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&sample_rate) {
            return Err(AnalysisError::InvalidSampleRate(sample_rate));
        }
        let r128_channels =
            u32::try_from(channels).map_err(|_| AnalysisError::InvalidChannels(channels))?;
        let r128 = EbuR128::new(
            r128_channels,
            sample_rate,
            Mode::I | Mode::TRUE_PEAK | Mode::HISTOGRAM,
        )
        .map_err(|e| AnalysisError::R128(e.to_string()))?;
        Ok(Self {
            channels,
            sample_rate,
            r128,
            dr: DrAccumulator::new(channels, sample_rate),
            body: BodyAccumulator::new(channels, sample_rate),
        })
    }

    /// Configured number of interleaved channels.
    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Configured sample rate in Hz.
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Adds complete interleaved frames. Calls need not align to any analysis
    /// block boundary. No samples are copied or kept between calls.
    ///
    /// Returns [`AnalysisError::IncompleteFrame`] if `samples.len()` is not
    /// divisible by the configured channel count.
    pub fn push(&mut self, samples: &[f32]) -> Result<(), AnalysisError> {
        if !samples.len().is_multiple_of(self.channels) {
            return Err(AnalysisError::IncompleteFrame {
                samples: samples.len(),
                channels: self.channels,
            });
        }
        if samples.is_empty() {
            return Ok(());
        }
        let sanitized: Vec<f32>;
        let input = if samples.iter().all(|s| s.is_finite()) {
            samples
        } else {
            sanitized = samples
                .iter()
                .map(|&s| if s.is_finite() { s } else { 0.0 })
                .collect();
            &sanitized
        };
        self.r128
            .add_frames_f32(input)
            .map_err(|e| AnalysisError::R128(e.to_string()))?;
        for frame in input.chunks_exact(self.channels) {
            self.dr.push_frame(frame);
            self.body.push_frame(frame);
        }
        Ok(())
    }

    /// Finalizes integrated loudness, drains the true-peak FIR tail, and
    /// computes final DR and body summary metrics.
    pub fn finish(mut self) -> Analysis {
        let loudness_lufs = self.r128.loudness_global().ok().filter(|l| l.is_finite());

        if self.r128.rate() < 192_000 {
            // Drain the true-peak interpolator's FIR history. Measure loudness
            // first so this padding never contributes to R128 or duration.
            let zeros = vec![0.0; self.channels * 24];
            let _ = self.r128.add_frames_f32(&zeros);
        }
        let peak = (0..self.r128.channels())
            .filter_map(|channel| self.r128.true_peak(channel).ok())
            .fold(0.0, f64::max);
        let peak_db = (peak > 0.0)
            .then(|| 20.0 * peak.log10())
            .filter(|db| db.is_finite());
        Analysis {
            loudness_lufs,
            peak_db,
            dr: self.dr.finish(),
            body: self.body.finish(BODY_BINS),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(
        channels: usize,
        sample_rate: u32,
        seconds: usize,
        hz: f64,
        amplitude: f64,
    ) -> Vec<f32> {
        (0..sample_rate as usize * seconds)
            .flat_map(|frame| {
                let sample = (amplitude
                    * (std::f64::consts::TAU * hz * frame as f64 / f64::from(sample_rate)).sin())
                    as f32;
                std::iter::repeat_n(sample, channels)
            })
            .collect()
    }

    fn analyze(
        samples: &[f32],
        channels: usize,
        sample_rate: u32,
        chunk_frames: usize,
    ) -> Analysis {
        let mut analyzer = Analyzer::new(channels, sample_rate).unwrap();
        for chunk in samples.chunks(chunk_frames * channels) {
            analyzer.push(chunk).unwrap();
        }
        analyzer.finish()
    }

    #[test]
    fn minus_twenty_dbfs_sine_measures_about_minus_twenty_three_lufs_mono() {
        let samples = sine(1, 48_000, 3, 1000.0, 0.1);
        let analysis = analyze(&samples, 1, 48_000, 997);
        assert!((analysis.loudness_lufs.unwrap() + 23.0).abs() < 0.15);
        assert!((analysis.peak_db.unwrap() + 20.0).abs() < 0.1);
        assert_eq!(analysis.dr, Some(0));
        assert_eq!(analysis.body.length_ms, 3000);
    }

    #[test]
    fn stereo_loudness_sums_channel_energy() {
        let samples = sine(2, 48_000, 3, 1000.0, 0.1);
        let analysis = analyze(&samples, 2, 48_000, 4093);
        assert!((analysis.loudness_lufs.unwrap() + 20.0).abs() < 0.15);
    }

    #[test]
    fn chunk_boundaries_do_not_change_analysis() {
        let samples = sine(2, 44_100, 7, 440.0, 0.3);
        let whole = analyze(&samples, 2, 44_100, samples.len() / 2);
        let streaming = analyze(&samples, 2, 44_100, 137);
        assert_eq!(whole.dr, streaming.dr);
        assert_eq!(whole.body, streaming.body);
        assert!((whole.loudness_lufs.unwrap() - streaming.loudness_lufs.unwrap()).abs() < 1e-9);
        assert!((whole.peak_db.unwrap() - streaming.peak_db.unwrap()).abs() < 1e-6);
    }

    #[test]
    fn true_peak_includes_intersample_peaks_and_the_tail() {
        let rate = 48_000;
        let samples: Vec<_> = (0..rate)
            .map(|frame| {
                (0.8 * (std::f64::consts::FRAC_PI_2 * f64::from(frame)
                    + std::f64::consts::FRAC_PI_4)
                    .sin()) as f32
            })
            .collect();
        let sample_peak = samples.iter().map(|x| x.abs()).fold(0.0, f32::max);
        let peak = analyze(&samples, 1, rate, 127).peak_db.unwrap();
        assert!(peak > 20.0 * f64::from(sample_peak).log10() + 2.0);
        assert!((-3.0..-1.0).contains(&peak));

        // Only the last four source frames contain energy. Their intersample
        // peak emerges after the final push, when the FIR history is drained.
        let mut tail = vec![0.0; 100];
        tail.extend_from_slice(&[0.7, 0.7, -0.7, -0.7]);
        let tail_analysis = analyze(&tail, 1, rate, 13);
        assert!(tail_analysis.peak_db.unwrap() > 20.0 * 0.7f64.log10() + 0.5);
        assert_eq!(tail_analysis.body.length_ms, 104 * 1000 / u64::from(rate));
    }

    #[test]
    fn body_has_240_bins_with_loudness_and_frequency_structure() {
        let rate = 16_000;
        let mut samples = sine(1, rate, 2, 50.0, 0.1);
        samples.extend(sine(1, rate, 2, 6000.0, 0.5));
        let body = analyze(&samples, 1, rate, 419).body;
        for band in [&body.loudness, &body.low, &body.mid, &body.high] {
            assert_eq!(band.len(), BODY_BINS);
        }
        assert_eq!(body.length_ms, 4000);
        assert!(body.loudness[180] > body.loudness[60] + 50);
        assert!(body.low[60] > body.high[60] + 50);
        assert!(body.high[180] > body.low[180] + 50);
    }

    #[test]
    fn silence_and_empty_input_have_no_finite_metrics() {
        for samples in [vec![], vec![0.0; 48_000]] {
            let analysis = analyze(&samples, 1, 48_000, 1024);
            assert_eq!(analysis.loudness_lufs, None);
            assert_eq!(analysis.peak_db, None);
            assert_eq!(analysis.dr, None);
            assert_eq!(analysis.body.loudness, vec![0; BODY_BINS]);
        }
    }

    #[test]
    fn invalid_channel_counts_and_sample_rates_return_errors_without_panicking() {
        assert!(matches!(
            Analyzer::new(0, 48_000),
            Err(AnalysisError::InvalidChannels(0))
        ));
        assert!(matches!(
            Analyzer::new(MAX_CHANNELS + 1, 48_000),
            Err(AnalysisError::InvalidChannels(c)) if c == MAX_CHANNELS + 1
        ));
        assert!(matches!(
            Analyzer::new(2, 0),
            Err(AnalysisError::InvalidSampleRate(0))
        ));
        assert!(matches!(
            Analyzer::new(2, 16),
            Err(AnalysisError::InvalidSampleRate(16))
        ));
        assert!(matches!(
            Analyzer::new(2, 17),
            Err(AnalysisError::InvalidSampleRate(17))
        ));
        assert!(matches!(
            Analyzer::new(2, MIN_SAMPLE_RATE - 1),
            Err(AnalysisError::InvalidSampleRate(r)) if r == MIN_SAMPLE_RATE - 1
        ));
        assert!(matches!(
            Analyzer::new(2, MAX_SAMPLE_RATE + 1),
            Err(AnalysisError::InvalidSampleRate(r)) if r == MAX_SAMPLE_RATE + 1
        ));

        // Minimum accepted sample rate pushes past the initial 400 ms gating
        // block and drains FIR history on finish without panicking.
        let mut min_rate = Analyzer::new(1, MIN_SAMPLE_RATE).unwrap();
        min_rate.push(&[0.25; 32]).unwrap();
        let _ = min_rate.finish();
    }

    #[test]
    fn non_finite_samples_are_sanitized_without_poisoning_metrics() {
        let mut bad = Vec::with_capacity(48_000);
        for i in 0..48_000 {
            bad.push(match i % 3 {
                0 => f32::NAN,
                1 => f32::INFINITY,
                _ => f32::NEG_INFINITY,
            });
        }
        let all_bad = analyze(&bad, 1, 48_000, 1024);
        assert_eq!(all_bad.loudness_lufs, None);
        assert_eq!(all_bad.peak_db, None);
        assert_eq!(all_bad.dr, None);
        assert_eq!(all_bad.body.loudness, vec![0; BODY_BINS]);

        // A leading burst of NaN/Inf must not poison filters for subsequent valid audio.
        let mut mixed = vec![f32::NAN, f32::INFINITY, f32::NEG_INFINITY];
        mixed.resize(48_000, f32::NAN);
        mixed.extend(sine(1, 48_000, 2, 1000.0, 0.25));
        let mixed_analysis = analyze(&mixed, 1, 48_000, 1024);
        assert!(mixed_analysis.loudness_lufs.is_some());
        assert!(mixed_analysis.peak_db.is_some());
        assert_eq!(mixed_analysis.body.loudness[10], 0);
        assert!(mixed_analysis.body.loudness[200] > 150);
    }

    #[test]
    fn incomplete_frames_return_error_without_panicking() {
        let mut analyzer = Analyzer::new(2, 48_000).unwrap();
        assert!(matches!(
            analyzer.push(&[0.0]),
            Err(AnalysisError::IncompleteFrame {
                samples: 1,
                channels: 2
            })
        ));
        assert!(matches!(
            analyzer.push(&[0.0, 0.1, 0.2]),
            Err(AnalysisError::IncompleteFrame {
                samples: 3,
                channels: 2
            })
        ));
        // Valid calls after an error still work cleanly.
        analyzer.push(&[]).unwrap();
        analyzer.push(&[0.0, 0.0]).unwrap();
    }
}
