//! Several audio sources mixed into the one track a clip has.
//!
//! [`MixSource`] decides what to capture from the user's Sound choices and
//! keeps that up to date while recording (an app starts or quits, a device
//! is plugged in, a box is ticked):
//! * **Whole PC audio**: a loopback capture of every playback device, so
//!   Discord on the headset's "Chat" device is recorded along with the game
//!   on its "Game" device.
//! * **Only the ticked apps**: a per-app capture of each ticked app that has
//!   audio open (see `process.rs`). On Windows versions without per-app
//!   capture, the devices those apps play on are captured instead.
//! * **Microphone** (your voice), in either mode, if switched on.
//!
//! [`MixBuffer`] sums the timestamped packets of all sources on the
//! recording's timeline (used by the recorder's audio thread).

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::devices;
use super::loopback::LoopbackSource;
use super::process::ProcessLoopbackSource;
use super::{AudioPacket, AudioSource, CHANNELS};
use crate::config::AudioSettings;

/// The Sound choices, shared between the controller (which updates them
/// when settings change) and the recorder's audio thread (which applies
/// them without restarting the recording).
pub struct SharedSelection {
    inner: Mutex<AudioSettings>,
    version: AtomicU64,
}

impl SharedSelection {
    pub fn new(s: AudioSettings) -> Arc<SharedSelection> {
        Arc::new(SharedSelection { inner: Mutex::new(s), version: AtomicU64::new(1) })
    }

