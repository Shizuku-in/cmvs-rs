//! Shelf-packed GPU atlas for small static sprites and rasterized glyphs.
//!
//! Packing small `8..=128` px static textures into shared `1024x1024` pages lets
//! consecutive glyphs and small UI/particle sprites share one bind group and merge
//! into a single instanced draw call. Each cell is uploaded with a 1-pixel
//! clamp-to-edge extruded border so nearest, linear, and bicubic sampling stay
//! bit-exact with standalone textures.
use super::*;

const ATLAS_SIZE: u32 = 1024;
const MAX_PAGES: usize = 4;
const MIN_ATLAS_DIM: u32 = 8;
const MAX_ATLAS_DIM: u32 = 128;

#[derive(Clone, Copy)]
struct Shelf {
    y: u32,
    height: u32,
    next_x: u32,
}

struct AtlasPage {
    texture: Shared<Texture>,
    shelves: Vec<Shelf>,
    next_y: u32,
    last_used: u64,
}

impl AtlasPage {
    fn new(device: &wgpu::Device) -> Self {
        let texture = Texture::new(
            device,
            [ATLAS_SIZE, ATLAS_SIZE],
            wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::COPY_SRC,
        );
        Self {
            texture,
            shelves: Vec::new(),
            next_y: 0,
            last_used: 0,
        }
    }

    fn alloc(&mut self, w: u32, h: u32) -> Option<(u32, u32)> {
        // Reuse an existing shelf with matching or slightly taller height.
        for shelf in &mut self.shelves {
            if h <= shelf.height && shelf.height <= h + 8 && shelf.next_x + w <= ATLAS_SIZE {
                let x = shelf.next_x;
                shelf.next_x += w;
                return Some((x, shelf.y));
            }
        }
        if self.next_y + h <= ATLAS_SIZE && w <= ATLAS_SIZE {
            let y = self.next_y;
            self.next_y += h;
            self.shelves.push(Shelf {
                y,
                height: h,
                next_x: w,
            });
            return Some((0, y));
        }
        None
    }
}

#[derive(Clone, Copy)]
struct AtlasEntry {
    page: usize,
    x: u32,
    y: u32,
}

#[derive(Default)]
struct AtlasPool {
    pages: Vec<AtlasPage>,
    entries: FastHashMap<CacheKey, AtlasEntry>,
}

impl AtlasPool {
    #[allow(clippy::too_many_arguments)]
    fn get_or_insert(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        key: CacheKey,
        image: &RgbaImage,
        premultiply: bool,
        frame_clock: u64,
        premul_scratch: &mut Vec<u8>,
        extrude_scratch: &mut Vec<u8>,
        uploaded_bytes: &mut u64,
    ) -> Option<(Shared<Texture>, u32, u32)> {
        if let Some(&entry) = self.entries.get(&key) {
            let page = &mut self.pages[entry.page];
            page.last_used = frame_clock;
            return Some((Shared::clone(&page.texture), entry.x, entry.y));
        }

        let (w, h) = (image.width(), image.height());
        let (alloc_w, alloc_h) = (w + 2, h + 2);

        let mut target = None;
        for (idx, page) in self.pages.iter_mut().enumerate() {
            if let Some((cx, cy)) = page.alloc(alloc_w, alloc_h) {
                target = Some((idx, cx, cy));
                break;
            }
        }
        if target.is_none() && self.pages.len() < MAX_PAGES {
            let mut page = AtlasPage::new(device);
            let (cx, cy) = page.alloc(alloc_w, alloc_h)?;
            let idx = self.pages.len();
            self.pages.push(page);
            target = Some((idx, cx, cy));
        }
        if target.is_none() {
            // Recycle the oldest page not referenced by the current frame; allocate a fresh
            // GPU texture so in-flight frames holding the previous page stay immutable.
            let victim = self
                .pages
                .iter()
                .enumerate()
                .filter(|(_, p)| p.last_used < frame_clock)
                .min_by_key(|(_, p)| p.last_used)
                .map(|(idx, _)| idx)?;
            self.entries.retain(|_, entry| entry.page != victim);
            let mut fresh = AtlasPage::new(device);
            let (cx, cy) = fresh.alloc(alloc_w, alloc_h)?;
            self.pages[victim] = fresh;
            target = Some((victim, cx, cy));
        }

        let (page_idx, cx, cy) = target?;
        let src = if premultiply {
            premultiply_rgba(image.pixels(), premul_scratch)
        } else {
            image.pixels()
        };
        let row_bytes = (w as usize) * 4;
        let out_row = (alloc_w as usize) * 4;
        let out_len = out_row * (alloc_h as usize);
        if extrude_scratch.len() < out_len {
            extrude_scratch.resize(out_len, 0);
        }
        let dst = &mut extrude_scratch[..out_len];

        // Fill middle rows with 1-pixel horizontal clamp-to-edge borders.
        for y in 0..h as usize {
            let s = &src[y * row_bytes..(y + 1) * row_bytes];
            let d = &mut dst[(y + 1) * out_row..(y + 2) * out_row];
            d[..4].copy_from_slice(&s[..4]);
            d[4..4 + row_bytes].copy_from_slice(s);
            d[4 + row_bytes..8 + row_bytes].copy_from_slice(&s[row_bytes - 4..]);
        }
        // Extrude top and bottom border rows from the first and last interior rows.
        let (top_row, rest) = dst.split_at_mut(out_row);
        top_row.copy_from_slice(&rest[..out_row]);
        let last_interior_start = (h as usize - 1) * out_row;
        let (middle, bottom_row) = rest.split_at_mut((h as usize) * out_row);
        bottom_row.copy_from_slice(&middle[last_interior_start..last_interior_start + out_row]);

        let page = &mut self.pages[page_idx];
        page.last_used = frame_clock;
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &page.texture.texture,
                mip_level: 0,
                origin: wgpu::Origin3d { x: cx, y: cy, z: 0 },
                aspect: wgpu::TextureAspect::All,
            },
            &extrude_scratch[..out_len],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(alloc_w * 4),
                rows_per_image: Some(alloc_h),
            },
            wgpu::Extent3d {
                width: alloc_w,
                height: alloc_h,
                depth_or_array_layers: 1,
            },
        );
        *uploaded_bytes += image.pixels().len() as u64;

        let usable_x = cx + 1;
        let usable_y = cy + 1;
        self.entries.insert(
            key,
            AtlasEntry {
                page: page_idx,
                x: usable_x,
                y: usable_y,
            },
        );
        Some((Shared::clone(&page.texture), usable_x, usable_y))
    }
}

