//! Standalone benchmark for the clip playback pipeline: `ClipPlayerReader::open`,
//! `read_video_frame`, `read_audio_chunk` and `seek`, plus the BGRA frame hand-off the GPUI
//! player performs (`bgra_to_render_image`), process CPU time, working set and GPU engine use.
//!
//! Run with a real clip (the fast profile keeps the run honest but optimized):
//!
//! ```text
//! cargo run --profile fast --example bench_playback -- ../clips/clip_2026-12-08_22-36-49.mp4
//! ```
//!
//! Two render numbers are reported because the app's real hand-off and a true colour conversion
//! differ by an order of magnitude:
//!   * `render_wrap_*`  — `image::ImageBuffer::from_raw` + `RenderImage::new` (zero-copy wrap,
//!     what `gpui/src/widgets.rs::bgra_to_render_image` costs: an `Arc` allocation).
//!   * `render_swizzle_*` — a full BGRA -> RGBA channel swap into a fresh buffer, i.e. the upper
//!     bound of what converting to RGBA would cost if a consumer needed it.
//!
//! GPU use is sampled from PDH `\GPU Engine(*)\Utilization Percentage`, filtered to this process,
//! so `hardware_decode` reports whether Media Foundation actually handed the clip to a GPU video
//! decoder (VideoDecode/VideoProcessing engine) while frames were being decoded.

use std::collections::BTreeMap;
use std::hint::black_box;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::Performance::{
    PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW,
    PdhOpenQueryW, PDH_CSTATUS_NEW_DATA, PDH_CSTATUS_VALID_DATA, PDH_FMT_COUNTERVALUE_ITEM_W,
    PDH_FMT_DOUBLE, PDH_MORE_DATA,
};
use windows::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

use clip::trim::ClipPlayerReader;

/// How often the GPU sampler collects a PDH sample.
const GPU_SAMPLE_MS: u64 = 100;
/// GPU engines whose use means a hardware video decoder or processor ran. Windows 11 names the
/// fixed-function video engine `Video Codec Engine`; older WDDM drivers spell out the node type.
const VIDEO_ENGINES: [&str; 3] = ["videodecode", "videoprocessing", "video codec"];

