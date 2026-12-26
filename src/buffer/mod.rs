//! The replay buffer: a constant-frame-rate pacer feeding the encoder, which
//! writes a rolling window of 1-second segments to disk.
//!
//! ```text
//!   WGC (screen changes, any rate)
//!     |  newest frame only
//!     v
//!   pacer thread (exactly `fps` ticks/s, locked to the wall clock)
//!     |  one NV12 frame per tick, never more, never fewer
//!     v  bounded queue (QUEUE frames, normally empty)
//!   writer thread -> ffmpeg stdin -> HLS muxer -> seg_000123.m4s files
//! ```
//!
//! **Why a pacer?** Capture delivers frames irregularly (only when the screen
//! changes). Encoders and players want constant frame rate. The pacer ticks at
//! `fps`, and each tick emits the newest frame, or repeats the previous one if
//! nothing changed. Tick `n` is scheduled at `start + n/fps`, so if the thread
//! is ever late it knows exactly how many ticks it missed. Those ticks are
//! filled with the last frame (to keep timestamps correct) and **logged as
//! dropped**, never hidden.
//!
//! **Audio** (optional) runs on its own thread: captured packets are placed
//! on the same clock as the video ticks by their timestamps, and silent
//! stretches (when nothing plays, Windows delivers no packets at all) are
//! filled in, so the audio track is continuous and stays in sync.

pub mod clip;
pub mod playlist;
pub mod recording;
pub mod source;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::audio::{AudioPacket, AudioSourceFactory, frames_from_100ns, qpc_now_100ns};
use crate::capture::screenshot::BgraImage;
use crate::encode::{AudioSink, EncoderConfig, EncoderKind, Nv12Frame};
use source::{FrameSource, Produced};

/// Settings for one recording session.
#[derive(Clone, Debug)]
pub struct RecorderConfig {
    pub encoder: EncoderKind,
    /// Record HEVC instead of H.264.
    pub hevc: bool,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// What the encoder gets (see `encode::video_kbps` for HEVC).
    pub bitrate_kbps: u32,
    pub buffer_seconds: u32,
    pub segment_seconds: u32,
    /// Folder for this session's segments; created, and deleted on stop.
    pub session_dir: PathBuf,
    /// See `EncoderConfig::gpu_upload`.
    pub gpu_upload: bool,
    /// AAC bitrate (per track) when recording audio.
    pub audio_bitrate_kbps: u32,
    /// Record the PC's sound and the microphone as tracks of their own too
    /// (see `audio::TRACK_NAMES`).
    pub separate_audio: bool,
}

/// Counters the UI and logs show. All monotonic since session start.
#[derive(Default)]
pub struct Stats {
    /// Frames handed to the encoder.
    pub frames_encoded: AtomicU64,
    /// Ticks filled with a repeat although the screen changed: the pacer ran
    /// late, or the GPU hadn't finished the new picture.
    pub frames_dropped: AtomicU64,
    /// Ticks where the screen hadn't changed (legit repeats, not drops).
    pub frames_unchanged: AtomicU64,
    /// Drops per second of video, for what a clip saved now would contain.
    pub recent: Mutex<RecentDrops>,
}

impl Stats {
    /// `n` ticks in a row, from `second` of the video on, repeat a picture.
    fn dropped(&self, second: u64, n: u64) {
        self.frames_dropped.fetch_add(n, Ordering::Relaxed);
        let mut recent = self.recent.lock().unwrap_or_else(|e| e.into_inner());
        recent.add(second, n.min(u32::MAX as u64) as u32);
    }
}

/// Drops per second of video (seconds since the session started), so the
/// UI can count only the ones still inside the replay window and tell
/// harmless single repeats from a visible hitch.
#[derive(Default)]
pub struct RecentDrops {
    /// (second, frames dropped in it, longest run of missed ticks in it);
    /// only seconds that had drops, oldest first.
    seconds: std::collections::VecDeque<(u64, u32, u32)>,
}

impl RecentDrops {
    /// More than any replay window (max 900 s) needs: a session that drops
    /// every second keeps only the newest.
    const KEEP: usize = 1024;

