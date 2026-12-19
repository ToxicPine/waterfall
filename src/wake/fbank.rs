//! Kaldi-compatible 80-dimensional log-mel filterbank extractor for 16 kHz mono audio.
use std::{collections::VecDeque, f32::consts::PI, sync::Arc};

use rustfft::{Fft, FftPlanner, num_complex::Complex};

pub const SAMPLE_RATE: u32 = 16_000;
const FRAME_LEN: usize = 400; // 25 ms at 16 kHz
const FRAME_SHIFT: usize = 160; // 10 ms at 16 kHz
const FFT_SIZE: usize = 512;
pub const NUM_MEL_BINS: usize = 80;
const PREEMPH: f32 = 0.97;
const LOW_FREQ: f32 = 20.0;
const HIGH_FREQ: f32 = 7_600.0;

fn mel_scale(hz: f32) -> f32 {
    1127.0 * (1.0 + hz / 700.0).ln()
}

pub struct KaldiFbank {
    window: [f32; FRAME_LEN],
    mel_bins: Vec<(usize, Vec<f32>)>,
    fft: Arc<dyn Fft<f32>>,
}

/// Only these samples and completed features belong to the current stream.
#[derive(Default)]
pub(super) struct Features {
    samples: Vec<f32>,
    pub frames: VecDeque<[f32; NUM_MEL_BINS]>,
}

impl Features {
    pub fn reset(&mut self) {
        self.samples.clear();
        self.frames.clear();
    }
}

/// The plan determines the required FFT workspace. No values in these
/// buffers are inputs to the next frame.
pub(super) struct FftScratch {
    bins: [Complex<f32>; FFT_SIZE],
    workspace: Vec<Complex<f32>>,
    power: [f32; FFT_SIZE / 2 + 1],
}

impl KaldiFbank {
    pub fn new() -> Self {
        // Povey window: Hann^0.85, matching Kaldi / kaldi-native-fbank.
        let mut window = [0.0f32; FRAME_LEN];
        let step = 2.0 * PI / (FRAME_LEN - 1) as f32;
        for (i, slot) in window.iter_mut().enumerate() {
            *slot = (0.5 - 0.5 * (step * i as f32).cos()).powf(0.85);
        }

        let mel_low = mel_scale(LOW_FREQ);
        let mel_high = mel_scale(HIGH_FREQ);
        let mel_delta = (mel_high - mel_low) / (NUM_MEL_BINS + 1) as f32;
        let fft_bin_width = SAMPLE_RATE as f32 / FFT_SIZE as f32;

        let mut mel_bins = Vec::with_capacity(NUM_MEL_BINS);
        for bin in 0..NUM_MEL_BINS {
            let left_mel = mel_low + bin as f32 * mel_delta;
            let center_mel = mel_low + (bin + 1) as f32 * mel_delta;
            let right_mel = mel_low + (bin + 2) as f32 * mel_delta;
            let mut first = None;
            let mut weights = Vec::new();
            for k in 0..(FFT_SIZE / 2) {
                let mel = mel_scale(fft_bin_width * k as f32);
                let up = (mel - left_mel) / (center_mel - left_mel);
                let down = (right_mel - mel) / (right_mel - center_mel);
                let w = up.min(down);
                if w > 0.0 {
                    if first.is_none() {
                        first = Some(k);
                    }
                    weights.push(w);
                } else if first.is_some() {
                    break;
                }
            }
            mel_bins.push((first.unwrap_or(0), weights));
        }

        let mut planner = FftPlanner::new();
        let fft = planner.plan_fft_forward(FFT_SIZE);

        Self {
            window,
            mel_bins,
            fft,
        }
    }

    pub fn scratch(&self) -> FftScratch {
        FftScratch {
            bins: [Complex::default(); FFT_SIZE],
            workspace: vec![Complex::default(); self.fft.get_inplace_scratch_len()],
            power: [0.; FFT_SIZE / 2 + 1],
        }
    }