fn main() {
    if let Err(e) = run() {
        eprintln!("bench_playback: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let (path, seeks) = parse_args()?;
    let clip_mb = std::fs::metadata(&path).map_or(0.0, |m| m.len() as f64 / (1024.0 * 1024.0));

    println!("clip: {}", path.display());
    println!("clip_size_mb: {clip_mb:.2}");
    println!("seek_samples: {seeks}");

    let cores = thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    let cpu0 = cpu_times();
    let mem0 = memory();
    let wall0 = Instant::now();
    let gpu = GpuSampler::start();

    let t = Instant::now();
    let mut reader = ClipPlayerReader::open(&path).map_err(|e| format!("open failed: {e}"))?;
    let open_ms = millis(t.elapsed());
    let duration_ms = reader.duration_ms();
    let has_audio = reader.has_audio();
    println!("duration_ms: {duration_ms}");
    println!("open_ms: {open_ms:.3}");
    println!("has_audio: {has_audio}");

    // --- video decode + render hand-off ---------------------------------------------------
    let mut decode = Stats::default();
    let mut swizzle = Stats::default();
    let mut wrap = Stats::default();
    let mut frames = 0usize;
    let mut first_ms = 0.0f64;
    let mut dims = (0u32, 0u32);
    let mut frame_bytes = 0usize;
    let loop_start = Instant::now();
    loop {
        let t = Instant::now();
        let frame = reader.read_video_frame().map_err(|e| format!("decode failed: {e}"))?;
        let read_ms = millis(t.elapsed());
        let Some(frame) = frame else { break };
        if frames == 0 {
            first_ms = read_ms;
        }
        decode.push(read_ms);
        frames += 1;
        dims = (frame.width, frame.height);
        frame_bytes = frame.bgra.len();

        let t = Instant::now();
        let rgba = bgra_to_rgba(&frame.bgra);
        swizzle.push(millis(t.elapsed()));

        let t = Instant::now();
        let image = wrap_image(frame.width, frame.height, rgba);
        wrap.push(millis(t.elapsed()));
        black_box(&image);
    }
    let loop_ms = millis(loop_start.elapsed());
    let decode_wall_ms = decode.total();

    // --- audio decode ----------------------------------------------------------------------
    let mut audio = Stats::default();
    let mut chunks = 0usize;
    let mut audio_frames = 0usize;
    let audio_start = Instant::now();
    loop {
        let t = Instant::now();
        let chunk = reader.read_audio_chunk().map_err(|e| format!("audio failed: {e}"))?;
        let dt = millis(t.elapsed());
        let Some(samples) = chunk else { break };
        audio.push(dt);
        chunks += 1;
        audio_frames += samples.len() / 2;
    }
    let audio_wall_ms = millis(audio_start.elapsed());

    // --- seeks -----------------------------------------------------------------------------
    let mut seek = Stats::default();
    let mut seek_frame = Stats::default();
    let mut seek_preview = Stats::default();
    for k in 0..seeks {
        let at = if seeks <= 1 { 0 } else { duration_ms * k as u64 / seeks as u64 };

        let t = Instant::now();
        reader.seek(at).map_err(|e| format!("seek({at}) failed: {e}"))?;
        seek.push(millis(t.elapsed()));

        let t = Instant::now();
        let frame = reader.read_video_frame().map_err(|e| format!("post-seek decode failed: {e}"))?;
        seek_frame.push(millis(t.elapsed()));
        black_box(&frame);

        let t = Instant::now();
        let preview = reader.seek_preview(at).map_err(|e| format!("seek_preview({at}) failed: {e}"))?;
        seek_preview.push(millis(t.elapsed()));
        black_box(&preview);
    }

    let pipeline_wall_ms = millis(wall0.elapsed());
    drop(reader);
    let cpu1 = cpu_times();
    let mem1 = memory();
    let gpu = gpu.stop();

    // --- report ----------------------------------------------------------------------------
    println!(
        "frame_size: {}x{} ({:.2} MB/frame)",
        dims.0,
        dims.1,
        frame_bytes as f64 / (1024.0 * 1024.0)
    );
    println!("video_frames: {frames}");
    println!("video_decode_wall_ms: {decode_wall_ms:.2}");
    println!("video_decode_first_frame_ms: {first_ms:.3}");
    println!("video_decode_avg_ms: {:.3}", decode.avg());
    println!("video_decode_p95_ms: {:.3}", decode.pct(0.95));
    println!("video_decode_max_ms: {:.3}", decode.max());
    println!("video_decode_fps: {:.1}", rate(frames, decode_wall_ms));
    println!("video_decode_realtime_x: {:.2}", realtime_x(duration_ms, decode_wall_ms));

    println!("render_wrap_avg_ms: {:.4}", wrap.avg());
    println!("render_wrap_p95_ms: {:.4}", wrap.pct(0.95));
    println!("render_swizzle_avg_ms: {:.3}", swizzle.avg());
    println!("render_swizzle_p95_ms: {:.3}", swizzle.pct(0.95));
    println!("render_swizzle_fps: {:.1}", rate(frames, swizzle.total()));
    println!(
        "video_pipeline_wall_ms: {:.2}",
        (loop_ms - swizzle.total()).max(0.0)
    );
    println!(
        "video_pipeline_fps: {:.1}",
        rate(frames, (loop_ms - swizzle.total()).max(0.0))
    );

    println!("audio_chunks: {chunks}");
    println!("audio_frames: {audio_frames} ({:.2} s)", audio_frames as f64 / 48_000.0);
    println!("audio_wall_ms: {audio_wall_ms:.2}");
    println!("audio_avg_chunk_ms: {:.3}", audio.avg());
    println!("audio_p95_chunk_ms: {:.3}", audio.pct(0.95));
    println!("audio_chunks_per_s: {:.1}", rate(chunks, audio_wall_ms));

    println!("seek_count: {seeks}");
    println!("seek_avg_ms: {:.3}", seek.avg());
    println!("seek_p95_ms: {:.3}", seek.pct(0.95));
    println!("seek_max_ms: {:.3}", seek.max());
    println!("seek_first_frame_avg_ms: {:.3}", seek_frame.avg());
    println!("seek_first_frame_p95_ms: {:.3}", seek_frame.pct(0.95));
    println!("seek_preview_avg_ms: {:.3}", seek_preview.avg());
    println!("seek_preview_p95_ms: {:.3}", seek_preview.pct(0.95));

    println!("pipeline_wall_ms: {pipeline_wall_ms:.2}");
    match (cpu0, cpu1) {
        (Some((u0, k0)), Some((u1, k1))) => {
            let user = u1 - u0;
            let kernel = k1 - k0;
            let total = user + kernel;
            println!("cpu_user_ms: {user:.2}");
            println!("cpu_kernel_ms: {kernel:.2}");
            println!("cpu_total_ms: {total:.2}");
            println!("cpu_pct_one_core: {:.1}", pct_of(total, pipeline_wall_ms));
            println!(
                "cpu_pct_all_cores: {:.1}",
                pct_of(total, pipeline_wall_ms * cores as f64)
            );
        }
        _ => println!("cpu: unavailable (GetProcessTimes failed)"),
    }
    println!("logical_cores: {cores}");
    match (mem0, mem1) {
        (Some((ws0, _)), Some((ws1, peak))) => {
            println!("mem_working_set_mb_start: {ws0:.1}");
            println!("mem_working_set_mb_end: {ws1:.1}");
            println!("mem_peak_working_set_mb: {peak:.1}");
        }
        _ => println!("mem: unavailable (GetProcessMemoryInfo failed)"),
    }
    match gpu {
        Ok(gpu) => {
            println!("gpu_samples: {}", gpu.samples);
            println!("gpu_pid_util_avg_pct: {:.1}", if gpu.samples == 0 { 0.0 } else { gpu.sum / gpu.samples as f64 });
            println!("gpu_pid_util_max_pct: {:.1}", gpu.max);
            println!(
                "gpu_system_util_avg_pct: {:.1}",
                if gpu.samples == 0 { 0.0 } else { gpu.system_sum / gpu.samples as f64 }
            );
            println!(
                "gpu_system_util_max_pct: {:.1}",
                gpu.system_max
            );
            for (engine, value) in &gpu.engines {
                println!("gpu_engine_max_pct[{engine}]: {value:.1}");
            }
            let hw = gpu.video_seen && gpu.video_max > 1.0;
            println!("gpu_video_engine_seen: {}", if gpu.video_seen { "yes" } else { "no" });
            println!("gpu_video_engine_max_pct: {:.1}", gpu.video_max);
            println!("hardware_decode: {}", if hw { "yes" } else { "no" });
        }
        Err(e) => {
            println!("gpu: unavailable ({e})");
            println!("hardware_decode: unknown");
        }
    }
    Ok(())
}

fn parse_args() -> Result<(PathBuf, usize), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut path = None;
    let mut seeks = 16usize;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--seeks" => {
                i += 1;
                seeks = args
                    .get(i)
                    .and_then(|v| v.parse().ok())
                    .ok_or_else(|| "--seeks needs a number".to_string())?;
            }
            flag if flag.starts_with("--") => return Err(format!("unknown flag {flag}")),
            other => path = Some(PathBuf::from(other)),
        }
        i += 1;
    }
    Ok(match path {
        Some(p) => (p, seeks),
        None => (newest_clip()?, seeks),
    })
}