    pub fn set(&self, s: AudioSettings) {
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if *g != s {
            *g = s;
            self.version.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn get(&self) -> (u64, AudioSettings) {
        let g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        (self.version.load(Ordering::Relaxed), g.clone())
    }
}

/// What is being captured right now, for the window's Sound tab.
#[derive(Clone, Debug, Default)]
pub struct CaptureState {
    pub sources: Vec<String>,
    pub note: Option<String>,
}

pub static CAPTURE_STATE: Mutex<CaptureState> = Mutex::new(CaptureState { sources: Vec::new(), note: None });

pub fn capture_state() -> CaptureState {
    CAPTURE_STATE.lock().map(|g| g.clone()).unwrap_or_default()
}

struct Child {
    key: String,
    label: String,
    source: Box<dyn AudioSource>,
    stream: u32,
    gain: f32,
    app: Option<Arc<super::AppId>>,
    /// Only for its app track (see `AudioPacket::extra`).
    extra: bool,
}

/// A source that should be captured (see `MixSource::wanted`).
#[derive(Clone)]
struct Want {
    /// "dev:<id>", "mic:<id>", "pid:<pid>" (a ticked app) or "app:<pid>"
    /// (an app's own track in "Whole PC audio").
    key: String,
    label: String,
    gain: f32,
    app: Option<Arc<super::AppId>>,
}

pub struct MixSource {
    selection: Arc<SharedSelection>,
    seen_version: u64,
    children: Vec<Child>,
    next_stream: u32,
    last_refresh: Option<Instant>,
    /// Per-app capture works on this PC (`None` = not tried yet).
    per_app_ok: Option<bool>,
    scratch: Vec<AudioPacket>,
    /// The choices of the last full refresh with every volume zeroed: if a
    /// change leaves this the same, only volumes moved (a fader is being
    /// dragged) and they're applied without re-scanning devices.
    structure: Option<AudioSettings>,
    /// Exe of each per-app source ("pid:123" -> "spotify.exe").
    app_of_key: HashMap<String, String>,
    /// Device of each "app:" source (its volume applies).
    device_of_key: HashMap<String, String>,
    /// Apps whose own capture (for their track) failed: not retried.
    failed_apps: std::collections::HashSet<u32>,
    /// The apps seen so far, by exe path (their icon is saved once).
    known_apps: HashMap<std::path::PathBuf, Arc<super::AppId>>,
    /// The last answer of `nested`: for which processes, when, which ones.
    nested: Option<(Vec<u32>, Instant, Vec<u32>)>,
}

/// How long `MixSource::nested` keeps its answer for the same processes.
const NESTED_FOR: Duration = Duration::from_secs(30);

/// `s` without its volumes (see `MixSource::structure`).
fn structure_of(s: &AudioSettings) -> AudioSettings {
    let mut t = s.clone();
    t.mic_volume = 0.0;
    t.apps.iter_mut().for_each(|a| a.volume = 0.0);
    t.devices.iter_mut().for_each(|d| d.volume = 0.0);
    t
}

// SAFETY: created and used on the recorder's audio thread only.
unsafe impl Send for MixSource {}

impl MixSource {
    pub fn new(selection: Arc<SharedSelection>) -> MixSource {
        MixSource {
            selection,
            seen_version: 0,
            children: Vec::new(),
            next_stream: 1,
            last_refresh: None,
            per_app_ok: None,
            scratch: Vec::new(),
            structure: None,
            app_of_key: HashMap::new(),
            device_of_key: HashMap::new(),
            failed_apps: Default::default(),
            known_apps: HashMap::new(),
            nested: None,
        }
    }

    /// Who an app is, for its track; its icon is saved for the editor the
    /// first time it's seen.
    fn app_id(&mut self, path: &std::path::Path) -> Arc<super::AppId> {
        if let Some(app) = self.known_apps.get(path) {
            return app.clone();
        }
        let app = Arc::new(super::AppId { exe: devices::exe_key(path), name: devices::app_display_name(path) });
        super::icons::save(path, &app.name);
        self.known_apps.insert(path.to_path_buf(), app.clone());
        app
    }

    /// The volume for source `key` under the choices `s`.
    fn gain_for(&self, key: &str, s: &AudioSettings) -> f32 {
        if key.starts_with("mic:") {
            s.mic_volume
        } else if let Some(id) = key.strip_prefix("dev:") {
            if s.whole_pc { s.devices.iter().find(|d| d.id == id).map(|d| d.volume).unwrap_or(1.0) } else { 1.0 }
        } else if key.starts_with("app:") {
            let dev = self.device_of_key.get(key);
            s.devices.iter().find(|d| Some(&d.id) == dev).map(|d| d.volume).unwrap_or(1.0)
        } else {
            let exe = self.app_of_key.get(key);
            s.apps.iter().find(|a| Some(&a.exe) == exe).map(|a| a.volume).unwrap_or(1.0)
        }
    }

    /// Only volumes changed: apply them, keep everything else.
    fn update_gains(&mut self) {
        let (version, s) = self.selection.get();
        self.seen_version = version;
        let gains: Vec<f32> = self.children.iter().map(|c| self.gain_for(&c.key, &s)).collect();
        for (c, g) in self.children.iter_mut().zip(gains) {
            c.gain = g;
        }
    }

    /// What should be captured now.
    fn wanted(&mut self, s: &AudioSettings) -> (Vec<Want>, Option<String>) {
        let (mut out, note) = self.wanted_playback(s);
        if s.record_mic {
            let mics = devices::capture_devices().unwrap_or_default();
            let mic = if s.mic_device.is_empty() {
                mics.iter().find(|m| m.is_default)
            } else {
                mics.iter().find(|m| m.id == s.mic_device)
            };
            let name = mic.map(|m| m.name.clone()).unwrap_or_else(|| "Microphone".into());
            // "mic:" alone = follow the default microphone.
            out.push(Want { key: format!("mic:{}", s.mic_device), label: name, gain: s.mic_volume, app: None });
        }
        (out, note)
    }

    fn wanted_playback(&mut self, s: &AudioSettings) -> (Vec<Want>, Option<String>) {
        let mut out = Vec::new();
        let devices = devices::render_devices().unwrap_or_default();
        if s.whole_pc {
            let mut included = Vec::new();
            for d in &devices {
                let choice = s.devices.iter().find(|c| c.id == d.id);
                if choice.is_some_and(|c| !c.include) {
                    continue;
                }
                let gain = choice.map(|c| c.volume).unwrap_or(1.0);
                included.push((d.id.clone(), gain));
                out.push(Want { key: format!("dev:{}", d.id), label: d.name.clone(), gain, app: None });
            }
            if s.separate_tracks && self.per_app_ok != Some(false) {
                out.extend(self.app_tracks_whole_pc(&included));
            }
            return (out, None);
        }
        // Sessions of ticked apps (playing or just open). An app the user
        // never chose for counts as ticked (`AudioSettings::app_included`).
        let mut pids: Vec<(u32, Arc<super::AppId>, f32, String)> = Vec::new(); // pid, app, gain, device
        let mut open_apps = 0;
        for sess in devices::sessions() {
            if pids.iter().any(|p| p.0 == sess.pid) {
                continue;
            }
            let Some(path) = crate::win::process_exe_path(sess.pid) else { continue };
            let key = devices::exe_key(&path);
            open_apps += 1;
            if s.app_included(&key) {
                self.app_of_key.insert(format!("pid:{}", sess.pid), key.clone());
                pids.push((sess.pid, self.app_id(&path), s.app_volume(&key), sess.device_id.clone()));
            }
        }
        if pids.is_empty() && open_apps > 0 {
            return (out, Some("No open app is ticked, so no app sound is recorded.".into()));
        }
        if self.per_app_ok != Some(false) {
            // A process inside another captured process's tree is already
            // included in that capture.
            let nested = self.nested(pids.iter().map(|p| p.0).collect());
            for (pid, app, gain, _) in &pids {
                if nested.contains(pid) {
                    continue;
                }
                out.push(Want { key: format!("pid:{pid}"), label: app.name.clone(), gain: *gain, app: Some(app.clone()) });
            }
            return (out, None);
        }
        // Fallback: whole devices the ticked apps play on.
        let mut seen = Vec::new();
        for (_, _, _, dev) in &pids {
            if !seen.contains(dev) {
                seen.push(dev.clone());
                let name = devices.iter().find(|d| &d.id == dev).map(|d| d.name.clone()).unwrap_or_default();
                out.push(Want { key: format!("dev:{dev}"), label: name, gain: 1.0, app: None });
            }
        }
        let note = "Per-app capture needs Windows 10 version 2004 or newer, so Snag records the whole \
                    devices your ticked apps play on (other sounds on them are included).";
        (out, Some(note.into()))
    }

    /// "Whole PC audio" with separate tracks: every app with sound open on
    /// an included device is also captured on its own, for its track (at
    /// that device's volume, like in the PC sound).
    fn app_tracks_whole_pc(&mut self, included: &[(String, f32)]) -> Vec<Want> {
        let mut apps: Vec<(u32, Arc<super::AppId>, f32)> = Vec::new();
        for sess in devices::sessions() {
            let Some(&(_, gain)) = included.iter().find(|(id, _)| *id == sess.device_id) else { continue };
            if apps.iter().any(|a| a.0 == sess.pid) || self.failed_apps.contains(&sess.pid) {
                continue;
            }
            let Some(path) = crate::win::process_exe_path(sess.pid) else { continue };
            self.device_of_key.insert(format!("app:{}", sess.pid), sess.device_id.clone());
            apps.push((sess.pid, self.app_id(&path), gain));
        }
        // A process inside another captured one's tree is in that capture.
        let nested = self.nested(apps.iter().map(|a| a.0).collect());
        apps.into_iter()
            .filter(|(pid, _, _)| !nested.contains(pid))
            .map(|(pid, app, gain)| Want { key: format!("app:{pid}"), label: app.name.clone(), gain, app: Some(app) })
            .collect()
    }

    /// Which of `pids` run inside another one's process tree. Going through
    /// every process on the PC is most of a refresh's work, so it's done
    /// again only for other processes, or now and then.
    fn nested(&mut self, pids: Vec<u32>) -> Vec<u32> {
        if pids.len() < 2 {
            return Vec::new();
        }
        if let Some((of, at, found)) = &self.nested
            && *of == pids
            && at.elapsed() < NESTED_FOR
        {
            return found.clone();
        }
        let parents = devices::parent_pids();
        let inside = |pid: &u32| pids.iter().any(|r| r != pid && devices::is_descendant(*pid, *r, &parents));
        let found: Vec<u32> = pids.iter().copied().filter(inside).collect();
        self.nested = Some((pids, Instant::now(), found.clone()));
        found
    }

    fn refresh(&mut self) {
        let (version, s) = self.selection.get();
        self.seen_version = version;
        self.last_refresh = Some(Instant::now());
        self.structure = Some(structure_of(&s));
        let (mut wanted, mut note) = self.wanted(&s);

        // Drop sources no longer wanted (or whose app quit).
        self.children.retain(|c| wanted.iter().any(|w| w.key == c.key));
        for Want { key, label, gain, app } in wanted.clone() {
            if let Some(c) = self.children.iter_mut().find(|c| c.key == key) {
                c.gain = gain;
                c.label = label;
                continue;
            }
            let extra = key.starts_with("app:");
            let source: Option<Box<dyn AudioSource>> = if let Some(id) = key.strip_prefix("dev:") {
                Some(Box::new(LoopbackSource::for_device(id)))
            } else if let Some(id) = key.strip_prefix("mic:") {
                Some(Box::new(LoopbackSource::microphone(Some(id).filter(|i| !i.is_empty()))))
            } else if let Some(pid) = key.strip_prefix("app:").and_then(|p| p.parse::<u32>().ok()) {
                match ProcessLoopbackSource::new(pid) {
                    Ok(s) => {
                        log::info!("PC audio: {label} (process {pid}) also on its own, for its track");
                        Some(Box::new(s))
                    }
                    Err(e) => {
                        log::info!("PC audio: no own track for {label}: {e:#}");
                        self.failed_apps.insert(pid);
                        None
                    }
                }
            } else if let Some(pid) = key.strip_prefix("pid:").and_then(|p| p.parse().ok()) {
                match ProcessLoopbackSource::new(pid) {
                    Ok(s) => {
                        self.per_app_ok = Some(true);
                        log::info!("PC audio: capturing {label} (process {pid})");
                        Some(Box::new(s))
                    }
                    Err(e) => {
                        log::warn!("PC audio: per-app capture of {label} failed: {e:#}");
                        if self.per_app_ok.is_none() {
                            // Never worked on this PC: switch to the device fallback.
                            self.per_app_ok = Some(false);
                            self.children.clear();
                            let (w, n) = self.wanted(&s);
                            wanted = w;
                            note = n;
                            return self.apply_fallback(wanted, note);
                        }
                        None
                    }
                }
            } else {
                None
            };
            if let Some(source) = source {
                self.children.push(Child { key, label, source, stream: self.next_stream, gain, app, extra });
                self.next_stream += 1;
            }
        }
        self.publish(note);
    }

    fn apply_fallback(&mut self, wanted: Vec<Want>, note: Option<String>) {
        for Want { key, label, gain, .. } in wanted {
            let source = if let Some(id) = key.strip_prefix("dev:") {
                LoopbackSource::for_device(id)
            } else if let Some(id) = key.strip_prefix("mic:") {
                LoopbackSource::microphone(Some(id).filter(|i| !i.is_empty()))
            } else {
                continue;
            };
            {
                let source = Box::new(source);
                self.children.push(Child { key, label, source, stream: self.next_stream, gain, app: None, extra: false });
                self.next_stream += 1;
            }
        }
        self.publish(note);
    }

    fn publish(&self, note: Option<String>) {
        // Apps captured only for their own track aren't listed: the devices
        // already have their sound.
        let sources = self.children.iter().filter(|c| !c.extra).map(|c| c.label.clone()).collect::<Vec<_>>();
        if let Ok(mut g) = CAPTURE_STATE.lock() {
            if g.sources != sources {
                log::info!("PC audio sources: {}", if sources.is_empty() { "none".into() } else { sources.join(", ") });
            }
            *g = CaptureState { sources, note };
        }
    }
}

impl AudioSource for MixSource {
    fn poll(&mut self, out: &mut Vec<AudioPacket>, start: u64, now: u64) {
        let changed = self.selection.version.load(Ordering::Relaxed) != self.seen_version;
        if changed && self.structure.is_some() {
            let (_, s) = self.selection.get();
            if self.structure.as_ref() == Some(&structure_of(&s)) {
                self.update_gains(); // just a fader moving: no re-scan
            }
        }
        let changed = self.selection.version.load(Ordering::Relaxed) != self.seen_version;
        // Every 2 s: apps start and quit, devices come and go.
        if changed || self.last_refresh.is_none_or(|t| t.elapsed() >= Duration::from_secs(2)) {
            self.refresh();
        }
        for c in &mut self.children {
            self.scratch.clear();
            c.source.poll(&mut self.scratch, start, now);
            for mut p in self.scratch.drain(..) {
                if c.gain > 1.0 {
                    for v in &mut p.samples {
                        *v = boost(*v, c.gain);
                    }
                } else if c.gain != 1.0 {
                    for v in &mut p.samples {
                        *v *= c.gain;
                    }
                }
                p.stream = c.stream;
                p.mic = c.key.starts_with("mic:");
                p.app = c.app.clone();
                p.extra = c.extra;
                out.push(p);
            }
        }
    }
}

impl Drop for MixSource {
    fn drop(&mut self) {
        if let Ok(mut g) = CAPTURE_STATE.lock() {
            *g = CaptureState::default();
        }
    }
}

/// A source turned up past 100 %: everything gets `gain` times louder, but
/// peaks that would go past full scale are rounded off (a soft knee from
/// 80 %, about -2 dB) instead of clipping harshly.
pub fn boost(v: f32, gain: f32) -> f32 {
    const KNEE: f32 = 0.8;
    let x = v * gain;
    let a = x.abs();
    if a <= KNEE { x } else { (KNEE + (1.0 - KNEE) * ((a - KNEE) / (1.0 - KNEE)).tanh()).copysign(x) }
}

/// Sums packets from several sources on one timeline.
///
/// Positions are in audio frames on the recording timeline. Everything
/// before `base` has been handed out already; `buf` holds the frames from
/// `base` on that are still being mixed. Packets of the same stream that
/// arrive within 10 ms of where the previous one ended are treated as
/// contiguous (timestamps jitter a little), so a stream never clicks.
pub struct MixBuffer {
    base: i64,
    buf: VecDeque<f32>,
    expected: HashMap<u32, i64>,
}

/// 10 ms of timestamp jitter is treated as contiguous.
const TOLERANCE: i64 = 480;
/// Packets more than 2 s ahead of the output are dropped (bad timestamps).
const MAX_AHEAD: i64 = 96_000;

impl MixBuffer {
    pub fn new(base: i64) -> MixBuffer {
        MixBuffer { base, buf: VecDeque::new(), expected: HashMap::new() }
    }

    pub fn base(&self) -> i64 {
        self.base
    }

    /// Adds a packet whose first frame belongs at timeline frame `pos`.
    /// Returns how many frames arrived too late to be used.
    pub fn add(&mut self, stream: u32, pos: i64, samples: &[f32]) -> i64 {
        let frames = (samples.len() / CHANNELS) as i64;
        let pos = match self.expected.get(&stream) {
            Some(&e) if (pos - e).abs() <= TOLERANCE => e,
            _ => pos,
        };
        self.expected.insert(stream, pos + frames);
        let late = (self.base - pos).clamp(0, frames);
        let off = pos + late - self.base;
        let n = frames - late;
        if n <= 0 || off + n > MAX_AHEAD {
            return late;
        }
        let need = ((off + n) as usize) * CHANNELS;
        if self.buf.len() < need {
            self.buf.resize(need, 0.0);
        }
        let src = &samples[late as usize * CHANNELS..];
        for (i, v) in src.iter().enumerate() {
            self.buf[off as usize * CHANNELS + i] += v;
        }
        late
    }

    /// Hands out every frame before `target` (silence where nothing
    /// played), clipped to -1..=1.
    pub fn take_until(&mut self, target: i64, out: &mut Vec<f32>) {
        out.clear();
        let n = (target - self.base).max(0) as usize;
        for _ in 0..n * CHANNELS {
            out.push(self.buf.pop_front().unwrap_or(0.0).clamp(-1.0, 1.0));
        }
        self.base += n as i64;
    }
}

/// Which app used an app track when (stream seconds), so saved clips can
/// name their tracks and leave out the unused ones.
#[derive(Clone, Debug, PartialEq)]
pub struct AppTrackUse {
    /// 0..`APP_TRACKS` (the last is `OTHER_APPS`).
    pub track: usize,
    pub name: String,
    pub exe: String,
    pub from: f64,
    pub to: f64,
}

/// Shared between the recorder's audio thread and whoever saves clips.
pub type AppTrackLog = Arc<Mutex<Vec<AppTrackUse>>>;

/// The app tracks used between stream seconds `from` and `to`, in track
/// order, with the name each gets in a clip ("Spotify"; several apps that
/// took turns on one track over a long recording: "Spotify / Brave").
pub fn app_tracks_in(log: &[AppTrackUse], from: f64, to: f64) -> Vec<(usize, String)> {
    // A second of slack each way: a track that turns out silent costs a
    // few bytes, a missing one loses that app's sound.
    let (from, to) = (from - 1.0, to + 1.0);
    let mut out: Vec<(usize, String)> = Vec::new();
    for track in 0..super::APP_TRACKS {
        let mut names: Vec<&str> = Vec::new();
        for u in log.iter().filter(|u| u.track == track && u.from <= to && u.to >= from) {
            if !names.contains(&u.name.as_str()) {
                names.push(&u.name);
            }
        }
        if names.is_empty() {
            continue;
        }
        let name = if track == super::APP_TRACKS - 1 { super::OTHER_APPS.to_string() } else { names.join(" / ") };
        out.push((track, name));
    }
    out
}

/// An app track's current app.
struct Slot {
    app: Arc<super::AppId>,
    /// Timeline frame where its sound last played.
    last: i64,
}

/// The sound being recorded, on the recording's timeline: one mix of
/// everything or, with separate tracks, that mix, the PC's sound alone, the
/// microphone alone (`audio::TRACK_NAMES`) and one track per app
/// (`audio::APP_TRACKS`).
///
/// An app gets a track the first time it plays sound, and keeps it. A
/// track goes to another app only after its app has been silent for longer
/// than the buffer, so a clip never mixes two apps on one track. When every
/// track is taken, more apps share the last one ("Other apps").
pub struct TrackMixer {
    all: MixBuffer,
    /// With separate tracks: PC sound, microphone, then the app tracks.
    parts: Vec<MixBuffer>,
    scratch: Vec<Vec<f32>>,
    /// The apps on the named app tracks (all but the last).
    slots: Vec<Option<Slot>>,
    /// Frames of silence after which an app track may change hands.
    reuse_after: i64,
    log: AppTrackLog,
}

/// Quieter than this counts as silence (the lowest 16-bit step).
const SILENT: f32 = 1.0 / 32768.0;

impl TrackMixer {
    /// `reuse_after`: seconds an app track stays with a silent app (the
    /// buffer's length, plus a little).
    pub fn new(base: i64, separate: bool, reuse_after: f64, log: AppTrackLog) -> TrackMixer {
        let parts = if separate { super::track_count(true) - 1 } else { 0 };
        TrackMixer {
            all: MixBuffer::new(base),
            parts: (0..parts).map(|_| MixBuffer::new(base)).collect(),
            scratch: vec![Vec::new(); parts + 1],
            slots: (0..super::APP_TRACKS - 1).map(|_| None).collect(),
            reuse_after: (reuse_after * super::SAMPLE_RATE as f64) as i64,
            log,
        }
    }

    pub fn base(&self) -> i64 {
        self.all.base()
    }

    /// Adds a packet whose first frame belongs at timeline frame `pos`.
    /// Returns how many frames arrived too late to be used.
    pub fn add(&mut self, p: &AudioPacket, pos: i64) -> i64 {
        let late = if p.extra { 0 } else { self.all.add(p.stream, pos, &p.samples) };
        if self.parts.is_empty() {
            return late;
        }
        if !p.extra {
            self.parts[p.mic as usize].add(p.stream, pos, &p.samples);
        }
        if let Some(app) = &p.app {
            let loud = p.samples.iter().any(|v| v.abs() > SILENT);
            let end = pos + (p.samples.len() / CHANNELS) as i64;
            if let Some(track) = self.track_for(app, pos, end, loud) {
                self.parts[2 + track].add(p.stream, pos, &p.samples);
            }
        }
        late
    }

    /// The app track for `app`'s sound from `pos` to `end` (None: it has no
    /// track and this is silence).
    fn track_for(&mut self, app: &Arc<super::AppId>, pos: i64, end: i64, loud: bool) -> Option<usize> {
        let held = self.slots.iter().position(|s| s.as_ref().is_some_and(|s| s.app.exe == app.exe));
        let track = match held {
            Some(i) => i,
            None if !loud => return None,
            None => {
                let reuse = self.reuse_after;
                match self.slots.iter().position(|s| s.as_ref().is_none_or(|s| pos - s.last > reuse)) {
                    Some(i) => {
                        log::info!("PC audio: {} has its own track ({})", app.name, i + 1);
                        self.slots[i] = Some(Slot { app: app.clone(), last: end });
                        i
                    }
                    None => self.slots.len(), // "Other apps"
                }
            }
        };
        if loud {
            if let Some(Some(s)) = self.slots.get_mut(track) {
                s.last = end;
            }
            self.note_use(track, app, pos, end);
        }
        Some(track)
    }

    fn note_use(&self, track: usize, app: &super::AppId, pos: i64, end: i64) {
        let rate = super::SAMPLE_RATE as f64;
        let (from, to) = (pos as f64 / rate, end as f64 / rate);
        let mut log = self.log.lock().unwrap_or_else(|p| p.into_inner());
        let gap = self.reuse_after as f64 / rate;
        match log.iter_mut().rev().find(|u| u.track == track && u.exe == app.exe) {
            Some(u) if from - u.to <= gap => u.to = u.to.max(to),
            _ => log.push(AppTrackUse { track, name: app.name.clone(), exe: app.exe.clone(), from, to }),
        }
    }

    /// Hands out every frame before `target`, the tracks side by side
    /// (stereo, or two channels per track: each track's left and right).
    pub fn take_until(&mut self, target: i64, out: &mut Vec<f32>) {
        if self.parts.is_empty() {
            return self.all.take_until(target, out);
        }
        let (first, rest) = self.scratch.split_first_mut().expect("scratch for every track");
        self.all.take_until(target, first);
        for (part, buf) in self.parts.iter_mut().zip(rest.iter_mut()) {
            part.take_until(target, buf);
        }
        out.clear();
        out.reserve(first.len() * self.scratch.len());
        for i in (0..self.scratch[0].len()).step_by(CHANNELS) {
            for track in &self.scratch {
                out.extend_from_slice(&track[i..i + CHANNELS]);
            }
        }
    }
}

#[cfg(test)]
mod tests {

    fn mixer(separate: bool) -> TrackMixer {
        TrackMixer::new(0, separate, 1.0, AppTrackLog::default())
    }

    /// Track `t` (0 = all, 1 = PC, 2 = mic, 3.. = apps) of frame `f`, left.
    fn at(out: &[f32], f: usize, t: usize) -> f32 {
        out[f * crate::audio::track_count(true) * CHANNELS + t * CHANNELS]
    }

    #[test]
    fn separate_tracks_hold_the_mix_the_pc_and_the_mic() {
        let packet = |mic: bool, v: f32| AudioPacket { stream: mic as u32, mic, ..AudioPacket::new(0, tone(10, v)) };
        let mut out = Vec::new();
        let mut t = mixer(true);
        t.add(&packet(false, 0.25), 0);
        t.add(&packet(true, 0.5), 5);
        t.take_until(15, &mut out);
        let width = crate::audio::track_count(true) * CHANNELS;
        assert_eq!(out.len(), 15 * width);
        assert_eq!(out[..6], [0.25, 0.25, 0.25, 0.25, 0.0, 0.0], "only the PC");
        assert_eq!(out[5 * width..5 * width + 6], [0.75, 0.75, 0.25, 0.25, 0.5, 0.5], "both");
        assert_eq!(out[12 * width..12 * width + 6], [0.5, 0.5, 0.0, 0.0, 0.5, 0.5], "only the microphone");
        assert!(out.chunks(width).all(|f| f[6..].iter().all(|v| *v == 0.0)), "no app: app tracks silent");
        assert_eq!(t.base(), 15);
        // Off: one stereo mix, as before.
        let mut t = mixer(false);
        t.add(&packet(false, 0.25), 0);
        t.add(&packet(true, 0.5), 5);
        t.take_until(15, &mut out);
        assert_eq!(out.len(), 15 * 2);
        assert_eq!(out[5 * 2], 0.75);
    }

    fn app(exe: &str) -> Arc<crate::audio::AppId> {
        Arc::new(crate::audio::AppId { exe: exe.into(), name: exe.trim_end_matches(".exe").into() })
    }

    #[test]
    fn each_app_gets_a_track_when_it_plays() {
        let rate = crate::audio::SAMPLE_RATE as i64;
        let (game, chat) = (app("game.exe"), app("chat.exe"));
        let packet = |a: &Arc<crate::audio::AppId>, stream: u32, v: f32, extra: bool| AudioPacket {
            stream,
            app: Some(a.clone()),
            extra,
            ..AudioPacket::new(0, tone(10, v))
        };
        let log = AppTrackLog::default();
        let mut t = TrackMixer::new(0, true, 1.0, log.clone());
        let mut out = Vec::new();
        // Silence opens no track; sound does, in the order apps play.
        t.add(&packet(&chat, 2, 0.0, false), 0);
        t.add(&packet(&game, 1, 0.25, false), 0);
        t.add(&packet(&chat, 2, 0.5, false), 10);
        t.take_until(20, &mut out);
        assert_eq!((at(&out, 5, 0), at(&out, 5, 1), at(&out, 5, 3), at(&out, 5, 4)), (0.25, 0.25, 0.25, 0.0));
        assert_eq!((at(&out, 15, 0), at(&out, 15, 3), at(&out, 15, 4)), (0.5, 0.0, 0.5));
        // "Whole PC audio": an app's own capture goes only to its track
        // (the device capture already has it in the PC sound).
        t.add(&packet(&game, 3, 0.125, true), 20);
        t.take_until(30, &mut out);
        assert_eq!((at(&out, 5, 0), at(&out, 5, 1), at(&out, 5, 3)), (0.0, 0.0, 0.125));
        let uses = log.lock().unwrap().clone();
        assert_eq!(uses.iter().map(|u| (u.track, u.name.as_str())).collect::<Vec<_>>(), [(0, "game"), (1, "chat")]);
        assert_eq!(app_tracks_in(&uses, 0.0, 1.0), [(0, "game".to_string()), (1, "chat".to_string())]);

        // Five more apps: four take the free named tracks, the last two
        // share "Other apps".
        for (i, name) in ["a.exe", "b.exe", "c.exe", "d.exe", "e.exe"].iter().enumerate() {
            t.add(&packet(&app(name), 10 + i as u32, 0.1, false), 30);
        }
        let tracks = app_tracks_in(&log.lock().unwrap(), 0.0, 1.0);
        assert_eq!(tracks.len(), crate::audio::APP_TRACKS);
        assert_eq!(tracks.last().unwrap(), &(crate::audio::APP_TRACKS - 1, crate::audio::OTHER_APPS.to_string()));

        // A track changes hands only after its app was silent longer than
        // the buffer (1 s here): "game" stops (and "d" and "e", on "Other
        // apps"); 2 s later "new" takes its track. A clip of the last second
        // names it "new"; one spanning both, "game / new" (a long recording).
        let new = app("new.exe");
        for k in 1..=4 {
            for (s, a) in [(20u32, &chat), (21, &app("a.exe")), (22, &app("b.exe")), (23, &app("c.exe"))] {
                t.add(&packet(a, s, 0.1, false), k * rate / 2);
                // Still silent longer than the buffer: no track changes hands.
                assert_eq!(t.slots.iter().flatten().filter(|s| s.app.exe == "game.exe").count(), 1);
            }
        }
        t.add(&packet(&new, 30, 0.3, false), 2 * rate + 100);
        let uses = log.lock().unwrap().clone();
        assert_eq!(uses.iter().filter(|u| u.exe == "new.exe").map(|u| u.track).collect::<Vec<_>>(), [0]);
        assert_eq!(app_tracks_in(&uses, 2.0, 2.5)[0], (0, "new".to_string()));
        assert_eq!(app_tracks_in(&uses, 0.0, 2.5)[0], (0, "game / new".to_string()));
        assert!(app_tracks_in(&uses, 30.0, 40.0).is_empty(), "nothing played then");
    }

    #[test]
    fn boost_is_louder_but_never_past_full_scale() {
        assert_eq!(super::boost(0.1, 2.0), 0.2);
        assert_eq!(super::boost(-0.3, 2.0), -0.6);
        let mut last = 0.0;
        for i in 1..=200 {
            let v = super::boost(i as f32 / 100.0, 2.0);
            assert!(v >= last && v <= 1.0, "{i}: {v}");
            last = v;
        }
        assert!(super::boost(-0.9, 2.0) < -0.8);
    }
    use super::*;

    fn tone(frames: usize, v: f32) -> Vec<f32> {
        vec![v; frames * CHANNELS]
    }

    #[test]
    fn mixes_two_streams_by_time() {
        let mut m = MixBuffer::new(0);
        m.add(1, 0, &tone(100, 0.25));
        m.add(2, 50, &tone(100, 0.5));
        let mut out = Vec::new();
        m.take_until(200, &mut out);
        assert_eq!(out.len(), 400);
        assert_eq!(out[2 * 10], 0.25, "only stream 1");
        assert_eq!(out[2 * 60], 0.75, "both");
        assert_eq!(out[2 * 120], 0.5, "only stream 2");
        assert_eq!(out[2 * 170], 0.0, "silence");
        assert_eq!(m.base(), 200);
    }

    #[test]
    fn jitter_is_contiguous_and_late_audio_is_trimmed() {
        let mut m = MixBuffer::new(0);
        m.add(1, 0, &tone(100, 0.1));
        // 5 frames of timestamp jitter: placed right after the first packet.
        m.add(1, 105, &tone(100, 0.2));
        let mut out = Vec::new();
        m.take_until(150, &mut out);
        assert_eq!(out[2 * 99], 0.1);
        assert_eq!(out[2 * 100], 0.2, "no gap from jitter");
        // Arrives after its first 30 frames were already handed out.
        let late = m.add(2, 120, &tone(60, 0.3));
        assert_eq!(late, 30);
        m.take_until(200, &mut out);
        assert!((out[0] - 0.5).abs() < 1e-6, "late packet's remainder is mixed in");
        // Loud sums are clipped.
        m.add(3, 200, &tone(10, 0.9));
        m.add(4, 200, &tone(10, 0.9));
        m.take_until(210, &mut out);
        assert_eq!(out[0], 1.0);
    }
}
