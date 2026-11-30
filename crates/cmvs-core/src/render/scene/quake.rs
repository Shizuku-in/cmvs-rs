//! Engine +4624 screen quake (0x28-byte object, constructor 0x1400522b0); addresses refer to
//! the documented binary hash. The render pass 0x140015da0 advances it once per frame after
//! queuing everything and frees it when 0x140052380 reports the end; the draw pass
//! 0x140015fc0 offsets queue items through 0x1400526b0, in back-buffer pixels (the research
//! viewport here), for objects whose +6248 bit 0x100 is set (a child uses its parent's).
use super::SceneHost;
use crate::{
    vm::bytecode::DecodeError,
    vm::dispatch::{Call, Flow},
    vm::evaluate::error,
    vm::machine::{Machine, Step},
};

/// Active screen-shake effect.
// Engine +4624 (0x28-byte object, constructor 0x1400522b0).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Quake {
    /// Packed target, direction, and waveform flags.
    ///
    /// - Low nibble: target scope (`0` every queue item, `1` slot objects only, `2` message
    ///   windows and text only).
    /// - Bits `4..=7`: direction (`0` horizontal, `0x10` vertical, `0x30` rotating corners).
    /// - Bits `8..=11`: waveform (`0` stepped, `0x100` triangle, `0x200` damped cosine).
    // +0, SP-4; waveform 0x100 is the triangle waveform from early builds.
    pub mode: u32,
    /// Peak shake amplitude in viewport pixels.
    // +4, SP-8.
    pub amplitude: i32,
    /// Step/half-cycle period in milliseconds (stepped and triangle modes), or total duration in
    /// milliseconds for damped-cosine mode.
    // +8, SP-12.
    pub period: u32,
    /// Number of steps or cosine cycles (`u32::MAX` repeats stepped and triangle quakes
    /// indefinitely).
    // +12, SP-16.
    pub count: u32,
    /// Whether quake advancement and offset application are paused.
    // +20, 0x2227.
    pub paused: bool,
    /// Unclamped accumulated elapsed time in milliseconds (stepped and triangle modes reduce
    /// modulo `period`).
    // +24.
    pub elapsed: u32,
    /// Number of completed steps or cycles.
    // +28.
    pub steps: u32,
    /// Current screen-space shake offset `[x, y]` in viewport pixels.
    // +32/+36.
    pub offset: [i32; 2],
}

/// Encoded byte length of snapshot record `0x600` for [`Quake`].
// Writer 0x1400522e0.
pub const SAVED_QUAKE: usize = 56;

impl Quake {
    /// Record 0x600: the constructor words +0..+12, then the whole 0x28-byte object.
    /// +16 is zeroed by the constructor; the inspected triangle waveform toggles
    /// it once per period, so it equals the low bit of the completed period count.
    pub(crate) fn saved(&self) -> Vec<u8> {
        let object = [
            self.mode,
            self.amplitude as u32,
            self.period,
            self.count,
            if self.mode & 0xf00 == 0x100 {
                self.steps & 1
            } else {
                0
            },
            u32::from(self.paused),
            self.elapsed,
            self.steps,
            self.offset[0] as u32,
            self.offset[1] as u32,
        ];
        let mut out = Vec::with_capacity(SAVED_QUAKE);
        for word in object[..4].iter().chain(&object) {
            out.extend(word.to_le_bytes());
        }
        out
    }
    /// Reader: 0x1400522b0 with the first four words, then 0x140052330 copies the object.
    pub(crate) fn restore(record: &[u8]) -> Result<Self, &'static str> {
        if record.len() != SAVED_QUAKE {
            return Err("quake record has unexpected length");
        }
        let word =
            |i: usize| u32::from_le_bytes(record[16 + 4 * i..20 + 4 * i].try_into().unwrap());
        let phase = if word(0) & 0xf00 == 0x100 {
            word(7) & 1
        } else {
            0
        };
        if word(4) != phase || word(5) > 1 || word(0) & 0xf00 != 0x200 && word(2) == 0 {
            return Err("saved quake state is not modeled");
        }
        Ok(Self {
            mode: word(0),
            amplitude: word(1) as i32,
            period: word(2),
            count: word(3),
            paused: word(5) != 0,
            elapsed: word(6),
            steps: word(7),
            offset: [word(8) as i32, word(9) as i32],
        })
    }
}