/// Newest `.mp4` in the repo's `clips/` folder, so a bare run needs no arguments.
fn newest_clip() -> Result<PathBuf, String> {
    let dirs = ["../clips", "clips", "."];
    for dir in dirs {
        let dir = Path::new(dir);
        let Ok(entries) = std::fs::read_dir(dir) else { continue };
        let newest = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("mp4")))
            .filter_map(|p| Some((std::fs::metadata(&p).ok()?.modified().ok()?, p)))
            .max_by_key(|(t, _)| *t)
            .map(|(_, p)| p);
        if let Some(p) = newest {
            return Ok(p);
        }
    }
    Err("no .mp4 found in ../clips; pass a clip path".into())
}

#[derive(Default)]
struct Stats {
    samples: Vec<f64>,
}

impl Stats {
    fn push(&mut self, ms: f64) {
        self.samples.push(ms);
    }

    fn total(&self) -> f64 {
        self.samples.iter().sum()
    }

    fn avg(&self) -> f64 {
        if self.samples.is_empty() {
            return 0.0;
        }
        self.total() / self.samples.len() as f64
    }

    fn max(&self) -> f64 {
        self.samples.iter().copied().fold(0.0, f64::max)
    }

    /// Nearest-rank percentile, `p` in `0.0..=1.0`.
    fn pct(&self, p: f64) -> f64 {
        if self.samples.is_empty() {
            return 0.0;
        }
        let mut sorted = self.samples.clone();
        sorted.sort_by(f64::total_cmp);
        let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
        sorted[idx]
    }
}

