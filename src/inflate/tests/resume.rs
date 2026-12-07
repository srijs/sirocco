//! Tests of [`Decoder::set_stop_at_block_end`] and
//! [`Decoder::start_at_block`]: every block a decode stops at must be one a
//! new decoder can start at, giving the rest of the output.

use alloc::vec;
use alloc::vec::Vec;

use super::*;

/// Text-like bytes: random words, and some random bytes, so that every
/// level makes many blocks.
fn mixed(len: usize) -> Vec<u8> {
    let mut x = 0x2545_f491_4f6c_dd1d_u64;
    let mut next = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x as usize
    };
    let words: Vec<Vec<u8>> = (0..64)
        .map(|_| (0..3 + next() % 6).map(|_| b'a' + (next() % 26) as u8).collect())
        .collect();
    let mut v = Vec::new();
    while v.len() < len {
        if next() % 4 == 0 {
            v.push(next() as u8);
        } else {
            v.extend_from_slice(&words[next() % 64]);
            v.push(b' ');
        }
    }
    v
}

/// Decodes `c`, stopping at block ends, in pieces of `in_sizes` (cycled)
/// through a `buf_len` buffer. Checks the output is `data` and returns
/// where each block after the first starts: (input bit, output before it).
fn stops(format: Format, c: &[u8], data: &[u8], in_sizes: &[usize], buf_len: usize) -> Vec<(usize, usize)> {
    let mut d = Decoder::new(format);
    d.set_stop_at_block_end(true);
    let mut buf = vec![0; buf_len];
    let (mut pos, mut out, mut starts) = (0, Vec::new(), Vec::new());
    for i in 0.. {
        let n = in_sizes[i % in_sizes.len()].min(c.len() - pos);
        let p = d.decompress(&c[pos..pos + n], &mut buf, pos + n == c.len()).unwrap();
        let (done, full, block_end) = (p.done, p.full, p.block_end);
        out.extend_from_slice(p.output);
        pos += p.consumed;
        if done {
            assert!(!block_end && pos == c.len() && out == data);
            return starts;
        }
        if block_end {
            assert!(d.unused_bits() <= 7, "carried {}", d.unused_bits());
            starts.push((8 * pos - d.unused_bits() as usize, out.len()));
        }
        if full {
            d.make_room(&mut buf);
        }
        assert!(i < 10_000_000, "no progress");
    }
    unreachable!()
}

/// Decodes raw DEFLATE `c` from the block at input bit `bit`, with the last
/// `history` bytes of `data[..at]`, in pieces of `in_sizes` through a growing
/// buffer, and checks the output is `data[at..]`.
fn resume(c: &[u8], data: &[u8], (bit, at): (usize, usize), history: usize, in_sizes: &[usize]) {
    let history = history.min(at);
    let mut buf = data[at - history..at].to_vec();
    buf.resize(history + 1, 0);
    let mut d = Decoder::new(Format::Deflate);
    let nbits = (8 - bit % 8) % 8;
    let first = if nbits == 0 { 0 } else { c[bit / 8] >> (bit % 8) };
    d.start_at_block(history, first, nbits as u32);
    let (mut pos, mut len) = (bit.div_ceil(8), 0);
    for i in 0.. {
        let n = in_sizes[i % in_sizes.len()].min(c.len() - pos);
        let p = d.decompress(&c[pos..pos + n], &mut buf, pos + n == c.len()).unwrap();
        let (done, full) = (p.done, p.full);
        len += p.output.len();
        pos += p.consumed;
        if done {
            break;
        }
        if full {
            buf.resize(2 * buf.len(), 0);
        }
        assert!(i < 10_000_000, "no progress");
    }
    assert!(pos == c.len() && buf[history..history + len] == data[at..], "bit {bit}");
}

#[test]
fn every_stop_is_a_place_to_start() {
    let data = mixed(300_000);
    let mut mid_byte = 0;
    for level in levels() {
        let c = reference_compress(Format::Deflate, level, &data);
        let starts = stops(Format::Deflate, &c, &data, &[usize::MAX >> 1], 1 << 20);
        assert!(!starts.is_empty(), "level {level}");
        // Other pieces and buffers, and a wrapper, stop at the same places.
        assert_eq!(stops(Format::Deflate, &c, &data, &[1], WINDOW + 1), starts);
        assert_eq!(stops(Format::Deflate, &c, &data, &[7, 300], WINDOW + 1000), starts);
        let gz = reference_compress(Format::Gzip, level, &data);
        let gz_starts = stops(Format::Gzip, &gz, &data, &[4096], 1 << 20);
        assert!(gz_starts.iter().map(|&(b, o)| (b - 80, o)).eq(starts.iter().copied()));
        for &start in &starts {
            mid_byte += usize::from(start.0 % 8 != 0);
            resume(&c, &data, start, WINDOW, &[usize::MAX >> 1]);
            resume(&c, &data, start, start.1, &[1, 300]);
        }
    }
    assert!(mid_byte > 0, "no block started mid-byte");
}

#[test]
#[should_panic(expected = "raw DEFLATE")]
fn start_at_block_needs_raw_deflate() {
    Decoder::new(Format::Gzip).start_at_block(0, 0, 0);
}

#[test]
#[should_panic(expected = "at most 7 bits")]
fn start_at_block_takes_at_most_7_bits() {
    Decoder::new(Format::Deflate).start_at_block(0, 0, 8);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(cases()))]

    #[test]
    fn stops_are_places_to_start(
        data in data(),
        level in levels(),
        f in 0usize..3,
        in_sizes in in_sizes(),
        buf_len in buf_len(),
        pick in any::<prop::sample::Index>(),
        extra_history in 0usize..40_000,
    ) {
        let c = reference_compress(FORMATS[f], level, &data);
        let starts = stops(FORMATS[f], &c, &data, &in_sizes, buf_len);
        let raw = reference_compress(Format::Deflate, level, &data);
        let raw_starts = stops(Format::Deflate, &raw, &data, &[usize::MAX >> 1], 1 << 20);
        let header = [0, 16, 80][f];
        prop_assert!(starts.iter().map(|&(b, o)| (b - header, o)).eq(raw_starts.iter().copied()));
        if !raw_starts.is_empty() {
            let start = raw_starts[pick.index(raw_starts.len())];
            resume(&raw, &data, start, WINDOW + extra_history, &in_sizes);
        }
    }
}
