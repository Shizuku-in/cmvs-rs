//! Draw state +152, 0x21f9..0x21fd; addresses refer to the documented binary hash.
//! Linear mode 0, absolute quadratic ease-out mode 1, sine Y modes 0x22/0x31/0x38/0x39/0x41 and X mode 0x48.
//! Inspected early x86 builds additionally admit Y half-turn modes 0x20/0x21/0x30 and X full-turn mode 0x40.
use super::SceneHost;
use crate::{
    vm::bytecode::DecodeError,
    vm::dispatch::Call,
    vm::evaluate::{error, truncate},
};

pub const WORLD_MOTION_KEYS: usize = 8;

/// One keyframe in a [`WorldMotion`] 3D track.
// 24-byte entry at +28 + 24 * index, written by 0x1400254e0.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MotionKey {
    pub next: i32,
    /// Target XYZ coordinates stored as raw `f32` bit patterns. Relative mode still snaps to these
    /// coordinates on completion.
    pub xyz: [u32; 3],
    /// Low byte selects interpolation (upper 16 bits carry amplitude/cycles for sine modes); bit
    /// `0x8000` selects relative interpolation for linear mode (and legacy sine-ease mode).
    pub mode: u32,
    pub duration: u32,
}

/// Active playback state for a [`WorldMotion`] track.
// Header +4..+24, initialized only by 0x140025530; absent after construction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MotionPlayback {
    pub base: [u32; 3],
    pub start: u32,
    pub current: u32,
    pub elapsed: u32,
}

/// Keyframed 3D world-space motion track for a scene object.
///
/// `playback` stays `None` until playback starts.
// 0xdc-byte track, constructor 0x1400253e0 clears playing and eight entries only.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorldMotion {
    /// Enables legacy early-engine sine-ease and linear-with-X-sway interpolation modes.
    // cmvs-20070119 0x40f710: sine ease and linear motion with X sway.
    pub legacy_20070119: bool,
    pub playback: Option<MotionPlayback>,
    pub keys: [MotionKey; WORLD_MOTION_KEYS],
}

impl WorldMotion {
    pub(crate) fn supports_mode(mode: u32) -> bool {
        matches!(mode as u8, 0 | 0x22 | 0x31 | 0x38 | 0x39 | 0x41 | 0x48)
            || mode as u8 == 1 && mode & 0x8000 == 0
    }

    /// 0x140025530: capture the current coordinates and start at an already validated key.
    fn start(&mut self, base: [u32; 3], key: u32) {
        self.playback = Some(MotionPlayback {
            base,
            start: key,
            current: key,
            elapsed: 0,
        });
    }