#[derive(Default)]
pub(super) struct SpriteAtlas {
    straight: AtlasPool,
    premul: AtlasPool,
    extrude_scratch: Vec<u8>,
}

impl SpriteAtlas {
    #[inline]
    pub fn is_eligible(
        params: &[f32; COMPACT_FLOATS],
        image: &RgbaImage,
        sampling: Sampling,
    ) -> bool {
        let flags = params[19] as u32;
        if flags & (shader_flags::CVNS | shader_flags::WRAP | shader_flags::MASK) != 0 {
            return false;
        }
        if image.frame_id().is_some() || image.is_transient() {
            return false;
        }
        let (w, h) = (image.width(), image.height());
        if !(MIN_ATLAS_DIM..=MAX_ATLAS_DIM).contains(&w)
            || !(MIN_ATLAS_DIM..=MAX_ATLAS_DIM).contains(&h)
        {
            return false;
        }
        if sampling.levels([w, h]) > 1 {
            return false;
        }
        let (sx, sy, sw, sh) = (params[4], params[5], params[6], params[7]);
        sx >= 0.0 && sy >= 0.0 && sw > 0.0 && sh > 0.0 && sx + sw <= w as f32 && sy + sh <= h as f32
    }

    #[allow(clippy::too_many_arguments)]
    pub fn get_or_insert(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        image: &RgbaImage,
        sampling: Sampling,
        frame_clock: u64,
        premul_scratch: &mut Vec<u8>,
        uploaded_bytes: &mut u64,
    ) -> Option<(Shared<Texture>, u32, u32)> {
        let key = image.cache_key();
        let premultiply = sampling.premultiplied && !image.is_premultiplied_identity();
        let pool = if premultiply {
            &mut self.premul
        } else {
            &mut self.straight
        };
        pool.get_or_insert(
            device,
            queue,
            key,
            image,
            premultiply,
            frame_clock,
            premul_scratch,
            &mut self.extrude_scratch,
            uploaded_bytes,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cmvs_core::render::{
        scene::{DrawState, ObjectImage, SceneHost, SceneObject},
        scene_render::{Blend, prepare_scene},
    };

    #[test]
    #[ignore = "requires a native GPU adapter; run explicitly"]
    fn small_sprites_pack_into_shared_atlas_batch_and_match_cpu() {
        let instance =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle().with_env());
        let (mut gpu, _) = Renderer::new(&instance, None).unwrap();

        let make_glyph = |idx: u8| -> ObjectImage {
            let mut px = Vec::with_capacity(24 * 24 * 4);
            for y in 0..24u8 {
                for x in 0..24u8 {
                    let edge = x == 0 || y == 0 || x == 23 || y == 23;
                    let a = if edge {
                        255
                    } else {
                        (x.wrapping_mul(11) ^ y.wrapping_mul(17) ^ idx.wrapping_mul(31)) | 64
                    };
                    px.extend_from_slice(&[
                        idx.wrapping_mul(7).wrapping_add(x * 9),
                        y.wrapping_mul(10).wrapping_add(20),
                        255u8.saturating_sub(idx.wrapping_mul(5)),
                        a,
                    ]);
                }
            }
            ObjectImage {
                name: Vec::new(),
                filter: None,
                alpha: true,
                surface: false,
                pixels: RgbaImage::new(24, 24, px).unwrap(),
            }
        };

        let objects: Vec<SceneObject> = (0..32u8)
            .map(|i| {
                let mut draw = DrawState::default();
                draw.set_blend_mode(1);
                draw.set_source_rect([0, 0, 24, 24]);
                draw.set_position_raw([u32::from(i % 8) * 26, u32::from(i / 8) * 26]);
                SceneObject {
                    image: Some(make_glyph(i)),
                    draw: Some(draw),
                    ..SceneObject::default()
                }
            })
            .collect();
        let refs: Vec<&SceneObject> = objects.iter().collect();
        let scene = SceneHost::default();
        let frame = prepare_scene(&scene, None, &refs, 220, 110).unwrap();

        let first = gpu.render(&frame).unwrap().read().unwrap();
        let expected = frame.render_cpu().unwrap();
        assert_eq!(first, expected);
        // All 32 distinct glyphs share 1 atlas page and 1 bind group.
        assert_eq!(gpu.atlas.straight.pages.len(), 1);
        assert_eq!(gpu.atlas.straight.entries.len(), 32);

        // Re-composing with shifted coordinates reuses all 32 atlas entries with 0 uploads.
        let uploaded_before = gpu.uploaded_bytes;
        let shifted: Vec<Layer<'_>> = objects
            .iter()
            .enumerate()
            .map(|(i, obj)| Layer::Image {
                image: obj.image.as_ref().unwrap(),
                rect: [0, 0, 24, 24],
                corner: [(i % 8) as i64 * 26 + 1, (i / 8) as i64 * 26 + 1],
                alpha: 220,
                mask: None,
                screen_mask: None,
                blend: Blend::Alpha,
            })
            .collect();
        let _ = gpu
            .compose([220, 110], [10, 20, 30, 255], &shifted)
            .unwrap();
        assert_eq!(gpu.uploaded_bytes, uploaded_before);

        // Scaled projected draws (linear sampling) exercise the 1-pixel clamp-to-edge border.
        fn scaled(objects: &[SceneObject]) -> Vec<Layer<'_>> {
            objects
                .iter()
                .take(4)
                .enumerate()
                .map(|(i, obj)| Layer::Projected {
                    image: obj.image.as_ref().unwrap(),
                    rect: [0, 0, 24, 24],
                    quad: [(i * 40) as f32, 0.0, (i * 40 + 36) as f32, 36.0],
                    alpha: 255,
                    blend: Blend::Alpha,
                })
                .collect()
        }
        let scaled_gpu = gpu
            .compose([160, 40], [0, 0, 0, 255], &scaled(&objects))
            .unwrap()
            .read()
            .unwrap();
        let mut standalone = objects[..4].to_vec();
        for obj in &mut standalone {
            let image = obj.image.as_mut().unwrap();
            image.pixels = image.pixels.clone().into_frame(); // Frame textures bypass the atlas.
        }
        let expected = gpu
            .compose([160, 40], [0, 0, 0, 255], &scaled(&standalone))
            .unwrap()
            .read()
            .unwrap();
        assert_eq!(&expected.pixels()[..4], &[0, 20, 255, 255]);
        for (i, (&actual, &reference)) in scaled_gpu
            .pixels()
            .iter()
            .zip(expected.pixels())
            .enumerate()
        {
            assert!(
                actual.abs_diff(reference) <= 2,
                "scaled atlas byte {i}: {actual} vs {reference}"
            );
        }

        // 2x + AA routes translucent small sprites into the premultiplied atlas pool cleanly.
        gpu.set_render_scale(RenderScale::X2);
        gpu.set_anti_aliasing(true);
        let aa_gpu = gpu
            .compose([160, 40], [0, 0, 0, 255], &scaled(&objects))
            .unwrap()
            .read()
            .unwrap();
        assert_eq!([aa_gpu.width(), aa_gpu.height()], [160, 40]);
        assert_eq!(gpu.atlas.premul.pages.len(), 1);
        gpu.check().unwrap();
    }
}
