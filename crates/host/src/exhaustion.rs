//! Guards that refused: every refusal of the stack or memory guard, and of any bound derived
//! from the input, is noted on the thread that asked, so work that recovers from one locally
//! (reading an object as missing, painting a stand-in) still cannot finish as if nothing
//! happened. A run takes a [`Mark`] when it starts and asks it at the end whether anything it
//! did ran out.

use std::cell::{Cell, RefCell};
use std::fmt::{self, Write};

thread_local! {
    static REFUSALS: Cell<u64> = const { Cell::new(0) };
    static LAST: RefCell<String> = const { RefCell::new(String::new()) };
}

/// Notes that a guard refused `what` on this thread.
pub fn note(what: &dyn fmt::Display) {
    REFUSALS.with(|count| count.set(count.get() + 1));
    LAST.with(|last| {
        let mut last = last.borrow_mut();
        last.clear();
        let _ = write!(last, "{what}");
    });
}

/// Where this thread's record of refusals stood when [`mark`] was called.
#[derive(Clone, Copy, Debug)]
pub struct Mark(u64);

/// The point to ask [`Mark::since`] about later.
pub fn mark() -> Mark {
    Mark(REFUSALS.with(Cell::get))
}

impl Mark {
    /// What the last guard refused on this thread since the mark, if one did: `nested deeper
    /// than the thread's stack holds`, or `needs 2.0 GiB of memory and 1.1 GiB is available`.
    pub fn since(self) -> Option<String> {
        (REFUSALS.with(Cell::get) != self.0).then(|| LAST.with(|last| last.borrow().clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_after_the_mark_is_seen_and_one_before_it_is_not() {
        note(&"before");
        let mark = mark();
        assert_eq!(mark.since(), None);
        note(&"needs more");
        assert_eq!(mark.since().as_deref(), Some("needs more"));
        let later = super::mark();
        assert_eq!(later.since(), None);
    }

    #[test]
    fn a_refused_memory_claim_is_noted() {
        let mark = mark();
        let too_much = crate::memory::installed().saturating_add(1);
        let _ = crate::memory::check(too_much);
        let seen = mark.since().expect("the refusal is noted");
        assert!(seen.contains("needs"), "{seen}");
    }
}