    /// `missed` ticks in a row were filled with a repeat at `second`.
    pub fn add(&mut self, second: u64, missed: u32) {
        match self.seconds.back_mut() {
            Some((s, n, run)) if *s == second => {
                *n += missed;
                *run = (*run).max(missed);
            }
            _ => self.seconds.push_back((second, missed, missed)),
        }
        while self.seconds.len() > Self::KEEP {
            self.seconds.pop_front();
        }
    }

    /// Frames dropped in the last `window` seconds before `now`, and whether
    /// any of those seconds had a hitch (see `is_hitch`).
    pub fn in_window(&self, now: u64, window: u64, fps: u32) -> (u64, bool) {
        let from = now.saturating_sub(window);
        self.seconds.iter().filter(|(s, ..)| *s >= from).fold((0, false), |(total, hitch), &(_, n, run)| {
            (total + n as u64, hitch || is_hitch(n, run, fps))
        })
    }
}

/// Whether drops in one second are enough to see in the video: one picture
/// held for 100 ms or more (a run of fps/10 missed ticks), or a fifth of the
/// second's frames repeated (judder). Single repeats here and there aren't.
pub fn is_hitch(dropped: u32, longest_run: u32, fps: u32) -> bool {
    let fps = fps.max(1);
    longest_run * 10 >= fps || dropped * 5 >= fps
}

/// Shared, read-only-ish view of a running session. The clip saver and the
/// UI status use this; only the pacer/writer threads write to it.
pub struct Session {
    pub dir: PathBuf,
    pub fps: u32,
    pub segment_seconds: u32,
    pub width: u32,
    pub height: u32,
    pub encoder: EncoderKind,
    pub hevc: bool,
    pub stats: Stats,
    /// HMONITOR currently captured (0 for synthetic sources).
    pub monitor: AtomicIsize,
    /// Capturing one app that isn't on screen right now (closed or
    /// minimized): the clip shows black.
    pub waiting: AtomicBool,
    /// Whether this session records an audio track.
    pub audio: bool,
    /// How many sound tracks the encoder writes (see `audio::track_count`).
    pub audio_tracks: usize,
    /// Which app used which app track when (separate tracks), for naming
    /// the tracks of saved clips and leaving out the unused ones.
    pub app_tracks: crate::audio::mixer::AppTrackLog,
    start: OnceLock<Instant>,
    /// The same instant as `start`, on the performance-counter clock in
    /// 100 ns units (what audio packet timestamps use).
    start_qpc: OnceLock<u64>,
    /// How far the stream runs behind the screen, in seconds (see
    /// `FrameSource::latency_ticks`).
    latency: OnceLock<f64>,
    running: AtomicBool,
    error: Mutex<Option<String>>,
}

impl Session {
    /// Wall-clock instant of frame 0, once recording has actually begun.
    pub fn start_instant(&self) -> Option<Instant> {
        self.start.get().copied()
    }

