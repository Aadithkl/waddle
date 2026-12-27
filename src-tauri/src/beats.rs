//! Beat This! (Rust port, pure-Rust `rten` ONNX runtime): beat and downbeat tracking.
//!
//! The models are fetched once into `<app data>/beat-models` (checksum verified):
//! `mel_spectrogram.onnx` (~270 KB) plus the beat model — `small` (~10 MB) or `standard`
//! (~83 MB). Pick with `WADDLE_BEAT_MODEL=small|standard` (default: the constant below,
//! decided by the benchmark in `beat_model_benchmark`). When the models aren't available
//! (or inference fails) `detect` returns `None` and analysis falls back to the native
//! onset-grid path.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use parking_lot::Mutex;
use sha2::{Digest, Sha256};

const MEL_FILE: &str = "mel_spectrogram.onnx";
const MEL_URL: &str = "https://raw.githubusercontent.com/danigb/beat-this-rs/main/models/mel_spectrogram.onnx";
const MEL_SHA: &str = "fdd59e65c515331308e4c8841edf99972deca646bdf6197744c2a5b7755e3de9";
const SMALL_FILE: &str = "beat_this_small.onnx";
const SMALL_URL: &str = "https://raw.githubusercontent.com/danigb/beat-this-rs/main/models/beat_this_small.onnx";
const SMALL_SHA: &str = "a5f8d39d989f31859454ba27afe61c5317ca95e4d9373e6853e5361b8937172f";
const FULL_FILE: &str = "beat_this.onnx";
const FULL_URL: &str = "https://github.com/danigb/beat-this-rs/releases/download/model-large/beat_this.onnx";
const FULL_SHA: &str = "5f810debe53459b559127fb55bbad40035bb47cc567b20e501670f968c770f02";

/// The default beat model chosen after benchmarking (see the plan): small is ~8× smaller
/// and much cheaper per track; switch to Standard if its accuracy is not good enough.
pub const DEFAULT_MODEL: ModelChoice = ModelChoice::Small;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelChoice {
    Small,
    Standard,
}

impl ModelChoice {
    /// `WADDLE_BEAT_MODEL=small|standard` overrides the default (for the benchmark).
    pub fn current() -> Self {
        match std::env::var("WADDLE_BEAT_MODEL").unwrap_or_default().trim().to_ascii_lowercase().as_str() {
            "standard" | "full" | "large" => ModelChoice::Standard,
            "small" => ModelChoice::Small,
            _ => DEFAULT_MODEL,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            ModelChoice::Small => "small",
            ModelChoice::Standard => "standard",
        }
    }
    pub fn file(self) -> &'static str {
        match self {
            ModelChoice::Small => SMALL_FILE,
            ModelChoice::Standard => FULL_FILE,
        }
    }
    pub fn url(self) -> &'static str {
        match self {
            ModelChoice::Small => SMALL_URL,
            ModelChoice::Standard => FULL_URL,
        }
    }
    pub fn sha(self) -> &'static str {
        match self {
            ModelChoice::Small => SMALL_SHA,
            ModelChoice::Standard => FULL_SHA,
        }
    }
}

struct Cfg {
    dir: Option<PathBuf>,
    warned: bool,
}

static CFG: OnceLock<Mutex<Cfg>> = OnceLock::new();
/// One Beat This! inference at a time: the rten model already uses the CPU across threads,
/// so running several analysis workers through it in parallel just oversubscribes and makes
/// every track slower (decode/key/native stages still run in parallel).
static INFER_LOCK: Mutex<()> = Mutex::new(());

fn cfg() -> &'static Mutex<Cfg> {
    CFG.get_or_init(|| Mutex::new(Cfg { dir: None, warned: false }))
}

/// Point the tracker at its model folder (`<app data>/beat-models`). Without this,
/// `detect` does nothing (tests and library workers without a data dir stay native).
pub fn init(dir: PathBuf) {
    let mut c = cfg().lock();
    c.dir = Some(dir);
}

pub fn model_dir() -> Option<PathBuf> {
    cfg().lock().dir.clone()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sha256_file(path: &Path) -> Option<String> {
    let mut f = std::fs::File::open(path).ok()?;
    let mut sum = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        sum.update(&buf[..n]);
    }
    Some(hex(&sum.finalize()))
}

