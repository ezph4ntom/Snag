//! The loudness of each of a clip's sound tracks over time, for the
//! editor's track rows (the microphone, each app).
//!
//! A worker thread runs one ffmpeg over the clip: every audio track is
//! mixed down to mono at a low sample rate and all of them come back
//! side by side, one channel per track. Each 10 ms keeps its loudest moment,
//! as a level from 0 (silence, or quieter than [`FLOOR_DB`]) to 255 (full
//! scale), on a decibel scale so quiet voices still show. The levels arrive
//! as they're read, so the rows fill in from the left; afterwards nothing
//! runs.

use std::io::Read;
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use anyhow::{Context, Result};

use super::ClipProbe;
use crate::win::{BELOW_NORMAL_PRIORITY_CLASS, CREATE_NO_WINDOW};

/// Levels per second of sound.
pub const PER_SECOND: f64 = 100.0;
/// The quietest level shown; anything quieter is drawn as silence.
pub const FLOOR_DB: f32 = -60.0;
/// Sample rate the tracks are read at: plenty for a picture of loudness.
const RATE: usize = 8000;
const PER_LEVEL: usize = RATE / PER_SECOND as usize;

#[derive(Default)]
struct Shared {
    stop: AtomicBool,
    /// One list of levels per track.
    levels: Mutex<Vec<Vec<u8>>>,
}

/// The levels of one clip's tracks, arriving as they're read. Dropping it
/// stops.
pub struct Waves {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

/// A sample's loudness (0..=1 of full scale) as a level.
pub fn level_of(peak: f32) -> u8 {
    if peak <= 0.0 {
        return 0;
    }
    let db = 20.0 * peak.log10();
    (((db - FLOOR_DB) / -FLOOR_DB).clamp(0.0, 1.0) * 255.0).round() as u8
}

/// How high a `level` is drawn (0..=1), turned up or down by `gain` (1 =
/// as recorded). Silence stays silent at any gain.
pub fn height_of(level: u8, gain: f32) -> f32 {
    if level == 0 || gain <= 0.0 {
        return 0.0;
    }
    let db = FLOOR_DB + f32::from(level) / 255.0 * -FLOOR_DB + 20.0 * gain.log10();
    ((db - FLOOR_DB) / -FLOOR_DB).clamp(0.0, 1.0)
}

impl Waves {
    /// `wake` is called whenever more levels have arrived.
    pub fn start(probe: Arc<ClipProbe>, wake: impl Fn() + Send + 'static) -> Waves {
        let shared = Arc::new(Shared::default());
        let s = shared.clone();
        let thread = std::thread::Builder::new()
            .name("waves".into())
            .spawn(move || {
                if let Err(e) = read(&probe, &s, &wake) {
                    if !s.stop.load(Ordering::Relaxed) {
                        log::warn!("sound pictures: {e:#}");
                    }
                }
            })
            .ok();
        Waves { shared, thread }
    }

    /// Runs `f` with the levels so far, one list per track.
    pub fn with<R>(&self, f: impl FnOnce(&[Vec<u8>]) -> R) -> R {
        f(&self.shared.levels.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Still reading.
    pub fn running(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }

    /// Stops and waits until ffmpeg has let go of the clip (a few ms).
    pub fn stop_and_wait(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Waves {
    fn drop(&mut self) {
        // Not joined: the window shouldn't wait for it.
        self.shared.stop.store(true, Ordering::Relaxed);
    }
}

struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The ffmpeg filter that puts `tracks` audio tracks side by side as mono
/// channels at [`RATE`], ending in `[out]`.
fn filter(tracks: usize) -> String {
    let mut f: String = (0..tracks).map(|i| format!("[0:a:{i}]aresample={RATE},aformat=sample_fmts=s16:channel_layouts=mono[a{i}];")).collect();
    if tracks == 1 {
        f.push_str("[a0]anull[out]");
    } else {
        f.extend((0..tracks).map(|i| format!("[a{i}]")));
        f.push_str(&format!("amerge=inputs={tracks}[out]"));
    }
    f
}

fn read(probe: &ClipProbe, shared: &Shared, wake: &dyn Fn()) -> Result<()> {
    let tracks = probe.audio_tracks;
    if tracks == 0 {
        return Ok(());
    }
    *shared.levels.lock().unwrap_or_else(|e| e.into_inner()) = vec![Vec::new(); tracks];
    let mut cmd = Command::new(crate::paths::ffmpeg_exe());
    cmd.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS)
        .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-threads", "1", "-i"])
        .arg(&probe.path)
        .args(["-filter_complex", &filter(tracks), "-map", "[out]", "-f", "s16le", "-acodec", "pcm_s16le", "pipe:1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = KillOnDrop(cmd.spawn().context("could not start ffmpeg")?);
    let mut out = child.0.stdout.take().context("no ffmpeg stdout")?;

    // Half a second of sound at a time.
    let frame = tracks * 2;
    let mut buf = vec![0u8; frame * PER_LEVEL * 50];
    let mut have = 0;
    let mut peaks = vec![0i32; tracks];
    let mut in_level = 0;
    loop {
        if shared.stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        let n = out.read(&mut buf[have..])?;
        let end = n == 0;
        have += n;
        let whole = have / frame * frame;
        let mut new: Vec<Vec<u8>> = vec![Vec::new(); tracks];
        for sample in buf[..whole].chunks_exact(frame) {
            for (t, pair) in sample.as_chunks::<2>().0.iter().enumerate() {
                let v = i32::from(i16::from_le_bytes(*pair)).abs();
                peaks[t] = peaks[t].max(v);
            }
            in_level += 1;
            if in_level == PER_LEVEL {
                for (t, p) in peaks.iter_mut().enumerate() {
                    new[t].push(level_of(*p as f32 / 32768.0));
                    *p = 0;
                }
                in_level = 0;
            }
        }
        buf.copy_within(whole..have, 0);
        have -= whole;
        if end && in_level > 0 {
            for (t, p) in peaks.iter().enumerate() {
                new[t].push(level_of(*p as f32 / 32768.0));
            }
        }
        if new.first().is_some_and(|v| !v.is_empty()) {
            let mut levels = shared.levels.lock().unwrap_or_else(|e| e.into_inner());
            for (all, more) in levels.iter_mut().zip(new) {
                all.extend(more);
            }
            drop(levels);
            wake();
        }
        if end {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_are_decibels() {
        assert_eq!(level_of(0.0), 0);
        assert_eq!(level_of(1.0), 255);
        // Half of full scale is -6 dB: most of the height, not half.
        assert!((226..=232).contains(&level_of(0.5)), "{}", level_of(0.5));
        // Quieter than the floor: silence.
        assert_eq!(level_of(0.0005), 0);
        // Drawn as recorded, louder, quieter.
        assert!((height_of(255, 1.0) - 1.0).abs() < 1e-6);
        assert_eq!(height_of(0, 2.0), 0.0);
        assert_eq!(height_of(200, 0.0), 0.0);
        let h = height_of(128, 1.0);
        assert!(height_of(128, 2.0) > h && height_of(128, 0.5) < h);
        assert!((height_of(255, 2.0) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn tracks_are_put_side_by_side() {
        assert_eq!(filter(1), format!("[0:a:0]aresample={RATE},aformat=sample_fmts=s16:channel_layouts=mono[a0];[a0]anull[out]"));
        let f = filter(3);
        assert!(f.contains("[0:a:2]aresample") && f.ends_with("[a0][a1][a2]amerge=inputs=3[out]"), "{f}");
    }
}