impl Quake {
    /// Returns the active shake offset `[x, y]` for message windows/text (`ui == true`) or scene
    /// slot objects (`ui == false`).
    ///
    /// Returns `[0, 0]` while paused or when `mode` excludes the requested layer.
    // 0x1400526b0.
    pub fn offset(&self, ui: bool) -> [i32; 2] {
        let excluded = if ui { 1 } else { 2 };
        if self.paused || self.mode & 0xf == excluded {
            [0, 0]
        } else {
            self.offset
        }
    }

    /// 0x140052380: true once the quake ends. Paused quakes keep their time.
    fn advance(&mut self, delta: u32) -> bool {
        if self.paused {
            return false;
        }
        self.elapsed = self.elapsed.wrapping_add(delta);
        if self.mode & 0xf00 == 0x200 {
            return self.damped();
        }
        let Some(periods) = self.elapsed.checked_div(self.period) else {
            return true;
        };
        self.elapsed %= self.period;
        // Completion compares count with the step index before incrementing it.
        let first = self.steps;
        self.steps = first.wrapping_add(periods);
        let done = periods != 0 && first.saturating_add(periods - 1) > self.count;
        if self.mode & 0xf00 == 0x100 {
            self.triangle();
        } else if periods != 0 {
            let a = self.amplitude;
            let toggle = |value: i32| {
                let base = if value == 0 { a.wrapping_neg() } else { value };
                if periods & 1 != 0 {
                    base.wrapping_neg()
                } else {
                    base
                }
            };
            match self.mode & 0xf0 {
                0x00 => self.offset[0] = toggle(self.offset[0]),
                0x10 => self.offset[1] = toggle(self.offset[1]),
                0x30 => {
                    let neg = a.wrapping_neg();
                    self.offset = match self.steps.wrapping_sub(1) & 3 {
                        0 => [neg, neg],
                        1 => [a, a],
                        2 => [a, neg],
                        _ => [neg, a],
                    };
                }
                _ => {}
            }
        }
        done
    }

    /// HAROUSE 0x43b1a3 and MEMORIA 0x43e3e3: each whole period toggles +16. Since it starts at
    /// zero and steps increments in the same loop, its value is steps & 1.
    fn triangle(&mut self) {
        let value = (self.elapsed as i32)
            .wrapping_mul(self.amplitude)
            .wrapping_mul(2)
            .wrapping_div(self.period as i32);
        let twice = self.amplitude.wrapping_mul(2);
        let value = match (self.steps & 1, value < self.amplitude) {
            (0, true) => value.wrapping_neg(),
            (0, false) => value.wrapping_sub(twice),
            (_, true) => value,
            (_, false) => twice.wrapping_sub(value),
        };
        match self.mode & 0xf0 {
            0 => self.offset = [value, 0],
            0x10 => self.offset = [0, value],
            _ => {}
        }
    }

