//! Long recordings on top of the replay buffer: a snapshot while recording
//! (whole-session mode) and a stop (manual mode) both produce clean files
//! with every frame in order and audio in sync.
//!
//! cargo test --release --test recording -- --ignored --nocapture

use std::time::{Duration, Instant};

use snag::audio::{AudioSource, AudioSourceFactory, BeepSource};
use snag::buffer::recording::Recording;
use snag::buffer::clip::save_clip;
use snag::buffer::source::{FrameSource, Produced, SyntheticSource};
use snag::buffer::{Recorder, RecorderConfig, SourceFactory};
use snag::capture::convert::delay_ticks;
use snag::encode::Nv12Frame;
use snag::verify::{draw_test_frame_nv12, verify_clip};

#[test]
#[ignore = "needs ffmpeg and ~15 s; run with --ignored"]
fn snapshot_and_stop_make_complete_files() {
    snag::logging::init("test-recording");
    let probes = snag::encode::detect::probe_all();
    let enc = probes.iter().find(|p| p.works).expect("an encoder");
    let root = std::env::temp_dir().join(format!("snag-rec-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (w, h) = (1280, 720);
    let source: SourceFactory = Box::new(move || Ok(Box::new(SyntheticSource::new(w, h)) as Box<dyn FrameSource>));
    let rec = Recorder::start(
        RecorderConfig {
            encoder: enc.kind,
            hevc: false,
            width: w,
            height: h,
            fps: 60,
            bitrate_kbps: 8_000,
            // A short buffer on purpose: the recording must outlive it.
            buffer_seconds: 3,
            segment_seconds: 1,
            session_dir: root.join("session"),
            gpu_upload: enc.gpu_upload,
            audio_bitrate_kbps: 160,
            separate_audio: true,
        },
        source,
        Some(Box::new(|| Box::new(BeepSource::default()) as Box<dyn AudioSource>) as AudioSourceFactory),
    )
    .unwrap();
    let t0 = Instant::now();
    while rec.session.start_instant().is_none() {
        assert!(t0.elapsed() < Duration::from_secs(20), "recorder didn't start: {:?}", rec.session.error());
        std::thread::sleep(Duration::from_millis(20));
    }
    // Start right away, as whole-session mode does at launch: the encoder
    // may still be writing its file header at this point.
    let recording = Recording::start(rec.session.clone()).unwrap();
    std::thread::sleep(Duration::from_secs(5));
    // Whole-session mode: save what we have so far, keep recording.
    let snap = recording.snapshot_job(&root, Some("Test Game".into()))().unwrap();
    let r = verify_clip(&snap.path, true, None).unwrap();
    println!("snapshot: {}", r.summary());
    assert!(r.is_ok(), "{}", r.summary());
    assert!(r.frames >= 60 * 4, "snapshot has {} frames", r.frames);
    assert!(r.worst_av_offset_ms().abs() < 25.0, "{}", r.summary());

    // Longer than the 3 s buffer: segments must have been copied in time.
    std::thread::sleep(Duration::from_secs(4));
    let temp = recording.temp.clone();
    let done = recording.stop(&root, false, None)().unwrap();
    rec.stop();
    let r = verify_clip(&done.path, true, None).unwrap();
    println!("stopped: {}", r.summary());
    assert!(r.is_ok(), "{}", r.summary());
    assert!(r.frames >= 60 * 8, "recording has {} frames (expected ~9 s)", r.frames);
    assert!(r.worst_av_offset_ms().abs() < 25.0, "{}", r.summary());
    assert!(!temp.exists(), "the temp file is removed after saving");

    let _ = std::fs::remove_dir_all(&root);
}

/// Pictures as they really come from the graphics card: the one handed over
/// at a tick was on screen `delay_ticks` earlier.
struct Delayed(u32, u32);

impl FrameSource for Delayed {
    fn size(&self) -> (u32, u32) {
        (self.0, self.1)
    }
    fn produce(&mut self, tick: u64, out: &mut Nv12Frame) -> anyhow::Result<Produced> {
        draw_test_frame_nv12(out, tick.saturating_sub(self.latency_ticks() as u64) as u32);
        Ok(Produced::New)
    }
    fn latency_ticks(&self) -> u32 {
        delay_ticks(self.0, self.1)
    }
}

/// The capture's delay doesn't show: sound and picture stay together, and
/// the moment of the key press is in the clip.
#[test]
#[ignore = "needs ffmpeg and ~15 s; run with --ignored"]
fn delayed_pictures_keep_their_sound() {
    let probes = snag::encode::detect::probe_all();
    let enc = probes.iter().find(|p| p.works).expect("an encoder");
    let root = std::env::temp_dir().join(format!("snag-delay-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    // Both delays: 6 ticks up to 1920x1200, 3 above.
    for (w, h) in [(1280u32, 720u32), (2560, 1440)] {
        let source: SourceFactory = Box::new(move || Ok(Box::new(Delayed(w, h)) as Box<dyn FrameSource>));
        let rec = Recorder::start(
            RecorderConfig {
                encoder: enc.kind,
                hevc: false,
                width: w,
                height: h,
                fps: 60,
                bitrate_kbps: 8_000,
                buffer_seconds: 10,
                segment_seconds: 1,
                session_dir: root.join(format!("session-{h}")),
                gpu_upload: enc.gpu_upload,
                audio_bitrate_kbps: 160,
                separate_audio: false,
            },
            source,
            Some(Box::new(|| Box::new(BeepSource::default()) as Box<dyn AudioSource>) as AudioSourceFactory),
        )
        .unwrap();
        let t0 = Instant::now();
        while rec.session.buffered_seconds(10) < 6.0 {
            assert!(t0.elapsed() < Duration::from_secs(25), "recorder didn't start: {:?}", rec.session.error());
            std::thread::sleep(Duration::from_millis(37));
        }
        let pressed = Instant::now();
        let on_screen = (pressed - rec.session.start_instant().unwrap()).as_secs_f64() * 60.0;
        let clip = save_clip(&rec.session, pressed, 4.0, &root, None).unwrap();
        rec.stop();
        let r = verify_clip(&clip.path, true, None).unwrap();
        let last = r.first_code.unwrap() as f64 + r.frames as f64 - 1.0;
        println!("{h}p, {} ticks late: {}; key press at picture {on_screen:.1}, the clip ends with {last}", delay_ticks(w, h), r.summary());
        assert!(r.is_ok(), "{}", r.summary());
        assert!(r.av_offsets_ms.len() >= 3, "beeps not found: {}", r.summary());
        assert!(r.worst_av_offset_ms().abs() < 25.0, "{}", r.summary());
        assert!(last + 1.0 >= on_screen, "the clip stops {:.1} pictures before the key press", on_screen - last);
    }
    let _ = std::fs::remove_dir_all(&root);
}
