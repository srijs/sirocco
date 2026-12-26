//! The DEFLATE decode loop.
//!
//! It follows the structure of libdeflate's decoder: a word-sized bit buffer
//! refilled branchlessly, a "fastloop" that runs while the input and output
//! are far enough from their ends that it can work in fixed-size windows of
//! them with few bounds checks, and a generic loop for the tail and the
//! block headers. See libdeflate's `deflate_decompress.c` for the full
//! derivation of the bit-budget constants below.
//!
//! There are two fastloops. [`symbol_loop`] looks up one symbol at a time, as
//! libdeflate's does. [`step_loop`] looks up whole steps, in a table that only
//! blocks with enough input get. This has all that they share, the generic
//! loop, and [`run`], which picks the fastloop.

use super::tables::*;
use super::Error;
use copy::{copy_match, copy_match_slow};
use step_table::{HAS_STEPS, LONGEST_COPY, LONG_COPY, SHORT_COPY};
#[cfg(all(target_arch = "x86_64", not(target_feature = "bmi2"), feature = "std"))]
use {step_loop::step_loop_bmi2, symbol_loop::symbol_loop_bmi2};
use {step_loop::step_loop_default, symbol_loop::symbol_loop_default};

mod copy;
mod step_loop;
pub(super) mod step_table;
mod symbol_loop;

type BitBuf = usize;

const WORDBYTES: usize = size_of::<BitBuf>();
const BITBUF_NBITS: u32 = BitBuf::BITS;

/// Most consumable bits. One less than the word size so that refills can set
/// `bitsleft |= MAX_BITSLEFT & !7` and a refill at `MAX_BITSLEFT` doesn't
/// shift by the full word width.
const MAX_BITSLEFT: u32 = BITBUF_NBITS - 1;

/// Fewest consumable bits right after a refill.
const CONSUMABLE_NBITS: u32 = MAX_BITSLEFT - 7;

/// Fewest bits that can be looked at (but not necessarily consumed) right
/// after a fastloop refill.
const FASTLOOP_PRELOADABLE_NBITS: u32 = BITBUF_NBITS;

/// Bits that are preloadable but not consumable after a fastloop refill.
const PRELOAD_SLACK: u32 = FASTLOOP_PRELOADABLE_NBITS - MAX_BITSLEFT;

const fn can_consume(n: u32) -> bool {
    CONSUMABLE_NBITS >= n
}

const fn can_consume_and_then_preload(consume: u32, preload: u32) -> bool {
    CONSUMABLE_NBITS >= consume && FASTLOOP_PRELOADABLE_NBITS >= consume + preload
}

/// Worst-case output bytes written per fastloop iteration: two literals, a
/// max-length match, and the word-copy overrun. (Three literals and no match
/// write three bytes.)
pub(super) const FASTLOOP_MAX_BYTES_WRITTEN: usize = 2 + MAX_MATCH_LEN + (5 * WORDBYTES) - 1;

/// Worst-case input bytes read per fastloop iteration, including the word
/// that a branchless refill reads past `in_next`.
const FASTLOOP_MAX_BYTES_READ: usize =
    (MAX_BITSLEFT + (2 * LITLEN_TABLEBITS) + LENGTH_MAXBITS + OFFSET_MAXBITS).div_ceil(8) as usize
        + WORDBYTES;

const DEFLATE_BLOCKTYPE_UNCOMPRESSED: BitBuf = 0;
const DEFLATE_BLOCKTYPE_STATIC_HUFFMAN: BitBuf = 1;
const DEFLATE_BLOCKTYPE_DYNAMIC_HUFFMAN: BitBuf = 2;

/// The order in which precode lengths are stored.
pub(super) const PRECODE_LENS_PERMUTATION: [u8; NUM_PRECODE_SYMS] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

#[inline(always)]
const fn bitmask(n: u32) -> BitBuf {
    (1 << n) - 1
}

/// The value a length or offset entry decodes to: its base plus the extra
/// bits that follow the codeword in `saved`, the bit buffer from before the
/// entry was consumed. With BMI2 enabled the masking compiles to `bzhi`.
#[inline(always)]
fn entry_value(entry: u32, saved: BitBuf) -> usize {
    (entry >> 16) as usize + ((saved & bitmask(entry as u8 as u32)) >> (entry >> 8) as u8)
}

