//! What the machine gives this process, read when asked: the memory it can still use, the
//! stack the running thread has left, and the CPU time another process has used.
//!
//! Every guard against hostile input sizes itself from these instead of from a fixed number,
//! so a big document fits a big machine and a decompression or nesting bomb fails cleanly,
//! saying what it needed and what there was, before it exhausts memory or overflows the stack.
//! This is a crate of its own because the codecs, the rasterizer and the PDF core, which share
//! no other crate, all guard their allocations and recursion with it.

pub mod exhaustion;
pub mod file;
pub mod memory;
pub mod process;
pub mod stack;
