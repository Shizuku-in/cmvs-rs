//! Engine +4640 strip wipe (0x40-byte object, constructor 0x140052700, layout 0x140052740);
//! addresses refer to the documented binary hash. The strips are solid-color objects in the
//! +6152 attached list of an owned 0x14003a3c0 object (+56), with a 20-byte record each in
//! the +40 table. The frame update 0x140015900 runs 0x140052e20 after the fade (+4616) and
//! before the mask (+4632), freeing the wipe when it reports the end. 0x14003de80 queues
//! attached objects by their own layer even though the owner has no draw state; that
//! software renderer draws these verified solid rectangles in the same layer queue.
use super::{DrawState, SceneHost, SceneObject};
use crate::{
    host::input::ActionInput,
    render::fade::SkipGate,
    vm::bytecode::DecodeError,
    vm::dispatch::{Call, Flow},
    vm::evaluate::error,
    vm::machine::{Machine, Step},
};

/// One solid-color strip rectangle owned by a [`StripWipe`].
// One +40 table record and its attached object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Strip {
    /// Attached object identifier allocated from the wipe owner's counter.
    // Record +0: attached object id from the owner's +6160 counter (constructor 0).
    pub id: u32,
    /// Initial `[x, y]` position of the strip in viewport pixels.
    // Record +4/+8: position at creation.
    pub base: [u32; 2],
    /// Full `[width, height]` size of the strip in viewport pixels.
    // Record +12/+16: full strip width/height.
    pub full: [u32; 2],
    /// Scene object rendering this strip as an opaque solid-color rectangle.
    // +6248 flags 0 (0x14003a710); words 2..6 source 0, 0, width, height and word 14
    // color | 0xff000000 (0x14003b150); 8..10 position; 10 layer.
    pub object: SceneObject,
}

/// Full-screen strip-wipe transition state.
// Engine +4640 strip wipe (0x40-byte object).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StripWipe {
    /// Wipe mode: `0` grows columns and `2` grows rows to cover the screen; `10` and `12` shrink
    /// full columns or rows toward their far edge to reveal the screen.
    ///
    /// Strip `i` begins moving once scaled progress (`elapsed * (count + size) / duration`)
    /// exceeds `i`, so strips follow one another in screen order.
    // +4, SP-4.
    pub mode: u32,
    /// Strip RGB color (rendered opaque).
    // +8, SP-8.
    pub color: u32,
    /// Strip width in pixels (modes `0`/`10`) or height in pixels (modes `2`/`12`).
    // +12, SP-12.
    pub size: u32,
    /// Render layer of the strips and of the final full-screen cover.
    // +16, SP-20.
    pub layer: u32,
    /// Viewport `[width, height]` in pixels captured when the wipe started.
    // +20/+24: device width/height (0x140027000/0x140027010).
    pub screen: [u32; 2],
    /// Total transition duration in milliseconds.
    // +28, SP-16.
    pub duration: u32,
    /// Unclamped accumulated elapsed frame time in milliseconds.
    // +32.
    pub elapsed: u32,
    /// Whether the wipe has completed.
    // +0: set by 0x140052d70.
    pub finished: bool,
    /// Owner object that holds a full-screen solid cover once a covering wipe finishes.
    // +56 object. 0x140052d70 gives a finished covering wipe a full-screen draw state of
    // the color (0x14003c7a0, 0x14003b150, position 0, the layer).
    pub object: SceneObject,
    /// Individual strip records and attached objects in creation order.
    // +40/+48 table and the attached list, in creation order.
    pub strips: Vec<Strip>,
}

fn solid(color: u32, size: [u32; 2], position: [u32; 2], layer: u32) -> DrawState {
    let mut draw = DrawState::default();
    draw.words[2..6].copy_from_slice(&[0, 0, size[0], size[1]]);
    draw.words[14] = color | 0xff00_0000;
    draw.words[8..10].copy_from_slice(&position);
    draw.words[10] = layer;
    draw
}

