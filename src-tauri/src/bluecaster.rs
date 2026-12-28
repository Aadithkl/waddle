//! BlueCaster integration (Windows): one-click hi-fi Bluetooth streaming from
//! Waddle's settings.
//!
//! Waddle keeps playing on its normal output; BlueCaster captures only Waddle's
//! audio (`-m app --app <waddle exe>`) and streams it to paired Bluetooth
//! headphones with the best codec they support (LDAC, aptX HD, ...).
//!
//! BlueCaster owns the USB Bluetooth adapter through WinUSB. Turning BlueCaster
//! on/off (or closing Waddle) only starts/kills Waddle's managed CLI child — no
//! UAC prompt, and the adapter stays ready for the next start. The adapter is
//! handed to BlueCaster by BlueCaster's own setup, or by the explicit "Send
//! adapter to BlueCaster" button (one UAC prompt); "Give Bluetooth back to
//! Windows" returns it with one UAC prompt. The child is tied to Waddle with a
//! kill-on-close Job Object so a crash cannot leave it streaming.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::Serialize;
use serde_json::Value;

use crate::core::Core;
use crate::engine::AudioConfig;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Codecs BlueCaster 3.x understands for `-c`. Auto picks the best one the
/// headphones offer; `--fallback` keeps a requested codec from hard-failing.
pub const CODECS: &[&str] = &["auto", "ldac", "aptxhd", "aptxad", "aptx", "aptxll", "aac", "sbcxq", "sbc", "lhdcv5", "opus", "ssc", "faststream"];
const LOG_LIMIT: usize = 160;

#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct BluecasterDevice {
    pub address: String,
    pub name: String,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct BluecasterStatus {
    pub installed: bool,
    pub adapter_ready: bool,
    pub streaming: bool,
    pub device_address: Option<String>,
    pub device_name: Option<String>,
    pub codec: Option<String>,
    /// e.g. "AAC | Bitrate: 247 kbps | Sample rate: 48000 Hz | Channels: 2"
    pub codec_detail: Option<String>,
    pub message: Option<String>,
}

#[derive(Serialize, Clone, Debug)]
pub struct BluecasterUpdate {
    pub status: BluecasterStatus,
    pub audio: AudioConfig,
    pub bluecaster: crate::settings::BluecasterSettings,
}

#[derive(Clone, Debug, Default)]
struct AudioSnapshot {
    device: Option<String>,
    output_mode: Option<String>,
}

struct Running {
    address: String,
    name: String,
    codec: String,
    log: Arc<Mutex<VecDeque<String>>>,
}

#[cfg(windows)]
struct JobGuard(windows::Win32::Foundation::HANDLE);

/// One elevated BlueCaster helper started when Turn on is clicked (one UAC
/// prompt). It assigns the adapter if needed, writes the driver record, then
/// waits for a stop signal (or Waddle exiting) and restores the adapter to
/// Windows by itself — so Turn off and Waddle exit need no further UAC prompt.
struct Broker {
    ready: PathBuf,
    stop: PathBuf,
    done: PathBuf,
}

#[cfg(windows)]
unsafe impl Send for JobGuard {}

#[cfg(windows)]
impl Drop for JobGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

#[derive(Default)]
struct Inner {
    child: Option<Child>,
    #[cfg(windows)]
    job: Option<JobGuard>,
    broker: Option<Broker>,
    running: Option<Running>,
    prev_audio: Option<AudioSnapshot>,
    last_message: Option<String>,
}

pub struct Bluecaster {
    inner: Mutex<Inner>,
    /// Serializes enable/disable/restore so two clicks can't race the adapter.
    op: Mutex<()>,
    adapter_cache: Mutex<Option<(Instant, bool)>>,
}

impl Default for Bluecaster {
    fn default() -> Self {
        Self { inner: Mutex::new(Inner::default()), op: Mutex::new(()), adapter_cache: Mutex::new(None) }
    }
}

// ---------------------------------------------------------------- pure helpers

/// Accept `AA:BB:CC:DD:EE:FF` (or dash/plain forms) and return the canonical
/// colon-separated uppercase address.
pub fn normalize_address(s: &str) -> Option<String> {
    let hex: String = s.chars().filter(|c| c.is_ascii_hexdigit()).map(|c| c.to_ascii_uppercase()).collect();
    if hex.len() != 12 {
        return None;
    }
    Some(hex.as_bytes().chunks(2).map(|c| std::str::from_utf8(c).unwrap_or("??")).collect::<Vec<_>>().join(":"))
}

pub fn normalize_codec(s: &str) -> String {
    let c = s.trim().to_ascii_lowercase();
    if CODECS.contains(&c.as_str()) {
        c
    } else {
        "auto".into()
    }
}

/// Arguments for `bluecaster-core.exe --cli`: stream to `address`, auto-fall
/// back to the best supported codec, and capture only Waddle's process.
pub fn build_args(address: &str, device_name: &str, codec: &str, app_exe: &str) -> Vec<String> {
    let mut a = vec!["--cli".into(), "-d".into(), address.to_string()];
    let name = device_name.trim();
    if !name.is_empty() {
        a.push("--device-name".into());
        a.push(name.to_string());
    }
    a.extend(["-c".into(), normalize_codec(codec), "--fallback".into(), "-m".into(), "app".into(), "--app".into(), app_exe.to_string()]);
    a
}

pub fn parse_devices_txt(text: &str) -> Vec<BluecasterDevice> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let (addr, name) = match line.split_once('|') {
            Some((a, n)) => (a, n.trim()),
            None => continue,
        };
        let Some(address) = normalize_address(addr) else { continue };
        if name.is_empty() {
            continue;
        }
        out.push(BluecasterDevice { address, name: name.to_string() });
    }
    out
}

pub fn parse_profiles(json: &str) -> Vec<BluecasterDevice> {
    let mut out = Vec::new();
    let Ok(v) = serde_json::from_str::<Value>(json) else { return out };
    let Some(profiles) = v.get("profiles").and_then(|p| p.as_array()) else { return out };
    for p in profiles {
        let Some(address) = p.get("device_address").and_then(|a| a.as_str()).and_then(normalize_address) else { continue };
        let name = p.get("device_name").and_then(|n| n.as_str()).unwrap_or("").trim();
        if name.is_empty() {
            continue;
        }
        out.push(BluecasterDevice { address, name: name.to_string() });
    }
    out
}

fn merge_devices(mut out: Vec<BluecasterDevice>, more: Vec<BluecasterDevice>) -> Vec<BluecasterDevice> {
    for d in more {
        if !out.iter().any(|x| x.address == d.address) {
            out.push(d);
        }
    }
    out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then(a.address.cmp(&b.address)));
    out
}

