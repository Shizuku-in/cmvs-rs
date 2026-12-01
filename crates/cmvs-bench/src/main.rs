//! Zero-dependency microbenchmark runner for CMVS format, archive, video/DSP,
//! rendering, audio, and VM execution hot paths.

mod fixtures;
mod formats;
mod render;
mod runtime;
mod video;

use std::{
    error::Error,
    process::ExitCode,
    time::{Duration, Instant},
};

const USAGE: &str = "\
Usage: cmvs-bench [--smoke|--quick] [--list] [FILTER]

Options:
  FILTER             Run (or list) benchmarks whose names contain this text
  --smoke, --quick   Run with smaller inputs and fewer iterations
  --list             Print matching benchmark names and exit
  -h, --help         Print this help message";

const ALL_BENCHMARKS: &[&str] = &[
    // Format, codec, archive, and digest/checksum
    "lzss_encode",
    "lzss_decode",
    "pb3_encode",
    "pb3_decode",
    "cpz_lookup_o1",
    "jbp1_decode",
    "jbpd_decode",
    "jbpe_decode_alpha",
    "sha256_digest",
    "crc32_png",
    // Video YUV420 & Theora DSP
    "yuv420_to_rgba",
    "yuv420_pair_to_rgba",
    "yuv420_row_to_rgba",
    "theora_dsp_idct_full",
    "theora_dsp_idct_sparse",
    "theora_dsp_filter",
    // Texture upload, filters, software scaling, and CPU compositing
    #[cfg(feature = "wgpu")]
    "premultiply_rgba_opaque",
    #[cfg(feature = "wgpu")]
    "premultiply_rgba_sprite",
    #[cfg(feature = "wgpu")]
    "premultiply_rgba_blend",
    "common_image",
    "scene_filter_color",
    "scene_filter_blur",
    "scale_filter_mitchell",
    "scale_filter_lanczos3",
    "scene_render",
    "scene_render_cvns",
    // Audio DSP and VM execution
    "voice_compress",
    "vm_step",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BenchMode {
    Standard,
    Smoke,
}

#[derive(Debug)]
pub(crate) struct BenchResult {
    pub(crate) name: &'static str,
    pub(crate) iterations: u64,
    pub(crate) elapsed: Duration,
    pub(crate) units_per_iter: Option<(u64, &'static str)>,
}

impl BenchResult {
    fn ns_per_iter(&self) -> f64 {
        self.elapsed.as_secs_f64() * 1e9 / (self.iterations.max(1) as f64)
    }

    fn throughput_display(&self) -> String {
        let secs = self.elapsed.as_secs_f64();
        if secs <= 0.0 {
            return "-".to_owned();
        }
        match self.units_per_iter {
            Some((bytes, "B")) => {
                let mib_s = (bytes as f64 * self.iterations as f64) / (1024.0 * 1024.0) / secs;
                format!("{mib_s:8.1} MiB/s")
            }
            Some((ops, unit)) => {
                let mops_s = (ops as f64 * self.iterations as f64) / 1e6 / secs;
                format!("{mops_s:8.2} M{unit}/s")
            }
            None => "-".to_owned(),
        }
    }
}

pub(crate) fn measure(
    name: &'static str,
    iterations: u64,
    units_per_iter: Option<(u64, &'static str)>,
    mut f: impl FnMut(),
) -> BenchResult {
    // One untimed warmup iteration primes caches and lazy initializers.
    f();
    let start = Instant::now();
    for _ in 0..iterations {
        f();
    }
    BenchResult {
        name,
        iterations,
        elapsed: start.elapsed(),
        units_per_iter,
    }
}

fn target_simd_summary() -> String {
    #[allow(unused_mut)]
    let mut features: Vec<&'static str> = Vec::new();
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("sse2") {
            features.push("sse2");
        }
        if std::arch::is_x86_feature_detected!("ssse3") {
            features.push("ssse3");
        }
        if std::arch::is_x86_feature_detected!("sse4.1") {
            features.push("sse4.1");
        }
        if std::arch::is_x86_feature_detected!("avx2") {
            features.push("avx2");
        }
        if std::arch::is_x86_feature_detected!("sha") {
            features.push("sha");
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        if std::arch::is_aarch64_feature_detected!("neon") {
            features.push("neon");
        }
        if std::arch::is_aarch64_feature_detected!("crc") {
            features.push("crc");
        }
        if std::arch::is_aarch64_feature_detected!("sha2") {
            features.push("sha2");
        }
        if std::arch::is_aarch64_feature_detected!("dotprod") {
            features.push("dotprod");
        }
    }
    if features.is_empty() {
        std::env::consts::ARCH.to_owned()
    } else {
        format!("{} ({})", std::env::consts::ARCH, features.join(", "))
    }
}

fn run_suite(
    mode: BenchMode,
    filter: Option<&str>,
) -> Result<Vec<BenchResult>, Box<dyn Error + Send + Sync>> {
    let matches = |name: &str| filter.is_none_or(|pat| name.contains(pat));
    let mut results = Vec::new();
    formats::run(mode, &matches, &mut results)?;
    video::run(mode, &matches, &mut results)?;
    render::run(mode, &matches, &mut results)?;
    runtime::run(mode, &matches, &mut results)?;
    Ok(results)
}

#[derive(Debug, PartialEq, Eq)]
enum CliOutcome {
    Help,
    List {
        filter: Option<String>,
    },
    Run {
        mode: BenchMode,
        filter: Option<String>,
    },
}

fn parse_args<I: IntoIterator<Item = String>>(args: I) -> Result<CliOutcome, String> {
    let mut mode = BenchMode::Standard;
    let mut list = false;
    let mut filter = None;
    for arg in args {
        match arg.as_str() {
            "-h" | "--help" => return Ok(CliOutcome::Help),
            "--smoke" | "--quick" => mode = BenchMode::Smoke,
            "--list" => list = true,
            flag if flag.starts_with('-') => {
                return Err(format!("unknown option `{flag}` (pass --help for usage)"));
            }
            pat => {
                if filter.is_some() {
                    return Err("at most one benchmark filter pattern may be specified".to_owned());
                }
                filter = Some(pat.to_owned());
            }
        }
    }
    if list {
        Ok(CliOutcome::List { filter })
    } else {
        Ok(CliOutcome::Run { mode, filter })
    }
}

fn main() -> ExitCode {
    let parsed = match parse_args(std::env::args().skip(1)) {
        Ok(CliOutcome::Help) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Ok(CliOutcome::List { filter }) => {
            for &name in ALL_BENCHMARKS {
                if filter.as_deref().is_none_or(|pat| name.contains(pat)) {
                    println!("{name}");
                }
            }
            return ExitCode::SUCCESS;
        }
        Ok(run) => run,
        Err(msg) => {
            eprintln!("error: {msg}");
            return ExitCode::from(2);
        }
    };
    let CliOutcome::Run { mode, filter } = parsed else {
        unreachable!();
    };

    println!("target: {} | mode: {:?}", target_simd_summary(), mode);
    let suite_start = Instant::now();
    let results = match run_suite(mode, filter.as_deref()) {
        Ok(results) => results,
        Err(err) => {
            eprintln!("benchmark failure: {err}");
            return ExitCode::FAILURE;
        }
    };

    println!(
        "{:<26} {:>8} {:>14} {:>16}",
        "benchmark", "iters", "ns/iter", "throughput"
    );
    println!("{}", "-".repeat(68));
    for r in &results {
        println!(
            "{:<26} {:>8} {:>14.1} {:>16}",
            r.name,
            r.iterations,
            r.ns_per_iter(),
            r.throughput_display()
        );
    }
    println!(
        "\ncompleted {} benchmark(s) in {:.3}s ({:?} mode)",
        results.len(),
        suite_start.elapsed().as_secs_f64(),
        mode
    );
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smoke_benchmark_suite_runs_cleanly_and_covers_all_hot_paths() {
        let results = run_suite(BenchMode::Smoke, None).expect("smoke suite must succeed");
        let names: Vec<&str> = results.iter().map(|r| r.name).collect();
        assert_eq!(names.as_slice(), ALL_BENCHMARKS);
        for res in &results {
            assert!(res.iterations > 0);
            assert!(!res.throughput_display().is_empty());
        }
        assert_eq!(
            parse_args(["--quick".to_owned()]).unwrap(),
            CliOutcome::Run {
                mode: BenchMode::Smoke,
                filter: None,
            }
        );
        assert_eq!(
            parse_args(["--list".to_owned(), "theora".to_owned()]).unwrap(),
            CliOutcome::List {
                filter: Some("theora".to_owned()),
            }
        );
        assert_eq!(parse_args(["--help".to_owned()]).unwrap(), CliOutcome::Help);
        assert!(parse_args(["--unknown".to_owned()]).is_err());
        assert!(!target_simd_summary().is_empty());
    }

    #[test]
    fn filter_selects_expected_subset() {
        let filtered = run_suite(BenchMode::Smoke, Some("theora")).expect("filtered smoke suite");
        let names: Vec<&str> = filtered.iter().map(|r| r.name).collect();
        assert_eq!(
            names,
            vec![
                "theora_dsp_idct_full",
                "theora_dsp_idct_sparse",
                "theora_dsp_filter",
            ]
        );
    }
}
