use super::*;
use cmvs_core::render::viewport::Viewport;

struct ScaleGroup {
    image: Weak<Texture>,
    original: Weak<Texture>,
    binding: wgpu::BindGroup,
}

/// Scaling parameters are shared by the passes in one submission. Queue writes precede it, just as
/// for scene uniforms; later changes cannot affect earlier submitted frames.
pub(super) struct Scaling {
    layout: wgpu::BindGroupLayout,
    pipeline: wgpu::RenderPipeline,
    blit_pipeline: wgpu::RenderPipeline,
    intermediate_pipeline: wgpu::RenderPipeline,
    intermediate: Option<Shared<Texture>>,
    buffer: wgpu::Buffer,
    data: Option<[u8; 48]>,
    groups: Vec<ScaleGroup>,
}

struct ScaleOptions {
    view: Viewport,
    filter: ScaleFilter,
    preview: bool,
}

impl Scaling {
    pub(super) fn prune(&mut self) {
        self.groups
            .retain(|group| group.image.strong_count() != 0 && group.original.strong_count() != 0);
    }

    fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        let (layout, pipeline, blit_pipeline, intermediate_pipeline) =
            scaling_pipelines(device, format);
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("scaling parameters"),
            size: 48,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self {
            layout,
            pipeline,
            blit_pipeline,
            intermediate_pipeline,
            intermediate: None,
            buffer,
            data: None,
            groups: Vec::new(),
        }
    }

    fn bind(
        &mut self,
        device: &wgpu::Device,
        image: &Shared<Texture>,
        original: &Shared<Texture>,
    ) -> wgpu::BindGroup {
        // Weak owners do not pin a recyclable texture. Stale bindings disappear
        // after its pool/cache releases it, even though the GPU view is a handle.
        self.prune();
        let image_owner = Shared::downgrade(image);
        let original_owner = Shared::downgrade(original);
        if let Some(at) = self.groups.iter().position(|group| {
            Weak::ptr_eq(&group.image, &image_owner)
                && Weak::ptr_eq(&group.original, &original_owner)
        }) {
            let group = self.groups.remove(at);
            let binding = group.binding.clone();
            self.groups.push(group);
            return binding;
        }
        let binding = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("scaling texture"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&image.view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&original.view),
                },
            ],
        });
        if self.groups.len() == 16 {
            self.groups.remove(0);
        }
        self.groups.push(ScaleGroup {
            image: image_owner,
            original: original_owner,
            binding: binding.clone(),
        });
        binding
    }

    fn draw(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        source: &Shared<Texture>,
        target: &wgpu::TextureView,
        options: ScaleOptions,
    ) {
        let mut encoder = device.create_command_encoder(&Default::default());
        self.encode(device, queue, &mut encoder, source, target, options);
        queue.submit([encoder.finish()]);
    }

    fn encode(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        source: &Shared<Texture>,
        target: &wgpu::TextureView,
        options: ScaleOptions,
    ) {
        let ScaleOptions {
            view,
            filter,
            preview,
        } = options;
        let [width, height] = source.size();
        // Shader filter selectors are independent of the game's numbered modes.
        // Keep these in sync with the constants in present.wgsl.
        let (shader_filter, anti_ringing) = match filter {
            ScaleFilter::Nearest => (0, false),
            ScaleFilter::Bilinear => (1, false),
            ScaleFilter::Keys => (2, false),
            ScaleFilter::Lanczos4 => (3, false),
            ScaleFilter::Mitchell => (4, false),
            ScaleFilter::Lanczos3 { anti_ringing } => (5, anti_ringing),
        };
        let mut data = [
            view.left as i32,
            view.top as i32,
            view.width as i32,
            view.height as i32,
            width as i32,
            height as i32,
            shader_filter,
            i32::from(preview),
            0,
            0,
            0,
            i32::from(anti_ringing),
        ];
        let [xs, ys] = view.visible_ranges();
        let visible_width = (xs.end - xs.start) as u32;
        let visible_height = (ys.end - ys.start) as u32;
        let same_size = [width, height] == [view.width, view.height];
        let mut intermediate = None;
        if !matches!(filter, ScaleFilter::Nearest | ScaleFilter::Bilinear)
            && !same_size
            && visible_width > 0
            && visible_height > 0
        {
            // Choose the smaller intermediate, with the cropped margins omitted.
            let vertical_first = u64::from(visible_width) * u64::from(height)
                > u64::from(width) * u64::from(visible_height);
            let size = if vertical_first {
                [width, visible_height]
            } else {
                [visible_width, height]
            };
            data[8] = xs.start as i32;
            data[9] = ys.start as i32;
            data[10] = i32::from(vertical_first);
            if self
                .intermediate
                .as_ref()
                .is_none_or(|image| image.size() != size)
            {
                // Keep signed intermediate weights until both passes are complete.
                self.intermediate = Some(Texture::with_format(
                    device,
                    size,
                    wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
                    wgpu::TextureFormat::Rgba16Float,
                ));
            }
            let binding = self.bind(device, source, source);
            let image = self.intermediate.as_ref().expect("intermediate texture");
            encode_scale(
                encoder,
                &image.view,
                &self.intermediate_pipeline,
                &binding,
                None,
            );
            intermediate = Some(Shared::clone(image));
        }
        let mut bytes = [0u8; 48];
        for (out, value) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(data) {
            *out = value.to_le_bytes();
        }
        if self.data != Some(bytes) {
            queue.write_buffer(&self.buffer, 0, &bytes);
            self.data = Some(bytes);
        }
        let image = intermediate.as_ref().unwrap_or(source);
        let original = if anti_ringing { source } else { image };
        let binding = self.bind(device, image, original);
        // When not showing a preview checkerboard, hardware LoadOp::Clear(BLACK) paints any
        // letterbox margins for free, so clip the shader pass to the visible game rectangle.
        let viewport = (!preview).then_some([
            xs.start as f32,
            ys.start as f32,
            visible_width as f32,
            visible_height as f32,
        ]);
        let pipeline = if !preview && same_size {
            &self.blit_pipeline
        } else {
            &self.pipeline
        };
        encode_scale(encoder, target, pipeline, &binding, viewport);
    }
}