    /// Where in the stream (seconds) what was on screen at `at` is. The pacer
    /// locks frames to the wall clock (frame n is written at n / fps), so
    /// that's the time since the start plus the capture's fixed delay.
    pub fn stream_time(&self, at: Instant) -> Option<f64> {
        let start = self.start_instant()?;
        Some(at.saturating_duration_since(start).as_secs_f64() + self.latency.get().copied().unwrap_or(0.0))
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    /// Why the session stopped on its own, if it did.
    pub fn error(&self) -> Option<String> {
        self.error.lock().ok().and_then(|e| e.clone())
    }

    /// Seconds of footage currently available to clip.
    pub fn buffered_seconds(&self, buffer_seconds: u32) -> f64 {
        self.start_instant()
            .map(|s| s.elapsed().as_secs_f64().min(buffer_seconds as f64))
            .unwrap_or(0.0)
    }

    /// Frames dropped within the last `buffer_seconds` (what a clip saved
    /// now would contain) and whether that includes a visible hitch.
    pub fn recent_drops(&self, buffer_seconds: u32) -> (u64, bool) {
        let Some(start) = self.start_instant() else { return (0, false) };
        let recent = self.stats.recent.lock().unwrap_or_else(|e| e.into_inner());
        recent.in_window(start.elapsed().as_secs(), buffer_seconds as u64, self.fps)
    }

    fn fail(&self, msg: String) {
        log::error!("recorder failed: {msg}");
        if let Ok(mut e) = self.error.lock() {
            e.get_or_insert(msg);
        }
        self.running.store(false, Ordering::Relaxed);
    }
}

enum Command {
    SwitchMonitor(isize),
    SetSource(source::Source),
    Screenshot(Sender<Result<BgraImage>>),
    Stop,
}

/// Creates the frame source on the pacer thread (WGC objects are happiest
/// being created on the thread that uses them).
pub type SourceFactory = Box<dyn FnOnce() -> Result<Box<dyn FrameSource>> + Send>;

/// Handle to a running replay buffer. Dropping it stops recording.
pub struct Recorder {
    pub session: Arc<Session>,
    cmd_tx: Sender<Command>,
    thread: Option<JoinHandle<()>>,
}

impl Recorder {
    /// Starts recording in the background. Returns immediately; startup
    /// errors (no capture, encoder failed) show up in `session.error()`.
    /// With `audio`, the clips also get an audio track from that source.
    pub fn start(cfg: RecorderConfig, source: SourceFactory, audio: Option<AudioSourceFactory>) -> Result<Recorder> {
        if !cfg.width.is_multiple_of(2) || !cfg.height.is_multiple_of(2) || cfg.fps == 0 {
            bail!("invalid recorder size/fps {}x{}@{}", cfg.width, cfg.height, cfg.fps);
        }
        let _ = std::fs::remove_dir_all(&cfg.session_dir);
        std::fs::create_dir_all(&cfg.session_dir)
            .with_context(|| format!("creating {}", cfg.session_dir.display()))?;
        let session = Arc::new(Session {
            dir: cfg.session_dir.clone(),
            fps: cfg.fps,
            segment_seconds: cfg.segment_seconds,
            width: cfg.width,
            height: cfg.height,
            encoder: cfg.encoder,
            hevc: cfg.hevc,
            stats: Stats::default(),
            monitor: AtomicIsize::new(0),
            waiting: AtomicBool::new(false),
            audio: audio.is_some(),
            audio_tracks: if audio.is_some() { crate::audio::track_count(cfg.separate_audio) } else { 0 },
            app_tracks: Default::default(),
            start: OnceLock::new(),
            start_qpc: OnceLock::new(),
            latency: OnceLock::new(),
            running: AtomicBool::new(true),
            error: Mutex::new(None),
        });
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let s = session.clone();
        let thread = std::thread::Builder::new().name("pacer".into()).spawn(move || {
            if let Err(e) = pacer_main(&cfg, &s, source, audio, cmd_rx) {
                s.fail(format!("{e:#}"));
            }
            s.running.store(false, Ordering::Relaxed);
        })?;
        Ok(Recorder {
            session,
            cmd_tx,
            thread: Some(thread),
        })
    }

    pub fn switch_monitor(&self, monitor: isize) {
        let _ = self.cmd_tx.send(Command::SwitchMonitor(monitor));
    }

    /// Captures a monitor or one app from now on (no restart).
    pub fn set_source(&self, source: source::Source) {
        let _ = self.cmd_tx.send(Command::SetSource(source));
    }

    /// Native-resolution copy of the latest captured frame.
    pub fn screenshot(&self) -> Result<BgraImage> {
        self.screenshot_handle().take()
    }

    /// A handle other threads can use to request screenshots.
    pub fn screenshot_handle(&self) -> ScreenshotHandle {
        ScreenshotHandle(self.cmd_tx.clone())
    }

    /// Stops recording, finalizes the encoder and deletes the buffer files.
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        let _ = self.cmd_tx.send(Command::Stop);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let _ = std::fs::remove_dir_all(&self.session.dir);
    }
}

