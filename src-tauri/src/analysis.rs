//! Track analysis: tempo + beat grid, downbeats, key (Camelot), per-bar energy,
//! phrase sections (intro / drop / breakdown / outro), mix points and a 3-band waveform.
//!
//! Bar 0 always starts on the first detected downbeat (`first_beat` seconds into the file).

use rustfft::{num_complex::Complex, FftPlanner};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Section {
    pub kind: String,
    pub start_bar: usize,
    pub end_bar: usize,
}

/// How steady this track's tempo grid is. `Unknown` = not measured yet (old analyses,
/// short clips, stems without a beat source): never vetoes anything.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum BpmStability {
    #[default]
    Unknown,
    Quantized,
    Drifting,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Analysis {
    pub bpm: f64,
    /// Seconds from file start to the first downbeat (bar 0, beat 0).
    pub first_beat: f64,
    pub duration: f64,
    pub key: String,
    pub camelot: String,
    pub bars: usize,
    /// Overall loudness per bar, 0..1 (relative to the loudest bar).
    pub bar_energy: Vec<f32>,
    /// Bass (<150 Hz) presence per bar, 0..1.
    pub bar_bass: Vec<f32>,
    pub sections: Vec<Section>,
    /// Suggested bar to start this track from when mixing it in.
    pub mix_in_bar: usize,
    /// Suggested bar at which to begin mixing out of this track.
    pub mix_out_bar: usize,
    /// Heuristic 1..10 energy score (loudness, brightness, rhythmic density).
    pub energy: f32,
    pub brightness: f32,
    pub loudness_db: f32,
    /// The grid as analyzed (bpm, first_beat), kept once it has been edited by hand.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grid_orig: Option<[f64; 2]>,
    /// Song structure from the audio: per 8-bar phrase (bar 0, 8, 16, …), which phrase it
    /// repeats — phrases with the same number sound the same (harmony + timbre + energy);
    /// numbered in order of first appearance. Empty = not worked out yet.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub phrase_group: Vec<u8>,
    /// Mid-band (200 Hz – 3 kHz) energy per bar, 0..1, normalized like `bar_bass`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bar_mid: Vec<f32>,
    /// High-band (> 3 kHz) energy per bar, 0..1.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bar_high: Vec<f32>,
    /// Integrated loudness (ITU-R BS.1770 / EBU R128) in LUFS. 0.0 = not measured (old rows).
    #[serde(default)]
    pub lufs: f32,
    /// Sample peak level in dBFS (0.0 on old rows). Used to clamp loudness matching.
    #[serde(default)]
    pub peak_db: f32,
    /// Tempo grid reliability: quantized tracks can be beat-matched, drifting ones should not.
    #[serde(default)]
    pub bpm_stability: BpmStability,
    /// 0..1: how tightly the beats sit on a constant grid (1 = perfectly steady).
    #[serde(default)]
    pub grid_fit: f32,
    /// Phrase phase (bars 0..7): drop-anchored phrase boundaries are `phrase_anchor + 8k`.
    #[serde(default)]
    pub phrase_anchor: u8,
    /// Beat times in seconds from file start (Beat This!, when the model ran).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub beats: Vec<f32>,
    /// Downbeat times in seconds from file start (Beat This!, when the model ran).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub downbeats: Vec<f32>,
}

/// Move an analysis onto a new beat grid: per-bar data is re-binned by time, phrases and the
/// mix-out point are found again on the new bars.
pub fn regrid(a: &mut Analysis, bpm: f64, first_beat: f64) {
    if a.grid_orig.is_none() {
        a.grid_orig = Some([a.bpm, a.first_beat]);
    }
    a.phrase_group.clear(); // phrases move with the grid: worked out again in the background
    let (ob, of) = (240.0 / a.bpm.max(1.0), a.first_beat);
    let nb = 240.0 / bpm.max(1.0);
    let bars = (((a.duration - first_beat) / nb).floor().max(0.0)) as usize;
    let pick = |v: &Vec<f32>| -> Vec<f32> {
        (0..bars)
            .map(|k| {
                let t = first_beat + (k as f64 + 0.5) * nb;
                let i = ((t - of) / ob).floor();
                if i < 0.0 || v.is_empty() { 0.0 } else { v[(i as usize).min(v.len() - 1)] }
            })
            .collect()
    };
    a.bar_energy = pick(&a.bar_energy);
    a.bar_bass = pick(&a.bar_bass);
    if !a.bar_mid.is_empty() {
        a.bar_mid = pick(&a.bar_mid);
    }
    if !a.bar_high.is_empty() {
        a.bar_high = pick(&a.bar_high);
    }
    a.bpm = bpm;
    a.first_beat = first_beat;
    a.bars = bars;
    // the beat grid was edited by hand: Beat This! data no longer matches it
    a.beats.clear();
    a.downbeats.clear();
    a.bpm_stability = BpmStability::Unknown;
    a.grid_fit = 0.0;
    a.sections = detect_sections(&a.bar_energy, &a.bar_bass);
    a.mix_in_bar = 0;
    a.mix_out_bar = pick_mix_out(&a.sections, bars);
    a.phrase_anchor = phrase_anchor_of(&a.bar_energy, &a.bar_bass);
}

pub struct Waveform {
    pub fps: u32,
    pub low: Vec<u8>,
    pub mid: Vec<u8>,
    pub high: Vec<u8>,
}

impl Waveform {
    /// Serialized form: [fps u32 LE][n u32 LE][low n][mid n][high n]
    pub fn to_bytes(&self) -> Vec<u8> {
        let n = self.low.len();
        let mut v = Vec::with_capacity(8 + n * 3);
        v.extend_from_slice(&self.fps.to_le_bytes());
        v.extend_from_slice(&(n as u32).to_le_bytes());
        v.extend_from_slice(&self.low);
        v.extend_from_slice(&self.mid);
        v.extend_from_slice(&self.high);
        v
    }
}

use std::sync::atomic::{AtomicU64, Ordering};

static MIN_BPM_BITS: AtomicU64 = AtomicU64::new(0x4053800000000000); // 78.0
static MAX_BPM_BITS: AtomicU64 = AtomicU64::new(0x4067200000000000); // 185.0

/// Tempo search range for detection (Preferences > Library).
pub fn set_bpm_range(min: f64, max: f64) {
    let min = min.clamp(40.0, 200.0);
    let max = max.clamp(min * 1.6, 300.0); // must span at least ~an octave
    MIN_BPM_BITS.store(min.to_bits(), Ordering::Relaxed);
    MAX_BPM_BITS.store(max.to_bits(), Ordering::Relaxed);
}

fn bpm_range() -> (f64, f64) {
    (f64::from_bits(MIN_BPM_BITS.load(Ordering::Relaxed)), f64::from_bits(MAX_BPM_BITS.load(Ordering::Relaxed)))
}