fn millis(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn rate(items: usize, ms: f64) -> f64 {
    if ms <= 0.0 {
        return 0.0;
    }
    items as f64 * 1000.0 / ms
}

fn realtime_x(content_ms: u64, wall_ms: f64) -> f64 {
    if wall_ms <= 0.0 {
        return 0.0;
    }
    content_ms as f64 / wall_ms
}

fn pct_of(part: f64, whole: f64) -> f64 {
    if whole <= 0.0 {
        return 0.0;
    }
    part / whole * 100.0
}

// --- render hand-off -------------------------------------------------------------------

/// What `bgra_to_render_image` costs: the pixels are wrapped, not converted, so the only work is
/// moving the buffer into an `Arc` (GPUI's Windows renderer already expects BGRA).
fn wrap_image(width: u32, height: u32, rgba: Vec<u8>) -> Option<Arc<Vec<u8>>> {
    (width > 0 && height > 0 && rgba.len() >= width as usize * height as usize * 4)
        .then(|| Arc::new(rgba))
}

/// A true BGRA -> RGBA channel swap into a fresh buffer, as an upper bound for a colour conversion.
/// Each pixel is one 4-byte load and one 4-byte store so the loop vectorizes into a byte shuffle.
fn bgra_to_rgba(bgra: &[u8]) -> Vec<u8> {
    let mut rgba = vec![0u8; bgra.len()];
    for (dst, src) in rgba.as_chunks_mut::<4>().0.iter_mut().zip(bgra.as_chunks::<4>().0) {
        *dst = [src[2], src[1], src[0], 0xFF];
    }
    rgba
}

// --- process CPU / memory --------------------------------------------------------------

fn filetime_ms(ft: FILETIME) -> f64 {
    let ticks = (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime);
    ticks as f64 / 10_000.0
}

/// `(user_ms, kernel_ms)` for this process, or `None` when `GetProcessTimes` fails.
fn cpu_times() -> Option<(f64, f64)> {
    let (mut created, mut exited, mut kernel, mut user) = Default::default();
    unsafe {
        GetProcessTimes(GetCurrentProcess(), &raw mut created, &raw mut exited, &raw mut kernel, &raw mut user)
    }
    .ok()?;
    Some((filetime_ms(user), filetime_ms(kernel)))
}

/// `(working_set_mb, peak_working_set_mb)` for this process.
fn memory() -> Option<(f64, f64)> {
    let mut counters = PROCESS_MEMORY_COUNTERS {
        cb: u32::try_from(std::mem::size_of::<PROCESS_MEMORY_COUNTERS>()).unwrap_or(0),
        ..Default::default()
    };
    let ok = unsafe {
        K32GetProcessMemoryInfo(GetCurrentProcess(), &raw mut counters, counters.cb)
    };
    ok.as_bool().then(|| {
        let mb = |bytes: usize| bytes as f64 / (1024.0 * 1024.0);
        (mb(counters.WorkingSetSize), mb(counters.PeakWorkingSetSize))
    })
}

// --- GPU sampling ----------------------------------------------------------------------

#[derive(Default)]
struct GpuStats {
    samples: usize,
    sum: f64,
    max: f64,
    /// Highest utilization seen per engine type (`3D`, `VideoDecode`, ...).
    engines: BTreeMap<String, f64>,
    /// Highest utilization seen on an engine that means hardware video decode/processing.
    video_max: f64,
    /// Whether this process ever had an instance on such an engine at all.
    video_seen: bool,
    /// Same, summed over every process, as a "the GPU is alive" cross-check.
    system_sum: f64,
    system_max: f64,
}

struct GpuSampler {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<Result<GpuStats, String>>>,
}

impl GpuSampler {
    /// Starts sampling this process's GPU engine utilization every `GPU_SAMPLE_MS`.
    fn start() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let pid = std::process::id();
        let handle = thread::spawn(move || sample_gpu(pid, &flag));
        Self { stop, handle: Some(handle) }
    }

    fn stop(mut self) -> Result<GpuStats, String> {
        self.stop.store(true, Ordering::Relaxed);
        self.handle
            .take()
            .ok_or_else(|| "sampler already joined".to_string())?
            .join()
            .map_err(|_| "GPU sampler thread panicked".to_string())?
    }
}

