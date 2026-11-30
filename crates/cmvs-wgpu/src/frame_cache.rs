//! Only the last completed composition is reusable. Shader parameters describe the
//! actual draws (including mask transition progress), and immutable textures already have keys.
use super::*;
use cmvs_core::render::{
    raster::content_hash,
    scene_render::shader::{COMPACT_FLOATS, shader_draw_compact},
};

#[derive(PartialEq, Eq)]
pub(super) enum FrameKey {
    Scene {
        size: [u32; 2],
        clear: [u8; 4],
        render_size: [u32; 2],
        scale: RenderScale,
        aa: bool,
        draws: u128,
    },
    Movie(CacheKey, [u32; 2], ScaleFilter),
}

pub(super) struct PreparedScene {
    pub draws: u128,
    pub cvns_count: usize,
    pub mask_count: usize,
}

/// Builds compact shader draws once while simultaneously hashing the frame fingerprint,
/// avoiding a second `shader_draw` pass when the frame cache misses.
pub(super) fn prepare_and_fingerprint(
    commands: &[Layer<'_>],
    size: [u32; 2],
    prepared: &mut Vec<PreparedDraw>,
    bytes: &mut Vec<u8>,
) -> PreparedScene {
    prepared.clear();
    prepared.reserve(commands.len());
    bytes.clear();
    bytes.reserve(commands.len().saturating_mul(144));
    let mut cvns_count = 0usize;
    let mut mask_count = 0usize;
    let mut param_buf = [0u8; COMPACT_FLOATS * 4];
    for command in commands {
        let draw = shader_draw_compact(command, size);
        if draw.flags() & shader_flags::CVNS != 0 {
            cvns_count += 1;
        }
        bytes.push(draw.blend as u8);
        let used = draw.used_params();
        for (dst, &value) in param_buf.as_chunks_mut::<4>().0.iter_mut().zip(used) {
            *dst = value.to_le_bytes();
        }
        bytes.extend_from_slice(&param_buf[..used.len() * 4]);
        if let Some(m) = draw.mask {
            mask_count += 1;
            bytes.push(u8::from(m.put));
            bytes.extend_from_slice(&m.progress().to_le_bytes());
        }
        for image in draw.textures {
            match image.map(RgbaImage::cache_key) {
                None => bytes.push(0),
                Some(CacheKey::Frame(id)) => {
                    bytes.push(1);
                    bytes.extend_from_slice(&id.to_le_bytes());
                }
                Some(CacheKey::Content(hash, w, h)) => {
                    bytes.push(2);
                    bytes.extend_from_slice(&hash.to_le_bytes());
                    bytes.extend_from_slice(&w.to_le_bytes());
                    bytes.extend_from_slice(&h.to_le_bytes());
                }
            }
        }
        prepared.push(PreparedDraw {
            params: draw.params,
            blend: draw.blend,
            tex_slots: [0; 3],
            mask_offset: 0,
        });
    }
    PreparedScene {
        draws: content_hash(bytes),
        cvns_count,
        mask_count,
    }
}

#[cfg(test)]
pub(super) fn draw_fingerprint(
    commands: &[Layer<'_>],
    size: [u32; 2],
    bytes: &mut Vec<u8>,
) -> u128 {
    let mut prepared = Vec::new();
    prepare_and_fingerprint(commands, size, &mut prepared, bytes).draws
}

#[cfg(test)]
mod tests {
    use super::*;
    use cmvs_core::render::{
        scene::{MaskTransition, ObjectImage},
        scene_render::Blend,
    };

    #[test]
    fn masked_draws_track_transition_progress_textures_and_queue_order() {
        let image = ObjectImage {
            pixels: RgbaImage::new(1, 1, vec![30, 80, 10, 255]).unwrap(),
            name: Vec::new(),
            filter: None,
            alpha: true,
            surface: false,
        };
        let mut mask = MaskTransition {
            put: true,
            slot: 0,
            ramp: 100,
            width: 20,
            elapsed: 40,
            mask: image.clone(),
        };
        let key = |mask: &MaskTransition, source: &ObjectImage, reverse| {
            let layer = |x| Layer::Image {
                image: source,
                rect: [0, 0, 1, 1],
                corner: [x, 0],
                alpha: 192,
                mask: Some(mask),
                screen_mask: None,
                blend: Blend::Alpha,
            };
            let mut draws = [layer(0), layer(1)];
            if reverse {
                draws.reverse();
            }
            draw_fingerprint(&draws, [2, 1], &mut Vec::new())
        };
        let first = key(&mask, &image, false);
        assert_eq!(first, key(&mask.clone(), &image.clone(), false));
        assert_ne!(first, key(&mask, &image, true));
        let mut movie = image.clone();
        movie.pixels = movie.pixels.into_frame();
        assert_ne!(first, key(&mask, &movie, false));
        mask.elapsed += 1;
        assert_ne!(first, key(&mask, &image, false));
    }
}
