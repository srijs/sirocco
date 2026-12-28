//! Copying matches.

use super::super::tables::MAX_MATCH_LEN;
use super::{FASTLOOP_MAX_BYTES_WRITTEN, MAX_OFFSET, WORDBYTES};

/// What [`copy_match`] copies at once of a match from that far back.
const CHUNK: usize = 4 * WORDBYTES;
/// Output bytes from the start of a match that copying it may touch.
const MATCH_SPAN: usize = MAX_MATCH_LEN + 5 * WORDBYTES - 1;
// The loops leave this much room, after up to 4 literals.
const _: () = assert!(4 + MATCH_SPAN <= FASTLOOP_MAX_BYTES_WRITTEN);

/// Copies the `length`-byte match at `offset` back to `output[dst..]`. It may
/// write past the match, but within `MATCH_SPAN`.
#[inline(always)]
pub(super) fn copy_match(output: &mut [u8], dst: usize, offset: usize, length: usize) {
    // No-ops for valid matches, but they tell the compiler how far the copy can
    // reach, so it needs no bounds checks within `w`.
    let (offset, length) = (offset.min(MAX_OFFSET), length.min(MAX_MATCH_LEN));
    // The match's source followed by its destination.
    let w = &mut output[dst - offset..][..offset + MATCH_SPAN];
    let mut i = 0;
    if offset == 1 {
        // A run of the previous byte.
        let run = [w[0]; CHUNK];
        loop {
            *w[1 + i..].first_chunk_mut().unwrap() = run;
            i += CHUNK;
            if i >= length {
                break;
            }
        }
    } else if offset < 16 {
        // A pattern of 2 to 15 bytes. Copied word by word, each load would
        // wait for the store before it, and loading the pattern back from
        // the destination would wait on stores it can't be forwarded from.
        // So it is loaded once, and stored on and on, as many whole periods
        // further each time as fit in 16 bytes.
        let (pattern, step) = if offset <= 8 {
            // Its first `offset` bytes, repeated by a multiply with a one
            // every `offset` bytes (they don't overlap, so nothing carries).
            let v = u64::from_le_bytes(*w.first_chunk().unwrap());
            let period = u128::from(v & (u64::MAX >> (64 - 8 * offset)));
            let pattern = period.wrapping_mul(REPEAT[(offset - 1) & 7]);
            (
                pattern.to_le_bytes(),
                usize::from(PATTERN_STEP[(offset - 1) & 7]),
            )
        } else {
            // Each store puts right what the one before it wrote too much.
            (*w.first_chunk().unwrap(), offset)
        };
        // One array for all the stores, so that they need no bounds checks:
        // `i < length <= MAX_MATCH_LEN`.
        let out: &mut [u8; MAX_MATCH_LEN + 16] = w[offset..].first_chunk_mut().unwrap();
        loop {
            *out[i..].first_chunk_mut().unwrap() = pattern;
            i += step;
            if i >= length {
                break;
            }
        }
    } else if offset >= length && offset >= CHUNK {
        // It doesn't overlap itself.
        loop {
            let x = *w[i..].first_chunk::<CHUNK>().unwrap();
            *w[offset..][i..].first_chunk_mut().unwrap() = x;
            i += CHUNK;
            if i >= length {
                break;
            }
        }
    } else {
        // By words, as a wider load of what was just stored would be from two
        // stores, and have to wait for them.
        loop {
            for k in 0..5 {
                let x = *w[i + k * WORDBYTES..].first_chunk::<WORDBYTES>().unwrap();
                *w[offset + i + k * WORDBYTES..].first_chunk_mut().unwrap() = x;
            }
            i += 5 * WORDBYTES;
            if i >= length {
                break;
            }
        }
    }
}

/// For a period of `p` bytes (1 to 8), at `p - 1`, a one at every `p`-th byte
/// of 16.
const REPEAT: [u128; 8] = {
    let mut r = [0; 8];
    let mut p = 1;
    while p <= 8 {
        let mut k = 0;
        while k < 16 {
            r[p - 1] |= 1 << (8 * k);
            k += p;
        }
        p += 1;
    }
    r
};

/// For a period of `p` bytes (1 to 8), at `p - 1`, the whole periods in 16
/// bytes: `16 / p * p`, without a division.
const PATTERN_STEP: [u8; 8] = [16, 16, 15, 16, 15, 12, 14, 16];

