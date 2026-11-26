use std::collections::HashMap;
use std::path::Path;

use anyhow::Result;

use super::slots::snapshot;

/// Appends the sign code of `row`, one bit per positive dimension, the unused bits left zero
pub(super) fn push_code(codes: &mut Vec<u64>, row: &[i8]) {
    for part in row.chunks(64) {
        let mut word = 0u64;
        for (bit, value) in part.iter().enumerate() {
            if *value > 0 {
                word |= 1 << bit;
            }
        }
        codes.push(word);
    }
}

/// Bits that differ, for a target with a fast `count_ones`
#[cfg(not(target_arch = "x86_64"))]
pub(super) fn hamming(left: &[u64], right: &[u64]) -> usize {
    left.iter()
        .zip(right)
        .map(|(a, b)| usize::try_from((a ^ b).count_ones()).unwrap_or(0))
        .sum()
}

/// Bits that differ. A default x86-64 build has no `popcnt` instruction, so one `count_ones` per
/// word is slow, and this adds the byte counts of up to 31 words before it sums them
#[cfg(target_arch = "x86_64")]
pub(super) fn hamming(left: &[u64], right: &[u64]) -> usize {
    const ONES: u64 = 0x5555_5555_5555_5555;
    const PAIRS: u64 = 0x3333_3333_3333_3333;
    const NIBBLES: u64 = 0x0f0f_0f0f_0f0f_0f0f;
    const BYTES: u64 = 0x00ff_00ff_00ff_00ff;
    const LANES: u64 = 0x0001_0001_0001_0001;
    let mut total = 0;
    for (a, b) in left.chunks(31).zip(right.chunks(31)) {
        let mut bytes = 0u64;
        for (x, y) in a.iter().zip(b) {
            let mut v = x ^ y;
            v -= (v >> 1) & ONES;
            v = (v & PAIRS) + ((v >> 2) & PAIRS);
            bytes += (v + (v >> 4)) & NIBBLES;
        }
        let lanes = (bytes & BYTES) + ((bytes >> 8) & BYTES);
        total += usize::try_from(lanes.wrapping_mul(LANES) >> 48).unwrap_or(0);
    }
    total
}

pub(super) fn dot(left: &[i8], right: &[i8]) -> i32 {
    debug_assert_eq!(
        left.len(),
        right.len(),
        "vectors of one model share a dimension"
    );
    let (left_body, left_tail) = left.as_chunks::<32>();
    let (right_body, right_tail) = right.as_chunks::<32>();
    let mut acc = 0i32;
    for (a, b) in left_body.iter().zip(right_body) {
        for i in 0..32 {
            acc += i32::from(a[i]) * i32::from(b[i]);
        }
    }
    for (a, b) in left_tail.iter().zip(right_tail) {
        acc += i32::from(*a) * i32::from(*b);
    }
    acc
}

/// Each query with its norm, leaving out the zero ones that match nothing
pub(super) fn scaled<'a>(queries: &[&'a [i8]]) -> Vec<(&'a [i8], f32)> {
    queries
        .iter()
        .map(|query| (*query, norm(query)))
        .filter(|(_, scale)| *scale != 0.0)
        .collect()
}

#[expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    reason = "a dot product of i8 vectors needs no more than f32 precision for a score"
)]
pub(super) fn norm(values: &[i8]) -> f32 {
    (dot(values, values) as f32).sqrt()
}

#[expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    reason = "a dot product of i8 vectors needs no more than f32 precision for a score"
)]
pub fn cosine(left: &[i8], right: &[i8]) -> f32 {
    if left.len() != right.len() {
        return 0.0;
    }
    let scale = norm(left) * norm(right);
    if scale == 0.0 {
        return 0.0;
    }
    dot(left, right) as f32 / scale
}

/**
 * The cosine of `query` to each window of each of `ids` that has vectors in memory, one score per
 * window in window order. It reads the snapshot as `knn` does, with no lock and no writer, and
 * checks no grant: the caller passes ids its grants already read
 **/
pub fn window_scores(path: &Path, query: &[i8], ids: &[i64]) -> Result<HashMap<i64, Vec<f32>>> {
    let Some(snapshot) = snapshot(path)? else {
        return Ok(HashMap::new());
    };
    let scale = norm(query);
    if query.len() != snapshot.base.dim || scale == 0.0 {
        return Ok(HashMap::new());
    }
    Ok(ids
        .iter()
        .filter_map(|&id| Some((id, snapshot.window_scores(query, scale, id)?)))
        .collect())
}