fn encode_scale(
    encoder: &mut wgpu::CommandEncoder,
    target: &wgpu::TextureView,
    pipeline: &wgpu::RenderPipeline,
    group: &wgpu::BindGroup,
    viewport: Option<[f32; 4]>,
) {
    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("frame scaling"),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view: target,
            depth_slice: None,
            resolve_target: None,
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                store: wgpu::StoreOp::Store,
            },
        })],
        ..Default::default()
    });
    if let Some([x, y, w, h]) = viewport {
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        pass.set_viewport(x, y, w, h, 0.0, 1.0);
    }
    pass.set_pipeline(pipeline);
    pass.set_bind_group(0, group, &[]);
    pass.draw(0..3, 0..1);
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Output {
    pub size: [u32; 2],
    pub aspect_mode: u32,
    pub filter: ScaleFilter,
    pub preview: bool,
}

pub(super) struct AcquiredSurface {
    output: wgpu::SurfaceTexture,
    view: Viewport,
    settings: Output,
}

/// Window presentation is separate from the logical CMVS canvas.
pub struct Presenter {
    surface: Option<wgpu::Surface<'static>>,
    pub lost: bool,
    config: wgpu::SurfaceConfiguration,
    scaling: Scaling,
    configured: bool,
    last_presented: Option<(GpuFrame, Output)>,
}
impl Presenter {
    pub fn new(
        surface: wgpu::Surface<'static>,
        adapter: &wgpu::Adapter,
        renderer: &Renderer,
    ) -> Result<Self> {
        let caps = surface.get_capabilities(adapter);
        let format = *caps
            .formats
            .iter()
            .find(|f| !f.is_srgb())
            .or(caps.formats.first())
            .ok_or("no GPU surface formats")?;
        let mut config = surface
            .get_default_config(adapter, 1, 1)
            .ok_or("no GPU surface configuration")?;
        config.format = format;
        config.view_formats.clear();
        let scaling = Scaling::new(&renderer.device, format);
        Ok(Self {
            surface: Some(surface),
            lost: false,
            config,
            scaling,
            configured: false,
            last_presented: None,
        })
    }
    /// Request a repaint even if the canvas and output settings still match.
    pub fn invalidate(&mut self) {
        self.last_presented = None;
    }

    /// Force a redraw, including when the window system requests the same frame again.
    pub fn present(
        &mut self,
        renderer: &Renderer,
        frame: &GpuFrame,
        size: [u32; 2],
        aspect_mode: u32,
        filter: impl Into<ScaleFilter>,
        preview: bool,
    ) -> Result<bool> {
        self.invalidate();
        self.present_if_changed(renderer, frame, size, aspect_mode, filter, preview)
    }