/// Codec details from BlueCaster's CLI stdout, e.g. "AAC | Bitrate: 247 kbps ...".
pub fn codec_detail(log: &VecDeque<String>) -> Option<String> {
    log.iter().rev().find_map(|l| l.strip_prefix("Codec: ").map(|s| s.trim().to_string()).filter(|s| !s.is_empty()))
}

fn summarize_log(log: &VecDeque<String>) -> String {
    let lines: Vec<String> = log.iter().rev().filter(|l| !l.trim().is_empty()).take(4).map(|l| l.trim().to_string()).collect();
    let mut s = lines.into_iter().rev().collect::<Vec<_>>().join(" | ");
    if s.chars().count() > 320 {
        let tail: String = s.chars().rev().take(320).collect::<Vec<_>>().into_iter().rev().collect();
        s = format!("…{tail}");
    }
    s
}

// ---------------------------------------------------------------- local files

fn local_bluecaster_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(PathBuf::from).map(|p| p.join("BlueCaster"))
}

fn roaming_bluecaster_dir() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(PathBuf::from).map(|p| p.join("BlueCaster"))
}

fn core_exe_path() -> Option<PathBuf> {
    local_bluecaster_dir().map(|d| d.join("bluecaster-core.exe")).filter(|p| p.is_file())
}

fn driver_exe_path() -> Option<PathBuf> {
    local_bluecaster_dir().map(|d| d.join("bluecaster-driver.exe")).filter(|p| p.is_file())
}

pub fn list_devices() -> Vec<BluecasterDevice> {
    let Some(root) = roaming_bluecaster_dir() else { return Vec::new() };
    list_devices_in(&root)
}

fn list_devices_in(root: &Path) -> Vec<BluecasterDevice> {
    let mut out = std::fs::read_to_string(root.join("devices").join("devices.txt")).map(|t| parse_devices_txt(&t)).unwrap_or_default();
    if let Ok(p) = std::fs::read_to_string(root.join("profiles.json")) {
        out = merge_devices(out, parse_profiles(&p));
    }
    let mut seen: Vec<String> = Vec::new();
    out.retain(|d| {
        if seen.contains(&d.address) {
            false
        } else {
            seen.push(d.address.clone());
            true
        }
    });
    out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then(a.address.cmp(&b.address)));
    out
}

fn parse_instance_from_json(v: &Value) -> Option<String> {
    if let Some(id) = v.get("instance_id").and_then(|x| x.as_str()) {
        if !id.trim().is_empty() {
            return Some(id.to_string());
        }
    }
    if let Some(adapters) = v.get("adapters").and_then(|a| a.as_array()) {
        for a in adapters {
            let looks_bt = a.get("looks_like_bluetooth").and_then(|b| b.as_bool()).unwrap_or(false);
            let interface = a.get("bluetooth_interface").and_then(|b| b.as_str()).unwrap_or("");
            if looks_bt || !interface.is_empty() {
                if let Some(id) = a.get("instance_id").and_then(|x| x.as_str()) {
                    return Some(id.to_string());
                }
            }
        }
    }
    None
}

/// Adapter instance id from BlueCaster's driver record or adapter capabilities.
fn known_adapter_instance(root: &Path) -> Option<String> {
    let dir = root.join("adapters").join("driver");
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for entry in rd.flatten() {
            if entry.path().extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            if let Ok(text) = std::fs::read_to_string(entry.path()) {
                if let Ok(v) = serde_json::from_str::<Value>(&text) {
                    if let Some(id) = parse_instance_from_json(&v) {
                        return Some(id);
                    }
                }
            }
        }
    }
    if let Ok(text) = std::fs::read_to_string(root.join("adapters").join("adapter_caps.json")) {
        if let Ok(v) = serde_json::from_str::<Value>(&text) {
            if let Some(obj) = v.as_object() {
                for key in obj.keys() {
                    if key.starts_with("USB\\") || key.starts_with("USB/") {
                        return Some(key.clone());
                    }
                }
            }
        }
    }
    None
}

fn run_driver(driver: &Path, args: &[&str]) -> Result<Value, String> {
    let mut cmd = Command::new(driver);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let out = cmd.output().map_err(|e| format!("Couldn't run BlueCaster driver: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str::<Value>(stdout.trim()).map_err(|_| {
        let err = String::from_utf8_lossy(&out.stderr);
        let tail = err.lines().rev().take(3).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join(" | ");
        if tail.is_empty() {
            "BlueCaster driver returned an unexpected response".into()
        } else {
            tail
        }
    })
}

/// Current driver kind of the adapter ("winusb", "bluetooth", ...), if known.
fn driver_state_kind(driver: &Path, instance: &str) -> Option<String> {
    let v = run_driver(driver, &["state", instance]).ok()?;
    v.pointer("/state/kind").and_then(|k| k.as_str()).map(|s| s.to_string())
}

fn detect_adapter_ready() -> bool {
    let Some(root) = roaming_bluecaster_dir() else { return false };
    let Some(driver) = driver_exe_path() else { return false };
    let Some(instance) = known_adapter_instance(&root) else { return false };
    driver_state_kind(&driver, &instance).as_deref() == Some("winusb")
}

fn ps_single_quote(s: &str) -> String {
    s.replace('\'', "''")
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((bytes.len() + 2) / 3 * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(n & 63) as usize] as char } else { '=' });
    }
    out
}

/// Base64 of UTF-16LE script text for `powershell.exe -EncodedCommand`.
fn encode_powershell(script: &str) -> String {
    let bytes: Vec<u8> = script.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    base64_encode(&bytes)
}

fn win_arg(s: &str) -> String {
    if s.is_empty() {
        "\"\"".into()
    } else if s.chars().any(|c| c.is_whitespace() || c == '"') {
        format!("\"{}\"", s.replace('"', "\\\""))
    } else {
        s.to_string()
    }
}

