// Copyright (C) 2026 Jeremy Whiting <jeremy.whiting@collabora.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

/// Convert HSV color to ARGB u32 with full opacity (alpha=0xFF)
fn hsv_to_argb(h: f32, s: f32, v: f32) -> u32 {
    let hi = (h * 6.0) as i32;
    let f = h * 6.0 - hi as f32;
    let p = v * (1.0 - s);
    let q = v * (1.0 - f * s);
    let t = v * (1.0 - (1.0 - f) * s);

    let (r, g, b) = match hi.rem_euclid(6) {
        0 => (v, t, p),
        1 => (q, v, p),
        2 => (p, v, t),
        3 => (p, q, v),
        4 => (t, p, v),
        5 => (v, p, q),
        _ => (0.0, 0.0, 0.0),
    };

    (0xFF << 24) | (((r * 255.0) as u32) << 16) | (((g * 255.0) as u32) << 8) | (b * 255.0) as u32
}

// Van der Corput base-2 sequence: bit-reverse the track id into the
// fractional hue range [0, 1). Reversing all bits (rather than stopping at
// the most-significant set bit) is what keeps consecutive ids distinct and
// well spread: 0 -> 0.0, 1 -> 0.5, 2 -> 0.25, 3 -> 0.75, ...
fn track_hue(track_id: u64) -> f32 {
    let mut h = 0.0_f32;
    let mut increment = 0.5_f32;

    let mut id = track_id;
    while id > 0 {
        if id & 1 == 1 {
            h += increment;
        }
        id >>= 1;
        increment *= 0.5;
    }

    h
}

/// Well-spread opaque ARGB color for a given track ID.
pub(crate) fn generate_track_color_argb(track_id: u64, saturation: f32, value: f32) -> u32 {
    hsv_to_argb(track_hue(track_id), saturation, value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hsv_to_argb() {
        let argb = hsv_to_argb(0.0, 1.0, 1.0);
        assert_eq!(argb, 0xFFFF0000);

        let argb = hsv_to_argb(1.0 / 3.0, 1.0, 1.0);
        assert_eq!(argb, 0xFF00FF00);

        let argb = hsv_to_argb(2.0 / 3.0, 1.0, 1.0);
        assert_eq!(argb, 0xFF0000FF);
    }

    #[test]
    fn track_colors_are_distinct() {
        let color0 = generate_track_color_argb(0, 0.85, 0.95);
        let color1 = generate_track_color_argb(1, 0.85, 0.95);
        let color2 = generate_track_color_argb(2, 0.85, 0.95);

        // Colors should be different from each other
        assert_ne!(color0, color1);
        assert_ne!(color1, color2);
        assert_ne!(color0, color2);
    }
}
