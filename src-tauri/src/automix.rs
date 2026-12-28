//! Transition plans (what the AI writes) and their compilation into engine automation.
//!
//! Plans speak in *bars* on each track's own beat grid (bar 0 = first downbeat).
//! Lane points inside a transition are in bars relative to the transition start.

use serde::{Deserialize, Serialize};

use crate::analysis::{buildups, Analysis};
use crate::engine::{CompiledTransition, FxEvent, Lane, Param};
use crate::fx::FxKind;
use crate::library::Track;

static SYNC_RANGE_BITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0x3FB47AE147AE147B); // 0.08

/// Max fractional tempo change for beat-matching (from Preferences > Mixing).
pub fn set_sync_range(pct: f64) {
    SYNC_RANGE_BITS.store((pct.clamp(1.0, 50.0) / 100.0).to_bits(), std::sync::atomic::Ordering::Relaxed);
}

fn sync_range() -> f64 {
    f64::from_bits(SYNC_RANGE_BITS.load(std::sync::atomic::Ordering::Relaxed))
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum Style {
    /// Volume crossfade with a bass swap in the middle.
    Blend,
    /// Incoming plays at full volume with its lows killed; lows swap at `bass_swap_bar`. DnB staple.
    #[default]
    BassSwap,
    /// Outgoing high-passes away while incoming low-pass opens up.
    FilterSweep,
    /// Outgoing gets a beat-synced echo and is cut; incoming slams in. Works across tempos.
    EchoOut,
    /// Hard cut on the downbeat.
    Cut,
    /// Vinyl stop on the outgoing track, incoming drops in on the beat it stops. Works across any tempo gap.
    Brake,
    /// Only the explicit `automation` lanes are used.
    Custom,
    /// Full-play fallback: no time-stretch, no beat-matching. Deck B starts at full gain on its
    /// first downbeat while Deck A's tail fades out over a fixed time (1.5–3 s).
    Selector,
    /// Drop-swap: Deck A is cut on its drop downbeat (the end of its buildup) and Deck B starts
    /// exactly on its own drop downbeat. Synced (≤8%) when the tempo allows, otherwise a clean
    /// unsynced hard cut (no overlap, so nothing can drift).
    DropSwap,
}

impl Style {
    pub fn default_bars(self) -> f64 {
        match self {
            Style::Blend => 24.0,
            Style::BassSwap => 16.0,
            Style::FilterSweep => 8.0,
            Style::EchoOut => 1.0,
            Style::Cut => 0.25,
            Style::Brake => 0.5,
            Style::Custom => 16.0,
            Style::Selector => 0.5,
            Style::DropSwap => 0.25,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Style::Blend => "blend",
            Style::BassSwap => "bass_swap",
            Style::FilterSweep => "filter_sweep",
            Style::EchoOut => "echo_out",
            Style::Cut => "cut",
            Style::Brake => "brake",
            Style::Custom => "custom",
            Style::Selector => "selector",
            Style::DropSwap => "drop_swap",
        }
    }
    /// Styles that beat-match / time-stretch the incoming deck.
    pub fn beatmatched(self) -> bool {
        matches!(self, Style::Blend | Style::BassSwap | Style::FilterSweep | Style::DropSwap)
    }
    /// High-impact styles that get a soft cooldown in scoring (blend/bass_swap/selector never do).
    pub fn high_impact(self) -> bool {
        matches!(self, Style::DropSwap | Style::Cut | Style::Brake | Style::EchoOut | Style::FilterSweep)
    }
}

/// Set-level style preference (the listener's choice, stored in settings and offered in the UI).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum StyleFamily {
    /// Let the scorer pick any style for each transition.
    #[default]
    Auto,
    /// Hypnotic Blend: blend / bass_swap.
    Hypnotic,
    /// Quick-Cut: cut / echo_out.
    QuickCut,
    /// Open-Format Bridge: echo_out / brake.
    OpenFormat,
    /// Selector / full play: selector.
    Selector,
}

impl StyleFamily {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().replace(['-', ' '], "_").as_str() {
            "auto" | "" => Some(StyleFamily::Auto),
            "hypnotic" | "hypnotic_blend" | "long_blend" | "blend" => Some(StyleFamily::Hypnotic),
            "quick_cut" | "quickcut" | "quick" | "quick_cuts" => Some(StyleFamily::QuickCut),
            "open_format" | "openformat" | "open_format_bridge" | "genre_hop" => Some(StyleFamily::OpenFormat),
            "selector" | "song_first" | "full_play" => Some(StyleFamily::Selector),
            _ => None,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            StyleFamily::Auto => "auto",
            StyleFamily::Hypnotic => "hypnotic",
            StyleFamily::QuickCut => "quick_cut",
            StyleFamily::OpenFormat => "open_format",
            StyleFamily::Selector => "selector",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            StyleFamily::Auto => "Auto",
            StyleFamily::Hypnotic => "Hypnotic Blend",
            StyleFamily::QuickCut => "Quick-Cut",
            StyleFamily::OpenFormat => "Open-Format",
            StyleFamily::Selector => "Selector",
        }
    }
    /// The styles this family prefers (empty = Auto: the scorer considers everything).
    pub fn styles(self) -> &'static [Style] {
        match self {
            StyleFamily::Auto => &[],
            StyleFamily::Hypnotic => &[Style::BassSwap, Style::Blend],
            StyleFamily::QuickCut => &[Style::Cut, Style::EchoOut],
            StyleFamily::OpenFormat => &[Style::EchoOut, Style::Brake],
            StyleFamily::Selector => &[Style::Selector],
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct LaneSpec {
    /// "out.volume", "in.eq_low", ... (decks: out|in; params: volume, eq_low, eq_mid, eq_high, filter, echo)
    pub param: String,
    /// [bar_offset, value] pairs, bar offsets relative to the transition start.
    pub points: Vec<[f64; 2]>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct TransitionPlan {
    pub from_track_id: i64,
    pub to_track_id: i64,
    #[serde(default)]
    pub style: Style,
    pub length_bars: Option<f64>,
    /// Bar on the outgoing track where the transition starts.
    pub mix_out_bar: Option<f64>,
    /// Bar on the incoming track that plays at the transition start.
    pub mix_in_bar: Option<f64>,
    /// Bars into the transition at which the lows swap (bass_swap / blend / filter_sweep).
    pub bass_swap_bar: Option<f64>,
    #[serde(default)]
    pub automation: Vec<LaneSpec>,
    #[serde(default)]
    pub notes: String,
    #[serde(default = "default_source")]
    pub source: String,
    /// Beat FX the transition fires by itself. None = the default (an echo on the
    /// outgoing track as it leaves); an empty list = no effects.
    #[serde(default)]
    pub fx: Option<Vec<FxCue>>,
    /// Let the outgoing vocal ride over the incoming drop when possible (default true).
    #[serde(default)]
    pub vocal_carry: Option<bool>,
    /// KEY SHIFT the incoming track by this many semitones (default: chosen so the keys fit;
    /// 0 = never shift).
    #[serde(default)]
    pub key_shift: Option<i32>,
    /// The outgoing song stops singing where the mix starts (a mix point the DJ placed, e.g.
    /// at the end of a lyric), instead of on the bass swap.
    #[serde(default)]
    pub vocal_out: bool,
}

/// How a mix runs from a point the DJ placed: the length (the longest that fits before the
/// song ends) and, for the long blends, an early bass swap, so the old song fades away over
/// most of the mix instead of holding until the end. None = too close to the song's end.
pub fn from_point(style: Style, bar: f64, from_bars: f64) -> Option<(f64, Option<f64>)> {
    let lengths: &[f64] = match style {
        Style::Blend | Style::BassSwap => &[16.0, 8.0, 4.0, 2.0],
        Style::FilterSweep => &[8.0, 4.0, 2.0],
        Style::EchoOut | Style::Brake => &[1.0],
        _ => &[0.25],
    };
    let l = *lengths.iter().find(|l| bar + **l <= from_bars)?;
    Some((l, matches!(style, Style::Blend | Style::BassSwap).then_some(l / 4.0)))
}

/// One effect switched on during a transition.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct FxCue {
    /// "out" (the outgoing track) or "in" (the incoming track).
    pub deck: String,
    /// Bars from the transition start.
    pub at_bar: f64,
    pub effect: FxKind,
    #[serde(default)]
    pub beats: Option<f32>,
    #[serde(default)]
    pub level: Option<f32>,
    /// Switch it off after this many bars (echo / reverb tails ring on).
    #[serde(default)]
    pub for_bars: Option<f64>,
}

fn default_source() -> String {
    "ai".into()
}

/// One guardrail decision made while resolving a plan (reported to the AI and the UI).
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct GateEvent {
    /// Short machine name: tempo, tempo_stretch, drifting, vocal_clash, vocal_unknown,
    /// off_phrase, melodic_clash, low_eq, play_floor, drop_missing, unsynced_drop_swap.
    pub gate: &'static str,
    pub detail: String,
    /// Style / placement the gate fell back to (empty when nothing changed).
    pub fallback: String,
    /// True when the plan was rewritten automatically; false = information / warning only.
    pub auto_corrected: bool,
}

/// What is known about a track's singing per bar.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum VocalState {
    #[default]
    Unknown,
    Known { active: Vec<bool>, density: f32 },
}

impl VocalState {
    /// From per-bar vocal loudness (`vocal-bars.json`, RMS of the separated vocal stem):
    /// a bar counts as active when it is at least a quarter of the typical sung level.
    pub fn from_levels(v: &[f32]) -> Self {
        let pos: Vec<f32> = v.iter().copied().filter(|x| *x > 1e-4).collect();
        if v.len() < 4 || pos.len() < 4 {
            return VocalState::Unknown;
        }
        let mut s = pos.clone();
        s.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let med = s[s.len() / 2].max(1e-6);
        let thr = (med * 0.25).max(1e-5);
        let active: Vec<bool> = v.iter().map(|x| *x >= thr).collect();
        VocalState::from_active(active)
    }
    pub fn from_active(active: Vec<bool>) -> Self {
        if active.is_empty() {
            return VocalState::Unknown;
        }
        let density = active.iter().filter(|b| **b).count() as f32 / active.len() as f32;
        VocalState::Known { active, density }
    }
    pub fn is_known(&self) -> bool {
        matches!(self, VocalState::Known { .. })
    }
    pub fn active_at(&self, bar: usize) -> Option<bool> {
        match self {
            VocalState::Known { active, .. } => Some(active.get(bar).copied().unwrap_or(false)),
            VocalState::Unknown => None,
        }
    }
    pub fn density(&self) -> Option<f32> {
        match self {
            VocalState::Known { density, .. } => Some(*density),
            VocalState::Unknown => None,
        }
    }
}

/// Extra context the gates need beyond the analysis (vocal masks, whether a human edited it).
#[derive(Clone, Debug, Default)]
pub struct GateCtx {
    pub vocal_from: VocalState,
    pub vocal_to: VocalState,
    /// A human edited the plan by hand (UI): warn, never silently rewrite.
    pub human: bool,
}

/// The resolved numbers the engine will actually use, reported back to the AI and the UI.
#[derive(Serialize, Clone, Debug)]
pub struct ResolvedPlan {
    pub style: Style,
    pub mix_out_bar: f64,
    pub mix_in_bar: f64,
    pub length_bars: f64,
    pub incoming_rate: f64,
    pub tempo_synced: bool,
    /// Tempo the outgoing track is playing at when the transition fires.
    pub master_bpm: f64,
    /// Bars into the transition where the lows swap, when it was lined up with the incoming
    /// track's drop (None = the style's default, or the plan's own bass_swap_bar).
    pub bass_swap_bar: Option<f64>,
    /// The incoming track's first drop lands at this bar of the transition.
    pub drop_at_bar: Option<f64>,
    /// The outgoing vocal rides over the incoming drop (its music drops out on the swap);
    /// set by the app when both decks have their vocals / music ready and the keys fit.
    #[serde(default)]
    pub vocal_carry: bool,
    /// KEY SHIFT for the incoming track, in semitones (0 = none), so the keys fit.
    #[serde(default)]
    pub key_shift: i32,
    /// With the vocal carry: the outgoing track's 2-bar vocal hook (seconds) that loops over
    /// the new drop.
    #[serde(default)]
    pub hook_loop_sec: Option<[f64; 2]>,
    pub warnings: Vec<String>,
    /// Guardrail notes and auto-corrections applied to this plan.
    #[serde(default)]
    pub gates: Vec<GateEvent>,
}

/// The first drop that has some build-up before it (≥ 4 bars in), as a bar of the track.
pub fn first_drop(a: &Analysis) -> Option<f64> {
    // bar-resolution drop onsets first: they catch drops after odd-length intros that the
    // fixed 8-bar section grid would miss (drop-anchored, not counted from bar 0)
    if let Some(d) = crate::analysis::drop_onsets(a).into_iter().find(|d| *d >= 4) {
        return Some(d as f64);
    }
    a.sections.iter().find(|s| s.kind == "drop" && s.start_bar >= 4).map(|s| landing(a, s.start_bar as f64))
}

/// Where a drop really hits: section boundaries sit on the phrase, but many drops leave a
/// bar or two of silence first. Swapping the bass into that gap leaves a hole, so past
/// such a gap move up to 3 bars later, onto the first bar where the bass arrives.
fn landing(a: &Analysis, d: f64) -> f64 {
    let at = d as usize;
    let bass = |b: usize| a.bar_bass.get(b).copied().unwrap_or(0.0);
    let peak = (at..at + 8).map(bass).fold(0.0f32, f32::max);
    if peak <= 0.0 {
        return d;
    }
    match (at..=at + 3).find(|&b| bass(b) >= 0.6 * peak) {
        // only past a real gap: a drop that simply starts a little lighter stays put
        Some(b) if (at..b).any(|g| bass(g) < 0.35 * peak) => b as f64,
        _ => d,
    }
}

/// Where a pro hands this track over: the end of its second drop (the first drop's end if
/// that runs past ~2½ minutes) — the next track's drop lands right there.
pub fn handoff_bar(a: &Analysis) -> Option<f64> {
    let drops: Vec<_> = a.sections.iter().filter(|s| s.kind == "drop" && s.start_bar >= 4).collect();
    let first = drops.first()?.start_bar as f64;
    let secs = |bars: f64| bars * 240.0 / a.bpm.max(1.0);
    let pick = match drops.get(1) {
        Some(d2) if secs(d2.end_bar as f64 - first) <= 150.0 => d2.end_bar,
        _ => drops[0].end_bar,
    };
    Some(pick as f64)
}

/// Bars the outgoing track keeps playing after the swap (bass gone, fading, echoing out).
pub fn tail_bars(style: Style, length: f64) -> f64 {
    match style {
        Style::Blend | Style::BassSwap => (length / 4.0).floor().clamp(0.0, 8.0),
        _ => 0.0,
    }
}

/// The next drop at or after `bar` (≥ 1 beat ahead).
pub fn next_drop(a: &Analysis, bar: f64) -> Option<f64> {
    if let Some(d) = crate::analysis::drop_onsets(a).into_iter().find(|&d| d as f64 >= bar + 0.25) {
        return Some(d as f64);
    }
    a.sections.iter().map(|s| (s.kind.as_str(), s.start_bar as f64)).find(|&(k, b)| k == "drop" && b >= bar + 0.25).map(|(_, b)| landing(a, b))
}

/// Where a quick transition starts mixing out of the playing song.
#[derive(Debug, Clone, PartialEq)]
pub struct Exit {
    /// Bar the mix starts on (a phrase start).
    pub bar: f64,
    /// How long the blend can be from there.
    pub length: f64,
    /// What a DJ would call that moment.
    pub why: &'static str,
}