    /// Returns true only after presentation. An unchanged frame skips surface acquisition.
    pub fn present_if_changed(
        &mut self,
        renderer: &Renderer,
        frame: &GpuFrame,
        size: [u32; 2],
        aspect_mode: u32,
        filter: impl Into<ScaleFilter>,
        preview: bool,
    ) -> Result<bool> {
        renderer.check()?;
        let filter = filter.into();
        let settings = Output {
            size,
            aspect_mode,
            filter,
            preview,
        };
        // The retained frame prevents its texture from being recycled for other pixels.
        if self.configured
            && !self.lost
            && self.last_presented.as_ref().is_some_and(|(last, output)| {
                *output == settings
                    && last.logical_size == frame.logical_size
                    && Shared::ptr_eq(&last.target, &frame.target)
            })
        {
            return Ok(false);
        }
        let Some(acquired) = self.acquire_surface(renderer, frame.logical_size, settings)? else {
            return Ok(false);
        };
        let mut encoder = renderer.device.create_command_encoder(&Default::default());
        self.encode_acquired(renderer, &mut encoder, frame, &acquired);
        renderer.queue.submit([encoder.finish()]);
        self.finish_acquired(renderer, frame, acquired)
    }

    pub(super) fn acquire_surface(
        &mut self,
        renderer: &Renderer,
        logical_size: [u32; 2],
        settings: Output,
    ) -> Result<Option<AcquiredSurface>> {
        self.invalidate();
        let size = settings.size;
        if size.contains(&0) {
            return Ok(None);
        }
        if size
            .iter()
            .any(|&v| v > renderer.device.limits().max_texture_dimension_2d)
        {
            return Err("GPU surface exceeds device limits".into());
        }
        let Some(surface) = &self.surface else {
            return Ok(None);
        };
        let view = Viewport::new(logical_size, size, settings.aspect_mode)?;
        if !self.configured || self.config.width != size[0] || self.config.height != size[1] {
            self.config.width = size[0];
            self.config.height = size[1];
            surface.configure(&renderer.device, &self.config);
            self.configured = true;
        }
        let output = match surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(frame) => frame,
            wgpu::CurrentSurfaceTexture::Suboptimal(frame) => {
                self.configured = false;
                frame
            }
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                return Ok(None);
            }
            wgpu::CurrentSurfaceTexture::Lost => {
                // A window can only back one native surface. Release it before the host rebuilds.
                self.surface = None;
                self.lost = true;
                return Ok(None);
            }
            wgpu::CurrentSurfaceTexture::Outdated => {
                self.configured = false;
                return Ok(None);
            }
            wgpu::CurrentSurfaceTexture::Validation => {
                renderer.check()?;
                return Err("GPU surface validation failed".into());
            }
        };
        Ok(Some(AcquiredSurface {
            output,
            view,
            settings,
        }))
    }

    pub(super) fn encode_acquired(
        &mut self,
        renderer: &Renderer,
        encoder: &mut wgpu::CommandEncoder,
        frame: &GpuFrame,
        acquired: &AcquiredSurface,
    ) {
        let target = acquired.output.texture.create_view(&Default::default());
        self.scaling.encode(
            &renderer.device,
            &renderer.queue,
            encoder,
            &frame.target,
            &target,
            ScaleOptions {
                view: acquired.view,
                filter: acquired.settings.filter,
                preview: acquired.settings.preview,
            },
        );
    }

    pub(super) fn finish_acquired(
        &mut self,
        renderer: &Renderer,
        frame: &GpuFrame,
        acquired: AcquiredSurface,
    ) -> Result<bool> {
        renderer.queue.present(acquired.output);
        renderer.check()?;
        if self.configured {
            self.last_presented = Some((frame.clone(), acquired.settings));
        }
        Ok(true)
    }
}

