//! Empirical session length distribution for synthetic corpus benchmarks.
//!
//! Ported from DeepSeek Harness (`deepseek-ai/deepseek-harness`,
//! `benchmarks/session-corpus/corpus-shape.ts`), licensed under the MIT License
//! (Copyright (c) 2026 DeepSeek).
//!
//! Aggregate quantiles of 1,650 real local DSH sessions (newest generation per
//! session; top-level and subagent sessions combined). Only counts and byte
//! totals are encoded; no user content, identity, or path is included.

/// Upper-quantile anchors (in percent) of the measured corpus distribution.
pub const QUANTILES: &[f64] = &[
    10.0, 20.0, 30.0, 40.0, 50.0, 60.0, 70.0, 75.0, 80.0, 85.0, 90.0, 92.0, 94.0, 96.0, 97.0, 98.0,
    99.0, 99.3, 99.6, 99.8, 99.9, 100.0,
];

/// Logical events per quantile anchor.
const MEASURED_EVENTS: &[usize] = &[
    22, 22, 27, 32, 53, 63, 84, 154, 251, 387, 709, 975, 1_398, 2_398, 2_652, 3_492, 7_229, 11_620,
    21_995, 26_580, 60_699, 84_467,
];

/// Uncompressed JSONL bytes per quantile anchor.
const MEASURED_LOGICAL_BYTES: &[usize] = &[
    37_233, 46_642, 54_432, 67_432, 86_195, 95_561, 184_414, 572_320, 882_968, 1_250_060,
    1_849_503, 2_341_019, 2_849_779, 3_902_295, 4_874_426, 6_691_370, 8_479_554, 10_570_582,
    13_024_700, 17_646_397, 21_225_976, 48_139_877,
];

/// Started turns per quantile anchor.
const MEASURED_TURNS: &[usize] = &[
    1, 1, 1, 1, 1, 1, 1, 1, 1, 2, 3, 4, 5, 7, 9, 11, 18, 20, 23, 39, 118, 2_181,
];

/// Number of measured quantile anchors.
pub const ANCHOR_COUNT: usize = QUANTILES.len();

/// Minimum synthetic length target for one generated session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionShape {
    pub anchor: usize,
    pub events: usize,
    pub logical_bytes: usize,
    pub turns: usize,
}

/// Return the empirical shape at zero-based anchor index `0..ANCHOR_COUNT`.
pub fn anchor_shape(anchor: usize) -> Option<SessionShape> {
    if anchor >= ANCHOR_COUNT {
        return None;
    }
    Some(SessionShape {
        anchor,
        events: MEASURED_EVENTS[anchor],
        logical_bytes: MEASURED_LOGICAL_BYTES[anchor],
        turns: MEASURED_TURNS[anchor],
    })
}

/// Map a zero-based rank inside a corpus of size `total` to its upper-quantile anchor.
///
/// Matches DSH's `sessionShape(rank, total)` rule: every synthetic session is at least
/// as long as the corresponding percentile of the empirical distribution.
pub fn session_shape(rank: usize, total: usize) -> Option<SessionShape> {
    if total == 0 || rank >= total {
        return None;
    }
    let percentile = ((rank + 1) as f64 / total as f64) * 100.0;
    let anchor = QUANTILES
        .iter()
        .position(|&q| percentile <= q)
        .unwrap_or(ANCHOR_COUNT - 1);
    anchor_shape(anchor)
}
