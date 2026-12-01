//! 0x22c4 / 0x14007d340 -> 0x140015620 -> 0x14003c900, software fallback.
//! Timed replacement keeps the previous object and an opaque common-area image. The
//! shader optimization and secondary image manager are not modeled. The renderer queues
//! common, previous and current images with their individual fade factors. Addresses are bound to the binary hash in vm-semantics.md.
//! 0x22c5..0x22c7 cancel, query and wait on this lifecycle without advancing frame time.
use super::{DrawState, ObjectImage, SceneHost, SceneObject, load_image};
use crate::{
    host::image::ImageSource,
    host::input::ActionInput,
    render::fade::SkipGate,
    render::raster::{CacheKey, RgbaImage, content_hash},
    vm::bytecode::DecodeError,
    vm::dispatch::{Call, Flow},
    vm::evaluate::error,
    vm::machine::{Machine, Step},
};
use std::error::Error;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageChange {
    /// Prior scene object (including children) retained during the crossfade after moving effect tracks.
    // Object +14512.
    pub previous: Box<SceneObject>,
    /// Centered overlap image containing new RGB pixels only where both old and new alpha equal `255`.
    // Object +14520.
    pub common: Box<SceneObject>,
    /// Total crossfade duration in milliseconds.
    // Object +14528 (SP-12).
    pub duration: u32,
    /// Elapsed transition time in milliseconds (wrapping `u32` accumulation).
    // Object +14532.
    pub elapsed: u32,
}

impl SceneObject {
    /// 0x14003c830 cancels a previous replacement and restores the current fade factor.
    fn cancel_change(&mut self) {
        self.change = None;
        if let Some(draw) = &mut self.draw {
            draw.words[21] = 256;
        }
    }

    /// 0x14003cdd0, after this object's and its children's effects. Retained objects
    /// advance first, then elapsed wraps as u32; only position/order/world XYZ follow
    /// the new draw state. Effects were moved to the new object, not cloned.
    pub(super) fn advance_change(&mut self, delta: u32) {
        let Some(change) = &mut self.change else {
            return;
        };
        change.previous.advance_effects(delta);
        change.common.advance_effects(delta);
        change.elapsed = change.elapsed.wrapping_add(delta);
        let draw = self.draw.as_mut().expect("replacement has a draw state");
        if change.elapsed >= change.duration {
            draw.words[21] = 256;
            self.change = None;
            return;
        }
        for object in [&mut change.previous, &mut change.common] {
            object.draw.as_mut().expect("retained draw state").words[8..14]
                .copy_from_slice(&draw.words[8..14]);
        }
        let factor = change.elapsed.wrapping_shl(8) / change.duration;
        draw.words[21] = factor;
        change
            .previous
            .draw
            .as_mut()
            .expect("retained draw state")
            .words[21] = 256u32.wrapping_sub(factor);
    }
}

fn fit(draw: &mut DrawState, old: &ObjectImage, new: &ObjectImage) {
    if (old.pixels.width(), old.pixels.height()) != (new.pixels.width(), new.pixels.height()) {
        draw.words[2..6].copy_from_slice(&[0, 0, new.pixels.width(), new.pixels.height()]);
        draw.words[6] = if draw.words[6] == 0 {
            0
        } else {
            new.pixels.width() >> 1
        };
    }
}

fn common_identity(old: &RgbaImage, new: &RgbaImage) -> Option<u128> {
    let old_key = old.existing_cache_key()?;
    let new_key = new.existing_cache_key()?;
    let mut buf = [0u8; 58];
    buf[..8].copy_from_slice(b"common\0\0");
    let write_key = |dst: &mut [u8], key: CacheKey| match key {
        CacheKey::Content(digest, w, h) => {
            dst[0] = 0;
            dst[1..17].copy_from_slice(&digest.to_le_bytes());
            dst[17..21].copy_from_slice(&w.to_le_bytes());
            dst[21..25].copy_from_slice(&h.to_le_bytes());
        }
        CacheKey::Frame(id) => {
            dst[0] = 1;
            dst[1..9].copy_from_slice(&id.to_le_bytes());
        }
    };
    write_key(&mut buf[8..33], old_key);
    write_key(&mut buf[33..58], new_key);
    Some(content_hash(&buf))
}

