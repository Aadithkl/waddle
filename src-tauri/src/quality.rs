//! Audio quality grading shared by the free music sources.
//!
//! Search results carry a `Quality` so the AI (and the UI) can see whether a
//! stream is lossless, high-bitrate lossy, or too poor to mix. Lossy streams
//! below 128 kbps are marked `low_quality`; the add tools skip those and tell
//! the AI to pick a better result instead.

use serde::{Deserialize, Serialize};

/// Lossy streams under this bitrate are considered bad quality.
pub const LOW_QUALITY_KBPS: f64 = 128.0;
/// Lossy streams at/above this bitrate grade as "high".
pub const HIGH_QUALITY_KBPS: f64 = 256.0;
/// Lossy streams at/above this bitrate grade as "good".
pub const GOOD_QUALITY_KBPS: f64 = 160.0;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Quality {
    /// "lossless" | "high" | "good" | "ok" | "low" | "unknown"
    pub grade: String,
    pub lossless: bool,
    /// Estimated average bitrate in kbps (None when unknown).
    pub bitrate_kbps: Option<u32>,
    /// Short human/AI label, e.g. "FLAC lossless", "MP3 ~320 kbps".
    pub label: String,
    /// True for lossy streams below 128 kbps: skip and pick a better result.
    pub low_quality: bool,
}

impl Default for Quality {
    fn default() -> Self {
        Quality::unknown()
    }
}

impl Quality {
    pub fn lossless(codec: &str) -> Self {
        Quality {
            grade: "lossless".into(),
            lossless: true,
            bitrate_kbps: None,
            label: format!("{codec} lossless"),
            low_quality: false,
        }
    }

    /// Lossy stream with an estimated bitrate in kbps. Numbers are rounded to
    /// whole kbps; None keeps the grade unknown but not "low".
    pub fn lossy(codec: &str, kbps: Option<f64>) -> Self {
        match kbps.filter(|k| k.is_finite() && *k > 0.0) {
            Some(k) => {
                let k = k.round() as u32;
                let grade = if k as f64 >= HIGH_QUALITY_KBPS {
                    "high"
                } else if k as f64 >= GOOD_QUALITY_KBPS {
                    "good"
                } else if k as f64 >= LOW_QUALITY_KBPS {
                    "ok"
                } else {
                    "low"
                };
                Quality {
                    grade: grade.into(),
                    lossless: false,
                    bitrate_kbps: Some(k),
                    label: format!("{codec} ~{k} kbps"),
                    low_quality: grade == "low",
                }
            }
            None => Quality {
                grade: "unknown".into(),
                lossless: false,
                bitrate_kbps: None,
                label: format!("{codec} (bitrate checked on add)"),
                low_quality: false,
            },
        }
    }

    pub fn unknown() -> Self {
        Quality { grade: "unknown".into(), lossless: false, bitrate_kbps: None, label: "quality unknown".into(), low_quality: false }
    }

    /// Ordering key for "best first": lossless above everything, then known
    /// lossy streams by bitrate, with unknown quality last.
    pub fn rank(&self) -> (u8, u32) {
        let tier = if self.lossless { 2 } else if self.grade == "unknown" { 0 } else { 1 };
        (tier, self.bitrate_kbps.unwrap_or(0))
    }
}

/// Estimated average bitrate in kbps from a byte size and duration.
pub fn estimate_kbps(size_bytes: u64, duration_secs: f64) -> Option<f64> {
    if size_bytes == 0 || !(duration_secs.is_finite() && duration_secs > 0.0) {
        return None;
    }
    Some(size_bytes as f64 * 8.0 / duration_secs / 1000.0)
}

/// Map an Internet Archive / metadata format name to (codec label, lossless).
pub fn codec_from_format(format: &str) -> Option<(&'static str, bool)> {
    let f = format.trim().to_ascii_lowercase();
    if f.is_empty() {
        return None;
    }
    if f.contains("flac") {
        Some(("FLAC", true))
    } else if f.contains("wave") || f == "wav" {
        Some(("WAV", true))
    } else if f.contains("aiff") || f == "aif" {
        Some(("AIFF", true))
    } else if f.contains("apple lossless") || f.contains("alac") {
        Some(("ALAC", true))
    } else if f.contains("aac") || f.contains("m4a") {
        Some(("AAC", false))
    } else if f.contains("mp3") || f.contains("mpeg") {
        Some(("MP3", false))
    } else if f.contains("ogg") || f.contains("vorbis") {
        Some(("Ogg Vorbis", false))
    } else if f.contains("opus") {
        Some(("Opus", false))
    } else {
        None
    }
}