impl StripWipe {
    /// 0x140052700 then 0x140052740. Only the four layouts with strips are accepted: other
    /// modes leave the +48 count uninitialized for the 0x6e..0x71 update branches (built by
    /// 0x2247 instead) and are not used with 0x222f by this title. A zero size divides by
    /// zero in the original.
    fn new(args: [u32; 5], screen: [u32; 2]) -> Result<Self, &'static str> {
        let [mode, color, size, duration, layer] = args;
        if !matches!(mode, 0 | 2 | 10 | 12) {
            return Err("strip wipe mode is not verified (expected 0, 2, 10 or 12)");
        }
        if size == 0 {
            return Err("strip wipe size 0 divides by zero");
        }
        let columns = matches!(mode, 0 | 10);
        let span = if columns { screen[0] } else { screen[1] };
        let count = span / size + u32::from(span % size != 0);
        let mut offset = 0u32;
        let strips = (0..count)
            .map(|id| {
                let (base, full) = if columns {
                    ([offset, 0], [size, screen[1]])
                } else {
                    ([0, offset], [screen[0], size])
                };
                let start = match mode {
                    0 => [0, screen[1]],
                    2 => [screen[0], 0],
                    _ => full,
                };
                offset = offset.wrapping_add(size);
                Strip {
                    id,
                    base,
                    full,
                    object: SceneObject {
                        draw: Some(solid(color, start, base, layer)),
                        flags: 0,
                        ..SceneObject::default()
                    },
                }
            })
            .collect();
        Ok(Self {
            mode,
            color,
            size,
            layer,
            screen,
            duration,
            elapsed: 0,
            finished: false,
            object: SceneObject::default(),
            strips,
        })
    }

    /// 0x140052d70: frees the strips and their table, marks the wipe finished and returns
    /// whether to free it; modes below 10 keep a full-screen cover instead.
    fn finish(&mut self) -> bool {
        self.strips.clear();
        self.finished = true;
        if self.mode < 10 {
            self.object.draw = Some(solid(self.color, self.screen, [0, 0], self.layer));
            false
        } else {
            true
        }
    }

    /// 0x140052e20: true when the wipe ends and is to be freed. Progress is
    /// elapsed × (count + size) / duration in wrapping u32 (imul, div); strip i takes
    /// min(progress − i, size) once progress exceeds i.
    fn advance(&mut self, delta: u32) -> bool {
        if self.finished {
            return false;
        }
        self.elapsed = self.elapsed.wrapping_add(delta);
        if self.elapsed >= self.duration {
            return self.finish();
        }
        let count = self.strips.len() as u32;
        let progress = self.elapsed.wrapping_mul(count.wrapping_add(self.size)) / self.duration;
        for (i, strip) in (0u32..).zip(&mut self.strips) {
            if progress <= i {
                continue;
            }
            let n = (progress - i).min(self.size);
            let words = &mut strip
                .object
                .draw
                .as_mut()
                .expect("strips are built with a draw state")
                .words;
            let (size, position) = match self.mode {
                0 => ([n, self.screen[1]], None),
                2 => ([self.screen[0], n], None),
                10 => (
                    [self.size - n, self.screen[1]],
                    Some([strip.base[0].wrapping_add(n), strip.base[1]]),
                ),
                _ => (
                    [self.screen[0], self.size - n],
                    Some([strip.base[0], strip.base[1].wrapping_add(n)]),
                ),
            };
            words[4..6].copy_from_slice(&size);
            if let Some(position) = position {
                words[8..10].copy_from_slice(&position);
            }
        }
        false
    }

    /// Record 0x630 (0x140052c40): mode, color, size, duration and layer for the reader's
    /// constructor, then the object words +0..+36: finished, mode, color, size, layer,
    /// screen width/height, duration, elapsed.
    pub(crate) fn saved(&self) -> Vec<u8> {
        [
            self.mode,
            self.color,
            self.size,
            self.duration,
            self.layer,
            u32::from(self.finished),
            self.mode,
            self.color,
            self.size,
            self.layer,
            self.screen[0],
            self.screen[1],
            self.duration,
            self.elapsed,
        ]
        .iter()
        .flat_map(|w| w.to_le_bytes())
        .collect()
    }
    /// Reader: 0x140052700 rebuilds the wipe without strips and 0x140052c90 ignores the
    /// saved progress. A revealing wipe (modes 10/12) is freed; a covering one becomes the
    /// finished full-screen cover of 0x140052d70 with elapsed = duration.
    pub(crate) fn restore(record: &[u8], screen: [u32; 2]) -> Result<Option<Self>, &'static str> {
        if record.len() != 56 {
            return Err("strip wipe record length differs from the original");
        }
        let w: Vec<u32> = record
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| u32::from_le_bytes(*b))
            .collect();
        if [w[0], w[1], w[2], w[3], w[4]] != [w[6], w[7], w[8], w[12], w[9]] {
            return Err("strip wipe record header disagrees with its object words");
        }
        let (mode, color, size, duration, layer) = (w[0], w[1], w[2], w[3], w[4]);
        if !matches!(mode, 0 | 2 | 10 | 12) {
            return Err("saved strip wipe mode is not verified");
        }
        if mode >= 10 {
            return Ok(None);
        }
        Ok(Some(Self {
            mode,
            color,
            size,
            layer,
            screen,
            duration,
            elapsed: duration,
            finished: true,
            object: SceneObject {
                draw: Some(solid(color, screen, [0, 0], layer)),
                ..SceneObject::default()
            },
            strips: Vec::new(),
        }))
    }

    /// Returns the remaining duration in milliseconds (`0` when overdue), or `u32::MAX` (`-1`)
    /// once finished.
    // 0x140052e00.
    pub fn remaining(&self) -> u32 {
        if self.finished {
            u32::MAX
        } else {
            self.duration.saturating_sub(self.elapsed)
        }
    }
}