pub fn analyze(stereo: &[f32], sr: u32) -> (Analysis, Waveform) {
    let mono: Vec<f32> = stereo.chunks_exact(2).map(|f| (f[0] + f[1]) * 0.5).collect();

    // ---- downsample to ~11 kHz for onset + key analysis
    let d = ((sr as f64 / 11025.0).round() as usize).max(1);
    let asr = sr as f64 / d as f64;
    let ds: Vec<f32> = mono.chunks(d).map(|c| c.iter().sum::<f32>() / c.len() as f32).collect();

    let (env, low_env, fps, t0) = onset_envelopes(&ds, asr);
    let (bpm, phase_frames) = estimate_tempo(&env, fps);
    let period = fps * 60.0 / bpm;

    // ---- downbeat: which of the 4 beat phases carries the most low-end onset energy
    let mut best_p = 0;
    let mut best_s = f32::MIN;
    for p in 0..4 {
        let mut s = 0.0;
        let mut t = phase_frames + p as f64 * period;
        while t < low_env.len() as f64 - 1.0 {
            s += interp(&low_env, t);
            t += 4.0 * period;
        }
        if s > best_s {
            best_s = s;
            best_p = p;
        }
    }
    let beat_sec = 60.0 / bpm;
    let mut first_beat = t0 + (phase_frames + best_p as f64 * period) / fps;
    while first_beat >= 4.0 * beat_sec {
        first_beat -= 4.0 * beat_sec;
    }
    while first_beat < 0.0 {
        first_beat += 4.0 * beat_sec;
    }

    let (key, camelot) = detect_key(&ds, asr);
    drop((mono, ds));
    analyze_with_grid(stereo, sr, bpm, first_beat, key, camelot)
}

/// Everything after tempo + key: per-bar energy, sections, waveform and the energy score, for
/// a known beat grid (also used for stems, whose grid comes from their source track).
pub fn analyze_with_grid(stereo: &[f32], sr: u32, bpm: f64, first_beat: f64, key: String, camelot: String) -> (Analysis, Waveform) {
    let mono: Vec<f32> = stereo.chunks_exact(2).map(|f| (f[0] + f[1]) * 0.5).collect();
    let duration = mono.len() as f64 / sr as f64;
    let d = ((sr as f64 / 11025.0).round() as usize).max(1);
    let asr = sr as f64 / d as f64;
    let ds: Vec<f32> = mono.chunks(d).map(|c| c.iter().sum::<f32>() / c.len() as f32).collect();
    let (env, _, fps, t0) = onset_envelopes(&ds, asr);
    let beat_sec = 60.0 / bpm;

    // ---- per-bar energy + bass (<150 Hz) + mid (200 Hz – 3 kHz) + high (> 3 kHz)
    let bar_sec = 4.0 * beat_sec;
    let bars = (((duration - first_beat) / bar_sec).floor().max(0.0)) as usize;
    let lp150 = one_pole_coef(150.0, sr as f64);
    let lp200 = one_pole_coef(200.0, sr as f64);
    let lp3k = one_pole_coef(3000.0, sr as f64);
    let (mut l150, mut l200, mut l3k) = (0.0f32, 0.0f32, 0.0f32);
    let mut bass_sig = Vec::with_capacity(mono.len());
    let mut mid_sig = Vec::with_capacity(mono.len());
    let mut high_sig = Vec::with_capacity(mono.len());
    for &x in &mono {
        l150 += lp150 * (x - l150);
        l200 += lp200 * (x - l200);
        l3k += lp3k * (x - l3k);
        bass_sig.push(l150);
        mid_sig.push(l3k - l200);
        high_sig.push(x - l3k);
    }
    let mut bar_energy = Vec::with_capacity(bars);
    let mut bar_bass = Vec::with_capacity(bars);
    let mut bar_mid = Vec::with_capacity(bars);
    let mut bar_high = Vec::with_capacity(bars);
    for b in 0..bars {
        let s = ((first_beat + b as f64 * bar_sec) * sr as f64) as usize;
        let e = (((first_beat + (b + 1) as f64 * bar_sec) * sr as f64) as usize).min(mono.len());
        let (s, e) = (s.min(e), e);
        bar_energy.push(rms(&mono[s..e]));
        bar_bass.push(rms(&bass_sig[s..e]));
        bar_mid.push(rms(&mid_sig[s..e]));
        bar_high.push(rms(&high_sig[s..e]));
    }
    normalize(&mut bar_energy);
    normalize(&mut bar_bass);
    normalize(&mut bar_mid);
    normalize(&mut bar_high);

    // ---- loudness (EBU R128) + sample peak for gain matching
    let peak = mono.iter().fold(0f32, |m, x| m.max(x.abs()));
    let peak_db = 20.0 * peak.max(1e-6).log10();
    let lufs = ebur128::EbuR128::new(2, sr, ebur128::Mode::I)
        .ok()
        .and_then(|mut e| {
            e.add_frames_f32(stereo).ok()?;
            e.loudness_global().ok()
        })
        .map(|v| v as f32)
        .filter(|v| v.is_finite() && *v > -60.0)
        .unwrap_or(0.0);

    let (grid_fit, bpm_stability) = native_grid_fit(&env, fps, first_beat, t0, beat_sec, &bar_bass, &bar_energy);

    let sections = detect_sections(&bar_energy, &bar_bass);
    let mix_in_bar = 0;
    let mix_out_bar = pick_mix_out(&sections, bars);
    let phrase_anchor = phrase_anchor_of(&bar_energy, &bar_bass);

    // ---- waveform + brightness
    let wf = waveform(&mono, sr);
    let (sum_lo, sum_hi) = wf.low.iter().zip(&wf.high).fold((0f64, 0f64), |(a, b), (l, h)| (a + *l as f64, b + *h as f64));
    let brightness = (sum_hi / (sum_lo + sum_hi + 1.0)) as f32;

    let total_rms = rms(&mono);
    let loudness_db = 20.0 * total_rms.max(1e-6).log10();
    let density = env.iter().sum::<f32>() / env.len().max(1) as f32;
    let loud_n = ((loudness_db + 24.0) / 18.0).clamp(0.0, 1.0);
    let bright_n = ((brightness - 0.15) / 0.35).clamp(0.0, 1.0);
    let dens_n = (density / 0.12).clamp(0.0, 1.0);
    let energy = (1.0 + 9.0 * (0.45 * loud_n + 0.25 * bright_n + 0.30 * dens_n)).clamp(1.0, 10.0);

    (
        Analysis {
            bpm,
            first_beat,
            duration,
            key,
            camelot,
            bars,
            bar_energy,
            bar_bass,
            sections,
            mix_in_bar,
            mix_out_bar,
            energy: (energy * 10.0).round() / 10.0,
            brightness,
            loudness_db,
            grid_orig: None,
            phrase_group: Vec::new(),
            bar_mid,
            bar_high,
            lufs,
            peak_db,
            bpm_stability,
            grid_fit,
            phrase_anchor,
            beats: Vec::new(),
            downbeats: Vec::new(),
        },
        wf,
    )
    .with_structure(stereo, sr)
}