    /// 0x140025570 after opacity/frame animation: clamp delta to 200 ms, wrap elapsed,
    /// interpolate only before the first boundary, then snap while crossing entries.
    /// A new segment with remaining time is not interpolated until the following frame.
    pub(super) fn advance(&mut self, delta: u32, words: &mut [u32; 22]) -> Option<i32> {
        let playback = self.playback.as_mut()?;
        playback.elapsed = playback.elapsed.wrapping_add(delta.min(200));
        let key = self.keys[playback.current as usize];
        if key.duration > playback.elapsed {
            // cvtsi2ss uses zero-extended rdi/r8, not the decompiler's signed int casts.
            let elapsed = playback.elapsed as f32;
            let duration = key.duration as f32;
            if self.legacy_20070119 {
                let mode = key.mode as u8;
                let relative = key.mode & 0x8000 != 0;
                if matches!(mode, 0 | 1) || mode == 0x10 && !relative {
                    for (i, word) in words[11..14].iter_mut().enumerate() {
                        let base = f32::from_bits(playback.base[i]);
                        let target = f32::from_bits(key.xyz[i]);
                        let distance = if relative { target } else { target - base };
                        let offset = if mode == 1 {
                            let degrees = (f64::from(elapsed) * 90.0 / f64::from(duration)) as f32;
                            legacy_sine(degrees, distance)
                        } else {
                            let value = f64::from(distance) * f64::from(elapsed)
                                / f64::from(duration)
                                * 100.0;
                            let integer = if !(-2147483648.0..2147483648.0).contains(&value) {
                                i32::MIN
                            } else {
                                value as i32
                            };
                            (f64::from(integer) / 100.0) as f32
                        };
                        *word = (base + offset).to_bits();
                    }
                }
                if mode == 0x10 {
                    let degrees = (f64::from(playback.elapsed % 2000) * 360.0 / 2000.0) as f32;
                    words[11] = (f32::from_bits(words[11]) + legacy_sine(degrees, 0.2)).to_bits();
                }
                return None;
            }
            if matches!(key.mode as u8, 0x20 | 0x21 | 0x30 | 0x40) {
                // ASUKIMI 0x414af0 -> 0x42db70; HAROUSE 0x415010 -> 0x4256e0:
                // Y half-turn arches or X full-turn oscillation; full high word / 100.
                // Admission is profile-bound below; bit 0x8000 is ignored.
                let amplitude = match key.mode as u8 {
                    0x20 => 1.0,
                    0x21 => 0.25,
                    _ => (f64::from(key.mode >> 16) / 100.0) as f32,
                };
                let turn = if key.mode as u8 == 0x40 { 360.0 } else { 180.0 };
                let degrees = (f64::from(playback.elapsed % key.duration) * turn
                    / f64::from(duration)) as f32;
                let radians = f64::from(degrees) / 180.0 * f64::from(std::f32::consts::PI);
                let sine = (radians.sin() * f64::from(amplitude)) as f32;
                let offset = ((f64::from(sine) * 100.0) as i32 as f64 / 100.0) as f32;
                words[11] = playback.base[0];
                if key.mode as u8 == 0x40 {
                    words[11] = (f32::from_bits(playback.base[0]) + offset).to_bits();
                    words[12] = playback.base[1];
                    words[13] = playback.base[2];
                    return None;
                }
                let base_y = f32::from_bits(playback.base[1]);
                words[12] = if key.mode as u8 != 0x30 {
                    base_y + offset
                } else {
                    base_y - offset
                }
                .to_bits();
                words[13] = playback.base[2];
                return None;
            }
            if matches!(key.mode as u8, 0x22 | 0x31 | 0x38 | 0x39 | 0x41 | 0x48) {
                // 0x140025bac -> 0x140025b56: unsigned wrapping product and remainder,
                // f32 degrees/amplitude; 0x140025310 uses f64 sin then f32 hundredths.
                // Modes 0x22/0x31 are the same half-turn Y branch; 0x41 is a full
                // turn. All three use the full high 16 bits, without a cycle nibble.
                // Evidence: chronoclock/vm-semantics.md.
                let single = matches!(key.mode as u8, 0x22 | 0x31 | 0x41);
                let phase = if single {
                    playback.elapsed % key.duration
                } else {
                    playback.elapsed.wrapping_mul(key.mode >> 28) % key.duration
                };
                // 0x140025c92 -> 0x140025c09 uses full turns for X, half turns for Y.
                let turn = if matches!(key.mode as u8, 0x41 | 0x48) {
                    360.0
                } else {
                    180.0
                };
                let degrees = (phase as f32 * turn) / duration;
                let radians = (degrees / 180.0) * std::f32::consts::PI;
                let amplitude = if single {
                    (key.mode >> 16) as f32 / 100.0
                } else {
                    ((key.mode >> 16) & 0xfff) as f32 / 100.0
                };
                let value = (f64::from(radians).sin() * f64::from(amplitude)) as f32;
                let offset = truncate(value * 100.0) as f32 / 100.0;
                if key.mode as u8 == 0x48 {
                    // 0x140025c3a..0x140025c52: f32 offset + X; preserve Y/Z bits.
                    words[11] = (offset + f32::from_bits(playback.base[0])).to_bits();
                    words[12..14].copy_from_slice(&playback.base[1..]);
                    return None;
                }
                words[11] = playback.base[0];
                let base_y = f32::from_bits(playback.base[1]);
                words[12] = if key.mode as u8 == 0x38 {
                    (base_y - offset).to_bits()
                } else {
                    // 0x140025bcd -> 0x140025ad6 -> 0x140025b0b.
                    (offset + base_y).to_bits()
                };
                words[13] = playback.base[2];
                return None;
            }
            for (i, word) in words[11..14].iter_mut().enumerate() {
                let base = f32::from_bits(playback.base[i]);
                let target = f32::from_bits(key.xyz[i]);
                if key.mode as u8 == 1 {
                    // 0x140025810: f32 subtraction, f64 easing/product, cvttsd2si,
                    // then f32 integer conversion/division/subtraction.
                    let remaining = 1.0 - f64::from(elapsed) / f64::from(duration);
                    let value = (f64::from(target - base) * (remaining * remaining)) * 100.0;
                    let integer = if value.is_nan()
                        || !(-2_147_483_648.0..2_147_483_648.0).contains(&value)
                    {
                        i32::MIN
                    } else {
                        value as i32
                    };
                    *word = (target - (integer as f32 / 100.0)).to_bits();
                    continue;
                }
                let step = if key.mode & 0x8000 != 0 {
                    (elapsed * target) / duration
                } else {
                    ((target - base) * elapsed) / duration
                };
                *word = ((truncate(step * 100.0) as f32 / 100.0) + base).to_bits();
            }
            return None;
        }
        // Same bounded-loop policy as frame animation; the original can spin forever.
        for _ in 0..super::ANIMATION_FRAMES {
            let key = self.keys[playback.current as usize];
            playback.base = key.xyz;
            words[11..14].copy_from_slice(&key.xyz);
            if key.next < 0 {
                return Some(key.next);
            }
            playback.elapsed -= key.duration;
            playback.current = key.next as u32;
            if self.keys[playback.current as usize].duration > playback.elapsed {
                return None;
            }
        }
        None
    }
}

