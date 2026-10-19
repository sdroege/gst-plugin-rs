// Copyright (c) 2022 OpenAI
// Copyright (C) 2026 Seungha Yang <seungha@centricular.com>
//
// SPDX-License-Identifier: MIT
//
// Ported to Rust from OpenAI Whisper's median_filter(), dtw_cpu(), and backtrace():
// https://github.com/openai/whisper/blob/main/whisper/timing.py

pub(super) fn median_filter(x: &mut [f32], frames: usize, filter_width: usize) {
    let pad_width = filter_width / 2;
    if pad_width == 0 || frames <= pad_width {
        return;
    }

    let mut source = vec![0.0; frames];
    let mut window = vec![0.0; filter_width];
    for row in x.chunks_exact_mut(frames) {
        // Read from the original row while writing the filtered values in place.
        source.copy_from_slice(row);
        for (frame, filtered) in row.iter_mut().enumerate() {
            for (index, value) in window.iter_mut().enumerate() {
                let reflected =
                    (frame as isize + index as isize - pad_width as isize).unsigned_abs();
                let index = if reflected < frames {
                    reflected
                } else {
                    2 * (frames - 1) - reflected
                };
                *value = source[index];
            }

            let (_, median, _) = window.select_nth_unstable_by(pad_width, f32::total_cmp);
            *filtered = *median;
        }
    }
}

#[derive(Clone, Copy)]
enum Step {
    Diagonal,
    Up,
    Left,
}

// Return the first audio frame on the alignment path for each token.
pub(super) fn dtw(x: &[f32], frames: usize, tokens: usize) -> Vec<usize> {
    // TODO: Add a GPU DTW path with a CPU fallback, as in OpenAI Whisper.
    dtw_cpu(x, tokens, frames)
}

fn dtw_cpu(x: &[f32], n: usize, m: usize) -> Vec<usize> {
    let mut trace = vec![Step::Diagonal; x.len()];
    let mut previous = vec![f32::INFINITY; m + 1];
    let mut current = previous.clone();
    previous[0] = 0.0;

    for (i, row) in x.chunks_exact(m).enumerate() {
        for (j, &value) in row.iter().enumerate() {
            let c0 = previous[j];
            let c1 = previous[j + 1];
            let c2 = current[j];

            // Match the Python CPU implementation's strict comparisons.
            let (c, t) = if c0 < c1 && c0 < c2 {
                (c0, Step::Diagonal)
            } else if c1 < c0 && c1 < c2 {
                (c1, Step::Up)
            } else {
                (c2, Step::Left)
            };

            current[j + 1] = value + c;
            trace[i * m + j] = t;
        }

        std::mem::swap(&mut current, &mut previous);
        current[0] = f32::INFINITY;
    }

    backtrace(&trace, n, m)
}

fn backtrace(trace: &[Step], n: usize, m: usize) -> Vec<usize> {
    let mut offsets = vec![0; n];
    let (mut i, mut j) = (n, m);

    // The last visit to each row in reverse order is its first aligned frame.
    while i > 0 && j > 0 {
        offsets[i - 1] = j - 1;
        match trace[(i - 1) * m + j - 1] {
            Step::Diagonal => {
                i -= 1;
                j -= 1;
            }
            Step::Up => i -= 1,
            Step::Left => j -= 1,
        }
    }
    offsets
}