/// Tempo half/double fold into the analysis BPM range.
pub fn fold_bpm(mut bpm: f64) -> f64 {
    let (min, max) = bpm_range();
    if !(bpm.is_finite() && bpm > 0.0) {
        return bpm;
    }
    while bpm < min {
        bpm *= 2.0;
    }
    while bpm > max && bpm * 0.5 >= min {
        bpm *= 0.5;
    }
    bpm
}

/// Analysis using beat + downbeat timestamps from an external tracker (Beat This!):
/// key is detected here, the grid comes from the tracker's tempo and first downbeat, and
/// grid reliability comes from how tightly the beats sit on a constant grid.
pub fn analyze_with_beats(stereo: &[f32], sr: u32, bpm: f64, first_beat: f64, beats: &[f32], downbeats: &[f32]) -> (Analysis, Waveform) {
    let mono: Vec<f32> = stereo.chunks_exact(2).map(|f| (f[0] + f[1]) * 0.5).collect();
    let d = ((sr as f64 / 11025.0).round() as usize).max(1);
    let asr = sr as f64 / d as f64;
    let ds: Vec<f32> = mono.chunks(d).map(|c| c.iter().sum::<f32>() / c.len() as f32).collect();
    let (key, camelot) = detect_key(&ds, asr);
    let (mut a, wf) = analyze_with_grid(stereo, sr, bpm, first_beat, key, camelot);
    a.beats = beats.to_vec();
    a.downbeats = downbeats.to_vec();
    let (stability, fit) = beat_grid_stats(beats);
    a.bpm_stability = stability;
    a.grid_fit = fit;
    a.phrase_anchor = phrase_anchor_of(&a.bar_energy, &a.bar_bass);
    (a, wf)
}

/// How steady a list of beat times is: constant-tempo line fit residual (in beats) and
/// early-vs-late tempo drift. Returns (stability, 0..1 grid fit).
pub fn beat_grid_stats(beats: &[f32]) -> (BpmStability, f32) {
    let t: Vec<f64> = beats.iter().map(|&b| b as f64).filter(|b| b.is_finite()).collect();
    if t.len() < 12 {
        return (BpmStability::Unknown, 0.0);
    }
    let iv: Vec<f64> = t.windows(2).map(|w| w[1] - w[0]).filter(|d| (0.1..3.0).contains(d)).collect();
    if iv.len() < 8 {
        return (BpmStability::Unknown, 0.0);
    }
    let med = median(&iv);
    if med <= 0.0 {
        return (BpmStability::Unknown, 0.0);
    }
    // least-squares line through the beat times: residual RMS in beat units
    let n = t.len() as f64;
    let (mk, mt) = ((n - 1.0) / 2.0, t.iter().sum::<f64>() / n);
    let (mut skk, mut skt) = (0.0, 0.0);
    for (k, &tk) in t.iter().enumerate() {
        skk += (k as f64 - mk).powi(2);
        skt += (k as f64 - mk) * (tk - mt);
    }
    let slope = if skk > 0.0 { skt / skk } else { med };
    if slope <= 0.0 {
        return (BpmStability::Unknown, 0.0);
    }
    let rms_s = (t.iter().enumerate().map(|(k, &tk)| (tk - (mt + slope * (k as f64 - mk))).powi(2)).sum::<f64>() / n).sqrt();
    let rms_beats = rms_s / slope;
    // tempo drift: median interval in the first third vs the last third
    let third = (iv.len() / 3).max(1);
    let early = median(&iv[..third]);
    let late = median(&iv[iv.len() - third..]);
    let drift = (late - early).abs() / med;
    let fit = (1.0 - rms_beats / 0.12).clamp(0.0, 1.0) as f32;
    let stability = if rms_beats > 0.07 || drift > 0.015 { BpmStability::Drifting } else { BpmStability::Quantized };
    (stability, fit)
}

fn median(v: &[f64]) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    let mut s = v.to_vec();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let n = s.len();
    if n % 2 == 0 {
        (s[n / 2 - 1] + s[n / 2]) / 2.0
    } else {
        s[n / 2]
    }
}

/// Constant-grid fit from the onset envelope, measured only on beat-bearing bars (top half
/// of `bar_bass`) so beatless breakdowns and intros don't count as drift.
fn native_grid_fit(env: &[f32], fps: f64, first_beat: f64, t0: f64, beat_sec: f64, bar_bass: &[f32], bar_energy: &[f32]) -> (f32, BpmStability) {
    let bars = bar_bass.len().min(bar_energy.len());
    if bars < 8 || env.len() < 8 {
        return (0.0, BpmStability::Unknown);
    }
    let mut sorted = bar_bass.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let thr = sorted[bars / 2];
    let period = fps * beat_sec;
    if period <= 1.0 {
        return (0.0, BpmStability::Unknown);
    }
    let bar_frames = period * 4.0;
    let mut phases: Vec<f64> = Vec::new();
    for b in 0..bars {
        if bar_bass[b] < thr || bar_bass[b] <= 1e-4 {
            continue;
        }
        let start = (first_beat + b as f64 * 4.0 * beat_sec - t0) * fps;
        let end = start + bar_frames;
        if start < 0.0 || end > env.len() as f64 {
            continue;
        }
        let mut best = (0.0f64, f32::MIN);
        for k in 0..12 {
            let ph = period * k as f64 / 12.0;
            let sc = grid_contrast(env, start, end, period, ph);
            if sc > best.1 {
                best = (ph, sc);
            }
        }
        if best.1 > 0.0 {
            phases.push(best.0 / period * std::f64::consts::TAU);
        }
    }
    if phases.len() < 8 {
        return (0.0, BpmStability::Unknown);
    }
    let (sx, sy) = phases.iter().fold((0.0f64, 0.0f64), |(sx, sy), p| (sx + p.cos(), sy + p.sin()));
    let r = ((sx * sx + sy * sy).sqrt() / phases.len() as f64) as f32;
    let fit = r.clamp(0.0, 1.0);
    let std_beats = if r > 0.001 { (-2.0 * (r as f64).ln()).sqrt() / std::f64::consts::TAU } else { 0.5 };
    let stability = if std_beats > 0.08 { BpmStability::Drifting } else { BpmStability::Quantized };
    (fit, stability)
}

trait WithStructure {
    fn with_structure(self, stereo: &[f32], sr: u32) -> Self;
}

impl WithStructure for (Analysis, Waveform) {
    fn with_structure(mut self, stereo: &[f32], sr: u32) -> Self {
        self.0.phrase_group = phrase_structure(&self.0, stereo, sr);
        self
    }
}

/// Bars per phrase for the structure.
pub const PHRASE: usize = 8;