/// Run `bluecaster-driver.exe` with administrator rights (one Windows UAC
/// prompt). Only used by the fallback adapter button, never by the on/off
/// toggle. The driver writes its JSON report to a temp file (`--out`); no
/// script file is written (the PowerShell command is passed directly).
#[cfg(windows)]
fn run_driver_elevated(driver: &Path, args: &[&str]) -> Result<Value, String> {
    let stamp = format!("{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
    let dir = std::env::temp_dir();
    let out_path = dir.join(format!("waddle-bc-driver-{stamp}.json"));
    let mut full: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    full.push("--out".into());
    full.push(out_path.to_string_lossy().into_owned());
    let arg_line = full.iter().map(|a| win_arg(a)).collect::<Vec<_>>().join(" ");
    let command = runas_driver_command(driver, &arg_line);
    let mut cmd = Command::new("powershell.exe");
    cmd.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-WindowStyle", "Hidden", "-Command", &command]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
    cmd.creation_flags(CREATE_NO_WINDOW);
    let mut child = cmd.spawn().map_err(|e| format!("Couldn't ask Windows for permission: {e}"))?;
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if started.elapsed() > Duration::from_secs(75) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(80)),
            Err(_) => break None,
        }
    };
    let stderr = {
        let mut s = String::new();
        if let Some(mut e) = child.stderr.take() {
            use std::io::Read;
            let mut buf = Vec::new();
            let _ = e.read_to_end(&mut buf);
            s = String::from_utf8_lossy(&buf).into_owned();
        }
        s
    };
    let result = std::fs::read_to_string(&out_path).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok());
    let _ = std::fs::remove_file(&out_path);
    match status {
        None => Err("Timed out waiting for Windows permission to change the Bluetooth adapter".into()),
        Some(st) => match result {
            Some(v) if v.get("ok").and_then(|b| b.as_bool()) == Some(true) => Ok(v),
            Some(v) => {
                let msg = v.pointer("/error/message").and_then(|m| m.as_str()).unwrap_or("BlueCaster driver reported an error");
                Err(msg.to_string())
            }
            None => {
                let tail = stderr.lines().rev().take(2).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join(" | ");
                let low = stderr.to_ascii_lowercase();
                if low.contains("canceled") || low.contains("cancelled") {
                    Err("Windows permission was cancelled".into())
                } else if st.code() == Some(1) && tail.is_empty() {
                    Err("Windows permission was cancelled".into())
                } else if tail.is_empty() {
                    Err(format!("BlueCaster driver exited with {}", st))
                } else {
                    Err(tail)
                }
            }
        },
    }
}

/// PowerShell commands used to launch elevated children. Kept pure so the
/// encoded-command assembly can be unit-tested.
fn encoded_powershell_args(script: &str) -> String {
    format!("-NoProfile -NonInteractive -WindowStyle Hidden -ExecutionPolicy Bypass -EncodedCommand {}", encode_powershell(script))
}

fn runas_driver_command(driver: &Path, arg_line: &str) -> String {
    format!(
        "$ErrorActionPreference='Stop'; try {{ $p = Start-Process -FilePath '{}' -ArgumentList '{}' -Verb RunAs -Wait -PassThru -WindowStyle Hidden; exit $p.ExitCode }} catch {{ [Console]::Error.WriteLine($_.Exception.Message); exit 1 }}",
        ps_single_quote(&driver.to_string_lossy()),
        ps_single_quote(arg_line)
    )
}

fn runas_encoded_command(script: &str) -> String {
    format!(
        "$ErrorActionPreference='Stop'; try {{ Start-Process -FilePath 'powershell.exe' -ArgumentList '{}' -Verb RunAs -WindowStyle Hidden | Out-Null; exit 0 }} catch {{ [Console]::Error.WriteLine($_.Exception.Message); exit 1 }}",
        ps_single_quote(&encoded_powershell_args(script))
    )
}

/// BlueCaster stores an adapter assign report in `adapters/driver/` (the
/// restore command later reads that folder). Waddle's UAC path calls the
/// driver directly, so it writes the same record after a successful assign.
pub fn driver_record_filename(instance: &str) -> String {
    let mut s: String = instance.chars().map(|c| if matches!(c, '\\' | '/' | '&') { '_' } else { c }).collect();
    if !s.to_ascii_lowercase().ends_with(".json") {
        s.push_str(".json");
    }
    s
}

fn find_adapter_instance(driver: &Path) -> Result<String, String> {
    let v = run_driver(driver, &["list", "--all"])?;
    parse_instance_from_json(&v).ok_or_else(|| "No supported USB Bluetooth adapter found. Plug in a USB Bluetooth adapter and run BlueCaster setup once.".into())
}

fn read_text_file(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default().trim_start_matches('\u{feff}').to_string()
}

fn cleanup_broker(b: &Broker) {
    for p in [&b.ready, &b.stop, &b.done] {
        let _ = std::fs::remove_file(p);
    }
}

