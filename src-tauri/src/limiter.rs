//! Master-bus look-ahead true-peak limiter.
//!
//! Replaces the old static `soft_clip` waveshaper: instead of distorting every
//! peak above 0.8, the limiter looks ~2 ms ahead, smoothly rides the gain down
//! when a peak (including inter-sample / true peaks) would pass the ceiling,
//! and releases slowly. Audio that stays under the ceiling passes through
//! bit-for-bit (delayed by the look-ahead window only); if the limiter is off
//! the engine bypasses it entirely.
//!
//! The final safety clamp bounds sample peaks; the 3-phase windowed-sinc
//! sidechain catches inter-sample peaks, but the −1 dBFS ceiling is enforced on
//! that estimate rather than on a strict ITU-R BS.1770 true-peak meter.
//! Enabling the limiter re-primes the look-ahead delay line (a 2 ms gap).

/// Ceiling in dBFS. -1 dBFS leaves headroom for inter-sample peaks and codecs.
pub const DEFAULT_CEILING_DB: f32 = -1.0;

/// Look-ahead window in seconds.
const LOOKAHEAD_SECS: f32 = 0.002;
/// Release time constant in seconds.
const RELEASE_SECS: f32 = 0.12;

pub struct MasterLimiter {
    ceiling: f32,
    lookahead: usize,
    attack: f32,
    release: f32,
    gain: f32,
    /// Delay line (look-ahead window), stereo frames.
    delay: Vec<[f32; 2]>,
    d_idx: usize,
    /// Recent true-peak estimates, one per frame over the look-ahead + 1.
    peaks: Vec<f32>,
    p_idx: usize,
    /// Last 8 input frames for the inter-sample (true-peak) estimate.
    hist: [[f32; 2]; 8],
    hist_len: u8,
}

/// 3-phase (0.25 / 0.5 / 0.75) 8-tap Blackman windowed-sinc interpolation
/// weights for the true-peak sidechain. Interpolates the interval between the
/// 4th and 5th of the last 8 samples; reconstructs an fs/4 sine at 45° phase
/// to its full 1.0 amplitude.
fn peak_weights() -> &'static [[f32; 8]; 3] {
    use std::sync::OnceLock;
    static W: OnceLock<[[f32; 8]; 3]> = OnceLock::new();
    W.get_or_init(|| {
        let mut out = [[0f32; 8]; 3];
        for (pi, frac) in [0.25f64, 0.5, 0.75].into_iter().enumerate() {
            let mut tmp = [0f64; 8];
            let mut sum = 0f64;
            for (j, slot) in tmp.iter_mut().enumerate() {
                // j = 0..8 maps to tap offsets -3..=4 relative to the left sample.
                let dx = (j as f64 - 3.0) - frac;
                let p = std::f64::consts::PI * dx;
                let sinc = if dx == 0.0 { 1.0 } else { p.sin() / p };
                let t = std::f64::consts::PI * dx / 4.0;
                let win = if (dx / 4.0).abs() <= 1.0 { 0.42 + 0.5 * t.cos() + 0.08 * (2.0 * t).cos() } else { 0.0 };
                *slot = sinc * win;
                sum += *slot;
            }
            for i in 0..8 {
                out[pi][i] = (tmp[i] / sum) as f32;
            }
        }
        out
    })
}

impl MasterLimiter {
    pub fn new(sr: f64) -> Self {
        Self::with_ceiling_db(sr, DEFAULT_CEILING_DB)
    }