/// Grade a file from its format string, byte size, duration and optional
/// metadata bitrate (kbps). Returns None for non-audio formats.
pub fn from_format(format: &str, size_bytes: u64, duration_secs: f64, meta_kbps: Option<f64>) -> Option<Quality> {
    let (codec, lossless) = codec_from_format(format)?;
    if lossless {
        return Some(Quality::lossless(codec));
    }
    let kbps = meta_kbps.filter(|k| k.is_finite() && *k > 0.0).or_else(|| estimate_kbps(size_bytes, duration_secs));
    Some(Quality::lossy(codec, kbps))
}

/// Sniff the codec from the first bytes of a downloaded stream.
pub fn sniff_codec(bytes: &[u8]) -> Option<(&'static str, bool)> {
    if bytes.starts_with(b"fLaC") {
        Some(("FLAC", true))
    } else if bytes.starts_with(b"RIFF") && bytes.len() >= 12 && &bytes[8..12] == b"WAVE" {
        Some(("WAV", true))
    } else if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        Some(("AAC", false))
    } else if bytes.starts_with(b"OggS") {
        Some(("Ogg Vorbis", false))
    } else if bytes.starts_with(b"ID3") || (bytes.len() >= 2 && bytes[0] == 0xff && (bytes[1] & 0xe0) == 0xe0) {
        Some(("MP3", false))
    } else {
        None
    }
}

/// Grade downloaded bytes using their magic bytes and the track duration.
pub fn from_bytes(bytes: &[u8], duration_secs: f64) -> Quality {
    match sniff_codec(bytes) {
        Some((codec, true)) => Quality::lossless(codec),
        Some((codec, false)) => Quality::lossy(codec, estimate_kbps(bytes.len() as u64, duration_secs)),
        None => Quality::unknown(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grades_lossy_streams_by_bitrate() {
        let hi = Quality::lossy("MP3", Some(320.0));
        assert_eq!((hi.grade.as_str(), hi.bitrate_kbps, hi.low_quality), ("high", Some(320), false));
        assert_eq!(hi.label, "MP3 ~320 kbps");
        let ok = Quality::lossy("AAC", Some(130.0));
        assert_eq!((ok.grade.as_str(), ok.low_quality), ("ok", false));
        let low = Quality::lossy("MP3", Some(96.0));
        assert_eq!((low.grade.as_str(), low.low_quality), ("low", true));
        let good = Quality::lossy("MP3", Some(192.0));
        assert_eq!(good.grade, "good");
        assert!(!good.low_quality);
    }

    #[test]
    fn lossless_ranks_above_lossy() {
        assert!(Quality::lossless("FLAC").rank() > Quality::lossy("MP3", Some(320.0)).rank());
        assert!(Quality::lossy("MP3", Some(320.0)).rank() > Quality::lossy("MP3", Some(192.0)).rank());
        assert!(Quality::lossy("MP3", Some(192.0)).rank() > Quality::lossy("MP3", Some(96.0)).rank());
        assert!(Quality::lossy("MP3", Some(96.0)).rank() > Quality::unknown().rank());
        assert_eq!(codec_from_format("MPEG-4 AAC"), Some(("AAC", false)));
        assert_eq!(codec_from_format("VBR MP3"), Some(("MP3", false)));
    }

    #[test]
    fn format_and_size_estimation() {
        let q = from_format("VBR MP3", 4_500_000, 180.0, None).unwrap();
        assert_eq!(q.bitrate_kbps, Some(200));
        let f = from_format("FLAC", 30_000_000, 180.0, None).unwrap();
        assert!(f.lossless && !f.low_quality);
        assert!(from_format("64Kbps MP3", 480_000, 60.0, None).unwrap().low_quality);
        assert_eq!(from_format("JPEG", 1000, 10.0, None), None);
        assert_eq!(estimate_kbps(0, 10.0), None);
    }

    #[test]
    fn sniffs_downloaded_bytes() {
        assert_eq!(sniff_codec(b"fLaC\0\0"), Some(("FLAC", true)));
        assert_eq!(sniff_codec(b"RIFF\0\0\0\0WAVEfmt "), Some(("WAV", true)));
        assert_eq!(sniff_codec(b"\0\0\0\x18ftypM4A "), Some(("AAC", false)));
        assert_eq!(sniff_codec(b"ID3\x04\0"), Some(("MP3", false)));
        assert_eq!(sniff_codec(b"\xff\xfb\x90\0"), Some(("MP3", false)));
        assert_eq!(sniff_codec(b"junk"), None);
        let mut mp3 = vec![0u8; 320_000];
        mp3[0] = 0xff;
        mp3[1] = 0xfb;
        let q = from_bytes(&mp3, 20.0);
        assert_eq!(q.bitrate_kbps, Some(128));
        assert!(!q.low_quality, "128 kbps is acceptable");
    }
}