/// Start the elevated BlueCaster helper (one UAC prompt on Turn on): it
/// assigns the adapter if needed, writes the driver record, then waits for a
/// stop signal (or Waddle exiting) and restores the adapter by itself.
#[cfg(windows)]
fn spawn_broker() -> Result<Broker, String> {
    let driver = driver_exe_path().ok_or("BlueCaster isn't installed (run the BlueCaster setup once).")?;
    let root = roaming_bluecaster_dir().ok_or("BlueCaster's settings folder wasn't found")?;
    let instance = match known_adapter_instance(&root) {
        Some(i) => i,
        None => find_adapter_instance(&driver)?,
    };
    let records = root.join("adapters").join("driver");
    let record_file = records.join(driver_record_filename(&instance));
    let stamp = format!("{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
    let dir = std::env::temp_dir();
    let broker = Broker {
        ready: dir.join(format!("waddle-bc-broker-{stamp}.ready")),
        stop: dir.join(format!("waddle-bc-broker-{stamp}.stop")),
        done: dir.join(format!("waddle-bc-broker-{stamp}.done")),
    };
    let script = format!(
        r#"$ErrorActionPreference = 'Stop'
$driver = '{driver}'
$instance = '{instance}'
$recordsDir = '{records}'
$recordFile = '{record}'
$stopFile = '{stop}'
$readyFile = '{ready}'
$doneFile = '{done}'
$parentPid = {parent}
function Write-TextFile([string]$path, [string]$text) {{
  [System.IO.File]::WriteAllText($path, $text, (New-Object System.Text.UTF8Encoding($false)))
}}
function Quote-Arg([string]$a) {{
  if ($a -match '[\s"]') {{ return '"' + ($a -replace '"','\"') + '"' }}
  return $a
}}
function Invoke-Driver([string[]]$driverArgs) {{
  $out = Join-Path $env:TEMP ("waddle-bc-helper-" + [guid]::NewGuid().ToString('N') + ".json")
  $all = @($driverArgs) + @('--out', $out)
  $argLine = ($all | ForEach-Object {{ Quote-Arg $_ }}) -join ' '
  $null = Start-Process -FilePath $driver -ArgumentList $argLine -Wait -PassThru -WindowStyle Hidden
  $txt = ''
  if (Test-Path -LiteralPath $out) {{
    $txt = [System.IO.File]::ReadAllText($out)
    Remove-Item -LiteralPath $out -ErrorAction SilentlyContinue
  }}
  return $txt
}}
try {{
  $oldEap = $ErrorActionPreference
  $ErrorActionPreference = 'Continue'
  $state = (& $driver state $instance 2>$null | Out-String)
  $ErrorActionPreference = $oldEap
  if ($state -notmatch '"kind"\s*:\s*"winusb"') {{
    $assign = Invoke-Driver @('assign', $instance)
    if ($assign -notmatch '"ok"\s*:\s*true') {{
      $msg = ($assign -replace '\s+', ' ').Trim()
      if (-not $msg) {{ $msg = 'BlueCaster driver assign failed' }}
      Write-TextFile $doneFile ('BlueCaster assign failed: ' + $msg)
      exit 1
    }}
    $recDir = Split-Path -Parent $recordFile
    if (-not (Test-Path -LiteralPath $recDir)) {{ New-Item -ItemType Directory -Force -Path $recDir | Out-Null }}
    Write-TextFile $recordFile $assign
  }}
  Write-TextFile $readyFile "$PID"
  while (-not (Test-Path -LiteralPath $stopFile)) {{
    if (-not (Get-Process -Id $parentPid -ErrorAction SilentlyContinue)) {{ break }}
    Start-Sleep -Milliseconds 150
  }}
  $restore = Invoke-Driver @('restore', '--records', $recordsDir)
  if (-not $restore) {{ $restore = 'BlueCaster restore produced no output' }}
  Write-TextFile $doneFile $restore
  Remove-Item -LiteralPath $stopFile,$readyFile -ErrorAction SilentlyContinue
  exit 0
}} catch {{
  Write-TextFile $doneFile ('BlueCaster helper error: ' + $_.Exception.Message)
  exit 1
}}
"#,
        driver = ps_single_quote(&driver.to_string_lossy()),
        instance = ps_single_quote(&instance),
        records = ps_single_quote(&records.to_string_lossy()),
        record = ps_single_quote(&record_file.to_string_lossy()),
        stop = ps_single_quote(&broker.stop.to_string_lossy()),
        ready = ps_single_quote(&broker.ready.to_string_lossy()),
        done = ps_single_quote(&broker.done.to_string_lossy()),
        parent = std::process::id(),
    );
    // Pass the elevated helper script as -EncodedCommand directly: no script
    // file exists in a user-writable folder that could be swapped before UAC.
    let launch_cmd = runas_encoded_command(&script);
    let mut cmd = Command::new("powershell.exe");
    cmd.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-WindowStyle", "Hidden", "-Command", &launch_cmd])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    cmd.creation_flags(CREATE_NO_WINDOW);
    let mut child = cmd.spawn().map_err(|e| {
        cleanup_broker(&broker);
        format!("Couldn't ask Windows for permission to use BlueCaster: {e}")
    })?;
    let mut stderr_pipe = child.stderr.take();
    let started = Instant::now();
    let mut launcher_exit: Option<std::process::ExitStatus> = None;
    loop {
        if broker.ready.exists() {
            return Ok(broker);
        }
        if broker.done.exists() {
            let msg = read_text_file(&broker.done);
            cleanup_broker(&broker);
            return Err(if msg.trim().is_empty() { "BlueCaster's helper couldn't prepare the Bluetooth adapter".into() } else { msg.trim().to_string() });
        }
        if launcher_exit.is_none() {
            if let Ok(Some(st)) = child.try_wait() {
                launcher_exit = Some(st);
            }
        }
        if let Some(st) = launcher_exit {
            if !st.success() {
                let msg = {
                    let mut buf = Vec::new();
                    if let Some(mut e) = stderr_pipe.take() {
                        use std::io::Read;
                        let _ = e.read_to_end(&mut buf);
                    }
                    String::from_utf8_lossy(&buf).into_owned()
                };
                cleanup_broker(&broker);
                return Err(if msg.trim().is_empty() {
                    "Windows permission was cancelled".into()
                } else {
                    format!("Windows permission was cancelled: {}", msg.trim())
                });
            }
        }
        if started.elapsed() > Duration::from_secs(95) {
            let _ = child.kill();
            cleanup_broker(&broker);
            return Err("Timed out waiting for Windows permission to hand over the Bluetooth adapter".into());
        }
        std::thread::sleep(Duration::from_millis(120));
    }
}

/// Signal the elevated helper to restore the adapter and wait for its report.
fn signal_broker(broker: Option<Broker>, wait: Duration) -> Result<(), String> {
    let Some(b) = broker else { return Ok(()) };
    let _ = std::fs::write(&b.stop, "stop");
    let started = Instant::now();
    let mut finished = false;
    while started.elapsed() < wait {
        if b.done.exists() {
            finished = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let result = if finished {
        let text = read_text_file(&b.done);
        match serde_json::from_str::<Value>(&text) {
            Ok(v) => {
                let top_ok = v.get("ok").and_then(|b| b.as_bool()) == Some(true);
                let nested_ok = v
                    .get("adapters")
                    .and_then(|a| a.as_array())
                    .map(|arr| arr.iter().all(|x| x.get("ok").and_then(|o| o.as_bool()) == Some(true)))
                    .unwrap_or(true);
                if top_ok && nested_ok {
                    Ok(())
                } else {
                    let msg = v
                        .pointer("/error/message")
                        .and_then(|m| m.as_str())
                        .map(|s| s.to_string())
                        .or_else(|| {
                            v.get("adapters")
                                .and_then(|a| a.as_array())
                                .and_then(|arr| arr.iter().find_map(|x| x.pointer("/error/message").and_then(|m| m.as_str())))
                                .map(|s| s.to_string())
                        })
                        .unwrap_or_else(|| "BlueCaster's helper couldn't restore the Bluetooth adapter".into());
                    Err(msg)
                }
            }
            Err(_) => Err(if text.trim().is_empty() { "BlueCaster's helper returned an unexpected response".into() } else { text.trim().to_string() }),
        }
    } else {
        Err("BlueCaster's helper didn't finish returning Bluetooth to Windows".into())
    };
    cleanup_broker(&b);
    result
}

#[cfg(windows)]
fn wait_adapter_ready(core: &Core, attempts: usize) -> bool {
    for i in 0..attempts {
        core.bluecaster.invalidate();
        if core.bluecaster.adapter_ready() {
            return true;
        }
        if i + 1 < attempts {
            std::thread::sleep(Duration::from_millis(120));
        }
    }
    false
}

#[cfg(windows)]
fn ensure_broker(core: &Core) -> Result<(), String> {
    if core.bluecaster.inner.lock().broker.is_some() {
        if wait_adapter_ready(core, 5) {
            return Ok(());
        }
        let stale = core.bluecaster.inner.lock().broker.take();
        let _ = signal_broker(stale, Duration::from_secs(5));
    }
    let broker = spawn_broker()?;
    core.bluecaster.inner.lock().broker = Some(broker);
    if wait_adapter_ready(core, 5) {
        Ok(())
    } else {
        let b = core.bluecaster.inner.lock().broker.take();
        let _ = signal_broker(b, Duration::from_secs(8));
        Err("Windows accepted the adapter change but BlueCaster still can't reach the adapter. Replug it or restart Windows, then try again.".into())
    }
}

/// Give the adapter back after a failed start, reporting any hand-back error.
fn abort_broker(core: &Core) -> Option<String> {
    let b = core.bluecaster.inner.lock().broker.take();
    if b.is_none() {
        return None;
    }
    let res = signal_broker(b, Duration::from_secs(15));
    core.bluecaster.invalidate();
    res.err().map(|e| format!("couldn't return Bluetooth to Windows: {e}"))
}

fn with_handback(msg: String, handback: Option<String>) -> String {
    match handback {
        Some(h) => format!("{msg} ({h})"),
        None => msg,
    }
}

/// Give the Bluetooth adapter back to Windows (normal Windows Bluetooth works
/// again) BEFORE Waddle stops/closes. With the active elevated helper this is
/// automatic and prompt-free; if the adapter was assigned outside Waddle it
/// falls back to one UAC prompt.
fn restore_adapter_to_windows(core: &Core) -> Result<(), String> {
    #[cfg(windows)]
    {
        let broker = core.bluecaster.inner.lock().broker.take();
        if broker.is_some() {
            if let Err(e) = signal_broker(broker, Duration::from_secs(15)) {
                core.bluecaster.invalidate();
                if !core.bluecaster.adapter_ready() {
                    return Ok(());
                }
                return Err(format!("Couldn't give Bluetooth back to Windows: {e}"));
            }
            for _ in 0..28 {
                core.bluecaster.invalidate();
                if !core.bluecaster.adapter_ready() {
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(120));
            }
            return Err("Windows accepted the restore, but the adapter still reports BlueCaster's driver. Replug it or restart Windows.".into());
        }
        core.bluecaster.invalidate();
        if !core.bluecaster.adapter_ready() {
            return Ok(());
        }
        let driver = driver_exe_path().ok_or("BlueCaster isn't installed")?;
        let root = roaming_bluecaster_dir().ok_or("BlueCaster's settings folder wasn't found")?;
        let records = root.join("adapters").join("driver");
        let records_s = records.to_string_lossy().into_owned();
        let res = run_driver_elevated(&driver, &["restore", "--records", &records_s]);
        core.bluecaster.invalidate();
        match res {
            Ok(_) => {
                // Windows re-enumerates the Bluetooth radio asynchronously.
                for _ in 0..25 {
                    core.bluecaster.invalidate();
                    if !core.bluecaster.adapter_ready() {
                        return Ok(());
                    }
                    std::thread::sleep(Duration::from_millis(120));
                }
                Err("Windows accepted the restore, but the adapter still reports BlueCaster's driver. Replug it or restart Windows.".into())
            }
            Err(e) => Err(format!("Couldn't give Bluetooth back to Windows: {e}")),
        }
    }
    #[cfg(not(windows))]
    {
        let _ = core;
        Ok(())
    }
}

// ---------------------------------------------------------------- adapter status

impl Bluecaster {
    fn invalidate(&self) {
        *self.adapter_cache.lock() = None;
    }

    pub fn set_message(&self, msg: impl Into<String>) {
        self.inner.lock().last_message = Some(msg.into());
    }

    fn adapter_ready(&self) -> bool {
        let now = Instant::now();
        if let Some((t, v)) = *self.adapter_cache.lock() {
            if now.duration_since(t) < Duration::from_secs(3) {
                return v;
            }
        }
        let v = detect_adapter_ready();
        *self.adapter_cache.lock() = Some((now, v));
        v
    }

    /// Status snapshot; also notices when the streaming process exited on its own.
    pub fn status(&self) -> BluecasterStatus {
        let installed = core_exe_path().is_some();
        let adapter_ready = self.adapter_ready();
        let mut inner = self.inner.lock();
        let mut streaming = false;
        let mut codec_info = None;
        let mut device_address = None;
        let mut device_name = None;
        let mut codec = None;
        let mut message = inner.last_message.clone();
        let mut child_exited = false;
        if let Some(child) = inner.child.as_mut() {
            match child.try_wait() {
                Ok(Some(_)) => child_exited = true,
                Ok(None) => streaming = true,
                Err(_) => streaming = true,
            }
        }
        if child_exited {
            let detail = inner.running.as_ref().map(|r| summarize_log(&r.log.lock())).unwrap_or_default();
            inner.child = None;
            #[cfg(windows)]
            {
                inner.job = None;
            }
            inner.running = None;
            message = Some(format!("BlueCaster stopped unexpectedly. {detail}").trim().to_string());
            inner.last_message = message.clone();
            streaming = false;
        } else if streaming {
            if let Some(r) = inner.running.as_ref() {
                device_address = Some(r.address.clone());
                device_name = Some(r.name.clone());
                codec = Some(r.codec.clone());
                codec_info = codec_detail(&r.log.lock());
            }
            message = None;
        }
        BluecasterStatus { installed, adapter_ready, streaming, device_address, device_name, codec, codec_detail: codec_info, message }
    }

    fn stop_child_locked(inner: &mut Inner) {
        if let Some(mut child) = inner.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        #[cfg(windows)]
        {
            inner.job = None;
        }
        inner.running = None;
    }
}

// ---------------------------------------------------------------- operations

/// Exit cleanup: stop BlueCaster's CLI child so it releases the adapter, then
/// the elevated helper restores the adapter to Windows automatically (no UAC
/// prompt), and Waddle's original output device/mode is persisted before
/// exiting. Uses a bounded try_lock so an in-flight UAC dialog can't stall
/// Waddle's exit; the helper also notices Waddle's PID disappearing and
/// restores the adapter by itself.
pub fn shutdown_for_exit(core: &Core) {
    let guard = core.bluecaster.op.try_lock();
    let (had_activity, snapshot) = {
        let mut inner = core.bluecaster.inner.lock();
        let had = inner.child.is_some() || inner.broker.is_some() || inner.prev_audio.is_some();
        Bluecaster::stop_child_locked(&mut inner);
        let snap = inner.prev_audio.take();
        (had, snap)
    };
    if !had_activity {
        return;
    }
    let persist_snapshot = |snap: &AudioSnapshot| {
        let mut audio = core.settings.lock().audio.clone();
        audio.device = snap.device.clone();
        audio.output_mode = snap.output_mode.clone();
        core.settings.lock().audio = audio;
        let _ = core.save_settings();
    };
    if guard.is_none() {
        // A UAC adapter op is in flight: don't stall exit. Keep the snapshot and
        // persist Waddle's settings best-effort; the helper's parent-PID watch
        // restores the adapter as soon as Waddle exits (the in-flight op may too).
        if let Some(snap) = snapshot {
            {
                let mut inner = core.bluecaster.inner.lock();
                if inner.prev_audio.is_none() {
                    inner.prev_audio = Some(snap.clone());
                }
            }
            persist_snapshot(&snap);
        }
        return;
    }
    let _ = restore_adapter_to_windows(core);
    if let Some(snap) = snapshot {
        persist_snapshot(&snap);
    }
}

fn save_audio_snapshot(core: &Core) -> AudioSnapshot {
    let a = core.settings.lock().audio.clone();
    AudioSnapshot { device: a.device.clone(), output_mode: a.output_mode.clone() }
}

fn apply_audio(core: &Core, cfg: AudioConfig) -> Result<(), String> {
    let changed = serde_json::to_value(&core.settings.lock().audio).ok() != serde_json::to_value(&cfg).ok();
    if changed {
        core.engine.reconfigure(cfg.clone())?;
    }
    core.settings.lock().audio = cfg;
    Ok(())
}

fn make_update(core: &Core) -> BluecasterUpdate {
    let (audio, bluecaster) = {
        let s = core.settings.lock();
        (s.audio.clone(), s.bluecaster.clone())
    };
    BluecasterUpdate { status: core.bluecaster.status(), audio, bluecaster }
}

fn current_app_exe() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "djpenguin.exe".into())
}

#[cfg(windows)]
fn spawn_reader<R: std::io::Read + Send + 'static>(reader: R, log: Arc<Mutex<VecDeque<String>>>) {
    std::thread::spawn(move || {
        use std::io::BufRead;
        for line in std::io::BufReader::new(reader).lines().map_while(Result::ok) {
            let line = line.trim_end().to_string();
            if line.trim().is_empty() {
                continue;
            }
            let mut l = log.lock();
            if l.len() >= LOG_LIMIT {
                l.pop_front();
            }
            l.push_back(line);
        }
    });
}

