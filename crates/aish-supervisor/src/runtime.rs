//! The resident runtime: a pass loop and the worker tasks behind it.
//!
//! The supervisor is a state machine with no clock; this module gives it one.
//! Two layers, deliberately separate:
//!
//! * **pass** (synchronous, serial): drain the effect queue, hand each effect to
//!   the executor, and let the engine advance. Never blocks on a worker.
//! * **worker** (asynchronous, one task per ticket): owns its own
//!   [`aish_llm::LlmSession`] and reports back when it ends.
//!
//! The split is what makes the supervisor usable while work is in flight: a
//! slow worker cannot stall the pass that would start the next one, and a
//! crashed worker cannot leave a slot held.

mod dispatch;
mod pass;
mod queue;
#[cfg(test)]
mod tests;
mod types;

pub use crate::worker_channel::WorkerControl;
pub use pass::*;
pub use types::*;