/// [`copy_match`] with the usual matches inlined: short and from further back
/// than a word. It copies 5 words before it looks at the length.
#[inline(always)]
pub(super) fn copy_match_fast(output: &mut [u8], dst: usize, offset: usize, length: usize) {
    const SPAN: usize = 5 * WORDBYTES;
    if offset >= WORDBYTES {
        let w = &mut output[dst - offset..dst + MATCH_SPAN];
        for k in 0..5 {
            let x = *w[k * WORDBYTES..].first_chunk::<WORDBYTES>().unwrap();
            *w[offset..][k * WORDBYTES..].first_chunk_mut().unwrap() = x;
        }
        if length <= SPAN {
            return;
        }
    }
    copy_match(output, dst, offset, length);
}

/// Copies the `length`-byte match at `offset` back to `output[dst..]`, near
/// the end of `output`. It may write past the match, but not past the end.
#[inline(always)]
pub(super) fn copy_match_tail(output: &mut [u8], dst: usize, offset: usize, length: usize) {
    const SPAN: usize = 5 * WORDBYTES;
    // Most matches are short and from further back than a word.
    if length <= SPAN && offset >= WORDBYTES {
        if let Some(w) = output.get_mut(dst - offset..dst + SPAN) {
            for k in 0..5 {
                let x = *w[k * WORDBYTES..].first_chunk::<WORDBYTES>().unwrap();
                *w[offset..][k * WORDBYTES..].first_chunk_mut().unwrap() = x;
            }
            return;
        }
    }
    copy_other_match(output, dst, offset, length);
}

/// [`copy_match_tail`] for what is long or close, which in a small stream is
/// rare enough that a call costs less than having this in the loop.
#[inline(never)]
fn copy_other_match(output: &mut [u8], dst: usize, offset: usize, length: usize) {
    if output.len() - dst >= MATCH_SPAN {
        copy_match(output, dst, offset, length);
    } else {
        copy_match_slow(output, dst, offset, length);
    }
}

/// Copies the `length`-byte match at `offset` back to `output[dst..]`
/// without writing past it.
#[inline(never)]
pub(super) fn copy_match_slow(output: &mut [u8], dst: usize, offset: usize, length: usize) {
    if length <= 16 {
        // Most matches are short, and a byte loop is cheaper than a
        // `memmove` call for them.
        for i in dst..dst + length {
            output[i] = output[i - offset];
        }
        return;
    }
    // The bytes from `src` repeat with period `offset`, so each pass can
    // copy everything written so far, which doubles the span each time.
    let src = dst - offset;
    let end = dst + length;
    let mut pos = dst;
    while pos < end {
        let n = (pos - src).min(end - pos);
        output.copy_within(src..src + n, pos);
        pos += n;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    /// Checks `copy` against a byte-by-byte copy, at every offset where the
    /// copies work differently (a byte, a pattern of 2 to 15, words that
    /// overlap their source or not) and every length, with `room` bytes of
    /// buffer after the match. With `overruns`, `copy` may write into them.
    fn check_against_byte_copy(
        copy: fn(&mut [u8], usize, usize, usize),
        room: usize,
        overruns: bool,
    ) {
        let start: Vec<u8> = (0..300u32).map(|i| (i * 7 + 3) as u8).collect();
        for offset in 1..=70 {
            for length in 3..=MAX_MATCH_LEN {
                let dst = 100;
                let mut want = start.clone();
                want.resize(dst + length + room, 0);
                let mut got = want.clone();
                for i in dst..dst + length {
                    want[i] = want[i - offset];
                }
                copy(&mut got, dst, offset, length);
                let checked = if overruns { dst + length } else { want.len() };
                assert_eq!(
                    got[..checked],
                    want[..checked],
                    "offset {offset}, length {length}"
                );
            }
        }
    }

    #[test]
    fn copy_match_matches_byte_copy() {
        check_against_byte_copy(copy_match, MATCH_SPAN, true);
    }

    #[test]
    fn copy_match_tail_matches_byte_copy() {
        for room in [0, 1, 7, 8, 39, 40, 100] {
            check_against_byte_copy(copy_match_tail, room, true);
        }
    }

    #[test]
    fn copy_match_slow_matches_byte_copy() {
        check_against_byte_copy(copy_match_slow, 8, false);
    }
}