/// Per-bar sound fingerprint: 12-bin chroma (harmony) + 4 band energies (timbre).
fn bar_features(a: &Analysis, stereo: &[f32], sr: u32) -> Vec<[f32; 16]> {
    const N: usize = 4096;
    const HOP: usize = 2048;
    let mono: Vec<f32> = stereo.chunks_exact(2).map(|f| (f[0] + f[1]) * 0.5).collect();
    let d = ((sr as f64 / 11025.0).round() as usize).max(1);
    let asr = sr as f64 / d as f64;
    let ds: Vec<f32> = mono.chunks(d).map(|c| c.iter().sum::<f32>() / c.len() as f32).collect();
    let window: Vec<f32> = (0..N).map(|i| 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / N as f32).cos()).collect();
    let fft = FftPlanner::<f32>::new().plan_fft_forward(N);
    let mut buf = vec![Complex::new(0f32, 0f32); N];
    // bin -> (pitch class for 60 Hz..2 kHz, band 0..3: <150, <600, <2400, above)
    let bins: Vec<(Option<usize>, usize)> = (0..N / 2)
        .map(|k| {
            let f = k as f64 * asr / N as f64;
            let pc = if (60.0..=2000.0).contains(&f) { Some(((69.0 + 12.0 * (f / 440.0).log2()).round() as i64).rem_euclid(12) as usize) } else { None };
            let band = if f < 150.0 { 0 } else if f < 600.0 { 1 } else if f < 2400.0 { 2 } else { 3 };
            (pc, band)
        })
        .collect();
    let bar_sec = 240.0 / a.bpm.max(1.0);
    let mut out = vec![[0f32; 16]; a.bars];
    let mut counts = vec![0u32; a.bars];
    let mut off = 0;
    while off + N <= ds.len() {
        let t = (off + N / 2) as f64 / asr;
        let bar = ((t - a.first_beat) / bar_sec).floor();
        if bar >= 0.0 && (bar as usize) < a.bars {
            let b = bar as usize;
            for j in 0..N {
                buf[j] = Complex::new(ds[off + j] * window[j], 0.0);
            }
            fft.process(&mut buf);
            let mut f = [0f32; 16];
            for (k, (pc, band)) in bins.iter().enumerate() {
                let m = buf[k].norm();
                if let Some(pc) = pc {
                    f[*pc] += m;
                }
                f[12 + band] += m;
            }
            for i in 0..16 {
                out[b][i] += f[i];
            }
            counts[b] += 1;
        }
        off += HOP;
    }
    for (f, c) in out.iter_mut().zip(counts) {
        if c > 0 {
            for x in f.iter_mut() {
                *x /= c as f32;
            }
        }
    }
    out
}

/// Which 8-bar phrases repeat each other (see `Analysis::phrase_group`).
pub fn phrase_structure(a: &Analysis, stereo: &[f32], sr: u32) -> Vec<u8> {
    if a.bars < PHRASE {
        return Vec::new();
    }
    let feats = bar_features(a, stereo, sr);
    let unit = |v: &[f32]| {
        let n = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-9);
        v.iter().map(|x| x / n).collect::<Vec<f32>>()
    };
    let chroma: Vec<Vec<f32>> = feats.iter().map(|f| unit(&f[..12])).collect();
    let timbre: Vec<Vec<f32>> = feats.iter().map(|f| unit(&f[12..])).collect();
    // loudness relative to the song: the timbre vector alone can't tell a drop from its breakdown
    let level: Vec<f32> = feats.iter().map(|f| f[12..].iter().sum::<f32>()).collect();
    let top = level.iter().cloned().fold(1e-9, f32::max);
    let dot = |x: &[f32], y: &[f32]| x.iter().zip(y).map(|(a, b)| a * b).sum::<f32>();
    let n = a.bars / PHRASE;
    let sim = |p: usize, q: usize| {
        let mut s = 0.0;
        for k in 0..PHRASE {
            let (i, j) = (p * PHRASE + k, q * PHRASE + k);
            let lv = 1.0 - ((level[i] - level[j]).abs() / top).min(1.0);
            s += 0.5 * dot(&chroma[i], &chroma[j]) + 0.3 * dot(&timbre[i], &timbre[j]) + 0.2 * lv;
        }
        s / PHRASE as f32
    };
    // group each phrase with the most similar earlier phrase that is close enough
    let mut group = vec![0u8; n];
    let mut next = 0u8;
    for p in 0..n {
        let best = (0..p).map(|q| (q, sim(p, q))).max_by(|x, y| x.1.partial_cmp(&y.1).unwrap());
        match best {
            Some((q, s)) if s >= 0.93 => group[p] = group[q],
            _ => {
                group[p] = next;
                next = next.saturating_add(1);
            }
        }
    }
    group
}

fn rms(x: &[f32]) -> f32 {
    if x.is_empty() {
        return 0.0;
    }
    (x.iter().map(|v| v * v).sum::<f32>() / x.len() as f32).sqrt()
}

fn normalize(v: &mut [f32]) {
    let mut sorted: Vec<f32> = v.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let reference = sorted.get((sorted.len() as f32 * 0.98) as usize).copied().unwrap_or(0.0).max(1e-9);
    for x in v.iter_mut() {
        *x = (*x / reference).min(1.0);
    }
}

fn one_pole_coef(fc: f64, sr: f64) -> f32 {
    (1.0 - (-2.0 * std::f64::consts::PI * fc / sr).exp()) as f32
}

fn interp(v: &[f32], t: f64) -> f32 {
    if t < 0.0 {
        return 0.0;
    }
    let i = t as usize;
    if i + 1 >= v.len() {
        return *v.last().unwrap_or(&0.0);
    }
    let f = (t - i as f64) as f32;
    v[i] * (1.0 - f) + v[i + 1] * f
}

/// Spectral-flux onset envelope (full band and low band), frames-per-second and
/// time offset (seconds) of frame 0.
fn onset_envelopes(ds: &[f32], asr: f64) -> (Vec<f32>, Vec<f32>, f64, f64) {
    const N: usize = 1024;
    const HOP: usize = 128;
    let fps = asr / HOP as f64;
    // Flux peaks slightly after the window centre passes an onset (Hann rise);
    // calibrated against synthetic click tracks at 44.1k / 48k.
    let t0 = (N / 2) as f64 / asr + 0.0298;
    if ds.len() < N * 2 {
        return (vec![0.0; 4], vec![0.0; 4], fps, t0);
    }
    let window: Vec<f32> = (0..N).map(|i| 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / N as f32).cos()).collect();
    let fft = FftPlanner::<f32>::new().plan_fft_forward(N);
    let frames = (ds.len() - N) / HOP + 1;
    let low_bins = ((150.0 * N as f64 / asr).ceil() as usize).max(2);
    let mut prev = vec![0f32; N / 2];
    let mut cur = vec![0f32; N / 2];
    let mut buf = vec![Complex::new(0f32, 0f32); N];
    let mut env = Vec::with_capacity(frames);
    let mut low_env = Vec::with_capacity(frames);
    for f in 0..frames {
        let off = f * HOP;
        for j in 0..N {
            buf[j] = Complex::new(ds[off + j] * window[j], 0.0);
        }
        fft.process(&mut buf);
        let mut flux = 0.0;
        let mut lflux = 0.0;
        for k in 1..N / 2 {
            let m = (1.0 + 100.0 * buf[k].norm()).ln();
            cur[k] = m;
            let d = (m - prev[k]).max(0.0);
            flux += d;
            if k <= low_bins {
                lflux += d;
            }
        }
        std::mem::swap(&mut prev, &mut cur);
        env.push(flux);
        low_env.push(lflux);
    }
    let w = (fps * 0.25) as usize;
    (detrend(&env, w), detrend(&low_env, w), fps, t0)
}