#[cfg(windows)]
fn assign_job(child: &Child) -> Option<JobGuard> {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE};
    unsafe {
        let job = CreateJobObjectW(None, None).ok()?;
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(job, JobObjectExtendedLimitInformation, &info as *const _ as *const _, std::mem::size_of_val(&info) as u32).is_err() {
            let _ = CloseHandle(job);
            return None;
        }
        let process = match OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, false, child.id()) {
            Ok(p) => p,
            Err(_) => {
                let _ = CloseHandle(job);
                return None;
            }
        };
        let res = AssignProcessToJobObject(job, process);
        let _ = CloseHandle(process);
        if res.is_err() {
            let _ = CloseHandle(job);
            return None;
        }
        Some(JobGuard(HANDLE(job.0)))
    }
}

fn quit_external_core(core_exe: &Path) {
    let mut cmd = Command::new(core_exe);
    cmd.arg("--quit").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    if let Ok(mut child) = cmd.spawn() {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(3) {
            if matches!(child.try_wait(), Ok(Some(_))) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if matches!(child.try_wait(), Ok(None)) {
            let _ = child.kill();
        }
        let _ = child.wait();
    }
    std::thread::sleep(Duration::from_millis(120));
}

/// One-click enable: starts the elevated BlueCaster helper (one UAC prompt:
/// hands the adapter to BlueCaster and later returns it automatically) then
/// starts BlueCaster's CLI capturing only Waddle's audio.
pub fn start(core: &Core, device_address: &str, device_name: &str, codec: &str) -> Result<BluecasterUpdate, String> {
    #[cfg(not(windows))]
    {
        let _ = (core, device_address, device_name, codec);
        return Err("BlueCaster is only available on Windows".into());
    }
    #[cfg(windows)]
    {
        let address = normalize_address(device_address).ok_or_else(|| "Pick a paired Bluetooth headphone first (pair it in BlueCaster if the list is empty).".to_string())?;
        let name = device_name.trim().to_string();
        let codec = normalize_codec(codec);
        let core_exe = core_exe_path().ok_or_else(|| "BlueCaster isn't installed. Install BlueCaster 3.x and run its setup once.".to_string())?;

        let _g = core.bluecaster.op.lock();
        core.bluecaster.inner.lock().last_message = None;

        // Already streaming? Make enable idempotent and just return current state.
        {
            let status = core.bluecaster.status();
            if status.streaming {
                return Ok(make_update(core));
            }
        }

        // 1) Start the elevated BlueCaster helper: one UAC prompt now; it hands
        //    the USB Bluetooth adapter to BlueCaster and later returns it to
        //    Windows automatically (Turn off or Waddle exit, no further prompt).
        ensure_broker(core)?;

        // 2) Quit any resident/external BlueCaster so only our managed CLI owns the adapter.
        quit_external_core(&core_exe);

        // 3) Remember Waddle's output settings (keep an original pending one from
        //    an earlier session that hasn't been restored yet) and switch to
        //    shared output on a device that still exists while Windows'
        //    Bluetooth endpoint is gone.
        let snapshot = core.bluecaster.inner.lock().prev_audio.clone().unwrap_or_else(|| save_audio_snapshot(core));
        let old_audio = core.settings.lock().audio.clone();
        let available = crate::engine::list_devices();
        let mut new_audio = old_audio.clone();
        let target_lower = name.to_lowercase();
        let device_is_gone = old_audio.device.as_deref().is_some_and(|d| !available.iter().any(|x| x.name == d));
        let device_is_target = !target_lower.is_empty() && old_audio.device.as_deref().is_some_and(|d| d.to_lowercase().contains(&target_lower));
        if device_is_gone || device_is_target {
            new_audio.device = None;
        }
        new_audio.output_mode = Some("auto".into()); // shared Windows mixer (capturable)
        if let Err(e) = apply_audio(core, new_audio.clone()) {
            let handback = abort_broker(core);
            return Err(with_handback(format!("Couldn't switch Waddle to shared output for BlueCaster: {e}"), handback));
        }
        let prefs = crate::settings::BluecasterSettings { device_address: Some(address.clone()), device_name: (!name.is_empty()).then(|| name.clone()), codec: codec.clone() };
        core.settings.lock().bluecaster = prefs;
        if let Err(e) = core.save_settings() {
            let _ = apply_audio(core, old_audio.clone());
            let handback = abort_broker(core);
            return Err(with_handback(format!("Couldn't save Waddle settings: {e}"), handback));
        }

        // 4) Start `bluecaster-core.exe --cli` capturing only Waddle.
        let args = build_args(&address, &name, &codec, &current_app_exe());
        let mut cmd = Command::new(&core_exe);
        cmd.args(&args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        cmd.creation_flags(CREATE_NO_WINDOW);
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                let _ = apply_audio(core, old_audio);
                let _ = core.save_settings();
                let handback = abort_broker(core);
                return Err(with_handback(format!("Couldn't start BlueCaster: {e}"), handback));
            }
        };
        let log: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
        if let Some(out) = child.stdout.take() {
            spawn_reader(out, log.clone());
        }
        if let Some(errr) = child.stderr.take() {
            spawn_reader(errr, log.clone());
        }
        let job = assign_job(&child);
        if job.is_none() {
            core.log("system", "BlueCaster: crash-guard Job Object unavailable; exit handler still stops BlueCaster");
        }

        // Give the CLI a moment to fail fast (bad device, adapter missing, etc.).
        let started = Instant::now();
        let mut early_exit = None;
        while started.elapsed() < Duration::from_millis(1600) {
            match child.try_wait() {
                Ok(Some(st)) => {
                    early_exit = Some(st);
                    break;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(80)),
                Err(_) => break,
            }
        }
        if let Some(st) = early_exit {
            drop(job);
            std::thread::sleep(Duration::from_millis(120));
            let detail = summarize_log(&log.lock());
            let _ = apply_audio(core, old_audio);
            let _ = core.save_settings();
            let handback = abort_broker(core);
            let msg = with_handback(if detail.is_empty() { format!("BlueCaster stopped immediately ({st})") } else { format!("BlueCaster couldn't start: {detail}") }, handback);
            core.bluecaster.inner.lock().last_message = Some(msg.clone());
            return Err(msg);
        }

        let mut inner = core.bluecaster.inner.lock();
        inner.child = Some(child);
        inner.job = job;
        inner.running = Some(Running { address, name, codec, log });
        inner.prev_audio = Some(snapshot);
        inner.last_message = None;
        drop(inner);
        core.log("system", "BlueCaster: streaming Waddle audio to Bluetooth (hi-fi codec)");
        Ok(make_update(core))
    }
}

