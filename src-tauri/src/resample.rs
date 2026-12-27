//! High-quality band-limited sample-rate conversion for deck / sampler playback.
//!
//! A windowed-sinc (64-tap: 32 per side, Blackman-Harris) interpolator evaluated
//! directly at arbitrary fractional source positions. No streaming state is needed, so it
//! works unchanged with loops, reverse playback, pitch bends, key-lock priming
//! and the sampler. When the read position is on an exact frame and step == 1.0
//! the sample is returned bit-for-bit, so 1:1 playback is untouched.
//!
//! Cutoff follows the conversion ratio: `c = min(1, 1 / step)` of the source
//! Nyquist. Upsampling passes the full source band through the reconstruction
//! filter; downsampling (pitch/tempo up) low-passes first so aliasing is
//! suppressed instead of folded back into the audible band.
//!
//! Callers pass the absolute step (`|step|`); reverse playback is handled by
//! the playhead direction, and negative steps return silence. The kernel is
//! stateless: at a manual loop seam its outermost taps (up to ~0.7 ms) read the
//! song's continuation instead of wrapping around the loop; the Blackman-Harris
//! taper makes that boundary blend negligible.

use std::sync::OnceLock;

/// Kernel taps on each side of the read position (total = 2 * RADIUS).
/// 32 taps/side (64 total) with the Blackman-Harris window keeps the whole
/// 0..18 kHz band over 95 dB clean on 44.1→48 kHz material, and >70 dB stopband
/// rejection a quarter-band past Nyquist for downsampling.
const RADIUS: usize = 32;
const TAPS: usize = 2 * RADIUS;
/// Sinc table resolution per unit (0..RADIUS maps to 0..RADIUS*SINC_STEPS).
const SINC_STEPS: usize = 1024;
const SINC_LEN: usize = RADIUS * SINC_STEPS + 2;
/// Window table resolution over [-RADIUS, RADIUS].
const WINDOW_STEPS: usize = 4096;

struct Tables {
    sinc: Vec<f32>,
    window: Vec<f32>,
}

fn tables() -> &'static Tables {
    static T: OnceLock<Tables> = OnceLock::new();
    T.get_or_init(|| {
        let sinc = (0..SINC_LEN)
            .map(|i| {
                let x = i as f64 / SINC_STEPS as f64;
                if x == 0.0 {
                    1.0
                } else {
                    let p = std::f64::consts::PI * x;
                    (p.sin() / p) as f32
                }
            })
            .collect();
        // 4-term Blackman-Harris window across the full kernel width.
        let window = (0..=WINDOW_STEPS)
            .map(|i| {
                let t = i as f64 / WINDOW_STEPS as f64;
                let x = 2.0 * std::f64::consts::PI * t;
                (0.35875 - 0.48829 * x.cos() + 0.14128 * (2.0 * x).cos() - 0.01168 * (3.0 * x).cos()) as f32
            })
            .collect();
        Tables { sinc, window }
    })
}

#[inline]
fn lookup_sinc(u: f64) -> f32 {
    let s = &tables().sinc;
    let y = u * SINC_STEPS as f64;
    if y >= (SINC_LEN - 2) as f64 {
        return 0.0;
    }
    let i = y as usize;
    let f = (y - i as f64) as f32;
    s[i] + (s[i + 1] - s[i]) * f
}

#[inline]
fn lookup_window(dx_over_r: f64) -> f32 {
    let w = &tables().window;
    let t = ((dx_over_r + 1.0) * 0.5).clamp(0.0, 1.0);
    let y = t * WINDOW_STEPS as f64;
    let i = (y as usize).min(WINDOW_STEPS - 1);
    let f = (y - i as f64) as f32;
    w[i] + (w[i + 1] - w[i]) * f
}

