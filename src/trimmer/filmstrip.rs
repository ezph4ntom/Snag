//! Small pictures along the editor's timeline, so a moment is found by
//! looking instead of scrubbing.
//!
//! A worker thread decodes a few dozen of the clip's keyframes (one a second
//! in Snag's clips), at thumbnail size, once per opened clip. Keyframes
//! decode on their own, so this costs a fraction of playing the clip: one
//! ffmpeg run over a short clip; for a long one, a seek per picture, so an
//! hour of video isn't read for 40 pictures. Afterwards nothing runs.

use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use anyhow::{Context, Result};

use super::ClipProbe;
use crate::win::{BELOW_NORMAL_PRIORITY_CLASS, CREATE_NO_WINDOW};

/// Height the pictures are decoded at: the timeline's, with room for
/// display scaling.
const HEIGHT: u32 = 72;
/// How many (a 2400 px wide timeline shows about 30).
const COUNT: usize = 40;
/// Clips with more keyframes than this get a seek per picture.
const ONE_PASS_KEYFRAMES: usize = 120;

pub struct Thumb {
    /// The frame it shows.
    pub frame: usize,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[derive(Default)]
struct Shared {
    stop: AtomicBool,
    ready: Mutex<Vec<Thumb>>,
}

/// The pictures of one clip, arriving one by one. Dropping it stops.
pub struct Filmstrip {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

/// About `count` of the `keyframes`, spread evenly over `frames` frames.
fn pick(keyframes: &[usize], frames: usize, count: usize) -> Vec<usize> {
    let mut out: Vec<usize> = (0..count)
        .filter_map(|i| {
            let target = (2 * i + 1) * frames / (2 * count);
            keyframes.iter().copied().min_by_key(|k| k.abs_diff(target))
        })
        .collect();
    out.dedup();
    out
}

/// Thumbnail size for a clip: even numbers, the clip's shape.
fn size(w: u32, h: u32) -> (u32, u32) {
    let width = (HEIGHT as f64 * w.max(1) as f64 / h.max(1) as f64).round() as u32;
    (width.clamp(2, HEIGHT * 4) & !1, HEIGHT)
}

impl Filmstrip {
    /// `wake` is called whenever there are new pictures to `take`.
    pub fn start(probe: Arc<ClipProbe>, wake: impl Fn() + Send + 'static) -> Filmstrip {
        let shared = Arc::new(Shared::default());
        let s = shared.clone();
        let thread = std::thread::Builder::new()
            .name("filmstrip".into())
            .spawn(move || {
                if let Err(e) = decode(&probe, &s, &wake) {
                    if !s.stop.load(Ordering::Relaxed) {
                        log::warn!("timeline pictures: {e:#}");
                    }
                }
            })
            .ok();
        Filmstrip { shared, thread }
    }

    /// The pictures that arrived since the last call.
    pub fn take(&self) -> Vec<Thumb> {
        std::mem::take(&mut *self.shared.ready.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Still working.
    pub fn running(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }

    /// Stops and waits until ffmpeg has let go of the clip (a few ms), so
    /// the file can be replaced.
    pub fn stop_and_wait(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Filmstrip {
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

/// ffmpeg writing keyframes of `path` as small RGBA pictures: all of them,
/// or with `at` (seconds) the one at or just before that.
fn spawn(path: &Path, at: Option<f64>, (w, h): (u32, u32)) -> Result<Child> {
    let mut cmd = Command::new(crate::paths::ffmpeg_exe());
    cmd.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS)
        .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-threads", "1", "-skip_frame", "nokey"]);
    if let Some(t) = at {
        cmd.args(["-noaccurate_seek", "-ss", &format!("{t:.6}")]);
    }
    cmd.arg("-i").arg(path).args(["-map", "0:v:0"]);
    if at.is_some() {
        cmd.args(["-frames:v", "1"]);
    }
    cmd.args(["-vf", &format!("scale={w}:{h}:flags=area"), "-fps_mode", "passthrough", "-pix_fmt", "rgba", "-f", "rawvideo", "pipe:1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("could not start ffmpeg")
}

fn decode(probe: &ClipProbe, shared: &Shared, wake: &dyn Fn()) -> Result<()> {
    let wanted = pick(&probe.keyframes, probe.frame_count(), COUNT);
    let (w, h) = size(probe.width, probe.height);
    let push = |frame: usize, rgba: Vec<u8>| {
        shared.ready.lock().unwrap_or_else(|e| e.into_inner()).push(Thumb { frame, width: w, height: h, rgba });
        wake();
    };
    let stopped = || shared.stop.load(Ordering::Relaxed);
    let picture = || vec![0u8; (w * h * 4) as usize];

    if probe.keyframes.len() <= ONE_PASS_KEYFRAMES {
        let mut child = KillOnDrop(spawn(&probe.path, None, (w, h))?);
        let mut pixels = child.0.stdout.take().context("no ffmpeg stdout")?;
        for &k in &probe.keyframes {
            let mut rgba = picture();
            if stopped() || pixels.read_exact(&mut rgba).is_err() {
                break;
            }
            if wanted.contains(&k) {
                push(k, rgba);
            }
        }
        return Ok(());
    }
    // Every fourth picture first: the whole timeline has something to show
    // soon, then it gets finer.
    for offset in 0..4 {
        for &k in wanted.iter().skip(offset).step_by(4) {
            if stopped() {
                return Ok(());
            }
            // Just after the keyframe, so rounding can't land on the one before.
            let at = probe.seek_time(k, probe.frame_duration() / 2.0);
            let mut child = KillOnDrop(spawn(&probe.path, Some(at), (w, h))?);
            let mut rgba = picture();
            if child.0.stdout.take().context("no ffmpeg stdout")?.read_exact(&mut rgba).is_ok() {
                push(k, rgba);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_are_spread_over_the_clip() {
        // A short clip: every keyframe, each once.
        let keys: Vec<usize> = (0..10).map(|i| i * 60).collect();
        assert_eq!(pick(&keys, 600, 40), keys);
        // A long one: 40 of them, start to end, in order.
        let keys: Vec<usize> = (0..3600).map(|i| i * 60).collect();
        let p = pick(&keys, 216_000, 40);
        assert_eq!(p.len(), 40);
        assert!(p.windows(2).all(|w| w[1] > w[0]));
        assert!(p[0] <= 2700 && p[39] >= 216_000 - 2760, "{p:?}");
        // Nothing to pick from: nothing.
        assert!(pick(&[], 100, 40).is_empty());
        assert_eq!(pick(&[0], 1, 40), [0]);
    }

    #[test]
    fn pictures_have_the_clips_shape() {
        assert_eq!(size(1920, 1080), (128, 72));
        assert_eq!(size(1280, 1024), (90, 72));
        // A portrait clip, and a size nothing sensible comes of.
        assert_eq!(size(1080, 1920), (40, 72));
        assert_eq!(size(0, 0), (72, 72));
        assert_eq!(size(10_000, 100).0, 288);
    }
}
