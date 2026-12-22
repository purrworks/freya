//! Replaceable process execution backend seam.

use super::error::ProcessError;
use super::plan::ProcessPlan;
use super::request::ProcessOutput;

/// Replaceable process runner backend.
///
/// The default [`CommandProcessRunner`](super::CommandProcessRunner) spawns
/// the resolved executable with `std::process::Command`, captures bounded
/// stdout/stderr, enforces the deadline and cancellation token by killing the
/// direct child and reaping it with `wait`, and returns structured errors. A
/// host composition may inject another implementation through
/// [`ProcessAdapter::with_runner`](super::ProcessAdapter::with_runner); it must
/// honor every bound in the [`ProcessPlan`] and terminate and reap its child on
/// deadline, cancellation and output quota exhaustion before returning.
pub trait ProcessRunner: Send + Sync {
    /// Runs one validated, authorized and bounded process plan to completion.
    ///
    /// # Errors
    ///
    /// Returns stable structured process errors for spawn, I/O, timeout,
    /// cancellation and output quota failures.
    fn run(&self, plan: &ProcessPlan) -> Result<ProcessOutput, ProcessError>;
}