fn detrend(x: &[f32], w: usize) -> Vec<f32> {
    let n = x.len();
    let mut prefix = vec![0f64; n + 1];
    for i in 0..n {
        prefix[i + 1] = prefix[i] + x[i] as f64;
    }
    let mut out: Vec<f32> = (0..n)
        .map(|i| {
            let a = i.saturating_sub(w);
            let b = (i + w + 1).min(n);
            let mean = (prefix[b] - prefix[a]) / (b - a) as f64;
            (x[i] as f64 - mean).max(0.0) as f32
        })
        .collect();
    let max = out.iter().cloned().fold(0f32, f32::max).max(1e-9);
    out.iter_mut().for_each(|v| *v /= max);
    out
}

/// Contrast between on-beat and half-beat positions of a grid.
fn grid_contrast(env: &[f32], start: f64, end: f64, period: f64, phase: f64) -> f32 {
    let mut t = start + phase;
    let mut on = 0.0;
    let mut off = 0.0;
    let mut n = 0;
    while t + period * 0.5 < end {
        on += interp(env, t);
        off += interp(env, t + period * 0.5);
        n += 1;
        t += period;
    }
    if n == 0 {
        0.0
    } else {
        (on - 0.25 * off) / n as f32
    }
}

/// Returns (bpm, phase in frames of the first beat).
fn estimate_tempo(env: &[f32], fps: f64) -> (f64, f64) {
    #[allow(non_snake_case)]
    let (MIN_BPM, MAX_BPM) = bpm_range();
    let len = env.len() as f64;
    // ---- coarse: comb over the autocorrelation (lags at 1..4 beat periods)
    let max_lag = ((fps * 60.0 / MIN_BPM) * 4.0).ceil() as usize + 2;
    let n = env.len();
    let ac: Vec<f32> = (0..=max_lag.min(n.saturating_sub(1)))
        .map(|l| {
            let mut s = 0.0f64;
            for i in 0..n - l {
                s += (env[i] * env[i + l]) as f64;
            }
            (s / (n - l).max(1) as f64) as f32
        })
        .collect();
    let comb = |bpm: f64| -> f32 {
        let l = fps * 60.0 / bpm;
        (1..=4).map(|k| interp(&ac, l * k as f64)).sum()
    };
    let mut best = (120.0, f32::MIN);
    let mut bpm = MIN_BPM;
    while bpm <= MAX_BPM {
        let s = comb(bpm);
        if s > best.1 {
            best = (bpm, s);
        }
        bpm += 0.05;
    }
    // Octave check: prefer double tempo when it is nearly as strong (87 vs 174 for DnB).
    if best.0 * 2.0 <= MAX_BPM {
        let d = comb(best.0 * 2.0);
        if d > 0.7 * best.1 {
            best = (best.0 * 2.0, d);
        }
    }

    // ---- fine: whole-track comb around the coarse estimate
    let mut fine = (best.0, 0.0f64, f32::MIN);
    let mut b = best.0 - 0.4;
    while b <= best.0 + 0.4 {
        let period = fps * 60.0 / b;
        for k in 0..48 {
            let phase = period * k as f64 / 48.0;
            let sc = grid_contrast(env, 0.0, len, period, phase);
            if sc > fine.2 {
                fine = (b, phase, sc);
            }
        }
        b += 0.01;
    }
    let mut bpm = fine.0;
    let rounded = bpm.round();
    if (bpm - rounded).abs() < 0.06 {
        bpm = rounded;
    } else {
        bpm = (bpm * 100.0).round() / 100.0;
    }
    // re-fit phase precisely for the final tempo
    let period = fps * 60.0 / bpm;
    let mut best_phase = (fine.1, f32::MIN);
    for k in 0..(period * 10.0) as usize {
        let phase = k as f64 / 10.0;
        let sc = grid_contrast(env, 0.0, len, period, phase);
        if sc > best_phase.1 {
            best_phase = (phase, sc);
        }
    }
    (bpm, best_phase.0)
}

const KEY_NAMES: [&str; 12] = ["C", "Db", "D", "Eb", "E", "F", "F#", "G", "Ab", "A", "Bb", "B"];

fn detect_key(ds: &[f32], asr: f64) -> (String, String) {
    const N: usize = 4096;
    const HOP: usize = 2048;
    if ds.len() < N * 2 {
        return ("?".into(), "?".into());
    }
    let window: Vec<f32> = (0..N).map(|i| 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / N as f32).cos()).collect();
    let fft = FftPlanner::<f32>::new().plan_fft_forward(N);
    let mut chroma = [0f64; 12];
    let mut buf = vec![Complex::new(0f32, 0f32); N];
    let bin_pc: Vec<Option<usize>> = (0..N / 2)
        .map(|k| {
            let f = k as f64 * asr / N as f64;
            if !(60.0..=2000.0).contains(&f) {
                return None;
            }
            let midi = 69.0 + 12.0 * (f / 440.0).log2();
            Some(((midi.round() as i64).rem_euclid(12)) as usize)
        })
        .collect();
    let mut off = 0;
    while off + N <= ds.len() {
        for j in 0..N {
            buf[j] = Complex::new(ds[off + j] * window[j], 0.0);
        }
        fft.process(&mut buf);
        let mut frame = [0f64; 12];
        let mut tot = 0.0;
        for (k, pc) in bin_pc.iter().enumerate() {
            if let Some(pc) = pc {
                let m = buf[k].norm() as f64;
                frame[*pc] += m;
                tot += m;
            }
        }
        if tot > 1e-6 {
            for i in 0..12 {
                chroma[i] += frame[i] / tot;
            }
        }
        off += HOP;
    }
    const MAJOR: [f64; 12] = [6.35, 2.23, 3.48, 2.33, 4.38, 4.09, 2.52, 5.19, 2.39, 3.66, 2.29, 2.88];
    const MINOR: [f64; 12] = [6.33, 2.68, 3.52, 5.38, 2.60, 3.53, 2.54, 4.75, 3.98, 2.69, 3.34, 3.17];
    let mut best = (0usize, false, f64::MIN);
    for tonic in 0..12 {
        for (minor, prof) in [(false, &MAJOR), (true, &MINOR)] {
            let rotated: Vec<f64> = (0..12).map(|i| prof[(i + 12 - tonic) % 12]).collect();
            let c = pearson(&chroma, &rotated);
            if c > best.2 {
                best = (tonic, minor, c);
            }
        }
    }
    let (pc, minor, _) = best;
    let name = format!("{}{}", KEY_NAMES[pc], if minor { "m" } else { "" });
    let num = ((7 * pc) % 12 + if minor { 5 } else { 8 } - 1) % 12 + 1;
    (name, format!("{}{}", num, if minor { "A" } else { "B" }))
}