fn legacy_sine(degrees: f32, distance: f32) -> f32 {
    let radians = f64::from(degrees) / 180.0 * f64::from(std::f32::consts::PI);
    let value = (radians.sin() * f64::from(distance)) as f32;
    let scaled = f64::from(value) * 100.0;
    let integer = if !(-2147483648.0..2147483648.0).contains(&scaled) {
        i32::MIN
    } else {
        scaled as i32
    };
    (f64::from(integer) / 100.0) as f32
}

impl SceneHost {
    fn supports_world_motion_mode(&self, mode: u32) -> bool {
        if self.config.legacy_world_motion {
            return matches!(mode as u8, 0 | 1 | 0x10);
        }
        WorldMotion::supports_mode(mode)
            || self.config.allow_legacy_sine_modes
                && matches!(mode as u8, 0x20 | 0x21 | 0x30 | 0x40)
    }

    /// 0x228a normal execution: replace +152, write key 0, and capture the execution-time
    /// XYZ. The sequence owns timing/fast-finish decisions; this method owns scene state.
    pub(crate) fn replace_world_motion(
        &mut self,
        raw_slot: u32,
        xyz: [u32; 3],
        mode: u32,
        duration: u32,
        at: (usize, u16),
    ) -> Result<(), DecodeError> {
        let fail = |why| error(at.0, at.1, why);
        let slot = u8::try_from(raw_slot).map_err(|_| fail("motion slot outside 0..255"))?;
        let legacy = self.config.legacy_world_motion;
        let supported = self.supports_world_motion_mode(mode);
        let Some(object) = self.object_mut(slot) else {
            return Ok(());
        };
        let draw = object
            .draw
            .as_mut()
            .ok_or_else(|| fail("motion target has no draw state"))?;
        if !supported {
            return Err(fail("world motion interpolation mode is not implemented"));
        }
        let mut motion = WorldMotion {
            legacy_20070119: legacy,
            ..Default::default()
        };
        motion.keys[0] = MotionKey {
            next: -1,
            xyz,
            mode,
            duration,
        };
        motion.start(draw.words[11..14].try_into().expect("XYZ"), 0);
        draw.world_motion = Some(Box::new(motion));
        Ok(())
    }

    /// 0x2289 fast finish: stop/free any XYZ track, then write the raw target words.
    pub(crate) fn snap_world_position(
        &mut self,
        raw_slot: u32,
        xyz: [u32; 3],
        at: (usize, u16),
    ) -> Result<(), DecodeError> {
        let fail = |why| error(at.0, at.1, why);
        let slot = u8::try_from(raw_slot).map_err(|_| fail("motion slot outside 0..255"))?;
        if let Some(object) = self.object_mut(slot) {
            let draw = object
                .draw
                .as_mut()
                .ok_or_else(|| fail("motion target has no draw state"))?;
            draw.world_motion = None;
            draw.words[11..14].copy_from_slice(&xyz);
        }
        Ok(())
    }

