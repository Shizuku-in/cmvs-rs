//! Enhanced sprite filtering. Masks, video previews and exact draws keep their original texels.
use super::*;
use cmvs_core::render::scene_render::shader::COMPACT_FLOATS;

#[derive(Clone, Copy, Default, Hash, PartialEq, Eq)]
pub(super) struct Sampling {
    pub premultiplied: bool,
    mipmapped: bool,
}

impl Sampling {
    pub fn for_draw(
        params: &[f32; COMPACT_FLOATS],
        blend: ShaderBlend,
        source: Option<&RgbaImage>,
        logical: [u32; 2],
        render: [u32; 2],
    ) -> Self {
        let flags = params[19] as u32;
        if params[3] < 1.5 || flags & shader_flags::CVNS != 0 {
            return Self::default();
        }
        let Some(image) = source else {
            return Self::default();
        };
        let [w, h] = [image.width(), image.height()];
        // A cropped atlas must never sample smaller levels containing adjacent cells.
        // Allocate a chain when the complete source is first drawn strongly minified.
        let mipmapped = params[3] < 2.5
            && image.frame_id().is_none()
            && w.max(h) >= 512
            && params[4..8] == [0.0, 0.0, w as f32, h as f32]
            && {
                let sx = render[0] as f32 / logical[0] as f32;
                let sy = render[1] as f32 / logical[1] as f32;
                let edge = |i| {
                    f32::hypot(
                        (params[i] - params[8]) * sx,
                        (params[i + 1] - params[9]) * sy,
                    )
                };
                edge(10) * 2.5 < w as f32 && edge(12) * 2.5 < h as f32
            };
        Self {
            premultiplied: blend != ShaderBlend::Replace && !image.is_premultiplied_identity(),
            mipmapped,
        }
    }

    pub fn levels(self, [w, h]: [u32; 2]) -> u32 {
        if self.mipmapped {
            w.max(h).ilog2() + 1
        } else {
            1
        }
    }

    pub fn texture_bytes(self, w: u32, h: u32) -> usize {
        (0..self.levels([w, h]))
            .map(|n| (w >> n).max(1) as usize * (h >> n).max(1) as usize * 4)
            .sum()
    }
}

pub(super) struct Mipmaps {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
}
impl Mipmaps {
    pub fn new(device: &wgpu::Device) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("sprite mipmaps"),
            source: wgpu::ShaderSource::Wgsl(include_str!("mipmaps.wgsl").into()),
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("sprite mipmaps"),
            layout: None,
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::TextureFormat::Rgba8Unorm.into())],
            }),
            multiview_mask: None,
            cache: None,
        });
        let layout = pipeline.get_bind_group_layout(0);
        Self { pipeline, layout }
    }

    pub fn encode(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        texture: &wgpu::Texture,
    ) {
        let view = |level| {
            texture.create_view(&wgpu::TextureViewDescriptor {
                base_mip_level: level,
                mip_level_count: Some(1),
                ..Default::default()
            })
        };
        let mut source = view(0);
        for level in 1..texture.mip_level_count() {
            let target = view(level);
            let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("mipmap source"),
                layout: &self.layout,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&source),
                }],
            });
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("downsample sprite"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &group, &[]);
            pass.draw(0..3, 0..1);
            drop(pass);
            source = target;
        }
    }

    pub fn generate(&self, device: &wgpu::Device, queue: &wgpu::Queue, texture: &wgpu::Texture) {
        let mut encoder = device.create_command_encoder(&Default::default());
        self.encode(device, &mut encoder, texture);
        queue.submit([encoder.finish()]);
    }
}

/// GPU premultiplied box-area downsampler used when reading back high-resolution render targets
/// at logical canvas dimensions.
pub(super) struct Readback {
    layout: wgpu::BindGroupLayout,
    pipeline: wgpu::RenderPipeline,
}

impl Readback {
    pub fn new(device: &wgpu::Device) -> Self {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("readback downsample"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: wgpu::BufferSize::new(16),
                    },
                    count: None,
                },
            ],
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("readback downsample"),
            source: wgpu::ShaderSource::Wgsl(include_str!("readback.wgsl").into()),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("readback downsample"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("readback downsample"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::TextureFormat::Rgba8Unorm.into())],
            }),
            multiview_mask: None,
            cache: None,
        });
        Self { layout, pipeline }
    }

    /// Encodes a premultiplied box-area downsample of `source` into a newly allocated
    /// `dst_size` texture and returns that texture for subsequent `copy_texture_to_buffer`.
    pub fn encode(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        source: &wgpu::TextureView,
        dst_size: [u32; 2],
    ) -> wgpu::Texture {
        let uniform = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("readback dst size"),
            size: 16,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut bytes = [0u8; 16];
        bytes[0..4].copy_from_slice(&dst_size[0].to_le_bytes());
        bytes[4..8].copy_from_slice(&dst_size[1].to_le_bytes());
        queue.write_buffer(&uniform, 0, &bytes);
        let target = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("readback logical target"),
            size: wgpu::Extent3d {
                width: dst_size[0],
                height: dst_size[1],
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let target_view = target.create_view(&Default::default());
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("readback downsample"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(source),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: uniform.as_entire_binding(),
                },
            ],
        });
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("readback downsample"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &target_view,
                resolve_target: None,
                depth_slice: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.draw(0..3, 0..1);
        drop(pass);
        target
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cmvs_core::render::{scene::ObjectImage, scene_render::Blend};

    #[test]
    #[ignore = "requires a native GPU adapter; run explicitly"]
    fn minified_static_sprite_keeps_raw_and_premultiplied_mips_separate() {
        let instance =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle().with_env());
        let (mut gpu, _) = Renderer::new(&instance, None).unwrap();
        gpu.set_anti_aliasing(true);
        let (w, h) = (513, 257);
        let pixels = (0..w * h)
            .flat_map(|i| {
                if i % 2 == 0 {
                    [0, 240, 0, 255]
                } else {
                    [200, 0, 0, 0]
                }
            })
            .collect();
        let sprite = ObjectImage {
            pixels: RgbaImage::new(w, h, pixels).unwrap(),
            name: vec![],
            alpha: true,
            surface: false,
            filter: None,
        };
        let layer = |blend| Layer::Projected {
            image: &sprite,
            rect: [0, 0, w as i64, h as i64],
            quad: [-0.5, -0.5, 7.5, 3.5],
            alpha: 255,
            blend,
        };
        for (blend, red) in [(Blend::Alpha, 0), (Blend::Replace, 100)] {
            let frame = gpu
                .compose([8, 4], [0, 0, 0, 255], &[layer(blend)])
                .unwrap();
            let image = frame.read().unwrap();
            for px in image.pixels().as_chunks::<4>().0 {
                assert!(
                    px[0].abs_diff(red) <= 1 && px[1].abs_diff(120) <= 1 && px[2] == 0,
                    "{px:?}"
                );
            }
        }
        assert_eq!(gpu.cache.len(), 2);
        assert!(
            gpu.cache
                .values()
                .all(|c| c.target.texture.mip_level_count() == 10)
        );
        assert_eq!(
            gpu.preview_image(&sprite.pixels).unwrap().read().unwrap(),
            sprite.pixels
        );
        assert_eq!(gpu.cache.len(), 3);
    }
}