#[cfg(all(target_arch = "x86_64", target_endian = "little"))]
#[allow(unsafe_code)]
#[target_feature(enable = "avx2")]
unsafe fn common_span_avx2(old: &[u8], new: &[u8], out: *mut u8) -> (usize, bool) {
    use std::arch::x86_64::*;
    let chunks = old.len() / 32;
    let full_alpha = _mm256_set1_epi32(0xff);
    let mut all_opaque = _mm256_set1_epi32(-1);
    let mut i = 0usize;
    for _ in 0..chunks {
        // SAFETY: `i + 32 <= old.len() == new.len()` and `out` has capacity for `old.len()` bytes.
        unsafe {
            let va = _mm256_loadu_si256(old.as_ptr().add(i).cast::<__m256i>());
            let vb = _mm256_loadu_si256(new.as_ptr().add(i).cast::<__m256i>());
            let alpha = _mm256_srli_epi32::<24>(_mm256_and_si256(va, vb));
            let mask = _mm256_cmpeq_epi32(alpha, full_alpha);
            all_opaque = _mm256_and_si256(all_opaque, mask);
            _mm256_storeu_si256(out.add(i).cast::<__m256i>(), _mm256_and_si256(vb, mask));
        }
        i += 32;
    }
    (i, _mm256_movemask_epi8(all_opaque) == -1)
}

#[cfg(all(target_arch = "x86_64", target_endian = "little"))]
#[allow(unsafe_code)]
#[target_feature(enable = "sse2")]
unsafe fn common_span_sse2(old: &[u8], new: &[u8], out: *mut u8) -> (usize, bool) {
    use std::arch::x86_64::*;
    let chunks = old.len() / 16;
    let full_alpha = _mm_set1_epi32(0xff);
    let mut all_opaque = _mm_set1_epi32(-1);
    let mut i = 0usize;
    for _ in 0..chunks {
        // SAFETY: `i + 16 <= old.len() == new.len()` and `out` has capacity for `old.len()` bytes.
        unsafe {
            let va = _mm_loadu_si128(old.as_ptr().add(i).cast::<__m128i>());
            let vb = _mm_loadu_si128(new.as_ptr().add(i).cast::<__m128i>());
            let alpha = _mm_srli_epi32::<24>(_mm_and_si128(va, vb));
            let mask = _mm_cmpeq_epi32(alpha, full_alpha);
            all_opaque = _mm_and_si128(all_opaque, mask);
            _mm_storeu_si128(out.add(i).cast::<__m128i>(), _mm_and_si128(vb, mask));
        }
        i += 16;
    }
    (i, _mm_movemask_epi8(all_opaque) == 0xffff)
}

#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
#[allow(unsafe_code)]
#[target_feature(enable = "neon")]
unsafe fn common_span_neon(old: &[u8], new: &[u8], out: *mut u8) -> (usize, bool) {
    use std::arch::aarch64::*;
    let full_alpha = vdupq_n_u32(0xff);
    let mut all_opaque = vdupq_n_u32(u32::MAX);
    let mut i = 0usize;
    let len = old.len();
    while i + 32 <= len {
        // SAFETY: `i + 32 <= old.len() == new.len()` and `out` has capacity for `len` bytes.
        unsafe {
            let va0 = vreinterpretq_u32_u8(vld1q_u8(old.as_ptr().add(i)));
            let vb0 = vreinterpretq_u32_u8(vld1q_u8(new.as_ptr().add(i)));
            let va1 = vreinterpretq_u32_u8(vld1q_u8(old.as_ptr().add(i + 16)));
            let vb1 = vreinterpretq_u32_u8(vld1q_u8(new.as_ptr().add(i + 16)));
            let mask0 = vceqq_u32(vshrq_n_u32::<24>(vandq_u32(va0, vb0)), full_alpha);
            let mask1 = vceqq_u32(vshrq_n_u32::<24>(vandq_u32(va1, vb1)), full_alpha);
            all_opaque = vandq_u32(all_opaque, vandq_u32(mask0, mask1));
            vst1q_u8(out.add(i), vreinterpretq_u8_u32(vandq_u32(vb0, mask0)));
            vst1q_u8(out.add(i + 16), vreinterpretq_u8_u32(vandq_u32(vb1, mask1)));
        }
        i += 32;
    }
    if i + 16 <= len {
        // SAFETY: `i + 16 <= old.len() == new.len()` and `out` has capacity for `len` bytes.
        unsafe {
            let va = vreinterpretq_u32_u8(vld1q_u8(old.as_ptr().add(i)));
            let vb = vreinterpretq_u32_u8(vld1q_u8(new.as_ptr().add(i)));
            let mask = vceqq_u32(vshrq_n_u32::<24>(vandq_u32(va, vb)), full_alpha);
            all_opaque = vandq_u32(all_opaque, mask);
            vst1q_u8(out.add(i), vreinterpretq_u8_u32(vandq_u32(vb, mask)));
        }
        i += 16;
    }
    (i, vminvq_u32(all_opaque) == u32::MAX)
}

