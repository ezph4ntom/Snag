//! Preview decoding for the trimmer: an ffmpeg process decodes from a given
//! frame onward into small RGBA images, which a reader thread hands to the
//! UI through a short queue. The queue being short (bounded) makes ffmpeg
//! pause when the UI isn't consuming, so a paused preview costs no CPU.
//!
//! The CPU decodes first: its first picture is there in about 70 ms, which
//! stepping and scrubbing need. While a clip plays, a second ffmpeg gets
//! ready on the graphics card (about 200 ms to its first picture, but less
//! than half the CPU time: 27 % of a core instead of 66 % for a 1080p60 HEVC
//! clip) and takes over a second later, frame for frame.

use std::io::Read;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError, sync_channel};
use std::thread::JoinHandle;

use anyhow::{Context, Result};

use super::ClipProbe;

pub struct Frame {
    pub index: usize,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// One ffmpeg process decoding from a frame onward.
struct Run {
    child: Child,
    rx: Option<Receiver<Frame>>,
    thread: Option<JoinHandle<()>>,
}

pub struct Decoder {
    run: Run,
    /// Frame index the decoder started at.
    pub start: usize,
    /// The frame `try_next` gives next.
    next: usize,
    size: (u32, u32),
    on_gpu: bool,
    /// The graphics card stopped before the clip's end.
    pub broke_off: bool,
    /// Frames in the clip.
    frames: usize,
    /// The graphics card's ffmpeg, getting ready to take over, and its first
    /// frame that isn't due yet.
    relay: Option<(Run, Option<Frame>)>,
    relay_tried: bool,
}

/// Decoding on the graphics card broke off in the middle of a clip: not
/// tried again until Snag's window is opened again.
static GPU_FAILED: AtomicBool = AtomicBool::new(false);

/// Preview size: the clip's own resolution (true to quality) up to 1080p,
/// keeping the aspect ratio, even dimensions.
pub fn preview_size(w: u32, h: u32) -> (u32, u32) {
    let (w, h) = (w.max(2) as f64, h.max(2) as f64);
    let scale = (1920.0 / w).min(1080.0 / h).min(1.0);
    (((w * scale) as u32).max(2) & !1, ((h * scale) as u32).max(2) & !1)
}

/// The size to decode the preview at: just enough for the `shown` size (in
/// physical pixels), in steps of the clip's preview size (so resizing the
/// window doesn't restart the decoder for every pixel), never more than
/// `full`. A 1080p clip shown 580 px wide decodes at 640x360: a ninth of
/// the pixels to convert, copy and upload for every frame.
pub fn decode_size(full: (u32, u32), shown: (f32, f32)) -> (u32, u32) {
    let need = (shown.0 / full.0.max(2) as f32).max(shown.1 / full.1.max(2) as f32);
    let scale = [0.25, 1.0 / 3.0, 0.5, 2.0 / 3.0, 0.75, 1.0].into_iter().find(|&s| s >= need - 0.01).unwrap_or(1.0);
    let even = |v: u32| ((v as f32 * scale).round() as u32).max(2) & !1;
    (even(full.0), even(full.1))
}

impl Run {
    fn start(probe: &ClipProbe, start: usize, size: (u32, u32), gpu: bool) -> Result<Run> {
        let (w, h) = size;
        // Half a frame early, so accurate seeking can't round past `start`.
        let t = probe.seek_time(start, -probe.frame_duration() / 2.0);
        let frame_bytes = (w * h * 4) as usize;
        let (pipe_read, pipe_write) = crate::win::big_pipe((frame_bytes * 2) as u32)?;
        let mut cmd = crate::win::hidden_command(crate::paths::ffmpeg_exe());
        cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin"]);
        if gpu {
            // Any card's decoder; ffmpeg uses the CPU when there is none.
            cmd.args(["-hwaccel", "auto"]);
        }
        cmd
            // H.264 frame threading keeps a set of frames per thread; 4 threads
            // decode 1080p far faster than real time and keep memory small.
            .args(["-threads", "4"])
            .args(["-ss", &format!("{t:.6}")])
            .arg("-i")
            .arg(&probe.path)
            .args(["-an", "-sn", "-vf", &format!("scale={w}:{h}:flags=bilinear")])
            .args(["-fps_mode", "passthrough", "-pix_fmt", "rgba", "-f", "rawvideo", "pipe:1"])
            .stdin(Stdio::null())
            .stdout(Stdio::from(pipe_write))
            .stderr(Stdio::null());
        let child = cmd.spawn().context("could not start ffmpeg for preview")?;
        drop(cmd); // release our copy of the pipe's write end

        let (tx, rx) = sync_channel::<Frame>(4);
        let thread = std::thread::spawn(move || {
            let mut reader = pipe_read;
            let mut index = start;
            loop {
                let mut rgba = vec![0u8; frame_bytes];
                if reader.read_exact(&mut rgba).is_err() {
                    break; // end of clip or decoder killed
                }
                if tx.send(Frame { index, width: w, height: h, rgba }).is_err() {
                    break; // UI dropped the decoder
                }
                index += 1;
            }
        });
        Ok(Run { child, rx: Some(rx), thread: Some(thread) })
    }