/// Cloneable, `Send` way to ask a running recorder for a screenshot.
#[derive(Clone)]
pub struct ScreenshotHandle(Sender<Command>);

impl ScreenshotHandle {
    pub fn take(&self) -> Result<BgraImage> {
        let (tx, rx) = mpsc::channel();
        self.0
            .send(Command::Screenshot(tx))
            .ok()
            .context("recorder is not running")?;
        rx.recv_timeout(Duration::from_secs(3)).context("screenshot timed out")?
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Reusable NV12 buffers. A buffer is free again once only the pool holds it
/// (`Arc::strong_count == 1`), i.e. the writer is done with it.
struct FramePool {
    free: Vec<Arc<Nv12Frame>>,
    w: u32,
    h: u32,
    allocated: usize,
}

impl FramePool {
    fn take(&mut self) -> Arc<Nv12Frame> {
        if let Some(i) = self.free.iter().position(|a| Arc::strong_count(a) == 1) {
            return self.free.swap_remove(i);
        }
        self.allocated += 1;
        if self.allocated == QUEUE {
            log::warn!("frame pool grew to {QUEUE} buffers: the encoder was held up");
        }
        Arc::new(Nv12Frame::new(self.w, self.h))
    }
}

/// For the threads that must run on time (pacer, writer, sound). They do
/// very little work, so going first costs the game nothing, while a game that
/// keeps every core busy at raised priority would leave them waiting
/// (measured: tests/gpu_load.rs). Not Windows' multimedia scheduler (MMCSS):
/// that service is switched off on some gaming setups.
fn run_on_time() {
    use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL};
    // SAFETY: pseudo-handle of the current thread.
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
    }
}

/// Frames that can wait for the encoder. A frame waiting is ~3 MB at 1080p,
/// used only while the encoder is held up (pauses of ~100 ms happen when the
/// PC is busy, longer ones are rare).
const QUEUE: usize = 12;

/// How often drops and what caused them are written to the log.
const REPORT_EVERY: Duration = Duration::from_secs(60);

/// What went wrong since the last report, one line a minute instead of one
/// per event. The three waits tell a busy CPU (woke up late), a busy
/// graphics card (pictures not finished) and a slow encoder apart.
struct Report {
    since: Instant,
    /// Ticks that passed while the pacer wasn't running.
    missed: u64,
    /// Ticks whose picture the GPU hadn't finished.
    late: u64,
    /// Ticks with a new picture, and seconds that had some movement but
    /// fewer than 5 in 6 new pictures.
    new: u64,
    slow_seconds: u32,
    /// New pictures in the current second.
    second: u32,
    /// Longest waits.
    woke_late: Duration,
    picture: Duration,
    queue: Duration,
}

impl Report {
    fn new() -> Report {
        Report { since: Instant::now(), missed: 0, late: 0, new: 0, slow_seconds: 0, second: 0, woke_late: Duration::ZERO, picture: Duration::ZERO, queue: Duration::ZERO }
    }

    /// Logs the drops so far, if any, and starts over.
    fn write(&mut self, stats: &Stats) {
        if self.slow_seconds > 0 {
            log::info!(
                "{} new pictures in the last {} s; in {} of those seconds the screen moved but gave less than 5 in 6 of the pictures",
                self.new,
                self.since.elapsed().as_secs(),
                self.slow_seconds
            );
        }
        let dropped = self.missed + self.late;
        if dropped > 0 {
            log::warn!(
                "DROPPED {dropped} frame(s) in the last {} s ({} ticks missed, {} pictures not finished by the graphics card; \
                 filled with repeats to keep timing). Longest waits: CPU {} ms, picture {} ms, encoder {} ms. Total dropped: {}",
                self.since.elapsed().as_secs(),
                self.missed,
                self.late,
                self.woke_late.as_millis(),
                self.picture.as_millis(),
                self.queue.as_millis(),
                stats.frames_dropped.load(Ordering::Relaxed)
            );
        }
        *self = Report::new();
    }
}