    pub fn push_samples(&self, stream: &mut Features, scratch: &mut FftScratch, samples: &[f32]) {
        stream.samples.extend_from_slice(samples);
        let mut consumed = 0;
        for frame in stream.samples.windows(FRAME_LEN).step_by(FRAME_SHIFT) {
            stream.frames.push_back(self.extract(frame, scratch));
            consumed += FRAME_SHIFT;
        }
        stream.samples.drain(..consumed);
    }

    fn extract(&self, frame: &[f32], scratch: &mut FftScratch) -> [f32; NUM_MEL_BINS] {
        let FftScratch {
            bins,
            workspace,
            power,
        } = scratch;
        let mean = frame.iter().sum::<f32>() / FRAME_LEN as f32;
        let mut previous = frame[0] - mean;
        for (i, &sample) in frame.iter().enumerate() {
            let current = sample - mean;
            bins[i] = Complex::new((current - PREEMPH * previous) * self.window[i], 0.);
            previous = current;
        }
        bins[FRAME_LEN..].fill(Complex::default());
        self.fft.process_with_scratch(bins, workspace);
        for (p, c) in power.iter_mut().zip(bins) {
            *p = c.norm_sqr();
        }
        std::array::from_fn(|index| {
            let (first, weights) = &self.mel_bins[index];
            let energy: f32 = power[*first..]
                .iter()
                .zip(weights)
                .map(|(p, w)| p * w)
                .sum();
            energy.max(f32::EPSILON).ln()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_produces_expected_frame_count_and_finite_features() {
        let fbank = KaldiFbank::new();
        let mut stream = Features::default();
        let mut scratch = fbank.scratch();
        // 1 second = 16000 samples -> (16000 - 400)/160 + 1 = 98 frames
        fbank.push_samples(&mut stream, &mut scratch, &vec![0.0; 16_000]);
        assert_eq!(stream.frames.len(), 98);
        for frame in &stream.frames {
            assert!(frame.iter().all(|v| v.is_finite()));
        }
    }

    #[test]
    fn pure_tone_concentrates_energy_in_expected_mel_band() {
        let fbank = KaldiFbank::new();
        let mut stream = Features::default();
        let mut scratch = fbank.scratch();
        let low_tone: Vec<f32> = (0..1600)
            .map(|i| (2.0 * PI * 400.0 * i as f32 / SAMPLE_RATE as f32).sin() * 0.5)
            .collect();
        fbank.push_samples(&mut stream, &mut scratch, &low_tone);
        let low_peak = stream.frames[0]
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .unwrap()
            .0;

        stream.reset();
        let high_tone: Vec<f32> = (0..1600)
            .map(|i| (2.0 * PI * 4000.0 * i as f32 / SAMPLE_RATE as f32).sin() * 0.5)
            .collect();
        fbank.push_samples(&mut stream, &mut scratch, &high_tone);
        let high_peak = stream.frames[0]
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .unwrap()
            .0;

        assert!(
            high_peak > low_peak + 20,
            "expected 4 kHz bin ({high_peak}) well above 400 Hz bin ({low_peak})"
        );
    }

    #[test]
    fn arbitrary_chunking_and_reused_scratch_produce_identical_features() {
        let plan = KaldiFbank::new();
        let mut scratch = plan.scratch();
        let samples: Vec<_> = (0..5200).map(|i| (i as f32 * 0.17).sin()).collect();
        let mut reference = Features::default();
        plan.push_samples(&mut reference, &mut scratch, &samples);
        let mut actual = Features::default();
        plan.push_samples(&mut actual, &mut scratch, &samples[..613]);
        actual.reset();
        for block in samples.chunks(73) {
            scratch.bins.fill(Complex::new(f32::NAN, f32::NAN));
            scratch.power.fill(f32::NAN);
            plan.push_samples(&mut actual, &mut scratch, block);
        }
        assert_eq!(actual.frames, reference.frames);
        assert_eq!(actual.samples, reference.samples);
    }
}