/// The best moment to start mixing out of the playing song from `now_bar`, waiting at most
/// `max_wait` bars — what a DJ listens for: the end of a drop, the way into a breakdown or
/// the outro, a vocal line finishing; never into the middle of a drop or over the singing.
/// `vocal` = vocal loudness per bar, once the song's vocals are known.
/// `lengths`: the mix lengths wanted, longest first (a shorter one where a long one won't fit).
pub fn pick_exit(a: &Analysis, vocal: Option<&[f32]>, now_bar: f64, max_wait: f64, lengths: &[f64]) -> Exit {
    let bars = a.bars as f64;
    // drop-anchored phrase boundaries: anchor + 8k (anchor = first drop's bar phase)
    let anchor = (a.phrase_anchor % 8) as f64;
    let first = anchor + 8.0 * (((now_bar + 1.0 - anchor) / 8.0).ceil().max(0.0));
    let mut cands: Vec<f64> = (0..).map(|k| first + 8.0 * k as f64).take_while(|p| *p <= now_bar + max_wait).collect();
    for s in &a.sections {
        for b in [s.start_bar as f64, s.end_bar as f64] {
            if b >= now_bar + 1.0 && b <= now_bar + max_wait && !cands.contains(&b) {
                cands.push(b);
            }
        }
    }
    let vmed = vocal.and_then(|v| {
        let mut x: Vec<f32> = v.iter().copied().filter(|x| *x > 1e-4).collect();
        x.sort_by(|a, b| a.partial_cmp(b).unwrap());
        (x.len() >= 8).then(|| x[x.len() / 2])
    });
    let vmean = |a0: f64, a1: f64| -> Option<f32> {
        let (v, m) = (vocal?, vmed?);
        let (i0, i1) = (a0.max(0.0) as usize, (a1.max(0.0) as usize).min(v.len()));
        (i1 > i0).then(|| v[i0..i1].iter().sum::<f32>() / (i1 - i0) as f32 / m)
    };
    let energy = |b: f64| a.bar_energy.get(b.max(0.0) as usize).copied().unwrap_or(0.0) as f64;
    for &length in lengths {
        let best = cands
            .iter()
            .copied()
            .filter(|p| p + length <= bars)
            .map(|p| {
                let mut score = -0.05 * (p - now_bar);
                let mut why = "the next phrase";
                let at = |k: &str| a.sections.iter().any(|s| s.kind == k && s.start_bar as f64 == p);
                if a.sections.iter().any(|s| s.kind == "drop" && s.end_bar as f64 == p) {
                    score += 3.0;
                    why = "the end of the drop";
                } else if at("outro") {
                    score += 3.0;
                    why = "the outro";
                } else if at("breakdown") {
                    score += 2.5;
                    why = "the breakdown";
                } else if a.sections.iter().any(|s| s.kind == "drop" && (s.start_bar as f64) <= p && p < s.end_bar as f64) {
                    score -= 2.0; // cutting a drop off halfway
                }
                if a.sections.iter().any(|s| s.start_bar as f64 == p || s.end_bar as f64 == p) {
                    score += 1.0;
                }
                if p >= 1.0 && energy(p) < 0.85 * energy(p - 1.0) {
                    score += 0.5;
                }
                if let Some(v) = vmean(p, p + length.min(16.0)) {
                    score -= 1.5 * v.min(2.0) as f64; // singing all over the blend
                    if vmean(p - 2.0, p).unwrap_or(0.0) > 0.8 && vmean(p, p + 4.0).unwrap_or(1.0) < 0.35 {
                        score += 1.0;
                        if why == "the next phrase" {
                            why = "the end of the vocal";
                        }
                    }
                }
                (p, score, why)
            })
            .max_by(|x, y| x.1.partial_cmp(&y.1).unwrap().then(y.0.partial_cmp(&x.0).unwrap()));
        if let Some((bar, _, why)) = best {
            return Exit { bar, length, why };
        }
    }
    // the song is nearly over: a short mix from the next bar
    let bar = (now_bar + 1.0).floor();
    let short = lengths.last().copied().unwrap_or(8.0);
    Exit { bar, length: (bars - bar).clamp(short.min(1.0), short.max(1.0)), why: "the end of the song" }
}

/// The style a DJ would reach for between two tracks: drum & bass and other fast music
/// bass-swaps, house / techno / pop blend long, a tempo gap too big to beat-match echoes out
/// (or brakes, for a big jump down in tempo or energy).
pub fn auto_style(from: &Track, to: &Track, fa: &Analysis, ta: &Analysis, master_bpm: f64) -> Style {
    let (_, synced) = sync_rate(master_bpm, ta.bpm);
    if !synced {
        let down = ta.bpm < master_bpm * 0.8 && to.energy.unwrap_or(5.0) + 1.0 < from.energy.unwrap_or(5.0);
        return if down { Style::Brake } else { Style::EchoOut };
    }
    let genre = |t: &Track| t.genre.to_lowercase();
    let fast = fa.bpm.max(ta.bpm) >= 150.0 || ["drum", "dnb", "jungle", "dubstep", "breaks"].iter().any(|g| genre(from).contains(g) || genre(to).contains(g));
    if fast {
        Style::BassSwap
    } else {
        Style::Blend
    }
}

// ---------------------------------------------------------------- guardrails: low EQ

/// Check the compiled `eq_low` lanes: never hold both decks' lows up together through the
/// overlap. Existing blend/bass_swap/filter_sweep swap the lows over 1/8 beat with gain
/// sums of ≤ 1.0, so a 1-beat / sum-1.05 tolerance never trips that ramp; a custom lane
/// holding both lows up for whole bars does.
pub fn low_eq_violation(c: &CompiledTransition) -> Option<String> {
    let total = c.length_beats;
    if total <= 0.0 {
        return None;
    }
    let lane_of = |deck: usize| c.lanes.iter().find(|l| l.deck == deck && l.param == Param::EqLow);
    let (lo, li) = (lane_of(c.from_deck), lane_of(c.to_deck));
    let val = |lane: Option<&Lane>, t: f64| lane.map(|l| l.value_at(t)).unwrap_or(1.0);
    let step = 0.125f64;
    let (mut both_high, mut sum_high) = (0.0f64, 0.0f64);
    let mut t = 0.0f64;
    while t <= total + 1e-9 {
        let (a, b) = (val(lo, t), val(li, t));
        both_high = if a > 0.5 && b > 0.5 { both_high + step } else { 0.0 };
        sum_high = if a + b > 1.05 { sum_high + step } else { 0.0 };
        if both_high > 1.0 + 1e-9 || sum_high > 0.5 + 1e-9 {
            return Some(format!("both decks keep their lows up together (out {a:.2}, in {b:.2} at beat {t:.2})"));
        }
        t += step;
    }
    None
}

/// Convenience: compile the plan and run the low-EQ validator on the result. Only styles
/// whose compiled lanes actually overlap both lows are checked — one-shot cuts and fades
/// (echo_out, brake, cut, selector, drop_swap) never hold two lows up together.
pub fn compiled_low_violation(plan: &TransitionPlan, r: &ResolvedPlan, to: &Analysis) -> Option<String> {
    if !matches!(r.style, Style::Blend | Style::BassSwap | Style::FilterSweep | Style::Custom) {
        return None;
    }
    let c = compile(0, plan, r, to, 0, 1);
    low_eq_violation(&c)
}

fn dedup_gates(gates: &mut Vec<GateEvent>) {
    let mut seen: Vec<GateEvent> = Vec::new();
    gates.retain(|g| {
        if seen.iter().any(|s| s == g) {
            false
        } else {
            seen.push(g.clone());
            true
        }
    });
}

fn dedup_warnings(warnings: &mut Vec<String>) {
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    warnings.retain(|w| seen.insert(w.clone()));
}

/// Resolve with guardrails AND enforce the low-EQ validator: AI/auto plans with conflicting
/// low lanes get those automation overrides stripped, or fall back to echo_out if the style
/// itself holds both lows up; human plans only get a warning. Pure — `Core::plan_transition`
/// delegates here so the whole plan check is unit-testable.
pub fn resolve_checked(plan: &mut TransitionPlan, from: &Analysis, to: &Analysis, master_bpm: f64, gate: &GateCtx) -> ResolvedPlan {
    let mut resolved = resolve_with(plan, from, to, master_bpm, gate);
    if let Some(detail) = compiled_low_violation(plan, &resolved, to) {
        if gate.human {
            resolved.gates.push(GateEvent { gate: "low_eq", detail: format!("{detail} (kept: human edit)"), fallback: String::new(), auto_corrected: false });
            resolved.warnings.push(format!("low EQ clash: {detail}"));
        } else {
            plan.automation.retain(|l| !matches!(l.param.as_str(), "out.eq_low" | "in.eq_low" | "out.low" | "in.low" | "from.eq_low" | "to.eq_low" | "from.low" | "to.low"));
            let mut r2 = resolve_with(plan, from, to, master_bpm, gate);
            if compiled_low_violation(plan, &r2, to).is_some() {
                plan.style = Style::EchoOut;
                plan.bass_swap_bar = None;
                plan.automation.clear(); // no leftover custom lanes on a fallback cut (same as fallback())
                r2 = resolve_with(plan, from, to, master_bpm, gate);
                r2.gates.push(GateEvent { gate: "low_eq", detail: format!("{detail}; fell back to echo_out"), fallback: "echo_out".into(), auto_corrected: true });
            } else {
                r2.gates.push(GateEvent { gate: "low_eq", detail: format!("{detail}; removed conflicting low-EQ automation"), fallback: "default low-EQ swap".into(), auto_corrected: true });
            }
            // r2 came from re-resolving the sanitized plan, so its gates/warnings already carry
            // the informational notes (vocal_unknown, tempo_stretch, placement warnings) — do
            // not append the first pass's copies on top (no duplicates in MCP/UI output)
            resolved = r2;
        }
    }
    dedup_gates(&mut resolved.gates);
    dedup_warnings(&mut resolved.warnings);
    resolved
}

// ---------------------------------------------------------------- scoring

/// Scoring weights `[bpm, key, spectral/mid clearance, structural]`.
/// `FilterSweep` is beat-matched, so it carries the blend BPM weight. `EchoOut` is
/// structurally scored as a hard exit by default, and with the Open-Format family it takes
/// the Open-Format weights (the same low-BPM-priority row as `Brake`).
fn style_weights(style: Style, family: StyleFamily) -> [f32; 4] {
    match style {
        Style::Blend | Style::BassSwap => [0.30, 0.30, 0.25, 0.15],
        Style::FilterSweep => [0.30, 0.25, 0.25, 0.20],
        Style::EchoOut if family == StyleFamily::OpenFormat => [0.10, 0.15, 0.25, 0.50],
        Style::Cut | Style::EchoOut => [0.15, 0.10, 0.15, 0.60],
        Style::Brake => [0.10, 0.15, 0.25, 0.50],
        Style::Selector => [0.00, 0.20, 0.10, 0.70],
        Style::DropSwap => [0.25, 0.15, 0.10, 0.50],
        Style::Custom => [0.25, 0.25, 0.25, 0.25],
    }
}

/// End of the first drop section (what a Quick-Cut listener hears as the first hook/drop),
/// in bars. None when the track has no detected drop.
pub fn first_drop_end(a: &Analysis) -> Option<f64> {
    let d = first_drop(a)?;
    a.sections
        .iter()
        .find(|s| s.kind == "drop" && s.start_bar as f64 <= d + 0.01 && d < s.end_bar as f64)
        .or_else(|| a.sections.iter().find(|s| s.kind == "drop" && s.start_bar >= 4))
        .map(|s| s.end_bar as f64)
}

/// End bar of a long (>8-bar) sparse intro, when the incoming track starts with one.
pub fn long_sparse_intro_end(a: &Analysis) -> Option<f64> {
    let first = a.sections.first()?;
    (first.kind == "intro" && first.start_bar == 0 && first.end_bar > 8).then_some(first.end_bar as f64)
}

/// Count the overlap bars where both tracks have dense midrange (`bar_mid > 0.5`).
fn dense_mid_overlap_bars(fa: &Analysis, ta: &Analysis, mix_out: f64, mix_in: f64, length: f64) -> usize {
    let bars = length.ceil().max(0.0) as usize;
    let mo = mix_out.floor().max(0.0) as usize;
    let mi = mix_in.floor().max(0.0) as usize;
    (0..bars)
        .filter(|k| {
            fa.bar_mid.get(mo + k).copied().unwrap_or(0.0) > 0.5
                && ta.bar_mid.get(mi + k).copied().unwrap_or(0.0) > 0.5
        })
        .count()
}

/// Nearest anchored phrase boundary (`phrase_anchor + 8k`) to `bar`, clamped into `[min_bar, max_bar]`.
fn anchored_near(a: &Analysis, bar: f64, min_bar: f64, max_bar: f64) -> Option<f64> {
    if max_bar < min_bar {
        return None;
    }
    let anchor = (a.phrase_anchor % 8) as f64;
    let k0 = ((min_bar - anchor) / 8.0).ceil().max(0.0) as i64;
    let k1 = ((max_bar - anchor) / 8.0).floor() as i64;
    if k1 < k0 {
        return None;
    }
    let k = ((bar - anchor) / 8.0).round() as i64;
    Some(anchor + 8.0 * k.clamp(k0, k1) as f64)
}

fn mean_bar(v: &[f32], from: f64, n: f64) -> Option<f32> {
    if v.is_empty() || n <= 0.0 {
        return None;
    }
    let s = from.max(0.0) as usize;
    let e = ((from.max(0.0) + n).ceil() as usize).min(v.len());
    (e > s).then(|| v[s..e].iter().sum::<f32>() / (e - s) as f32)
}

/// Bar-resolution drop positions (f64 bars): bar-resolution onsets first, else the 8-bar
/// sections refined by `landing`.
fn drop_bars(a: &Analysis) -> Vec<f64> {
    let onsets: Vec<f64> = crate::analysis::drop_onsets(a).into_iter().map(|d| d as f64).filter(|d| *d >= 4.0).collect();
    if !onsets.is_empty() {
        return onsets;
    }
    a.sections.iter().filter(|s| s.kind == "drop" && s.start_bar >= 4).map(|s| landing(a, s.start_bar as f64)).collect()
}

/// Anchored phrase boundaries (`phrase_anchor + 8k`) inside `[from, to]`.
fn anchored_boundaries(a: &Analysis, from: f64, to: f64) -> Vec<f64> {
    let anchor = (a.phrase_anchor % 8) as f64;
    let mut out = Vec::new();
    if to < from {
        return out;
    }
    let mut p = anchor + 8.0 * ((from - anchor) / 8.0).ceil().max(0.0);
    while p <= to + 1e-9 {
        out.push(p);
        p += 8.0;
    }
    out
}

/// Score a resolved plan (higher = better). Shared by `score_style` (default placement) and
/// `choose_plan` (candidate cue pairs).
pub fn score_resolved(
    plan: &TransitionPlan,
    r: &ResolvedPlan,
    from: &Track,
    to: &Track,
    fa: &Analysis,
    ta: &Analysis,
    master_bpm: f64,
    va: &VocalState,
    vb: &VocalState,
    recent_styles: &[Style],
    recent_fx: &[FxKind],
) -> f32 {
    score_resolved_in(StyleFamily::Auto, plan, r, from, to, fa, ta, master_bpm, va, vb, recent_styles, recent_fx)
}