fn append_common_span(old: &[u8], new: &[u8], dst: &mut Vec<u8>) -> bool {
    debug_assert_eq!(old.len(), new.len());
    debug_assert!(dst.capacity() - dst.len() >= old.len());
    let mut all_opaque = true;
    let done = {
        #[cfg(all(target_arch = "x86_64", target_endian = "little"))]
        {
            if old.len() >= 16 {
                let start = dst.len();
                // SAFETY: caller reserved at least `old.len()` spare bytes; AVX2/SSE2 write
                // `done` initialized bytes before `set_len`.
                #[allow(unsafe_code)]
                unsafe {
                    let ptr = dst.as_mut_ptr().add(start);
                    let mut done = 0usize;
                    if is_x86_feature_detected!("avx2") && old.len() >= 32 {
                        let (n, opaque) = common_span_avx2(old, new, ptr);
                        done = n;
                        all_opaque &= opaque;
                    }
                    if old.len() - done >= 16 {
                        let (n, opaque) =
                            common_span_sse2(&old[done..], &new[done..], ptr.add(done));
                        done += n;
                        all_opaque &= opaque;
                    }
                    dst.set_len(start + done);
                    done
                }
            } else {
                0
            }
        }
        #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
        {
            if old.len() >= 16 {
                let start = dst.len();
                // SAFETY: NEON is baseline on AArch64; caller reserved at least `old.len()` spare bytes.
                #[allow(unsafe_code)]
                unsafe {
                    let (done, opaque) = common_span_neon(old, new, dst.as_mut_ptr().add(start));
                    all_opaque &= opaque;
                    dst.set_len(start + done);
                    done
                }
            } else {
                0
            }
        }
        #[cfg(not(all(
            target_endian = "little",
            any(target_arch = "x86_64", target_arch = "aarch64")
        )))]
        {
            0
        }
    };
    for (a, b) in old[done..]
        .as_chunks::<4>()
        .0
        .iter()
        .zip(new[done..].as_chunks::<4>().0)
    {
        if a[3] == 255 && b[3] == 255 {
            dst.extend_from_slice(b);
        } else {
            all_opaque = false;
            dst.extend_from_slice(&[0, 0, 0, 0]);
        }
    }
    all_opaque
}

pub(crate) fn common_image_pixels(old: &RgbaImage, new: &RgbaImage) -> (u32, u32, Vec<u8>, bool) {
    let width = old.width().min(new.width());
    let height = old.height().min(new.height());
    let total_bytes = (u64::from(width) * u64::from(height) * 4) as usize;
    let mut pixels = Vec::with_capacity(total_bytes);
    let old_pixels = old.pixels();
    let new_pixels = new.pixels();
    let all_opaque = if old.width() == new.width() {
        append_common_span(
            &old_pixels[..total_bytes],
            &new_pixels[..total_bytes],
            &mut pixels,
        )
    } else {
        let old_x = ((old.width() - width) >> 1) as usize;
        let new_x = ((new.width() - width) >> 1) as usize;
        let (row, old_width, new_width) = (
            width as usize * 4,
            old.width() as usize,
            new.width() as usize,
        );
        let mut opaque = true;
        for y in 0..height as usize {
            let old_row = &old_pixels[(y * old_width + old_x) * 4..][..row];
            let new_row = &new_pixels[(y * new_width + new_x) * 4..][..row];
            opaque &= append_common_span(old_row, new_row, &mut pixels);
        }
        opaque
    };
    (width, height, pixels, all_opaque)
}

