//! Audio DSP (`VoiceCompressor` SOLA) and VM execution benchmarks.

use crate::{
    BenchMode, BenchResult,
    fixtures::{build_vm_loop_script, synthetic_voice_pcm},
    measure,
};
use cmvs_core::{host::audio::VoiceCompressor, vm::machine::Machine};
use std::{error::Error, hint::black_box};

pub fn run(
    mode: BenchMode,
    matches: &dyn Fn(&str) -> bool,
    results: &mut Vec<BenchResult>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // 1. Pitch-preserving SOLA voice time compression (1.5x, 44.1 kHz mono)
    if matches("voice_compress") {
        let sample_count = if mode == BenchMode::Smoke {
            6_000usize
        } else {
            44_100usize
        };
        let pcm = synthetic_voice_pcm(sample_count);
        let chunk_bytes = 0x1000u32;

        let compress_once = |input: &[i16]| -> usize {
            let mut compressor = VoiceCompressor::new(1.5, 44_100, 1)
                .expect("valid compressor parameters")
                .expect("1.5x mono attaches compressor");
            let mut at = 0usize;
            let mut produced = 0usize;
            while !compressor.ended() {
                let req = compressor.request(chunk_bytes);
                let end = (at + req as usize / 2).min(input.len());
                let out = compressor
                    .process(chunk_bytes, &input[at..end])
                    .expect("valid SOLA chunk");
                produced += out.len();
                at = end;
            }
            produced
        };
        let check_samples = compress_once(&pcm);
        assert!(check_samples > 0);

        let iters = if mode == BenchMode::Smoke { 2 } else { 15 };
        results.push(measure(
            "voice_compress",
            iters,
            Some((sample_count as u64, "smp")),
            || {
                let produced = compress_once(black_box(&pcm));
                black_box(produced);
            },
        ));
    }

    // 2. VM instruction stepping
    if matches("vm_step") {
        let loop_script = build_vm_loop_script();
        let mut vm = Machine::new(&loop_script)?;
        vm.state_mut().set_integer(8, 0).expect("slot 8");
        vm.state_mut().set_integer(12, 0).expect("slot 12");
        let steps_per_iter = if mode == BenchMode::Smoke { 300 } else { 6_000 };
        let iters = if mode == BenchMode::Smoke { 4 } else { 50 };
        results.push(measure(
            "vm_step",
            iters,
            Some((steps_per_iter, "inst")),
            || {
                for _ in 0..steps_per_iter {
                    let step = vm.step().expect("valid VM loop step");
                    black_box(step);
                }
            },
        ));
    }

    Ok(())
}