/// The bit buffer: bits read from the input (or implicit zero bytes past its
/// end), lowest bit first.
#[derive(Clone, Copy, Debug)]
struct Bits {
    buf: BitBuf,
    /// The consumable bits in `buf`. Only its low byte is meaningful; the
    /// rest may hold garbage, which lets the decoder subtract whole table
    /// entries from it.
    left: u32,
}

impl Bits {
    /// The number of consumable bits.
    #[inline(always)]
    fn avail(self) -> u32 {
        self.left as u8 as u32
    }

    /// The next `n` bits, without consuming them.
    #[inline(always)]
    fn peek(self, n: u32) -> usize {
        self.buf & bitmask(n)
    }

    #[inline(always)]
    fn consume(&mut self, n: u32) {
        self.buf >>= n;
        self.left = self.left.wrapping_sub(n);
    }

    /// Consumes the bits for a table entry (its low byte).
    #[inline(always)]
    fn consume_entry(&mut self, entry: u32) {
        self.buf >>= entry as u8;
        self.left = self.left.wrapping_sub(entry);
    }

    /// Undoes [`consume_entry`](Self::consume_entry), `saved` being the bit
    /// buffer from before it.
    #[inline(always)]
    fn unconsume_entry(&mut self, saved: BitBuf, entry: u32) {
        self.buf = saved;
        self.left = self.left.wrapping_add(entry);
    }

    /// The index of the subtable entry that the subtable pointer `entry`
    /// leads to.
    #[inline(always)]
    fn subtable_index(self, entry: u32) -> usize {
        (entry >> 16) as usize + self.peek((entry >> 8) & 0x3F)
    }

    /// Refills from `word`, the next `WORDBYTES` of input, counting whole
    /// bytes only. That consumes `WORDBYTES - 1` bytes of input, less the
    /// returned number of whole bytes that the buffer already held.
    #[inline(always)]
    fn refill(&mut self, word: BitBuf) -> usize {
        self.buf |= word << (self.left as u8);
        let held = ((self.left >> 3) & 7) as usize;
        self.left |= MAX_BITSLEFT & !7;
        held
    }
}

/// Where the decoder is in the input and output, and its bit buffer.
#[derive(Clone, Copy, Debug)]
struct Cursor {
    in_pos: usize,
    out_pos: usize,
    bits: Bits,
    /// Implicit zero bytes refilled past the end of the input.
    overread: usize,
}

impl Cursor {
    const START: Cursor = Cursor {
        in_pos: 0,
        out_pos: 0,
        bits: Bits { buf: 0, left: 0 },
        overread: 0,
    };

    /// The whole bytes in the bit buffer.
    fn whole_bytes(self) -> usize {
        (self.bits.avail() >> 3) as usize
    }

    /// Whether bits from implicit zero bytes have been consumed.
    fn consumed_overread(self) -> bool {
        self.overread > self.whole_bytes()
    }

    /// Gives back the whole bytes in the bit buffer, so that `in_pos` is the
    /// next byte boundary, and empties it.
    fn align_to_byte(&mut self) {
        self.in_pos -= self.whole_bytes() - self.overread;
        self.overread = 0;
        self.bits = Cursor::START.bits;
    }
}

/// Where a decode that paused stopped, so that it can carry on later. It
/// points just before the symbol (or block header) that didn't fit in the
/// output, or that needed more input than there was, so no output from it was
/// written. A match cut off by the end of the output is the exception: it
/// points after the match, with the rest in `match_left`.
///
/// The bit buffer normally holds fewer than 8 bits, from the byte just before
/// `in_pos`, so all input before `in_pos` is consumed and decoding can carry
/// on from a different buffer that continues the input at `in_pos`.
#[derive(Clone, Debug)]
pub(super) struct Resume {
    /// Holds implicit zero bytes only when some were already consumed, which
    /// only a decode without more input to come carries on from (to the
    /// same error a single call would give).
    at: Cursor,
    /// `Some(is_final_block)` when stopped inside a block, `None` when
    /// stopped at the start of one.
    in_block: Option<bool>,
    /// Inside a stored block, the bytes of it still to copy (at a byte
    /// boundary, with no bits held); 0 inside a Huffman block, whose decode
    /// tables are still in the decoder.
    stored_left: u16,
    /// The rest of a match the output cut off, and its offset.
    match_left: u16,
    match_offset: u16,
    /// Whether it stopped for more input rather than more output space.
    need_input: bool,
}