#[allow(clippy::too_many_arguments)]
fn score_resolved_in(
    family: StyleFamily,
    _plan: &TransitionPlan,
    r: &ResolvedPlan,
    from: &Track,
    to: &Track,
    fa: &Analysis,
    ta: &Analysis,
    master_bpm: f64,
    va: &VocalState,
    vb: &VocalState,
    recent_styles: &[Style],
    recent_fx: &[FxKind],
) -> f32 {
    let style = r.style;
    let delta = effective_delta(master_bpm, ta.bpm);
    let (_, synced) = sync_rate(master_bpm, ta.bpm);
    let s_bpm: f32 = if style.beatmatched() {
        if !synced { 0.0 } else { ((1.0 - (delta / 0.08).powi(2)).clamp(0.0, 1.0)) as f32 }
    } else {
        1.0
    };
    let kd = key_distance(&fa.camelot, &ta.camelot);
    let s_key = if kd <= 1 { 1.0 } else if kd <= 2 { 0.75 } else { 0.15 };
    let n = r.length_bars.ceil().clamp(1.0, 16.0);
    let ma = mean_bar(&fa.bar_mid, r.mix_out_bar, n);
    let mb = mean_bar(&ta.bar_mid, r.mix_in_bar, n);
    let s_spec = match (ma, mb) {
        (Some(a), Some(b)) => (1.0 - a.min(b)).clamp(0.0, 1.0),
        _ => 0.6,
    };
    let both_drops = !drop_bars(fa).is_empty() && !drop_bars(ta).is_empty();
    let s_struct = match style {
        Style::Blend | Style::BassSwap => if r.drop_at_bar.is_some() { 1.0 } else if r.bass_swap_bar.is_some() { 0.8 } else { 0.5 },
        Style::FilterSweep => if r.drop_at_bar.is_some() { 0.95 } else { 0.5 },
        Style::Cut | Style::EchoOut => if both_drops { 1.0 } else { 0.5 },
        Style::Brake => if !synced || !from.genre.eq_ignore_ascii_case(&to.genre) { 1.0 } else { 0.5 },
        Style::Selector => 1.0 - ((from.energy.unwrap_or(5.0) - to.energy.unwrap_or(5.0)).abs() / 10.0).clamp(0.0, 1.0),
        Style::DropSwap => if both_drops { if buildups(fa).is_empty() { 0.75 } else { 1.0 } } else { 0.1 },
        Style::Custom => 0.4,
    };
    let w = style_weights(style, family);
    let mut score = w[0] * s_bpm + w[1] * s_key + w[2] * s_spec + w[3] * s_struct;
    // placement shaping (small, soft): anchored-phrase exits are preferred; very early
    // exits are mildly discouraged (never blocked)
    if matches!(style, Style::Blend | Style::BassSwap | Style::FilterSweep) {
        let anchor = (fa.phrase_anchor % 8) as f64;
        let k = (r.mix_out_bar - anchor) / 8.0;
        if (k - k.round()).abs() < 1e-6 {
            score += 0.02;
        }
        if r.mix_out_bar < MIN_PLAY_BARS {
            score -= 0.05;
        }
    }
    // unknown vocals: soft penalty when both overlap windows are dense in the mids
    let dense = |m: Option<f32>| m.is_some_and(|x| x > 0.5);
    if (!va.is_known() || !vb.is_known()) && dense(ma) && dense(mb) {
        score -= 0.15;
    }
    // sudden peak moves are a valid DJ choice: tiny bonus for hard-hitting styles on an energy lift
    let de = to.energy.unwrap_or(5.0) - from.energy.unwrap_or(5.0);
    if de >= 1.5 && matches!(style, Style::BassSwap | Style::Cut | Style::DropSwap) {
        score += 0.05;
    }
    // Quick-Cut pacing: favor exiting right after the first drop/hook and penalize cutting
    // into a long (>8-bar) sparse intro on the incoming track.
    if family == StyleFamily::QuickCut && matches!(style, Style::Cut | Style::EchoOut | Style::Brake) {
        if let Some(end) = first_drop_end(fa) {
            if (r.mix_out_bar - end).abs() < 1.0 {
                score += 0.20;
            } else if r.mix_out_bar > end + 16.0 {
                score -= 0.03;
            }
        }
        if let Some(intro_end) = long_sparse_intro_end(ta) {
            if r.mix_in_bar + 0.25 < intro_end {
                score -= 0.25;
            }
        }
    }
    // soft cooldown: only high-impact styles repeating in the last 3 (blend/bass_swap/selector never)
    if style.high_impact() && recent_styles.iter().rev().take(3).any(|s| *s == style) {
        score -= 0.25;
    }
    // default echo repeating on blends: tiny nudge to vary the exit
    if matches!(style, Style::Blend | Style::BassSwap) && recent_fx.len() >= 2 && recent_fx[recent_fx.len() - 1] == FxKind::Echo && recent_fx[recent_fx.len() - 2] == FxKind::Echo {
        score -= 0.05;
    }
    score
}

/// Score how well `style` fits this pair with the default placement (higher = better). Hard
/// gates still apply through `resolve_with`; a style the gates rerouted for these tracks is
/// not available as itself (returns a very low score).
#[allow(clippy::too_many_arguments)]
pub fn score_style(
    style: Style,
    from: &Track,
    to: &Track,
    fa: &Analysis,
    ta: &Analysis,
    master_bpm: f64,
    va: &VocalState,
    vb: &VocalState,
    recent_styles: &[Style],
    recent_fx: &[FxKind],
) -> f32 {
    score_style_in(StyleFamily::Auto, style, from, to, fa, ta, master_bpm, va, vb, recent_styles, recent_fx)
}

#[allow(clippy::too_many_arguments)]
fn score_style_in(
    family: StyleFamily,
    style: Style,
    from: &Track,
    to: &Track,
    fa: &Analysis,
    ta: &Analysis,
    master_bpm: f64,
    va: &VocalState,
    vb: &VocalState,
    recent_styles: &[Style],
    recent_fx: &[FxKind],
) -> f32 {
    let gate = GateCtx { vocal_from: va.clone(), vocal_to: vb.clone(), human: false };
    let p = auto_plan(from, to, style);
    let r = resolve_with(&p, fa, ta, master_bpm, &gate);
    if r.style != style {
        return f32::MIN / 4.0;
    }
    score_resolved_in(family, &p, &r, from, to, fa, ta, master_bpm, va, vb, recent_styles, recent_fx)
}

/// Candidate placements for a style: the default placement plus anchored-phrase / drop cue
/// pairs around it (builds landing on the incoming drop, exits on phrase boundaries, aligned
/// drop pairs for drop_swap). Kept intentionally small (≤ 24 per style).
fn candidate_plans(family: StyleFamily, style: Style, from: &Track, to: &Track, fa: &Analysis, ta: &Analysis, master_bpm: f64) -> Vec<TransitionPlan> {
    let base = auto_plan(from, to, style);
    let mut out = vec![base.clone()];
    if style == Style::Selector || style == Style::Custom {
        return out;
    }
    let gate = GateCtx::default();
    let r0 = resolve_with(&base, fa, ta, master_bpm, &gate);
    let from_bars = fa.bars as f64;
    let to_bars = ta.bars as f64;
    match style {
        Style::Blend | Style::BassSwap | Style::FilterSweep => {
            let len = r0.length_bars;
            let tail = tail_bars(style, len);
            let mut ins: Vec<(f64, Option<f64>)> = vec![(r0.mix_in_bar, None)];
            for d in drop_bars(ta) {
                for s in [len - tail, 8.0, 16.0] {
                    if s >= 1.0 && d >= s && d <= to_bars - 0.25 {
                        let mi = d - s;
                        let swap = (d - mi > 0.0 && d - mi <= len + 1e-9).then_some(d - mi);
                        if !ins.iter().any(|(m, sw)| (m - mi).abs() < 1e-6 && *sw == swap) {
                            ins.push((mi, swap));
                        }
                    }
                }
            }
            let mut outs: Vec<f64> = vec![r0.mix_out_bar];
            let lo = (r0.mix_out_bar - 16.0).max(0.0);
            let hi = (r0.mix_out_bar + 16.0).min((from_bars - len).max(0.0));
            outs.extend(anchored_boundaries(fa, lo, hi).into_iter().filter(|b| *b + len <= from_bars + 1e-9));
            for d in drop_bars(fa) {
                if (d - r0.mix_out_bar).abs() <= 16.0 && d + len <= from_bars + 1e-9 {
                    outs.push(d);
                }
            }
            outs.sort_by(|a, b| a.total_cmp(b));
            outs.dedup_by(|a, b| (*a - *b).abs() < 1e-6);
            'outer: for (mi, swap) in ins {
                for &mo in &outs {
                    if out.len() >= 24 {
                        break 'outer;
                    }
                    let mut p = base.clone();
                    p.mix_in_bar = Some(mi);
                    p.mix_out_bar = Some(mo);
                    if let Some(sw) = swap {
                        p.bass_swap_bar = Some(sw);
                    }
                    out.push(p);
                }
            }
        }
        Style::Cut | Style::EchoOut | Style::Brake => {
            let len = r0.length_bars;
            let mut outs: Vec<f64> = vec![r0.mix_out_bar];
            let lo = (r0.mix_out_bar - 16.0).max(0.0);
            let hi = (r0.mix_out_bar + 16.0).min((from_bars - len).max(0.0));
            outs.extend(anchored_boundaries(fa, lo, hi).into_iter().filter(|b| *b + len <= from_bars + 1e-9));
            if family == StyleFamily::QuickCut {
                // Quick-Cut exits right after the first drop/hook (~60–90 s) instead of the
                // default second-drop handoff; include that cue and its nearby phrase boundaries.
                if let Some(end) = first_drop_end(fa) {
                    if end + len <= from_bars + 1e-9 {
                        outs.push(end);
                    }
                    let qlo = (end - 8.0).max(0.0);
                    let qhi = (end + 8.0).min((from_bars - len).max(0.0));
                    outs.extend(anchored_boundaries(fa, qlo, qhi).into_iter().filter(|b| *b + len <= from_bars + 1e-9));
                }
            }
            outs.sort_by(|a, b| a.total_cmp(b));
            outs.dedup_by(|a, b| (*a - *b).abs() < 1e-6);
            for mo in outs {
                if out.len() >= 24 {
                    break;
                }
                let mut p = base.clone();
                p.mix_out_bar = Some(mo);
                p.mix_in_bar = Some(r0.mix_in_bar);
                if family == StyleFamily::QuickCut {
                    // Enter on the incoming drop (never inside a long sparse intro).
                    if let Some(d) = first_drop(ta) {
                        p.mix_in_bar = Some(d);
                    }
                }
                out.push(p);
            }
        }
        Style::DropSwap => {
            let da = drop_bars(fa);
            let db = drop_bars(ta);
            for i in 0..da.len().min(db.len()).min(3) {
                if da[i] < MIN_PLAY_BARS {
                    continue;
                }
                let mut p = base.clone();
                p.mix_out_bar = Some(da[i]);
                p.mix_in_bar = Some(db[i]);
                out.push(p);
            }
        }
        _ => {}
    }
    out
}

/// Choose the style AND cue pair `(mix_out_bar, mix_in_bar, bass_swap)` for a pair of tracks:
/// generates candidate placements per viable style and scores them with the same soft model
/// (gates still decide what is allowed). Non-auto families only consider their own styles and
/// fall back to the full scorer when every one of them is gated out.
#[allow(clippy::too_many_arguments)]
pub fn choose_plan(
    family: StyleFamily,
    from: &Track,
    to: &Track,
    fa: &Analysis,
    ta: &Analysis,
    master_bpm: f64,
    va: &VocalState,
    vb: &VocalState,
    recent_styles: &[Style],
    recent_fx: &[FxKind],
) -> TransitionPlan {
    let gate = GateCtx { vocal_from: va.clone(), vocal_to: vb.clone(), human: false };
    let base_style = auto_style(from, to, fa, ta, master_bpm);
    let evaluate = |styles: &[Style]| -> Option<(TransitionPlan, f32)> {
        let mut order: Vec<Style> = styles.to_vec();
        // classic auto_style preference first so exact ties keep today's pick
        if let Some(pos) = order.iter().position(|s| *s == base_style) {
            let s = order.remove(pos);
            order.insert(0, s);
        }
        let mut best: Option<(TransitionPlan, f32)> = None;
        for style in order {
            if score_style_in(family, style, from, to, fa, ta, master_bpm, va, vb, recent_styles, recent_fx) <= f32::MIN / 8.0 {
                continue;
            }
            for cand in candidate_plans(family, style, from, to, fa, ta, master_bpm) {
                let is_base = cand.mix_in_bar.is_none() && cand.mix_out_bar.is_none() && cand.bass_swap_bar.is_none();
                let r = resolve_with(&cand, fa, ta, master_bpm, &gate);
                if r.style != style {
                    continue;
                }
                let mut sc = score_resolved_in(family, &cand, &r, from, to, fa, ta, master_bpm, va, vb, recent_styles, recent_fx);
                if !is_base {
                    sc -= 0.0005; // ties keep the default placement
                }
                if best.as_ref().is_none_or(|(_, b)| sc > b + 1e-6) {
                    best = Some((cand, sc));
                }
            }
        }
        best
    };
    let all = [Style::Blend, Style::BassSwap, Style::FilterSweep, Style::Cut, Style::EchoOut, Style::Brake, Style::DropSwap, Style::Selector];
    let primary: &[Style] = if family == StyleFamily::Auto { &all } else { family.styles() };
    let pick = evaluate(primary).or_else(|| if family == StyleFamily::Auto || family == StyleFamily::Selector { None } else { evaluate(&all) });
    match pick {
        Some((mut p, _)) => {
            p.source = "auto".into();
            p
        }
        None => auto_plan(from, to, Style::Selector),
    }
}

/// Pick the style for a pair using the soft scorer, seeded by the classic `auto_style`
/// (ties keep the classic pick). Never blocks peak-time moves; soft penalties only.
#[allow(clippy::too_many_arguments)]
pub fn auto_style_scored(
    from: &Track,
    to: &Track,
    fa: &Analysis,
    ta: &Analysis,
    master_bpm: f64,
    va: &VocalState,
    vb: &VocalState,
    recent_styles: &[Style],
    recent_fx: &[FxKind],
) -> Style {
    let base = auto_style(from, to, fa, ta, master_bpm);
    let mut best = (base, score_style(base, from, to, fa, ta, master_bpm, va, vb, recent_styles, recent_fx));
    for s in [Style::Blend, Style::BassSwap, Style::FilterSweep, Style::EchoOut, Style::Cut, Style::Brake, Style::DropSwap, Style::Selector] {
        if s == base {
            continue;
        }
        let sc = score_style(s, from, to, fa, ta, master_bpm, va, vb, recent_styles, recent_fx);
        if sc > best.1 + 1e-6 {
            best = (s, sc);
        }
    }
    best.0
}

/// Pick the style for a pair under a set-level preference. Non-auto families only consider
/// their own styles (picked by the same soft scorer); if the hard gates rule all of them out
/// (e.g. Hypnotic across a big tempo gap) it falls back to the full auto scorer, never deadlocks.
#[allow(clippy::too_many_arguments)]
pub fn auto_style_for(
    family: StyleFamily,
    from: &Track,
    to: &Track,
    fa: &Analysis,
    ta: &Analysis,
    master_bpm: f64,
    va: &VocalState,
    vb: &VocalState,
    recent_styles: &[Style],
    recent_fx: &[FxKind],
) -> Style {
    choose_plan(family, from, to, fa, ta, master_bpm, va, vb, recent_styles, recent_fx).style
}

pub fn auto_plan(from: &Track, to: &Track, style: Style) -> TransitionPlan {
    TransitionPlan {
        from_track_id: from.id,
        to_track_id: to.id,
        style,
        length_bars: None,
        mix_out_bar: None,
        mix_in_bar: None,
        bass_swap_bar: None,
        automation: vec![],
        notes: format!("auto: phrase-aligned {}", style.name().replace('_', " ")),
        source: "auto".into(), fx: None, vocal_carry: None, key_shift: None, vocal_out: false,
    }
}

/// Incoming playback rate to match `master_bpm`, folding half/double tempos.
pub fn sync_rate(master_bpm: f64, to_bpm: f64) -> (f64, bool) {
    if master_bpm <= 0.0 || to_bpm <= 0.0 {
        return (1.0, false);
    }
    let mut tb = to_bpm;
    while master_bpm / tb > 1.5 {
        tb *= 2.0;
    }
    while master_bpm / tb < 0.75 {
        tb /= 2.0;
    }
    let r = master_bpm / tb;
    let range = sync_range();
    if ((1.0 - range)..=(1.0 + range)).contains(&r) {
        (r, true)
    } else {
        (1.0, false)
    }
}

/// Default `Selector` tail fade, in seconds (independent of tempo / drift).
pub const SELECTOR_FADE_SEC: f64 = 2.5;
/// Sanity floor for early mix-outs (in bars from the track start, ≈ 15 s at 128 BPM).
/// Waddle's default handoff is the real floor (~1.5–2.5 min per track); this only stops
/// absurd 1–2 bar hops while leaving short edits and peak-time cuts free. DropSwap is exempt.
pub const MIN_PLAY_BARS: f64 = 8.0;

/// Tempo gap between outgoing and incoming after half/double folding, as a fraction
/// (0.06 = 6%). Used for the soft stretch penalty / notes; the engine sync range (±8%)
/// stays the only hard limit.
pub fn effective_delta(master_bpm: f64, to_bpm: f64) -> f64 {
    if master_bpm <= 0.0 || to_bpm <= 0.0 {
        return 1.0;
    }
    let mut tb = to_bpm;
    while master_bpm / tb > 1.5 {
        tb *= 2.0;
    }
    while master_bpm / tb < 0.75 {
        tb *= 0.5;
    }
    ((master_bpm - tb) / master_bpm).abs()
}

pub fn resolve(plan: &TransitionPlan, from: &Analysis, to: &Analysis, master_bpm: f64) -> ResolvedPlan {
    resolve_with(plan, from, to, master_bpm, &GateCtx::default())
}

fn fallback(plan: &TransitionPlan, style: Style, from: &Analysis, to: &Analysis, master_bpm: f64, gate: &GateCtx, ev: GateEvent) -> ResolvedPlan {
    let mut p2 = plan.clone();
    p2.style = style;
    p2.bass_swap_bar = None;
    if p2.source != "user" {
        p2.automation.clear();
    }
    let mut r = resolve_with(&p2, from, to, master_bpm, gate);
    r.gates.insert(0, ev);
    r
}

