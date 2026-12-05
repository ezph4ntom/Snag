//! The moving picture on a clip's thumbnail while the mouse rests on it: a
//! few short, silent bits from across the clip, decoded small by ffmpeg.
//!
//! One preview at a time. A reader thread runs one ffmpeg per bit (the
//! next one starting while a bit plays), each from the keyframe before its
//! time (no decoding just to get there), and hands frames to the window
//! through a short queue: ffmpeg waits while the queue is full, so it never
//! decodes far ahead of what is shown. Dropping the preview kills ffmpeg; a
//! clip ffmpeg can't read just keeps its still thumbnail.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;

/// Frames per second shown.
const FPS: f64 = 30.0;
/// How long each bit plays.
const BIT_SECONDS: f64 = 3.0;
/// Clips up to this long play whole, from the start (and clips of unknown
/// length play this much of their start).
const WHOLE_UP_TO: f64 = 12.0;
/// The widest preview picture (a wider thumbnail stretches it).
const MAX_W: u32 = 640;
/// Frames decoded ahead of the one on show.
const QUEUE: usize = 8;

/// Where each bit starts and how long it plays, in seconds: the whole clip
/// if it's short, else 3 to 6 bits spread evenly over it.
pub fn bits(seconds: Option<f64>) -> Vec<(f64, f64)> {
    match seconds {
        Some(d) if d > WHOLE_UP_TO => {
            let n = (d / 20.0).ceil().clamp(3.0, 6.0) as usize;
            (0..n).map(|i| ((d - BIT_SECONDS) * (i as f64 + 0.5) / n as f64, BIT_SECONDS)).collect()
        }
        Some(d) => vec![(0.0, d.max(0.5))],
        None => vec![(0.0, WHOLE_UP_TO)],
    }
}

/// The size to decode at for a thumbnail `shown` pixels big: even, at most
/// `MAX_W` wide (same shape).
pub fn decode_size(shown: egui::Vec2) -> (u32, u32) {
    let scale = (MAX_W as f32 / shown.x.max(1.0)).min(1.0);
    let even = |v: f32| ((v * scale).round() as u32).max(2) & !1;
    (even(shown.x), even(shown.y))
}

struct Frame {
    rgba: Vec<u8>,
    /// Seconds into the clip (about: bits start at a keyframe).
    at: f64,
}

pub struct HoverPreview {
    size: (u32, u32),
    seconds: Option<f64>,
    rx: Receiver<Frame>,
    stop: Arc<AtomicBool>,
    /// The ffmpegs running now (killed on drop).
    children: Children,
    texture: Option<egui::TextureHandle>,
    /// Where the frame on show is in the clip, 0..=1.
    position: f32,
    next_at: Instant,
    ended: bool,
}

type Children = Arc<Mutex<Vec<Child>>>;

impl HoverPreview {
    /// Starts decoding `path` (`seconds` long, if known) at `size`.
    pub fn start(path: &Path, seconds: Option<f64>, size: (u32, u32)) -> HoverPreview {
        let (tx, rx) = sync_channel(QUEUE);
        let stop = Arc::new(AtomicBool::new(false));
        let children = Children::default();
        let job = Job { path: path.to_path_buf(), size, stop: stop.clone(), children: children.clone() };
        let bits = bits(seconds);
        let started = std::thread::Builder::new().name("hover-preview".into()).spawn(move || job.run(&bits, &tx)).is_ok();
        HoverPreview {
            size,
            seconds,
            rx,
            stop,
            children,
            texture: None,
            position: 0.0,
            next_at: Instant::now(),
            ended: !started,
        }
    }