    pub fn with_ceiling_db(sr: f64, ceiling_db: f32) -> Self {
        let sr = (sr as f32).max(8000.0);
        let lookahead = ((sr * LOOKAHEAD_SECS).round() as usize).max(8);
        let ceiling = 10f32.powf(ceiling_db / 20.0);
        // Approach a needed reduction over the look-ahead so the gain is already
        // down when the peak reaches the output; release back over ~120 ms.
        let attack = 1.0 - (-6.0 / lookahead as f32).exp();
        let release = 1.0 - (-1.0 / (RELEASE_SECS * sr)).exp();
        let mut l = MasterLimiter {
            ceiling,
            lookahead,
            attack,
            release,
            gain: 1.0,
            delay: vec![[0.0; 2]; lookahead],
            d_idx: 0,
            peaks: vec![0.0; lookahead + 1],
            p_idx: 0,
            hist: [[0.0; 2]; 8],
            hist_len: 0,
        };
        l.reset();
        l
    }

    pub fn reset(&mut self) {
        self.gain = 1.0;
        self.d_idx = 0;
        self.p_idx = 0;
        self.hist = [[0.0; 2]; 8];
        self.hist_len = 0;
        self.delay.iter_mut().for_each(|f| *f = [0.0; 2]);
        self.peaks.iter_mut().for_each(|p| *p = 0.0);
    }

    #[allow(dead_code)]
    pub fn ceiling(&self) -> f32 {
        self.ceiling
    }

    /// Current gain reduction (1.0 = no limiting), for tests/telemetry.
    #[allow(dead_code)]
    pub fn gain(&self) -> f32 {
        self.gain
    }

    #[allow(dead_code)]
    pub fn latency_frames(&self) -> usize {
        self.lookahead
    }

    /// Peak magnitude including an inter-sample estimate: once 8 frames are
    /// buffered, reconstruct the interval 4 frames back at 3 sub-sample phases
    /// with an 8-tap windowed-sinc kernel. Catches fs/4-phase true peaks that
    /// sample peaks miss; each interval is estimated once, a few frames late,
    /// which is still far inside the 2 ms look-ahead window.
    #[inline]
    fn estimate_peak(&mut self, l: f32, r: f32) -> f32 {
        self.hist.copy_within(1..8, 0);
        self.hist[7] = [l, r];
        self.hist_len = (self.hist_len + 1).min(8);
        let mut p = l.abs().max(r.abs());
        if self.hist_len >= 8 {
            let weights = peak_weights();
            for phase in weights {
                let (mut il, mut ir) = (0f32, 0f32);
                for (j, &w) in phase.iter().enumerate() {
                    il += self.hist[j][0] * w;
                    ir += self.hist[j][1] * w;
                }
                p = p.max(il.abs()).max(ir.abs());
            }
        }
        p
    }