    /// The 0x200 waveform: the phase angle is (count × elapsed × 360) / duration in u32,
    /// the cosine of (angle + 90) mod 360 degrees scaled by the amplitude is truncated
    /// (0x1400089b0, f64), then damped by the remaining time with signed division.
    fn damped(&mut self) -> bool {
        let (value, done) = if self.period <= self.elapsed {
            self.steps = self.count;
            (0, true)
        } else {
            let angle = self.count.wrapping_mul(self.elapsed).wrapping_mul(360) / self.period;
            self.steps = angle / 360;
            let degrees = angle.wrapping_add(90) % 360;
            let radians = if degrees == 0 {
                0.0
            } else {
                f64::from(degrees) / 180.0 * std::f64::consts::PI
            };
            let cosine = (radians.cos() * f64::from(self.amplitude)) as i32;
            let remaining = self.period.wrapping_sub(self.elapsed) as i32;
            (
                remaining
                    .wrapping_mul(cosine)
                    .wrapping_div(self.period as i32),
                false,
            )
        };
        match self.mode & 0xf0 {
            0x00 => self.offset = [value, 0],
            0x10 => self.offset = [0, value],
            _ => {}
        }
        done
    }
}

impl SceneHost {
    pub fn quake(&self) -> Option<&Quake> {
        self.quake.as_ref()
    }

    /// The +4624 part of the render pass 0x140015da0, after the slot, text and window queues.
    pub(super) fn advance_quake(&mut self, delta: u32) {
        if self
            .quake
            .as_mut()
            .is_some_and(|quake| quake.advance(delta))
        {
            self.quake = None;
        }
    }

    pub(crate) fn handle_quake(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let (pc, command) = (call.pc, call.command);
        if command == 0x20c {
            // 0x14007ad00: system result 0 = a quake exists and is paused (+20,
            // 0x140052370); 0x4000.
            let paused = self.quake.as_ref().is_some_and(|q| q.paused);
            call.complete(0x4000)?;
            call.vm
                .state_mut()
                .set_system_integer(0, u32::from(paused))
                .expect("slot 0 exists");
            return Ok(());
        }
        let op = command + 0x2000;
        match command {
            0x225 => {
                let (mode, amplitude, period, count) = (
                    call.argument(4, "mode")?,
                    call.argument(8, "amplitude")?,
                    call.argument(12, "period")?,
                    call.argument(16, "count")?,
                );
                // cmvs-20070119 0x42b9d0 runs the triangle wave for every nonzero waveform
                // nibble; other directions leave the offset. Stored as 0x100 here.
                let mode = if self.config.allow_legacy_triangle_quake && mode & 0xf00 != 0 {
                    mode & !0xf00 | 0x100
                } else {
                    mode
                };
                match mode & 0xf00 {
                    0 | 0x100 if period == 0 => {
                        return Err(error(
                            pc,
                            op,
                            "step and triangle quakes need a nonzero period",
                        ));
                    }
                    0x100 if self.config.allow_legacy_triangle_quake => {}
                    0x100
                        if self.config.allow_triangle_quake && matches!(mode & 0xf0, 0 | 0x10) => {}
                    0x200 => {}
                    0 if mode & 0xf0 == 0x20 => {
                        return Err(error(
                            pc,
                            op,
                            "random quake shares the unmodeled CRT rand state",
                        ));
                    }
                    0 => {}
                    _ => return Err(error(pc, op, "quake waveform not used by this title")),
                }
                call.complete(0x4010)?;
                self.quake = Some(Quake {
                    mode,
                    amplitude: amplitude as i32,
                    period,
                    count,
                    paused: false,
                    elapsed: 0,
                    steps: 0,
                    offset: [0, 0],
                });
            }
            0x226 => {
                call.complete(0x4000)?;
                let left = self.quake.as_ref().map_or(u32::MAX, |quake| {
                    if quake.count == u32::MAX {
                        u32::MAX
                    } else {
                        quake.count.wrapping_sub(quake.steps)
                    }
                });
                call.vm
                    .state_mut()
                    .set_system_integer(0, left)
                    .expect("slot 0 exists");
            }
            0x227 => {
                let paused = call.argument(4, "paused")? != 0;
                call.complete(0x4004)?;
                if let Some(quake) = &mut self.quake {
                    quake.paused = paused;
                }
            }
            _ => {
                call.complete(0x4000)?;
                self.quake = None;
            }
        }
        Ok(())
    }