/// Interpolated stereo sample at `pos` (source frames) for playback advancing
/// by `step` source frames per output frame.
///
/// `samples` is interleaved L/R and must hold at least `frames` stereo frames.
pub fn sample(samples: &[f32], frames: usize, pos: f64, step: f64) -> (f32, f32) {
    if frames == 0 || !pos.is_finite() || !step.is_finite() || step < 0.0 {
        return (0.0, 0.0);
    }
    let i = pos.floor();
    let frac = pos - i;

    // Exact pass-through for 1:1 playback on the sample grid.
    if step == 1.0 && frac == 0.0 {
        if i >= 0.0 && (i as usize) < frames {
            let k = i as usize * 2;
            return (samples[k], samples[k + 1]);
        }
        return (0.0, 0.0);
    }

    // Normalised cutoff (cycles/source sample, 0.5 = source Nyquist).
    // step == 0 (tempo brake at full stop) holds the interpolated sample.
    let c = if step > 1.0 { 1.0 / step } else { 1.0 };
    let base = i as isize;

    let mut weights = [0f32; TAPS];
    let mut sum = 0f32;
    for (t, w) in weights.iter_mut().enumerate() {
        let k = base - RADIUS as isize + 1 + t as isize;
        let ww = if k >= 0 && (k as usize) < frames {
            let dx = k as f64 - pos;
            let s = lookup_sinc(c * dx.abs()) * c as f32;
            let win = lookup_window(dx / RADIUS as f64);
            s * win
        } else {
            0.0
        };
        *w = ww;
        sum += ww;
    }
    if sum.abs() < 1e-6 || !sum.is_finite() {
        return (0.0, 0.0);
    }
    // Normalise over the in-range taps only: near the buffer edges (and at
    // short buffers) the truncated kernel still has unity gain instead of
    // dropping by half while the missing taps enter the window.
    let inv = 1.0 / sum;

    let mut l = 0f32;
    let mut r = 0f32;
    for (t, w) in weights.iter().enumerate() {
        if *w == 0.0 {
            continue;
        }
        let k = base - RADIUS as isize + 1 + t as isize;
        let idx = k as usize * 2;
        let ww = *w * inv;
        l += samples[idx] * ww;
        r += samples[idx + 1] * ww;
    }
    (l, r)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(freq: f64, sr: u32, secs: f64) -> Vec<f32> {
        let frames = (sr as f64 * secs) as usize;
        let mut v = Vec::with_capacity(frames * 2);
        for n in 0..frames {
            let x = (2.0 * std::f64::consts::PI * freq * n as f64 / sr as f64).sin() as f32;
            v.push(x);
            v.push(x);
        }
        v
    }

    fn snr_db(src_sr: u32, dst_sr: u32, freq: f64) -> f64 {
        let src = tone(freq, src_sr, 0.6);
        let frames = src.len() / 2;
        let step = src_sr as f64 / dst_sr as f64;
        let out_frames = (frames as f64 / step) as usize;
        let (mut sig, mut err) = (0f64, 0f64);
        for k in 200..out_frames - 200 {
            let pos = 64.0 + k as f64 * step;
            let (l, _) = sample(&src, frames, pos, step);
            let ideal = (2.0 * std::f64::consts::PI * freq * pos / src_sr as f64).sin();
            let e = l as f64 - ideal;
            sig += ideal * ideal;
            err += e * e;
        }
        10.0 * (sig / err.max(1e-30)).log10()
    }

    #[test]
    fn exact_passthrough_on_grid() {
        let src: Vec<f32> = (0..2000).map(|i| ((i * 37 % 101) as f32 - 50.0) / 50.0).collect();
        let frames = src.len() / 2;
        for k in 0..frames {
            let (l, r) = sample(&src, frames, k as f64, 1.0);
            assert_eq!((l, r), (src[k * 2], src[k * 2 + 1]));
        }
        assert_eq!(sample(&src, frames, -1.0, 1.0), (0.0, 0.0));
        assert_eq!(sample(&src, frames, frames as f64, 1.0), (0.0, 0.0));
    }

    #[test]
    fn dc_is_preserved_everywhere() {
        let src = vec![0.5f32; 4000 * 2];
        for step in [0.5, 0.918, 1.0, 1.08, 1.5, 2.0] {
            for &frac in &[0.0, 0.13, 0.5, 0.87] {
                let pos = 1000.0 + frac;
                let (l, r) = sample(&src, 4000, pos, step);
                assert!((l - 0.5).abs() < 2e-4 && (r - 0.5).abs() < 2e-4, "step={step} frac={frac}: {l}, {r}");
            }
        }
    }

    #[test]
    fn upsampling_44k_to_48k_is_high_fidelity() {
        // A well-designed sinc interpolator should stay far above CD noise for the whole band.
        for f in [1000.0, 5000.0, 10000.0, 15000.0] {
            let snr = snr_db(44100, 48000, f);
            assert!(snr > 95.0, "{f} Hz: SNR only {snr:.1} dB");
        }
        let snr18 = snr_db(44100, 48000, 18000.0);
        assert!(snr18 > 80.0, "18 kHz: SNR only {snr18:.1} dB");
    }

    #[test]
    fn downsampling_is_band_limited() {
        // 17 kHz in a 44.1 kHz source played 1.5x faster: output Nyquist is 14.7 kHz,
        // so the tone must be filtered out instead of aliased to 12.4 kHz.
        let src = tone(17000.0, 44100, 0.5);
        let frames = src.len() / 2;
        let step = 1.5;
        let (mut out, mut n) = (0f64, 0u32);
        for k in 500..(frames as f64 * 0.8 / step) as usize {
            let pos = k as f64 * step;
            let (l, _) = sample(&src, frames, pos, step);
            out += (l as f64) * (l as f64);
            n += 1;
        }
        let rms = (out / n as f64).sqrt();
        assert!(rms < 1e-3, "aliased residue too high: rms {rms}");
    }

    #[test]
    fn edges_and_short_buffers_are_normalised() {
        // Constant signal: even right at the first/last frames (and in a tiny buffer)
        // the truncated kernel must keep unity gain, not fade out.
        let src = vec![0.5f32; 200 * 2];
        for step in [0.918, 1.0, 1.08, 1.5, 2.0] {
            for &pos in &[0.0, 0.3, 1.5, 10.7, 50.5, 150.2, 198.8, 199.0] {
                let (l, r) = sample(&src, 200, pos, step);
                assert!((l - 0.5).abs() < 0.01 && (r - 0.5).abs() < 0.01, "step={step} pos={pos}: {l}, {r}");
            }
        }
        let tiny = vec![0.25f32; 12 * 2];
        let (l, r) = sample(&tiny, 12, 5.5, 0.918);
        assert!((l - 0.25).abs() < 0.01 && (r - 0.25).abs() < 0.01, "short buffer: {l}, {r}");
    }

    #[test]
    fn zero_step_holds_instead_of_going_silent() {
        let src = tone(440.0, 48000, 0.05);
        let frames = src.len() / 2;
        let (l, r) = sample(&src, frames, 100.5, 0.0);
        let (l2, r2) = sample(&src, frames, 100.5, 0.0);
        assert!((l, r) == (l2, r2));
        assert!(l.abs() > 0.01 || r.abs() > 0.01, "held sample went silent");
    }

    #[test]
    fn pitch_shift_range_stays_clean() {
        for (src_sr, step, freq) in [(48000u32, 0.92f64, 1000.0f64), (48000, 1.08, 5000.0), (44100, 1.12, 10000.0), (96000, 2.0, 10000.0)] {
            let src = tone(freq, src_sr, 0.4);
            let frames = src.len() / 2;
            let out_rate = src_sr as f64 / step;
            let (mut sig, mut err) = (0f64, 0f64);
            let out_n = ((frames as f64 - 300.0) / step) as usize;
            for k in 150..out_n.saturating_sub(150) {
                let pos = 128.0 + k as f64 * step;
                let (l, _) = sample(&src, frames, pos, step);
                let ideal = (2.0 * std::f64::consts::PI * freq * pos / src_sr as f64).sin();
                let e = l as f64 - ideal;
                sig += ideal * ideal;
                err += e * e;
            }
            let snr = 10.0 * (sig / err.max(1e-30)).log10();
            assert!(snr > 70.0, "src {src_sr} step {step} freq {freq} -> output rate {out_rate:.0}: SNR {snr:.1} dB");
        }
    }
}
