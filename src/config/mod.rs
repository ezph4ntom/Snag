//! User settings, stored as pretty JSON in `%APPDATA%\Snag\settings.json`.
//!
//! `#[serde(default)]` on every struct means a settings file from an older
//! version (missing fields) still loads: missing fields take their defaults.
//! Unknown fields are ignored, so downgrading also works.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::encode::EncoderKind;
use crate::tune::{HardwareInfo, Preset};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Settings {
    /// Length of the replay buffer, i.e. how many seconds a clip contains.
    pub buffer_seconds: u32,
    pub start_buffer_on_launch: bool,
    pub clips_dir: PathBuf,
    pub screenshots_dir: PathBuf,
    pub hotkeys: HotkeySettings,
    pub capture: CaptureSettings,
    pub video: VideoSettings,
    pub audio: AudioSettings,
    pub sound: SoundSettings,
    pub trimmer: TrimmerSettings,
    pub recording: RecordingSettings,
    pub uploads: UploadSettings,
    /// Theme id = file name in `themes/` without `.json`.
    pub theme: String,
    /// Window layout: size, tab bar position and style.
    pub ui: UiSettings,
    /// Hardware detected on first launch (cached so startup stays fast).
    pub hardware: Option<HardwareInfo>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            buffer_seconds: 30,
            start_buffer_on_launch: true,
            clips_dir: crate::paths::default_clips_dir(),
            screenshots_dir: crate::paths::default_screenshots_dir(),
            hotkeys: HotkeySettings::default(),
            capture: CaptureSettings::default(),
            video: VideoSettings::default(),
            audio: AudioSettings::default(),
            sound: SoundSettings::default(),
            trimmer: TrimmerSettings::default(),
            recording: RecordingSettings::default(),
            uploads: UploadSettings::default(),
            theme: "daylight".into(),
            ui: UiSettings::default(),
            hardware: None,
        }
    }
}

/// Which window edge the tab bar sits on.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum TabDock {
    Top,
    Left,
    Right,
    Bottom,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct UiSettings {
    /// UI size: 1.0 = 100 %.
    pub scale: f32,
    pub tab_dock: TabDock,
    /// Show tabs as icons only (names in tooltips).
    pub icon_tabs: bool,
    /// Show the live preview on the Live tab (off = no preview frames are
    /// made at all).
    pub live_preview: bool,
    /// Live preview at 60 frames a second (else 30); right-click the
    /// preview to change it.
    pub live_preview_smooth: bool,
    /// The Live tab's preview size, as a share of the largest that fits
    /// (dragged from its corner; 1.0 = largest).
    pub live_preview_size: f32,
    /// The title bar shows the buffered time as 2:00 instead of 120 s.
    pub badge_minutes: bool,
    /// Ask GitHub for new versions and offer them in the title bar.
    pub check_updates: bool,
    /// The version whose "What's new" was last seen (set on a fresh
    /// install's first launch); empty: updated from before 0.7.3.
    pub last_seen_version: String,
}

impl Default for UiSettings {
    fn default() -> Self {
        Self {
            scale: 1.0,
            tab_dock: TabDock::Top,
            icon_tabs: false,
            live_preview: true,
            live_preview_smooth: false,
            live_preview_size: 1.0,
            badge_minutes: false,
            check_updates: true,
            last_seen_version: String::new(),
        }
    }
}