/// 0x140032d70: common area has min dimensions, centered horizontally, top-aligned.
/// Keep the NEW pixel only where both images are fully opaque; other RGB is irrelevant.
fn common_image(
    old: &ObjectImage,
    new: &ObjectImage,
) -> Result<ObjectImage, Box<dyn Error + Send + Sync>> {
    let (width, height, pixels, all_opaque) = common_image_pixels(&old.pixels, &new.pixels);
    let pixels = RgbaImage::new_common(width, height, pixels, all_opaque)?;
    if let Some(identity) = common_identity(&old.pixels, &new.pixels) {
        pixels.identify_content(identity);
    }
    Ok(ObjectImage {
        filter: None,
        name: Vec::new(),
        pixels,
        alpha: true,
        surface: false,
    })
}

pub(crate) struct PreparedChange {
    image: ObjectImage,
    draw: DrawState,
    common: Option<Box<SceneObject>>,
    duration: u32,
}

impl SceneHost {
    /// 0x22c5 / 0x14007d3c0 cancels the slot object's replacement, restoring factor 256.
    /// 0x22c6 / 0x14007d400 writes whether +14504 or +14508 is active to result 0.
    /// Both take only SP-4, return 0x4004 and do not advance time or yield.
    pub(super) fn control_change(&mut self, call: &mut Call<'_>) -> Result<(), DecodeError> {
        let (pc, command) = (call.pc, call.command);
        let raw = call.argument(4, "object slot")?;
        let slot = u8::try_from(raw)
            .ok()
            .filter(|s| self.objects.contains_key(s))
            .ok_or_else(|| {
                call.error("replacement control needs an existing object in slots 0..255")
            })?;
        if command == 0x2c5 && self.objects[&slot].draw.is_none() {
            return Err(error(
                pc,
                0x22c5,
                "canceling replacement needs a draw state",
            ));
        }
        let active = self.objects[&slot].change.is_some();
        call.complete(0x4004)?;
        if command == 0x2c5 {
            self.objects
                .get_mut(&slot)
                .expect("validated")
                .cancel_change();
        } else {
            call.vm
                .state_mut()
                .set_system_integer(0, u32::from(active))
                .expect("result 0 exists");
        }
        Ok(())
    }

    /// Handles a pending image-change wait command (`0x22c7`) on `vm`, returning `Ok(None)` if
    /// another or no system call is pending.
    ///
    /// Completes immediately with system result `0 = 0` when no replacement is active on the
    /// target slot, or yields with system result `0 = 0` while active. When skippable and effects
    /// are disabled, skip is active/held, or confirm action `0` was released (consuming that
    /// release only on a release-triggered skip), cancels the transition immediately and sets
    /// system result `0 = 1`.
    // 0x22c7 / 0x14007d440: SP-4 slot, SP-8 skippable; active returns 0xa000, inactive result 0 = 0 (0x4008),
    // skipped result 0 = 1 (0xc008, consuming action 0 only on release-triggered skip).
    pub fn try_wait_change(
        &mut self,
        vm: &mut Machine,
        gate: SkipGate,
        input: &mut ActionInput,
    ) -> Result<Option<Step>, DecodeError> {
        let Some((pc, 0x2c7)) = vm.pending_system() else {
            return Ok(None);
        };
        self.handle_wait_change(&mut Call::new(vm, pc, 0x2c7), gate, input)
            .map(|flow| Some(flow.wait_step()))
    }

    pub(crate) fn handle_wait_change(
        &mut self,
        call: &mut Call<'_>,
        gate: SkipGate,
        input: &mut ActionInput,
    ) -> Result<Flow, DecodeError> {
        let raw = call.argument(4, "object slot")?;
        let slot = u8::try_from(raw)
            .ok()
            .filter(|s| self.objects.contains_key(s))
            .ok_or_else(|| {
                call.error("replacement control needs an existing object in slots 0..255")
            })?;
        let skippable = call.argument(8, "skippable")? != 0;
        if self.objects[&slot].change.is_none() {
            let flow = call.finish(0x4008)?;
            call.vm
                .state_mut()
                .set_system_integer(0, 0)
                .expect("result 0 exists");
            return Ok(flow);
        }
        let immediate = !gate.effects || input.skip_held() || gate.skip;
        let released = skippable && !immediate && input.released(0);
        if skippable && (immediate || released) {
            let flow = call.finish(0xc008)?;
            if released {
                input.consume(0);
            }
            call.vm
                .state_mut()
                .set_system_integer(0, 1)
                .expect("result 0 exists");
            self.objects
                .get_mut(&slot)
                .expect("validated")
                .cancel_change();
            return Ok(flow);
        }
        let flow = call.wait(8)?;
        call.vm
            .state_mut()
            .set_system_integer(0, 0)
            .expect("result 0 exists");
        Ok(flow)
    }