    /// The picture to draw now (None until the first frame is decoded), and
    /// where it is in the clip (0..=1). Takes the next frame when it's due
    /// and asks for a repaint for the one after.
    pub fn frame(&mut self, ctx: &egui::Context) -> Option<(&egui::TextureHandle, f32)> {
        let step = Duration::from_secs_f64(1.0 / FPS);
        let now = Instant::now();
        if !self.ended && now >= self.next_at {
            match self.rx.try_recv() {
                Ok(f) => {
                    let image = egui::ColorImage::from_rgba_unmultiplied([self.size.0 as usize, self.size.1 as usize], &f.rgba);
                    match &mut self.texture {
                        Some(t) => t.set(image, egui::TextureOptions::LINEAR),
                        None => self.texture = Some(ctx.load_texture("hover-preview", image, egui::TextureOptions::LINEAR)),
                    }
                    if let Some(d) = self.seconds.filter(|d| *d > 0.0) {
                        self.position = (f.at / d).clamp(0.0, 1.0) as f32;
                    }
                    // On time, or from now if the window fell behind.
                    self.next_at = if now > self.next_at + step { now + step } else { self.next_at + step };
                }
                Err(TryRecvError::Empty) => self.next_at = now + step / 2,
                Err(TryRecvError::Disconnected) => self.ended = true,
            }
        }
        if !self.ended {
            ctx.request_repaint_after(self.next_at.saturating_duration_since(now));
        }
        self.texture.as_ref().map(|t| (t, self.position))
    }
}

impl Drop for HoverPreview {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        kill_all(&self.children);
        // The reader thread ends by itself: its read fails (ffmpeg is
        // gone) or its send does (the queue's receiver is dropped next).
    }
}

fn kill_all(children: &Children) {
    for mut c in std::mem::take(&mut *children.lock().unwrap_or_else(|e| e.into_inner())) {
        let _ = c.kill();
        let _ = c.wait();
    }
}

/// What the reader thread needs.
struct Job {
    path: PathBuf,
    size: (u32, u32),
    stop: Arc<AtomicBool>,
    children: Children,
}

/// One bit's ffmpeg.
struct Running {
    id: u32,
    pipe: std::fs::File,
    start: f64,
}

impl Job {
    /// Plays the bits in a loop until stopped, or until ffmpeg fails twice
    /// in a row without a frame (no ffmpeg, a broken clip). The next bit's
    /// ffmpeg starts while one plays: a graphics card decoder takes ~0.2 s
    /// to get going.
    fn run(self, bits: &[(f64, f64)], tx: &SyncSender<Frame>) {
        let frame_bytes = (self.size.0 * self.size.1 * 4) as usize;
        let mut bits = bits.iter().copied().cycle();
        let mut next = None;
        let mut failures = 0;
        while failures < 2 && !self.stop.load(Ordering::SeqCst) {
            let Some(mut bit) = next.take().or_else(|| bits.next().and_then(|b| self.spawn(b, frame_bytes))) else { break };
            next = bits.next().and_then(|b| self.spawn(b, frame_bytes));
            let mut frames = 0;
            let mut open = true;
            loop {
                let mut rgba = vec![0u8; frame_bytes];
                if bit.pipe.read_exact(&mut rgba).is_err() {
                    break; // the bit is over, or ffmpeg was killed
                }
                if tx.send(Frame { rgba, at: bit.start + frames as f64 / FPS }).is_err() {
                    open = false; // the preview was dropped
                    break;
                }
                frames += 1;
            }
            if !open {
                break;
            }
            self.reap(bit.id);
            failures = if frames == 0 { failures + 1 } else { 0 };
        }
        kill_all(&self.children);
    }

