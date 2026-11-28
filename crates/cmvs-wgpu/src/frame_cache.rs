//! Only the last completed composition is reusable. Shader parameters describe the
//! actual draws (including mask coverage), and immutable textures already have keys.
use super::*;
use cmvs_core::render::raster::content_hash;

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

pub(super) fn draw_fingerprint(
    commands: &[Layer<'_>],
    size: [u32; 2],
    bytes: &mut Vec<u8>,
) -> u128 {
    bytes.clear();
    for command in commands {
        let draw = shader_draw(command, size);
        bytes.push(draw.blend as u8);
        for value in draw.used_params() {
            bytes.extend_from_slice(&value.to_le_bytes());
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
    }
    content_hash(bytes)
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