    /// Handles a pending timed image-replacement command (`0x22c4`) on `vm` without yielding,
    /// returning `Ok(true)` if handled or `Ok(false)` if not pending.
    // SP-4 unsigned slot, SP-8 name, SP-12 duration, SP-16 manager selector (0 = primary);
    // writes result 0 and returns 0x4010.
    pub fn try_change_image(
        &mut self,
        vm: &mut Machine,
        images: &mut dyn ImageSource,
    ) -> Result<bool, Box<dyn Error + Send + Sync>> {
        let Some((pc, 0x2c4)) = vm.pending_system() else {
            return Ok(false);
        };
        self.handle_change_image(&mut Call::new(vm, pc, 0x2c4), images)?;
        Ok(true)
    }

    pub(crate) fn handle_change_image(
        &mut self,
        call: &mut Call<'_>,
        images: &mut dyn ImageSource,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let pc = call.pc;
        let fail = |why| error(pc, 0x22c4, why);
        let args = [
            call.argument(4, "object slot")?,
            call.argument(8, "image name")?,
            call.argument(12, "duration")?,
            call.argument(16, "image manager")?,
        ];
        let name = call.vm.resolve_string(args[1])?;
        let slot = u8::try_from(args[0]).map_err(|_| fail("replacement slot outside 0..255"))?;
        let Some(_) = self.objects.get(&slot) else {
            call.complete(0x4010)?;
            call.vm
                .state_mut()
                .set_system_integer(0, 0)
                .expect("result 0 exists");
            return Ok(());
        };
        if args[3] != 0 {
            if !self.config.allow_stand_change_table {
                return Err(fail("secondary replacement image manager is not implemented").into());
            }
            // cmvs-20070119 0x4076f0: the stand table (searched after 0x2011 here, see
            // ResourceKind::Image) with its next-read cache armed (0x414030).
            images.cache_next_read()?;
        }
        let prepared =
            self.prepare_image_change(slot, &name, args[2], images, pc, call.opcode())?;
        call.complete(0x4010)?;
        call.vm
            .state_mut()
            .set_system_integer(0, 1)
            .expect("result 0 exists");
        self.commit_image_change(slot, prepared.expect("validated existing slot"));
        Ok(())
    }

    /// Prepare all fallible work before replacing the slot or consuming a VM command.
    pub(crate) fn prepare_image_change(
        &self,
        slot: u8,
        name: &[u8],
        duration: u32,
        images: &mut dyn ImageSource,
        pc: usize,
        opcode: u16,
    ) -> Result<Option<PreparedChange>, Box<dyn Error + Send + Sync>> {
        self.objects
            .get(&slot)
            .map(|old| old.prepare_image_change(name, duration, images, pc, opcode))
            .transpose()
    }

    pub(crate) fn commit_image_change(&mut self, slot: u8, prepared: PreparedChange) {
        self.objects
            .get_mut(&slot)
            .expect("validated slot")
            .commit_image_change(prepared);
    }
}