/// Resolve a plan with guardrails. `gate` carries vocal knowledge (and whether a human
/// hand-edited the plan — then quality gates only warn, they never rewrite).
pub fn resolve_with(plan: &TransitionPlan, from: &Analysis, to: &Analysis, master_bpm: f64, gate: &GateCtx) -> ResolvedPlan {
    if plan.style == Style::Selector {
        return resolve_selector(plan, from, to, master_bpm);
    }
    let mut warnings = Vec::new();
    let mut gates: Vec<GateEvent> = Vec::new();
    let mut style = plan.style;

    let (rate, synced) = sync_rate(master_bpm, to.bpm);

    // ---- drifting grid: beat-matched styles fall back to selector (full play, no beat-match:
    // organic/live tracks shouldn't get a tempo-synced echo wash). An unsynced drop_swap has no
    // overlap to drift and stays a clean hard cut at native tempo.
    let drifting = from.bpm_stability == crate::analysis::BpmStability::Drifting || to.bpm_stability == crate::analysis::BpmStability::Drifting;
    let drifting_beatmatch = style.beatmatched() && drifting && (style != Style::DropSwap || synced);
    if drifting_beatmatch {
        let bad = if to.bpm_stability == crate::analysis::BpmStability::Drifting { to } else { from };
        let ev = GateEvent {
            gate: "drifting",
            detail: format!("tempo grid is drifting (grid fit {:.2}) — {} can't be beat-matched; routed to selector (full play, no time-stretch)", bad.grid_fit, style.name()),
            fallback: "selector".into(),
            auto_corrected: true,
        };
        if !gate.human {
            return fallback(plan, Style::Selector, from, to, master_bpm, gate, ev);
        }
        gates.push(GateEvent {
            gate: "drifting",
            detail: format!("tempo grid is drifting (grid fit {:.2}) — {} kept (human edit; beat-match may drift)", bad.grid_fit, style.name()),
            fallback: String::new(),
            auto_corrected: false,
        });
    }

    if !synced && matches!(style, Style::Blend | Style::BassSwap | Style::FilterSweep) {
        let ev = GateEvent {
            gate: "tempo",
            detail: format!("tempo gap too large to beat-match ({:.1} → {:.1} BPM, sync range ±{:.0}%); switched to echo_out", master_bpm, to.bpm, sync_range() * 100.0),
            fallback: "echo_out".into(),
            auto_corrected: true,
        };
        if !gate.human {
            return fallback(plan, Style::EchoOut, from, to, master_bpm, gate, ev);
        }
        // physically impossible to beat-match across the gap: still falls back, reported as a correction
        warnings.push(ev.detail.clone());
        gates.push(ev);
        style = Style::EchoOut;
    }

    let delta = effective_delta(master_bpm, to.bpm);
    if style.beatmatched() && synced && delta > 0.05 {
        gates.push(GateEvent {
            gate: "tempo_stretch",
            detail: format!("{:.1}% tempo stretch (inside the ±{:.0}% sync range: allowed, soft-penalized)", delta * 100.0, sync_range() * 100.0),
            fallback: String::new(),
            auto_corrected: false,
        });
    }

    // ---- DropSwap: cut A on its drop downbeat, B starts on its own drop downbeat
    if style == Style::DropSwap {
        let from_bars = from.bars as f64;
        let to_bars = to.bars as f64;
        match (first_drop(from), first_drop(to)) {
            (Some(da), Some(db)) if da >= MIN_PLAY_BARS => {
                let length = plan.length_bars.unwrap_or(0.25).clamp(0.25, 2.0);
                let mut mix_in = plan.mix_in_bar.unwrap_or(db);
                let mut mix_out = plan.mix_out_bar.unwrap_or(da);
                if mix_out + length > from_bars {
                    mix_out = (from_bars - length).max(0.0);
                    warnings.push(format!("mix_out_bar moved to {mix_out} so the transition finishes before the outgoing track ends"));
                }
                if mix_in < 0.0 || mix_in > to_bars - length {
                    mix_in = db.clamp(0.0, (to_bars - length).max(0.0));
                    warnings.push("mix_in_bar out of range; using the drop".into());
                }
                if !synced {
                    warnings.push(format!("drop_swap across a {:.1}% tempo gap: clean hard cut, no beat-match (no overlap to drift)", delta * 100.0));
                    gates.push(GateEvent {
                        gate: "unsynced_drop_swap",
                        detail: format!("drop_swap unsynced ({:.1}% tempo gap): hard cut, incoming at original tempo", delta * 100.0),
                        fallback: String::new(),
                        auto_corrected: false,
                    });
                }
                return ResolvedPlan {
                    style,
                    mix_out_bar: mix_out,
                    mix_in_bar: mix_in,
                    length_bars: length,
                    // beyond ±8% drop_swap is a clean unsynced cut at the incoming's native tempo
                    incoming_rate: if synced { rate } else { 1.0 },
                    tempo_synced: synced,
                    master_bpm,
                    bass_swap_bar: None,
                    drop_at_bar: None,
                    vocal_carry: false,
                    key_shift: 0,
                    hook_loop_sec: None,
                    warnings,
                    gates,
                };
            }
            _ => {
                // no drop to cut on: drop_swap cannot be placed at all, so it always falls back
                let ev = GateEvent { gate: "drop_missing", detail: "drop_swap needs a detected drop on both tracks; fell back to echo_out".into(), fallback: "echo_out".into(), auto_corrected: true };
                return fallback(plan, Style::EchoOut, from, to, master_bpm, gate, ev);
            }
        }
    }

    let mut length = plan.length_bars.unwrap_or_else(|| style.default_bars()).max(0.25);
    let from_bars = from.bars as f64;
    let to_bars = to.bars as f64;
    if length > to_bars * 0.5 {
        length = (to_bars * 0.5).max(0.25);
        warnings.push("length clamped to half the incoming track".into());
    }
    let mut mix_in = plan.mix_in_bar.unwrap_or(to.mix_in_bar as f64);
    let mut bass_swap_bar = None;
    let mut drop_at_bar = None;
    // Explicit cues on AI/auto plans snap to the track's drop-anchored phrase grid
    // (`phrase_anchor + 8k`); human edits keep their cue with a warning.
    let mut off_phrase_changes: Vec<(&'static str, f64, f64)> = Vec::new();
    if let Some(b) = plan.mix_in_bar {
        if let Some(s) = anchored_near(to, b, 0.0, (to_bars - length).max(0.0)) {
            if (s - b).abs() > 1e-6 {
                off_phrase_changes.push(("mix_in_bar", b, s));
                if !gate.human {
                    mix_in = s;
                }
            }
        }
    }
    // phrasing (how pros mix EDM): the incoming track's build plays under the outgoing track's
    // drop, its own drop lands where the outgoing drop ends, the bass swapping on that downbeat,
    // and the outgoing track rings out for a few bars over it
    let blends = matches!(style, Style::Blend | Style::BassSwap | Style::FilterSweep);
    let tail = tail_bars(style, length);
    if blends && plan.mix_in_bar.is_none() {
        if let Some(d) = first_drop(to) {
            let s = plan.bass_swap_bar.unwrap_or(length - tail);
            if d >= s {
                mix_in = d - s;
            } else if d >= 8.0 && plan.length_bars.is_none() {
                length = d + tail; // a short intro: a shorter build, still landing on the drop
                mix_in = 0.0;
            }
            if d >= mix_in && d - mix_in <= length + 1e-9 {
                drop_at_bar = Some(d - mix_in);
            }
        }
    } else if blends {
        // a given start: if a drop comes in during the blend, swap the bass on it
        if let Some(d) = next_drop(to, mix_in - 0.25) {
            if d - mix_in <= length + 1e-9 && d - mix_in >= 1.0 {
                drop_at_bar = Some(d - mix_in);
            }
        }
    }
    if !blends && plan.mix_in_bar.is_none() && style != Style::Custom {
        // brake / echo out / cut: nothing to blend, so the new track slams in on its drop
        if let Some(d) = first_drop(to) {
            mix_in = d;
            drop_at_bar = Some(if style == Style::Brake { length } else { 0.0 });
        }
    }
    if blends && plan.bass_swap_bar.is_none() {
        bass_swap_bar = drop_at_bar.or(Some(length - tail_bars(style, length)));
    }
    // hand over where the outgoing track's drop ends, so the drops meet
    let swap_at = plan.bass_swap_bar.or(bass_swap_bar).unwrap_or(length);
    let default_mix_out = match handoff_bar(from) {
        Some(h) if h - swap_at >= 8.0 => h - swap_at,
        _ => from.mix_out_bar as f64,
    };
    let mut mix_out = match plan.mix_out_bar {
        Some(b) => {
            let mut b = b;
            if let Some(s) = anchored_near(from, b, 0.0, (from_bars - length).max(0.0)) {
                if (s - b).abs() > 1e-6 {
                    off_phrase_changes.push(("mix_out_bar", b, s));
                    if !gate.human {
                        b = s;
                    }
                }
            }
            if b < MIN_PLAY_BARS {
                // informational only: short edits and peak-time cuts are deliberate moves
                gates.push(GateEvent {
                    gate: "play_floor",
                    detail: format!("mix_out_bar {b} is very early (soft sanity floor {MIN_PLAY_BARS:.0} bars); kept"),
                    fallback: String::new(),
                    auto_corrected: false,
                });
            }
            b
        }
        None => default_mix_out,
    };
    if mix_out + length > from_bars {
        mix_out = (from_bars - length).max(0.0).floor();
        warnings.push(format!("mix_out_bar moved to {mix_out} so the transition finishes before the outgoing track ends"));
    }
    if mix_in < 0.0 || mix_in > to_bars - length {
        mix_in = 0.0;
        warnings.push("mix_in_bar out of range; using bar 0".into());
    }
    if !off_phrase_changes.is_empty() {
        let moved: Vec<String> = off_phrase_changes.iter().map(|(name, old, new)| format!("{name} {old:.2} -> {new:.0}")).collect();
        if gate.human {
            let detail = format!("{} off the drop-anchored phrase grid (kept: human edit)", moved.join(", "));
            warnings.push(detail.clone());
            gates.push(GateEvent { gate: "off_phrase", detail, fallback: String::new(), auto_corrected: false });
        } else {
            gates.push(GateEvent {
                gate: "off_phrase",
                detail: format!("snapped {} to the drop-anchored phrase grid (phrase_anchor + 8k)", moved.join(", ")),
                fallback: "phrase-aligned cues".into(),
                auto_corrected: true,
            });
        }
    }

    // ---- melodic clash gate (overlapping styles: blends + custom): key clash plus dense
    // midrange on both sides for > 4 bars
    let kd = key_distance(&from.camelot, &to.camelot);
    if (blends || style == Style::Custom) && kd > 2 {
        let dense = dense_mid_overlap_bars(from, to, mix_out, mix_in, length);
        if dense > 4 {
            if !gate.human {
                // Shorten the overlap to 4 bars (at most) so at most 4 bars can still clash;
                // other gates (e.g. vocal_clash) may still route the shortened plan to echo_out.
                let mut p2 = plan.clone();
                p2.length_bars = Some(4.0);
                p2.bass_swap_bar = None;
                let mut r2 = resolve_with(&p2, from, to, master_bpm, gate);
                let fb = if r2.style == Style::EchoOut { "echo_out".to_string() } else { format!("{:.0}-bar overlap", r2.length_bars) };
                let ev = GateEvent {
                    gate: "melodic_clash",
                    detail: format!("key clash (key_distance {kd}) with dense mids on both sides for {dense} of {length:.0} bars; shortened overlap to {:.0} bars", r2.length_bars),
                    fallback: fb,
                    auto_corrected: true,
                };
                r2.gates.insert(0, ev);
                return r2;
            }
            let detail = format!("key clash (key_distance {kd}) with dense mids on both sides for {dense} of {length:.0} bars (kept: human edit)");
            warnings.push(detail.clone());
            gates.push(GateEvent { gate: "melodic_clash", detail, fallback: String::new(), auto_corrected: false });
        }
    }

    // ---- vocal clash gate (blend styles): confirmed singing on both sides for > 2 bars
    if blends {
        let bars = length.ceil().max(1.0) as usize;
        let mut clash = 0usize;
        let mut known = 0usize;
        for k in 0..bars {
            let fb = (mix_out.floor() as usize).saturating_add(k);
            let tb = (mix_in.floor() as usize).saturating_add(k);
            match (gate.vocal_from.active_at(fb), gate.vocal_to.active_at(tb)) {
                (Some(a), Some(b)) => {
                    known += 1;
                    if a && b {
                        clash += 1;
                    }
                }
                _ => {}
            }
        }
        if known == bars && clash > 2 {
            if !gate.human {
                let ev = GateEvent {
                    gate: "vocal_clash",
                    detail: format!("both tracks sing for {clash} bars inside the {length:.0}-bar overlap; switched to echo_out"),
                    fallback: "echo_out".into(),
                    auto_corrected: true,
                };
                return fallback(plan, Style::EchoOut, from, to, master_bpm, gate, ev);
            }
            let detail = format!("both tracks sing for {clash} bars inside the {length:.0}-bar overlap (kept: human edit)");
            warnings.push(detail.clone());
            gates.push(GateEvent { gate: "vocal_clash", detail, fallback: String::new(), auto_corrected: false });
        } else if known < bars {
            gates.push(GateEvent {
                gate: "vocal_unknown",
                detail: "vocal activity isn't known for one of the tracks yet — overlap allowed; dense mid-band windows are soft-penalized in scoring".into(),
                fallback: String::new(),
                auto_corrected: false,
            });
        }
    }

    ResolvedPlan { style, mix_out_bar: mix_out, mix_in_bar: mix_in, length_bars: length, incoming_rate: rate, tempo_synced: synced, master_bpm, bass_swap_bar, drop_at_bar, vocal_carry: false, key_shift: 0, hook_loop_sec: None, warnings, gates }
}

/// `Selector`: play both tracks in full, no time-stretch, no beat-matching. Deck B enters at
/// full gain on its first downbeat while Deck A's tail fades over `SELECTOR_FADE_SEC`
/// seconds (converted to bars with the outgoing tempo so the real time stays constant).
fn resolve_selector(plan: &TransitionPlan, from: &Analysis, to: &Analysis, master_bpm: f64) -> ResolvedPlan {
    let from_bars = from.bars as f64;
    let to_bars = to.bars as f64;
    let mut warnings = Vec::new();
    let default_len = (SELECTOR_FADE_SEC * master_bpm.max(1.0) / 240.0).clamp(0.05, from_bars.max(0.05));
    let length = plan.length_bars.unwrap_or(default_len).clamp(0.05, from_bars.max(0.05));
    let mix_out = plan.mix_out_bar.unwrap_or((from_bars - length).max(0.0)).clamp(0.0, (from_bars - length).max(0.0));
    let mut mix_in = plan.mix_in_bar.unwrap_or(0.0).max(0.0);
    if mix_in > to_bars {
        mix_in = 0.0;
        warnings.push("mix_in_bar out of range; using bar 0".into());
    }
    ResolvedPlan {
        style: Style::Selector,
        mix_out_bar: mix_out,
        mix_in_bar: mix_in,
        length_bars: length,
        incoming_rate: 1.0,
        tempo_synced: false,
        master_bpm,
        bass_swap_bar: None,
        drop_at_bar: None,
        vocal_carry: false,
        key_shift: 0,
        hook_loop_sec: None,
        warnings,
        gates: Vec::new(),
    }
}

fn parse_target(s: &str, from_deck: usize, to_deck: usize) -> Option<(usize, Param)> {
    let (d, p) = s.split_once('.')?;
    let deck = match d {
        "out" | "from" | "outgoing" => from_deck,
        "in" | "to" | "incoming" => to_deck,
        _ => return None,
    };
    let param = match p {
        "volume" | "fader" => Param::Volume,
        "eq_low" | "low" => Param::EqLow,
        "eq_mid" | "mid" => Param::EqMid,
        "eq_high" | "high" => Param::EqHigh,
        "filter" => Param::Filter,
        "echo" => Param::Echo,
        "speed" => Param::Speed,
        _ => return None,
    };
    Some((deck, param))
}

pub fn valid_lane_param(s: &str) -> bool {
    parse_target(s, 0, 1).is_some()
}

/// Build engine automation. All lane points are emitted in beats.
pub fn compile(
    id: u64,
    plan: &TransitionPlan,
    r: &ResolvedPlan,
    to: &Analysis,
    from_deck: usize,
    to_deck: usize,
) -> CompiledTransition {
    let l = r.length_bars;
    let swap = plan.bass_swap_bar.or(r.bass_swap_bar).unwrap_or((l / 2.0).floor().max(0.25)).clamp(0.0, l);
    let beat = 0.25; // one beat in bars
    // the lows swap in a 1/8 beat that ends exactly on the swap bar (e.g. the drop's downbeat)
    let sw0 = (swap - beat / 8.0).max(0.0);
    let mut lanes: Vec<(&str, Vec<(f64, f32)>)> = Vec::new();
    match r.style {
        Style::Blend => {
            // both tracks really play together: the incoming build comes up under the
            // outgoing drop (lows cut, mids/highs tucked), the drops meet on the swap and
            // the outgoing rings out over the new drop
            let pre = swap.max(0.25);
            // comes up to -3 dB, so the overlap doesn't pile loudness on top of the drop
            let up = (4.0f64).min(pre / 2.0);
            let mut v = fade_in(0.0, up, 0.7);
            v.push((pre, 1.0));
            lanes.push(("in.volume", v));
            lanes.push(("in.eq_low", vec![(0.0, 0.0), (sw0, 0.0), (swap, 1.0)]));
            lanes.push(("in.eq_mid", vec![(0.0, if r.vocal_carry { 0.8 } else { 0.6 }), (pre, 1.0)]));
            lanes.push(("in.eq_high", vec![(0.0, 0.5), (pre, 1.0)]));
            lanes.push(("out.eq_low", vec![(sw0, 1.0), (swap, 0.0)]));
            lanes.push(("out.eq_mid", vec![((swap - 4.0).max(0.0), 1.0), (swap, 0.75), (l.max(swap + 0.01), 0.5)]));
            lanes.push(("out.eq_high", vec![(swap, 1.0), (l.max(swap + 0.01), 0.4)]));
            lanes.push(("out.volume", out_fade(swap, l)));
        }
        Style::BassSwap => {
            let up = (2.0f64).min(l / 4.0);
            let mut v = fade_in(0.0, up, 0.8);
            v.push((swap.max(up + 0.01), 1.0));
            lanes.push(("in.volume", v));
            lanes.push(("in.eq_low", vec![(0.0, 0.0), (sw0, 0.0), (swap, 1.0)]));
            lanes.push(("in.eq_mid", vec![(0.0, 0.55), (swap, 1.0)]));
            lanes.push(("in.eq_high", vec![(0.0, 0.5), (swap, 1.0)]));
            lanes.push(("out.eq_low", vec![(sw0, 1.0), (swap, 0.0)]));
            lanes.push(("out.eq_mid", vec![(swap, 1.0), (l, 0.35)]));
            lanes.push(("out.eq_high", vec![(swap, 1.0), (l, 0.3)]));
            lanes.push(("out.volume", out_fade(swap, l)));
        }
        Style::FilterSweep => {
            lanes.push(("out.filter", vec![(0.0, 0.0), (l, 0.85)]));
            lanes.push(("out.volume", fade_out(l * 0.6, l)));
            lanes.push(("in.filter", vec![(0.0, -0.85), (l, 0.0)]));
            lanes.push(("in.volume", fade_in(0.0, l * 0.4, 1.0)));
            lanes.push(("in.eq_low", vec![(0.0, 0.0), (sw0, 0.0), (swap, 1.0)]));
            lanes.push(("out.eq_low", vec![(sw0, 1.0), (swap, 0.0)]));
        }
        Style::EchoOut => {
            lanes.push(("out.echo", vec![(0.0, 1.0), (beat, 1.0), (beat + 0.01, 0.0)]));
            lanes.push(("out.volume", vec![(0.0, 1.0), (beat, 0.0)]));
            lanes.push(("in.volume", vec![(0.0, 1.0)]));
        }
        Style::Brake => {
            // outgoing slows to a stop over the transition; incoming runs muted and
            // un-mutes exactly at mix_in_bar when the brake finishes (see to_start below)
            lanes.push(("out.speed", vec![(0.0, 1.0), (l, 0.0)]));
            lanes.push(("out.volume", vec![(0.0, 1.0), (l * 0.85, 0.9), (l, 0.0)]));
            lanes.push(("in.volume", vec![(0.0, 0.0)]));
        }
        Style::Cut => {
            lanes.push(("out.volume", vec![(0.0, 0.0)]));
            lanes.push(("in.volume", vec![(0.0, 1.0)]));
        }
        Style::Custom => {
            lanes.push(("in.volume", vec![(0.0, 1.0)]));
        }
        Style::Selector => {
            // B enters at full level on its first downbeat (never fade in over its opening
            // transient); only a quiet / ambient intro gets an equal-power fade-in.
            if soft_intro(to) {
                let fi = l.min(1.0).max(0.05);
                lanes.push(("in.volume", fade_in(0.0, fi, 1.0)));
            } else {
                lanes.push(("in.volume", vec![(0.0, 1.0)]));
            }
            lanes.push(("out.volume", fade_out(0.0, l)));
        }
        Style::DropSwap => {
            // hard cut on A's drop downbeat; B lands on its own drop downbeat
            lanes.push(("out.volume", vec![(0.0, 0.0)]));
            lanes.push(("in.volume", vec![(0.0, 1.0)]));
        }
    }

    // vocal carry: the incoming build comes in without its vocals; on the swap the outgoing
    // track's music drops out but its vocal keeps singing over the new drop, then echoes away
    let carry = r.vocal_carry && matches!(r.style, Style::Blend | Style::BassSwap) && l - swap >= 2.0 && plan.automation.is_empty();
    let mut stem_lanes: Vec<(usize, usize, Lane)> = Vec::new();
    if carry {
        lanes.retain(|(n, _)| !matches!(*n, "out.eq_mid" | "out.eq_high" | "out.volume"));
        lanes.push(("out.volume", fade_out(l - 1.0, l)));
        let sl = |deck: usize, part: usize, pts: Vec<(f64, f32)>| (deck, part, Lane { deck, param: Param::Volume, points: pts.into_iter().map(|(b, v)| (b * 4.0, v)).collect() });
        // the outgoing music steps back on the swap and fades out under the new drop,
        // instead of leaving a hole if the drop takes a moment to hit
        let mut m = vec![(sw0, 1.0), (swap, 0.5)];
        m.extend(fade_out(swap, (swap + 2.0).min(l)).into_iter().skip(1).map(|(b, v)| (b, v * 0.5)));
        stem_lanes.push(sl(from_deck, 1, m));
        // one singer at a time: the carried vocal is gone before the new one comes in
        stem_lanes.push(sl(from_deck, 0, vec![(0.0, 1.0), (l - 0.5, 1.0), (l - 0.25, 0.0)]));
        stem_lanes.push(sl(to_deck, 0, vec![(0.0, 0.0), (l - 0.25, 0.0), (l, 1.0)]));
    } else if matches!(r.style, Style::Blend | Style::BassSwap | Style::FilterSweep) && plan.automation.is_empty() {
        // one singer at a time (once the songs are split into vocals / music): the new song
        // comes in without its vocals; on the swap the old vocal steps out and the new one
        // takes over, so the two never sing over each other
        let sl = |deck: usize, part: usize, pts: Vec<(f64, f32)>| (deck, part, Lane { deck, param: Param::Volume, points: pts.into_iter().map(|(b, v)| (b * 4.0, v)).collect() });
        let s = swap.max(beat);
        stem_lanes.push(sl(from_deck, 0, if plan.vocal_out { vec![(0.0, 1.0), (beat, 0.0)] } else { vec![(0.0, 1.0), (s - beat, 1.0), (s, 0.0)] }));
        stem_lanes.push(sl(to_deck, 0, vec![(0.0, 0.0), (s - beat / 2.0, 0.0), (s, 1.0)]));
    }

    let mut out: Vec<Lane> = Vec::new();
    for (name, pts) in lanes {
        if let Some((deck, param)) = parse_target(name, from_deck, to_deck) {
            out.push(Lane { deck, param, points: pts.into_iter().map(|(b, v)| (b * 4.0, v)).collect() });
        }
    }
    // explicit automation overrides lanes of the same target
    for spec in &plan.automation {
        if let Some((deck, param)) = parse_target(&spec.param, from_deck, to_deck) {
            out.retain(|x| !(x.deck == deck && x.param == param));
            let mut pts: Vec<(f64, f32)> = spec
                .points
                .iter()
                .map(|p| (p[0].clamp(0.0, l) * 4.0, (p[1] as f32).clamp(if param == Param::Filter { -1.0 } else { 0.0 }, 1.0)))
                .collect();
            pts.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
            out.push(Lane { deck, param, points: pts });
        }
    }

    // beat FX the transition fires by itself
    let deck_of = |d: &str| if matches!(d, "in" | "to" | "incoming") { to_deck } else { from_deck };
    let mut fx = Vec::new();
    let mut push = |deck: usize, bar: f64, kind: FxKind, beats: f32, level: f32, on: bool| {
        fx.push(FxEvent { beat: bar.clamp(0.0, l) * 4.0, deck, kind, beats, level, on, done: false });
    };
    match &plan.fx {
        Some(cues) => {
            for c in cues {
                let d = deck_of(&c.deck);
                let beats = c.beats.unwrap_or(match c.effect {
                    FxKind::Echo | FxKind::Delay | FxKind::PingPong | FxKind::Spiral => 0.75,
                    FxKind::Roll | FxKind::Trans => 0.5,
                    _ => 16.0,
                });
                let level = c.level.unwrap_or(0.6).clamp(0.0, 1.0);
                push(d, c.at_bar, c.effect, beats, level, true);
                if let Some(f) = c.for_bars {
                    push(d, c.at_bar + f, c.effect, beats, level, false);
                }
            }
        }
        None => {
            // default: the outgoing track echoes out over its last two bars
            if matches!(r.style, Style::Blend | Style::BassSwap) && l - swap >= 2.0 {
                push(from_deck, l - 2.0, FxKind::Echo, 0.75, 0.55, true);
                push(from_deck, l, FxKind::Echo, 0.75, 0.55, false);
            }
        }
    }
    fx.sort_by(|a, b| a.beat.partial_cmp(&b.beat).unwrap());

    CompiledTransition {
        id,
        from_deck,
        to_deck,
        trigger_beat: r.mix_out_bar * 4.0,
        to_start_sec: {
            let at = to.first_beat + r.mix_in_bar * 240.0 / to.bpm;
            if r.style == Style::Brake {
                // pre-roll so the incoming's mix_in_bar lands exactly when the brake ends
                let brake_secs = l * 240.0 / r.master_bpm.max(1.0);
                (at - brake_secs * r.incoming_rate).max(0.0)
            } else {
                at
            }
        },
        to_rate: r.incoming_rate,
        length_beats: l * 4.0,
        lanes: out,
        style: r.style.name().into(),
        keep_in: false,
        fx,
        synced: r.tempo_synced,
        master_bpm: r.master_bpm,
        stem_lanes,
        saved_stems: [[1.0; 2]; 2],
        to_semis: r.key_shift as f32,
        out_loop: if carry { r.hook_loop_sec.map(|[s, e]| (swap * 4.0, s, e)) } else { None },
        hook_on: false,
    }
}

/// A quiet / ambient intro: an intro section whose first two bars carry little energy (and
/// little mid-band content when measured). Only then is an equal-power fade-in safe.
fn soft_intro(a: &Analysis) -> bool {
    if !a.sections.first().is_some_and(|s| s.kind == "intro" && s.start_bar == 0) {
        return false;
    }
    let n = 2.min(a.bar_energy.len());
    if n == 0 {
        return false;
    }
    let e = a.bar_energy[..n].iter().sum::<f32>() / n as f32;
    let mid = if a.bar_mid.len() >= n { a.bar_mid[..n].iter().sum::<f32>() / n as f32 } else { 0.0 };
    e < 0.35 && mid < 0.4
}

/// The outgoing fader: full until the swap, then down over the tail (or over the last
/// bars before the swap when there is no tail).
fn out_fade(swap: f64, l: f64) -> Vec<(f64, f32)> {
    if l - swap >= 1.0 {
        fade_out(swap, l)
    } else {
        fade_out((l - 2.0).max(l * 0.75), l)
    }
}

/// Fader gain at `t` (0..1) through a fade: steady in decibels (the ear hears level in dB,
/// so a straight line in gain hangs on and then falls off a cliff at the end), down to
/// -30 dB, then the last stretch closes to silence.
fn fade_gain(t: f64) -> f32 {
    let t = t.clamp(0.0, 1.0);
    let db = 10f64.powf(-30.0 * t / 20.0);
    (db * ((1.0 - t) / 0.15).min(1.0)) as f32
}

const FADE_STEPS: usize = 12;

/// Fader points from 1 at bar `a` to 0 at bar `b`, shaped by [`fade_gain`].
fn fade_out(a: f64, b: f64) -> Vec<(f64, f32)> {
    let b = b.max(a + 0.01);
    (0..=FADE_STEPS).map(|i| {
        let t = i as f64 / FADE_STEPS as f64;
        (a + (b - a) * t, fade_gain(t))
    }).collect()
}

/// Fader points from 0 at bar `a` up to `top` at bar `b`, the mirror of [`fade_out`].
fn fade_in(a: f64, b: f64, top: f32) -> Vec<(f64, f32)> {
    let b = b.max(a + 0.01);
    (0..=FADE_STEPS).map(|i| {
        let t = i as f64 / FADE_STEPS as f64;
        (a + (b - a) * t, top * fade_gain(1.0 - t))
    }).collect()
}

// ---------------------------------------------------------------- fallback picker

fn camelot_parts(c: &str) -> Option<(i32, char)> {
    let c = c.trim().to_uppercase();
    let letter = c.chars().last()?;
    let num: i32 = c[..c.len() - 1].parse().ok()?;
    Some((num, letter))
}

/// A Camelot key moved by `semis` semitones (one semitone = 7 steps round the wheel).
pub fn shift_camelot(c: &str, semis: i32) -> String {
    match camelot_parts(c) {
        Some((n, l)) if (1..=12).contains(&n) => format!("{}{}", (n - 1 + 7 * semis).rem_euclid(12) + 1, l),
        _ => c.to_string(),
    }
}

/// The smallest KEY SHIFT (|semis| ≤ 2) that puts `incoming` next to `outgoing` on the wheel.
pub fn fitting_shift(outgoing: &str, incoming: &str) -> Option<i32> {
    [0, 1, -1, 2, -2].into_iter().find(|&s| key_distance(outgoing, &shift_camelot(incoming, s)) <= 1)
}

/// 0 = perfect, 1 = adjacent/relative, 2+ = clash.
pub fn key_distance(a: &str, b: &str) -> i32 {
    match (camelot_parts(a), camelot_parts(b)) {
        (Some((na, la)), Some((nb, lb))) => {
            let d = ((na - nb).rem_euclid(12)).min((nb - na).rem_euclid(12));
            if la == lb {
                d
            } else if d == 0 {
                1
            } else {
                d + 2
            }
        }
        _ => 3,
    }
}

/// Pick the next track without an AI: tempo-compatible, harmonically close,
/// matching the brief's keywords, similar energy.
pub fn pick_next(current: &Track, candidates: &[Track], brief: &str, exclude: &[i64]) -> Option<i64> {
    let words: Vec<String> = brief.to_lowercase().split_whitespace().filter(|w| w.len() > 2).map(|s| s.to_string()).collect();
    let cur_bpm = current.bpm.unwrap_or(0.0);
    let cur_key = current.camelot.clone().unwrap_or_default();
    let cur_energy = current.energy.unwrap_or(5.0);
    candidates
        .iter()
        .filter(|t| t.id != current.id && !exclude.contains(&t.id) && t.status == "ok")
        .filter_map(|t| {
            let (_, synced) = sync_rate(cur_bpm, t.bpm.unwrap_or(0.0));
            let mut score = 0.0f32;
            if synced {
                score += 4.0;
            }
            score -= key_distance(&cur_key, t.camelot.as_deref().unwrap_or("")) as f32 * 1.2;
            score -= (t.energy.unwrap_or(5.0) - cur_energy).abs() * 0.5;
            let hay = format!("{} {} {} {} {}", t.title, t.artist, t.genre, t.comment, t.path).to_lowercase();
            score += words.iter().filter(|w| hay.contains(w.as_str())).count() as f32 * 2.0;
            Some((t.id, score))
        })
        .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap())
        .map(|(id, _)| id)
}

