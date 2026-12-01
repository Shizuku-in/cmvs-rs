//! Texture premultiplication, scene color/blur filters, software scaling, and CPU compositing benchmarks.

#[cfg(feature = "wgpu")]
use crate::fixtures::{AlphaProfile, synthetic_rgba_bytes};
use crate::{
    BenchMode, BenchResult,
    fixtures::{build_cvns_scene, minimal_bench_ttf, ps2_script, push_call, synthetic_rgba_sprite},
    measure,
};
use cmvs_core::{
    bench_kernels::{common_image_pixels, filter_color_pixels, filter_rows},
    host::input::ActionInput,
    profile::Semantics,
    render::{
        camera::CameraHost,
        message::MessageHost,
        raster::{RgbaImage, ScaleFilter},
        scene::{DrawState, ObjectImage, SceneHost, SceneObject},
        scene_render::{cvns as cvns_render, prepare_scene},
        viewport::ScreenSize,
    },
    vm::{
        dispatch::{self, Hosts},
        machine::{Machine, Step},
    },
};
use cmvs_font::font::FontRenderer;
#[cfg(feature = "wgpu")]
use cmvs_wgpu::bench_kernels::premultiply_rgba;
use std::{error::Error, hint::black_box};

pub fn run(
    mode: BenchMode,
    matches: &dyn Fn(&str) -> bool,
    results: &mut Vec<BenchResult>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // 1. Straight -> premultiplied RGBA upload kernel across three realistic alpha distributions
    #[cfg(feature = "wgpu")]
    if matches("premultiply_rgba_opaque")
        || matches("premultiply_rgba_sprite")
        || matches("premultiply_rgba_blend")
    {
        let (w, h) = if mode == BenchMode::Smoke {
            (128u32, 72u32)
        } else {
            (1280u32, 720u32)
        };
        let frame_bytes = u64::from(w) * u64::from(h) * 4;
        let mut scratch = vec![0u8; frame_bytes as usize];

        if matches("premultiply_rgba_opaque") {
            let src = synthetic_rgba_bytes(w, h, AlphaProfile::Opaque);
            assert_eq!(premultiply_rgba(&src, &mut scratch), src.as_slice());
            let iters = if mode == BenchMode::Smoke { 4 } else { 400 };
            results.push(measure(
                "premultiply_rgba_opaque",
                iters,
                Some((frame_bytes, "B")),
                || {
                    let out = premultiply_rgba(black_box(&src), &mut scratch);
                    black_box(out);
                },
            ));
        }

        if matches("premultiply_rgba_sprite") {
            let src = synthetic_rgba_bytes(w, h, AlphaProfile::VnPortrait);
            let check = premultiply_rgba(&src, &mut scratch);
            // Corner pixel is outside the portrait ellipse (alpha == 0 -> all zeros).
            assert_eq!(&check[..4], &[0, 0, 0, 0]);
            let center = ((h / 2) * w + (w / 2)) as usize * 4;
            assert_eq!(&check[center..center + 4], &src[center..center + 4]);
            let iters = if mode == BenchMode::Smoke { 4 } else { 400 };
            results.push(measure(
                "premultiply_rgba_sprite",
                iters,
                Some((frame_bytes, "B")),
                || {
                    let out = premultiply_rgba(black_box(&src), &mut scratch);
                    black_box(out);
                },
            ));
        }

        if matches("premultiply_rgba_blend") {
            let src = synthetic_rgba_bytes(w, h, AlphaProfile::Translucent);
            let check = premultiply_rgba(&src, &mut scratch);
            let a = u16::from(src[3]);
            assert_eq!(check[0], ((u16::from(src[0]) * a + 127) / 255) as u8);
            assert_eq!(check[3], src[3]);
            let iters = if mode == BenchMode::Smoke { 4 } else { 300 };
            results.push(measure(
                "premultiply_rgba_blend",
                iters,
                Some((frame_bytes, "B")),
                || {
                    let out = premultiply_rgba(black_box(&src), &mut scratch);
                    black_box(out);
                },
            ));
        }
    }

    // 2. Scene object color filter (modes 2 & 17), common_image overlap, and horizontal blur
    if matches("scene_filter_color") || matches("scene_filter_blur") || matches("common_image") {
        let (w, h) = if mode == BenchMode::Smoke {
            (64u32, 64u32)
        } else {
            (640u32, 360u32)
        };
        let img = synthetic_rgba_sprite(w, h);
        let frame_bytes = u64::from(w) * u64::from(h) * 4;

        if matches("common_image") {
            let (pw, ph) = if mode == BenchMode::Smoke {
                (64u32, 64u32)
            } else {
                (784u32, 1536u32)
            };
            let old_img = synthetic_rgba_sprite(pw, ph);
            let new_img = synthetic_rgba_sprite(pw, ph);
            let bytes = u64::from(pw) * u64::from(ph) * 4;
            let (cw, ch, out, _) = common_image_pixels(&old_img, &new_img);
            assert_eq!((cw, ch, out.len() as u64), (pw, ph, bytes));
            let iters = if mode == BenchMode::Smoke { 4 } else { 300 };
            results.push(measure("common_image", iters, Some((bytes, "B")), || {
                let out = common_image_pixels(black_box(&old_img), black_box(&new_img));
                black_box(out);
            }));
        }

        if matches("scene_filter_color") {
            let src = img.pixels();
            let c2 = filter_color_pixels(src, 2, [210, 170, 130]);
            let c17 = filter_color_pixels(src, 17, [180, 120, 90]);
            assert_eq!(c2.len(), src.len());
            assert_eq!(c17.len(), src.len());
            assert_ne!(c2, c17);

            let iters = if mode == BenchMode::Smoke { 4 } else { 400 };
            results.push(measure(
                "scene_filter_color",
                iters,
                Some((frame_bytes * 2, "B")),
                || {
                    let a = filter_color_pixels(black_box(src), 2, [210, 170, 130]);
                    let b = filter_color_pixels(black_box(src), 17, [180, 120, 90]);
                    black_box((a, b));
                },
            ));
        }

        if matches("scene_filter_blur") {
            // Mode 256 triangular blur: radius = 12, step = 1.
            let extra = 12u32 | (1u32 << 16);
            let check = filter_rows(&img, true, extra)?;
            assert_eq!(check.len() as u64, frame_bytes);

            let iters = if mode == BenchMode::Smoke { 3 } else { 40 };
            results.push(measure(
                "scene_filter_blur",
                iters,
                Some((frame_bytes, "B")),
                || {
                    let blurred =
                        filter_rows(black_box(&img), true, extra).expect("valid row blur");
                    black_box(blurred);
                },
            ));
        }
    }

    // 3. Software high-quality scaling (`RgbaImage::resize` Mitchell & Lanczos3)
    if matches("scale_filter_mitchell") || matches("scale_filter_lanczos3") {
        let (src_w, src_h, dst_w, dst_h) = if mode == BenchMode::Smoke {
            (64u32, 36u32, 96u32, 54u32)
        } else {
            (640u32, 360u32, 960u32, 540u32)
        };
        let src_img = synthetic_rgba_sprite(src_w, src_h);
        let dst_bytes = u64::from(dst_w) * u64::from(dst_h) * 4;

        if matches("scale_filter_mitchell") {
            let check = src_img.resize([dst_w, dst_h], ScaleFilter::Mitchell)?;
            assert_eq!((check.width(), check.height()), (dst_w, dst_h));

            let iters = if mode == BenchMode::Smoke { 2 } else { 12 };
            results.push(measure(
                "scale_filter_mitchell",
                iters,
                Some((dst_bytes, "B")),
                || {
                    let resized = src_img
                        .resize(black_box([dst_w, dst_h]), ScaleFilter::Mitchell)
                        .expect("valid Mitchell resize");
                    black_box(resized);
                },
            ));
        }

        if matches("scale_filter_lanczos3") {
            let lanczos = ScaleFilter::Lanczos3 { anti_ringing: true };
            let check = src_img.resize([dst_w, dst_h], lanczos)?;
            assert_eq!((check.width(), check.height()), (dst_w, dst_h));

            let iters = if mode == BenchMode::Smoke { 2 } else { 10 };
            results.push(measure(
                "scale_filter_lanczos3",
                iters,
                Some((dst_bytes, "B")),
                || {
                    let resized = src_img
                        .resize(black_box([dst_w, dst_h]), lanczos)
                        .expect("valid Lanczos3 resize");
                    black_box(resized);
                },
            ));
        }
    }

    // 4. CMVS software scene preparation & CPU compositing with idle FontRenderer glyph cache
    if matches("scene_render") {
        let (canvas_w, canvas_h) = (320u32, 180u32);
        let screen = ScreenSize::new([canvas_w, canvas_h]).expect("valid screen size");
        let mut scene = SceneHost::default();
        scene.set_screen_size(screen);
        let cameras = CameraHost::default();

        let mut font = FontRenderer::from_bytes(minimal_bench_ttf(), 0)?;
        let mut messages = MessageHost::default();
        messages.set_glyph_metrics(font.metrics());
        messages.set_record_output(true);

        let [logical_w, logical_h] = messages.screen_size();
        let mut setup_code = Vec::new();
        push_call(
            &mut setup_code,
            0x215d,
            &[logical_h, logical_w, 60, 280, 110, 20, 0, 0],
        );
        push_call(&mut setup_code, 0x214e, &[1, 0]);
        push_call(&mut setup_code, 0x2152, &[0, u32::MAX, 0]);
        let setup_script = ps2_script(&setup_code, b"AAAAAAAA\0");
        let mut setup_vm = Machine::new(&setup_script)?;
        for _ in 0..2 {
            while !matches!(setup_vm.step()?, Step::System { .. }) {}
            let mut hosts = Hosts {
                messages: Some(&mut messages),
                ..Hosts::default()
            };
            dispatch::run(Semantics::Root, &mut setup_vm, &mut hosts)?;
        }
        while !matches!(setup_vm.step()?, Step::System { .. }) {}
        let mut input = ActionInput::default();
        messages.try_record_output(&mut setup_vm, &mut input, Default::default())?;
        messages.advance_frame(1_000);

        let bg_pixels = RgbaImage::new(
            canvas_w,
            canvas_h,
            [0x18u8, 0x24, 0x38, 0xff].repeat((canvas_w * canvas_h) as usize),
        )?;
        let mut bg_draw = DrawState::default();
        bg_draw.set_source_size(canvas_w, canvas_h);
        bg_draw.set_layer(0);
        let bg_obj = SceneObject {
            image: Some(ObjectImage {
                filter: None,
                name: b"bg.pb3".to_vec(),
                pixels: bg_pixels,
                alpha: false,
                surface: false,
            }),
            draw: Some(bg_draw),
            ..SceneObject::default()
        };

        let char_pixels = synthetic_rgba_sprite(96, 128);
        let mut char_draw = DrawState::default();
        char_draw.set_source_size(96, 128);
        char_draw.set_position([112, 24]);
        char_draw.set_blend_mode(1);
        char_draw.set_layer(1);
        let char_obj = SceneObject {
            image: Some(ObjectImage {
                filter: None,
                name: b"ch01.pb3".to_vec(),
                pixels: char_pixels,
                alpha: true,
                surface: false,
            }),
            draw: Some(char_draw),
            ..SceneObject::default()
        };

        let iters = if mode == BenchMode::Smoke { 3 } else { 40 };
        let canvas_bytes = u64::from(canvas_w) * u64::from(canvas_h) * 4;
        results.push(measure(
            "scene_render",
            iters,
            Some((canvas_bytes, "B")),
            || {
                let glyphs = font
                    .prepare_objects(black_box(&messages))
                    .expect("glyph objects");
                let mut additional: Vec<&SceneObject> = Vec::with_capacity(2 + glyphs.len() + 1);
                additional.push(&bg_obj);
                additional.push(&char_obj);
                additional.extend(glyphs.iter());
                additional.extend(messages.visible_window_objects());
                let frame = prepare_scene(&scene, Some(&cameras), &additional, canvas_w, canvas_h)
                    .expect("prepare_scene");
                let out = frame.render_cpu().expect("render_cpu");
                black_box(out);
            },
        ));
    }

    // 5. CVNS CPU compositing (opaque BG + tinted masked portrait + additive mask wipe + fade)
    if matches("scene_render_cvns") {
        let (w, h) = if mode == BenchMode::Smoke {
            (128u32, 72u32)
        } else {
            (640u32, 360u32)
        };
        let cvns = build_cvns_scene(w, h);
        let check = cvns_render::render(&cvns, true, 0x0010_1820, 224, w, h)?;
        assert_eq!((check.width(), check.height()), (w, h));
        // Verify that both the masked portrait (sprite 1) and mask-transition wipe (sprite 2)
        // visibly composite in front of the opaque background (sprite 0).
        let mut without_wipe = cvns.clone();
        without_wipe.sprites[2] = None;
        let bg_and_char = cvns_render::render(&without_wipe, true, 0x0010_1820, 224, w, h)?;
        assert_ne!(
            check, bg_and_char,
            "mask-transition wipe must affect output"
        );
        without_wipe.sprites[1] = None;
        let bg_only = cvns_render::render(&without_wipe, true, 0x0010_1820, 224, w, h)?;
        assert_ne!(
            bg_and_char, bg_only,
            "masked portrait must draw in front of background"
        );
        let canvas_bytes = u64::from(w) * u64::from(h) * 4;

        let iters = if mode == BenchMode::Smoke { 3 } else { 30 };
        results.push(measure(
            "scene_render_cvns",
            iters,
            Some((canvas_bytes, "B")),
            || {
                let out = cvns_render::render(black_box(&cvns), true, 0x0010_1820, 224, w, h)
                    .expect("valid CVNS render");
                black_box(out);
            },
        ));
    }

    Ok(())
}