/// Keeps COM's multithreaded apartment alive for the rest of the process.
///
/// The `windows` crate caches WinRT factories (like the screen-capture
/// API's) process-wide. When the last thread in the apartment exits (e.g.
/// when the replay buffer restarts after a settings change), Windows can
/// unload those libraries, and the next recording would call into freed
/// memory and crash. One extra usage reference prevents that.
pub fn keep_mta_alive() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // SAFETY: plain COM call; the cookie is intentionally never released.
        match unsafe { windows::Win32::System::Com::CoIncrementMTAUsage() } {
            Ok(_cookie) => {}
            Err(e) => log::warn!("CoIncrementMTAUsage failed: {e}"),
        }
    });
}

fn pacer_main(
    cfg: &RecorderConfig,
    session: &Arc<Session>,
    make_source: SourceFactory,
    make_audio: Option<AudioSourceFactory>,
    cmd_rx: Receiver<Command>,
) -> Result<()> {
    keep_mta_alive();
    // WinRT (capture API) wants the thread in the multithreaded apartment.
    // SAFETY: plain initialization call; "already initialized" is fine.
    unsafe {
        let _ = windows::Win32::System::WinRT::RoInitialize(windows::Win32::System::WinRT::RO_INIT_MULTITHREADED);
    }
    run_on_time();

    let mut source = make_source()?;
    let (w, h) = source.size();
    if (w, h) != (cfg.width, cfg.height) {
        bail!("source size {w}x{h} doesn't match encoder size {}x{}", cfg.width, cfg.height);
    }
    session.monitor.store(source.current_monitor(), Ordering::Relaxed);
    let dt = Duration::from_secs_f64(1.0 / cfg.fps as f64);
    let mut pool = FramePool { free: Vec::new(), w, h, allocated: 0 };

    // Warm-up: don't start the encoder until there's a real frame, so a clip
    // can never begin with a black or uninitialized frame.
    let warm_start = Instant::now();
    let mut warm_tick = 0;
    let mut last: Arc<Nv12Frame> = loop {
        let mut buf = pool.take();
        let frame = Arc::get_mut(&mut buf).expect("pool buffer is unique");
        warm_tick += 1;
        if source.produce(warm_tick, frame)? == Produced::New {
            pool.free.push(buf.clone());
            break buf;
        }
        pool.free.push(buf);
        if warm_start.elapsed() > Duration::from_secs(5) {
            bail!("no frames from capture within 5 s (is the screen locked or showing protected content?)");
        }
        std::thread::sleep(Duration::from_millis(5));
    };

    let enc_cfg = EncoderConfig {
        kind: cfg.encoder,
        hevc: cfg.hevc,
        width: w,
        height: h,
        fps: cfg.fps,
        bitrate_kbps: cfg.bitrate_kbps,
        segment_seconds: cfg.segment_seconds,
        segment_dir: cfg.session_dir.clone(),
        // Clip length plus slack for saves in flight.
        keep_segments: cfg.buffer_seconds.div_ceil(cfg.segment_seconds) + 4,
        gpu_upload: cfg.gpu_upload,
        audio: make_audio.is_some(),
        audio_bitrate_kbps: cfg.audio_bitrate_kbps,
        separate_audio: cfg.separate_audio,
    };
    let mut encoder = crate::encode::create_encoder(&enc_cfg)?;

    // Audio thread. It must be running before `prime`, because the encoder
    // reads a little audio while it starts up.
    let audio_stop = Arc::new(AtomicBool::new(false));
    let _stop_audio_on_exit = StopOnDrop(audio_stop.clone());
    let audio_thread = match (encoder.take_audio_sink(), make_audio) {
        (Some(sink), Some(make)) => {
            // Captured frames reach the encoder `latency_ticks` late; delay the
            // audio by the same amount so sound lines up with the picture.
            let delay = source.latency_ticks() as i64 * crate::audio::SAMPLE_RATE as i64 / cfg.fps as i64;
            let (s, stop, separate) = (session.clone(), audio_stop.clone(), cfg.separate_audio);
            // An app track changes hands only once its app has been silent
            // longer than any clip (see `TrackMixer`).
            let reuse_after = cfg.buffer_seconds as f64 + 2.0 * cfg.segment_seconds as f64 + 5.0;
            Some(
                std::thread::Builder::new()
                    .name("audio".into())
                    .spawn(move || audio_main(sink, make, &s, &stop, delay, separate, reuse_after))?,
            )
        }
        _ => None,
    };

    // Wait for the encoder to be ready *before* the clock starts; otherwise
    // its startup (ffmpeg loading) would make the first ticks late.
    encoder.prime(&last)?;

    // Writer thread: the only place that can block on the encoder, so a slow
    // encoder shows up as queue backpressure rather than pacer jitter.
    // Each message: a frame and how many ticks show it.
    let (frame_tx, frame_rx): (SyncSender<(Arc<Nv12Frame>, u64)>, _) = mpsc::sync_channel(QUEUE);
    let ws = session.clone();
    let writer = std::thread::Builder::new().name("encoder-writer".into()).spawn(move || {
        run_on_time();
        let mut encoder = encoder;
        // Writes that block mean the encoder isn't keeping up; worth knowing
        // when diagnosing drops. One line a minute at most.
        let (mut blocked, mut longest, mut since) = (0u32, Duration::ZERO, Instant::now());
        let report = |blocked: u32, longest: Duration| {
            if blocked > 0 {
                log::warn!("encoder blocked {blocked} time(s) for more than 20 ms, up to {} ms", longest.as_millis());
            }
        };
        for (frame, times) in frame_rx {
            for _ in 0..times {
                let t = Instant::now();
                if let Err(e) = encoder.encode(&frame) {
                    ws.fail(format!("{e:#}"));
                    return;
                }
                let took = t.elapsed();
                if took > Duration::from_millis(20) {
                    blocked += 1;
                    longest = longest.max(took);
                }
                ws.stats.frames_encoded.fetch_add(1, Ordering::Relaxed);
            }
            if since.elapsed() >= REPORT_EVERY {
                report(blocked, longest);
                (blocked, longest, since) = (0, Duration::ZERO, Instant::now());
            }
        }
        report(blocked, longest);
        if let Err(e) = encoder.finish() {
            log::warn!("encoder finish: {e:#}");
        }
    })?;

    let _ = session.latency.set(source.latency_ticks() as f64 / cfg.fps as f64);
    let start = Instant::now();
    let _ = session.start_qpc.set(qpc_now_100ns());
    let _ = session.start.set(start);
    log::info!("recording at {w}x{h} @ {} fps ({} after first frame wait)", cfg.fps, fmt_ms(warm_start.elapsed()));

    let mut tick: u64 = 0;
    // Counts new frames; the preview only gets a frame it doesn't have yet
    // (a static screen or "waiting" black costs no preview work, and the
    // window isn't woken for the same picture).
    let mut frame_no: u64 = 0;
    let mut previewed: Option<u64> = None;
    let mut report = Report::new();
    let result: Result<()> = 'run: loop {
        // Commands are handled between ticks (they're rare and quick).
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                Command::Stop => break 'run Ok(()),
                Command::SwitchMonitor(m) => match source.switch_monitor(m) {
                    Ok(()) => session.monitor.store(source.current_monitor(), Ordering::Relaxed),
                    Err(e) => log::warn!("monitor switch failed: {e:#}"),
                },
                Command::SetSource(s) => match source.set_source(s) {
                    Ok(()) => session.monitor.store(source.current_monitor(), Ordering::Relaxed),
                    Err(e) => log::warn!("changing what is captured failed: {e:#}"),
                },
                Command::Screenshot(reply) => {
                    let _ = reply.send(source.screenshot());
                }
            }
        }

        // Sleep until this tick's deadline. (Rust's sleep on Windows uses a
        // high-resolution waitable timer, accurate to well under 1 ms.)
        let deadline = start + dt.mul_f64(tick as f64);
        let now = Instant::now();
        if deadline > now {
            std::thread::sleep(deadline - now);
            report.woke_late = report.woke_late.max(deadline.elapsed());
        }

        // Late by one or more whole frames? Fill those ticks with the last
        // frame so timestamps stay true, and record them as dropped.
        let due = (start.elapsed().as_secs_f64() * cfg.fps as f64).floor() as u64;
        if due > tick {
            let missed = due - tick;
            if frame_tx.send((last.clone(), missed)).is_err() {
                break 'run Ok(()); // writer died; its error is already recorded
            }
            session.stats.dropped(tick / cfg.fps as u64, missed);
            report.missed += missed;
            tick = due;
        }

        let mut buf = pool.take();
        let asked = Instant::now();
        let produced = match source.produce(tick, Arc::get_mut(&mut buf).expect("pool buffer is unique")) {
            Ok(p) => p,
            Err(e) => break 'run Err(e),
        };
        report.picture = report.picture.max(asked.elapsed());
        session.waiting.store(source.waiting(), Ordering::Relaxed);
        if tick.is_multiple_of(cfg.fps as u64) {
            // The captured app's window may have moved to another monitor.
            session.monitor.store(source.current_monitor(), Ordering::Relaxed);
        }
        match produced {
            Produced::New => {
                pool.free.push(buf.clone());
                last = buf;
                frame_no += 1;
                report.new += 1;
                report.second += 1;
            }
            Produced::Unchanged => {
                pool.free.push(buf);
                session.stats.frames_unchanged.fetch_add(1, Ordering::Relaxed);
            }
            Produced::Late => {
                pool.free.push(buf);
                session.stats.dropped(tick / cfg.fps as u64, 1);
                report.late += 1;
            }
        }
        // Live preview for the window (30 or 60 a second, see
        // `preview::RATE`; only while it's shown, and only frames it doesn't
        // have yet).
        if !crate::capture::preview::WANTED.load(Ordering::Relaxed) {
            previewed = None; // shown again later: send the current frame
        } else if tick.is_multiple_of(crate::capture::preview::every(cfg.fps)) && previewed != Some(frame_no) && crate::capture::preview::offer(&last) {
            previewed = Some(frame_no);
        }
        let sending = Instant::now();
        if frame_tx.send((last.clone(), 1)).is_err() {
            break 'run Ok(());
        }
        report.queue = report.queue.max(sending.elapsed());
        tick += 1;
        if tick.is_multiple_of(cfg.fps as u64) {
            // A still screen gives a few pictures a second (a clock, a blinking
            // cursor); a moving one that gives 20 to 50 looks slow.
            if report.second >= cfg.fps / 3 && report.second < cfg.fps * 5 / 6 {
                report.slow_seconds += 1;
            }
            report.second = 0;
        }

        if report.since.elapsed() >= REPORT_EVERY {
            report.write(&session.stats);
        }
    };
    report.write(&session.stats);

    // Close the audio pipe and the frame queue; ffmpeg finalizes once both
    // inputs have ended.
    audio_stop.store(true, Ordering::Relaxed);
    drop(frame_tx);
    let _ = writer.join();
    if let Some(t) = audio_thread {
        let _ = t.join();
    }
    let st = &session.stats;
    log::info!(
        "recording stopped: {} frames encoded, {} dropped, {} unchanged-screen repeats",
        st.frames_encoded.load(Ordering::Relaxed),
        st.frames_dropped.load(Ordering::Relaxed),
        st.frames_unchanged.load(Ordering::Relaxed)
    );
    result
}