/// Tempo zone a brief asks for first ("house … then drum & bass" → house).
fn brief_zone(brief: &str) -> Option<(f64, f64)> {
    let b = brief.to_lowercase();
    let zones: [(&[&str], (f64, f64)); 5] = [
        (&["drum & bass", "drum and bass", "drum n bass", "dnb", "d&b", "jungle", "neurofunk", "liquid"], (160.0, 180.0)),
        (&["house", "edm", "festival", "big room", "bigroom", "techno", "trance", "progressive", "electro", "disco", "garage"], (115.0, 132.0)),
        (&["dubstep", "trap", "riddim"], (135.0, 152.0)),
        (&["hip hop", "hip-hop", "rap", "r&b", "rnb"], (80.0, 100.0)),
        (&["reggaeton", "dancehall", "afro"], (90.0, 110.0)),
    ];
    zones
        .iter()
        .filter_map(|(words, z)| words.iter().filter_map(|w| b.find(w)).min().map(|pos| (pos, *z)))
        .min_by_key(|(pos, _)| *pos)
        .map(|(_, z)| z)
}

/// The opener the app starts at once when a set is asked for, so music never waits for the AI:
/// in the brief's (first) tempo zone, keyword matches, a warm-up energy; never a stem, and
/// never an excluded/current track. Recently or heavily played tracks are soft-penalized so
/// repeating the same brief rotates through the library instead of replaying one opener.
pub fn pick_opener(candidates: &[Track], brief: &str, exclude: &[i64]) -> Option<i64> {
    let words: Vec<String> = brief
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() > 3)
        .map(|s| s.to_string())
        .collect();
    let zone = brief_zone(brief);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    candidates
        .iter()
        .filter(|t| {
            t.status == "ok"
                && t.bpm.is_some()
                && !matches!(t.genre.as_str(), "Vocals" | "Instrumental")
                && !t.comment.starts_with("Stem:")
                && !exclude.contains(&t.id)
        })
        .map(|t| {
            let bpm = t.bpm.unwrap_or(0.0);
            let mut score = 0.0f32;
            if let Some((lo, hi)) = zone {
                if (lo..=hi).contains(&bpm) {
                    score += 6.0 - ((bpm - (lo + hi) / 2.0).abs() * 0.05) as f32;
                }
            }
            let hay = format!("{} {} {} {} {}", t.title, t.artist, t.genre, t.comment, t.path).to_lowercase();
            // whole-word keyword hits ("electro" matches Electro, not Electronic)
            let hits = words
                .iter()
                .filter(|w| hay.split(|c: char| !c.is_alphanumeric()).any(|tok| tok == w.as_str()))
                .count();
            score += hits as f32 * 2.0;
            score -= (t.energy.unwrap_or(5.0) - 5.5).abs() * 0.6;
            // Rotate openers: let the same track come back later, not on every fresh request.
            if t.plays > 0 {
                score -= 0.35 * t.plays.min(6) as f32;
            }
            if let Some(last) = t.last_played {
                let age = now.saturating_sub(last);
                if age < 3600 {
                    score -= 2.5;
                } else if age < 86_400 {
                    score -= 0.8;
                }
            }
            (t.id, score)
        })
        .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap())
        .map(|(id, _)| id)
}