fn fetch(url: &str, dest: &Path) -> Result<(), String> {
    let agent = ureq::AgentBuilder::new().timeout_connect(Duration::from_secs(15)).timeout_read(Duration::from_secs(180)).build();
    let resp = agent.get(url).call().map_err(|e| format!("download {url}: {e}"))?;
    let tmp = dest.with_extension("part");
    let mut r = resp.into_reader();
    let mut f = std::fs::File::create(&tmp).map_err(|e| format!("create {}: {e}", tmp.display()))?;
    std::io::copy(&mut r, &mut f).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    drop(f);
    std::fs::rename(&tmp, dest).map_err(|e| format!("rename {}: {e}", dest.display()))?;
    Ok(())
}

/// Paths whose checksum was already verified this process (avoids re-hashing 10–83 MB on
/// every analysed track).
fn verified_models() -> &'static Mutex<std::collections::HashSet<PathBuf>> {
    static VERIFIED: OnceLock<Mutex<std::collections::HashSet<PathBuf>>> = OnceLock::new();
    VERIFIED.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}

fn ensure_one(path: &Path, url: &str, sha: &str) -> Result<(), String> {
    if verified_models().lock().contains(path) && path.exists() {
        return Ok(());
    }
    if path.exists() && sha256_file(path).as_deref() == Some(sha) {
        verified_models().lock().insert(path.to_path_buf());
        return Ok(());
    }
    if path.exists() {
        let _ = std::fs::remove_file(path);
    }
    fetch(url, path)?;
    match sha256_file(path) {
        Some(got) if got == sha => {
            verified_models().lock().insert(path.to_path_buf());
            Ok(())
        }
        Some(got) => {
            let _ = std::fs::remove_file(path);
            Err(format!("{} checksum mismatch (got {got})", path.display()))
        }
        None => Err(format!("couldn't read {}", path.display())),
    }
}

/// Make sure both model files exist (downloading if needed). Returns their paths.
pub fn ensure_models(dir: &Path) -> Result<(PathBuf, PathBuf), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let mel = dir.join(MEL_FILE);
    ensure_one(&mel, MEL_URL, MEL_SHA)?;
    let choice = ModelChoice::current();
    let beat = dir.join(choice.file());
    ensure_one(&beat, choice.url(), choice.sha())?;
    Ok((mel, beat))
}

/// Download the models in the background at startup so the first analysis doesn't wait.
pub fn warm_up() {
    let Some(dir) = model_dir() else { return };
    std::thread::spawn(move || {
        if let Err(e) = ensure_models(&dir) {
            warn_once(format!("Beat This! models unavailable ({e}) — using the built-in tempo grid"));
        }
    });
}

fn warn_once(msg: String) {
    let mut c = cfg().lock();
    if !c.warned {
        c.warned = true;
        drop(c);
        crate::stems::log("system", msg);
    }
}

/// What `detect` produced: grid + tracker beat times (seconds from file start).
pub struct BeatGrid {
    pub bpm: f64,
    pub first_beat: f64,
    pub beats: Vec<f32>,
    pub downbeats: Vec<f32>,
}

fn median(v: &[f32]) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    let mut s: Vec<f32> = v.to_vec();
    s.sort_by(|a, b| a.total_cmp(b));
    let n = s.len();
    if n % 2 == 0 { (s[n / 2 - 1] as f64 + s[n / 2] as f64) / 2.0 } else { s[n / 2] as f64 }
}

