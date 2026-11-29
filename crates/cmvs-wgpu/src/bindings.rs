//! Reusable scene uniforms and texture bindings. Queue writes precede each scene's
//! submission, so later frames can reuse the buffer without a CPU/GPU idle wait.
use super::*;
use cmvs_core::render::{
    scene::MaskTransition,
    scene_render::shader::{COMPACT_FLOATS, MASK_FLOATS},
};
use std::hash::{BuildHasherDefault, Hasher};

pub(super) const COMPACT_PARAM_BYTES: u64 = (COMPACT_FLOATS * 4) as u64;
pub(super) const MASK_LUT_BYTES: u64 = (MASK_FLOATS * 4) as u64;
const MAX_CACHED_GROUPS: usize = 1024;

/// Lightweight non-cryptographic hasher for internal integer/ID texture & bind-group keys.
#[derive(Default)]
pub(super) struct FastHasher(u64);

impl FastHasher {
    #[inline(always)]
    fn mix(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

impl Hasher for FastHasher {
    #[inline(always)]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline(always)]
    fn write(&mut self, bytes: &[u8]) {
        let (chunks, rem) = bytes.as_chunks::<8>();
        for &chunk in chunks {
            self.mix(u64::from_ne_bytes(chunk));
        }
        if !rem.is_empty() {
            let mut tail = [0u8; 8];
            tail[..rem.len()].copy_from_slice(rem);
            self.mix(u64::from_ne_bytes(tail));
        }
    }

    #[inline(always)]
    fn write_u8(&mut self, i: u8) {
        self.mix(u64::from(i));
    }

    #[inline(always)]
    fn write_u32(&mut self, i: u32) {
        self.mix(u64::from(i));
    }

    #[inline(always)]
    fn write_u64(&mut self, i: u64) {
        self.mix(i);
    }

    #[inline(always)]
    fn write_u128(&mut self, i: u128) {
        self.mix(i as u64);
        self.mix((i >> 64) as u64);
    }

    #[inline(always)]
    fn write_usize(&mut self, i: usize) {
        self.mix(i as u64);
    }
}

pub(super) type FastHashMap<K, V> = HashMap<K, V, BuildHasherDefault<FastHasher>>;
type GroupKey = ([u64; 3], bool);

struct Group {
    key: GroupKey,
    binding: wgpu::BindGroup,
    textures: [Option<Weak<Texture>>; 3],
    last_used: u64,
}

impl Group {
    #[inline(always)]
    fn is_live(&self) -> bool {
        self.textures
            .iter()
            .all(|tex| tex.as_ref().is_none_or(|weak| Weak::strong_count(weak) > 0))
    }
}

pub(super) struct DrawBindings {
    buffer: wgpu::Buffer,
    stride: u64,
    data: Vec<u8>,
    mask_buffer: wgpu::Buffer,
    mask_stride: u64,
    mask_data: Vec<u8>,
    white_id: u64,
    samplers: [wgpu::Sampler; 2],
    groups: Vec<Group>,
    group_index: FastHashMap<GroupKey, usize>,
    use_clock: u64,
}

impl DrawBindings {
    pub fn new(device: &wgpu::Device, white_id: u64) -> Self {
        let alignment = u64::from(device.limits().min_uniform_buffer_offset_alignment);
        let stride = COMPACT_PARAM_BYTES.div_ceil(alignment) * alignment;
        let mask_stride = MASK_LUT_BYTES.div_ceil(alignment) * alignment;
        Self {
            buffer: Self::buffer(device, "scene parameters", stride),
            stride,
            data: Vec::new(),
            mask_buffer: Self::buffer(device, "scene mask coverage", mask_stride),
            mask_stride,
            mask_data: Vec::new(),
            white_id,
            samplers: [wgpu::AddressMode::ClampToEdge, wgpu::AddressMode::Repeat].map(|address| {
                device.create_sampler(&wgpu::SamplerDescriptor {
                    address_mode_u: address,
                    address_mode_v: address,
                    mag_filter: wgpu::FilterMode::Linear,
                    min_filter: wgpu::FilterMode::Linear,
                    mipmap_filter: wgpu::MipmapFilterMode::Linear,
                    ..Default::default()
                })
            }),
            groups: Vec::new(),
            group_index: FastHashMap::default(),
            use_clock: 0,
        }
    }

    fn buffer(device: &wgpu::Device, label: &'static str, size: u64) -> wgpu::Buffer {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        })
    }

    pub fn prepare(
        &mut self,
        device: &wgpu::Device,
        count: usize,
        mask_count: usize,
    ) -> Result<()> {
        let size = (count as u64)
            .checked_mul(self.stride)
            .ok_or("scene parameters exceed buffer limits")?;
        let mask_size = (mask_count as u64)
            .checked_mul(self.mask_stride)
            .ok_or("scene mask parameters exceed buffer limits")?;
        // Dynamic offsets are u32 even on devices with larger buffer limits.
        let limit = device.limits().max_buffer_size.min(u64::from(u32::MAX)) & !3;
        if size > limit {
            return Err(format!("scene parameters exceed buffer limits: {count} draws, stride {}, requested {size} bytes, limit {limit}", self.stride).into());
        }
        if mask_size > limit {
            return Err(format!("scene mask parameters exceed buffer limits: {mask_count} masks, stride {}, requested {mask_size} bytes, limit {limit}", self.mask_stride).into());
        }
        let mut reallocated = false;
        if size > self.buffer.size() {
            self.buffer = Self::buffer(
                device,
                "scene parameters",
                size.next_power_of_two().min(limit),
            );
            reallocated = true;
        }
        if mask_size > self.mask_buffer.size() {
            self.mask_buffer = Self::buffer(
                device,
                "scene mask coverage",
                mask_size.next_power_of_two().min(limit),
            );
            reallocated = true;
        }
        if reallocated {
            self.clear(); // Bindings refer to the previous uniform buffers.
        }
        self.data.resize(size as usize, 0);
        self.mask_data.resize(mask_size as usize, 0);
        self.use_clock = self.use_clock.wrapping_add(1);
        Ok(())
    }

    #[inline]
    pub fn write(&mut self, index: usize, params: &[f32; COMPACT_FLOATS]) -> u32 {
        let offset = index * self.stride as usize;
        let dst = &mut self.data[offset..offset + COMPACT_PARAM_BYTES as usize];
        for (bytes, &value) in dst.as_chunks_mut::<4>().0.iter_mut().zip(params) {
            *bytes = value.to_le_bytes();
        }
        offset as u32
    }

    pub fn write_mask(&mut self, mask_index: usize, mask: &MaskTransition) -> u32 {
        let offset = mask_index * self.mask_stride as usize;
        let mut table = [0f32; MASK_FLOATS];
        mask.fill_coverage(&mut table);
        let dst = &mut self.mask_data[offset..offset + MASK_LUT_BYTES as usize];
        for (bytes, &value) in dst.as_chunks_mut::<4>().0.iter_mut().zip(&table) {
            *bytes = value.to_le_bytes();
        }
        offset as u32
    }

    pub fn ensure_group(
        &mut self,
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        textures: [&Shared<Texture>; 3],
        wrap: bool,
    ) -> usize {
        let key = ([textures[0].id, textures[1].id, textures[2].id], wrap);
        if let Some(&slot) = self.group_index.get(&key) {
            self.groups[slot].last_used = self.use_clock;
            return slot;
        }
        let binding = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("scene textures"),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &self.buffer,
                        offset: 0,
                        size: wgpu::BufferSize::new(COMPACT_PARAM_BYTES),
                    }),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&textures[0].view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&textures[1].view),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::TextureView(&textures[2].view),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: wgpu::BindingResource::Sampler(&self.samplers[usize::from(wrap)]),
                },
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &self.mask_buffer,
                        offset: 0,
                        size: wgpu::BufferSize::new(MASK_LUT_BYTES),
                    }),
                },
            ],
        });
        let slot = self.groups.len();
        let white_id = self.white_id;
        self.groups.push(Group {
            key,
            binding,
            textures: textures.map(|tex| (tex.id != white_id).then(|| Shared::downgrade(tex))),
            last_used: self.use_clock,
        });
        self.group_index.insert(key, slot);
        slot
    }

    #[inline(always)]
    pub fn group_by_index(&self, slot: usize) -> &wgpu::BindGroup {
        &self.groups[slot].binding
    }

    pub fn upload(&self, queue: &wgpu::Queue) {
        if !self.data.is_empty() {
            queue.write_buffer(&self.buffer, 0, &self.data);
        }
        if !self.mask_data.is_empty() {
            queue.write_buffer(&self.mask_buffer, 0, &self.mask_data);
        }
    }

    /// Drops any bind group referencing an evicted, cleared, or transient uncached texture
    /// (detected via expired `Weak<Texture>` handles) and enforces a bounded LRU cap,
    /// while preserving live cached-texture bind groups across frames to avoid recreation.
    pub fn prune_expired(&mut self) {
        let mut i = 0;
        while i < self.groups.len() {
            if self.groups[i].is_live() {
                i += 1;
            } else {
                let removed = self.groups.swap_remove(i);
                self.group_index.remove(&removed.key);
                if i < self.groups.len() {
                    let moved_key = self.groups[i].key;
                    if let Some(slot) = self.group_index.get_mut(&moved_key) {
                        *slot = i;
                    }
                }
            }
        }
        if self.groups.len() > MAX_CACHED_GROUPS {
            self.groups
                .sort_unstable_by_key(|group| std::cmp::Reverse(group.last_used));
            self.groups.truncate(MAX_CACHED_GROUPS);
            self.group_index.clear();
            for (slot, group) in self.groups.iter().enumerate() {
                self.group_index.insert(group.key, slot);
            }
        }
    }

    pub fn clear(&mut self) {
        self.groups.clear();
        self.group_index.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cmvs_core::render::scene_render::Blend;

    #[test]
    #[ignore = "requires a native GPU adapter; run explicitly"]
    fn reused_bindings_preserve_offsets_and_pending_frames() {
        let instance =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle().with_env());
        let (mut gpu, _) = Renderer::new(&instance, None).unwrap();
        let render = |gpu: &mut Renderer, count: usize, red: u8| {
            let layers: Vec<_> = (0..count)
                .map(|i| Layer::Solid {
                    rect: [i as i64, 0, 1, 1],
                    color: [red + i as u8, 40, 80],
                    alpha: 255,
                    screen_mask: None,
                    blend: Blend::Replace,
                })
                .collect();
            gpu.compose([8, 1], [0, 0, 0, 255], &layers).unwrap()
        };
        let first = render(&mut gpu, 1, 10);
        let first_buffer = gpu.bindings.buffer.clone();
        let grown = render(&mut gpu, 5, 20);
        assert_ne!(gpu.bindings.buffer, first_buffer);
        assert_eq!(gpu.bindings.groups.len(), 1);
        let buffer = gpu.bindings.buffer.clone();
        let solid_group = gpu.bindings.groups[0].binding.clone();
        let reused = render(&mut gpu, 5, 30);
        assert_eq!(gpu.bindings.buffer, buffer);
        assert_eq!(gpu.bindings.groups[0].binding, solid_group);
        let smaller = render(&mut gpu, 3, 50);

        // Eviction must not leave bindings to the old texture resident in the cache,
        // while live cached textures retain their bind group across frames.
        let sprite = cmvs_core::render::scene::ObjectImage {
            name: Vec::new(),
            filter: None,
            alpha: true,
            surface: false,
            pixels: RgbaImage::new(1, 1, vec![90, 40, 80, 255]).unwrap(),
        };
        let render_sprite = |gpu: &mut Renderer| {
            gpu.compose(
                [8, 1],
                [0, 0, 0, 255],
                &[Layer::Image {
                    image: &sprite,
                    rect: [0, 0, 1, 1],
                    corner: [0, 0],
                    alpha: 255,
                    mask: None,
                    screen_mask: None,
                    blend: Blend::Replace,
                }],
            )
            .unwrap()
        };
        let cached_sprite = render_sprite(&mut gpu);
        assert_eq!(gpu.bindings.groups.len(), 2);
        let sprite_group = gpu
            .bindings
            .groups
            .iter()
            .find(|g| g.binding != solid_group)
            .unwrap()
            .binding
            .clone();
        // Alternating back to solid layers keeps the cached sprite bind group alive.
        let replaced = render(&mut gpu, 2, 60);
        assert_eq!(gpu.bindings.groups.len(), 2);
        let reused_sprite = render_sprite(&mut gpu);
        assert!(
            gpu.bindings
                .groups
                .iter()
                .any(|g| g.binding == sprite_group)
        );
        // Clearing the texture cache immediately prunes the dead sprite's bind group.
        gpu.cache.clear();
        gpu.cache_bytes = 0;
        let evicted_sprite = render_sprite(&mut gpu);
        assert_eq!(gpu.bindings.groups.len(), 2);
        assert!(
            !gpu.bindings
                .groups
                .iter()
                .any(|g| g.binding == sprite_group)
        );
        gpu.cache.clear();
        gpu.cache_bytes = 0;
        let empty = render(&mut gpu, 0, 0);
        assert_eq!(gpu.bindings.groups.len(), 1);
        assert_eq!(gpu.bindings.groups[0].binding, solid_group);

        for frame in [cached_sprite, reused_sprite, evicted_sprite] {
            assert_eq!(&frame.read().unwrap().pixels()[..4], &[90, 40, 80, 255]);
        }

        // No waits/readbacks between submissions: overwriting or reallocating the
        // uniform buffer must not change any previously submitted logical frame.
        for (frame, count, red) in [
            (first, 1, 10),
            (grown, 5, 20),
            (reused, 5, 30),
            (smaller, 3, 50),
            (replaced, 2, 60),
            (empty, 0, 0),
        ] {
            let image = frame.read().unwrap();
            for (i, pixel) in image.pixels().as_chunks::<4>().0.iter().enumerate() {
                let expected = if i < count {
                    [red + i as u8, 40, 80, 255]
                } else {
                    [0, 0, 0, 255]
                };
                assert_eq!(pixel, &expected);
            }
        }
        gpu.check().unwrap();
    }

    #[test]
    #[ignore = "requires a native GPU adapter; run explicitly"]
    fn multiple_masked_draws_grow_mask_lut_and_keep_independent_coverage() {
        use cmvs_core::render::scene::{MaskTransition, ObjectImage};

        let instance =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle().with_env());
        let (mut gpu, _) = Renderer::new(&instance, None).unwrap();
        let make_img = |rgba: [u8; 4]| ObjectImage {
            name: Vec::new(),
            filter: None,
            alpha: true,
            surface: false,
            pixels: RgbaImage::new(1, 1, rgba.to_vec()).unwrap(),
        };
        let red = make_img([255, 0, 0, 255]);
        let green = make_img([0, 255, 0, 255]);
        let blue = make_img([0, 0, 255, 255]);
        // Mask green = 128 (~0.502). Three distinct elapsed states exercise >1 mask slot growth.
        let mask_tex = make_img([0, 128, 0, 255]);
        let m0 = MaskTransition {
            put: true,
            slot: 0,
            ramp: 100,
            width: 0,
            elapsed: 0, // progress = 0.0 -> coverage = 0.0
            mask: mask_tex.clone(),
        };
        let m1 = MaskTransition {
            put: true,
            slot: 1,
            ramp: 100,
            width: 0,
            elapsed: 50, // progress = 1.0 -> coverage = 1 - 128/255 ~= 0.498
            mask: mask_tex.clone(),
        };
        let m2 = MaskTransition {
            put: true,
            slot: 2,
            ramp: 100,
            width: 0,
            elapsed: 100, // progress = 2.0 -> coverage = 1.0
            mask: mask_tex,
        };
        let layers = [
            Layer::Image {
                image: &red,
                rect: [0, 0, 1, 1],
                corner: [0, 0],
                alpha: 255,
                mask: Some(&m0),
                screen_mask: None,
                blend: Blend::Alpha,
            },
            Layer::Image {
                image: &green,
                rect: [0, 0, 1, 1],
                corner: [1, 0],
                alpha: 255,
                mask: Some(&m1),
                screen_mask: None,
                blend: Blend::Alpha,
            },
            Layer::Image {
                image: &blue,
                rect: [0, 0, 1, 1],
                corner: [2, 0],
                alpha: 255,
                mask: Some(&m2),
                screen_mask: None,
                blend: Blend::Alpha,
            },
        ];
        let initial_mask_buf = gpu.bindings.mask_buffer.clone();
        let out = gpu
            .compose([3, 1], [0, 0, 0, 255], &layers)
            .unwrap()
            .read()
            .unwrap();
        assert_ne!(gpu.bindings.mask_buffer, initial_mask_buf);
        let px = out.pixels();
        assert_eq!(&px[0..4], &[0, 0, 0, 255]);
        assert!(px[5].abs_diff(127) <= 1, "mid coverage green={}", px[5]);
        assert_eq!(&px[8..12], &[0, 0, 255, 255]);
        gpu.check().unwrap();
    }
}