/// Opening track without an AI: best keyword match for the brief, preferring a mellow start.
pub fn pick_seed(candidates: &[Track], brief: &str) -> Option<i64> {
    let words: Vec<String> = brief.to_lowercase().split_whitespace().filter(|w| w.len() > 2).map(|s| s.to_string()).collect();
    candidates
        .iter()
        .filter(|t| t.status == "ok")
        .map(|t| {
            let hay = format!("{} {} {} {} {}", t.title, t.artist, t.genre, t.comment, t.path).to_lowercase();
            let hits = words.iter().filter(|w| hay.contains(w.as_str())).count() as f32;
            (t.id, hits * 3.0 - t.energy.unwrap_or(5.0) * 0.3)
        })
        .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap())
        .map(|(id, _)| id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::{Analysis, Section};

    fn track(bars: usize, sections: &[(&str, usize, usize)]) -> Analysis {
        Analysis {
            bpm: 128.0,
            first_beat: 0.0,
            duration: bars as f64 * 240.0 / 128.0,
            key: "A minor".into(),
            camelot: "8A".into(),
            bars,
            bar_energy: vec![0.5; bars],
            bar_bass: vec![0.5; bars],
            sections: sections.iter().map(|&(k, s, e)| Section { kind: k.into(), start_bar: s, end_bar: e }).collect(),
            mix_in_bar: 0,
            mix_out_bar: bars - 32,
            energy: 6.0,
            brightness: 0.5,
            loudness_db: -8.0,
            grid_orig: None,
            phrase_group: Vec::new(),
            bar_mid: Vec::new(),
            bar_high: Vec::new(),
            lufs: 0.0,
            peak_db: 0.0,
            bpm_stability: crate::analysis::BpmStability::Unknown,
            grid_fit: 0.0,
            phrase_anchor: 0,
            beats: Vec::new(),
            downbeats: Vec::new(),
        }
    }

    fn plan(style: Style) -> TransitionPlan {
        TransitionPlan { from_track_id: 1, to_track_id: 2, style, length_bars: None, mix_out_bar: None, mix_in_bar: None, bass_swap_bar: None, automation: vec![], notes: String::new(), source: "auto".into(), fx: None, vocal_carry: None, key_shift: None, vocal_out: false }
    }

    #[test]
    fn a_placed_point_starts_there_and_fades_from_early_on() {
        assert_eq!(from_point(Style::Blend, 50.0, 128.0), Some((16.0, Some(4.0))));
        assert_eq!(from_point(Style::Blend, 118.0, 128.0), Some((8.0, Some(2.0))), "shorter near the end, never moved earlier");
        assert_eq!(from_point(Style::Cut, 50.0, 128.0), Some((0.25, None)));
        assert_eq!(from_point(Style::Blend, 127.5, 128.0), None);
        let from = track(128, &[("intro", 0, 16), ("drop", 16, 48), ("breakdown", 48, 64), ("drop", 64, 96), ("outro", 96, 128)]);
        let to = track(128, &[("intro", 0, 32), ("drop", 32, 64), ("outro", 64, 128)]);
        let mut p = plan(Style::Blend);
        p.source = "user".into(); // the DJ placed this point by hand: off-phrase is warn-only
        let (len, swap) = from_point(Style::Blend, 53.0, 128.0).unwrap();
        (p.mix_out_bar, p.length_bars, p.bass_swap_bar, p.vocal_out, p.vocal_carry) = (Some(53.0), Some(len), swap, true, Some(false));
        let rh = resolve_with(&p, &from, &to, 128.0, &GateCtx { human: true, ..Default::default() });
        assert_eq!((rh.mix_out_bar, rh.mix_in_bar, rh.drop_at_bar), (53.0, 28.0, Some(4.0)), "on the DJ's bar, the new drop 4 bars in");
        let g = rh.gates.iter().find(|g| g.gate == "off_phrase").expect("human off-phrase warning");
        assert!(!g.auto_corrected && g.fallback.is_empty());
        let c = compile(1, &p, &rh, &to, 0, 1);
        assert_eq!(c.trigger_beat, 212.0);
        let vol = c.lanes.iter().find(|l| l.deck == 0 && l.param == Param::Volume).unwrap();
        assert_eq!((vol.points[0], *vol.points.last().unwrap()), ((16.0, 1.0), (64.0, 0.0)), "fades over 12 of the 16 bars");
        let voc = c.stem_lanes.iter().find(|l| l.0 == 0 && l.1 == 0).unwrap();
        assert_eq!(voc.2.points, vec![(0.0, 1.0), (1.0, 0.0)], "the old vocal stops at the point");
    }

    #[test]
    fn a_drop_lands_where_the_bass_arrives() {
        let mut to = track(128, &[("intro", 0, 16), ("drop", 16, 48), ("outro", 48, 128)]);
        assert_eq!(first_drop(&to), Some(16.0), "flat bass: the section start stands");
        // a bar of silence before the drop really hits
        to.bar_bass[..18].fill(0.3);
        to.bar_bass[17] = 0.05;
        to.bar_bass[18..48].fill(0.65);
        assert_eq!(first_drop(&to), Some(18.0));
        // a quiet first bar is still the drop if the bass is there
        to.bar_bass[16] = 0.6;
        assert_eq!(first_drop(&to), Some(16.0));
        // a lighter start without a gap is still the drop
        to.bar_bass[16] = 0.3;
        to.bar_bass[17] = 0.3;
        assert_eq!(first_drop(&to), Some(16.0));
    }

    #[test]
    fn the_drops_meet_and_the_outgoing_rings_out() {
        let from = track(128, &[("intro", 0, 16), ("drop", 16, 48), ("breakdown", 48, 64), ("drop", 64, 96), ("outro", 96, 128)]);
        // a 32-bar intro: the incoming build plays under the outgoing's second drop, its own
        // drop lands as that drop ends (bar 96), and the outgoing rings out 4 more bars
        let to = track(128, &[("intro", 0, 32), ("drop", 32, 64), ("breakdown", 64, 80), ("drop", 80, 112), ("outro", 112, 128)]);
        let r = resolve(&plan(Style::BassSwap), &from, &to, 128.0);
        assert_eq!((r.mix_out_bar, r.mix_in_bar, r.length_bars, r.drop_at_bar, r.bass_swap_bar), (84.0, 20.0, 16.0, Some(12.0), Some(12.0)));
        let c = compile(1, &plan(Style::BassSwap), &r, &to, 0, 1);
        let low_in = c.lanes.iter().find(|l| l.deck == 1 && l.param == Param::EqLow).unwrap();
        assert_eq!(low_in.points.last().unwrap(), &(48.0, 1.0), "incoming lows in on the drop's downbeat (beat 48 of the mix)");
        let vol_out = c.lanes.iter().find(|l| l.deck == 0 && l.param == Param::Volume).unwrap();
        let (first, last) = (vol_out.points[0], *vol_out.points.last().unwrap());
        assert_eq!((first, last), ((48.0, 1.0), (64.0, 0.0)), "outgoing stays up until the drops meet, then fades over the tail");
        assert!(vol_out.points.windows(2).all(|w| w[1].0 > w[0].0 && w[1].1 <= w[0].1), "a steady fade down");
        let mid = vol_out.points[vol_out.points.len() / 2];
        assert!((mid.0 - 56.0).abs() < 1e-9 && (20.0 * mid.1.log10() + 15.0).abs() < 0.5, "even in dB: -15 dB halfway, not -6");
        assert_eq!(c.fx.iter().map(|e| (e.beat, e.deck, e.on)).collect::<Vec<_>>(), vec![(56.0, 0, true), (64.0, 0, false)], "echo out over the last 2 bars");
        // a short intro: a shorter build, still onto the drop
        let to = track(128, &[("intro", 0, 8), ("drop", 8, 64), ("outro", 64, 128)]);
        let r = resolve(&plan(Style::Blend), &from, &to, 128.0);
        assert_eq!((r.mix_in_bar, r.length_bars, r.drop_at_bar, r.mix_out_bar), (0.0, 14.0, Some(8.0), 88.0));
        // no build-up before the first drop: swap after 12 bars, 4 bars of tail
        let to = track(128, &[("drop", 0, 64), ("outro", 64, 128)]);
        let r = resolve(&plan(Style::BassSwap), &from, &to, 128.0);
        assert_eq!((r.mix_in_bar, r.length_bars, r.bass_swap_bar), (0.0, 16.0, Some(12.0)));
        // the AI chose where to come in: a drop during the blend still gets the bass swap
        let to = track(128, &[("intro", 0, 32), ("drop", 32, 64), ("outro", 64, 128)]);
        let mut p = plan(Style::BassSwap);
        p.mix_in_bar = Some(24.0);
        let r = resolve(&p, &from, &to, 128.0);
        assert_eq!((r.mix_in_bar, r.bass_swap_bar), (24.0, Some(8.0)));
        // no effects when the plan says so
        p.fx = Some(vec![]);
        assert!(compile(1, &p, &r, &to, 0, 1).fx.is_empty());
        // a long second drop: hand over at the end of the first
        let long = track(128, &[("intro", 0, 16), ("drop", 16, 48), ("breakdown", 48, 64), ("drop", 64, 120), ("outro", 120, 128)]);
        assert_eq!(handoff_bar(&long), Some(48.0));
        // a brake lands the new track on its drop, not its intro
        let dnb = track(172, &[("intro", 0, 56), ("drop", 56, 120), ("outro", 120, 128)]);
        let r = resolve(&plan(Style::Brake), &from, &dnb, 128.0);
        assert_eq!((r.mix_in_bar, r.drop_at_bar), (56.0, Some(0.5)));
    }

    #[test]
    fn key_shift_finds_the_nearest_fitting_key() {
        assert_eq!(shift_camelot("8A", 1), "3A");
        assert_eq!(shift_camelot("8A", -1), "1A");
        assert_eq!(shift_camelot("11B", 12), "11B");
        assert_eq!(fitting_shift("8A", "9A"), Some(0));
        // Hey Brother 6A -> Waiting For Love 11A: a semitone up puts it on 6A
        assert_eq!(fitting_shift("6A", "11A"), Some(1));
        assert_eq!(key_distance("6A", &shift_camelot("11A", 1)), 0);
        // too far apart to fix within ±2 semitones: no shift
        assert_eq!(fitting_shift("8B", "9A"), None);
    }

    #[test]
    fn a_set_request_opens_in_its_first_genre() {
        let t = |id: i64, bpm: f64, energy: f32, genre: &str| Track { id, bpm: Some(bpm), energy: Some(energy), genre: genre.into(), status: "ok".into(), ..Default::default() };
        let lib = vec![t(1, 117.0, 5.5, ""), t(2, 124.0, 5.8, ""), t(3, 174.0, 5.5, ""), t(4, 124.0, 5.5, "Vocals")];
        assert_eq!(pick_opener(&lib, "warm up with house then drum & bass", &[]), Some(2));
        assert_eq!(pick_opener(&lib, "drum and bass, then house", &[]), Some(3));
    }

    #[test]
    fn pick_opener_skips_excluded_and_rotates_recent_openers() {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
        let t = |id: i64, energy: f32, plays: u32, last_played: Option<i64>| Track {
            id, bpm: Some(128.0), energy: Some(energy), genre: "Electro".into(), status: "ok".into(), plays, last_played, ..Default::default()
        };
        // #1 is the best fresh match; #2 is the next fresh match; #3 has the best energy fit
        // but has been played many times and just now, so it must not open the set again.
        let lib = vec![t(1, 5.5, 0, None), t(2, 5.8, 0, None), t(3, 5.6, 9, Some(now - 60))];
        assert_eq!(pick_opener(&lib, "electro mix", &[]), Some(1), "recently overplayed opener loses to a fresh one");
        assert_eq!(pick_opener(&lib, "electro mix", &[1]), Some(2), "the current/played track is excluded");
        assert_eq!(pick_opener(&lib, "electro mix", &[1, 2, 3]), None);
        // Whole-word keyword matching: Electronic does not satisfy an Electro brief.
        let mut elec = t(4, 5.5, 0, None);
        elec.genre = "Electronic rock".into();
        let only_elec = vec![elec];
        let lib2 = vec![t(5, 6.8, 0, None), only_elec[0].clone()];
        assert_eq!(pick_opener(&lib2, "electro mix", &[]), Some(5));
    }
    #[test]
    fn a_quick_mix_waits_for_the_end_of_the_drop_not_the_middle() {
        let a = track(160, &[("intro", 0, 16), ("drop", 16, 48), ("breakdown", 48, 64), ("drop", 64, 96), ("outro", 96, 160)]);
        // pressed in the middle of the first drop: wait for it to end (bar 48), not bar 32
        let e = pick_exit(&a, None, 30.0, 32.0, &[24.0, 16.0, 8.0]);
        assert_eq!((e.bar, e.why), (48.0, "the end of the drop"));
        // too far away: the best of what's in reach, never the middle of the drop
        let e = pick_exit(&a, None, 66.0, 16.0, &[24.0, 16.0, 8.0]);
        assert!(e.bar > 66.0 && e.bar <= 82.0);
        // right at the end: still something, short
        let e = pick_exit(&a, None, 150.0, 32.0, &[24.0, 16.0, 8.0]);
        assert!(e.bar >= 151.0 && e.bar + e.length <= 160.0);
    }

    #[test]
    fn a_quick_mix_stays_off_the_singing() {
        let a = track(128, &[]);
        let mut v = vec![0.0f32; 128];
        for b in [(0..24), (40..64)] {
            for i in b {
                v[i] = 1.0;
            }
        }
        // singing up to bar 24, a gap, then singing again from 40: leave as the line ends
        let e = pick_exit(&a, Some(&v), 10.0, 32.0, &[24.0, 16.0, 8.0]);
        assert_eq!((e.bar, e.why), (24.0, "the end of the vocal"));
    }

    #[test]
    fn a_blend_never_has_two_singers() {
        let a = track(128, &[("intro", 0, 16), ("drop", 16, 64), ("outro", 64, 128)]);
        for style in [Style::Blend, Style::BassSwap, Style::FilterSweep] {
            for carry in [false, true] {
                let p = plan(style);
                let mut r = resolve(&p, &a, &a, 128.0);
                r.vocal_carry = carry;
                let c = compile(1, &p, &r, &a, 0, 1);
                let voc = |d: usize| c.stem_lanes.iter().find(|x| x.0 == d && x.1 == 0).map(|x| x.2.clone());
                let (o, i) = (voc(0).expect("outgoing vocal lane"), voc(1).expect("incoming vocal lane"));
                let mut b = 0.0;
                while b <= c.length_beats {
                    let (ov, iv) = (o.value_at(b), i.value_at(b));
                    assert!(ov.min(iv) < 0.5, "{style:?} carry={carry}: both singing at beat {b} ({ov}, {iv})");
                    b += 0.125;
                }
            }
        }
    }

    #[test]
    fn selector_plays_both_tracks_in_full_with_a_seconds_tail_fade() {
        let mut fa = track(128, &[("intro", 0, 16), ("drop", 16, 96), ("outro", 96, 128)]);
        let mut ta = track(64, &[("intro", 0, 8), ("drop", 8, 56), ("outro", 56, 64)]);
        fa.bpm = 65.0;
        ta.bpm = 90.0;
        ta.bpm_stability = crate::analysis::BpmStability::Drifting;
        let p = plan(Style::Selector);
        let r = resolve(&p, &fa, &ta, 65.0);
        assert_eq!(r.style, Style::Selector);
        assert_eq!((r.incoming_rate, r.tempo_synced), (1.0, false));
        assert_eq!(r.mix_in_bar, 0.0);
        let expected = SELECTOR_FADE_SEC * 65.0 / 240.0;
        assert!((r.length_bars - expected).abs() < 1e-6, "2.5 s at 65 BPM = {expected} bars");
        let c = compile(1, &p, &r, &ta, 0, 1);
        let inv = c.lanes.iter().find(|l| l.deck == 1 && l.param == Param::Volume).unwrap();
        assert_eq!(inv.value_at(0.0), 1.0, "B enters at full gain on its first downbeat");
        let outv = c.lanes.iter().find(|l| l.deck == 0 && l.param == Param::Volume).unwrap();
        assert!((outv.value_at(0.0) - 1.0).abs() < 1e-3);
        assert!(outv.value_at(c.length_beats) < 0.01, "A's tail fades to silence");
        // 160 BPM: the same fade time is a different number of bars
        let mut fa2 = fa.clone();
        fa2.bpm = 160.0;
        let r2 = resolve(&plan(Style::Selector), &fa2, &ta, 160.0);
        assert!((r2.length_bars - SELECTOR_FADE_SEC * 160.0 / 240.0).abs() < 1e-6);
        // a quiet intro gets the equal-power fade-in
        let mut quiet = track(64, &[("intro", 0, 8), ("drop", 8, 56), ("outro", 56, 64)]);
        quiet.bar_energy[..8].fill(0.2);
        quiet.bar_bass[..8].fill(0.1);
        let fa3 = track(128, &[("intro", 0, 16), ("drop", 16, 96), ("outro", 96, 128)]);
        let r3 = resolve(&plan(Style::Selector), &fa3, &quiet, 128.0);
        let c3 = compile(1, &plan(Style::Selector), &r3, &quiet, 0, 1);
        let inv3 = c3.lanes.iter().find(|l| l.deck == 1 && l.param == Param::Volume).unwrap();
        assert!(inv3.value_at(0.0) < 0.5 && inv3.value_at(c3.length_beats) >= 0.99);
    }

    #[test]
    fn drop_swap_cuts_on_the_drop_and_allows_wide_tempo_jumps() {
        let from = track(128, &[("intro", 0, 16), ("drop", 16, 48), ("breakdown", 48, 64), ("drop", 64, 96), ("outro", 96, 128)]);
        let to = track(128, &[("intro", 0, 16), ("drop", 16, 64), ("outro", 64, 128)]);
        let r = resolve(&plan(Style::DropSwap), &from, &to, 128.0);
        assert_eq!(r.style, Style::DropSwap);
        assert_eq!((r.mix_out_bar, r.mix_in_bar, r.length_bars, r.tempo_synced), (16.0, 16.0, 0.25, true));
        let c = compile(1, &plan(Style::DropSwap), &r, &to, 0, 1);
        assert_eq!(c.lanes.iter().find(|l| l.deck == 0 && l.param == Param::Volume).unwrap().value_at(0.0), 0.0);
        assert_eq!(c.lanes.iter().find(|l| l.deck == 1 && l.param == Param::Volume).unwrap().value_at(0.0), 1.0);
        // 174 BPM incoming: unsynced hard cut still allowed (no overlap to drift)
        let mut dnb = to.clone();
        dnb.bpm = 174.0;
        let r2 = resolve(&plan(Style::DropSwap), &from, &dnb, 128.0);
        assert_eq!(r2.style, Style::DropSwap);
        assert_eq!((r2.incoming_rate, r2.tempo_synced), (1.0, false));
        assert!(r2.gates.iter().any(|g| g.gate == "unsynced_drop_swap"));
        assert!(!r2.gates.iter().any(|g| g.gate == "tempo"), "the tempo gate must not hijack drop_swap (unsynced_drop_swap owns it)");
        // Drifting input with an unsynced drop_swap: still a clean hard cut (no overlap to drift).
        let mut drifting_dnb = dnb.clone();
        drifting_dnb.bpm_stability = crate::analysis::BpmStability::Drifting;
        let r2d = resolve(&plan(Style::DropSwap), &from, &drifting_dnb, 128.0);
        assert_eq!((r2d.style, r2d.incoming_rate, r2d.tempo_synced), (Style::DropSwap, 1.0, false));
        assert!(r2d.gates.iter().any(|g| g.gate == "unsynced_drop_swap"));
        assert!(!r2d.gates.iter().any(|g| g.gate == "drifting"));
        // no drop on the incoming track -> fallback echo_out
        let flat = track(128, &[("drop", 0, 128)]);
        let r3 = resolve(&plan(Style::DropSwap), &from, &flat, 128.0);
        assert_eq!(r3.style, Style::EchoOut);
        assert!(r3.gates.iter().any(|g| g.gate == "drop_missing" && g.auto_corrected));
    }

    #[test]
    fn drifting_grids_route_beatmatched_styles_to_selector() {
        let from = track(128, &[("intro", 0, 16), ("drop", 16, 96), ("outro", 96, 128)]);
        let mut to = track(128, &[("intro", 0, 32), ("drop", 32, 64), ("outro", 64, 128)]);
        to.bpm_stability = crate::analysis::BpmStability::Drifting;
        let r = resolve(&plan(Style::Blend), &from, &to, 128.0);
        assert_eq!(r.style, Style::Selector, "drifting grids go to full-play selector, not a tempo-synced echo wash");
        assert!(r.gates[0].gate == "drifting" && r.gates[0].auto_corrected && r.gates[0].fallback == "selector");
        assert_eq!((r.incoming_rate, r.tempo_synced), (1.0, false));
        // human edit is kept (warn only), with an empty fallback
        let g = GateCtx { human: true, ..Default::default() };
        let r2 = resolve_with(&plan(Style::Blend), &from, &to, 128.0, &g);
        assert_eq!(r2.style, Style::Blend);
        let dg = r2.gates.iter().find(|g| g.gate == "drifting").unwrap();
        assert!(!dg.auto_corrected && dg.fallback.is_empty());
    }

    #[test]
    fn tempo_is_soft_up_to_8_percent() {
        let from = track(128, &[("intro", 0, 16), ("drop", 16, 96), ("outro", 96, 128)]);
        let mut to = track(128, &[("intro", 0, 32), ("drop", 32, 64), ("outro", 64, 128)]);
        to.bpm = 135.5; // +5.9%
        let r = resolve(&plan(Style::Blend), &from, &to, 128.0);
        assert_eq!(r.style, Style::Blend, "5-8% stretch is allowed");
        assert!(r.gates.iter().any(|g| g.gate == "tempo_stretch"));
        to.bpm = 140.0; // +9.4%
        let r2 = resolve(&plan(Style::Blend), &from, &to, 128.0);
        assert_eq!(r2.style, Style::EchoOut);
        assert!(r2.gates.iter().any(|g| g.gate == "tempo" && g.auto_corrected));
    }

    #[test]
    fn confirmed_vocal_clash_is_caught_but_unknown_vocals_only_warn() {
        let from = track(128, &[("intro", 0, 16), ("drop", 16, 96), ("outro", 96, 128)]);
        let to = track(128, &[("intro", 0, 32), ("drop", 32, 64), ("outro", 64, 128)]);
        let g = GateCtx { vocal_from: VocalState::from_active(vec![true; 128]), vocal_to: VocalState::from_active(vec![true; 128]), human: false };
        let r = resolve_with(&plan(Style::Blend), &from, &to, 128.0, &g);
        assert_eq!(r.style, Style::EchoOut);
        assert!(r.gates.first().is_some_and(|e| e.gate == "vocal_clash" && e.auto_corrected));
        // human plan: kept with a warning gate that has no fallback (nothing was rewritten)
        let gh = GateCtx { vocal_from: g.vocal_from.clone(), vocal_to: g.vocal_to.clone(), human: true };
        let rh = resolve_with(&plan(Style::Blend), &from, &to, 128.0, &gh);
        assert_eq!(rh.style, Style::Blend);
        let vc = rh.gates.iter().find(|x| x.gate == "vocal_clash").unwrap();
        assert!(!vc.auto_corrected && vc.fallback.is_empty());
        // singing only in the first 8 bars: no overlap in the mix windows
        let mut a = vec![false; 128];
        for b in 0..8 {
            a[b] = true;
        }
        let g2 = GateCtx { vocal_from: VocalState::from_active(a.clone()), vocal_to: VocalState::from_active(a), human: false };
        let r2 = resolve_with(&plan(Style::Blend), &from, &to, 128.0, &g2);
        assert_eq!(r2.style, Style::Blend);
        // unknown: overlap allowed with an informational gate
        let r3 = resolve(&plan(Style::Blend), &from, &to, 128.0);
        assert_eq!(r3.style, Style::Blend);
        assert!(r3.gates.iter().any(|g| g.gate == "vocal_unknown" && !g.auto_corrected));
    }

    #[test]
    fn the_low_eq_validator_allows_the_swap_ramp_but_not_two_held_lows() {
        let a = track(128, &[("intro", 0, 16), ("drop", 16, 96), ("outro", 96, 128)]);
        for style in [Style::Blend, Style::BassSwap, Style::FilterSweep] {
            let p = plan(style);
            let r = resolve(&p, &a, &a, 128.0);
            let c = compile(1, &p, &r, &a, 0, 1);
            assert!(low_eq_violation(&c).is_none(), "{style:?} default lanes must pass");
        }
        // non-overlapping styles have no eq_low lanes: the validator must leave them alone
        let from = track(128, &[("intro", 0, 16), ("drop", 16, 96), ("outro", 96, 128)]);
        let to = track(128, &[("intro", 0, 16), ("drop", 16, 64), ("outro", 64, 128)]);
        for style in [Style::EchoOut, Style::Brake, Style::Cut, Style::Selector, Style::DropSwap] {
            let p = plan(style);
            let r = resolve(&p, &from, &to, 128.0);
            assert_eq!(r.style, style, "{style:?} must survive resolve");
            assert!(compiled_low_violation(&p, &r, &to).is_none(), "{style:?} must not be flagged as a low-EQ clash");
        }
        let mut p = plan(Style::Custom);
        p.length_bars = Some(8.0);
        p.automation = vec![
            LaneSpec { param: "out.eq_low".into(), points: vec![[0.0, 1.0], [8.0, 1.0]] },
            LaneSpec { param: "in.eq_low".into(), points: vec![[0.0, 1.0], [8.0, 1.0]] },
        ];
        let r = resolve(&p, &a, &a, 128.0);
        assert!(compiled_low_violation(&p, &r, &a).is_some());
    }

    #[test]
    fn cooldowns_are_soft_and_spare_blend_and_bass_swap() {
        let t = |id: i64| Track { id, bpm: Some(128.0), energy: Some(5.0), status: "ok".into(), ..Default::default() };
        let (from, to) = (t(1), t(2));
        let fa = track(128, &[("intro", 0, 16), ("drop", 16, 56), ("drop", 64, 96), ("outro", 96, 128)]);
        let ta = track(128, &[("intro", 0, 16), ("drop", 16, 64), ("outro", 64, 128)]);
        let (va, vb) = (VocalState::Unknown, VocalState::Unknown);
        let fresh = score_style(Style::Blend, &from, &to, &fa, &ta, 128.0, &va, &vb, &[], &[]);
        let repeated = score_style(Style::Blend, &from, &to, &fa, &ta, 128.0, &va, &vb, &[Style::Blend; 3], &[]);
        assert!((fresh - repeated).abs() < 1e-6, "blend/bass_swap are never style-penalized");
        let cut_fresh = score_style(Style::Cut, &from, &to, &fa, &ta, 128.0, &va, &vb, &[], &[]);
        let cut_rep = score_style(Style::Cut, &from, &to, &fa, &ta, 128.0, &va, &vb, &[Style::Cut], &[]);
        assert!(cut_fresh - cut_rep >= 0.2, "high-impact repetition is penalized softly");
    }

    #[test]
    fn sudden_energy_jumps_are_not_vetoed() {
        let from = Track { id: 1, bpm: Some(128.0), energy: Some(4.0), status: "ok".into(), ..Default::default() };
        let to = Track { id: 2, bpm: Some(135.0), energy: Some(8.5), status: "ok".into(), ..Default::default() };
        let fa = track(128, &[("intro", 0, 16), ("drop", 16, 48), ("breakdown", 48, 64), ("drop", 64, 96), ("outro", 96, 128)]);
        let ta = track(128, &[("intro", 0, 16), ("drop", 16, 64), ("outro", 64, 128)]);
        let (va, vb) = (VocalState::Unknown, VocalState::Unknown);
        let s_drop = score_style(Style::DropSwap, &from, &to, &fa, &ta, 128.0, &va, &vb, &[], &[]);
        assert!(s_drop > 0.5, "drop_swap stays a strong option on a sudden lift: {s_drop}");
        let s_sel = score_style(Style::Selector, &from, &to, &fa, &ta, 128.0, &va, &vb, &[], &[]);
        assert!(s_drop > s_sel, "a peak-time cut beats a full-play fade on a jump");
        let chosen = auto_style_scored(&from, &to, &fa, &ta, 128.0, &va, &vb, &[], &[]);
        assert!(chosen.beatmatched() || chosen.high_impact() || chosen == Style::Selector);
    }

    #[test]
    fn style_families_restrict_the_scorer_and_fall_back_when_blocked() {
        let from = Track { id: 1, bpm: Some(128.0), energy: Some(5.0), status: "ok".into(), ..Default::default() };
        let to = Track { id: 2, bpm: Some(128.0), energy: Some(5.0), status: "ok".into(), ..Default::default() };
        let fa = track(128, &[("intro", 0, 16), ("drop", 16, 56), ("drop", 64, 96), ("outro", 96, 128)]);
        let ta = track(128, &[("intro", 0, 16), ("drop", 16, 64), ("outro", 64, 128)]);
        let (va, vb) = (VocalState::Unknown, VocalState::Unknown);
        assert_eq!(auto_style_for(StyleFamily::Selector, &from, &to, &fa, &ta, 128.0, &va, &vb, &[], &[]), Style::Selector);
        let h = auto_style_for(StyleFamily::Hypnotic, &from, &to, &fa, &ta, 128.0, &va, &vb, &[], &[]);
        assert!(matches!(h, Style::Blend | Style::BassSwap), "hypnotic family gave {h:?}");
        let q = auto_style_for(StyleFamily::QuickCut, &from, &to, &fa, &ta, 128.0, &va, &vb, &[], &[]);
        assert!(matches!(q, Style::Cut | Style::EchoOut), "quick-cut family gave {q:?}");
        let o = auto_style_for(StyleFamily::OpenFormat, &from, &to, &fa, &ta, 128.0, &va, &vb, &[], &[]);
        assert!(matches!(o, Style::EchoOut | Style::Brake), "open-format family gave {o:?}");
        // Hypnotic requested across a 36% tempo gap: gates rule out both styles -> auto fallback
        let mut dnb = ta.clone();
        dnb.bpm = 174.0;
        let h2 = auto_style_for(StyleFamily::Hypnotic, &from, &to, &fa, &dnb, 128.0, &va, &vb, &[], &[]);
        assert!(matches!(h2, Style::EchoOut | Style::Selector) && !h2.beatmatched(), "no deadlock and no broken beatmatch when the family's styles are gated out: {h2:?}");
        assert_eq!(StyleFamily::parse("Quick-Cut"), Some(StyleFamily::QuickCut));
        assert_eq!(StyleFamily::parse("song first"), Some(StyleFamily::Selector));
        assert_eq!(StyleFamily::parse("nonsense"), None);
    }

    #[test]
    fn anchored_phrase_exits_follow_the_drop_phase() {
        let mut a = track(128, &[("intro", 3, 12), ("drop", 12, 44), ("outro", 44, 60)]);
        a.phrase_anchor = 4;
        let e = pick_exit(&a, None, 12.0, 24.0, &[8.0]);
        assert_eq!(e.bar % 8.0, 4.0, "phrase boundaries are anchor + 8k, got {}", e.bar);
        assert_eq!(a.phrase_anchor, 4);
    }

    #[test]
    fn choose_plan_scores_cue_pairs_and_returns_a_playable_plan() {
        let from = Track { id: 1, bpm: Some(128.0), energy: Some(5.0), status: "ok".into(), ..Default::default() };
        let to = Track { id: 2, bpm: Some(128.0), energy: Some(5.0), status: "ok".into(), ..Default::default() };
        let mut fa = track(128, &[("intro", 0, 4), ("drop", 4, 36), ("breakdown", 36, 44), ("drop", 44, 76), ("outro", 76, 128)]);
        fa.bar_energy = (0..128).map(|b| if b < 4 { 0.3 } else { 0.85 }).collect();
        fa.bar_bass = (0..128).map(|b| if b < 4 { 0.1 } else { 0.85 }).collect();
        fa.bar_mid = vec![0.3; 128];
        fa.phrase_anchor = 4;
        let mut ta = track(128, &[("intro", 0, 12), ("drop", 12, 44), ("breakdown", 44, 52), ("drop", 52, 84), ("outro", 84, 128)]);
        ta.bar_energy = (0..128).map(|b| if b < 12 { 0.3 } else { 0.85 }).collect();
        ta.bar_bass = (0..128).map(|b| if b < 12 { 0.1 } else { 0.85 }).collect();
        ta.bar_mid = vec![0.3; 128];
        ta.phrase_anchor = 4;
        let (va, vb) = (VocalState::Unknown, VocalState::Unknown);
        let plan = choose_plan(StyleFamily::Hypnotic, &from, &to, &fa, &ta, 128.0, &va, &vb, &[], &[]);
        assert!(matches!(plan.style, Style::Blend | Style::BassSwap), "hypnotic family gave {:?}", plan.style);
        let r = resolve_with(&plan, &fa, &ta, 128.0, &GateCtx { vocal_from: va.clone(), vocal_to: vb.clone(), human: false });
        assert_eq!(r.style, plan.style);
        assert!(r.mix_out_bar + r.length_bars <= 128.0 + 1e-6);
        assert!(r.mix_in_bar + r.length_bars <= 128.0 + 1e-6);
        assert!(r.drop_at_bar.is_some() || r.bass_swap_bar.is_some(), "a blend placement should aim a drop at the swap");
        // auto and selector never deadlock
        let auto = choose_plan(StyleFamily::Auto, &from, &to, &fa, &ta, 128.0, &va, &vb, &[], &[]);
        let ar = resolve_with(&auto, &fa, &ta, 128.0, &GateCtx { vocal_from: va.clone(), vocal_to: vb.clone(), human: false });
        assert_eq!(ar.style, auto.style);
        let sel = choose_plan(StyleFamily::Selector, &from, &to, &fa, &ta, 128.0, &va, &vb, &[], &[]);
        assert_eq!(sel.style, Style::Selector);
        // a tempo-gapped hypnotic request falls back to something that doesn't beat-match
        let mut dnb = to.clone();
        dnb.bpm = Some(174.0);
        let mut td = ta.clone();
        td.bpm = 174.0;
        let fb = choose_plan(StyleFamily::Hypnotic, &from, &dnb, &fa, &td, 128.0, &va, &vb, &[], &[]);
        assert!(!fb.style.beatmatched(), "expected non-beatmatched fallback, got {:?}", fb.style);
    }

    #[test]
    fn resolve_checked_keeps_non_blend_styles_and_corrects_double_lows() {
        let from = track(128, &[("intro", 0, 16), ("drop", 16, 96), ("outro", 96, 128)]);
        let to = track(128, &[("intro", 0, 16), ("drop", 16, 64), ("outro", 64, 128)]);
        let gate = GateCtx::default();
        for style in [Style::Selector, Style::DropSwap, Style::EchoOut, Style::Brake, Style::Cut] {
            let mut p = plan(style);
            let r = resolve_checked(&mut p, &from, &to, 128.0, &gate);
            assert_eq!(r.style, style, "{style:?} must survive plan_transition checks");
            assert_eq!(p.style, style);
            assert!(!r.gates.iter().any(|g| g.gate == "low_eq"), "{style:?} must not get a bogus low_eq gate");
        }
        // AI/auto custom lanes holding both lows up: conflicting automation is stripped
        let mut p = plan(Style::Blend);
        p.automation = vec![
            LaneSpec { param: "out.eq_low".into(), points: vec![[0.0, 1.0], [24.0, 1.0]] },
            LaneSpec { param: "in.eq_low".into(), points: vec![[0.0, 1.0], [24.0, 1.0]] },
        ];
        let r = resolve_checked(&mut p, &from, &to, 128.0, &gate);
        assert_eq!(r.style, Style::Blend);
        assert!(p.automation.is_empty(), "conflicting low automation removed");
        assert!(r.gates.iter().any(|g| g.gate == "low_eq" && g.auto_corrected));
        assert_eq!(r.gates.iter().filter(|g| g.gate == "low_eq").count(), 1, "single low_eq gate");
        assert!(r.gates.iter().filter(|g| g.gate == "vocal_unknown").count() <= 1, "informational gates are not duplicated after the correction pass");
        // AI Custom style holding both lows up cannot be made safe by stripping -> echo_out,
        // and leftover custom automation is dropped on the fallback cut
        let mut pc = plan(Style::Custom);
        pc.length_bars = Some(8.0);
        pc.automation = vec![
            LaneSpec { param: "out.eq_low".into(), points: vec![[0.0, 1.0], [8.0, 1.0]] },
            LaneSpec { param: "in.eq_low".into(), points: vec![[0.0, 1.0], [8.0, 1.0]] },
            LaneSpec { param: "out.volume".into(), points: vec![[0.0, 1.0], [8.0, 0.5]] },
        ];
        let rc = resolve_checked(&mut pc, &from, &to, 128.0, &gate);
        assert_eq!(rc.style, Style::EchoOut);
        assert_eq!(pc.style, Style::EchoOut);
        assert!(pc.automation.is_empty(), "leftover custom automation removed on echo_out fallback");
        assert!(rc.gates.iter().any(|g| g.gate == "low_eq" && g.auto_corrected && g.fallback == "echo_out"));
        // human plan: warning only, lanes untouched
        let mut ph = plan(Style::Blend);
        ph.automation = vec![
            LaneSpec { param: "out.eq_low".into(), points: vec![[0.0, 1.0], [24.0, 1.0]] },
            LaneSpec { param: "in.eq_low".into(), points: vec![[0.0, 1.0], [24.0, 1.0]] },
        ];
        let human_gate = GateCtx { human: true, ..Default::default() };
        let rh = resolve_checked(&mut ph, &from, &to, 128.0, &human_gate);
        assert_eq!(rh.style, Style::Blend);
        assert_eq!(ph.automation.len(), 2, "human automation untouched");
        assert!(rh.gates.iter().any(|g| g.gate == "low_eq" && !g.auto_corrected));
    }

    #[test]
    fn family_weight_mapping_matches_roles() {
        let w_blend = style_weights(Style::Blend, StyleFamily::Auto);
        let w_filter = style_weights(Style::FilterSweep, StyleFamily::Auto);
        assert_eq!(w_filter[0], w_blend[0], "FilterSweep carries the beatmatched/blend BPM weight");
        assert!(w_filter[0] > 0.2);
        let echo_auto = style_weights(Style::EchoOut, StyleFamily::Auto);
        let echo_open = style_weights(Style::EchoOut, StyleFamily::OpenFormat);
        let brake = style_weights(Style::Brake, StyleFamily::Auto);
        assert_eq!(echo_open, brake, "EchoOut takes Open-Format weights under that family");
        assert_ne!(echo_auto, echo_open);
        assert!(echo_open[0] < echo_auto[0]);
    }

    #[test]
    fn off_phrase_snaps_ai_cues_and_warns_on_human_edits() {
        let mut from = track(128, &[("intro", 0, 16), ("drop", 16, 48), ("breakdown", 48, 64), ("drop", 64, 96), ("outro", 96, 128)]);
        from.phrase_anchor = 4;
        let mut to = track(128, &[("intro", 0, 16), ("drop", 16, 64), ("outro", 64, 128)]);
        to.phrase_anchor = 4;
        // anchor 4 -> phrase boundaries are 4, 12, 20, 28, 36, 44, ...
        let mut p = plan(Style::Blend);
        p.length_bars = Some(8.0);
        p.mix_out_bar = Some(45.0);
        p.mix_in_bar = Some(19.0);
        let r = resolve(&p, &from, &to, 128.0);
        assert_eq!((r.mix_out_bar, r.mix_in_bar), (44.0, 20.0), "AI cues snap to phrase_anchor + 8k");
        let g = r.gates.iter().find(|g| g.gate == "off_phrase").expect("off_phrase gate");
        assert!(g.auto_corrected && !g.fallback.is_empty());
        // A human edit is kept with a warning-only gate and empty fallback.
        let mut ph = p.clone();
        ph.source = "user".into();
        let gh = GateCtx { human: true, ..Default::default() };
        let rh = resolve_with(&ph, &from, &to, 128.0, &gh);
        assert_eq!((rh.mix_out_bar, rh.mix_in_bar), (45.0, 19.0));
        let og = rh.gates.iter().find(|g| g.gate == "off_phrase").unwrap();
        assert!(!og.auto_corrected && og.fallback.is_empty());
        // Selector and DropSwap are exempt from the phrase grid.
        let mut sel = plan(Style::Selector);
        sel.mix_out_bar = Some(45.0);
        assert!(!resolve(&sel, &from, &to, 128.0).gates.iter().any(|g| g.gate == "off_phrase"));
        let mut ds = plan(Style::DropSwap);
        ds.mix_out_bar = Some(17.0);
        assert!(!resolve(&ds, &from, &to, 128.0).gates.iter().any(|g| g.gate == "off_phrase"));
    }

    #[test]
    fn melodic_clash_shortens_dense_discordant_blends() {
        let mut from = track(128, &[("intro", 0, 16), ("drop", 16, 96), ("outro", 96, 128)]);
        from.camelot = "8A".into();
        from.bar_mid = vec![0.8; 128];
        let mut to = track(128, &[("intro", 0, 32), ("drop", 32, 96), ("outro", 96, 128)]);
        to.camelot = "11A".into(); // key_distance = 3 (> 2)
        to.bar_mid = vec![0.8; 128];
        let mut p = plan(Style::Blend);
        p.length_bars = Some(16.0);
        let r = resolve(&p, &from, &to, 128.0);
        assert_eq!((r.style, r.length_bars), (Style::Blend, 4.0), "dense discordant mids shorten the overlap to 4 bars");
        let g = r.gates.iter().find(|g| g.gate == "melodic_clash").expect("melodic_clash gate");
        assert!(g.auto_corrected && g.fallback == "4-bar overlap");
        // Close keys do not trigger.
        let mut close = to.clone();
        close.camelot = "9A".into();
        let r2 = resolve(&p, &from, &close, 128.0);
        assert_eq!(r2.style, Style::Blend);
        assert!(!r2.gates.iter().any(|g| g.gate == "melodic_clash"));
        // Sparse mids do not trigger.
        let mut sparse = to.clone();
        sparse.bar_mid = vec![0.2; 128];
        let r3 = resolve(&p, &from, &sparse, 128.0);
        assert_eq!(r3.style, Style::Blend);
        assert!(!r3.gates.iter().any(|g| g.gate == "melodic_clash"));
        // Human edit: warning only, overlap untouched, empty fallback.
        let gh = GateCtx { human: true, ..Default::default() };
        let rh = resolve_with(&p, &from, &to, 128.0, &gh);
        assert_eq!((rh.style, rh.length_bars), (Style::Blend, 16.0));
        let hg = rh.gates.iter().find(|g| g.gate == "melodic_clash").unwrap();
        assert!(!hg.auto_corrected && hg.fallback.is_empty());
        // Custom lanes overlap too: the broadened gate shortens them the same way.
        let mut pc = plan(Style::Custom);
        pc.length_bars = Some(16.0);
        pc.mix_out_bar = Some(64.0);
        pc.mix_in_bar = Some(32.0);
        let rc = resolve(&pc, &from, &to, 128.0);
        assert_eq!((rc.style, rc.length_bars), (Style::Custom, 4.0));
        assert!(rc.gates.iter().any(|g| g.gate == "melodic_clash" && g.auto_corrected && g.fallback == "4-bar overlap"));
    }

    #[test]
    fn quick_cut_exits_after_the_first_drop_and_avoids_long_intros() {
        let from = Track { id: 1, bpm: Some(128.0), energy: Some(5.0), status: "ok".into(), ..Default::default() };
        let to = Track { id: 2, bpm: Some(128.0), energy: Some(5.0), status: "ok".into(), ..Default::default() };
        let mut fa = track(128, &[("intro", 0, 16), ("drop", 16, 48), ("breakdown", 48, 64), ("drop", 64, 96), ("outro", 96, 128)]);
        fa.bar_energy = (0..128).map(|b| if b < 16 { 0.2 } else { 0.8 }).collect();
        fa.bar_bass = fa.bar_energy.clone();
        fa.bar_mid = vec![0.3; 128];
        let mut ta = track(128, &[("intro", 0, 32), ("drop", 32, 96), ("outro", 96, 128)]);
        ta.bar_mid = vec![0.3; 128];
        let (va, vb) = (VocalState::Unknown, VocalState::Unknown);
        let quick = choose_plan(StyleFamily::QuickCut, &from, &to, &fa, &ta, 128.0, &va, &vb, &[], &[]);
        let gate = GateCtx { vocal_from: va.clone(), vocal_to: vb.clone(), human: false };
        let qr = resolve_with(&quick, &fa, &ta, 128.0, &gate);
        assert!(matches!(quick.style, Style::Cut | Style::EchoOut), "quick-cut style {:?}", quick.style);
        assert!((qr.mix_out_bar - 48.0).abs() <= 4.0, "quick-cut exits after the first drop (~48), got {}", qr.mix_out_bar);
        assert_eq!(qr.mix_in_bar, 32.0, "incoming cut lands on its drop, not in the long intro");
        let auto = choose_plan(StyleFamily::Auto, &from, &to, &fa, &ta, 128.0, &va, &vb, &[], &[]);
        let ar = resolve_with(&auto, &fa, &ta, 128.0, &gate);
        assert!(qr.mix_out_bar <= ar.mix_out_bar, "quick-cut exits no later than the default handoff ({} vs {})", qr.mix_out_bar, ar.mix_out_bar);
        // Entering inside a >8-bar sparse intro is penalized in scoring.
        let long_intro = track(128, &[("intro", 0, 32), ("drop", 32, 96), ("outro", 96, 128)]);
        let good_plan = TransitionPlan { mix_in_bar: Some(32.0), mix_out_bar: Some(48.0), length_bars: Some(1.0), ..auto_plan(&from, &to, Style::Cut) };
        let bad_plan = TransitionPlan { mix_in_bar: Some(8.0), ..good_plan.clone() };
        let good_r = resolve(&good_plan, &fa, &long_intro, 128.0);
        let bad_r = resolve(&bad_plan, &fa, &long_intro, 128.0);
        let score_of = |p: &TransitionPlan, r: &ResolvedPlan| score_resolved_in(StyleFamily::QuickCut, p, r, &from, &to, &fa, &long_intro, 128.0, &va, &vb, &[], &[]);
        assert!(score_of(&good_plan, &good_r) > score_of(&bad_plan, &bad_r) + 0.2, "entering a long sparse intro should be penalized");
    }
}