impl Resume {
    /// A decode that hasn't started.
    pub(super) const START: Resume = Resume {
        at: Cursor::START,
        in_block: None,
        stored_left: 0,
        match_left: 0,
        match_offset: 0,
        need_input: false,
    };

    /// A resume point at `at`. Unless implicit zero bytes were consumed
    /// already (bad data, which more input never resumes from), it gives
    /// back the whole bytes in the bit buffer, so that it holds at most 7
    /// bits.
    fn new(mut at: Cursor, in_block: Option<bool>, need_input: bool) -> Self {
        if !at.consumed_overread() {
            let partial = at.bits.avail() & 7;
            let buf = at.bits.peek(partial);
            at.align_to_byte();
            at.bits = Bits { buf, left: partial };
        }
        Resume {
            at,
            in_block,
            need_input,
            ..Resume::START
        }
    }

    /// Input bytes consumed so far.
    pub(super) fn in_pos(&self) -> usize {
        self.at.in_pos
    }

    /// Output bytes before the stopping point.
    pub(super) fn out_pos(&self) -> usize {
        self.at.out_pos
    }

    /// Moves the input position to 0 and the output position to `out_pos`,
    /// for carrying on with input that starts at the stopping point and a
    /// buffer that holds the same recent output (at least the last 32 KiB)
    /// before `out_pos`.
    pub(super) fn rebase(&mut self, out_pos: usize) {
        self.at.in_pos = 0;
        self.at.out_pos = out_pos;
    }

    /// Whether it stopped because the input ran out.
    pub(super) fn needs_input(&self) -> bool {
        self.need_input
    }
}

/// How a decode call ended, short of an error.
#[derive(Debug)]
pub(super) enum Status {
    /// The stream ended: input bytes consumed and output bytes written.
    Done(usize, usize),
    /// The output buffer filled up, or (with `more_input`) the input ran
    /// out; [`Resume::needs_input`] says which.
    Full(Resume),
}

/// Which fastloop to run.
#[derive(Clone, Copy)]
enum Loop {
    /// [`symbol_loop`], the main variant.
    Symbols,
    /// [`symbol_loop`], the `TAIL` variant.
    Tail,
    /// [`step_loop`].
    Steps,
}

/// Why a fastloop returned.
enum FastExit {
    /// The input or output is too near its end to continue safely.
    Margin,
    /// Decoded the end-of-block symbol.
    EndOfBlock,
    /// An invalid symbol, or a match offset that reaches back before the
    /// start of the output.
    BadData,
    /// Only from [`step_loop`]: the step table has the next symbol as
    /// `OTHER`.
    Other,
}

/// Whether a match `offset` back from `out_pos` is invalid: before the start
/// of the output, or 0, which the invalid offset symbols decode to. Either
/// way costs no more than `offset > out_pos` alone: writing, the subtraction
/// is the start of the match, which the copy needs anyway; not writing, 0
/// wraps around.
#[inline(always)]
fn bad_offset<const WRITE: bool>(offset: usize, out_pos: usize) -> bool {
    if WRITE {
        out_pos.wrapping_sub(offset) >= out_pos
    } else {
        offset.wrapping_sub(1) >= out_pos
    }
}

/// Input bytes that the fastloop needs ahead of it to start an iteration:
/// at least what an iteration reads, and enough that the compiler can see
/// that four refills (each reads a word and advances by less than one, and
/// 64-bit iterations do no more) need no bounds checks.
const FASTLOOP_IN_WINDOW: usize = if FASTLOOP_MAX_BYTES_READ > 4 * (WORDBYTES - 1) + WORDBYTES {
    FASTLOOP_MAX_BYTES_READ
} else {
    4 * (WORDBYTES - 1) + WORDBYTES
};