fn restore_waddle_audio(core: &Core, snap: AudioSnapshot, wait_for_endpoint: bool) -> (Vec<String>, bool) {
    let mut warnings = Vec::new();
    let mut available = crate::engine::list_devices();
    if let Some(want) = snap.device.as_deref() {
        let mut tries = 0;
        while wait_for_endpoint && !available.iter().any(|d| d.name == want) && tries < 28 {
            std::thread::sleep(Duration::from_millis(120));
            available = crate::engine::list_devices();
            tries += 1;
        }
    }
    let device_restored = match snap.device.as_deref() {
        Some(name) => available.iter().any(|d| d.name == name),
        None => true,
    };
    let mut restored = core.settings.lock().audio.clone();
    restored.device = match snap.device {
        Some(name) if device_restored => Some(name),
        _ => None,
    };
    restored.output_mode = snap.output_mode;
    let mut apply_ok = true;
    if let Err(e) = apply_audio(core, restored) {
        warnings.push(format!("Waddle output settings weren't restored: {e}"));
        apply_ok = false;
    }
    (warnings, device_restored && apply_ok)
}

/// One-click disable: stop BlueCaster streaming, then the elevated helper
/// gives the adapter back to Windows automatically (before Waddle continues,
/// no UAC prompt) and Waddle restores its previous output device/mode.
pub fn stop(core: &Core) -> Result<BluecasterUpdate, String> {
    #[cfg(not(windows))]
    {
        let _ = core;
        return Err("BlueCaster is only available on Windows".into());
    }
    #[cfg(windows)]
    {
        let _g = core.bluecaster.op.lock();
        let (snapshot, was_streaming) = {
            let mut inner = core.bluecaster.inner.lock();
            let snap = inner.prev_audio.take();
            let was = inner.child.is_some();
            Bluecaster::stop_child_locked(&mut inner);
            inner.last_message = None;
            (snap, was)
        };
        let mut warnings: Vec<String> = Vec::new();
        if let Err(e) = restore_adapter_to_windows(core) {
            warnings.push(e);
        }
        if let Some(snap) = snapshot {
            let (w, device_restored) = restore_waddle_audio(core, snap.clone(), true);
            warnings.extend(w);
            if !device_restored {
                core.bluecaster.inner.lock().prev_audio = Some(snap);
            }
        }
        let _ = core.save_settings();
        core.bluecaster.invalidate();
        if was_streaming {
            core.log("system", "BlueCaster: stopped Bluetooth streaming and returned adapter to Windows");
        }
        if let Some(w) = warnings.first() {
            core.bluecaster.inner.lock().last_message = Some(w.clone());
        }
        Ok(make_update(core))
    }
}

