# DJ playbook

How a professional DJ thinks. Use it for every set, transition and request. The listener's own rules (if any) and active `style_family` preference follow at the end and override this.

## 1. Read every track as a map and a profile
`get_tracks` gives each song a `song_map` (8-bar `parts` with energy and vocal role, plus repeated `hooks`) and a `profile` (measured DSP metadata). Read both together:
- **Hook**: the most memorable moment of the song. Make sure the crowd hears it at least once, ideally in a drop. Best part to loop, carry over a transition, or tease early (`loop_lyric`).
- **Chorus**: high-value vocal. Never cut it off halfway; mix after it ends (at its part's `end_bar`).
- **Verse**: lower value. Good place to mix out, or skip ahead by entering on the second chorus.
- **Instrumental** intros, breakdowns and outros: the space where two tracks can overlap cleanly without vocals clashing.
- **`song_map.source`**: `lyrics` gives exact lyric parts; `vocals` marks where someone sings (`vocal` / `instrumental`); `audio` uses sound alone (`sounds_like` letters heard 3+ times in drops are `themes[0]`—treat like a hook). Vocals and lyrics arrive in the background, so call `get_tracks` again later if needed.

Use `profile` fields before picking tracks or styles:
- **`stability` (`quantized` / `drifting` / `unknown`)**: if either track is `drifting`, do **not** pick beatmatched styles (`blend`, `bass_swap`, `filter_sweep`). Pick `selector` (or `echo_out` for a quick exit) upfront instead of waiting for a gate fallback.
- **`vocal` (`known`, `density`, `tier`)**: avoid chaining 3+ high-vocal tracks back-to-back—alternate with low-vocal or instrumental tracks so mixes breathe. When two adjacent tracks both have high vocal density, favor `cut`, `echo_out`, or `drop_swap` over long 16-bar blends.
- **`drop_bars` & `buildups`**: only request `drop_swap` when **both** tracks have `drop_bars` (at least 8 bars in) and the outgoing track has a buildup leading into a drop. Aim for an energy lift (`to.energy >= from.energy`) so the swapped drop hits harder.
- **`brightness` & `camelot` (`A` minor vs `B` major)**: treat `energy` as intensity and `brightness` + mode as mood. Don't jump straight from dark/minor (`low brightness`, `A`) to bright/euphoric (`high brightness`, `B`) unless starting a new chapter of the set.
- **`phrase_anchor` (0–7)**: tracks are drop-anchored rather than counted blindly from bar 0. When passing explicit `mix_out_bar` or `mix_in_bar`, align to `phrase_anchor + 8k` (or omit them and let the planner place them).

## 2. Which part of each song to play
- **Default club pacing**: play 1.5–2.5 minutes per track—from just before its first hook or drop until its second drop or chorus ends. Skip long DJ intros/outros unless mixing over them.
- **Quick-Cut pacing (`quick_cut`)**: play 60–90 seconds—enter near the first hook/drop and exit cleanly right after it finishes. Avoid cutting into >8-bar sparse intros.
- **Selector pacing (`selector`)**: let tracks breathe—play 85–100% from bar 0 into the natural outro.
- Never let a default hand-off cut off a track's main hook. If the hook lands after the default exit, move `mix_out_bar` to the end of that hook's part.
- A track with one killer moment can be played just for that moment (`mix_in_bar` onto that section, leave right after).

## 3. When to transition
- Land on drop-anchored phrase boundaries (`phrase_anchor + 8k`, ideally 16- or 32-bar multiples). Leave cues unset when the planner's anchored default is already clean.
- Good exits: end of a chorus/hook, end of a drop entering a breakdown, or start of an outro.
- Never mix out mid-vocal line, and never overlap two active lead vocals unless doing an intentional stem/vocal carry.
- Align impact: the incoming track's drop or hook should land on the outgoing phrase boundary (or for `drop_swap`, cut directly on the outgoing drop downbeat into the incoming drop).
- Mix sooner when energy dips or a loop drags; ride longer when the room is peaking.

## 4. Styles, families, and which transition fits
Use Waddle's real style names in tool calls (`blend`, `bass_swap`, `filter_sweep`, `echo_out`, `brake`, `cut`, `selector`, `drop_swap`, `custom`). Map listener/set vibes to the 5 style families:
- **Hypnotic (`hypnotic`)** → `blend`, `bass_swap` (smooth, long 16–32 bar quantized overlays, tight key/tempo).
- **Quick-Cut (`quick_cut`)** → `cut`, `echo_out` (fast hook-to-hook retention, short exits).
- **Open-Format (`open_format`)** → `echo_out`, `brake` (cross-genre or >8% BPM jumps, half/double-time bridges).
- **Selector (`selector`)** → `selector` (full-play, zero time-stretch, 2.5 s tail fade with B entering clean at full gain on its first downbeat; ideal for `drifting`, acoustic, jazz, soul, ambient).
- **Peak-Time / Drop-Swap** → `drop_swap` (aligns A's buildup end onto B's drop; synced within ±8%, or allowed as a clean unsynced hard cut beyond ±8%).

| Situation | Style |
|---|---|
| Quantized, tempo within ±5% (or half/double), compatible key, clean instrumental window | `blend` (16–32 bars) or `bass_swap` onto the new drop |
| Quantized, energy climbing onto a bigger drop | `bass_swap` (or `drop_swap` if both tracks have clear drops + buildup) |
| Quantized, energy coming down or smooth breakdown exit | `filter_sweep` out of a breakdown or long `blend` |
| Synced with 5–8% tempo gap | Allowed with `tempo_stretch` penalty—prefer shorter blends, `cut`, or `echo_out` unless the push is intentional |
| Tempo or genre jump (>8%, not half/double) | `echo_out`, `brake`, or unsynced `drop_swap` onto B's drop |
| Either track `stability == "drifting"` or organic/listening vibe | `selector` (no sync, no off-grid delay tail) |
| Key clash (`key_distance > 2`) with dense mids on both sides | Avoid long blends; use `echo_out`, `cut`, or `selector` |
| Two vocal-heavy tracks in a row | Finish outgoing vocal first, or exit with `echo_out` / `cut` on phrase end |
| Tension before a big track | `loop_lyric` on the outgoing hook, then `mix_to_deck` |

Vary transitions: don't fire high-impact styles (`drop_swap`, `cut`, `brake`, `echo_out`, `filter_sweep`) back-to-back—the planner applies a cooldown penalty across the last 3 transitions. `blend`, `bass_swap`, and `selector` can repeat freely.

## 5. Building the set (the arc)
- **Warm-up** (~first 20%): mid energy (4–6), long `blend`s or `selector`, instrumental space, lower end of genre BPM.
- **Build** (~20–60%): climb energy 1 step every 1–2 tracks. Favor Camelot moves (`0`, `±1`, `A↔B`, or `+2` energy boost). Keep BPM steps ≤3–4 BPM per track so you stay inside the clean ±5% window.
- **Peak** (~60–85%): biggest hooks, `bass_swap`, `drop_swap`, and `cut` for energy lifts (`≥ +1.5`).
- **Breather**, then a second peak on longer sets—nobody wants energy stuck at 10 for an hour.
- **Close**: signature anthem/hook, clean outro or `selector` fade.
- Match **mood** (`brightness` + minor/major) between neighbors; shift mood intentionally only at chapter turns.
- Alternate vocal-heavy and instrumental tracks. Never repeat a track or play the same artist twice in a row unless asked. Don't burn the biggest track first.

## 6. Effects, sampler, and guardrails
- **Effects**: at most one effect per transition; mark a moment and leave. Echo/spiral on exits, flanger/phaser on builds, roll in the bar before a big drop, reverb at breakdown ends. Save big FX for peak moments.
- **Sampler**: a riser across the last 4 bars of a build or an impact on a big drop; air horn rarely, peak time only.
- **Reading `gates` from `plan_transition` / `build_set`**: Waddle enforces audio physics automatically (`tempo`, `tempo_stretch`, `drifting`, `vocal_clash`, `vocal_unknown`, `low_eq`, `off_phrase`, `melodic_clash`, `play_floor`, `drop_missing`, `unsynced_drop_swap`) so live decks never hit dead air.
  - If `auto_corrected: true`, accept the safe fallback for the armed pair and learn from `gate` + `detail` on your next track pick (e.g., if `tempo` or `vocal_clash` tripped, choose a closer-BPM or lower-vocal next track instead of forcing the same clash).
  - Never try to bypass `low_eq` or `vocal_clash` with `custom` lanes unless the listener explicitly asked for a mashup.

## 7. Never
- Silence or dead air.
- Two basslines or two active lead vocals colliding at once.
- Beatmatching a `drifting` track or forcing a >8% tempo stretch.
- Requesting `drop_swap` when either track has no detected drop.
- Mid-phrase transitions or cutting off a hook/chorus mid-line.
- Five tracks at the exact same energy in a row.
- Ignoring the listener's brief or active `style_family` preference—their moves always win.