/// Run Beat This! on decoded stereo PCM. None when models aren't configured, can't be
/// fetched, or inference fails — the caller then uses the native analysis.
pub fn detect(stereo: &[f32], sr: u32) -> Option<BeatGrid> {
    let dir = model_dir()?;
    let (mel, beat_path) = match ensure_models(&dir) {
        Ok(p) => p,
        Err(e) => {
            warn_once(format!("Beat This! models unavailable ({e}) — using the built-in tempo grid"));
            return None;
        }
    };
    let mono: Vec<f32> = stereo.chunks_exact(2).map(|c| (c[0] + c[1]) * 0.5).collect();
    if mono.len() < sr as usize {
        return None;
    }
    let mut bt = match beat_this::BeatThis::new(&beat_this::RtenRuntime, &mel, &beat_path) {
        Ok(bt) => bt,
        Err(e) => {
            warn_once(format!("Beat This! model failed to load ({e}) — using the built-in tempo grid"));
            return None;
        }
    };
    let res = {
        let _one = INFER_LOCK.lock();
        bt.analyze_audio(&mono, sr)
    };
    let res = match res {
        Ok(a) => a,
        Err(e) => {
            warn_once(format!("Beat This! inference failed ({e}) — using the built-in tempo grid"));
            return None;
        }
    };
    let beats: Vec<f32> = res.beats.into_iter().filter(|b| b.is_finite() && *b >= 0.0).collect();
    if beats.len() < 4 {
        return None;
    }
    let iv: Vec<f32> = beats.windows(2).map(|w| w[1] - w[0]).filter(|d| (0.1..3.0).contains(d)).collect();
    let med = median(&iv);
    if med <= 0.0 {
        return None;
    }
    let bpm = crate::analysis::fold_bpm(60.0 / med);
    let bar = 4.0 * 60.0 / bpm;
    let mut first = res.downbeats.first().copied().unwrap_or(beats[0]) as f64;
    while first >= bar {
        first -= bar;
    }
    while first < 0.0 {
        first += bar;
    }
    let downbeats: Vec<f32> = res.downbeats.into_iter().filter(|b| b.is_finite() && *b >= 0.0).collect();
    Some(BeatGrid { bpm, first_beat: first, beats, downbeats })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Benchmark both models on real audio (set `WADDLE_BEAT_BENCH_DIR` to a folder of
    /// audio files, or `WADDLE_BEAT_BENCH_LIST` / `WADDLE_BEAT_BENCH_LIST_FILE`):
    /// `cargo test beat_model_benchmark -- --ignored --nocapture`
    /// Files are processed in parallel (one model load per worker); reports wall time,
    /// per-track inference time, failure count and tempo agreement with the native analyser.
    #[test]
    #[ignore]
    fn beat_model_benchmark() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Instant;
        let mut files: Vec<PathBuf> = Vec::new();
        if let Ok(list) = std::env::var("WADDLE_BEAT_BENCH_LIST") {
            files.extend(list.lines().map(str::trim).filter(|l| !l.is_empty()).map(PathBuf::from));
        }
        if let Ok(list_file) = std::env::var("WADDLE_BEAT_BENCH_LIST_FILE") {
            if let Ok(txt) = std::fs::read_to_string(list_file) {
                files.extend(txt.lines().map(str::trim).filter(|l| !l.is_empty()).map(PathBuf::from));
            }
        }
        if let Ok(dir) = std::env::var("WADDLE_BEAT_BENCH_DIR") {
            for e in walkdir::WalkDir::new(&dir).into_iter().filter_map(|e| e.ok()) {
                let p = e.path().to_path_buf();
                if p.is_file() && matches!(p.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref(), Some("mp3" | "flac" | "wav" | "m4a" | "ogg")) {
                    files.push(p);
                }
            }
        }
        let limit: usize = std::env::var("WADDLE_BEAT_BENCH_LIMIT").ok().and_then(|v| v.parse().ok()).unwrap_or(100);
        files.truncate(limit);
        if files.is_empty() {
            eprintln!("no audio files: set WADDLE_BEAT_BENCH_DIR or WADDLE_BEAT_BENCH_LIST(_FILE)");
            return;
        }
        let workers: usize = std::env::var("WADDLE_BEAT_BENCH_WORKERS").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
        let workers = if workers > 0 { workers } else { std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2).clamp(1, 6) };
        let dir = std::env::var("WADDLE_BEAT_MODEL_DIR").map(PathBuf::from).unwrap_or_else(|_| std::env::temp_dir().join("waddle-beat-models"));
        let _ = std::fs::create_dir_all(&dir);
        let mel = dir.join(MEL_FILE);
        ensure_one(&mel, MEL_URL, MEL_SHA).expect("mel model");
        eprintln!("benchmark: {} files, {} workers", files.len(), workers);
        for choice in [ModelChoice::Small, ModelChoice::Standard] {
            let beat_path = dir.join(choice.file());
            ensure_one(&beat_path, choice.url(), choice.sha()).expect("beat model");
            #[derive(Clone)]
            struct Row {
                idx: usize,
                name: String,
                dur: f64,
                bpm: f64,
                native: f64,
                beats: usize,
                downbeats: usize,
                secs: f64,
                err: Option<String>,
            }
            let rows = Mutex::new(Vec::<Row>::new());
            let next = AtomicUsize::new(0);
            let wall = Instant::now();
            std::thread::scope(|s| {
                for _ in 0..workers {
                    s.spawn(|| {
                        let mut bt = match beat_this::BeatThis::new(&beat_this::RtenRuntime, &mel, &beat_path) {
                            Ok(bt) => bt,
                            Err(e) => {
                                rows.lock().push(Row { idx: 0, name: "model load".into(), dur: 0.0, bpm: 0.0, native: 0.0, beats: 0, downbeats: 0, secs: 0.0, err: Some(e.to_string()) });
                                return;
                            }
                        };
                        loop {
                            let i = next.fetch_add(1, Ordering::SeqCst);
                            if i >= files.len() {
                                break;
                            }
                            let path = &files[i];
                            let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("?").to_string();
                            let d = match crate::decode::load(&path.to_string_lossy()) {
                                Ok(d) => d,
                                Err(e) => {
                                    rows.lock().push(Row { idx: i, name, dur: 0.0, bpm: 0.0, native: 0.0, beats: 0, downbeats: 0, secs: 0.0, err: Some(format!("decode: {e}")) });
                                    continue;
                                }
                            };
                            let dur = d.samples.len() as f64 / 2.0 / d.sample_rate as f64;
                            let mono: Vec<f32> = d.samples.chunks_exact(2).map(|c| (c[0] + c[1]) * 0.5).collect();
                            let t0 = Instant::now();
                            match bt.analyze_audio(&mono, d.sample_rate) {
                                Ok(res) => {
                                    let dt = t0.elapsed().as_secs_f64();
                                    let iv: Vec<f32> = res.beats.windows(2).map(|w| w[1] - w[0]).filter(|d| (0.1..3.0).contains(d)).collect();
                                    let med = median(&iv);
                                    let bpm = if med > 0.0 { crate::analysis::fold_bpm(60.0 / med) } else { 0.0 };
                                    // native tempo comparison only makes sense for full songs (not short loops/clips)
                                    let native = if dur >= 60.0 {
                                        let (a, _wf) = crate::analysis::analyze(&d.samples, d.sample_rate);
                                        a.bpm
                                    } else {
                                        0.0
                                    };
                                    rows.lock().push(Row { idx: i, name, dur, bpm, native, beats: res.beats.len(), downbeats: res.downbeats.len(), secs: dt, err: None });
                                }
                                Err(e) => rows.lock().push(Row { idx: i, name, dur, bpm: 0.0, native: 0.0, beats: 0, downbeats: 0, secs: 0.0, err: Some(format!("infer: {e}")) }),
                            }
                        }
                    });
                }
            });
            let wall_secs = wall.elapsed().as_secs_f64();
            let mut rows = rows.into_inner();
            rows.sort_by_key(|r| r.idx);
            let mut times: Vec<f64> = Vec::new();
            let (mut ok, mut failed, mut songs, mut agree) = (0usize, 0usize, 0usize, 0usize);
            let mut song_times = Vec::new();
            let mut short_times = Vec::new();
            for r in &rows {
                if let Some(e) = &r.err {
                    failed += 1;
                    eprintln!("  [{}] {}: FAILED {e}", choice.name(), r.name);
                    continue;
                }
                ok += 1;
                times.push(r.secs);
                let close = if r.native > 0.0 && r.bpm > 0.0 {
                    let ratio = r.bpm / r.native;
                    (ratio - 1.0).abs() < 0.02 || (ratio - 0.5).abs() < 0.02 || (ratio - 2.0).abs() < 0.02
                } else {
                    false
                };
                if r.dur >= 60.0 {
                    songs += 1;
                    song_times.push(r.secs);
                    if close { agree += 1; }
                    eprintln!("  [{}] {} ({:.0}s): bpm {:.1} (native {:.1}, {}), beats {}, downbeats {}, {:.2}s", choice.name(), r.name, r.dur, r.bpm, r.native, if close { "ok" } else { "DIFF" }, r.beats, r.downbeats, r.secs);
                } else {
                    short_times.push(r.secs);
                    eprintln!("  [{}] {} ({:.0}s short): bpm {:.1}, beats {}, {:.2}s", choice.name(), r.name, r.dur, r.bpm, r.beats, r.secs);
                }
            }
            times.sort_by(|a, b| a.total_cmp(b));
            let mean = if times.is_empty() { 0.0 } else { times.iter().sum::<f64>() / times.len() as f64 };
            let med = if times.is_empty() { 0.0 } else { times[times.len() / 2] };
            let max = times.last().copied().unwrap_or(0.0);
            let sum: f64 = times.iter().sum();
            eprintln!(
                "== {} ({}): wall {:.1}s ({} workers), ok {} failed {} | inference mean {:.2}s median {:.2}s max {:.2}s (sum {:.0}s) | songs≥60s: {} tempo agreement {}/{} (mean {:.2}s) | short: {} (mean {:.2}s)",
                choice.name(), choice.file(), wall_secs, workers, ok, failed, mean, med, max, sum, songs, agree, songs,
                if song_times.is_empty() { 0.0 } else { song_times.iter().sum::<f64>() / song_times.len() as f64 },
                short_times.len(),
                if short_times.is_empty() { 0.0 } else { short_times.iter().sum::<f64>() / short_times.len() as f64 },
            );
        }
    }
}
