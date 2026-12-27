//! Track profile: everything the planner / AI knows about a track, derived from its
//! analysis, vocal state and tags (no extra storage — always in sync with `Analysis`).

use serde::Serialize;

use crate::analysis::{self, Analysis, BpmStability, Section};
use crate::automix::VocalState;
use crate::library::Track;

#[derive(Serialize, Clone, Debug)]
pub struct VocalProfile {
    pub known: bool,
    pub density: Option<f32>,
    /// "unknown" | "instrumental" | "sparse" | "dense"
    pub tier: &'static str,
}

/// Vocal density tier from a known vocal mask (used in profiles and AI summaries).
pub fn vocal_tier(vocal: &VocalState) -> &'static str {
    match vocal.density() {
        None => "unknown",
        Some(d) if d < 0.08 => "instrumental",
        Some(d) if d < 0.30 => "sparse",
        Some(_) => "dense",
    }
}

#[derive(Serialize, Clone, Debug)]
pub struct TrackProfile {
    pub id: i64,
    pub title: String,
    pub artist: String,
    pub genre: String,
    pub bpm: f64,
    pub bpm_stability: BpmStability,
    /// Alias used by the DJ playbook (`profile.stability`).
    pub stability: BpmStability,
    pub grid_fit: f32,
    pub camelot: String,
    pub energy: f32,
    pub brightness: f32,
    /// Integrated loudness (LUFS); None on rows analysed before loudness measurement.
    pub lufs: Option<f32>,
    pub peak_db: f32,
    pub bars: usize,
    /// Drop-anchored phrase phase (phrase boundaries are `phrase_anchor + 8k`).
    pub phrase_anchor: u8,
    /// Bar-resolution drop onsets.
    pub drop_bars: Vec<usize>,
    /// (start_bar, drop_bar) of detected buildups.
    pub buildups: Vec<[usize; 2]>,
    pub vocal: VocalProfile,
    pub sections: Vec<Section>,
}

/// Build the derived profile for a track.
pub fn build(t: &Track, a: &Analysis, vocal: &VocalState) -> TrackProfile {
    let density = vocal.density();
    TrackProfile {
        id: t.id,
        title: t.title.clone(),
        artist: t.artist.clone(),
        genre: t.genre.clone(),
        bpm: a.bpm,
        bpm_stability: a.bpm_stability,
        stability: a.bpm_stability,
        grid_fit: a.grid_fit,
        camelot: a.camelot.clone(),
        energy: a.energy,
        brightness: a.brightness,
        lufs: (a.lufs > -60.0).then(|| (a.lufs * 10.0).round() / 10.0),
        peak_db: a.peak_db,
        bars: a.bars,
        phrase_anchor: a.phrase_anchor,
        drop_bars: analysis::drop_onsets(a),
        buildups: analysis::buildups(a).into_iter().map(|(s, d)| [s, d]).collect(),
        vocal: VocalProfile { known: vocal.is_known(), density: density.map(|d| (d * 100.0).round() / 100.0), tier: vocal_tier(vocal) },
        sections: a.sections.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn analysis() -> Analysis {
        let bars = 24;
        let mut bar_energy = vec![0.3f32; bars];
        let mut bar_bass = vec![0.2f32; bars];
        bar_energy[12..].fill(0.9);
        bar_bass[12..].fill(0.9);
        Analysis {
            bpm: 128.0,
            first_beat: 0.0,
            duration: bars as f64 * 240.0 / 128.0,
            key: "A minor".into(),
            camelot: "8A".into(),
            bars,
            bar_energy,
            bar_bass,
            sections: vec![Section { kind: "intro".into(), start_bar: 0, end_bar: 8 }, Section { kind: "drop".into(), start_bar: 8, end_bar: 24 }],
            mix_in_bar: 0,
            mix_out_bar: 16,
            energy: 7.0,
            brightness: 0.4,
            loudness_db: -8.0,
            grid_orig: None,
            phrase_group: vec![],
            bar_mid: vec![],
            bar_high: vec![],
            lufs: -8.24,
            peak_db: -0.3,
            bpm_stability: BpmStability::Quantized,
            grid_fit: 0.91,
            phrase_anchor: 4,
            beats: vec![],
            downbeats: vec![],
        }
    }

    #[test]
    fn profile_carries_structure_loudness_and_vocal_tier() {
        let t = Track { id: 7, title: "T".into(), artist: "A".into(), genre: "House".into(), status: "ok".into(), ..Default::default() };
        let a = analysis();
        let p = build(&t, &a, &VocalState::Unknown);
        assert_eq!((p.id, p.bpm, p.bpm_stability, p.phrase_anchor), (7, 128.0, BpmStability::Quantized, 4));
        assert_eq!(p.stability, p.bpm_stability, "playbook alias matches bpm_stability");
        assert_eq!(p.lufs, Some(-8.2));
        assert_eq!(p.drop_bars, vec![12]);
        assert!(p.buildups.is_empty(), "flat energy/highs before the drop is not a buildup");
        assert_eq!(p.vocal.tier, "unknown");
        assert!(!p.vocal.known);
        let known = VocalState::from_active(vec![false; 12].into_iter().chain(vec![true; 12]).collect());
        let p2 = build(&t, &a, &known);
        assert_eq!(p2.vocal.tier, "dense");
        assert_eq!(p2.vocal.density, Some(0.5));
        assert!(p2.vocal.known);
        assert_eq!(vocal_tier(&VocalState::from_active(vec![false; 24])), "instrumental");
        assert_eq!(vocal_tier(&VocalState::from_active((0..24).map(|i| i < 4).collect())), "sparse");
    }
}