impl SceneObject {
    pub(crate) fn prepare_image_change(
        &self,
        name: &[u8],
        duration: u32,
        images: &mut dyn ImageSource,
        pc: usize,
        opcode: u16,
    ) -> Result<PreparedChange, Box<dyn Error + Send + Sync>> {
        let fail = |why| error(pc, opcode, why);
        let old = self;
        if old.secondary_image.is_some() {
            return Err(
                fail("replacement of an object with a second texture is not verified").into(),
            );
        }
        let old_image = old
            .image
            .as_ref()
            .ok_or_else(|| fail("replacement needs an existing image"))?;
        let old_draw = old
            .draw
            .as_ref()
            .ok_or_else(|| fail("replacement needs an existing draw state"))?;
        let mut image = load_image(images, name.to_vec(), pc, opcode)?
            .ok_or_else(|| fail("missing replacement image leaves an unmodeled partial object"))?;
        if let Some(filter) = old_image.filter {
            image.apply_filter_cached(filter, images)?;
        }
        // 0x14003c900 copies the first 88 bytes, then 0x14001f520 copies +88..+108 into
        // both the new and the common draw state.
        let mut draw = DrawState {
            words: old_draw.words,
            depth_bias: old_draw.depth_bias,
            texture_mode: old_draw.texture_mode,
            texture_subtract: old_draw.texture_subtract,
            scale_motion: None,
            rotation_track: None,
            opacity_track: None,
            animation: None,
            position_motion: None,
            world_motion: None,
        };
        draw.words[21] = 256;
        fit(&mut draw, old_image, &image);
        let common = if duration != 0 {
            let image = common_image(old_image, &image)?;
            let mut common_draw = DrawState {
                words: old_draw.words,
                depth_bias: old_draw.depth_bias,
                texture_mode: old_draw.texture_mode,
                texture_subtract: old_draw.texture_subtract,
                scale_motion: None,
                rotation_track: None,
                opacity_track: None,
                animation: None,
                position_motion: None,
                world_motion: None,
            };
            common_draw.words[21] = 256;
            fit(&mut common_draw, old_image, &image);
            Some(Box::new(SceneObject {
                image: Some(image),
                draw: Some(common_draw),
                logical_size: old.logical_size,
                ..SceneObject::default()
            }))
        } else {
            None
        };
        Ok(PreparedChange {
            image,
            draw,
            common,
            duration,
        })
    }

