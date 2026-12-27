//! Background child processes (ffmpeg, yt-dlp, python/uv workers, opencode, logosctl, …)
//! must never flash console windows on Windows.
//!
//! `CREATE_NO_WINDOW` gives the child its own hidden console instead of letting Windows
//! create a visible one; grandchildren (e.g. mpv/ffmpeg spawned by yt-dlp, node spawned by
//! the opencode/claude shims) inherit it.

use std::process::Command;

pub trait HideWindow {
    /// Hide the console window the child would otherwise pop up (no-op off Windows).
    fn hide_window(&mut self) -> &mut Self;
}

impl HideWindow for Command {
    #[cfg(windows)]
    fn hide_window(&mut self) -> &mut Self {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        self.creation_flags(CREATE_NO_WINDOW)
    }

    #[cfg(not(windows))]
    fn hide_window(&mut self) -> &mut Self {
        self
    }
}
