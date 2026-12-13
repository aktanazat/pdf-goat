//! Storage for intermediate images, sized from the memory the machine has available, and the
//! end of entropy-driven loops that could otherwise run forever.

use std::collections::HashSet;
use std::hash::Hasher;

use crate::arithmetic_decoder::ArithmeticDecoderContext;

use crate::error::{OverflowError, ParseError, Result};

/// Fails unless a `width` x `height` bitmap fits the memory available, before it is decoded.
/// Regions can legally extend beyond the page and are clipped when combined.
pub(crate) fn check_dimensions(width: u32, height: u32) -> Result<()> {
    charge_bits(u64::from(width) * u64::from(height))
}

/// Fails unless `bits` of storage, padding and auxiliary buffers included, fit the memory
/// available, before they are allocated.
pub(crate) fn charge_bits(bits: u64) -> Result<()> {
    pdf_host::memory::check(bits.div_ceil(8))
        .map_err(|shortfall| OverflowError::Memory(shortfall).into())
}

/// The states an entropy-driven loop was in at iterations that decoded nothing after its
/// arithmetic decoder had read all its data. Fed only the 0xFF bytes the coder is extended
/// with, a decoder back in a state it was in decodes the same nothing forever: that is a loop
/// that never ends, and the stream is broken. Progress forgets the states seen.
#[derive(Default)]
pub(crate) struct Stalls(HashSet<u64>);

impl Stalls {
    /// Notes one iteration of the loop. `state` feeds everything that decides what it decodes
    /// next: the decoder's registers, its contexts and the loop's own variables.
    pub(crate) fn note(
        &mut self,
        progressed: bool,
        exhausted: bool,
        state: impl FnOnce(&mut StateHasher),
    ) -> Result<()> {
        if progressed || !exhausted {
            self.0.clear();
            return Ok(());
        }
        let mut hasher = StateHasher(0);
        state(&mut hasher);
        if self.0.insert(hasher.finish()) {
            Ok(())
        } else {
            Err(ParseError::UnexpectedEof.into())
        }
    }
}

/// A fast hash of a decoder's state, which is mostly context memory: thousands of bytes taken
/// eight at a time at every iteration once the data has run out.
pub(crate) struct StateHasher(u64);

impl Hasher for StateHasher {
    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut word = [0; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            self.write_u64(u64::from_le_bytes(word));
        }
    }

    fn write_u64(&mut self, word: u64) {
        self.0 = (self.0 ^ word)
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .rotate_left(29);
    }

    fn finish(&self) -> u64 {
        // The splitmix64 finalizer, so close states land far apart.
        let mut h = self.0;
        h = (h ^ (h >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        h = (h ^ (h >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        h ^ (h >> 31)
    }
}

/// Feeds `contexts` to `state` eight at a time.
pub(crate) fn hash_contexts(contexts: &[ArithmeticDecoderContext], state: &mut impl Hasher) {
    for chunk in contexts.chunks(8) {
        let word = chunk.iter().fold(0_u64, |word, context| {
            (word << 8) | u64::from(context.bits())
        });
        state.write_u64(word);
    }
}
