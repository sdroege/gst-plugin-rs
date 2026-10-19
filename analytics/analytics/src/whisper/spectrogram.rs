// Copyright (c) 2022 OpenAI
// Copyright (C) 2026 Seungha Yang <seungha@centricular.com>
//
// SPDX-License-Identifier: MIT
//
// Ported to Rust from OpenAI Whisper's log_mel_spectrogram():
// https://github.com/openai/whisper/blob/main/whisper/audio.py

use mel_spec::{mel::SparseMelFilterbank, stft::Spectrogram};

const FFT_SIZE: usize = 400;
pub(super) const HOP: usize = 160;

pub(super) struct LogMel {
    filters: SparseMelFilterbank,
    n_mels: usize,
    n_frames: usize,
}

impl LogMel {
    pub fn new(n_mels: usize, n_frames: usize) -> Self {
        Self {
            filters: SparseMelFilterbank::from_mel(
                16_000.0,
                FFT_SIZE,
                n_mels,
                Some(0.0),
                Some(8000.0),
                false,
                true,
            ),
            n_mels,
            n_frames,
        }
    }

    pub fn log_mel_spectrogram(&self, pcm: &[f32]) -> Vec<f32> {
        assert_eq!(pcm.len(), self.n_frames * HOP);

        // torch.stft() centers frames with reflect padding and uses a periodic Hann window.
        let padded = reflect_pad(pcm, FFT_SIZE / 2);

        // TODO: whisper.cpp computes FFT and Mel features using threads.
        let stft = Spectrogram::compute_all_cpu(&padded, FFT_SIZE, HOP);
        let mut log_spec = vec![0.0; self.n_mels * self.n_frames];
        let mut magnitudes = [0.0; FFT_SIZE / 2 + 1];
        let mut mel_spec = vec![0.0; self.n_mels];

        // magnitudes = stft[..., :-1].abs() ** 2
        for (frame, spectrum) in stft.iter().take(self.n_frames).enumerate() {
            for (magnitude, value) in magnitudes.iter_mut().zip(spectrum) {
                *magnitude = value.norm_sqr();
            }

            self.filters.project_power_f64(&magnitudes, &mut mel_spec);
            for (bin, energy) in mel_spec.iter().enumerate() {
                log_spec[bin * self.n_frames + frame] = energy.max(1e-10).log10() as f32;
            }
        }

        let max = log_spec.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        for value in &mut log_spec {
            *value = (value.max(max - 8.0) + 4.0) / 4.0;
        }

        log_spec
    }
}

fn reflect_pad(pcm: &[f32], padding: usize) -> Vec<f32> {
    let mut padded = Vec::with_capacity(pcm.len() + 2 * padding);
    let reflected_offset = |offset| {
        let edge = pcm.len() - 1;
        if offset <= edge {
            offset
        } else {
            edge - (offset - edge)
        }
    };

    // Reflect samples around the first sample, without repeating the boundary sample
    for offset in (1..=padding).rev() {
        let index = reflected_offset(offset);
        padded.push(pcm[index]);
    }

    padded.extend_from_slice(pcm);

    // Reflect samples around the last sample, without repeating the boundary sample
    for offset in 1..=padding {
        let index = pcm.len() - 1 - reflected_offset(offset);
        padded.push(pcm[index]);
    }

    padded
}