/// The decoder state that [`symbol_loop`] runs on: a position in an input and
/// an output buffer.
struct FastState<'a> {
    input: &'a [u8],
    output: &'a mut [u8],
    /// The output size: `output.len()`, or without writes (where `output`
    /// is empty) the size limit.
    out_len: usize,
    in_pos: usize,
    out_pos: usize,
    bits: Bits,
}

impl<'a> FastState<'a> {
    #[inline(always)]
    fn new(input: &'a [u8], output: &'a mut [u8], out_len: usize, c: &Cursor) -> Self {
        FastState {
            input,
            output,
            out_len,
            in_pos: c.in_pos,
            out_pos: c.out_pos,
            bits: c.bits,
        }
    }

    /// Moves `c` to where the fastloop stopped.
    #[inline(always)]
    fn finish(self, c: &mut Cursor) {
        c.in_pos = self.in_pos;
        c.out_pos = self.out_pos;
        c.bits = self.bits;
    }
}

/// Runs the fastloop `$which`, given the compiled copies to call.
macro_rules! run_loop {
    ($symbol_loop:ident, $step_loop:ident, $t:ident, $s:ident, $which:ident) => {
        match $which {
            Loop::Tail if WRITE => $symbol_loop::<WRITE, true>($t, $s),
            Loop::Steps if HAS_STEPS => match $t.step_table.copy {
                LONG_COPY if WRITE => $step_loop::<WRITE, LONG_COPY>($t, $s),
                LONGEST_COPY if WRITE => $step_loop::<WRITE, LONGEST_COPY>($t, $s),
                _ => $step_loop::<WRITE, SHORT_COPY>($t, $s),
            },
            _ => $symbol_loop::<WRITE, false>($t, $s),
        }
    };
}

/// Decompresses one DEFLATE stream from `input` into `output`, with the
/// best compiled version of the decode loop for this CPU.
///
/// Without `WRITE`, nothing is written and `output` must be empty: it only
/// finds where the stream ends and how long its output is, up to `out_len`.
/// With `WRITE`, `out_len` is ignored.
///
/// A full output returns [`Status::Full`] with the output filled completely
/// (a match that doesn't fit is split). Input that ends early is
/// [`Truncated`](Error::Truncated).
///
/// With `RESUMABLE`, `resume` carries on from where an earlier call with the
/// same tables stopped: `input` must continue the stream at the resume
/// point's input position, `output` must hold the output written so far (at
/// least its last 32 KiB) before its output position, and the tables must
/// not have been used since. Without it, `resume` must be `None` and the
/// input all there; its pauses can be carried on from with `RESUMABLE`.
///
/// With `RESUMABLE` and `more_input`, `input` may be followed by more of the
/// stream, so instead of reading past its end (as implicit zero bytes) the
/// decode stops at the last symbol or block boundary it could fully decode.
///
/// Building with `RUSTFLAGS="--cfg sirocco_no_bmi2"` skips the BMI2 loops,
/// so benchmarks can time the default loop on a CPU that has BMI2.
#[inline]
pub(super) fn run<const RESUMABLE: bool, const WRITE: bool>(
    t: &mut Tables,
    input: &[u8],
    output: &mut [u8],
    out_len: usize,
    resume: Option<&Resume>,
    more_input: bool,
) -> Result<Status, Error> {
    #[cfg(all(target_arch = "x86_64", not(target_feature = "bmi2"), feature = "std"))]
    {
        if !cfg!(sirocco_no_bmi2)
            && std::is_x86_feature_detected!("bmi2")
            && std::is_x86_feature_detected!("sse4.1")
        {
            // SAFETY: the CPU supports BMI2 and SSE4.1.
            return unsafe {
                run_bmi2::<RESUMABLE, WRITE>(t, input, output, out_len, resume, more_input)
            };
        }
    }
    decompress::<RESUMABLE, WRITE>(
        t,
        input,
        output,
        out_len,
        resume,
        more_input,
        |t, s, which| run_loop!(symbol_loop_default, step_loop_default, t, s, which),
    )
}

