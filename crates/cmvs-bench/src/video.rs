//! Video decoding DSP (`theora::dsp`) and YUV420-to-RGBA benchmarks.

use crate::{BenchMode, BenchResult, measure};
use cmvs_video::bench_kernels::{
    theora_filter_h, theora_filter_v, theora_inter_dc, theora_inter_full, theora_inter_sparse2,
    theora_inter_sparse4, theora_intra_full, theora_intra_sparse2, theora_intra_sparse4,
    yuv_convert_row, yuv_convert_row_pair,
};
use std::{error::Error, hint::black_box};

fn synthetic_yuv_planes(width: usize, height: usize) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let cw = width / 2;
    let ch = height / 2;
    let y: Vec<u8> = (0..width * height)
        .map(|i| (16 + ((i.wrapping_mul(37) ^ (i >> 5)) % 220)) as u8)
        .collect();
    let u: Vec<u8> = (0..cw * ch)
        .map(|i| (48 + ((i.wrapping_mul(29)) % 160)) as u8)
        .collect();
    let v: Vec<u8> = (0..cw * ch)
        .map(|i| (48 + ((i.wrapping_mul(53)) % 160)) as u8)
        .collect();
    (y, u, v)
}

pub fn run(
    mode: BenchMode,
    matches: &dyn Fn(&str) -> bool,
    results: &mut Vec<BenchResult>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // 1. End-to-end planar YUV 4:2:0 -> RGBA (existing public API benchmark, 640x360)
    if matches("yuv420_to_rgba") {
        let (w, h) = (640u32, 360u32);
        let (y_plane, u_plane, v_plane) = synthetic_yuv_planes(w as usize, h as usize);
        let frame_bytes = u64::from(w) * u64::from(h) * 4;
        let check = cmvs_video::convert_yuv420_planar(w, h, &y_plane, &u_plane, &v_plane)?;
        assert_eq!((check.width(), check.height()), (w, h));

        let iters = if mode == BenchMode::Smoke { 8 } else { 400 };
        results.push(measure(
            "yuv420_to_rgba",
            iters,
            Some((frame_bytes, "B")),
            || {
                let img = cmvs_video::convert_yuv420_planar(
                    black_box(w),
                    black_box(h),
                    black_box(&y_plane),
                    black_box(&u_plane),
                    black_box(&v_plane),
                )
                .expect("valid YUV420 buffers");
                black_box(img);
            },
        ));
    }

    // 2. Zero-alloc YUV420 paired-row & single-row kernels at 720p (isolates SIMD throughput)
    if matches("yuv420_pair_to_rgba") || matches("yuv420_row_to_rgba") {
        let (w, h) = if mode == BenchMode::Smoke {
            (320usize, 180usize)
        } else {
            (1280usize, 720usize)
        };
        let cw = w / 2;
        let ch = h / 2;
        let (y_plane, u_plane, v_plane) = synthetic_yuv_planes(w, h);
        let row_stride = w * 4;
        let mut rgba = vec![0u8; w * h * 4];
        let frame_bytes = (w * h * 4) as u64;

        if matches("yuv420_pair_to_rgba") {
            let iters = if mode == BenchMode::Smoke { 4 } else { 300 };
            results.push(measure(
                "yuv420_pair_to_rgba",
                iters,
                Some((frame_bytes, "B")),
                || {
                    for pair in 0..ch {
                        let y_row = pair * 2;
                        let luma0 = &y_plane[y_row * w..(y_row + 1) * w];
                        let luma1 = &y_plane[(y_row + 1) * w..(y_row + 2) * w];
                        let cb = &u_plane[pair * cw..(pair + 1) * cw];
                        let cr = &v_plane[pair * cw..(pair + 1) * cw];
                        let (out0, out1) = rgba[y_row * row_stride..(y_row + 2) * row_stride]
                            .split_at_mut(row_stride);
                        yuv_convert_row_pair(luma0, luma1, cb, cr, out0, out1, false);
                    }
                    black_box(&rgba);
                },
            ));
            assert_eq!(rgba[3], 255);
        }

        if matches("yuv420_row_to_rgba") {
            let iters = if mode == BenchMode::Smoke { 4 } else { 300 };
            results.push(measure(
                "yuv420_row_to_rgba",
                iters,
                Some((frame_bytes, "B")),
                || {
                    for row in 0..h {
                        let luma = &y_plane[row * w..(row + 1) * w];
                        let cb = &u_plane[(row / 2) * cw..(row / 2 + 1) * cw];
                        let cr = &v_plane[(row / 2) * cw..(row / 2 + 1) * cw];
                        let out = &mut rgba[row * row_stride..(row + 1) * row_stride];
                        yuv_convert_row(luma, cb, cr, out, false);
                    }
                    black_box(&rgba);
                },
            ));
            assert_eq!(rgba[3], 255);
        }
    }

    // 3. Theora DSP full 8x8 iDCT + fused intra/inter reconstruction (720p-equivalent plane)
    if matches("theora_dsp_idct_full") {
        let (cols, rows) = if mode == BenchMode::Smoke {
            (16usize, 8usize)
        } else {
            (160usize, 90usize) // 1280x720 luma = 14,400 8x8 blocks
        };
        let stride = cols * 8 + 16;
        let height = rows * 8 + 16;
        let mut dst = vec![128u8; stride * height];
        let pred_a: Vec<u8> = (0..stride * height)
            .map(|i| ((i.wrapping_mul(17) ^ (i >> 4)) & 0xff) as u8)
            .collect();
        let pred_b: Vec<u8> = (0..stride * height)
            .map(|i| ((i.wrapping_mul(31).wrapping_add(73)) & 0xff) as u8)
            .collect();

        // 16 distinct dense 8x8 residual coefficient blocks.
        let coeff_bank: Vec<[i16; 64]> = (0..16)
            .map(|k| {
                let mut c = [0i16; 64];
                for (i, slot) in c.iter_mut().enumerate() {
                    let v = ((k * 97 + i * 37) % 1024) as i16 - 512;
                    *slot = v / (1 + (i as i16 / 16));
                }
                c
            })
            .collect();

        let blocks = (cols * rows) as u64;
        let iters = if mode == BenchMode::Smoke { 4 } else { 100 };
        results.push(measure(
            "theora_dsp_idct_full",
            iters,
            Some((blocks, "blk")),
            || {
                let mut idx = 0usize;
                for by in 0..rows {
                    let row_off = (by * 8 + 4) * stride + 4;
                    for bx in 0..cols {
                        let off = row_off + bx * 8;
                        let coeffs = &coeff_bank[idx & 15];
                        match idx % 3 {
                            0 => theora_intra_full(&mut dst[off..], stride, coeffs),
                            1 => theora_inter_full(
                                &mut dst[off..],
                                stride,
                                &pred_a[off + 1..],
                                None,
                                coeffs,
                            ),
                            _ => theora_inter_full(
                                &mut dst[off..],
                                stride,
                                &pred_a[off + 1..],
                                Some(&pred_b[off + stride + 2..]),
                                coeffs,
                            ),
                        }
                        idx += 1;
                    }
                }
                black_box(&dst);
            },
        ));
    }

    // 4. Theora DSP sparse iDCT (sparse4 / sparse2 / inter_dc mix matching typical inter frames)
    if matches("theora_dsp_idct_sparse") {
        let (cols, rows) = if mode == BenchMode::Smoke {
            (16usize, 8usize)
        } else {
            (160usize, 90usize)
        };
        let stride = cols * 8 + 16;
        let height = rows * 8 + 16;
        let mut dst = vec![128u8; stride * height];
        let pred_a: Vec<u8> = (0..stride * height)
            .map(|i| ((i.wrapping_mul(23) ^ (i >> 3)) & 0xff) as u8)
            .collect();
        let pred_b: Vec<u8> = (0..stride * height)
            .map(|i| ((i.wrapping_mul(41).wrapping_add(19)) & 0xff) as u8)
            .collect();

        let sparse4_bank: Vec<[i16; 10]> = (0..16)
            .map(|k| std::array::from_fn(|i| (((k * 83 + i * 53) % 768) as i16) - 384))
            .collect();

        let blocks = (cols * rows) as u64;
        let iters = if mode == BenchMode::Smoke { 4 } else { 300 };
        results.push(measure(
            "theora_dsp_idct_sparse",
            iters,
            Some((blocks, "blk")),
            || {
                let mut idx = 0usize;
                for by in 0..rows {
                    let row_off = (by * 8 + 4) * stride + 4;
                    for bx in 0..cols {
                        let off = row_off + bx * 8;
                        let s4 = &sparse4_bank[idx & 15];
                        match idx % 5 {
                            0 => theora_intra_sparse4(&mut dst[off..], stride, s4),
                            1 => theora_inter_sparse4(
                                &mut dst[off..],
                                stride,
                                &pred_a[off + 1..],
                                Some(&pred_b[off + stride + 1..]),
                                s4,
                            ),
                            2 => theora_intra_sparse2(&mut dst[off..], stride, s4[0], s4[1], s4[2]),
                            3 => theora_inter_sparse2(
                                &mut dst[off..],
                                stride,
                                &pred_a[off + 2..],
                                None,
                                s4[0],
                                s4[1],
                                s4[2],
                            ),
                            _ => theora_inter_dc(
                                &mut dst[off..],
                                stride,
                                &pred_a[off + 1..],
                                Some(&pred_b[off + stride..]),
                                s4[0] >> 4,
                            ),
                        }
                        idx += 1;
                    }
                }
                black_box(&dst);
            },
        ));
    }

    // 5. Theora deblocking loop filter (`filter_h` + `filter_v` across a 720p plane)
    if matches("theora_dsp_filter") {
        let (cols, rows) = if mode == BenchMode::Smoke {
            (16usize, 8usize)
        } else {
            (160usize, 90usize)
        };
        let stride = cols * 8 + 16;
        let height = rows * 8 + 16;
        let initial: Vec<u8> = (0..stride * height)
            .map(|i| {
                // Align 8x8 checkerboard jumps with the +4 margin so transitions sit directly on
                // the filtered horizontal and vertical block edges.
                let x = i % stride;
                let y = i / stride;
                let bx = x.wrapping_sub(4) / 8;
                let by = y.wrapping_sub(4) / 8;
                let base = if (bx ^ by) & 1 == 0 { 96 } else { 160 };
                (base + ((x * 3 + y * 5) & 31)) as u8
            })
            .collect();
        let mut plane = initial.clone();

        // Both horizontal (between row blocks) and vertical (between column blocks) edges.
        let h_edges = (rows - 1) * cols;
        let v_edges = rows * (cols - 1);
        let edges = (h_edges + v_edges) as u64;
        let iters = if mode == BenchMode::Smoke { 4 } else { 400 };
        results.push(measure(
            "theora_dsp_filter",
            iters,
            Some((edges, "edge")),
            || {
                // Sweep all interior horizontal and vertical 8-pixel edges in place with varying
                // loop-filter limits.
                let mut limit = 24u8;
                for by in 1..rows {
                    let start_row = (by * 8 + 4 - 2) * stride + 4;
                    for bx in 0..cols {
                        theora_filter_h(&mut plane, start_row + bx * 8, stride, limit);
                        limit = 16 + (limit.wrapping_add(7) & 31);
                    }
                }
                for by in 0..rows {
                    let start_row = (by * 8 + 4) * stride + 4;
                    for bx in 1..cols {
                        theora_filter_v(&mut plane, start_row + bx * 8 - 2, stride, limit);
                        limit = 16 + (limit.wrapping_add(11) & 31);
                    }
                }
                black_box(&plane);
            },
        ));
        assert_ne!(plane, initial);
    }

    Ok(())
}
