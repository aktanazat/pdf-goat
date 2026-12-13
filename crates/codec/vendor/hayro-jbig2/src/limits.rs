//! Storage for intermediate images, sized from the memory the machine has available, and the
//! end of entropy-driven loops that could otherwise run forever.

use std::collections::HashSet;
use std::hash::{DefaultHasher, Hasher};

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
        state: impl FnOnce(&mut DefaultHasher),
    ) -> Result<()> {
        if progressed || !exhausted {
            self.0.clear();
            return Ok(());
        }
        let mut hasher = DefaultHasher::new();
        state(&mut hasher);
        if self.0.insert(hasher.finish()) {
            Ok(())
        } else {
            Err(ParseError::UnexpectedEof.into())
        }
    }
}