    pub(super) fn handle_world_motion(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let (pc, command) = (call.pc, call.command);

        let fail = |why| error(pc, command + 0x2000, why);
        let count = match command {
            0x1fa => 9,
            0x1fb => 3,
            _ => 2,
        };
        let mut args = [0; 9];
        for (i, arg) in args.iter_mut().take(count).enumerate() {
            *arg = call.argument((i + 1) * 4, super::argument_names(call.command)[i])?;
        }
        let slot = u8::try_from(args[0])
            .ok()
            .filter(|s| self.objects.contains_key(s))
            .ok_or_else(|| fail("world motion needs an existing object in slots 0..255"))?;
        let parent = &self.objects[&slot];
        let child = if (args[1] as i32) < 0 {
            None
        } else {
            Some(
                u16::try_from(args[1])
                    .ok()
                    .filter(|id| {
                        *id < self.config.child_slots.count() && parent.children.contains_key(id)
                    })
                    .ok_or_else(|| {
                        fail("world motion child outside this build's table or missing")
                    })?,
            )
        };
        let object = match child {
            Some(id) => &parent.children[&id],
            None => parent,
        };
        let draw = object
            .draw
            .as_ref()
            .ok_or_else(|| fail("world motion target has no draw state"))?;
        if draw.world_motion.is_some() {
            if matches!(command, 0x1fa | 0x1fb) && args[2] >= WORLD_MOTION_KEYS as u32 {
                return Err(fail("world motion key outside 0..7"));
            }
            if command == 0x1fa {
                if (args[3] as i32) >= WORLD_MOTION_KEYS as i32 {
                    return Err(fail("world motion next key outside 0..7"));
                }
                if !self.supports_world_motion_mode(args[4]) {
                    return Err(fail("world motion interpolation mode is not implemented"));
                }
            }
        }
        call.complete(0x4000 | (count * 4) as u16)?;
        let parent = self.objects.get_mut(&slot).expect("validated object");
        let object = match child {
            Some(id) => parent.children.get_mut(&id).expect("validated child"),
            None => parent,
        };
        let draw = object.draw.as_mut().expect("validated draw");
        match command {
            0x1f9 => {
                draw.world_motion = Some(Box::new(WorldMotion {
                    legacy_20070119: self.config.legacy_world_motion,
                    ..Default::default()
                }))
            }
            0x1fa => {
                if let Some(motion) = draw.world_motion.as_mut() {
                    motion.keys[args[2] as usize] = MotionKey {
                        next: args[3] as i32,
                        xyz: [args[6], args[7], args[8]],
                        mode: args[4],
                        duration: args[5],
                    };
                }
            }
            0x1fb => {
                if let Some(motion) = draw.world_motion.as_mut() {
                    motion.start(draw.words[11..14].try_into().expect("XYZ"), args[2]);
                }
            }
            0x1fc => {
                if let Some(motion) = draw.world_motion.take()
                    && let Some(playback) = motion.playback
                {
                    draw.words[11..14].copy_from_slice(&motion.keys[playback.current as usize].xyz);
                }
            }
            _ => {
                let result = match &draw.world_motion {
                    None => u32::MAX,
                    Some(motion) => motion.playback.as_ref().map_or(u32::MAX - 1, |p| p.current),
                };
                call.vm
                    .state_mut()
                    .set_system_integer(0, result)
                    .expect("result 0 exists");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn playing() -> WorldMotion {
        WorldMotion {
            playback: Some(MotionPlayback {
                base: [0; 3],
                start: 0,
                current: 0,
                elapsed: 0,
            }),
            ..WorldMotion::default()
        }
    }

    #[test]
    fn puriring_sine_and_sway_use_old_interpolation_and_snap_at_the_boundary() {
        let mut motion = playing();
        motion.legacy_20070119 = true;
        motion.keys[0] = MotionKey {
            next: -1,
            xyz: [10f32.to_bits(); 3],
            mode: 1,
            duration: 400,
        };
        let mut words = [0; 22];
        assert_eq!(motion.advance(200, &mut words), None);
        assert_eq!(words[11..14], [7.07f32.to_bits(); 3]);
        assert_eq!(motion.advance(200, &mut words), Some(-1));
        assert_eq!(words[11..14], [10f32.to_bits(); 3]);
        motion.keys[0].mode = 0x10;
        motion.keys[0].duration = 1000;
        motion.start([0; 3], 0);
        motion.advance(200, &mut words);
        assert_eq!(
            words[11..14]
                .iter()
                .map(|v| f32::from_bits(*v))
                .collect::<Vec<_>>(),
            vec![2.11, 2.0, 2.0]
        );
        motion.keys[0].mode = 0x8010;
        motion.start([0; 3], 0);
        words[11..14].copy_from_slice(&[3f32, 4.0, 5.0].map(f32::to_bits));
        motion.advance(200, &mut words);
        assert_eq!(words[11..14], [3.11f32, 4.0, 5.0].map(f32::to_bits));
        motion.advance(200, &mut words);
        assert_eq!(f32::from_bits(words[11]), 3.11f32 + 0.19);
        assert_eq!(words[12..14], [4f32, 5.0].map(f32::to_bits));
    }

    #[test]
    fn puriring_motion_modes_are_bound_to_the_profile() {
        let registry = crate::profile::Registry::builtin();
        let old = SceneHost::for_profile(registry.profile("cmvs-20070119").unwrap());
        for mode in [0, 1, 0x8001, 0x10, 0x8010] {
            assert!(old.supports_world_motion_mode(mode));
        }
        assert!(!SceneHost::default().supports_world_motion_mode(0x10));
        assert!(!old.supports_world_motion_mode(0x20));
    }

    #[test]
    fn filter_and_legacy_sine_capabilities_are_independent_of_each_other_and_slot_capacity() {
        for (allow_filter_mode_one, allow_legacy_sine_modes) in
            [(false, false), (true, false), (false, true), (true, true)]
        {
            let mut scene = super::super::SceneHost {
                config: super::super::SceneConfig {
                    child_slots: super::super::ChildSlots::Slots256,
                    allow_filter_mode_one,
                    allow_legacy_sine_modes,
                    ..Default::default()
                },
                ..Default::default()
            };
            // Both before and after restoring scene state, only the selected
            // capability may enable its additional commands.
            for _ in 0..2 {
                assert_eq!(scene.supports_image_filter_mode(1), allow_filter_mode_one);
                assert!(scene.supports_image_filter_mode(2));
                assert!(scene.supports_world_motion_mode(0));
                for mode in [0x20, 0x21, 0x30, 0x40] {
                    assert_eq!(
                        scene.supports_world_motion_mode(mode),
                        allow_legacy_sine_modes
                    );
                }
                scene.restore(
                    Default::default(),
                    Default::default(),
                    None,
                    None,
                    None,
                    None,
                );
            }
        }
    }

    #[test]
    fn single_y_turn_preserves_axes_and_uses_the_whole_amplitude_word() {
        let mut motion = playing();
        let base = [0x7fc01234, 10f32.to_bits(), 0x80000000];
        motion.start(base, 0);
        motion.keys[0] = MotionKey {
            next: -1,
            xyz: [1f32.to_bits(), 2f32.to_bits(), 3f32.to_bits()],
            mode: 0x007d8041,
            duration: 400,
        };
        let mut words = [0; 22];
        for (elapsed, y) in [(0, 10f32), (100, 11.25), (200, 10.0), (300, 8.75)] {
            motion.playback.as_mut().unwrap().elapsed = elapsed;
            assert_eq!(motion.advance(0, &mut words), None);
            assert_eq!(words[11], base[0]);
            assert_eq!(words[12], y.to_bits());
            assert_eq!(words[13], base[2]);
        }
        motion.keys[0].mode = 0x10000041;
        motion.playback.as_mut().unwrap().elapsed = 100;
        motion.advance(0, &mut words);
        assert_eq!(words[12], (10f32 + 40.96).to_bits());
        motion.playback.as_mut().unwrap().elapsed = 399;
        assert_eq!(motion.advance(1, &mut words), Some(-1));
        assert_eq!(&words[11..14], &motion.keys[0].xyz);
    }

    #[test]
    fn periodic_x_uses_full_turns_and_preserves_other_axes_until_terminal_snap() {
        let mut motion = playing();
        let base = [10f32.to_bits(), 0x7fc01234, 0x80000000];
        motion.start(base, 0);
        motion.keys[0] = MotionKey {
            next: -1,
            xyz: [1f32.to_bits(), 2f32.to_bits(), 3f32.to_bits()],
            mode: 0x107d8048,
            duration: 400,
        };
        let mut words = [0; 22];
        for (elapsed, x) in [(0, 10f32), (100, 11.25), (200, 10.0), (300, 8.75)] {
            motion.playback.as_mut().unwrap().elapsed = elapsed;
            assert_eq!(motion.advance(0, &mut words), None);
            assert_eq!(words[11], x.to_bits());
            assert_eq!(&words[12..14], &base[1..]);
        }
        motion.playback.as_mut().unwrap().elapsed = 399;
        assert_eq!(motion.advance(1, &mut words), Some(-1));
        assert_eq!(&words[11..14], &motion.keys[0].xyz);
        motion.start(base, 0);
        motion.keys[0].mode = 0xf07d0048;
        motion.keys[0].duration = u32::MAX;
        motion.playback.as_mut().unwrap().elapsed = 0xeeee_eeef;
        motion.advance(0, &mut words);
        // Wrapping product is 1, so its tiny phase truncates to zero hundredths.
        assert_eq!(&words[11..14], &base);
    }

    #[test]
    fn periodic_y_wraps_product_and_preserves_other_axes_as_raw_bits() {
        let mut motion = playing();
        let base = [0x7fc01234, 10f32.to_bits(), 0x80000000];
        motion.playback.as_mut().unwrap().base = base;
        motion.playback.as_mut().unwrap().elapsed = 0x20000064;
        motion.keys[0] = MotionKey {
            next: -1,
            xyz: [0; 3],
            mode: 0x80fa0038,
            duration: 3_200_000_000,
        };
        let mut words = [0; 22];
        motion.advance(0, &mut words);
        // Product wraps to 800, so the offset truncates to zero hundredths.
        assert_eq!(&words[11..14], &base);
        motion.playback.as_mut().unwrap().elapsed = 25;
        motion.keys[0].duration = 400;
        motion.advance(0, &mut words);
        assert_eq!(words[11], base[0]);
        assert_eq!(words[12], (7.5f32).to_bits());
        assert_eq!(words[13], base[2]);
        motion.playback.as_mut().unwrap().elapsed = 399;
        assert_eq!(motion.advance(1, &mut words), Some(-1));
        assert_eq!(&words[11..14], &[0; 3]);
    }

    #[test]
    fn large_unsigned_elapsed_and_duration_convert_as_zero_extended_integers() {
        let mut motion = playing();
        motion.playback.as_mut().unwrap().elapsed = 0x80000000;
        motion.keys[0] = MotionKey {
            next: -1,
            xyz: [10f32.to_bits(), (-10f32).to_bits(), 0],
            mode: 0,
            duration: u32::MAX,
        };
        let mut words = [0; 22];
        assert_eq!(motion.advance(0, &mut words), None);
        assert_eq!(
            words[11..14]
                .iter()
                .copied()
                .map(f32::from_bits)
                .collect::<Vec<_>>(),
            [5.0, -5.0, 0.0]
        );
        motion.playback.as_mut().unwrap().elapsed = u32::MAX - 10;
        motion.advance(20, &mut words);
        assert_eq!(motion.playback.as_ref().unwrap().elapsed, 9);
    }

    #[test]
    fn zero_duration_cycles_are_bounded_and_terminal_nan_bits_are_preserved() {
        let mut motion = playing();
        let mut words = [0; 22];
        assert_eq!(motion.advance(0, &mut words), None);
        assert_eq!(motion.playback.as_ref().unwrap().current, 0);
        motion.keys[0].next = -1;
        motion.keys[0].xyz = [0x7fc01234, 0x80000000, 0x7f800000];
        assert_eq!(motion.advance(0, &mut words), Some(-1));
        assert_eq!(&words[11..14], &[0x7fc01234, 0x80000000, 0x7f800000]);
        for mode in [0, 1] {
            let mut motion = playing();
            motion.keys[0] = MotionKey {
                next: -1,
                xyz: [f32::INFINITY.to_bits(); 3],
                mode,
                duration: 100,
            };
            assert_eq!(motion.advance(50, &mut words), None);
            let expected = if mode == 0 {
                (-21474836.0f32).to_bits()
            } else {
                f32::INFINITY.to_bits()
            };
            assert_eq!(&words[11..14], &[expected; 3]);
        }
    }
}