    fn try_next(&self) -> Result<Frame, TryRecvError> {
        self.rx.as_ref().map_or(Err(TryRecvError::Disconnected), |rx| rx.try_recv())
    }
}

impl Decoder {
    pub fn start(probe: &ClipProbe, start: usize, size: (u32, u32)) -> Result<Decoder> {
        let run = Run::start(probe, start, size, false)?;
        let frames = probe.frame_count();
        Ok(Decoder { run, start, next: start, size, on_gpu: false, broke_off: false, frames, relay: None, relay_tried: false })
    }

    /// The clip plays (until frame `end`): lets the graphics card take over
    /// when that's worth it. Call it as often as you like.
    pub fn playing(&mut self, probe: &ClipProbe, end: usize) {
        if self.relay_tried || self.next == self.start || GPU_FAILED.load(Ordering::Relaxed) {
            return; // (nothing decoded yet: that comes first)
        }
        self.relay_tried = true;
        // Time for a slow start; and something must be left to play then.
        let lead = probe.fps.round().max(1.0) as usize;
        let from = self.next + lead;
        if from + 2 * lead > end.min(probe.frame_count()) {
            return;
        }
        match Run::start(probe, from, self.size, true) {
            Ok(r) => self.relay = Some((r, None)),
            Err(e) => log::warn!("preview: no decoding on the graphics card: {e:#}"),
        }
    }

    /// The graphics card decodes (or ffmpeg on the CPU in its place, when
    /// the card can't).
    pub fn on_gpu(&self) -> bool {
        self.on_gpu
    }

    /// Next decoded frame, if one is ready.
    pub fn try_next(&mut self) -> Option<Frame> {
        if let Some(f) = self.take_over() {
            self.next = f.index + 1;
            return Some(f);
        }
        match self.run.try_next() {
            Ok(f) => {
                self.next = f.index + 1;
                Some(f)
            }
            Err(TryRecvError::Disconnected) => {
                if self.on_gpu && self.next < self.frames && !self.broke_off {
                    log::warn!("preview: the graphics card stopped decoding at frame {} of {}; back to the CPU", self.next, self.frames);
                    self.broke_off = true;
                    GPU_FAILED.store(true, Ordering::Relaxed);
                }
                None
            }
            Err(TryRecvError::Empty) => None,
        }
    }

    /// The next frame from the graphics card's ffmpeg, once it has exactly
    /// that one: from here on it does the decoding.
    fn take_over(&mut self) -> Option<Frame> {
        let (run, waiting) = self.relay.as_mut()?;
        loop {
            let f = match waiting.take().map_or_else(|| run.try_next(), Ok) {
                Ok(f) => f,
                Err(TryRecvError::Empty) => return None,
                Err(TryRecvError::Disconnected) => {
                    self.relay = None; // it didn't work out: go on as before
                    return None;
                }
            };
            match f.index.cmp(&self.next) {
                std::cmp::Ordering::Less => {} // late: catch up
                std::cmp::Ordering::Greater => {
                    *waiting = Some(f);
                    return None;
                }
                std::cmp::Ordering::Equal => {
                    let (run, _) = self.relay.take()?;
                    self.run = run; // (stops the other one)
                    self.on_gpu = true;
                    return Some(f);
                }
            }
        }
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        let _ = self.child.kill();
        drop(self.rx.take()); // unblocks the reader if it waits on a full queue
        let _ = self.child.wait();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previews_decode_at_about_the_size_they_are_shown() {
        let full = preview_size(1920, 1080);
        assert_eq!(full, (1920, 1080));
        // A 1120x740 window shows a 1080p clip ~580 px wide: the smallest
        // step that's still bigger, a third (640x360).
        assert_eq!(decode_size(full, (580.0, 326.0)), (640, 360));
        assert_eq!(decode_size(full, (900.0, 506.0)), (960, 540));
        // Bigger on screen than the clip: never more than the clip.
        assert_eq!(decode_size(full, (2560.0, 1440.0)), (1920, 1080));
        assert_eq!(decode_size(full, (1300.0, 731.0)), (1440, 810));
        // Tiny: a quarter, even sizes.
        assert_eq!(decode_size(full, (100.0, 56.0)), (480, 270));
        assert_eq!(decode_size((1280, 1024), (300.0, 240.0)), (320, 256));
        // Clips over 1080p preview at 1080p at most.
        assert_eq!(preview_size(3840, 2160), (1920, 1080));
    }
}
