# cmvs-bench

Zero-dependency microbenchmark runner for CMVS engine hot paths using synthetic inputs.

## Benchmarks

### Format, Archive, and Digest

| Name | Covers |
|---|---|
| `lzss_encode`, `lzss_decode` | `cmvs-core::format::lzss` compression and decompression |
| `pb3_encode`, `pb3_decode` | `cmvs-core::format::pb3` RGBA32 image encoding and SIMD decoding |
| `cpz_lookup_o1` | Case-folded `O(1)` lookup on a 1,200-entry `CPZ5` archive |
| `jbp1_decode` | `cmvs-core::format::jbp1::decode` multi-MCU AC-populated JBP1 stream |
| `jbpd_decode` | `cmvs-core::format::jbpd::decode` multi-tile CMV6 opaque stream |
| `jbpe_decode_alpha` | `cmvs-core::format::jbpd::decode_alpha` multi-tile CMV8 32-bit RGBA stream |
| `sha256_digest` | `cmvs-core::format::digest::sha256` 1 MiB throughput |
| `crc32_png` | `cmvs-core::render::raster::crc32` 1 MiB throughput |

### Video and Theora DSP

| Name | Covers |
|---|---|
| `yuv420_to_rgba` | `cmvs-video::convert_yuv420_planar` end-to-end 640×360 conversion |
| `yuv420_pair_to_rgba` | Zero-alloc 720p paired-row `yuv::convert_row_pair` SIMD kernel |
| `yuv420_row_to_rgba` | Zero-alloc 720p single-row `yuv::convert_row` SIMD kernel |
| `theora_dsp_idct_full` | 720p-equivalent 8×8 full iDCT + fused intra/inter reconstruction |
| `theora_dsp_idct_sparse` | 720p-equivalent sparse4 / sparse2 / inter-DC fused reconstruction |
| `theora_dsp_filter` | 720p-equivalent horizontal and vertical deblocking loop filters |

### Rendering, Filters, and Scaling

| Name | Covers |
|---|---|
| `premultiply_rgba_opaque` | `cmvs-wgpu` `premultiply_rgba` on 720p all-opaque frames (`--features wgpu`) |
| `premultiply_rgba_sprite` | `cmvs-wgpu` `premultiply_rgba` on 720p visual-novel portrait alpha distribution (`--features wgpu`) |
| `premultiply_rgba_blend` | `cmvs-wgpu` `premultiply_rgba` on 720p all-translucent frames (`--features wgpu`) |
| `scene_filter_color` | Scene image color filters (modes 2 & 17) on 640×360 RGBA |
| `scene_filter_blur` | Scene horizontal triangular blur filter (mode 256) on 640×360 RGBA |
| `scale_filter_mitchell` | `RgbaImage::resize` 640×360 → 960×540 (`ScaleFilter::Mitchell`) |
| `scale_filter_lanczos3` | `RgbaImage::resize` 640×360 → 960×540 (`ScaleFilter::Lanczos3`, anti-ringing) |
| `scene_render` | `cmvs-font` glyph object preparation, `prepare_scene`, and CMVS CPU compositing |
| `scene_render_cvns` | CVNS CPU compositing (opaque BG, tinted masked portrait, additive mask wipe, fade) |

### Audio DSP and VM

| Name | Covers |
|---|---|
| `voice_compress` | `VoiceCompressor` 1.5× mono 44.1 kHz SOLA time-compression |
| `vm_step` | Tight `cmvs-core::vm::machine::Machine` bytecode loop stepping |

## Usage

From the workspace root:

```sh
cargo run --release -p cmvs-bench -- [--smoke|--quick] [--list] [FILTER]
# Include cmvs-wgpu texture-upload premultiply benchmarks:
cargo run --release -p cmvs-bench --features wgpu -- [--smoke|--quick] [--list] [FILTER]
```

- `FILTER`: run (or list) benchmarks whose names contain the given substring (e.g. `theora`, `jbp`, `premultiply`).
- `--smoke`, `--quick`: run with smaller inputs and fewer iterations.
- `--list`: print matching benchmark names and exit.

## Testing

```sh
cargo test -p cmvs-bench
```

Runs the full benchmark suite in smoke mode and checks CLI argument parsing and filtering.