/// [`run`] compiled with BMI2, which turns the variable-width bit extractions
/// into `bzhi` / `shrx`. libdeflate does the same.
#[cfg(all(target_arch = "x86_64", not(target_feature = "bmi2"), feature = "std"))]
#[target_feature(enable = "bmi2,sse4.1")]
fn run_bmi2<const RESUMABLE: bool, const WRITE: bool>(
    t: &mut Tables,
    input: &[u8],
    output: &mut [u8],
    out_len: usize,
    resume: Option<&Resume>,
    more_input: bool,
) -> Result<Status, Error> {
    // The closure inherits BMI2 from this function, so it can call
    // `symbol_loop_bmi2` safely.
    decompress::<RESUMABLE, WRITE>(
        t,
        input,
        output,
        out_len,
        resume,
        more_input,
        |t, s, which| run_loop!(symbol_loop_bmi2, step_loop_bmi2, t, s, which),
    )
}

/// The decoder behind [`run`], given the compiled fastloops to call.
#[inline(always)]
fn decompress<const RESUMABLE: bool, const WRITE: bool>(
    t: &mut Tables,
    input: &[u8],
    output: &mut [u8],
    out_len: usize,
    resume: Option<&Resume>,
    more_input: bool,
    fastloop: impl Fn(&Tables, &mut FastState<'_>, Loop) -> FastExit,
) -> Result<Status, Error> {
    use Error::*;

    let resume = if RESUMABLE { resume } else { None };
    let out_len = if WRITE { output.len() } else { out_len };
    let more_input = RESUMABLE && more_input;
    let mut c = resume.map_or(Cursor::START, |r| r.at);
    assert!(c.in_pos <= input.len() && c.out_pos <= out_len);
    let mut resume_in_block = resume.and_then(|r| r.in_block);
    let mut resume_stored = resume.map_or(0, |r| r.stored_left);

    // Finish a match the output cut off last time.
    if let Some(r) = resume.filter(|r| r.match_left > 0) {
        let (left, offset) = (usize::from(r.match_left), usize::from(r.match_offset));
        if offset > c.out_pos {
            return Err(BadData);
        }
        let n = left.min(out_len - c.out_pos);
        if WRITE {
            copy_match_slow(output, c.out_pos, offset, n);
        }
        c.out_pos += n;
        if n < left {
            return Ok(Status::Full(Resume {
                at: c,
                match_left: (left - n) as u16,
                ..r.clone()
            }));
        }
    }

    // Returns a resume point at the cursor `$at`, at the start of the
    // current symbol (or, with `in_block` None, the current block).
    macro_rules! pause {
        ($at:expr, $in_block:expr, $need_input:expr) => {
            return Ok(Status::Full(Resume::new($at, $in_block, $need_input)))
        };
    }

    // Pauses at `$at` when the output is full. Nothing of that symbol or
    // block may have been written yet. If bits came from past the end of the
    // input, it is truncated instead.
    macro_rules! full {
        ($at:expr, $in_block:expr) => {{
            if c.consumed_overread() {
                truncated!();
            }
            pause!($at, $in_block, false)
        }};
    }

    // The last symbol or block start, for pausing when more input is
    // needed: decoding past the end of `input` read implicit zero bytes,
    // which may stand in for input yet to come.
    let mut last = (c, resume_in_block);

    // Out of input: with more to come, pause at the last snapshot.
    macro_rules! truncated {
        () => {{
            if more_input {
                pause!(last.0, last.1, true);
            }
            return Err(Truncated);
        }};
    }

    // An error that consumed bits from past the end of `input` may be down
    // to the implicit zero bytes, so it counts as truncation, as zlib only
    // decides once it has the bits. With more input to come, a real error
    // comes back after resuming.
    macro_rules! bad {
        () => {{
            if c.consumed_overread() {
                truncated!();
            }
            return Err(BadData);
        }};
    }

    // Refills to at least CONSUMABLE_NBITS consumable bits, reading zeroes
    // past the end of the input.
    macro_rules! refill_bits {
        () => {
            if let Some(word) = input.get(c.in_pos..c.in_pos + WORDBYTES) {
                let held = c
                    .bits
                    .refill(BitBuf::from_le_bytes(word.try_into().unwrap()));
                c.in_pos += WORDBYTES - 1 - held;
            } else {
                while c.bits.avail() < CONSUMABLE_NBITS {
                    if let Some(&b) = input.get(c.in_pos) {
                        c.bits.buf |= (b as BitBuf) << c.bits.avail();
                        c.in_pos += 1;
                    } else {
                        c.overread += 1;
                        if c.overread > WORDBYTES {
                            bad!();
                        }
                    }
                    c.bits.left = c.bits.left.wrapping_add(8);
                }
            }
        };
    }

    loop {
        // Start of a block. With more input to come, the previous block may
        // have ended in bits that aren't there yet.
        if more_input && c.consumed_overread() {
            pause!(last.0, last.1, true);
        }
        last = (c, resume_in_block);
        let is_final_block;
        // A stored block's bytes still to copy, if short of input or room.
        let mut stored = None;
        if let Some(f) = resume_in_block.take() {
            // Resuming inside a block: a stored one, or a Huffman one whose
            // tables are already built.
            is_final_block = f;
            if resume_stored > 0 {
                stored = Some(usize::from(core::mem::take(&mut resume_stored)));
            }
        } else {
            const _: () = assert!(can_consume(1 + 2 + 5 + 5 + 4));
            refill_bits!();

            is_final_block = c.bits.buf & 1 != 0;
            let block_type = (c.bits.buf >> 1) & bitmask(2);

            if block_type == DEFLATE_BLOCKTYPE_DYNAMIC_HUFFMAN {
                let num_litlen_syms = 257 + ((c.bits.buf >> 3) & bitmask(5)) as usize;
                let num_offset_syms = 1 + ((c.bits.buf >> 8) & bitmask(5)) as usize;
                let num_explicit_precode_lens = 4 + ((c.bits.buf >> 13) & bitmask(4)) as usize;
                c.bits.consume(17);

                // Litlen symbols 286 and 287 and offset symbols 30 and 31
                // are invalid, so they can't have codewords. libdeflate
                // allows them here; zlib rejects them.
                if num_litlen_syms > 286 || num_offset_syms > 30 {
                    bad!();
                }

                // Read the precode codeword lengths.
                let (explicit, implicit) =
                    PRECODE_LENS_PERMUTATION.split_at(num_explicit_precode_lens);
                for &sym in explicit {
                    if c.bits.avail() < 3 {
                        refill_bits!();
                    }
                    t.precode_lens[sym as usize] = c.bits.peek(3) as u8;
                    c.bits.consume(3);
                }
                for &sym in implicit {
                    t.precode_lens[sym as usize] = 0;
                }

                if !t.build_precode() {
                    bad!();
                }

                // Decode the litlen and offset codeword lengths.
                let num_lens = num_litlen_syms + num_offset_syms;
                let lens = &mut t.lens;
                let mut i = 0;
                while i < num_lens {
                    if c.bits.avail() < MAX_PRE_CODEWORD_LEN + 7 {
                        refill_bits!();
                    }

                    // The precode table has no subtables.
                    const _: () = assert!(PRECODE_TABLEBITS == MAX_PRE_CODEWORD_LEN);
                    let entry = t.precode[c.bits.peek(MAX_PRE_CODEWORD_LEN)];
                    c.bits.consume_entry(entry);
                    let presym = entry >> 16;

                    if presym < 16 {
                        // Explicit codeword length.
                        lens[i] = presym as u8;
                        i += 1;
                    } else if presym == 16 {
                        // Repeat the previous length 3 - 6 times. `lens` has room
                        // for the worst-case overrun, so always write 6.
                        let rep_count = 3 + c.bits.peek(2);
                        c.bits.consume(2);
                        // Only after the repeat count, as zlib, so that a
                        // stream cut off before it is truncated.
                        if i == 0 {
                            bad!();
                        }
                        let rep_val = lens[i - 1];
                        lens[i..i + 6].fill(rep_val);
                        i += rep_count;
                    } else if presym == 17 {
                        // Repeat zero 3 - 10 times.
                        let rep_count = 3 + c.bits.peek(3);
                        c.bits.consume(3);
                        lens[i..i + 10].fill(0);
                        i += rep_count;
                    } else {
                        // Repeat zero 11 - 138 times.
                        let rep_count = 11 + c.bits.peek(7);
                        c.bits.consume(7);
                        lens[i..i + rep_count].fill(0);
                        i += rep_count;
                    }
                }

                // Unnecessary, but checked for consistency with zlib.
                if i != num_lens {
                    bad!();
                }

                // A block that can't end. zlib rejects it here; libdeflate
                // (and the litlen table, whose missing codewords are
                // invalid) when it runs out of input or output.
                if lens[256] == 0 {
                    bad!();
                }

                if !t.build_dynamic(num_litlen_syms, num_offset_syms) {
                    bad!();
                }
            } else if block_type == DEFLATE_BLOCKTYPE_UNCOMPRESSED {
                // Uncompressed block: align to the next byte boundary as if
                // reading a byte at a time.
                c.bits.consume(3);
                if c.consumed_overread() {
                    bad!();
                }
                c.align_to_byte();

                let Some(header) = input.get(c.in_pos..c.in_pos + 4) else {
                    truncated!();
                };
                let len = u16::from_le_bytes([header[0], header[1]]);
                let nlen = u16::from_le_bytes([header[2], header[3]]);
                if len != !nlen {
                    bad!();
                }
                let len = len as usize;
                let data = input.get(c.in_pos + 4..c.in_pos + 4 + len);
                match data {
                    Some(data) if len <= out_len - c.out_pos => {
                        if WRITE {
                            output[c.out_pos..c.out_pos + len].copy_from_slice(data);
                        }
                        c.in_pos += 4 + len;
                        c.out_pos += len;

                        if is_final_block {
                            break;
                        }
                        continue;
                    }
                    // Short of input or room: copied below.
                    _ => {
                        c.in_pos += 4;
                        stored = Some(len);
                    }
                }
            } else {
                if block_type != DEFLATE_BLOCKTYPE_STATIC_HUFFMAN {
                    bad!();
                }
                c.bits.consume(3);

                t.load_static();
            }
        }

        if let Some(left) = stored {
            // Copy what fits, pausing inside the block if that isn't all.
            let n = left.min(input.len() - c.in_pos).min(out_len - c.out_pos);
            if WRITE {
                output[c.out_pos..c.out_pos + n].copy_from_slice(&input[c.in_pos..c.in_pos + n]);
            }
            c.in_pos += n;
            c.out_pos += n;
            if n < left {
                // Out of input is truncation even when out of room too, as
                // zlib.
                if !more_input && c.in_pos == input.len() {
                    return Err(Truncated);
                }
                // Pause inside the block, with `left - n` bytes of it to go.
                return Ok(Status::Full(Resume {
                    stored_left: (left - n) as u16,
                    ..Resume::new(c, Some(is_final_block), c.out_pos < out_len)
                }));
            }
            if is_final_block {
                break;
            }
            continue;
        }

        'block_done: {
            let block_start = c.in_pos;
            let mut which = Loop::Symbols;
            // The main symbol loop's table must be of the full width. A
            // narrower one (a small code's) is widened only here, so that
            // small streams, which never get this far, don't pay for it.
            if !(WRITE && out_len - c.out_pos < FASTLOOP_MAX_BYTES_WRITTEN)
                && input.len() - c.in_pos >= FASTLOOP_IN_WINDOW
            {
                t.widen_litlen();
                if t.use_steps(t.block_input + input.len() - c.in_pos) {
                    which = Loop::Steps;
                }
            }
            // The fastloop, while the input and output are far from their
            // ends. Every variant of this function calls the same compiled
            // copy of it.
            let mut s = FastState::new(input, output, out_len, &c);
            // Near the end of the output, carry on in (or go straight to)
            // the tail variant, which checks that each match fits instead.
            let near_end =
                |s: &FastState<'_>| WRITE && s.out_len - s.out_pos < FASTLOOP_MAX_BYTES_WRITTEN;
            let mut exit = FastExit::Margin;
            if !near_end(&s) {
                exit = fastloop(t, &mut s, which);
            }
            if matches!(exit, FastExit::Margin) && near_end(&s) {
                exit = fastloop(t, &mut s, Loop::Tail);
            }
            s.finish(&mut c);
            t.block_input += c.in_pos - block_start;
            match exit {
                FastExit::EndOfBlock => break 'block_done,
                FastExit::BadData => bad!(),
                FastExit::Margin | FastExit::Other => {}
            }

            // The generic loop, for when the input or output is near its end.
            // Not usually performance-critical.
            // The litlen main table's mask: the table can't change in the block.
            let litlen_mask = t.litlen_mask();

            loop {
                if more_input && c.consumed_overread() {
                    pause!(last.0, last.1, true);
                }
                let symbol_start = c;
                if RESUMABLE {
                    last = (c, Some(is_final_block));
                }
                refill_bits!();
                let mut entry = t.litlen[c.bits.buf & litlen_mask];
                let mut saved_bitbuf = c.bits.buf;
                c.bits.consume_entry(entry);
                // Literal entries keep the literal in the bits that would
                // hold the subtable pointer flag.
                if entry & (HUFFDEC_LITERAL | HUFFDEC_SUBTABLE_POINTER) == HUFFDEC_SUBTABLE_POINTER
                {
                    entry = t.litlen[c.bits.subtable_index(entry)];
                    saved_bitbuf = c.bits.buf;
                    c.bits.consume_entry(entry);
                }
                if entry & HUFFDEC_LITERAL != 0 {
                    if c.out_pos == out_len {
                        full!(symbol_start, Some(is_final_block));
                    }
                    if WRITE {
                        output[c.out_pos] = (entry >> 8) as u8;
                    }
                    c.out_pos += 1;
                    continue;
                }
                if entry & HUFFDEC_END_OF_BLOCK != 0 {
                    if entry & HUFFDEC_INVALID != 0 {
                        bad!();
                    }
                    break 'block_done;
                }
                let length = entry_value(entry, saved_bitbuf);

                if !can_consume(LENGTH_MAXBITS + OFFSET_MAXBITS) {
                    refill_bits!();
                }
                entry = t.offset[c.bits.peek(OFFSET_TABLEBITS)];
                if entry & HUFFDEC_EXCEPTIONAL != 0 {
                    c.bits.consume(OFFSET_TABLEBITS);
                    entry = t.offset[c.bits.subtable_index(entry)];
                    if !can_consume(OFFSET_MAXBITS) {
                        refill_bits!();
                    }
                }
                let offset = entry_value(entry, c.bits.buf);
                c.bits.consume_entry(entry);

                // As zlib: an invalid offset symbol (offset 0) is bad data
                // even with no room for the match, an offset that reaches
                // too far back only if some of the match fits.
                if offset == 0 {
                    bad!();
                }
                let room = out_len - c.out_pos;
                if room == 0 {
                    full!(symbol_start, Some(is_final_block));
                }
                if bad_offset::<WRITE>(offset, c.out_pos) {
                    bad!();
                }
                if length > room {
                    // Copy what fits; the rest goes next call.
                    if c.consumed_overread() {
                        truncated!();
                    }
                    if WRITE {
                        copy_match_slow(output, c.out_pos, offset, room);
                    }
                    c.out_pos += room;
                    return Ok(Status::Full(Resume {
                        match_left: (length - room) as u16,
                        match_offset: offset as u16,
                        ..Resume::new(c, Some(is_final_block), false)
                    }));
                }
                if WRITE {
                    copy_match_slow(output, c.out_pos, offset, length);
                }
                c.out_pos += length;
            }
        }

        // Finished a block.
        if is_final_block {
            break;
        }
    }

    // That was the last block. If any implicit zero bytes were consumed (not
    // just refilled) before the end of the stream, the data is bad (or, with
    // more input to come, incomplete). Otherwise don't count bytes that were
    // refilled but not consumed.
    if c.consumed_overread() {
        bad!();
    }
    c.align_to_byte();
    Ok(Status::Done(c.in_pos, c.out_pos))
}
