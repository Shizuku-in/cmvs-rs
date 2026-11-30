//! Cooperative VM slices share one input sample and one frame completion.
use super::{Runtime, RuntimeEvent};
use crate::host::input::ActionInput;
use std::error::Error;
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
use std::time::{Duration, Instant};

/// A host slice limit, retained across device-service retries within that slice.
pub struct FrameBudget {
    remaining: usize,
    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    deadline: Option<Instant>,
}
impl FrameBudget {
    pub fn steps(steps: usize) -> Self {
        Self {
            remaining: steps,
            #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
            deadline: None,
        }
    }
    /// Limit a slice by the platform monotonic clock. Bare WebAssembly hosts use step budgets.
    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    pub fn time(duration: Duration) -> Self {
        Self {
            remaining: usize::MAX,
            deadline: Instant::now().checked_add(duration),
        }
    }
    fn grant(&self, cap: usize) -> usize {
        let cap = cap.min(self.remaining);
        #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
        if let Some(end) = self.deadline {
            return if Instant::now() < end { cap.min(16) } else { 0 };
        }
        cap
    }
}

/// A yield still needs [`FrameDriver::finish_frame`] before scene composition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameOutcome {
    BudgetExhausted,
    Yield,
    Inactive,
    Stopped(RuntimeEvent),
}

/// Window-independent frame sequencing. Hosts retain clocks and device services.
#[derive(Default)]
pub struct FrameDriver {
    sampled: bool,
    yielded: bool,
    ready: bool,
    delta: Option<u32>,
}
impl FrameDriver {
    pub fn needs_input(&self) -> bool {
        !self.sampled && !self.yielded
    }
    /// Only completed live state may be composed again, including on resize.
    pub fn ready(&self) -> bool {
        self.ready
    }
    pub fn sample_input(&mut self, input: &mut ActionInput, sample: impl FnOnce(&mut ActionInput)) {
        if self.needs_input() {
            sample(input);
            self.sampled = true;
        }
    }
    /// Save an embedding host's frame delta once, across all budget slices.
    /// Hosts measuring elapsed time at yield can instead pass it to `finish_frame`.
    pub fn latch_delta(&mut self, delta_ms: u32) {
        self.delta.get_or_insert(delta_ms);
    }
    /// Discard paused time and allow fresh input after a focus/lifecycle transition.
    /// This does not make partially executed scene state safe to draw.
    pub fn suspend(&mut self) {
        self.sampled = false;
        self.delta = None;
    }
    /// Run until yield, inactivity, a stop (including [`RuntimeEvent::DeviceFramePending`]),
    /// or the host budget. The step hook may service devices and diagnostics; both
    /// `Stopped(RuntimeEvent::DeviceFramePending)` and errors retain the current input and
    /// delta so an asynchronous device request can resume the pending instruction.
    pub fn run_slice<E>(
        &mut self,
        runtime: &mut Runtime,
        budget: &mut FrameBudget,
        mut step: impl FnMut(&mut Runtime) -> Result<RuntimeEvent, E>,
    ) -> Result<FrameOutcome, E> {
        self.run_slice_batched(runtime, budget, |rt, _| (1, step(rt)))
    }

    /// Batched variant of [`Self::run_slice`] that runs VM instructions in tight bursts
    /// (up to 16 steps per deadline check, or 64 steps under a pure step budget) while
    /// preserving exact step, deadline, and readiness accounting. The hook returns the
    /// number of attempted steps in `1..=grant` (including a failing step) and ends
    /// its burst after host work.
    pub fn run_slice_batched<E>(
        &mut self,
        runtime: &mut Runtime,
        budget: &mut FrameBudget,
        mut step_batch: impl FnMut(&mut Runtime, usize) -> (usize, Result<RuntimeEvent, E>),
    ) -> Result<FrameOutcome, E> {
        if self.yielded {
            return Ok(FrameOutcome::Yield);
        }
        loop {
            let grant = budget.grant(64);
            if grant == 0 {
                return Ok(FrameOutcome::BudgetExhausted);
            }
            let was_ready = self.ready;
            self.ready = false;
            let (used, event) = step_batch(runtime, grant);
            assert!((1..=grant).contains(&used), "invalid batch step count");
            budget.remaining -= used;
            match event? {
                RuntimeEvent::Progress | RuntimeEvent::SnapshotCaptured => {}
                RuntimeEvent::Yield => {
                    self.yielded = true;
                    return Ok(FrameOutcome::Yield);
                }
                RuntimeEvent::Inactive => {
                    if used <= 1 {
                        self.ready = was_ready;
                    }
                    self.suspend();
                    return Ok(FrameOutcome::Inactive);
                }
                event => return Ok(FrameOutcome::Stopped(event)),
            }
        }
    }

    /// Convenience batched slice driving [`Runtime::tick_batch`] directly against `backend`.
    pub fn run_slice_backend(
        &mut self,
        runtime: &mut Runtime,
        budget: &mut FrameBudget,
        backend: &mut impl super::PlatformBackend,
    ) -> Result<FrameOutcome, super::RuntimeError> {
        self.run_slice_batched(runtime, budget, |rt, n| rt.tick_batch(n, backend))
    }
    /// Advance playback exactly once after yield. A latched delta takes precedence
    /// over the host's elapsed time. Returns whether a new frame was completed.
    pub fn finish_frame(
        &mut self,
        runtime: &mut Runtime,
        delta_ms: u32,
    ) -> Result<bool, Box<dyn Error + Send + Sync>> {
        if !self.yielded {
            return Ok(false);
        }
        // A failed update must not be retried against partially advanced state.
        self.yielded = false;
        runtime.advance_playback(self.delta.take().unwrap_or(delta_ms))?;
        self.sampled = false;
        self.ready = true;
        Ok(true)
    }
    /// A modal host can discard a yielded frame while keeping its previous canvas.
    pub fn skip_frame(&mut self) {
        self.yielded = false;
        self.ready = false;
        self.suspend();
    }
}

#[cfg(all(test, not(all(target_family = "wasm", target_os = "unknown"))))]
mod tests {
    use super::*;

    #[test]
    fn timed_grants_recheck_deadline_after_a_partial_batch() {
        let mut budget = FrameBudget::time(Duration::from_secs(60));
        assert_eq!(budget.grant(64), 16);
        budget.remaining -= 1;
        budget.deadline = Some(Instant::now());
        assert_eq!(budget.grant(64), 0);
        assert_eq!(budget.grant(1), 0);
    }
}