fn sample_gpu(pid: u32, stop: &AtomicBool) -> Result<GpuStats, String> {
    let path = HSTRING::from("\\GPU Engine(*)\\Utilization Percentage");
    let mut query = 0isize;
    let mut counter = 0isize;
    let mut stats = GpuStats::default();
    // A failed query means no GPU counter set (older Windows, no WDDM adapter): report that.
    let rc = unsafe { PdhOpenQueryW(PCWSTR::null(), 0, &raw mut query) };
    if rc != 0 {
        return Err(format!("PdhOpenQueryW failed 0x{rc:08X}"));
    }
    let rc = unsafe { PdhAddEnglishCounterW(query, &path, 0, &raw mut counter) };
    if rc != 0 {
        unsafe { PdhCloseQuery(query) };
        return Err(format!("GPU Engine counter unavailable 0x{rc:08X}"));
    }
    // Rate counters need a first collection before their values mean anything.
    unsafe { PdhCollectQueryData(query) };
    let tag = format!("pid_{pid}_");
    while !stop.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(GPU_SAMPLE_MS));
        if unsafe { PdhCollectQueryData(query) } != 0 {
            continue;
        }
        let values = match pdh_values(counter) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let mut total = 0.0;
        let mut system = 0.0;
        for (name, value) in values {
            system += value;
            if !name.starts_with(&tag) {
                continue;
            }
            total += value;
            let engine = engine_of(&name);
            let slot = stats.engines.entry(engine.clone()).or_insert(0.0);
            *slot = slot.max(value);
            let lower = engine.to_ascii_lowercase();
            if VIDEO_ENGINES.iter().any(|e| lower.contains(e)) {
                stats.video_seen = true;
                stats.video_max = stats.video_max.max(value);
            }
        }
        stats.samples += 1;
        stats.sum += total;
        stats.max = stats.max.max(total);
        stats.system_sum += system;
        stats.system_max = stats.system_max.max(system);
    }
    unsafe { PdhCloseQuery(query) };
    Ok(stats)
}

/// `(instance name, utilization %)` for every instance of `counter`.
fn pdh_values(counter: isize) -> Result<Vec<(String, f64)>, String> {
    unsafe {
        let (mut size, mut count) = (0u32, 0u32);
        let rc = PdhGetFormattedCounterArrayW(counter, PDH_FMT_DOUBLE, &raw mut size, &raw mut count, None);
        if rc != PDH_MORE_DATA && rc != 0 {
            return Err(format!("counter array size failed 0x{rc:08X}"));
        }
        if size == 0 {
            return Ok(Vec::new());
        }
        let item = std::mem::size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>();
        let slots = size as usize / item + 1;
        let mut buf: Vec<PDH_FMT_COUNTERVALUE_ITEM_W> =
            std::iter::repeat_with(PDH_FMT_COUNTERVALUE_ITEM_W::default).take(slots).collect();
        let mut size = u32::try_from(slots * item).unwrap_or(u32::MAX);
        let mut count = 0u32;
        let rc = PdhGetFormattedCounterArrayW(
            counter,
            PDH_FMT_DOUBLE,
            &raw mut size,
            &raw mut count,
            Some(buf.as_mut_ptr()),
        );
        if rc != 0 {
            return Err(format!("counter array read failed 0x{rc:08X}"));
        }
        let mut values = Vec::with_capacity(count as usize);
        for entry in buf.iter().take(count as usize) {
            let value = entry.FmtValue;
            if value.CStatus != PDH_CSTATUS_VALID_DATA && value.CStatus != PDH_CSTATUS_NEW_DATA {
                continue;
            }
            let name = entry.szName.to_string().unwrap_or_default();
            values.push((name, value.Anonymous.doubleValue));
        }
        Ok(values)
    }
}

/// Engine type from a `pid_1234_luid_0x..._phys_0_eng_0_engtype_3D` instance name.
fn engine_of(instance: &str) -> String {
    instance
        .rsplit_once("engtype_")
        .map_or_else(|| "unknown".to_string(), |(_, engine)| engine.to_string())
}