    /// Process one stereo frame; returns the limited (and look-ahead delayed) frame.
    #[inline]
    pub fn process(&mut self, l: f32, r: f32) -> (f32, f32) {
        let p = self.estimate_peak(l, r);

        let d_idx = self.d_idx;
        let old = self.delay[d_idx];
        self.delay[d_idx] = [l, r];
        self.d_idx = if d_idx + 1 == self.lookahead { 0 } else { d_idx + 1 };

        let p_idx = self.p_idx;
        self.peaks[p_idx] = p;
        self.p_idx = if p_idx + 1 == self.peaks.len() { 0 } else { p_idx + 1 };

        let mut p_max = 0f32;
        for &v in &self.peaks {
            if v > p_max {
                p_max = v;
            }
        }
        let target = if p_max > self.ceiling { self.ceiling / p_max } else { 1.0 };
        let coef = if target < self.gain { self.attack } else { self.release };
        self.gain += (target - self.gain) * coef;
        self.gain = self.gain.clamp(0.0, 1.0);

        let mut ol = old[0] * self.gain;
        let mut or = old[1] * self.gain;
        // Safety clamp for the last fraction of a dB the smooth attack can miss.
        let c = self.ceiling;
        if ol > c {
            ol = c;
        } else if ol < -c {
            ol = -c;
        }
        if or > c {
            or = c;
        } else if or < -c {
            or = -c;
        }
        (ol, or)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(n: usize, sr: f32, freq: f32, amp: f32, phase: f32) -> Vec<(f32, f32)> {
        (0..n)
            .map(|i| {
                let x = (2.0 * std::f32::consts::PI * freq * i as f32 / sr + phase).sin() * amp;
                (x, x)
            })
            .collect()
    }

    #[test]
    fn transparent_below_ceiling() {
        let mut lim = MasterLimiter::new(48000.0);
        let lat = lim.latency_frames();
        let input = sine(2000, 48000.0, 1000.0, 0.5, 0.0);
        let mut out = Vec::new();
        for &(l, r) in &input {
            out.push(lim.process(l, r));
        }
        assert_eq!(out.len(), input.len());
        for i in 0..input.len() - lat {
            let (l, r) = out[i + lat];
            assert!((l - input[i].0).abs() < 1e-6 && (r - input[i].1).abs() < 1e-6, "frame {i}: {l} vs {}", input[i].0);
        }
        assert!((lim.gain() - 1.0).abs() < 1e-6);
    }

    #[test]
    fn peaks_never_exceed_the_ceiling() {
        let mut lim = MasterLimiter::new(48000.0);
        let ceiling = lim.ceiling();
        let mut peak = 0f32;
        for amp in [0.95f32, 1.2, 2.0, 4.0] {
            for (l, r) in sine(4800, 48000.0, 997.0, amp, 0.3) {
                let (ol, or) = lim.process(l, r);
                peak = peak.max(ol.abs()).max(or.abs());
            }
        }
        assert!(peak <= ceiling + 1e-6, "peak {peak} > ceiling {ceiling}");
        assert!(peak > 0.5, "output collapsed to silence: {peak}");
    }

    #[test]
    fn inter_sample_peaks_are_caught() {
        // fs/4 sine at 45°: every sample is ±0.707, yet the true peak is 1.0.
        // A sample-peak limiter would not engage; this one must.
        let mut lim = MasterLimiter::new(48000.0);
        let ceiling = lim.ceiling();
        let input = sine(4800, 48000.0, 12000.0, 1.0, std::f32::consts::FRAC_PI_4);
        let mut peak = 0f32;
        let mut min_gain = 1f32;
        for (l, r) in input {
            let (ol, or) = lim.process(l, r);
            peak = peak.max(ol.abs()).max(or.abs());
            min_gain = min_gain.min(lim.gain());
        }
        assert!(min_gain < 0.93, "true-peak limiter did not engage: min gain {min_gain}");
        assert!(peak <= ceiling + 1e-6, "peak {peak} > {ceiling}");
    }

    #[test]
    fn stereo_is_linked() {
        let mut lim = MasterLimiter::new(48000.0);
        let lat = lim.latency_frames();
        let mut outs = Vec::new();
        // 100 frames of loud left only, then quiet both.
        for i in 0..300 {
            let (l, r) = if i < 100 { (2.0, 0.5) } else { (0.2, 0.5) };
            outs.push(lim.process(l, r));
        }
        // while the loud left channel passes, the quiet right must be reduced too
        let reduced = outs[lat + 50..lat + 100].iter().any(|&(_, r)| r < 0.45);
        assert!(reduced, "stereo link did not attenuate the right channel");
    }

    #[test]
    fn releases_after_a_peak() {
        let mut lim = MasterLimiter::new(48000.0);
        for _ in 0..500 {
            lim.process(3.0, 3.0);
        }
        assert!(lim.gain() < 0.5);
        for _ in 0..48000 {
            lim.process(0.1, 0.1);
        }
        assert!(lim.gain() > 0.95, "limiter did not release: gain {}", lim.gain());
    }

    #[test]
    fn reset_clears_state() {
        let mut lim = MasterLimiter::new(44100.0);
        for _ in 0..500 {
            lim.process(2.0, 2.0);
        }
        assert!(lim.gain() < 0.9);
        lim.reset();
        assert_eq!(lim.gain(), 1.0);
        assert_eq!(lim.process(0.0, 0.0), (0.0, 0.0));
    }
}