/// Sets the flag when dropped, so the audio thread also stops when the pacer
/// exits early with an error.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Places audio on the video timeline and feeds it to the encoder.
///
/// Timeline frame `n` (audio frame = one stereo sample pair) is at
/// `start + n / 48000 s`, exactly like video frame `k` is at `start + k/fps`.
/// Each captured packet is mixed in at the position its timestamp says (all
/// sources add up; see `audio::mixer::TrackMixer`), and the mix is handed to
/// the encoder up to 50 ms behind real time, so packets that arrive a little
/// late still fit. Gaps (nothing playing) are silence.
fn audio_main(
    mut sink: Box<dyn AudioSink>,
    make_source: AudioSourceFactory,
    session: &Arc<Session>,
    stop: &AtomicBool,
    delay_frames: i64,
    separate: bool,
    reuse_after: f64,
) {
    // Hand audio over 50 ms behind real time. Audio must never trail the
    // video by ~100 ms or more: ffmpeg would then pause reading video.
    const MARGIN: i64 = 2400;
    // SAFETY: COM must be initialized on every thread that uses WASAPI.
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
    }
    run_on_time();
    let preroll = match sink.open() {
        Ok(frames) => frames as i64,
        Err(e) => {
            if !stop.load(Ordering::Relaxed) {
                session.fail(format!("audio: {e:#}"));
            }
            return;
        }
    };
    let mut source = make_source();
    let mut packets: Vec<AudioPacket> = Vec::new();

    // Wait for the video clock to start; drop whatever plays before that.
    let start = loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        if let Some(&s) = session.start_qpc.get() {
            break s;
        }
        let now = qpc_now_100ns();
        source.poll(&mut packets, now, now);
        packets.clear();
        std::thread::sleep(Duration::from_millis(2));
    };

    let mut mix = crate::audio::mixer::TrackMixer::new(preroll, separate, reuse_after, session.app_tracks.clone());
    let mut out = Vec::new();
    let mut late_frames: i64 = 0;
    let mut last_late_log = Instant::now();
    let result: Result<()> = (|| {
        while !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(10));
            let now = qpc_now_100ns();
            source.poll(&mut packets, start, now);
            for p in packets.drain(..) {
                let pos = frames_from_100ns(p.qpc_100ns as i128 - start as i128) + delay_frames;
                late_frames += mix.add(&p, pos);
            }
            if mix.base() < preroll + 48_000 {
                // The first 0.5 s of capture overlaps the silence preroll by
                // design; that isn't late audio.
                late_frames = 0;
            }
            let target = frames_from_100ns(now as i128 - start as i128) + delay_frames - MARGIN;
            if target > mix.base() {
                mix.take_until(target, &mut out);
                sink.write(&out)?;
            }
            if late_frames > 0 && last_late_log.elapsed() >= Duration::from_secs(10) {
                log::warn!("audio: {:.0} ms of captured audio arrived too late to use", late_frames as f64 / 48.0);
                late_frames = 0;
                last_late_log = Instant::now();
            }
        }
        Ok(())
    })();
    if let Err(e) = result {
        if !stop.load(Ordering::Relaxed) {
            session.fail(format!("audio: {e:#}"));
        }
    }
}

