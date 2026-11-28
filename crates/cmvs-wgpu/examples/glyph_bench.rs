//! Run with `cargo run --release -p cmvs-wgpu --example glyph_bench` on a native GPU.
#[cfg(not(target_arch = "wasm32"))]
mod native {
    use cmvs_core::render::{
        raster::{RenderScale, RgbaImage},
        scene::{DrawState, ObjectImage, SceneHost, SceneObject},
        scene_render::prepare_scene,
    };
    use cmvs_wgpu::{Renderer, wgpu};
    use std::time::{Duration, Instant};

    const TILE: usize = 24;
    const COLUMNS: usize = 32;
    const SAMPLES: usize = 720;

    fn object(image: RgbaImage, x: usize, y: usize, raster_scale: usize) -> SceneObject {
        let mut draw = DrawState::default();
        draw.set_source_size(image.width(), image.height());
        draw.set_layer(1);
        draw.set_position([x as i32, y as i32]);
        draw.set_scale([1.0 / raster_scale as f32; 2]);
        draw.set_blend_mode(1);
        SceneObject {
            image: Some(ObjectImage {
                pixels: image,
                name: vec![],
                filter: None,
                alpha: true,
                surface: false,
            }),
            draw: Some(draw),
            ..Default::default()
        }
    }

    // Synthetic alpha tiles need no game assets or installed fonts. The precomposed
    // page gives a one-draw control for the same content and logical positions.
    fn page(count: usize, scale: usize) -> (Vec<SceneObject>, SceneObject) {
        let side = TILE * scale;
        let width = count.min(COLUMNS) * side;
        let height = count.div_ceil(COLUMNS) * side;
        let mut page = vec![0; width * height * 4];
        let tiles: Vec<_> = (0..96)
            .map(|glyph| {
                let pixels = (0..side * side)
                    .flat_map(|i| {
                        let (x, y) = (i % side, i / side);
                        let stroke = (2..side - 2).contains(&x)
                            && (2..side - 2).contains(&y)
                            && (x * y + glyph) % 11 < 4;
                        let alpha = if stroke {
                            ((x + glyph * 13) % 150 + 105) as u8
                        } else {
                            0
                        };
                        [220, 240, 190, alpha]
                    })
                    .collect();
                RgbaImage::new(side as u32, side as u32, pixels).unwrap()
            })
            .collect();
        let mut glyphs = Vec::with_capacity(count);
        for i in 0..count {
            let tile = &tiles[i % tiles.len()];
            let (x, y) = (i % COLUMNS * side, i / COLUMNS * side);
            for (row, pixels) in tile.pixels().chunks_exact(side * 4).enumerate() {
                let start = ((row + y) * width + x) * 4;
                page[start..start + pixels.len()].copy_from_slice(pixels);
            }
            glyphs.push(object(tile.clone(), x / scale, y / scale, scale));
        }
        let flat = RgbaImage::new(width as u32, height as u32, page).unwrap();
        (glyphs, object(flat, 0, 0, scale))
    }

    #[derive(Clone, Copy, Debug)]
    enum Scene {
        Idle,
        Reveal,
        Moving,
        Precomposed,
    }

    fn p95(mut times: Vec<Duration>) -> f64 {
        times.sort_unstable();
        times[times.len() * 95 / 100].as_secs_f64() * 1e3
    }

    fn measure(
        renderer: &mut Renderer,
        glyphs: &mut [SceneObject],
        flat: &mut SceneObject,
        mode: Scene,
    ) {
        let scene = SceneHost::default();
        let count = glyphs.len();
        let mut prepare = Vec::with_capacity(SAMPLES);
        let mut submit = Vec::with_capacity(SAMPLES);
        let mut complete = Vec::with_capacity(SAMPLES);
        let mut last_frame = None;
        // Warm a whole reveal cycle, keep the displayed frame alive as hosts do.
        for i in 0..count + SAMPLES {
            let objects: Vec<_> = match mode {
                Scene::Idle => glyphs.iter().collect(),
                Scene::Reveal => glyphs[..1 + i % count].iter().collect(),
                Scene::Moving => {
                    for (j, glyph) in glyphs.iter_mut().enumerate() {
                        glyph.draw.as_mut().unwrap().set_position([
                            ((j % COLUMNS) * TILE + i % 2) as i32,
                            (j / COLUMNS * TILE) as i32,
                        ]);
                    }
                    glyphs.iter().collect()
                }
                Scene::Precomposed => {
                    flat.draw
                        .as_mut()
                        .unwrap()
                        .set_position([(i % 2) as i32, 0]);
                    vec![&*flat]
                }
            };
            let start = Instant::now();
            let frame = prepare_scene(&scene, None, &objects, 1280, 720).unwrap();
            let prepared = Instant::now();
            assert_eq!(frame.commands().len(), objects.len());
            last_frame.replace(renderer.render(&frame).unwrap());
            let submitted = Instant::now();
            renderer
                .device
                .poll(wgpu::PollType::wait_indefinitely())
                .unwrap();
            let finished = Instant::now();
            if i >= count {
                prepare.push(prepared - start);
                submit.push(submitted - prepared);
                complete.push(finished - prepared);
            }
        }
        println!(
            "{count:3} {mode:12?} {:8.3} {:8.3} {:8.3}",
            p95(prepare),
            p95(submit),
            p95(complete)
        );
    }

    pub(super) fn run() {
        let instance =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle().with_env());
        let (mut renderer, adapter) = Renderer::new(&instance, None).unwrap();
        println!("{}", adapter.get_info().name);
        for (scale, setting) in [(1, RenderScale::Original), (2, RenderScale::X2)] {
            renderer.set_render_scale(setting);
            renderer.set_anti_aliasing(scale > 1);
            println!(
                "{scale}x, AA={}   P95 ms: prepare / CPU submit / through GPU completion",
                scale > 1
            );
            for count in [100, 512] {
                let (mut glyphs, mut flat) = page(count, scale);
                let scene = SceneHost::default();
                let mut render_page = |objects: &[&SceneObject]| {
                    let frame = prepare_scene(&scene, None, objects, 1280, 720).unwrap();
                    renderer.render(&frame).unwrap().read().unwrap()
                };
                let separate = render_page(&glyphs.iter().collect::<Vec<_>>());
                let combined = render_page(&[&flat]);
                assert!(separate == combined, "one-draw control differs at {scale}x");
                for mode in [
                    Scene::Idle,
                    Scene::Reveal,
                    Scene::Moving,
                    Scene::Precomposed,
                ] {
                    measure(&mut renderer, &mut glyphs, &mut flat, mode);
                }
            }
        }
    }
}

fn main() {
    #[cfg(not(target_arch = "wasm32"))]
    native::run();
}