fn pearson(a: &[f64], b: &[f64]) -> f64 {
    let n = a.len() as f64;
    let ma = a.iter().sum::<f64>() / n;
    let mb = b.iter().sum::<f64>() / n;
    let (mut num, mut da, mut db) = (0.0, 0.0, 0.0);
    for i in 0..a.len() {
        num += (a[i] - ma) * (b[i] - mb);
        da += (a[i] - ma).powi(2);
        db += (b[i] - mb).powi(2);
    }
    num / (da.sqrt() * db.sqrt() + 1e-12)
}

/// Bar-resolution drop onsets: bars where low end + overall energy jump up from a
/// quieter stretch and hold (not tied to the 8-bar section blocks, so odd intro lengths
/// are found). A track that starts at full energy has no onset — phrase anchor 0.
pub fn drop_onsets(a: &Analysis) -> Vec<usize> {
    let n = a.bar_energy.len().min(a.bar_bass.len());
    if n < 4 {
        return Vec::new();
    }
    let mut out: Vec<usize> = Vec::new();
    for b in 1..n {
        if a.bar_bass[b] < 0.55 || a.bar_energy[b] < 0.5 {
            continue;
        }
        let lo = b.saturating_sub(4);
        let k = (b - lo) as f32;
        let prev_bass = a.bar_bass[lo..b].iter().sum::<f32>() / k;
        let prev_en = a.bar_energy[lo..b].iter().sum::<f32>() / k;
        let jumps = a.bar_bass[b] >= prev_bass + 0.15 && a.bar_energy[b] >= prev_en + 0.08;
        // need at least one following bar and it/they must stay up (no vacuous pass at the end)
        let holds = b + 1 < n && (b + 1..n.min(b + 4)).all(|j| a.bar_bass[j] >= 0.45 || a.bar_energy[j] >= 0.45);
        if jumps && holds && out.last().is_none_or(|&p| b - p >= 8) {
            out.push(b);
        }
    }
    out
}

/// Buildups: (start_bar, drop_bar) pairs. Anchored backward from each drop onset: a
/// low-energy trough (bass usually cut) followed by 4–8 bars where the highs or the
/// overall energy climb into the drop. A plain verse→chorus lift has no trough and no
/// setup, so it isn't a buildup.
pub fn buildups(a: &Analysis) -> Vec<(usize, usize)> {
    let n = a.bar_energy.len().min(a.bar_bass.len());
    let highs = &a.bar_high;
    let mut out = Vec::new();
    for d in drop_onsets(a) {
        if d < 4 {
            continue;
        }
        let from = d.saturating_sub(8);
        // earliest bar in the 4–8 bars before the drop that sits in a real trough
        let start = (from..=d.saturating_sub(4)).find(|&s| {
            let bass = a.bar_bass[s];
            let energy = a.bar_energy[s];
            (bass < 0.45 * a.bar_bass[d].max(0.01) && energy < 0.85) || (bass < 0.3 && energy < 0.7)
        });
        let Some(s) = start else { continue };
        if d - s < 3 || d - s > 8 {
            continue;
        }
        let e0 = a.bar_energy[s..d].iter().take(2).sum::<f32>() / 2.0;
        let e1 = a.bar_energy[d - 1];
        let rise_energy = e1 >= e0 + 0.05 || a.bar_energy[d - 2] >= e0 + 0.05;
        let rise_high = if highs.len() >= n && n > 0 {
            let h0 = highs[s..d].iter().take(2).sum::<f32>() / 2.0;
            highs[d - 1] >= h0 + 0.04
        } else {
            false
        };
        // the drop itself is a bass/energy jump from the trough
        if (rise_energy || rise_high) && a.bar_bass[d] >= a.bar_bass[d - 1] + 0.1 {
            out.push((s, d));
        }
    }
    out
}

/// Drop-anchored phrase phase (0..7): phrase boundaries are `anchor + 8k`. 0 when the
/// track has no clear drop onset.
pub fn phrase_anchor_of(bar_energy: &[f32], bar_bass: &[f32]) -> u8 {
    let probe = Analysis {
        bpm: 120.0,
        first_beat: 0.0,
        duration: 0.0,
        key: String::new(),
        camelot: String::new(),
        bars: bar_energy.len().min(bar_bass.len()),
        bar_energy: bar_energy.to_vec(),
        bar_bass: bar_bass.to_vec(),
        sections: Vec::new(),
        mix_in_bar: 0,
        mix_out_bar: 0,
        energy: 5.0,
        brightness: 0.5,
        loudness_db: -10.0,
        grid_orig: None,
        phrase_group: Vec::new(),
        bar_mid: Vec::new(),
        bar_high: Vec::new(),
        lufs: 0.0,
        peak_db: 0.0,
        bpm_stability: BpmStability::Unknown,
        grid_fit: 0.0,
        phrase_anchor: 0,
        beats: Vec::new(),
        downbeats: Vec::new(),
    };
    (drop_onsets(&probe).first().map(|d| d % 8).unwrap_or(0)) as u8
}

/// Loudness-match trim (linear gain) for deck load: lift quiet tracks toward TARGET_LUFS
/// but never past -1 dBFS sample peak, so dynamic acoustic/vinyl tracks don't clip.
/// Old rows without LUFS fall back to the RMS level; silent/unknown rows stay at 1.0.
pub fn trim_gain(a: &Analysis) -> f32 {
    const TARGET_LUFS: f32 = -14.0;
    const HEADROOM_DB: f32 = -1.0;
    let has_lufs = a.lufs.is_finite() && a.lufs > -60.0 && a.lufs < 0.0;
    let gain_db = if has_lufs {
        // peak_db is measured whenever lufs is (0.0 = full scale, not "unmeasured" here)
        let peak = if a.peak_db.is_finite() { a.peak_db.clamp(-60.0, 0.0) } else { 0.0 };
        (TARGET_LUFS - a.lufs).min(HEADROOM_DB - peak)
    } else if a.loudness_db < -0.5 {
        // legacy row without LUFS/peak: level-match on RMS, only clamp headroom when a peak
        // was actually measured (otherwise no -1 dB floor is invented)
        let headroom = if a.peak_db < -0.01 && a.peak_db > -60.0 { HEADROOM_DB - a.peak_db } else { 0.0 };
        (TARGET_LUFS + 3.0 - a.loudness_db).min(headroom)
    } else {
        return 1.0;
    };
    let gain_db = gain_db.clamp(-12.0, 6.0);
    10f32.powf(gain_db / 20.0)
}

/// Group bars into 8-bar phrases; phrases with strong bass are "drop", others are
/// intro / breakdown / outro depending on position.
fn detect_sections(energy: &[f32], bass: &[f32]) -> Vec<Section> {
    let bars = energy.len();
    if bars == 0 {
        return vec![];
    }
    const PHRASE: usize = 8;
    let mut labels: Vec<(usize, usize, bool)> = Vec::new();
    let mut s = 0;
    while s < bars {
        let e = (s + PHRASE).min(bars);
        let b = bass[s..e].iter().sum::<f32>() / (e - s) as f32;
        let en = energy[s..e].iter().sum::<f32>() / (e - s) as f32;
        let high = b > 0.55 && en > 0.5;
        match labels.last_mut() {
            Some(last) if last.2 == high => last.1 = e,
            _ => labels.push((s, e, high)),
        }
        s = e;
    }
    let n = labels.len();
    labels
        .iter()
        .enumerate()
        .map(|(i, &(s, e, high))| {
            let kind = if high {
                "drop"
            } else if i == 0 {
                "intro"
            } else if i == n - 1 {
                "outro"
            } else {
                "breakdown"
            };
            Section { kind: kind.into(), start_bar: s, end_bar: e }
        })
        .collect()
}