fn fmt_ms(d: Duration) -> String {
    format!("{} ms", d.as_millis())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_repeats_are_not_a_hitch() {
        assert!(!is_hitch(1, 1, 60));
        assert!(!is_hitch(5, 2, 60)); // a few scattered in one second
        assert!(is_hitch(6, 6, 60)); // one picture held ~117 ms
        assert!(is_hitch(12, 1, 60)); // a fifth of the second repeated
        assert!(is_hitch(3, 3, 30));
        assert!(!is_hitch(2, 2, 30));
    }

    #[test]
    fn only_drops_inside_the_window_count() {
        let mut r = RecentDrops::default();
        r.add(10, 8); // a hitch at 0:10
        r.add(100, 1);
        r.add(100, 2); // same second: summed, longest run 2
        assert_eq!(r.in_window(120, 120, 60), (11, true));
        r.add(150, 1);
        // At 2:30, 0:10 is older than 2:00: the hitch is gone from any clip.
        assert_eq!(r.in_window(150, 120, 60), (4, false));
        assert_eq!(r.in_window(400, 120, 60), (0, false));
    }

    #[test]
    fn keeps_a_bounded_history() {
        let mut r = RecentDrops::default();
        for s in 0..5000 {
            r.add(s, 1);
        }
        assert_eq!(r.seconds.len(), RecentDrops::KEEP);
        assert_eq!(r.in_window(5000, 120, 60), (120, false));
    }
}
