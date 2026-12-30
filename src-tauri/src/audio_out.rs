//! Output profile ("DJ profile") and the Windows WASAPI exclusive backend.
//!
//! Most of this file is portable: output-mode parsing, the A2DP-vs-hands-free
//! endpoint heuristic, PCM packing with TPDF dither, and buffer sizing. The
//! `imp` module is the Windows-only exclusive stream (IAudioClient in
//! `AUDCLNT_SHAREMODE_EXCLUSIVE`, event-driven). On other platforms
//! `open_exclusive` simply reports that exclusive output is unavailable so the
//! engine falls back to the normal shared cpal stream.
//!
//! Design notes:
//! - Exclusive mode bypasses the Windows mixer / APOs / enhancements and lets
//!   Waddle pick a PCM format the endpoint accepts (float32, int32, 24-in-32,
//!   24-bit packed, int16) and a rate (highest sample rate the endpoint accepts,
//!   trying 384 → 352.8 → 192 → 176.4 → 96 → 88.2 → 48 → 44.1 → 32 kHz). It is probed
//!   per endpoint and never assumed: Bluetooth A2DP endpoints reject exclusive
//!   mode and are served by the shared cpal path instead. Exclusive mode is
//!   stereo-only (no separate cue output) and always uses the device's default
//!   period, so `buffer_size` only applies to the shared cpal path.
//! - Integer formats get TPDF dither at their native word length (16/24/32-bit).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// How Waddle opens the output device.
/// - `Auto` (the default "DJ profile"): concurrent-safe shared Windows mixer,
///   so videos, browsers, BlueCaster and OBS keep working while Waddle is live.
/// - `Shared`: same explicit shared mixer.
/// - `Exclusive`: solo WASAPI exclusive (highest supported rate, bypasses the
///   Windows mixer) — blocks other apps on that endpoint while Waddle holds it.
///
/// Parsing is lenient: aliases (`direct`, `bit-perfect`) map to `Exclusive`,
/// and unknown/blank values fall back to `Auto`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputMode {
    Auto,
    Shared,
    Exclusive,
}

impl OutputMode {
    pub fn parse(value: Option<&str>) -> OutputMode {
        match value.unwrap_or("").trim().to_ascii_lowercase().as_str() {
            "shared" | "mixer" => OutputMode::Shared,
            "exclusive" | "direct" | "bitperfect" | "bit-perfect" => OutputMode::Exclusive,
            _ => OutputMode::Auto,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            OutputMode::Auto => "auto",
            OutputMode::Shared => "shared",
            OutputMode::Exclusive => "exclusive",
        }
    }
}

/// What the output-mode policy decides before any device is opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputPlan {
    /// Try WASAPI exclusive; auto falls back to shared on failure, explicit errors out.
    TryExclusive,
    /// Open the normal shared cpal stream.
    Shared,
    /// Explicit exclusive was requested while cue/extra routing needs the shared path.
    UnsupportedCue,
}

/// Virtual cable / loopback endpoints (VB-CABLE, VoiceMeeter, Virtual Audio
/// Cable). Auto mode keeps them on the shared mixer so capture tools can record
/// what Waddle plays; the "Capture Mode" toggle is the explicit override for
/// ordinary speakers/headphones when BlueCaster/OBS captures the output.
pub fn is_virtual_cable(name: &str) -> bool {
    let l = name.to_ascii_lowercase();
    [
        "vb-audio",
        "vb audio",
        "vb-cable",
        "cable input",
        "cable output",
        "voicemeeter",
        "virtual audio cable",
        "virtual cable",
    ]
    .iter()
    .any(|p| l.contains(p))
}

/// Pure output-mode policy:
/// - `shared` always uses the shared mixer;
/// - `auto` tries exclusive only on Windows, only for stereo endpoints (no
///   `cue_out`, `master_out` untouched or `[0,1]`) and never for virtual cables,
///   otherwise uses shared;
/// - `exclusive` requires Windows + stereo endpoint, otherwise the caller gets
///   a specific error instead of silently losing cue output.
/// Candidate exclusive-mode sample rates, highest first. An explicit setting
/// wins; otherwise all standard rates (384 → 32 kHz, plus the endpoint's mix
/// rate) are offered in descending order so the DJ profile uses the highest
/// rate the DAC accepts and steps down only when the endpoint rejects one.
pub fn rate_candidates(explicit: Option<u32>, mix_rate: Option<u32>) -> Vec<u32> {
    if let Some(r) = explicit.filter(|r| *r > 0) {
        return vec![r];
    }
    let mut v: Vec<u32> = vec![384_000, 352_800, 192_000, 176_400, 96_000, 88_200, 48_000, 44_100, 32_000];
    if let Some(m) = mix_rate.filter(|m| *m > 0) {
        if !v.contains(&m) {
            v.push(m);
        }
    }
    v.sort_by(|a, b| b.cmp(a));
    v.dedup();
    v
}

/// Pure output-mode policy:
/// - `auto` and `shared` always use the shared mixer — concurrent-safe, so
///   other apps and loopback capture keep working while Waddle is live (this
///   also covers virtual cables like VB-Cable / CABLE Input);
/// - `exclusive` (opt-in solo hi-fi) requires Windows + a stereo endpoint (no
///   `cue_out`, `master_out` untouched or `[0,1]`); otherwise the caller gets a
///   specific error instead of silently losing cue output. `_virtual_endpoint`
///   does not block an explicit exclusive request.
pub fn plan_output(mode: OutputMode, stereo_only: bool, windows: bool, _virtual_endpoint: bool) -> OutputPlan {
    if mode != OutputMode::Exclusive {
        return OutputPlan::Shared;
    }
    // WASAPI exclusive exists only on Windows. A settings file carried over from
    // a Windows machine can still say "exclusive"; off Windows fall back to the
    // shared CoreAudio path instead of refusing to play.
    if !windows {
        return OutputPlan::Shared;
    }
    if !stereo_only {
        return OutputPlan::UnsupportedCue;
    }
    OutputPlan::TryExclusive
}