impl SceneHost {
    pub fn strip_wipe(&self) -> Option<&StripWipe> {
        self.strip.as_ref()
    }

    /// The +4640 part of the frame update 0x140015900.
    pub(super) fn advance_strip(&mut self, delta: u32) {
        if self.strip.as_mut().is_some_and(|wipe| wipe.advance(delta)) {
            self.strip = None;
        }
    }

    /// 0x2230 / 0x14007aa30 and the skip branch of 0x2233.
    fn finish_strip(&mut self) {
        if self.strip.as_mut().is_some_and(StripWipe::finish) {
            self.strip = None;
        }
    }

    pub(crate) fn handle_strip(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let (pc, command) = (call.pc, call.command);
        let op = command + 0x2000;
        match command {
            0x22f => {
                let mut args = [0; 5];
                for (i, value) in args.iter_mut().enumerate() {
                    *value = call.argument(
                        (i + 1) * 4,
                        ["mode", "color", "size", "duration", "layer"][i],
                    )?;
                }
                let wipe =
                    StripWipe::new(args, self.screen_size()).map_err(|why| error(pc, op, why))?;
                call.complete(0x4014)?;
                self.strip = Some(wipe);
                call.vm
                    .state_mut()
                    .set_system_integer(0, 1)
                    .expect("slot 0 exists");
            }
            0x230 => {
                call.complete(0x4000)?;
                self.finish_strip();
            }
            0x231 => {
                call.complete(0x4000)?;
                self.strip = None;
            }
            _ => {
                call.complete(0x4000)?;
                let left = self.strip.as_ref().map_or(u32::MAX, StripWipe::remaining);
                call.vm
                    .state_mut()
                    .set_system_integer(0, left)
                    .expect("slot 0 exists");
            }
        }
        Ok(())
    }

