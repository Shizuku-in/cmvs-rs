//! Compression, image/frame codec, archive lookup, and digest/checksum benchmarks.

use crate::{
    BenchMode, BenchResult,
    fixtures::{
        build_cpz5_archive, build_jbp1_stream, build_jbpd_or_jbpe_stream, synthetic_lzss_input,
        synthetic_rgba_sprite,
    },
    measure,
};
use cmvs_core::{
    format::{
        cpz::ArchiveIndex,
        digest::sha256,
        jbp1, jbpd, lzss,
        pb3::{self, EncodeDepth},
    },
    render::raster::crc32,
};
use std::{error::Error, hint::black_box, io::Cursor};

pub fn run(
    mode: BenchMode,
    matches: &dyn Fn(&str) -> bool,
    results: &mut Vec<BenchResult>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // 1. LZSS encode & decode
    if matches("lzss_encode") || matches("lzss_decode") {
        let lzss_len = if mode == BenchMode::Smoke {
            4 * 1024
        } else {
            32 * 1024
        };
        let lzss_plain = synthetic_lzss_input(lzss_len);
        let lzss_compressed = lzss::encode(&lzss_plain);
        assert_eq!(
            lzss::decode(&lzss_compressed, lzss_plain.len())?,
            lzss_plain
        );

        if matches("lzss_encode") {
            let iters = if mode == BenchMode::Smoke { 2 } else { 40 };
            results.push(measure(
                "lzss_encode",
                iters,
                Some((lzss_plain.len() as u64, "B")),
                || {
                    black_box(lzss::encode(black_box(&lzss_plain)));
                },
            ));
        }
        if matches("lzss_decode") {
            let iters = if mode == BenchMode::Smoke { 4 } else { 200 };
            results.push(measure(
                "lzss_decode",
                iters,
                Some((lzss_plain.len() as u64, "B")),
                || {
                    let decoded =
                        lzss::decode(black_box(&lzss_compressed), black_box(lzss_plain.len()))
                            .expect("valid LZSS stream");
                    black_box(decoded);
                },
            ));
        }
    }

    // 2. PB3 encode & decode (SIMD prefix_sum + plane interleave)
    if matches("pb3_encode") || matches("pb3_decode") {
        let (pb3_w, pb3_h) = if mode == BenchMode::Smoke {
            (64, 64)
        } else {
            (128, 128)
        };
        let sprite = synthetic_rgba_sprite(pb3_w, pb3_h);
        let pb3_bytes = pb3::encode(&sprite, EncodeDepth::Rgba32)?;
        assert_eq!(pb3::decode(&pb3_bytes)?, sprite);
        let raw_rgba_len = u64::from(pb3_w) * u64::from(pb3_h) * 4;

        if matches("pb3_encode") {
            let iters = if mode == BenchMode::Smoke { 2 } else { 25 };
            results.push(measure(
                "pb3_encode",
                iters,
                Some((raw_rgba_len, "B")),
                || {
                    let encoded =
                        pb3::encode(black_box(&sprite), EncodeDepth::Rgba32).expect("PB3 encode");
                    black_box(encoded);
                },
            ));
        }
        if matches("pb3_decode") {
            let iters = if mode == BenchMode::Smoke { 4 } else { 80 };
            results.push(measure(
                "pb3_decode",
                iters,
                Some((raw_rgba_len, "B")),
                || {
                    let decoded = pb3::decode(black_box(&pb3_bytes)).expect("PB3 decode");
                    black_box(decoded);
                },
            ));
        }
    }

    // 3. CPZ O(1) case-folded archive lookup (1,200 entries)
    if matches("cpz_lookup_o1") {
        let cpz_bytes = build_cpz5_archive(1_200);
        let index = ArchiveIndex::read(&mut Cursor::new(&cpz_bytes))?;
        assert_eq!(index.entries().len(), 1_200);
        assert_eq!(index.lookup(b"RES_1199_SCENE.PB3")?, Some(1_199));
        let queries: [&[u8]; 4] = [
            b"RES_0000_SCENE.PB3",
            b"Res_0599_Scene.pb3",
            b"RES_1199_SCENE.PB3",
            b"MISSING_RESOURCE.PB3",
        ];
        let batch = if mode == BenchMode::Smoke { 64 } else { 2_000 };
        let iters = if mode == BenchMode::Smoke { 4 } else { 50 };
        results.push(measure(
            "cpz_lookup_o1",
            iters,
            Some((batch * queries.len() as u64, "ops")),
            || {
                for _ in 0..batch {
                    for query in queries {
                        let hit = index.lookup(black_box(query)).expect("valid lookup query");
                        black_box(hit);
                    }
                }
            },
        ));
    }

    // 4. JBP1 decode (PB3B type 2/3 & CMV3/4 — exercises JBP1 iDCT + checked YCbCr->RGBA)
    if matches("jbp1_decode") {
        let (w, h) = if mode == BenchMode::Smoke {
            (64u16, 64u16)
        } else {
            (640u16, 360u16)
        };
        let stream = build_jbp1_stream(w, h);
        let check = jbp1::decode(&stream)?;
        assert_eq!((check.width, check.height), (w, h));
        let out_bytes = u64::from(w) * u64::from(h) * 4;
        assert_eq!(check.rgba.len() as u64, out_bytes);

        let iters = if mode == BenchMode::Smoke { 3 } else { 60 };
        results.push(measure(
            "jbp1_decode",
            iters,
            Some((out_bytes, "B")),
            || {
                let decoded = jbp1::decode(black_box(&stream)).expect("valid JBP1 stream");
                black_box(decoded);
            },
        ));
    }

    // 5. JBPD decode (CMV6 opaque frame — exercises JBPD iDCT + unchecked YCbCr->RGBA)
    if matches("jbpd_decode") {
        let (w, h) = if mode == BenchMode::Smoke {
            (64u16, 64u16)
        } else {
            (640u16, 360u16)
        };
        let stream = build_jbpd_or_jbpe_stream(w, h, false);
        let check = jbpd::decode(&stream)?;
        assert_eq!(
            (check.width(), check.height()),
            (u32::from(w), u32::from(h))
        );
        let out_bytes = u64::from(w) * u64::from(h) * 4;

        let iters = if mode == BenchMode::Smoke { 3 } else { 60 };
        results.push(measure(
            "jbpd_decode",
            iters,
            Some((out_bytes, "B")),
            || {
                let decoded = jbpd::decode(black_box(&stream)).expect("valid JBPD stream");
                black_box(decoded);
            },
        ));
    }

    // 6. JBPE decode (CMV8 32-bit RGBA scene movie — exercises JBPD iDCT + YCbCr + alpha blocks)
    if matches("jbpe_decode_alpha") {
        let (w, h) = if mode == BenchMode::Smoke {
            (64u16, 64u16)
        } else {
            (640u16, 360u16)
        };
        let stream = build_jbpd_or_jbpe_stream(w, h, true);
        let check = jbpd::decode_alpha(&stream)?;
        assert_eq!(
            (check.width(), check.height()),
            (u32::from(w), u32::from(h))
        );
        let out_bytes = u64::from(w) * u64::from(h) * 4;

        let iters = if mode == BenchMode::Smoke { 3 } else { 40 };
        results.push(measure(
            "jbpe_decode_alpha",
            iters,
            Some((out_bytes, "B")),
            || {
                let decoded = jbpd::decode_alpha(black_box(&stream)).expect("valid JBPE stream");
                black_box(decoded);
            },
        ));
    }

    // 7. SHA-256 digest (startup profile / integrity check throughput; ARMv8 `sha2` target)
    if matches("sha256_digest") {
        let len = if mode == BenchMode::Smoke {
            32 * 1024
        } else {
            1024 * 1024
        };
        let payload = synthetic_lzss_input(len);
        let expected = sha256(&payload);
        assert_ne!(expected, [0u8; 32]);

        let iters = if mode == BenchMode::Smoke { 4 } else { 64 };
        results.push(measure(
            "sha256_digest",
            iters,
            Some((len as u64, "B")),
            || {
                let digest = sha256(black_box(&payload));
                black_box(digest);
            },
        ));
    }

    // 8. CRC-32 checksum (PNG screenshot export; ARMv8 `crc` target)
    if matches("crc32_png") {
        let len = if mode == BenchMode::Smoke {
            32 * 1024
        } else {
            1024 * 1024
        };
        let payload = synthetic_lzss_input(len);
        let expected = crc32(&payload);
        assert_ne!(expected, 0);

        let iters = if mode == BenchMode::Smoke { 4 } else { 128 };
        results.push(measure("crc32_png", iters, Some((len as u64, "B")), || {
            let sum = crc32(black_box(&payload));
            black_box(sum);
        }));
    }

    Ok(())
}