// ---------------------------------------------------------------- endpoint heuristics

fn is_voice_endpoint(name: &str) -> bool {
    let l = name.to_ascii_lowercase();
    l.starts_with("headset (") || l.contains("hands-free") || l.contains("handsfree") || l.contains(" hfp")
}

/// Lower-cased device part inside the first parentheses, minus Windows'
/// hands-free / stereo suffixes, so "Headset (Moondrop Space Travel
/// Hands-Free AG Audio)" and "Headphones (Moondrop Space Travel Stereo)"
/// compare equal.
fn endpoint_core(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    let core = lower
        .split_once('(')
        .and_then(|(_, rest)| rest.rsplit_once(')').map(|(inside, _)| inside))
        .unwrap_or(lower.as_str());
    let mut s = core.trim().to_string();
    for suffix in [" hands-free ag audio", " hands-free", " stereo", " a2dp", " hfp"] {
        if let Some(stripped) = s.strip_suffix(suffix) {
            s = stripped.trim().to_string();
        }
    }
    s
}

/// Pick the stereo A2DP endpoint when the requested/system-default endpoint is
/// a Bluetooth hands-free (HFP) one: HFP is mono and low bitrate (8/16 kHz),
/// while the A2DP "Headphones (…)" endpoint carries the music codec.
///
/// `selected` is the configured device name, `default` the current system
/// default name, `available` every active output endpoint name. Returns the
/// endpoint to open (or `selected`/`default` unchanged when no better peer
/// exists, or `None` when there is nothing to resolve).
pub fn prefer_a2dp(selected: Option<&str>, default: Option<&str>, available: &[String]) -> Option<String> {
    let chosen = selected.map(str::to_string).or_else(|| default.map(str::to_string))?;
    if !is_voice_endpoint(&chosen) {
        return Some(chosen);
    }
    // Direct "Headset (X)" -> "Headphones (X)" swap first.
    if chosen.starts_with("Headset (") {
        let swapped = format!("Headphones ({})", &chosen["Headset (".len()..]);
        if let Some(hit) = available.iter().find(|n| n.eq_ignore_ascii_case(&swapped)) {
            return Some(hit.clone());
        }
    }
    let core = endpoint_core(&chosen);
    if !core.is_empty() {
        if let Some(hit) = available
            .iter()
            .find(|n| !is_voice_endpoint(n) && n.to_ascii_lowercase().starts_with("headphones (") && endpoint_core(n) == core)
        {
            return Some(hit.clone());
        }
    }
    Some(chosen)
}

// ---------------------------------------------------------------- PCM packing + dither

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PcmFormat {
    /// 32-bit IEEE float (no conversion needed from the engine).
    F32,
    /// 32-bit signed PCM.
    I32,
    /// 24 valid bits in a 32-bit signed container (WAVEFORMATEXTENSIBLE wValidBitsPerSample = 24).
    I24,
    /// 24-bit signed PCM packed in 3 bytes (some DACs accept this but not 24-in-32 or float).
    I24Packed,
    /// 16-bit signed PCM.
    I16,
}

impl PcmFormat {
    /// Bytes per sample in the output buffer.
    pub fn container_bytes(self) -> usize {
        match self {
            PcmFormat::F32 | PcmFormat::I32 | PcmFormat::I24 => 4,
            PcmFormat::I24Packed => 3,
            PcmFormat::I16 => 2,
        }
    }

    pub fn block_align(self, channels: u16) -> u16 {
        self.container_bytes() as u16 * channels
    }

    pub fn name(self) -> &'static str {
        match self {
            PcmFormat::F32 => "f32",
            PcmFormat::I32 => "i32",
            PcmFormat::I24 => "i24",
            PcmFormat::I24Packed => "i24p",
            PcmFormat::I16 => "i16",
        }
    }

    /// Preference order for exclusive negotiation: float first (lossless from
    /// the engine's f32 bus), then the widest integer words.
    pub const CANDIDATES: [PcmFormat; 5] = [PcmFormat::F32, PcmFormat::I32, PcmFormat::I24, PcmFormat::I24Packed, PcmFormat::I16];
}

/// Deterministic-enough xorshift TPDF dither source. Standard 2 LSB peak-to-peak
/// triangular noise on integer outputs; harmless at 24/32-bit, useful at 16-bit.
pub struct Dither {
    state: u64,
}

impl Default for Dither {
    fn default() -> Self {
        Self::new()
    }
}