impl UiSettings {
    pub const MIN_SCALE: f32 = 0.7;
    pub const MAX_SCALE: f32 = 2.0;
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct HotkeySettings {
    /// Saves the last `buffer_seconds` seconds. Format: "Ctrl+Shift+F10".
    pub clip: String,
    /// Saves a PNG of the captured monitor.
    pub screenshot: String,
    /// Start/stop a recording, or save the session (see `RecordMode`).
    pub record: String,
}

impl Default for HotkeySettings {
    fn default() -> Self {
        // Ctrl+F10/F11 avoid the NVIDIA overlay (Alt+F9/F10/F1) and Xbox Game
        // Bar (Win+Alt+...) defaults. F12 is avoided entirely: Windows reserves
        // it for debuggers and RegisterHotKey refuses it.
        Self {
            clip: "Ctrl+F10".into(),
            screenshot: "Ctrl+F11".into(),
            record: "Ctrl+F9".into(),
        }
    }
}

/// How long recordings work.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum RecordMode {
    /// "Start recording" / "Stop recording" (button or hotkey); stopping
    /// saves the file.
    Manual,
    /// Snag records the whole session from the moment it starts. The
    /// hotkey/button saves everything so far and recording continues.
    /// Unsaved session footage is discarded when Snag quits.
    WholeSession,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RecordingSettings {
    pub mode: RecordMode,
}

impl Default for RecordingSettings {
    fn default() -> Self {
        Self { mode: RecordMode::Manual }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum CaptureMode {
    /// Capture whichever monitor holds the foreground window.
    FollowFocus,
    /// Always capture `fixed_monitor`.
    Fixed,
    /// Capture only one app's window (`window_exe`), wherever it is and
    /// whatever is in front of it.
    Window,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct CaptureSettings {
    pub mode: CaptureMode,
    /// GDI device name like `\\.\DISPLAY2`. Empty = primary monitor.
    pub fixed_monitor: String,
    pub capture_cursor: bool,
    /// Window mode: the app's exe file name (`game.exe`), found again after
    /// restarts, and its window title when it was picked (preferred when
    /// the app has several windows).
    pub window_exe: String,
    pub window_title: String,
}

impl Default for CaptureSettings {
    fn default() -> Self {
        Self {
            mode: CaptureMode::FollowFocus,
            fixed_monitor: String::new(),
            capture_cursor: true,
            window_exe: String::new(),
            window_title: String::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct VideoSettings {
    /// Which auto-tuned preset these values came from, or `Custom` after a
    /// manual override.
    pub preset: Preset,
    pub encoder: EncoderKind,
    /// Output height in pixels (width follows the primary monitor's aspect
    /// ratio). 0 = native resolution of the primary monitor.
    pub output_height: u32,
    pub fps: u32,
    /// The H.264 bitrate. HEVC records at `encode::video_kbps` of it.
    pub bitrate_kbps: u32,
    /// Record HEVC (smaller files) where the encoder can. A separate switch,
    /// not more `EncoderKind`s: an older Snag can't read those (and would
    /// set the whole settings file aside), while it just ignores this.
    pub hevc: bool,
}

impl VideoSettings {
    /// HEVC is on and this PC's encoder can do it.
    pub fn use_hevc(&self, hardware: Option<&HardwareInfo>) -> bool {
        self.hevc && hardware.is_some_and(|h| h.can_hevc(self.encoder))
    }
}

impl Default for VideoSettings {
    fn default() -> Self {
        // Only used until auto-tune runs on first launch.
        Self {
            preset: Preset::Balanced,
            encoder: EncoderKind::X264,
            output_height: 1080,
            fps: 60,
            bitrate_kbps: 12_000,
            hevc: false,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AudioSettings {
    /// Record PC audio into clips at all.
    pub record_pc_audio: bool,
    /// AAC bitrate. 160 kbps stereo is transparent for game audio.
    pub bitrate_kbps: u32,
    /// true: everything on every playback device. false: only the apps
    /// ticked in `apps`.
    pub whole_pc: bool,
    /// Apps the user ticked or unticked (remembered by exe name, so a
    /// restarted game is picked up again).
    pub apps: Vec<AudioAppChoice>,
    /// Per-device choices for "Whole PC audio" (devices not listed are
    /// included at full volume).
    pub devices: Vec<AudioDeviceChoice>,
    /// Record your microphone (your voice) into clips too.
    pub record_mic: bool,
    /// Microphone endpoint id; empty = Windows' default microphone.
    pub mic_device: String,
    /// 0..=2 (over 1 boosts a quiet mic).
    pub mic_volume: f32,
    /// Also keep the PC's sound and the microphone on tracks of their own,
    /// so the editor can change or drop your voice afterwards.
    pub separate_tracks: bool,
}

impl Default for AudioSettings {
    fn default() -> Self {
        Self {
            record_pc_audio: true,
            bitrate_kbps: 160,
            whole_pc: true,
            apps: Vec::new(),
            devices: Vec::new(),
            record_mic: true,
            mic_device: String::new(),
            mic_volume: 1.0,
            separate_tracks: true,
        }
    }
}

impl AudioSettings {
    /// Source volumes go up to 200 %: a boost for quiet mics and apps.
    pub const MAX_VOLUME: f32 = 2.0;

    /// Changes that need the replay buffer restarted (the rest is applied
    /// live, without losing what's buffered).
    pub fn needs_restart(&self, other: &AudioSettings) -> bool {
        self.record_pc_audio != other.record_pc_audio
            || self.bitrate_kbps != other.bitrate_kbps
            || self.separate_tracks != other.separate_tracks
    }

    /// The user's last choice for the app `exe` (lower-case), if they made one.
    pub fn app_choice(&self, exe: &str) -> Option<&AudioAppChoice> {
        self.apps.iter().find(|c| c.exe.eq_ignore_ascii_case(exe))
    }

    /// Whether the app `exe` is recorded (when not recording the whole PC):
    /// the user's last choice, and ticked for an app they never chose for.
    /// Snag's own window only when ticked by hand.
    pub fn app_included(&self, exe: &str) -> bool {
        match self.app_choice(exe) {
            Some(c) => c.include,
            None => !exe.eq_ignore_ascii_case("snag.exe"),
        }
    }

    /// The app's volume (1.0 until the user changes it).
    pub fn app_volume(&self, exe: &str) -> f32 {
        self.app_choice(exe).map(|c| c.volume).unwrap_or(1.0)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AudioAppChoice {
    /// Lower-case exe file name, e.g. "spotify.exe".
    pub exe: String,
    /// Display name, e.g. "Spotify".
    pub name: String,
    pub include: bool,
    /// 0..=1
    pub volume: f32,
}

impl Default for AudioAppChoice {
    fn default() -> Self {
        Self { exe: String::new(), name: String::new(), include: true, volume: 1.0 }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AudioDeviceChoice {
    /// Windows' endpoint id.
    pub id: String,
    pub name: String,
    pub include: bool,
    /// 0..=1
    pub volume: f32,
}

impl Default for AudioDeviceChoice {
    fn default() -> Self {
        Self { id: String::new(), name: String::new(), include: true, volume: 1.0 }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SoundSettings {
    pub enabled: bool,
    /// 0.0 ..= 1.0
    pub volume: f32,
    /// A sound file picked in Settings (WAV, MP3, OGG...). `None` uses
    /// `assets/sounds/clip.wav`.
    pub file: Option<PathBuf>,
}

impl Default for SoundSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            volume: 0.6,
            file: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum AfterClip {
    /// Do nothing (just the sound).
    Nothing,
    /// Load the clip into the trimmer, but start the window minimized so a
    /// fullscreen game keeps focus. This is the default: popping a window in
    /// front of a game mid-match would be worse than useless.
    OpenTrimmerMinimized,
    /// Bring the trimmer to the front immediately.
    OpenTrimmer,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct TrimmerSettings {
    pub after_clip: AfterClip,
    /// Default export mode: false = fast (keyframe remux), true = precise.
    pub precise_by_default: bool,
    /// Volume of the preview's sound, 0..=1.
    pub preview_volume: f32,
}

impl Default for TrimmerSettings {
    fn default() -> Self {
        Self {
            after_clip: AfterClip::OpenTrimmerMinimized,
            precise_by_default: false,
            preview_volume: 1.0,
        }
    }
}

/// Sharing clips as links.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct UploadSettings {
    /// How long Litterbox keeps a clip: 1, 12, 24 or 72 hours.
    pub litterbox_hours: u32,
}

impl Default for UploadSettings {
    fn default() -> Self {
        Self { litterbox_hours: 72 }
    }
}

impl Settings {
    /// Clamps values a hand-edited file could have broken.
    pub fn sanitize(&mut self) {
        self.buffer_seconds = self.buffer_seconds.clamp(5, 900);
        self.video.fps = self.video.fps.clamp(10, 240);
        self.video.bitrate_kbps = self.video.bitrate_kbps.clamp(500, 200_000);
        if self.video.output_height != 0 {
            self.video.output_height = self.video.output_height.clamp(240, 4320) & !1;
        }
        self.sound.volume = self.sound.volume.clamp(0.0, 1.0);
        self.trimmer.preview_volume = self.trimmer.preview_volume.clamp(0.0, 1.0);
        if !crate::upload::litterbox::HOURS.contains(&self.uploads.litterbox_hours) {
            self.uploads.litterbox_hours = 72;
        }
        self.audio.bitrate_kbps = self.audio.bitrate_kbps.clamp(64, 320);
        for a in &mut self.audio.apps {
            a.volume = a.volume.clamp(0.0, AudioSettings::MAX_VOLUME);
            a.exe = a.exe.to_ascii_lowercase();
        }
        self.audio.mic_volume = self.audio.mic_volume.clamp(0.0, AudioSettings::MAX_VOLUME);
        self.ui.scale = (self.ui.scale.clamp(UiSettings::MIN_SCALE, UiSettings::MAX_SCALE) * 10.0).round() / 10.0;
        for d in &mut self.audio.devices {
            d.volume = d.volume.clamp(0.0, AudioSettings::MAX_VOLUME);
        }
    }

    /// Loads settings. Returns `(settings, first_launch)`.
    ///
    /// A corrupt file is moved aside (not deleted) and defaults are used, so
    /// a typo in a hand-edited file can never stop the app from starting.
    pub fn load() -> (Settings, bool) {
        let path = crate::paths::settings_file();
        match read_json_text(&path) {
            Ok(text) => match serde_json::from_str::<Settings>(&text) {
                Ok(mut s) => {
                    s.sanitize();
                    (s, false)
                }
                Err(e) => {
                    log::error!("settings.json is invalid ({e}); using defaults");
                    let _ = std::fs::rename(&path, path.with_extension("corrupt.json"));
                    (Settings::default(), true)
                }
            },
            Err(_) => (Settings::default(), true),
        }
    }

    /// Saves atomically: write a temp file, then rename over the old one, so a
    /// crash mid-write can't leave a half-written settings file.
    pub fn save(&self) -> Result<()> {
        save_json_atomic(&crate::paths::settings_file(), self)
    }

    /// Modification time of the settings file (used to detect external edits).
    pub fn file_mtime() -> Option<std::time::SystemTime> {
        std::fs::metadata(crate::paths::settings_file())
            .and_then(|m| m.modified())
            .ok()
    }
}

/// Reads a JSON file, tolerating a UTF-8 byte-order mark: Windows editors
/// (older Notepad, PowerShell 5) often add one, and serde_json rejects it.
pub fn read_json_text(path: &Path) -> std::io::Result<String> {
    let text = std::fs::read_to_string(path)?;
    Ok(match text.strip_prefix('\u{feff}') {
        Some(rest) => rest.to_string(),
        None => text,
    })
}

pub fn save_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let tmp = path.with_extension("json.tmp");
    let text = serde_json::to_string_pretty(value)?;
    std::fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_settings_load_old_and_new() {
        // Written by 0.6.6 and older: no window fields.
        let old: Settings = serde_json::from_str(r#"{"capture":{"mode":"Fixed","fixed_monitor":"\\\\.\\DISPLAY2","capture_cursor":false}}"#).unwrap();
        assert_eq!(old.capture.mode, CaptureMode::Fixed);
        assert_eq!(old.capture.fixed_monitor, r"\\.\DISPLAY2");
        assert!(!old.capture.capture_cursor);
        assert_eq!((old.capture.window_exe.as_str(), old.capture.window_title.as_str()), ("", ""));

        let new: Settings = serde_json::from_str(
            r#"{"capture":{"mode":"Window","window_exe":"notepad.exe","window_title":"Untitled - Notepad"}}"#,
        )
        .unwrap();
        assert_eq!(new.capture.mode, CaptureMode::Window);
        assert_eq!(new.capture.window_exe, "notepad.exe");
        assert!(new.capture.capture_cursor, "missing fields keep their defaults");

        // And back.
        let json = serde_json::to_string(&new).unwrap();
        let again: Settings = serde_json::from_str(&json).unwrap();
        assert_eq!(again.capture, new.capture);
        assert_eq!(Settings::default().capture.mode, CaptureMode::FollowFocus);
    }
}