fn scaling_pipelines(
    device: &wgpu::Device,
    view_format: wgpu::TextureFormat,
) -> (
    wgpu::BindGroupLayout,
    wgpu::RenderPipeline,
    wgpu::RenderPipeline,
    wgpu::RenderPipeline,
) {
    let texture = |binding| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: false },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    };
    let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: None,
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            },
            texture(1),
            texture(2),
        ],
    });
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("window scaling"),
        source: wgpu::ShaderSource::Wgsl(include_str!("present.wgsl").into()),
    });
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: None,
        bind_group_layouts: &[Some(&layout)],
        immediate_size: 0,
    });
    let pipeline = |entry, format| {
        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: None,
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some(entry),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        })
    };

    (
        layout,
        pipeline(
            if view_format.is_srgb() {
                "fs_srgb"
            } else {
                "fs"
            },
            view_format,
        ),
        pipeline(
            if view_format.is_srgb() {
                "fs_blit_srgb"
            } else {
                "fs_blit"
            },
            view_format,
        ),
        pipeline("fs_intermediate", wgpu::TextureFormat::Rgba16Float),
    )
}

pub(crate) fn scale_image(
    renderer: &mut Renderer,
    image: &RgbaImage,
    size: [u32; 2],
    filter: ScaleFilter,
) -> Result<GpuFrame> {
    renderer.check()?;
    let view = Viewport::new([image.width(), image.height()], size, 1)?;
    if size
        .iter()
        .any(|&v| v > renderer.device.limits().max_texture_dimension_2d)
    {
        return Err("GPU canvas exceeds device limits".into());
    }
    renderer.bindings.clear();
    let source = renderer.texture(image, Sampling::default())?;
    let target = renderer.canvases.acquire(&renderer.device, size);
    let scaling = renderer
        .scaling
        .get_or_insert_with(|| Scaling::new(&renderer.device, wgpu::TextureFormat::Rgba8Unorm));
    scaling.draw(
        &renderer.device,
        &renderer.queue,
        &source,
        &target.view,
        ScaleOptions {
            view,
            filter,
            preview: false,
        },
    );
    renderer.check()?;
    Ok(GpuFrame {
        target,
        device: renderer.device.clone(),
        queue: renderer.queue.clone(),
        size,
        logical_size: size,
        readback: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires a native GPU adapter; run explicitly"]
    fn high_quality_scaling_matches_cpu_with_transparency_and_cropping() {
        let instance =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle().with_env());
        let (mut gpu, _) = Renderer::new(&instance, None).unwrap();
        let image = RgbaImage::new(
            11,
            7,
            (0..77)
                .flat_map(|n| [n * 37, n * 53, n * 13, n % 7 * 42].map(|v| v as u8))
                .collect(),
        )
        .unwrap();
        let source = gpu.preview_image(&image).unwrap();
        let mut scaling = Scaling::new(&gpu.device, wgpu::TextureFormat::Rgba8Unorm);
        let mut frames = Vec::new();
        // Exercise both pass orders, exact sample centers, single-axis resizing,
        // letterbox, crop, and centered identity scaling.
        for (size, mode) in [
            ([22, 5], 3),
            ([5, 17], 3),
            ([33, 21], 3),
            ([11, 21], 3),
            ([13, 14], 2),
            ([12, 19], 1),
            ([14, 10], 0),
        ] {
            let view = Viewport::new(source.size, size, mode).unwrap();
            for filter in [
                ScaleFilter::Keys,
                ScaleFilter::Lanczos4,
                ScaleFilter::Mitchell,
                ScaleFilter::Lanczos3 {
                    anti_ringing: false,
                },
                ScaleFilter::Lanczos3 { anti_ringing: true },
            ] {
                let target = gpu.canvases.acquire(&gpu.device, size);
                scaling.draw(
                    &gpu.device,
                    &gpu.queue,
                    &source.target,
                    &target.view,
                    ScaleOptions {
                        view,
                        filter,
                        preview: false,
                    },
                );
                frames.push((
                    GpuFrame {
                        target,
                        device: gpu.device.clone(),
                        queue: gpu.queue.clone(),
                        size,
                        logical_size: size,
                        readback: None,
                    },
                    &image,
                    mode,
                    filter,
                ));
            }
        }
        // Some surfaces only offer an sRGB target and cannot create alternate views.
        let size = [13, 14];
        let format = wgpu::TextureFormat::Rgba8UnormSrgb;
        let target = Texture::with_format(
            &gpu.device,
            size,
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            format,
        );
        Scaling::new(&gpu.device, format).draw(
            &gpu.device,
            &gpu.queue,
            &source.target,
            &target.view,
            ScaleOptions {
                view: Viewport::new(source.size, size, 1).unwrap(),
                filter: ScaleFilter::Bilinear,
                preview: false,
            },
        );
        frames.push((
            GpuFrame {
                target,
                size,
                logical_size: size,
                device: gpu.device.clone(),
                queue: gpu.queue.clone(),
                readback: None,
            },
            &image,
            1,
            ScaleFilter::Bilinear,
        ));
        // Reuse the intermediate with a different original before reading either result.
        let solid = RgbaImage::new(11, 7, [240, 25, 100, 255].repeat(77)).unwrap();
        let filter = ScaleFilter::Lanczos3 { anti_ringing: true };
        for source in [&image, &solid, &image] {
            let frame = gpu.render_image(source, [33, 21], filter).unwrap();
            frames.push((frame, source, 1, filter));
        }
        for (frame, image, mode, filter) in frames {
            let [width, height] = frame.size;
            let mut expected = vec![0; (width * height) as usize];
            image
                .draw_filtered(&mut expected, width, height, mode, filter)
                .unwrap();
            let actual = frame.read().unwrap();
            for (word, pixel) in expected.iter().zip(actual.pixels().as_chunks::<4>().0) {
                for (c, shift) in [16, 8, 0].into_iter().enumerate() {
                    assert!(
                        pixel[c].abs_diff((word >> shift) as u8) <= 1,
                        "{filter:?}, {width}x{height}, aspect {mode}: {word:06x} != {pixel:?}"
                    );
                }
                assert_eq!(pixel[3], 255);
            }
        }
        gpu.check().unwrap();
    }

    #[test]
    #[ignore = "requires a native GPU adapter; run explicitly"]
    fn scaling_reuses_uniforms_and_bindings_without_changing_pending_frames() {
        let instance =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle().with_env());
        let (mut gpu, _) = Renderer::new(&instance, None).unwrap();
        let a = RgbaImage::new(2, 1, vec![255, 0, 0, 255, 0, 255, 0, 0]).unwrap();
        let b = RgbaImage::new(2, 1, vec![0, 0, 255, 255, 255, 255, 255, 128]).unwrap();
        let mut frames = Vec::new();
        let first = gpu.render_image(&a, [4, 3], false).unwrap();
        let scaling = gpu.scaling.as_ref().unwrap();
        let buffer = scaling.buffer.clone();
        let binding = scaling.groups[0].binding.clone();
        frames.push((first, &a, [4, 3], false));
        for (image, size, linear) in [(&a, [7, 5], true), (&b, [4, 3], false), (&a, [2, 1], true)] {
            frames.push((
                gpu.render_image(image, size, linear).unwrap(),
                image,
                size,
                linear,
            ));
        }
        let scaling = gpu.scaling.as_ref().unwrap();
        assert_eq!(scaling.buffer, buffer);
        assert_eq!(scaling.groups.last().unwrap().binding, binding);
        assert_eq!(scaling.groups.len(), 2);
        // Read only after every submission, with geometry, filters and sources changed.
        for (frame, image, size, linear) in frames {
            let mut expected = vec![0; (size[0] * size[1]) as usize];
            image
                .draw_scaled(&mut expected, size[0], size[1], 1, linear)
                .unwrap();
            let actual = frame.read().unwrap();
            for (word, pixel) in expected.iter().zip(actual.pixels().as_chunks::<4>().0) {
                for (c, shift) in [16, 8, 0].into_iter().enumerate() {
                    assert!(pixel[c].abs_diff((word >> shift) as u8) <= 2);
                }
                assert_eq!(pixel[3], 255);
            }
        }
        for red in 0..32 {
            let image = RgbaImage::new(1, 1, vec![red, 0, 0, 255]).unwrap();
            drop(gpu.render_image(&image, [1, 1], false).unwrap());
        }
        assert_eq!(gpu.scaling.as_ref().unwrap().groups.len(), 16);
        gpu.cache.clear();
        gpu.cache_bytes = 0;
        let after_eviction = gpu.render_image(&a, [2, 1], false).unwrap();
        assert_eq!(gpu.scaling.as_ref().unwrap().groups.len(), 1);
        assert_eq!(gpu.scaling.as_ref().unwrap().buffer, buffer);
        assert_eq!(
            after_eviction.read().unwrap().pixels(),
            &[255, 0, 0, 255, 0, 0, 0, 255]
        );
        gpu.check().unwrap();
    }
}