    pub(crate) fn commit_image_change(&mut self, prepared: PreparedChange) {
        let PreparedChange {
            image,
            mut draw,
            common,
            duration,
        } = prepared;
        let mut previous = std::mem::take(self);
        previous.cancel_change();
        let old_draw = previous.draw.as_mut().expect("validated draw");
        draw.scale_motion = old_draw.scale_motion.take();
        draw.rotation_track = old_draw.rotation_track.take();
        draw.opacity_track = old_draw.opacity_track.take();
        draw.animation = old_draw.animation.take();
        draw.position_motion = old_draw.position_motion.take();
        draw.world_motion = old_draw.world_motion.take();
        let mut replacement = SceneObject {
            image: Some(image),
            draw: Some(draw),
            logical_size: previous.logical_size,
            ..SceneObject::default()
        };
        if let Some(common) = common {
            replacement.draw.as_mut().expect("new draw").words[21] = 0;
            replacement.change = Some(Box::new(ImageChange {
                previous: Box::new(previous),
                common,
                duration,
                elapsed: 0,
            }));
        }
        *self = replacement;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(width: u32, height: u32, pixels: Vec<u8>) -> ObjectImage {
        ObjectImage {
            filter: None,
            name: b"synthetic".to_vec(),
            pixels: RgbaImage::new(width, height, pixels).unwrap(),
            alpha: true,
            surface: false,
        }
    }

    #[test]
    fn common_area_is_centered_horizontally_top_aligned_and_requires_two_opaque_pixels() {
        let old = image(2, 1, vec![1, 2, 3, 255, 4, 5, 6, 254]);
        let new = image(
            4,
            2,
            vec![
                10, 11, 12, 255, 20, 21, 22, 255, 30, 31, 32, 255, 40, 41, 42, 255, 50, 51, 52,
                255, 60, 61, 62, 255, 70, 71, 72, 255, 80, 81, 82, 255,
            ],
        );
        let common = common_image(&old, &new).unwrap();
        assert_eq!((common.pixels.width(), common.pixels.height()), (2, 1));
        assert_eq!(common.pixels.pixels(), &[20, 21, 22, 255, 0, 0, 0, 0]);
        assert!(!common.pixels.is_opaque());
        assert!(common.pixels.is_premultiplied_identity());
        assert!(common.pixels.is_transient());
        let reverse = common_image(&new, &old).unwrap();
        assert_eq!(reverse.pixels.pixels(), &[1, 2, 3, 255, 0, 0, 0, 0]);
    }

    #[test]
    fn common_image_simd_matches_scalar_across_widths_and_sets_fast_identity() {
        // Use coprime alpha cycles (`old`: len 3, `new`: len 5) that both include 255 frequently
        // so every SIMD vector mixes retained opaque lanes (255, 255) with rejected neighbors.
        let old_alphas = [255u8, 254, 0];
        let new_alphas = [255u8, 255, 128, 254, 1];
        for width in [1u32, 3, 4, 7, 8, 9, 15, 16, 17, 33, 65] {
            for height in [1u32, 3] {
                let make = |seed: u8, w: u32, alphas: &[u8], force_opaque: bool| {
                    let mut px = Vec::with_capacity((w * height * 4) as usize);
                    for y in 0..height as usize {
                        for x in 0..w as usize {
                            let i = y * w as usize + x;
                            let a = if force_opaque {
                                255
                            } else {
                                alphas[(x + y) % alphas.len()]
                            };
                            px.extend_from_slice(&[
                                (i as u8).wrapping_mul(13).wrapping_add(seed),
                                (i as u8).wrapping_mul(29).wrapping_add(seed),
                                (i as u8).wrapping_mul(43).wrapping_add(seed),
                                a,
                            ]);
                        }
                    }
                    image(w, height, px)
                };
                for (extra_w, force_opaque) in [(0, false), (0, true), (6, false)] {
                    let old = make(3, width + extra_w, &old_alphas, force_opaque);
                    let new = make(11, width, &new_alphas, force_opaque);
                    let common = common_image(&old, &new).unwrap();
                    let old_x = ((old.pixels.width() - width) >> 1) as usize;
                    let mut expected = vec![0u8; (width * height * 4) as usize];
                    let mut expected_opaque = true;
                    let mut retained = 0usize;
                    let mut cleared = 0usize;
                    for y in 0..height as usize {
                        for x in 0..width as usize {
                            let ao = (y * old.pixels.width() as usize + old_x + x) * 4;
                            let bo = (y * width as usize + x) * 4;
                            let a = &old.pixels.pixels()[ao..ao + 4];
                            let b = &new.pixels.pixels()[bo..bo + 4];
                            if a[3] == 255 && b[3] == 255 {
                                expected[bo..bo + 4].copy_from_slice(b);
                                retained += 1;
                            } else {
                                expected_opaque = false;
                                cleared += 1;
                            }
                        }
                    }
                    if !force_opaque && width >= 16 {
                        assert!(
                            retained > 0 && cleared > 0,
                            "width={width} extra_w={extra_w}: expected mixed retained ({retained}) and cleared ({cleared}) SIMD lanes"
                        );
                    }
                    assert_eq!(common.pixels.pixels(), expected.as_slice());
                    assert_eq!(common.pixels.is_opaque(), expected_opaque);
                    assert!(common.pixels.is_premultiplied_identity());
                    assert!(common.pixels.is_transient());
                    // Unidentified inputs (e.g. CPU-only host with decoded cache disabled) must
                    // NOT be eagerly hashed; `common`'s digest remains lazy until requested.
                    assert!(old.pixels.existing_cache_key().is_none());
                    assert!(new.pixels.existing_cache_key().is_none());
                    assert!(common.pixels.existing_cache_key().is_none());

                    // When both sources already carry identities (normal decoded-cache path),
                    // `common` derives a deterministic fast identity without hashing its pixels.
                    old.pixels.identify_content(u128::from(width) * 101 + 1);
                    new.pixels.identify_content(u128::from(width) * 101 + 2);
                    let identified = common_image(&old, &new).unwrap();
                    let again = common_image(&old, &new).unwrap();
                    assert!(identified.pixels.existing_cache_key().is_some());
                    assert_eq!(identified.pixels.cache_key(), again.pixels.cache_key());
                    assert_ne!(
                        identified.pixels.content_digest(),
                        content_hash(identified.pixels.pixels())
                    );
                }
            }
        }
    }

    #[test]
    fn resizing_resets_crop_and_nonzero_horizontal_origin_but_preserves_other_words() {
        let old = image(2, 1, vec![255; 8]);
        let new = image(4, 2, vec![255; 32]);
        for origin in [0, 1, u32::MAX] {
            let mut draw = DrawState::default();
            draw.words[2..8].copy_from_slice(&[1, 1, 1, 1, origin, 99]);
            draw.words[11..14].copy_from_slice(&[1, 2, 3]);
            let mut expected = draw.clone();
            fit(&mut draw, &old, &old);
            assert_eq!(draw, expected);
            fit(&mut draw, &old, &new);
            expected.words[2..6].copy_from_slice(&[0, 0, 4, 2]);
            expected.words[6] = if origin == 0 { 0 } else { 2 };
            assert_eq!(draw, expected);
        }
    }
}