impl Dither {
    pub fn new() -> Self {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9_7F4A_7C15)
            ^ ((std::process::id() as u64) << 32 | 0x1234_5678);
        Dither { state: seed | 1 }
    }

    #[inline]
    fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.state = x;
        x
    }

    /// Triangular (TPDF) dither in [-1, 1] LSB.
    #[inline]
    pub fn tpdf(&mut self) -> f32 {
        let a = (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64;
        let b = (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64;
        (a - b) as f32
    }
}

#[inline]
fn quantize(x: f32, dither: &mut Dither, scale: f64, min: i64, max: i64) -> i64 {
    let d = if x == 0.0 { 0.0 } else { dither.tpdf() as f64 };
    let v = (x.clamp(-1.0, 1.0) as f64 * scale + d).round();
    v.clamp(min as f64, max as f64) as i64
}

/// Convert interleaved stereo f32 samples into the endpoint's PCM format.
/// `out` must be at least `src.len() * fmt.container_bytes()` bytes long.
pub fn encode_pcm(src: &[f32], fmt: PcmFormat, out: &mut [u8], dither: &mut Dither) {
    let cb = fmt.container_bytes();
    debug_assert!(out.len() >= src.len() * cb);
    match fmt {
        PcmFormat::F32 => {
            for (i, &x) in src.iter().enumerate() {
                let b = x.to_le_bytes();
                let o = i * 4;
                out[o..o + 4].copy_from_slice(&b);
            }
        }
        PcmFormat::I32 => {
            for (i, &x) in src.iter().enumerate() {
                let q = quantize(x, dither, 2_147_483_648.0, i32::MIN as i64, i32::MAX as i64) as i32;
                let o = i * 4;
                out[o..o + 4].copy_from_slice(&q.to_le_bytes());
            }
        }
        PcmFormat::I24 => {
            for (i, &x) in src.iter().enumerate() {
                let q = quantize(x, dither, 8_388_608.0, -8_388_608, 8_388_607) as i32;
                // left-justified 24 valid bits in a 32-bit container
                let container = q << 8;
                let o = i * 4;
                out[o..o + 4].copy_from_slice(&container.to_le_bytes());
            }
        }
        PcmFormat::I24Packed => {
            for (i, &x) in src.iter().enumerate() {
                let q = quantize(x, dither, 8_388_608.0, -8_388_608, 8_388_607) as i32;
                let o = i * 3;
                out[o] = q as u8;
                out[o + 1] = (q >> 8) as u8;
                out[o + 2] = (q >> 16) as u8;
            }
        }
        PcmFormat::I16 => {
            for (i, &x) in src.iter().enumerate() {
                let q = quantize(x, dither, 32_768.0, i16::MIN as i64, i16::MAX as i64) as i16;
                let o = i * 2;
                out[o..o + 2].copy_from_slice(&q.to_le_bytes());
            }
        }
    }
}

/// Exclusive-mode stream duration in 100 ns units.
///
/// In exclusive event-driven mode WASAPI requires the buffer duration and the
/// periodicity to be equal (otherwise Initialize fails with
/// AUDCLNT_E_BUFDURATION_PERIOD_NOT_EQUAL / 0x88890013). The device's default
/// period (from IAudioClient::GetDevicePeriod, typically 10 ms) is the safe
/// value accepted by every driver; the tail of the engine is processed with
/// look-ahead compensated elsewhere, so it is not a latency-sensitive knob.
pub fn exclusive_period_hns(default_hns: i64, min_hns: i64) -> i64 {
    default_hns.max(min_hns).max(1)
}

// ---------------------------------------------------------------- exclusive output (Windows)

/// Metadata for an opened exclusive stream.
#[derive(Clone, Debug)]
pub struct ExclusiveInfo {
    pub device: String,
    pub sample_rate: u32,
    pub format: PcmFormat,
    pub buffer_frames: u32,
    pub latency_ms: f64,
}

/// Handle to the Windows exclusive render thread. `start()` must be called
/// after the engine has adopted the stream's sample rate; dropping stops and
/// joins the thread.
pub struct ExclusiveOutput {
    stop: Arc<AtomicBool>,
    start_tx: Option<std::sync::mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl ExclusiveOutput {
    pub fn start(&mut self) -> Result<(), String> {
        if let Some(tx) = self.start_tx.take() {
            tx.send(()).map_err(|_| "exclusive audio thread stopped before start".to_string())?;
        }
        Ok(())
    }
}

impl Drop for ExclusiveOutput {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.start_tx.take();
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

#[cfg(not(windows))]
pub fn open_exclusive(
    _device: Option<&str>,
    _want_rate: Option<u32>,
    _want_buffer: Option<u32>,
    _fill: Box<dyn FnMut(&mut [f32]) + Send>,
    _on_error: Box<dyn Fn(String) + Send>,
) -> Result<(ExclusiveOutput, ExclusiveInfo), String> {
    Err("exclusive output is only implemented on Windows".into())
}

#[cfg(windows)]
pub fn open_exclusive(
    device: Option<&str>,
    want_rate: Option<u32>,
    want_buffer: Option<u32>,
    fill: Box<dyn FnMut(&mut [f32]) + Send>,
    on_error: Box<dyn Fn(String) + Send>,
) -> Result<(ExclusiveOutput, ExclusiveInfo), String> {
    imp::open(device, want_rate, want_buffer, fill, on_error)
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::ffi::c_void;
    use std::mem;
    use std::sync::mpsc::{self, Receiver};

    use windows::core::PCWSTR;
    use windows::Win32::Devices::Properties;
    use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows::Win32::Media::Audio::{
        IAudioClient, IAudioRenderClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0,
    };
    use windows::Win32::Media::{Audio, KernelStreaming, Multimedia};
    use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ};
    use windows::Win32::System::Threading::{CreateEventW, GetCurrentThreadId, SetThreadPriority, WaitForSingleObject, THREAD_PRIORITY_TIME_CRITICAL};
    use windows::Win32::System::Variant::VT_LPWSTR;

    thread_local! {
        /// 0 = not tried, 1 = initialized by us, 2 = already initialized elsewhere.
        static COM_STATE: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
    }

    /// Initialize COM (MTA) once per thread. Returns true when this call owns a
    /// CoInitializeEx reference that must be balanced with CoUninitialize on the
    /// same thread. RPC_E_CHANGED_MODE (already STA) is treated as "ready".
    fn com_init() -> bool {
        COM_STATE.with(|c| {
            if c.get() != 0 {
                return false;
            }
            let r = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            if r.is_ok() {
                c.set(1);
                true
            } else {
                c.set(2);
                false
            }
        })
    }

    /// Caller note: the calling thread should be a plain worker without STA COM
    /// state (the engine's `audio-out` thread is). COM is initialised MTA once
    /// per thread here; that apartment reference lives as long as the thread.
    pub(super) fn open(
        device: Option<&str>,
        want_rate: Option<u32>,
        _want_buffer: Option<u32>,
        fill: Box<dyn FnMut(&mut [f32]) + Send>,
        on_error: Box<dyn Fn(String) + Send>,
    ) -> Result<(ExclusiveOutput, ExclusiveInfo), String> {
        // Exclusive event-driven streams always use the device's default period
        // (buffer == period is required by WASAPI); buffer_size only applies to
        // the shared cpal path.
        com_init();
        unsafe {
            let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| format!("WASAPI enumerator unavailable: {e}"))?;
            let (dev, name) = find_device(&enumerator, device)?;
            let client: IAudioClient = dev
                .Activate(CLSCTX_ALL, None)
                .map_err(|e| format!("couldn't activate output '{name}': {e}"))?;

            let mix_rate = mix_format_rate(&client);
            let (fmt, rate) = pick_format(&client, want_rate, mix_rate)
                .ok_or_else(|| format!("'{name}' does not accept a common exclusive-mode format (Bluetooth and some DSP endpoints are shared-mode only)"))?;

            let mut default_period = 0i64;
            let mut min_period = 0i64;
            let _ = client.GetDevicePeriod(Some(&mut default_period), Some(&mut min_period));
            if default_period <= 0 {
                default_period = 100_000; // 10 ms fallback
            }
            if min_period <= 0 {
                min_period = 30_000; // 3 ms fallback
            }
            // Exclusive + EVENTCALLBACK: buffer duration and periodicity must match.
            let period_hns = exclusive_period_hns(default_period, min_period);

            let wfx = wave_format(rate, fmt);
            let format_ptr = &wfx.Format as *const WAVEFORMATEX;
            client
                .Initialize(Audio::AUDCLNT_SHAREMODE_EXCLUSIVE, Audio::AUDCLNT_STREAMFLAGS_EVENTCALLBACK, period_hns, period_hns, format_ptr, None)
                .map_err(|e| format!("exclusive mode rejected by '{name}': {e}"))?;

            let buffer_frames = client.GetBufferSize().map_err(|e| format!("GetBufferSize: {e}"))?;
            let event = CreateEventW(None, false, false, PCWSTR::null()).map_err(|e| format!("CreateEvent: {e}"))?;
            if let Err(e) = client.SetEventHandle(event) {
                let _ = CloseHandle(event);
                return Err(format!("SetEventHandle: {e}"));
            }
            let render: IAudioRenderClient = match client.GetService::<IAudioRenderClient>() {
                Ok(r) => r,
                Err(e) => {
                    let _ = CloseHandle(event);
                    return Err(format!("IAudioRenderClient: {e}"));
                }
            };

            let info = ExclusiveInfo {
                device: name,
                sample_rate: rate,
                format: fmt,
                buffer_frames,
                latency_ms: buffer_frames as f64 / rate as f64 * 1000.0,
            };

            let stop = Arc::new(AtomicBool::new(false));
            let (start_tx, start_rx) = mpsc::channel::<()>();
            let thread_stop = stop.clone();
            let block_align = fmt.block_align(2) as usize;
            let mut shared = Shared { client, render, event, buffer_frames, fmt, block_align };
            let thread = std::thread::Builder::new()
                .name("wasapi-exclusive".into())
                .spawn(move || {
                    // COM is initialised for this render thread here and released only
                    // after `Shared` (and its COM interfaces) has been dropped.
                    let com_owned = com_init();
                    render_loop(&mut shared, start_rx, thread_stop, fill, on_error);
                    drop(shared);
                    if com_owned {
                        CoUninitialize();
                    }
                })
                .map_err(|e| format!("spawn exclusive audio thread: {e}"))?;

            Ok((ExclusiveOutput { stop, start_tx: Some(start_tx), thread: Some(thread) }, info))
        }
    }

    struct Shared {
        client: IAudioClient,
        render: IAudioRenderClient,
        event: HANDLE,
        buffer_frames: u32,
        fmt: PcmFormat,
        block_align: usize,
    }
    // The handle moves once into the render thread right after creation; it is
    // never shared between threads. COM interfaces are only touched there.
    unsafe impl Send for Shared {}

    impl Drop for Shared {
        fn drop(&mut self) {
            // Covers normal exit, early returns and a failed thread spawn alike.
            unsafe {
                let _ = CloseHandle(self.event);
            }
        }
    }

    fn render_loop(
        s: &mut Shared,
        start_rx: Receiver<()>,
        stop: Arc<AtomicBool>,
        mut fill: Box<dyn FnMut(&mut [f32]) + Send>,
        on_error: Box<dyn Fn(String) + Send>,
    ) {
        // Wait until the engine has adopted the stream format.
        if start_rx.recv().is_err() {
            return;
        }
        unsafe {
            let _ = SetThreadPriority(HANDLE(GetCurrentThreadId() as isize), THREAD_PRIORITY_TIME_CRITICAL);
            if let Err(e) = s.client.Start() {
                on_error(format!("exclusive Start: {e}"));
                return;
            }
            // Scratch is allocated once outside the hot loop.
            let frames = s.buffer_frames as usize;
            let mut scratch = vec![0f32; frames * 2];
            let mut dither = Dither::new();
            let mut bytes: Vec<u8> = Vec::new();
            while !stop.load(Ordering::Relaxed) {
                let wait = WaitForSingleObject(s.event, 15);
                if wait == WAIT_TIMEOUT {
                    continue;
                }
                if wait != WAIT_OBJECT_0 {
                    on_error("exclusive wait failed".into());
                    break;
                }
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let padding = match s.client.GetCurrentPadding() {
                    Ok(p) => p,
                    Err(e) => {
                        on_error(format!("GetCurrentPadding: {e}"));
                        break;
                    }
                };
                let avail = s.buffer_frames.saturating_sub(padding);
                if avail == 0 {
                    continue;
                }
                let n = avail as usize;
                // The engine callback must never take the render thread down with it:
                // catch a panic, report it, and fall through to Stop/CloseHandle cleanup.
                let filled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fill(&mut scratch[..n * 2])));
                if filled.is_err() {
                    on_error("audio callback panicked".into());
                    break;
                }
                let src = &scratch[..n * 2];
                let ptr = match s.render.GetBuffer(avail) {
                    Ok(p) => p,
                    Err(e) => {
                        on_error(format!("GetBuffer: {e}"));
                        break;
                    }
                };
                if ptr.is_null() {
                    on_error("GetBuffer returned null".into());
                    break;
                }
                let out_len = n * s.block_align;
                if s.fmt == PcmFormat::F32 {
                    // direct f32 write: the engine album is already interleaved stereo f32 LE
                    std::ptr::copy_nonoverlapping(src.as_ptr() as *const u8, ptr, out_len);
                } else {
                    bytes.resize(out_len, 0);
                    encode_pcm(src, s.fmt, &mut bytes, &mut dither);
                    std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, out_len);
                }
                if let Err(e) = s.render.ReleaseBuffer(avail, 0) {
                    on_error(format!("ReleaseBuffer: {e}"));
                    break;
                }
            }
            let _ = s.client.Stop();
        }
        // The caller drops `Shared` after this returns: Drop closes the event,
        // then the caller releases COM.
    }

    unsafe fn find_device(enumerator: &IMMDeviceEnumerator, wanted: Option<&str>) -> Result<(IMMDevice, String), String> {
        if let Some(w) = wanted.filter(|w| !w.is_empty()) {
            let coll = enumerator
                .EnumAudioEndpoints(Audio::eRender, Audio::DEVICE_STATE_ACTIVE)
                .map_err(|e| format!("enumerate outputs: {e}"))?;
            let count = coll.GetCount().map_err(|e| format!("enumerate outputs: {e}"))?;
            for i in 0..count {
                let Ok(d) = coll.Item(i) else { continue };
                let name = friendly_name(&d).unwrap_or_default();
                if name == w {
                    return Ok((d, name));
                }
            }
            return Err(format!("output device '{w}' not found"));
        }
        let dev = enumerator
            .GetDefaultAudioEndpoint(Audio::eRender, Audio::eConsole)
            .map_err(|e| format!("no default output device: {e}"))?;
        let name = friendly_name(&dev).unwrap_or_else(|_| "Output".into());
        Ok((dev, name))
    }

    unsafe fn friendly_name(dev: &IMMDevice) -> Result<String, String> {
        let store = dev.OpenPropertyStore(STGM_READ).map_err(|e| e.to_string())?;
        let value = store
            .GetValue(&Properties::DEVPKEY_Device_FriendlyName as *const _ as *const _)
            .map_err(|e| e.to_string())?;
        let prop = &value.as_raw().Anonymous.Anonymous;
        if prop.vt != VT_LPWSTR.0 {
            return Err("friendly name is not a string".into());
        }
        let ptr = *(&prop.Anonymous as *const _ as *const *const u16);
        if ptr.is_null() {
            return Err("empty friendly name".into());
        }
        let mut len = 0usize;
        while *ptr.add(len) != 0 {
            len += 1;
        }
        Ok(String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len)))
    }

    unsafe fn mix_format_rate(client: &IAudioClient) -> Option<u32> {
        let ptr = client.GetMixFormat().ok()?;
        let rate = (*ptr).nSamplesPerSec;
        CoTaskMemFree(Some(ptr as *const c_void));
        Some(rate)
    }

    fn wave_format(rate: u32, fmt: PcmFormat) -> WAVEFORMATEXTENSIBLE {
        let channels: u16 = 2;
        let (bits, block, valid, is_float): (u16, u16, u16, bool) = match fmt {
            PcmFormat::F32 => (32, 8, 32, true),
            PcmFormat::I32 => (32, 8, 32, false),
            PcmFormat::I24 => (32, 8, 24, false),
            PcmFormat::I24Packed => (24, 6, 24, false),
            PcmFormat::I16 => (16, 4, 16, false),
        };
        WAVEFORMATEXTENSIBLE {
            Format: WAVEFORMATEX {
                wFormatTag: KernelStreaming::WAVE_FORMAT_EXTENSIBLE as u16,
                nChannels: channels,
                nSamplesPerSec: rate,
                nAvgBytesPerSec: rate * block as u32,
                nBlockAlign: block,
                wBitsPerSample: bits,
                cbSize: (mem::size_of::<WAVEFORMATEXTENSIBLE>() - mem::size_of::<WAVEFORMATEX>()) as u16,
            },
            Samples: WAVEFORMATEXTENSIBLE_0 { wValidBitsPerSample: valid },
            // KSAUDIO_SPEAKER_STEREO (FL | FR). DIRECT_OUT (0) is accepted by some
            // drivers in exclusive mode but rejected by USB DAC drivers (e.g. JA11).
            dwChannelMask: 0x3,
            SubFormat: if is_float { Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT } else { KernelStreaming::KSDATAFORMAT_SUBTYPE_PCM },
        }
    }

    unsafe fn supports_exclusive(client: &IAudioClient, fmt: &WAVEFORMATEXTENSIBLE) -> bool {
        // Exclusive mode: pClosestMatch must be NULL (docs); S_FALSE is not an exact match.
        let result = client.IsFormatSupported(Audio::AUDCLNT_SHAREMODE_EXCLUSIVE, &fmt.Format, None);
        !result.is_err() && result != windows::Win32::Foundation::S_FALSE
    }

    /// Pick (format, rate): an explicit `want_rate` if set, otherwise the highest
    /// standard rate the endpoint accepts (384 → 352.8 → 192 → 176.4 → 96 → 88.2
    /// → 48 → 44.1 → 32 kHz, plus its mix rate). At each rate the best word
    /// length is chosen first (f32 → i32 → i24 → i24 packed → i16).
    unsafe fn pick_format(client: &IAudioClient, want_rate: Option<u32>, mix_rate: Option<u32>) -> Option<(PcmFormat, u32)> {
        // Highest rate first (384 → 32 kHz), best word length first at each rate.
        for rate in super::rate_candidates(want_rate, mix_rate) {
            for fmt in PcmFormat::CANDIDATES {
                let wfx = wave_format(rate, fmt);
                if supports_exclusive(client, &wfx) {
                    return Some((fmt, rate));
                }
            }
        }
        None
    }

    /// Diagnostic: for every active render endpoint, which exclusive format
    /// (if any) Waddle's DJ profile would choose, plus a compact reason when
    /// none is accepted (for hardware/Bluetooth compatibility reports).
    pub fn probe_active_endpoints() -> Vec<(String, Option<(PcmFormat, u32)>, String)> {
        com_init();
        let mut out = Vec::new();
        unsafe {
            let Ok(enumerator) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) else {
                return out;
            };
            let Ok(coll) = enumerator.EnumAudioEndpoints(Audio::eRender, Audio::DEVICE_STATE_ACTIVE) else {
                return out;
            };
            let count = coll.GetCount().unwrap_or(0);
            for i in 0..count {
                let Ok(dev) = coll.Item(i) else { continue };
                let name = friendly_name(&dev).unwrap_or_else(|_| format!("endpoint {i}"));
                let info = match dev.Activate::<IAudioClient>(CLSCTX_ALL, None) {
                    Ok(c) => {
                        let mix = mix_format(&c);
                        let chosen = pick_format(&c, None, mix.as_ref().map(|m| m.1));
                        let why = if chosen.is_some() {
                            String::new()
                        } else {
                            diagnostic(&c, mix.as_ref().map(|m| m.1))
                        };
                        (chosen, why)
                    }
                    Err(e) => (None, format!("activate failed: {e}")),
                };
                out.push((name, info.0, info.1));
            }
        }
        out
    }

    /// Mix format summary + first few IsFormatSupported attempts (same highest-first
    /// rate order as `pick_format`), for diagnostics.
    unsafe fn diagnostic(client: &IAudioClient, mix_rate: Option<u32>) -> String {
        let mut s = format!("no exclusive format accepted (mix rate {:?})", mix_rate);
        for rate in super::rate_candidates(None, mix_rate).into_iter().take(5) {
            for fmt in [PcmFormat::F32, PcmFormat::I24, PcmFormat::I16] {
                let wfx = wave_format(rate, fmt);
                let hr = client.IsFormatSupported(Audio::AUDCLNT_SHAREMODE_EXCLUSIVE, &wfx.Format, None);
                s.push_str(&format!("; {}@{} 0x{:08X}", fmt.name(), rate, hr.0 as u32));
            }
        }
        s
    }

    type MixInfo = (String, u32);
    unsafe fn mix_format(client: &IAudioClient) -> Option<MixInfo> {
        let ptr = client.GetMixFormat().ok()?;
        let rate = (*ptr).nSamplesPerSec;
        let channels = (*ptr).nChannels;
        let bits = (*ptr).wBitsPerSample;
        let tag = (*ptr).wFormatTag;
        CoTaskMemFree(Some(ptr as *const c_void));
        Some((format!("{rate} Hz, {channels} ch, {bits} bits, tag 0x{tag:04X}"), rate))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_mode_parses_aliases() {
        assert_eq!(OutputMode::parse(None), OutputMode::Auto);
        assert_eq!(OutputMode::parse(Some("")), OutputMode::Auto);
        assert_eq!(OutputMode::parse(Some("auto")), OutputMode::Auto);
        assert_eq!(OutputMode::parse(Some("Shared")), OutputMode::Shared);
        assert_eq!(OutputMode::parse(Some("exclusive")), OutputMode::Exclusive);
        assert_eq!(OutputMode::parse(Some("bit-perfect")), OutputMode::Exclusive);
        assert_eq!(OutputMode::parse(Some("exclsuive")), OutputMode::Auto, "unknown values are treated as auto");
    }

    #[test]
    fn output_plan_covers_every_mode_and_routing() {
        use OutputMode::{Auto, Exclusive, Shared};
        use OutputPlan::{Shared as PathShared, TryExclusive, UnsupportedCue};
        // Auto and shared are always concurrent-safe shared mixer, even on Windows
        // stereo endpoints (so videos/browsers/BlueCaster keep working while Waddle is live)
        assert_eq!(plan_output(Auto, true, true, false), PathShared);
        assert_eq!(plan_output(Auto, false, true, false), PathShared);
        assert_eq!(plan_output(Shared, true, true, false), PathShared);
        assert_eq!(plan_output(Shared, false, true, false), PathShared);
        assert_eq!(plan_output(Auto, true, true, true), PathShared);
        assert_eq!(plan_output(Auto, false, true, true), PathShared);
        assert_eq!(plan_output(Shared, true, true, true), PathShared);
        // Explicit exclusive: Windows stereo only; virtual cables allowed if explicitly requested
        assert_eq!(plan_output(Exclusive, true, true, false), TryExclusive);
        assert_eq!(plan_output(Exclusive, false, true, false), UnsupportedCue);
        assert_eq!(plan_output(Exclusive, true, true, true), TryExclusive);
        // Other platforms never try exclusive: even an explicit "exclusive" from a
        // synced Windows profile falls back to shared output instead of failing.
        assert_eq!(plan_output(Auto, true, false, false), PathShared);
        assert_eq!(plan_output(Auto, false, false, false), PathShared);
        assert_eq!(plan_output(Auto, true, false, true), PathShared);
        assert_eq!(plan_output(Shared, true, false, false), PathShared);
        assert_eq!(plan_output(Shared, false, false, false), PathShared);
        assert_eq!(plan_output(Exclusive, true, false, false), PathShared);
        assert_eq!(plan_output(Exclusive, false, false, false), PathShared);
    }

    #[test]
    fn rate_candidates_are_highest_first_and_honour_explicit_settings() {
        let auto = rate_candidates(None, Some(48_000));
        assert_eq!(auto.first().copied(), Some(384_000));
        assert!(auto.windows(2).all(|w| w[0] >= w[1]), "not descending: {auto:?}");
        assert!(auto.contains(&192_000) && auto.contains(&96_000) && auto.contains(&44_100));
        let odd = rate_candidates(None, Some(64_000));
        assert_eq!(odd.first().copied(), Some(384_000));
        assert!(odd.contains(&64_000));
        assert_eq!(rate_candidates(Some(96_000), Some(48_000)), vec![96_000]);
        // 0 is not a valid explicit rate: treat as unset and use the auto list
        assert_eq!(rate_candidates(Some(0), Some(48_000)).first().copied(), Some(384_000));
    }

    #[test]
    fn virtual_cables_are_recognised_by_name() {
        assert!(is_virtual_cable("CABLE Input (VB-Audio Virtual Cable)"));
        assert!(is_virtual_cable("CABLE Output (VB-Audio Point)"));
        assert!(is_virtual_cable("VoiceMeeter Input (VB-Audio VoiceMeeter VAIO)"));
        assert!(is_virtual_cable("Virtual Audio Cable"));
        assert!(!is_virtual_cable("Speakers (Realtek(R) Audio)"));
        assert!(!is_virtual_cable("Headphones (JadeAudio JA11)"));
        assert!(!is_virtual_cable("Headphones (Stone 190 Pro)"));
    }

    #[test]
    fn a2dp_endpoint_is_preferred_over_hands_free() {
        let avail = vec![
            "Headset (Stone 190 Pro)".to_string(),
            "Headphones (Stone 190 Pro)".to_string(),
            "Speakers (Realtek(R) Audio)".to_string(),
        ];
        assert_eq!(prefer_a2dp(Some("Headset (Stone 190 Pro)"), None, &avail).as_deref(), Some("Headphones (Stone 190 Pro)"));
        assert_eq!(prefer_a2dp(None, Some("Headset (Stone 190 Pro)"), &avail).as_deref(), Some("Headphones (Stone 190 Pro)"));
        assert_eq!(prefer_a2dp(Some("Headphones (Stone 190 Pro)"), None, &avail).as_deref(), Some("Headphones (Stone 190 Pro)"));
        assert_eq!(prefer_a2dp(Some("Speakers (Realtek(R) Audio)"), None, &avail).as_deref(), Some("Speakers (Realtek(R) Audio)"));
        assert_eq!(prefer_a2dp(None, None, &avail), None);
    }

    #[test]
    fn a2dp_endpoint_handles_windows_suffix_names() {
        let avail = vec![
            "Headset (Moondrop Space Travel Hands-Free AG Audio)".to_string(),
            "Headphones (Moondrop Space Travel Stereo)".to_string(),
            "Speakers (Realtek(R) Audio)".to_string(),
        ];
        let got = prefer_a2dp(Some("Headset (Moondrop Space Travel Hands-Free AG Audio)"), None, &avail);
        assert_eq!(got.as_deref(), Some("Headphones (Moondrop Space Travel Stereo)"));
    }

    #[test]
    fn a2dp_without_a_peer_keeps_the_original_endpoint() {
        let avail = vec!["Headset (Solo)".to_string()];
        assert_eq!(prefer_a2dp(Some("Headset (Solo)"), None, &avail).as_deref(), Some("Headset (Solo)"));
    }

    #[test]
    fn pcm_f32_round_trip_is_exact() {
        let src = [0.0f32, 0.5, -0.5, 1.0, -1.0, 0.123_456];
        let mut out = vec![0u8; src.len() * 4];
        let mut d = Dither::new();
        encode_pcm(&src, PcmFormat::F32, &mut out, &mut d);
        for (i, &x) in src.iter().enumerate() {
            let got = f32::from_le_bytes(out[i * 4..i * 4 + 4].try_into().unwrap());
            assert_eq!(got, x);
        }
    }

    #[test]
    fn pcm_i16_and_i24_are_in_range_and_clamped() {
        let src = [0.0f32, 0.5, -0.5, 1.0, -1.0, 2.0, -2.0, 0.001];
        let mut d = Dither::new();
        let mut o16 = vec![0u8; src.len() * 2];
        encode_pcm(&src, PcmFormat::I16, &mut o16, &mut d);
        let s16: Vec<i16> = o16.chunks_exact(2).map(|b| i16::from_le_bytes(b.try_into().unwrap())).collect();
        assert!(s16[1] > 16000 && s16[2] < -16000);
        assert_eq!(s16[5], i16::MAX);
        // TPDF dither before clipping can leave a full-scale negative one LSB shy of MIN
        assert!((i16::MIN..=i16::MIN + 1).contains(&s16[6]), "neg full-scale: {}", s16[6]);
        assert!(s16[0].abs() <= 1);

        let mut o24 = vec![0u8; src.len() * 4];
        encode_pcm(&src, PcmFormat::I24, &mut o24, &mut d);
        let s24: Vec<i32> = o24.chunks_exact(4).map(|b| i32::from_le_bytes(b.try_into().unwrap()) >> 8).collect();
        assert!(s24[1] > 4_000_000 && s24[2] < -4_000_000);
        assert_eq!(s24[5], 8_388_607);
        assert!((-8_388_608..=-8_388_607).contains(&s24[6]), "neg full-scale: {}", s24[6]);
        for (i, &q) in s24.iter().enumerate() {
            assert!((-8_388_608..=8_388_607).contains(&q), "sample {i}: {q}");
        }
        // 24-bit quantisation of 0.001 is around 8388 LSB
        assert!((s24[7] - 8388).abs() <= 2);

        // packed 24-bit: 3 bytes LE per sample
        let mut o24p = vec![0u8; src.len() * 3];
        encode_pcm(&src, PcmFormat::I24Packed, &mut o24p, &mut d);
        assert_eq!(PcmFormat::I24Packed.block_align(2), 6);
        let unpack = |i: usize| -> i32 {
            let o = i * 3;
            ((o24p[o] as i32) | ((o24p[o + 1] as i32) << 8) | ((o24p[o + 2] as i32) << 16)) << 8 >> 8
        };
        assert!(unpack(1) > 4_000_000 && unpack(2) < -4_000_000);
        assert_eq!(unpack(5), 8_388_607);
        assert!((-8_388_608..=-8_388_607).contains(&unpack(6)), "neg full-scale: {}", unpack(6));
        assert!((unpack(7) - 8388).abs() <= 2);
    }

    #[test]
    #[ignore = "hardware probe: run with --ignored --nocapture on the target machine"]
    #[cfg(windows)]
    fn probe_exclusive_support_of_active_endpoints() {
        let results = imp::probe_active_endpoints();
        assert!(!results.is_empty(), "no active render endpoints found");
        for (name, chosen, why) in &results {
            match chosen {
                Some((fmt, rate)) => eprintln!("[exclusive] {name} -> {} @ {rate} Hz", fmt.name()),
                None => eprintln!("[exclusive] {name} -> not supported (shared mixing path){}{}", if why.is_empty() { "" } else { " — " }, why),
            }
        }
    }

    #[test]
    #[ignore = "hardware probe: opens the default output in exclusive mode for ~150 ms"]
    #[cfg(windows)]
    fn open_exclusive_default_device_smoke_test() {
        let errors = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let errs = errors.clone();
        let (mut out, info) = crate::audio_out::open_exclusive(
            None,
            None,
            None,
            Box::new(|buf: &mut [f32]| buf.fill(0.0)),
            Box::new(move |e: String| errs.lock().unwrap().push(e)),
        )
        .expect("default endpoint should accept the DJ profile's exclusive format");
        eprintln!(
            "[exclusive smoke] {} -> {} @ {} Hz, {}-frame buffer (~{:.1} ms)",
            info.device,
            info.format.name(),
            info.sample_rate,
            info.buffer_frames,
            info.latency_ms
        );
        out.start().expect("render thread started");
        std::thread::sleep(std::time::Duration::from_millis(180));
        drop(out);
        let errs = errors.lock().unwrap().clone();
        assert!(errs.is_empty(), "exclusive render errors: {errs:?}");
    }

    #[test]
    fn exclusive_period_uses_the_device_default_and_never_below_minimum() {
        assert_eq!(exclusive_period_hns(100_000, 30_000), 100_000);
        assert_eq!(exclusive_period_hns(20_000, 30_000), 30_000);
        assert_eq!(exclusive_period_hns(0, 0), 1);
    }
}
