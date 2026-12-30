Waddle 1.2.0 for Apple silicon (macOS 13.3 or newer). Built on GitHub Actions from this fork's `feature/audio-output-v12` branch.

**This build is unsigned and not notarized.** On first launch, approve it in **System Settings → Privacy & Security → Open Anyway** (macOS 15+) or right-click Waddle in Applications and choose **Open** (macOS 13-14), or run:

    xattr -dr com.apple.quarantine /Applications/Waddle.app

**Install:** open `Waddle-apple-silicon.dmg` and drag Waddle to Applications.

**What's new in 1.2:**

- Band-limited sinc resampling for every rate change (44.1 kHz tracks on a 48 kHz endpoint, tempo/pitch changes and synced sample loops), with a bit-exact pass-through when no conversion is needed.
- Look-ahead true-peak limiter on the master bus: peaks (including inter-sample peaks) held to -1 dBFS with a ~120 ms release; signals under the ceiling pass through untouched.
- EBU R128 loudness measurement and track loudness trim in the mix planner; `beat-this` beat/downbeat tracking with a built-in tempo-grid fallback.
- Source quality grading across Audius, Internet Archive, Jamendo and YouTube: Jamendo asks for FLAC first, YouTube keeps the original AAC stream (MP3 V0 fallback) and low-quality lossy streams are skipped.
- Automix/planner guardrails, repeated-opener fixes, AI panel layout fixes, and isolated OpenCode DJ sessions (sessions and credentials stay out of your global OpenCode history).
- Windows-only in 1.2 (hidden on macOS): WASAPI exclusive output mode ("solo hi-fi") and BlueCaster hi-fi Bluetooth controls. macOS keeps the existing CoreAudio output path; a synced `output_mode: "exclusive"` setting silently falls back to shared output on macOS.

**Checksums:** `Waddle-apple-silicon.dmg.sha256`.

**Limits:** Apple silicon only (no Intel build). Streaming video, Logos radio, and MLX lyrics/vocal separation stay on the upstream macOS code paths. No auto-update: new versions appear on this release page.
