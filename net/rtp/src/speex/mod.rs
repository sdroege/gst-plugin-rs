// SPDX-License-Identifier: MPL-2.0

pub mod depay;
pub mod pay;

#[allow(clippy::module_inception)]
#[cfg(test)]
mod tests;

/// Sampling rates mandated by RFC 5574 (section 3.3): 8, 16 or 32 kHz.
pub(crate) const RFC_5574_RATES: [i32; 3] = [8_000, 16_000, 32_000];