fn pick_mix_out(sections: &[Section], bars: usize) -> usize {
    if bars <= 32 {
        return bars.saturating_sub(8.min(bars));
    }
    if let Some(last) = sections.last() {
        let len = last.end_bar - last.start_bar;
        if last.kind == "outro" && len >= 8 && last.start_bar >= bars / 2 {
            return last.start_bar;
        }
    }
    // otherwise: 16 bars before the end, snapped to an 8-bar phrase
    ((bars - 16) / 8) * 8
}

fn waveform(mono: &[f32], sr: u32) -> Waveform {
    const FPS: u32 = 100;
    let hop = (sr / FPS).max(1) as usize;
    let c_lo = one_pole_coef(200.0, sr as f64);
    let c_hi = one_pole_coef(2000.0, sr as f64);
    let (mut lo, mut lo2) = (0f32, 0f32);
    let n = mono.len() / hop;
    let mut low = Vec::with_capacity(n);
    let mut mid = Vec::with_capacity(n);
    let mut high = Vec::with_capacity(n);
    for c in mono.chunks(hop).take(n) {
        let (mut pl, mut pm, mut ph) = (0f32, 0f32, 0f32);
        for &x in c {
            lo += c_lo * (x - lo);
            lo2 += c_hi * (x - lo2);
            pl = pl.max(lo.abs());
            pm = pm.max((lo2 - lo).abs());
            ph = ph.max((x - lo2).abs());
        }
        low.push(pl);
        mid.push(pm);
        high.push(ph);
    }
    let max = low.iter().chain(&mid).chain(&high).cloned().fold(1e-6f32, f32::max);
    let q = |v: Vec<f32>| v.into_iter().map(|x| ((x / max).sqrt() * 255.0) as u8).collect::<Vec<u8>>();
    Waveform { fps: FPS, low: q(low), mid: q(mid), high: q(high) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Synthetic DnB-ish loop: kick on 1 and 3&, snare on 2 and 4, hats on 8ths.
    fn synth(bpm: f64, offset: f64, secs: f64, sr: u32, four_floor: bool) -> Vec<f32> {
        let n = (secs * sr as f64) as usize;
        let mut out = vec![0f32; n * 2];
        let beat = 60.0 / bpm;
        let mut add = |t: f64, kind: u8| {
            let start = (t * sr as f64) as usize;
            for i in 0..(sr as usize / 8) {
                let idx = start + i;
                if idx >= n {
                    break;
                }
                let tt = i as f64 / sr as f64;
                let v = match kind {
                    0 => (2.0 * std::f64::consts::PI * 55.0 * tt).sin() * (-tt * 18.0).exp(),
                    1 => (((idx * 7919) % 1000) as f64 / 500.0 - 1.0) * (-tt * 30.0).exp() * 0.6,
                    _ => (((idx * 104729) % 1000) as f64 / 500.0 - 1.0) * (-tt * 120.0).exp() * 0.2,
                } as f32;
                out[idx * 2] += v;
                out[idx * 2 + 1] += v;
            }
        };
        let mut b = 0usize;
        loop {
            let t = offset + b as f64 * beat;
            if t >= secs {
                break;
            }
            if four_floor {
                add(t, 0);
                if b % 2 == 1 {
                    add(t, 1);
                }
            } else {
                match b % 4 {
                    0 => add(t, 0),
                1 | 3 => add(t, 1),
                    2 => add(t + beat * 0.5, 0),
                    _ => {}
                }
            }
            add(t, 2);
            add(t + beat * 0.5, 2);
            b += 1;
        }
        out
    }

    #[test]
    fn detects_dnb_tempo_and_grid() {
        let sr = 44100;
        let audio = synth(174.0, 0.37, 60.0, sr, false);
        let (a, _) = analyze(&audio, sr);
        println!("bpm {} first_beat {} key {}", a.bpm, a.first_beat, a.key);
        assert!((a.bpm - 174.0).abs() < 0.1, "bpm {}", a.bpm);
        let beat = 60.0 / 174.0;
        let err = ((a.first_beat - 0.37) / (4.0 * beat)).rem_euclid(1.0);
        let err = err.min(1.0 - err) * 4.0 * beat;
        assert!(err < 0.02, "first beat {} err {}", a.first_beat, err);
    }

    #[test]
    fn detects_house_tempo() {
        let sr = 48000;
        let audio = synth(124.0, 0.1, 60.0, sr, true);
        let (a, _) = analyze(&audio, sr);
        println!("house bpm {} first_beat {}", a.bpm, a.first_beat);
        assert!((a.bpm - 124.0).abs() < 0.1, "bpm {}", a.bpm);
        let beat = 60.0 / 124.0;
        let err = ((a.first_beat - 0.1) / beat).rem_euclid(1.0);
        let err = err.min(1.0 - err) * beat;
        assert!(err < 0.02, "first beat {} err {}", a.first_beat, err);
    }

    #[test]
    #[ignore]
    fn analyze_real_file() {
        let path = std::env::var("DJP_FILE").unwrap();
        let t = std::time::Instant::now();
        let d = crate::decode::decode_file(std::path::Path::new(&path)).unwrap();
        let (a, _) = analyze(&d.samples, d.sample_rate);
        println!("{:.2?} bpm {} first {:.3} key {} {} bars {} energy {} mix_out {}", t.elapsed(), a.bpm, a.first_beat, a.key, a.camelot, a.bars, a.energy, a.mix_out_bar);
        for s in &a.sections {
            println!("  {} {}-{}", s.kind, s.start_bar, s.end_bar);
        }
    }
}

#[cfg(test)]
mod regrid_tests {
    use super::*;

    #[test]
    fn regrid_rebins_bars_and_finds_phrases_again() {
        // 128 bars at 128 BPM: quiet 32-bar intro, then a drop
        let bars = 128;
        let mut a = Analysis {
            bpm: 128.0,
            first_beat: 0.1,
            duration: 0.1 + bars as f64 * 240.0 / 128.0,
            key: String::new(),
            camelot: String::new(),
            bars,
            bar_energy: (0..bars).map(|b| if b < 32 { 0.3 } else { 1.0 }).collect(),
            bar_bass: (0..bars).map(|b| if b < 32 { 0.1 } else { 1.0 }).collect(),
            sections: vec![],
            mix_in_bar: 0,
            mix_out_bar: 0,
            energy: 5.0,
            brightness: 0.3,
            loudness_db: -8.0,
            grid_orig: None,
            phrase_group: Vec::new(),
            bar_mid: Vec::new(),
            bar_high: Vec::new(),
            lufs: 0.0,
            peak_db: 0.0,
            bpm_stability: BpmStability::Unknown,
            grid_fit: 0.0,
            phrase_anchor: 0,
            beats: Vec::new(),
            downbeats: Vec::new(),
        };
        // analysed at half tempo by mistake → double it
        regrid(&mut a, 64.0, 0.1);
        assert_eq!(a.bars, 64);
        assert_eq!(a.grid_orig, Some([128.0, 0.1]));
        assert_eq!(a.sections.iter().find(|s| s.kind == "drop").map(|s| s.start_bar), Some(16), "the drop at the same time, on the new bars");
        regrid(&mut a, 128.0, 0.1);
        assert_eq!(a.bars, 128);
        assert_eq!(a.sections.iter().find(|s| s.kind == "drop").map(|s| s.start_bar), Some(32));
    }

    fn probe(bar_energy: Vec<f32>, bar_bass: Vec<f32>) -> Analysis {
        Analysis {
            bpm: 128.0,
            first_beat: 0.0,
            duration: bar_energy.len() as f64 * 240.0 / 128.0,
            key: String::new(),
            camelot: String::new(),
            bars: bar_energy.len(),
            bar_energy,
            bar_bass,
            sections: vec![],
            mix_in_bar: 0,
            mix_out_bar: 0,
            energy: 5.0,
            brightness: 0.3,
            loudness_db: -8.0,
            grid_orig: None,
            phrase_group: vec![],
            bar_mid: vec![],
            bar_high: vec![],
            lufs: 0.0,
            peak_db: 0.0,
            bpm_stability: BpmStability::Unknown,
            grid_fit: 0.0,
            phrase_anchor: 0,
            beats: vec![],
            downbeats: vec![],
        }
    }

    #[test]
    fn a_drop_after_a_12_bar_intro_sets_the_phrase_anchor() {
        let mut e = vec![0.3f32; 24];
        let mut b = vec![0.1f32; 24];
        for i in 12..24 {
            e[i] = 0.9;
            b[i] = 0.9;
        }
        let a = probe(e, b);
        assert_eq!(drop_onsets(&a), vec![12], "bar-resolution drop onset, not the 8-bar section grid");
        assert_eq!(phrase_anchor_of(&a.bar_energy, &a.bar_bass), 4);
        assert_eq!(phrase_anchor_of(&vec![0.9; 16], &vec![0.9; 16]), 0, "no drop => anchor 0");
    }

    #[test]
    fn a_buildup_is_anchored_backward_from_a_drop() {
        let mut e = vec![0.3f32; 32];
        let mut b = vec![0.2f32; 32];
        let mut h = vec![0.2f32; 32];
        for i in 16..32 {
            e[i] = 0.9;
            b[i] = 0.9;
            h[i] = 0.8;
        }
        for i in 12..16 {
            h[i] = 0.3 + 0.1 * (i - 12) as f32;
            e[i] = 0.35 + 0.05 * (i - 12) as f32;
        }
        let mut a = probe(e, b);
        a.bar_high = h;
        assert_eq!(drop_onsets(&a), vec![16]);
        let bu = buildups(&a);
        assert_eq!(bu.len(), 1);
        let (s, d) = bu[0];
        assert_eq!(d, 16);
        assert!((8..=12).contains(&s), "buildup start {s}");
        // a drop with no rising highs / energy before it is not a buildup
        let mut flat_h = vec![0.2f32; 32];
        flat_h[16..].fill(0.2);
        let mut b2 = vec![0.2f32; 32];
        let mut e2 = vec![0.3f32; 32];
        for i in 16..32 {
            e2[i] = 0.9;
            b2[i] = 0.9;
        }
        let mut a2 = probe(e2, b2);
        a2.bar_high = flat_h;
        assert!(buildups(&a2).is_empty());
    }

    #[test]
    fn beat_grid_stats_separates_steady_from_drifting_beats() {
        let steady: Vec<f32> = (0..200).map(|k| 0.5 * k as f32 + if k % 2 == 0 { 0.004 } else { -0.004 }).collect();
        let (st, fit) = beat_grid_stats(&steady);
        assert_eq!(st, BpmStability::Quantized);
        assert!(fit > 0.8, "fit {fit}");
        let mut t = 0.0f32;
        let mut drifting = Vec::new();
        for k in 0..200 {
            t += 0.5 * (1.0 - 0.0009 * k as f32);
            drifting.push(t);
        }
        let (st2, fit2) = beat_grid_stats(&drifting);
        assert_eq!(st2, BpmStability::Drifting);
        assert!(fit2 < 0.5, "fit {fit2}");
        assert_eq!(beat_grid_stats(&[0.0, 0.5]), (BpmStability::Unknown, 0.0));
    }

    #[test]
    fn trim_gain_never_clips_a_quiet_dynamic_track() {
        let mut a = probe(vec![0.5; 8], vec![0.5; 8]);
        a.lufs = -20.0;
        a.peak_db = -1.0;
        assert!((trim_gain(&a) - 1.0).abs() < 1e-4, "peak headroom blocks the +6 dB lift");
        a.lufs = -8.0;
        a.peak_db = -0.2;
        let db = 20.0 * trim_gain(&a).log10();
        assert!((db - (-6.0)).abs() < 0.05, "db {db}");
        a.lufs = 0.0;
        a.loudness_db = 0.0;
        assert_eq!(trim_gain(&a), 1.0);
    }

    #[test]
    fn analysis_stores_lufs_peak_and_three_band_bars() {
        let sr = 22050u32;
        let secs = 30.0;
        let n = (sr as f64 * secs) as usize;
        // 128 BPM four-on-the-floor click track with a loud scene: 0.5 s beats
        let mut s = vec![0.0f32; n * 2];
        for k in 0..n {
            let t = k as f64 / sr as f64;
            let beat = (t / 0.5) % 1.0;
            let v = if beat < 0.04 { (0.8 * (1.0 - beat / 0.04)) as f32 } else { 0.0 };
            s[2 * k] = v * 0.4;
            s[2 * k + 1] = v * 0.4;
        }
        let (a, _wf) = analyze(&s, sr);
        assert!(a.bars >= 12, "bars {}", a.bars);
        assert!(a.lufs < 0.0 && a.lufs > -60.0, "lufs {}", a.lufs);
        assert!(a.peak_db > -20.0 && a.peak_db < 0.0, "peak {}", a.peak_db);
        assert_eq!(a.bar_mid.len(), a.bars);
        assert_eq!(a.bar_high.len(), a.bars);
        // 3-band bars are track-normalized to 0..1 (98th percentile = 1.0), so S_spec = 1 - min(mid)
        // actually separates dense midrange clashes from sparse sections
        assert!(a.bar_mid.iter().all(|v| *v <= 1.0 + 1e-6 && *v >= 0.0), "bar_mid must stay in 0..1");
        assert!(a.bar_mid.iter().cloned().fold(0.0f32, f32::max) > 0.9, "bar_mid is normalized to the track's 98th percentile");
        assert!(a.bar_high.iter().all(|v| *v <= 1.0 + 1e-6 && *v >= 0.0));
    }
}

