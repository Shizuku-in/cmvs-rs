//! Cumulative VM timers and an independent stopwatch.
//!
//! [`VmTimers`] consumes elapsed milliseconds when a VM run begins. Hosts using
//! [`crate::runtime::Runtime`] pass frame time to its `advance_frame` or
//! `advance_playback` method once per frame.

// Ten cumulative VM timers at engine +14748 (snapshot record 0x109), and the
// independent 0x200e/0x200f stopwatch at +0x4160.
use crate::{vm::bytecode::DecodeError, vm::dispatch::Call};

pub const TIMER_SLOTS: usize = 10;

#[derive(Debug, Default)]
pub struct VmTimers {
    values: [u32; TIMER_SLOTS],
    clock: u32,
    /// The delta of the current frame (0x140007ed0: frame time minus the previous one).
    delta: u32,
    marked_at: u32,
}
impl VmTimers {
    /// RESET's 0x140008cb0 restarts frame measurement, preserving VM timer slots.
    pub(crate) fn reset_frame_delta(&mut self) {
        self.delta = 0;
    }
    pub fn values(&self) -> &[u32; TIMER_SLOTS] {
        &self.values
    }
    /// Record 0x109 restore: the reader copies +14748..+14788 verbatim.
    pub(crate) fn restore_values(&mut self, values: [u32; TIMER_SLOTS]) {
        self.values = values;
    }
    /// Wrapping millisecond engine clock.
    // Corresponds to 0x140008bc0.
    pub fn clock(&self) -> u32 {
        self.clock
    }
    pub fn delta_ms(&self) -> u32 {
        self.delta
    }
    /// Advances the clock and all timer slots by `delta_ms` once at the start of a VM frame run.
    ///
    /// Cooperative execution slices within the same frame must not call this again.
    // Original VM run entry: 0x140067930 (before callback dispatch and instructions).
    pub fn begin_run(&mut self, delta_ms: u32) {
        self.clock = self.clock.wrapping_add(delta_ms);
        self.delta = delta_ms;
        for value in &mut self.values {
            *value = value.wrapping_add(delta_ms);
        }
    }

    pub(crate) fn handle(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let command = call.command;
        // Inline 0x140082437 / 0x14008244d: system result 0 = the frame time (0x140007eb0)
        // or the frame delta (0x140007ed0), here the explicit research clock; 0x4000.
        if matches!(command, 0x07..=0x09) {
            call.complete(0x4000)?;
            let value = match command {
                // MIRANOSU 0x140075201 -> 0x140003a70: wrapping uptime in ms,
                // divided by 1000. Use the host's explicit clock for replay.
                0x07 => self.clock / 1000,
                0x08 => self.clock,
                _ => self.delta,
            };
            call.vm
                .state_mut()
                .set_system_integer(0, value)
                .expect("slot 0 exists");
            return Ok(());
        }
        // 0x1400824f0/0x140082506: no arguments, independent of the ten timer slots.
        if matches!(command, 0x0e | 0x0f) {
            call.complete(0x4000)?;
            if command == 0x0e {
                self.marked_at = self.clock;
            } else {
                call.vm
                    .state_mut()
                    .set_system_integer(0, self.clock.wrapping_sub(self.marked_at))
                    .expect("slot 0 exists");
            }
            return Ok(());
        }
        let slot = call.argument(4, "timer slot")? as usize;
        let value = *self
            .values
            .get(slot)
            .ok_or_else(|| call.error("timer slot outside 0..9"))?;
        call.complete(0x4004)?;
        if command == 0x0b {
            self.values[slot] = 0;
        } else {
            call.vm
                .state_mut()
                .set_system_integer(0, value)
                .expect("slot 0 exists");
        }
        Ok(())
    }
}