    /// Handles a pending strip-wipe wait system call (`0x2233`) on `vm`, returning `Ok(None)` if
    /// another or no system call is pending.
    ///
    /// Completes immediately with system result `0 = 0` when no wipe is active or the wipe is
    /// already finished (`(remaining() as i32) < 0`). When skippable and effects are disabled,
    /// skip is held/flagged, or confirm action `0` was released (consuming that release only on a
    /// release-triggered skip), finishes the wipe at once and sets system result `0 = 1`;
    /// otherwise yields with system result `0 = 0` until frame updates finish the wipe.
    // 0x2233 / 0x14007aae0: system result 0 = 0; without a wipe or once finished (remaining < 0 as
    // i32), 0x4004. With SP-4 nonzero, ends at once on effects off, action 7/8 held, skip flag, or
    // consumed released action 0 -> finish as 0x2230, result 0 = 1, 0xc004; else 0xa000 (always
    // for SP-4 zero).
    pub fn try_wait_strip(
        &mut self,
        vm: &mut Machine,
        gate: SkipGate,
        input: &mut ActionInput,
    ) -> Result<Option<Step>, DecodeError> {
        let Some((pc, 0x233)) = vm.pending_system() else {
            return Ok(None);
        };
        self.handle_wait_strip(&mut Call::new(vm, pc, 0x233), gate, input)
            .map(|flow| Some(flow.wait_step()))
    }

    pub(crate) fn handle_wait_strip(
        &mut self,
        call: &mut Call<'_>,
        gate: SkipGate,
        input: &mut ActionInput,
    ) -> Result<Flow, DecodeError> {
        let skippable = call.argument(4, "skippable")? != 0;
        let active = self
            .strip
            .as_ref()
            .is_some_and(|wipe| (wipe.remaining() as i32) >= 0);
        if !active {
            let flow = call.finish(0x4004)?;
            call.vm
                .state_mut()
                .set_system_integer(0, 0)
                .expect("slot 0");
            return Ok(flow);
        }
        let immediate = !gate.effects || input.skip_held() || gate.skip;
        let released = skippable && !immediate && input.released(0);
        if skippable && (immediate || released) {
            let flow = call.finish(0xc004)?;
            if released {
                input.consume(0);
            }
            call.vm
                .state_mut()
                .set_system_integer(0, 1)
                .expect("slot 0");
            self.finish_strip();
            return Ok(flow);
        }
        let flow = call.wait(4)?;
        call.vm
            .state_mut()
            .set_system_integer(0, 0)
            .expect("slot 0");
        Ok(flow)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_records_restore_covers_finished_and_drop_reveals() {
        for mode in [0, 2, 10, 12] {
            let mut wipe = StripWipe::new([mode, 0x12_3456, 100, 500, 9], [1280, 720]).unwrap();
            wipe.advance(200);
            let saved = wipe.saved();
            assert_eq!(saved.len(), 56);
            let restored = StripWipe::restore(&saved, [1280, 720]).unwrap();
            if mode >= 10 {
                assert!(restored.is_none());
                continue;
            }
            let mut expected = StripWipe::new([mode, 0x12_3456, 100, 500, 9], [1280, 720]).unwrap();
            expected.finish();
            expected.elapsed = 500;
            assert_eq!(restored.unwrap(), expected);
        }
    }

    #[test]
    fn strip_records_reject_inconsistent_or_unverified_wipes() {
        let saved = StripWipe::new([0, 1, 100, 500, 9], [1280, 720])
            .unwrap()
            .saved();
        for (at, value) in [(0, 2), (0, 4), (8, 7), (16, 3)] {
            let mut bad = saved.clone();
            bad[at..at + 4].copy_from_slice(&(value as u32).to_le_bytes());
            assert!(
                StripWipe::restore(&bad, [1280, 720]).is_err(),
                "offset {at}"
            );
        }
        assert!(StripWipe::restore(&saved[..52], [1280, 720]).is_err());
    }
}