    /// Handles a pending quake-wait system call (`0x2228`) on `vm`, returning `Ok(None)` if
    /// another or no system call is pending.
    ///
    /// When no quake is active, sets system result `0` to `1` and completes immediately. When a
    /// quake is active, a nonzero wait argument yields with system result `0` set to `0` until
    /// frame updates end the quake (no input skips this wait), while a zero argument cancels the
    /// quake immediately and sets system result `0` to `1`.
    // 0x2228 / 0x14007ad50: without a quake -> result 0 = 1 and 0x4004; with one, SP-4 nonzero
    // waits (result 0, 0xa000) until the render pass frees it, and SP-4 zero frees it at once
    // (result 1, 0xc004).
    pub fn try_wait_quake(&mut self, vm: &mut Machine) -> Result<Option<Step>, DecodeError> {
        let Some((pc, 0x228)) = vm.pending_system() else {
            return Ok(None);
        };
        self.handle_wait_quake(&mut Call::new(vm, pc, 0x228))
            .map(|flow| Some(flow.wait_step()))
    }

    pub(crate) fn handle_wait_quake(&mut self, call: &mut Call<'_>) -> Result<Flow, DecodeError> {
        let wait = call.argument(4, "wait")? != 0;
        let (flow, result) = match &self.quake {
            None => (call.finish(0x4004)?, 1),
            Some(_) if wait => (call.wait(4)?, 0),
            Some(_) => {
                let flow = call.finish(0xc004)?;
                self.quake = None;
                (flow, 1)
            }
        };
        call.vm
            .state_mut()
            .set_system_integer(0, result)
            .expect("slot 0 exists");
        Ok(flow)
    }
}

#[cfg(test)]
mod triangle_tests {
    use super::*;
    fn quake() -> Quake {
        Quake {
            mode: 0x102,
            amplitude: 24,
            period: 80,
            count: 3,
            paused: false,
            elapsed: 0,
            steps: 0,
            offset: [0, 0],
        }
    }
    #[test]
    fn only_damped_quakes_can_restore_with_zero_period() {
        let mut q = quake();
        q.period = 0;
        for mode in [0, 0x100, 0x200] {
            q.mode = mode;
            assert_eq!(Quake::restore(&q.saved()).is_ok(), mode == 0x200);
            assert!(q.advance(0));
        }
    }
    #[test]
    fn triangle_cycles_preserve_phase_through_pause_save_and_restore() {
        let mut q = quake();
        let mut offsets = Vec::new();
        for _ in 0..5 {
            assert!(!q.advance(20));
            offsets.push(q.offset[0]);
        }
        assert_eq!(offsets, [-12, -24, -12, 0, 12]);
        let record = q.saved();
        assert_eq!(u32::from_le_bytes(record[32..36].try_into().unwrap()), 1);
        let mut restored = Quake::restore(&record).unwrap();
        restored.paused = true;
        let before = restored.clone();
        assert!(!restored.advance(100));
        assert_eq!(restored, before);
        restored.paused = false;
        for _ in 0..14 {
            assert_eq!(q.advance(20), restored.advance(20));
            assert_eq!(q, restored);
        }
        assert!(q.advance(20));
        assert!(restored.advance(20));
        assert_eq!(q.steps, 5);
        let mut invalid = record;
        invalid[32..36].copy_from_slice(&0u32.to_le_bytes());
        assert!(Quake::restore(&invalid).is_err());
    }
    #[test]
    fn triangle_counts_all_elapsed_periods_and_never_finishes_an_endless_quake() {
        let mut q = quake();
        q.mode = 0x110;
        q.count = u32::MAX;
        assert!(!q.advance(260));
        assert_eq!((q.steps, q.elapsed, q.offset), (3, 20, [0, 12]));
        assert_eq!(Quake::restore(&q.saved()).unwrap(), q);
    }
}