/// Explicit "Give Bluetooth back to Windows" button (one UAC prompt).
pub fn restore_adapter(core: &Core) -> Result<BluecasterUpdate, String> {
    #[cfg(not(windows))]
    {
        let _ = core;
        return Err("BlueCaster is only available on Windows".into());
    }
    #[cfg(windows)]
    {
        let _g = core.bluecaster.op.lock();
        if core.bluecaster.status().streaming {
            return Err("Turn off BlueCaster streaming before giving Bluetooth back to Windows.".into());
        }
        let snapshot = core.bluecaster.inner.lock().prev_audio.take();
        core.bluecaster.inner.lock().last_message = None;
        if let Err(e) = restore_adapter_to_windows(core) {
            core.bluecaster.inner.lock().prev_audio = snapshot;
            core.bluecaster.inner.lock().last_message = Some(e.clone());
            return Err(e);
        }
        let mut warnings = Vec::new();
        if let Some(snap) = snapshot {
            let (w, device_restored) = restore_waddle_audio(core, snap.clone(), true);
            warnings.extend(w);
            if !device_restored {
                core.bluecaster.inner.lock().prev_audio = Some(snap);
            }
            let _ = core.save_settings();
        }
        core.bluecaster.invalidate();
        core.log("system", "BlueCaster: adapter given back to Windows");
        if let Some(w) = warnings.first() {
            core.bluecaster.inner.lock().last_message = Some(w.clone());
        }
        Ok(make_update(core))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_normalized_and_validated() {
        assert_eq!(normalize_address("d4:fb:a4:b7:57:f2").as_deref(), Some("D4:FB:A4:B7:57:F2"));
        assert_eq!(normalize_address("D4-FB-A4-B7-57-F2").as_deref(), Some("D4:FB:A4:B7:57:F2"));
        assert_eq!(normalize_address("d4fba4b757f2").as_deref(), Some("D4:FB:A4:B7:57:F2"));
        assert_eq!(normalize_address("not-an-address"), None);
        assert_eq!(normalize_address("D4:FB:A4"), None);
    }

    #[test]
    fn codec_values_are_checked() {
        assert_eq!(normalize_codec("LDAC"), "ldac");
        assert_eq!(normalize_codec(" aptxhd "), "aptxhd");
        assert_eq!(normalize_codec("auto"), "auto");
        assert_eq!(normalize_codec("bogus"), "auto");
    }

    #[test]
    fn summarize_log_truncates_on_char_boundaries() {
        let mut log = VecDeque::new();
        log.push_back(format!("Привет 🎧 {}", "é".repeat(400)));
        let s = summarize_log(&log);
        assert!(s.chars().count() <= 321, "truncated to 320 chars plus ellipsis: {}", s.chars().count());
        assert!(s.starts_with('…'));
    }

    #[test]
    fn ps_helpers_escape_quotes_and_spaces() {
        assert_eq!(ps_single_quote("C:\\A'B.ps1"), "C:\\A''B.ps1");
        assert_eq!(win_arg("plain"), "plain");
        assert_eq!(win_arg("two words"), "\"two words\"");
    }

    #[test]
    fn base64_and_powershell_encoding_are_correct() {
        assert_eq!(base64_encode(b"Man"), "TWFu");
        assert_eq!(base64_encode(b"Ma"), "TWE=");
        assert_eq!(base64_encode(b"M"), "TQ==");
        // UTF-16LE "hi" for powershell -EncodedCommand
        assert_eq!(encode_powershell("hi"), "aABpAA==");
    }

    #[test]
    fn elevated_launch_commands_use_encoded_command_and_runas() {
        let args = encoded_powershell_args("hi");
        assert!(args.contains("-EncodedCommand aABpAA=="), "encoded args: {args}");
        let launch = runas_encoded_command("hi");
        assert!(launch.contains("-Verb RunAs"), "elevated helper launch: {launch}");
        assert!(launch.contains("aABpAA=="), "helper launch carries the encoded script: {launch}");
        let drv = runas_driver_command(Path::new("C:\\BlueCaster\\bluecaster-driver.exe"), "restore --records C:\\r");
        assert!(drv.contains("-Verb RunAs"));
        assert!(drv.contains("bluecaster-driver.exe"));
        assert!(!drv.split_whitespace().any(|w| w == "-File"), "no temp script file: {drv}");
    }

    #[test]
    fn cli_args_capture_only_waddle_with_fallback() {
        let a = build_args("D4:FB:A4:B7:57:F2", "Stone 190 Pro", "ldac", "djpenguin.exe");
        assert_eq!(a[0], "--cli");
        assert!(a.windows(2).any(|w| w == ["-d", "D4:FB:A4:B7:57:F2"]));
        assert!(a.windows(2).any(|w| w == ["--device-name", "Stone 190 Pro"]));
        assert!(a.windows(2).any(|w| w == ["-c", "ldac"]));
        assert!(a.windows(2).any(|w| w == ["-m", "app"]));
        assert!(a.windows(2).any(|w| w == ["--app", "djpenguin.exe"]));
        assert!(a.contains(&"--fallback".to_string()));

        let b = build_args("D4:FB:A4:B7:57:F2", "  ", "bogus", "djpenguin.exe");
        assert!(!b.iter().any(|x| x == "--device-name"), "empty name is omitted");
        assert!(b.windows(2).any(|w| w == ["-c", "auto"]), "unknown codec falls back to auto");
    }

    #[test]
    fn device_list_comes_from_devices_txt_and_profiles() {
        let root = std::env::temp_dir().join(format!("waddle-bc-devices-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir_all(root.join("devices")).unwrap();
        std::fs::write(root.join("devices").join("devices.txt"), "24:09:12:B3:C1:2C|Moondrop Space Travel\nbad line\n").unwrap();
        std::fs::write(
            root.join("profiles.json"),
            r#"{"profiles":[{"device_address":"24:09:12:B3:C1:2C","device_name":"Moondrop Space Travel"},{"device_address":"D4:FB:A4:B7:57:F2","device_name":"Stone 190 Pro"}]}"#,
        )
        .unwrap();
        let devs = list_devices_in(&root);
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(devs.len(), 2);
        assert_eq!(devs[0].name, "Moondrop Space Travel");
        assert_eq!(devs[1].address, "D4:FB:A4:B7:57:F2");
        assert_eq!(devs[1].name, "Stone 190 Pro");
    }

    #[test]
    fn codec_detail_is_read_from_cli_output() {
        let mut log = VecDeque::new();
        log.push_back("[Streaming] Connected".into());
        log.push_back("Codec: AAC | Bitrate: 247 kbps | Sample rate: 48000 Hz | Channels: 2".into());
        assert_eq!(codec_detail(&log).as_deref(), Some("AAC | Bitrate: 247 kbps | Sample rate: 48000 Hz | Channels: 2"));
        let empty = VecDeque::new();
        assert_eq!(codec_detail(&empty), None);
    }

    #[test]
    fn driver_record_filename_matches_bluecaster_layout() {
        assert_eq!(
            driver_record_filename("USB\\VID_8087&PID_0026\\5&13F14556&0&10"),
            "USB_VID_8087_PID_0026_5_13F14556_0_10.json"
        );
        assert_eq!(driver_record_filename("USB\\VID_0BDA&PID_8771"), "USB_VID_0BDA_PID_8771.json");
    }

    #[test]
    fn adapter_instance_found_in_driver_record_and_caps() {
        let root = std::env::temp_dir().join(format!("waddle-bc-adapter-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir_all(root.join("adapters").join("driver")).unwrap();
        std::fs::write(
            root.join("adapters").join("driver").join("USB_VID_8087_PID_0026.json"),
            r#"{"ok":true,"command":"assign","instance_id":"USB\\VID_8087&PID_0026\\5&13F14556&0&10","state":{"kind":"winusb"}}"#,
        )
        .unwrap();
        let found = known_adapter_instance(&root);
        assert_eq!(found.as_deref(), Some("USB\\VID_8087&PID_0026\\5&13F14556&0&10"));

        // Without a driver record, adapter_caps.json supplies the instance id.
        let _ = std::fs::remove_dir_all(root.join("adapters").join("driver"));
        std::fs::write(
            root.join("adapters").join("adapter_caps.json"),
            r#"{"68:C6:AC:B4:18:6E":{},"USB\\VID_8087&PID_0026\\5&13F14556&0&10":{"address":"68:C6:AC:B4:18:6E"}}"#,
        )
        .unwrap();
        let found = known_adapter_instance(&root);
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(found.as_deref(), Some("USB\\VID_8087&PID_0026\\5&13F14556&0&10"));
    }
}