    /// Starts ffmpeg on a bit (None if it can't start, or the preview is
    /// being dropped).
    fn spawn(&self, (start, length): (f64, f64), frame_bytes: usize) -> Option<Running> {
        let (w, h) = self.size;
        let (pipe, pipe_write) = crate::win::big_pipe((frame_bytes * 2) as u32).ok()?;
        let mut cmd = crate::win::hidden_command(crate::paths::ffmpeg_exe());
        cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-threads", "2"])
            // The graphics card's video decoder when there is one (a 1080p60
            // clip: ~13 % of a core instead of ~58 %); ffmpeg decodes in
            // software by itself when there isn't.
            .args(["-hwaccel", "auto"])
            .args(["-noaccurate_seek", "-ss", &format!("{start:.3}"), "-i"])
            .arg(&self.path)
            .args(["-t", &format!("{length:.3}"), "-an", "-sn", "-dn"])
            .args(["-vf", &format!("fps={FPS},scale={w}:{h}:flags=fast_bilinear")])
            .args(["-pix_fmt", "rgba", "-f", "rawvideo", "pipe:1"])
            .stdin(Stdio::null())
            .stdout(Stdio::from(pipe_write))
            .stderr(Stdio::null());
        let mut child = cmd.spawn().ok()?;
        drop(cmd); // our copy of the pipe's write end: ffmpeg exiting ends the pipe
        let mut children = self.children.lock().unwrap_or_else(|e| e.into_inner());
        if self.stop.load(Ordering::SeqCst) {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        let id = child.id();
        children.push(child);
        Some(Running { id, pipe, start })
    }

    /// Waits for a bit's ffmpeg, which has finished.
    fn reap(&self, id: u32) {
        let mut children = self.children.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = children.iter().position(|c| c.id() == id) {
            let _ = children.swap_remove(i).wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bits_spread_over_the_clip() {
        // Short clips play whole; unknown lengths play their start.
        assert_eq!(bits(Some(8.0)), vec![(0.0, 8.0)]);
        assert_eq!(bits(Some(0.1)), vec![(0.0, 0.5)]);
        assert_eq!(bits(None), vec![(0.0, WHOLE_UP_TO)]);
        // A 2-minute clip: 6 bits, none past the end.
        let b = bits(Some(120.0));
        assert_eq!(b.len(), 6);
        assert!(b.windows(2).all(|w| w[0].0 < w[1].0));
        assert!(b.iter().all(|&(s, l)| s >= 0.0 && s + l <= 120.0));
        assert!(b[0].0 > 5.0 && b[5].0 > 100.0, "{b:?}");
        // At least 3, at most 6.
        assert_eq!(bits(Some(13.0)).len(), 3);
        assert_eq!(bits(Some(3600.0)).len(), 6);
    }

    #[test]
    fn decodes_about_as_big_as_shown() {
        assert_eq!(decode_size(egui::vec2(300.0, 169.0)), (300, 168));
        assert_eq!(decode_size(egui::vec2(80.0, 45.0)), (80, 44));
        assert_eq!(decode_size(egui::vec2(1280.0, 720.0)), (640, 360));
    }

    /// Plays a generated clip and checks frames come and ffmpeg goes away
    /// on drop. `cargo test --lib -- --ignored hover_preview --nocapture`
    #[test]
    #[ignore = "runs ffmpeg"]
    fn hover_preview_plays_and_stops() {
        let dir = std::env::temp_dir().join(format!("snag-hover-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let clip = dir.join("clip.mp4");
        let made = crate::win::hidden_command(crate::paths::ffmpeg_exe())
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=60:duration=20"])
            .args(["-c:v", "libx264", "-preset", "ultrafast", "-g", "120", "-pix_fmt", "yuv420p"])
            .arg(&clip)
            .status()
            .unwrap();
        assert!(made.success());
        let ctx = egui::Context::default();
        let mut p = HoverPreview::start(&clip, Some(20.0), (320, 180));
        let t0 = Instant::now();
        let mut first = None;
        let mut positions: Vec<f32> = Vec::new();
        let (mut last_new, mut longest) = (Instant::now(), Duration::ZERO);
        while t0.elapsed() < Duration::from_secs(8) {
            if let Some((_, pos)) = p.frame(&ctx) {
                first.get_or_insert(t0.elapsed());
                if positions.last() != Some(&pos) {
                    if positions.len() > 1 {
                        longest = longest.max(last_new.elapsed());
                    }
                    last_new = Instant::now();
                }
                positions.push(pos);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let first = first.expect("no frame");
        println!("first frame after {first:?}, longest wait for a new frame {longest:?}");
        assert!(first < Duration::from_secs(2));
        assert!(longest < Duration::from_millis(150), "the next bit started late");
        // Several bits: the position jumps forward at least twice.
        positions.dedup();
        let jumps = positions.windows(2).filter(|w| w[1] > w[0] + 0.1).count();
        assert!(jumps >= 2, "{jumps} jumps");
        let children = p.children.clone();
        let t = Instant::now();
        drop(p);
        println!("dropped in {:?}", t.elapsed());
        assert!(t.elapsed() < Duration::from_millis(500));
        std::thread::sleep(Duration::from_millis(300));
        assert!(children.lock().unwrap().is_empty(), "no ffmpeg left running");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
