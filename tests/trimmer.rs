//! Trimmer exactness: records a short barcoded synthetic clip, trims it in
//! both modes, and reads the frame numbers back from the outputs.
//!
//! cargo test --release --test trimmer -- --ignored --nocapture

use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use snag::audio::{AppId, AudioPacket, AudioSource, AudioSourceFactory, BeepSource, frames_from_100ns};
use snag::buffer::clip::save_clip;
use snag::buffer::source::{FrameSource, SyntheticSource};
use snag::buffer::{Recorder, RecorderConfig, SourceFactory};
use std::sync::Arc;

use snag::trimmer::filmstrip::Filmstrip;
use snag::trimmer::{ClipProbe, EditJob, Mix, Output, Piece, TrimJob, TrimMode, effective_start, export, fast_join_problem, probe, trim};
use snag::verify::verify_clip;

/// The PC beeps once a second (for measuring sync) while the "microphone"
/// hums quietly at 440 Hz all the time (too quiet to count as a beep).
/// With `app`, the beeps come from that app (it gets its own track).
#[derive(Default)]
struct BeepAndHum {
    beep: BeepSource,
    next: i64,
    app: Option<Arc<AppId>>,
}

impl AudioSource for BeepAndHum {
    fn poll(&mut self, out: &mut Vec<AudioPacket>, start: u64, now: u64) {
        let n = out.len();
        self.beep.poll(out, start, now);
        for p in &mut out[n..] {
            p.app = self.app.clone();
        }
        let until = frames_from_100ns(now as i128 - start as i128) - 960;
        if until <= self.next {
            return;
        }
        let tone = |i: i64| HUM * (2.0 * std::f32::consts::PI * 440.0 * i.rem_euclid(48_000) as f32 / 48_000.0).sin();
        let samples = (self.next..until).flat_map(|i| [tone(i); 2]).collect();
        let qpc_100ns = start + (self.next as i128 * 10_000_000 / 48_000) as u64;
        out.push(AudioPacket { stream: 1, mic: true, ..AudioPacket::new(qpc_100ns, samples) });
        self.next = until;
    }
}

const HUM: f32 = 0.02;

/// What's on one audio track: how loud the hum is (1 = as recorded) and the
/// loudest sample (a beep is 0.5).
fn track(path: &std::path::Path, n: usize) -> (f32, f32) {
    let out = std::process::Command::new(snag::paths::ffmpeg_exe())
        .args(["-v", "error", "-nostdin", "-i"])
        .arg(path)
        .args(["-map", &format!("0:a:{n}"), "-af", "pan=mono|c0=c0", "-ar", "48000", "-f", "f32le", "-"])
        .output()
        .unwrap();
    let s: Vec<f32> = out.stdout.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
    // Every 100 ms; the middle value ignores the beeps and the silence at
    // the start of a recording.
    let mut levels: Vec<f32> = s[4800..]
        .as_chunks::<4800>()
        .0
        .iter()
        .map(|c| {
            let (mut re, mut im) = (0.0f64, 0.0f64);
            for (i, v) in c.iter().enumerate() {
                let a = 2.0 * std::f64::consts::PI * 440.0 * i as f64 / 48_000.0;
                re += *v as f64 * a.cos();
                im += *v as f64 * a.sin();
            }
            ((re * re + im * im).sqrt() * 2.0 / c.len() as f64) as f32 / HUM
        })
        .collect();
    levels.sort_by(f32::total_cmp);
    (levels[levels.len() / 2], s.iter().fold(0.0, |m: f32, v| m.max(v.abs())))
}

/// Records a 4-second barcoded clip (60 fps, beeping sound) into `root`.
fn record_clip(root: &std::path::Path, session: &str, w: u32, h: u32) -> std::path::PathBuf {
    record(root, session, w, h, false, false)
}

/// With `separate_audio`, the beeps come from an app called "Beeper".
fn record(root: &std::path::Path, session: &str, w: u32, h: u32, hevc: bool, separate_audio: bool) -> std::path::PathBuf {
    record_with(root, session, w, h, hevc, separate_audio, true)
}

/// `apps`: with separate tracks, the beeps have their own app track (else:
/// a clip as Snag recorded them before 0.8.5, three tracks).
fn record_with(root: &std::path::Path, session: &str, w: u32, h: u32, hevc: bool, separate_audio: bool, apps: bool) -> std::path::PathBuf {
    let probes = snag::encode::detect::probe_all();
    let enc = probes.iter().find(|p| p.works).expect("an encoder");
    let source: SourceFactory = Box::new(move || Ok(Box::new(SyntheticSource::new(w, h)) as Box<dyn FrameSource>));
    let rec = Recorder::start(
        RecorderConfig {
            encoder: enc.kind,
            hevc,
            width: w,
            height: h,
            fps: 60,
            bitrate_kbps: 10_000,
            buffer_seconds: 4,
            segment_seconds: 1,
            session_dir: root.join(session),
            gpu_upload: enc.gpu_upload,
            audio_bitrate_kbps: 160,
            separate_audio,
        },
        source,
        Some(Box::new(move || match separate_audio {
            true => {
                let app = apps.then(|| Arc::new(AppId { exe: "beeper.exe".into(), name: "Beeper".into() }));
                Box::new(BeepAndHum { app, ..Default::default() }) as Box<dyn AudioSource>
            }
            false => Box::new(BeepSource::default()) as Box<dyn AudioSource>,
        }) as AudioSourceFactory),
    )
    .unwrap();
    let t0 = Instant::now();
    while rec.session.buffered_seconds(4) < 4.0 {
        assert!(t0.elapsed() < Duration::from_secs(20), "recorder didn't start: {:?}", rec.session.error());
        std::thread::sleep(Duration::from_millis(50));
    }
    let clip = save_clip(&rec.session, Instant::now(), 4.0, root, Some("Test Game")).unwrap().path;
    rec.stop();
    clip
}

#[test]
#[ignore = "needs ffmpeg and a few seconds; run with --ignored"]
fn fast_and_precise_trims_are_frame_exact() {
    snag::logging::init("test-trimmer");
    let probes = snag::encode::detect::probe_all();
    let enc = probes.iter().find(|p| p.works).expect("an encoder");
    let root = std::env::temp_dir().join(format!("snag-trim-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);

    // 1. A 4-second source clip with frame-number barcodes.
    let clip = record_clip(&root, "session", 1280, 720);
    let original = verify_clip(&clip, true, None).unwrap();
    assert_eq!(title(&clip), "Test Game", "clips are tagged with the game");
    assert!(original.is_ok(), "{}", original.summary());
    let first = original.first_code.unwrap();
    let p = probe(&clip).unwrap();
    println!("source: {}", original.summary());
    assert_eq!(p.keyframes[..3], [0, 60, 120], "keyframe every second");

    // Preview sound: decoding from frame 60 (1 s into the recording, where a
    // beep starts) must start right at that beep, and the player must
    // actually feed the playback device.
    assert_eq!(p.audio_tracks, 1);
    {
        use std::io::Read;
        let mut child = snag::trimmer::audio::spawn_decoder(&clip, p.audio_seek_time(60), &[0]).unwrap();
        let mut bytes = vec![0u8; 48_000 / 10 * 8];
        child.stdout.take().unwrap().read_exact(&mut bytes).unwrap();
        let _ = child.kill();
        let _ = child.wait();
        let left: Vec<f32> = bytes.as_chunks::<8>().0.iter().map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();
        let onset = left.iter().position(|v| v.abs() > 0.05).expect("a beep in the first 100 ms");
        println!("preview audio: beep at {:.1} ms after frame 60", onset as f64 / 48.0);
        assert!(onset < 48 * 25, "preview sound starts {:.1} ms late", onset as f64 / 48.0);
        let player = snag::trimmer::audio::AudioPlayer::start(&p, p.audio_seek_time(0), Instant::now(), 0.0, &Mix::default());
        std::thread::sleep(Duration::from_millis(1500));
        let played = player.frames_played.load(std::sync::atomic::Ordering::Relaxed);
        player.stop_and_wait();
        println!("preview audio: {played} frames sent to the playback device in 1.5 s");
        assert!(played > 48_000, "preview player fed only {played} frames");
    }

    // Pretend the clip was saved two days ago: trims must keep that date.
    let two_days_ago = std::time::SystemTime::now() - Duration::from_secs(2 * 86_400);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&clip)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(two_days_ago))
        .unwrap();
    let mtime = |p: &std::path::Path| std::fs::metadata(p).unwrap().modified().unwrap();
    let original_mtime = mtime(&clip);

    let (start, end) = (75usize, 200usize);
    for mode in [TrimMode::Precise, TrimMode::Fast] {
        let job = TrimJob { start, end, mode, output: Output::NewFile, encoder: enc.kind, hevc_ok: enc.hevc, mix: Mix::default() };
        let out = trim(&p, &job, &|_| {}, &AtomicBool::new(false)).unwrap();
        let r = verify_clip(&out, true, None).unwrap();
        println!("{mode:?}: {}", r.summary());
        let eff = effective_start(&p, start, mode);
        assert!(r.is_ok(), "{mode:?}: {}", r.summary());
        assert_eq!(r.frames, end - eff + 1, "{mode:?} frame count");
        assert_eq!(r.first_code, Some(first + eff as u32), "{mode:?} first frame");
        // Audio survives the trim and stays in sync.
        let a = r.audio_seconds.expect("trimmed clip keeps its audio");
        assert!((a - r.frames as f64 / 60.0).abs() < 0.1, "{mode:?}: audio {a:.3} s");
        assert!(r.worst_av_offset_ms().abs() < 25.0, "{mode:?}: {}", r.summary());
        if mode == TrimMode::Fast {
            assert_eq!(eff, 60, "fast mode starts on the keyframe before 75");
        }
        assert_eq!(mtime(&out), original_mtime, "{mode:?}: the trimmed copy keeps the clip's date");
        assert_eq!(title(&out), "Test Game", "{mode:?}: the trimmed copy keeps the game tag");
    }

    // Overwrite mode replaces the original in place (it goes to the Recycle Bin).
    let job = TrimJob {
        start: 120,
        end: 179,
        mode: TrimMode::Fast,
        output: Output::Overwrite,
        encoder: enc.kind,
        hevc_ok: enc.hevc,
        mix: Mix::default(),
    };
    let out = trim(&p, &job, &|_| {}, &AtomicBool::new(false)).unwrap();
    assert_eq!(out, clip);
    assert_eq!(take_out_of_recycle_bin(&clip), 1, "the original is in the Recycle Bin");
    assert_eq!(mtime(&clip), original_mtime, "overwriting keeps the clip's date");
    let r = verify_clip(&clip, true, None).unwrap();
    assert!(r.is_ok() && r.frames == 60 && r.first_code == Some(first + 120), "{}", r.summary());
    println!("overwrite: {}", r.summary());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "needs ffmpeg and ~20 seconds; run with --ignored"]
fn editor_joins_pieces_and_clips() {
    snag::logging::init("test-editor");
    let probes = snag::encode::detect::probe_all();
    let enc = probes.iter().find(|p| p.works).expect("an encoder").kind;
    let root = std::env::temp_dir().join(format!("snag-edit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let a = Arc::new(probe(&record_clip(&root, "a", 1280, 720)).unwrap());
    let b = Arc::new(probe(&record_clip(&root, "b", 1280, 720)).unwrap());
    let small = Arc::new(probe(&record_clip(&root, "c", 960, 540)).unwrap());
    let first_a = verify_clip(&a.path, true, None).unwrap().first_code.unwrap();
    let first_b = verify_clip(&b.path, true, None).unwrap().first_code.unwrap();
    let piece = |p: &Arc<snag::trimmer::ClipProbe>, start, end| Piece { probe: p.clone(), start, end };
    let run = |pieces: Vec<Piece>, mode, separate| {
        let job = EditJob { pieces, mode, separate, encoder: enc, hevc_ok: false, mix: Mix::default() };
        export(&job, &|_| {}, &std::sync::atomic::AtomicBool::new(false))
    };

    // 1. Cut a second out of the middle (keep 0-59 and 120-179), losslessly:
    //    one jump in the frame numbers, sound still in sync after it.
    let out = run(vec![piece(&a, 0, 59), piece(&a, 120, 179)], TrimMode::Fast, false).unwrap();
    assert_eq!(out.len(), 1);
    assert!(out[0].file_name().unwrap().to_string_lossy().ends_with("_edit.mp4"), "{}", out[0].display());
    let r = verify_clip(&out[0], true, None).unwrap();
    println!("cut out the middle (fast): {}", r.summary());
    assert_eq!(r.frames, 120);
    assert_eq!(r.first_code, Some(first_a));
    assert_eq!(r.gaps, vec![(60, first_a + 59, first_a + 120)]);
    assert!(r.timing_errors.is_empty() && r.duplicate_frames.is_empty() && r.unreadable_frames.is_empty(), "{}", r.summary());
    let audio = r.audio_seconds.expect("sound kept");
    assert!((audio - 2.0).abs() < 0.1, "audio {audio:.3} s");
    assert!(r.worst_av_offset_ms().abs() < 30.0, "{}", r.summary());
    assert_eq!(title(&out[0]), "Test Game", "the joined clip keeps the game tag");

    // 2. Two clips joined, B's piece first (order is the pieces' order).
    let out = run(vec![piece(&b, 60, 119), piece(&a, 0, 59)], TrimMode::Fast, false).unwrap();
    let r = verify_clip(&out[0], true, None).unwrap();
    println!("two clips (fast): {}", r.summary());
    assert_eq!(r.frames, 120);
    assert_eq!(r.first_code, Some(first_b + 60));
    assert_eq!(r.gaps, vec![(60, first_b + 119, first_a)]);
    assert!(r.worst_av_offset_ms().abs() < 30.0, "{}", r.summary());

    // 3. Clips of different sizes: Fast refuses, Precise fits the second one
    //    into the first one's 1280x720 and starts exactly on frame 75.
    let mixed = vec![piece(&a, 75, 134), piece(&small, 0, 59)];
    assert!(fast_join_problem(&mixed, &Mix::default()).is_some());
    assert!(run(mixed.clone(), TrimMode::Fast, false).is_err());
    let out = run(mixed, TrimMode::Precise, false).unwrap();
    let p = probe(&out[0]).unwrap();
    let r = verify_clip(&out[0], false, None).unwrap();
    println!("different sizes (precise): {}x{} {}", p.width, p.height, r.summary());
    assert_eq!((p.width, p.height), (1280, 720));
    assert_eq!(p.frame_count(), 120);
    assert_eq!(r.first_code, Some(first_a + 75));
    let audio = r.audio_seconds.expect("sound kept");
    assert!((audio - 2.0).abs() < 0.15, "audio {audio:.3} s");

    // 4. Each piece as its own file.
    let out = run(vec![piece(&a, 0, 29), piece(&a, 30, 59)], TrimMode::Precise, true).unwrap();
    assert_eq!(out.len(), 2);
    for (i, f) in out.iter().enumerate() {
        let r = verify_clip(f, true, None).unwrap();
        println!("separate {i}: {}", r.summary());
        assert!(r.is_ok(), "{}", r.summary());
        assert_eq!(r.frames, 30);
        assert_eq!(r.first_code, Some(first_a + 30 * i as u32));
    }
    // No temporary files left behind.
    let leftovers: Vec<_> = std::fs::read_dir(&root)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.starts_with('.'))
        .collect();
    assert!(leftovers.is_empty(), "left behind: {leftovers:?}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "needs ffmpeg and ~20 seconds; run with --ignored"]
fn separate_tracks_can_be_changed_afterwards() {
    snag::logging::init("test-tracks");
    let probes = snag::encode::detect::probe_all();
    let enc = probes.iter().find(|p| p.works).expect("an encoder").kind;
    let root = std::env::temp_dir().join(format!("snag-tracks-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let clip = Arc::new(probe(&record(&root, "a", 1280, 720, false, true)).unwrap());
    let other = Arc::new(probe(&record(&root, "b", 1280, 720, false, true)).unwrap());
    let plain = Arc::new(probe(&record_clip(&root, "c", 1280, 720)).unwrap());
    let old = Arc::new(probe(&record_with(&root, "d", 1280, 720, false, true, false)).unwrap());
    let first = verify_clip(&clip.path, true, None).unwrap();
    println!("recorded: {}", first.summary());
    assert!(first.is_ok() && first.worst_av_offset_ms().abs() < 25.0 && first.av_offsets_ms.len() >= 3, "{}", first.summary());
    assert!(clip.separate_audio && old.separate_audio && !plain.separate_audio, "{:?}", clip.audio_formats);
    // The app that played has its own track, named after it; unused app
    // tracks are left out.
    assert_eq!((clip.audio_tracks, old.audio_tracks, plain.audio_tracks), (4, 3, 1), "{:?}", clip.track_names);
    assert_eq!((clip.apps(), old.apps()), (&["Beeper".to_string()][..], &[][..]));
    let near = |v: f32, want: f32| (v - want).abs() < 0.15;
    let (beep, quiet) = (|v: f32| v > 0.35, |v: f32| v < 0.06);
    // Everything, only the PC (no hum), only the microphone (no beeps),
    // only the app.
    let t: Vec<_> = (0..4).map(|n| track(&clip.path, n)).collect();
    println!("tracks (hum, peak): {t:?}");
    assert!(near(t[0].0, 1.0) && beep(t[0].1));
    assert!(near(t[1].0, 0.0) && beep(t[1].1));
    assert!(near(t[2].0, 1.0) && quiet(t[2].1));
    assert!(near(t[3].0, 0.0) && beep(t[3].1));

    // The preview decodes the PC and the microphone side by side.
    {
        use std::io::Read;
        let mut child = snag::trimmer::audio::spawn_decoder(&clip.path, clip.audio_seek_time(60), &[1, 2]).unwrap();
        let mut bytes = vec![0u8; 48_000 / 10 * 16];
        child.stdout.take().unwrap().read_exact(&mut bytes).unwrap();
        let _ = child.kill();
        let _ = child.wait();
        let s: Vec<f32> = bytes.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
        let onset = s.as_chunks::<4>().0.iter().position(|f| f[0].abs() > 0.05).expect("a beep on the PC's track");
        assert!(onset < 48 * 25, "starts {:.1} ms late", onset as f64 / 48.0);
        assert!(s.as_chunks::<4>().0.iter().all(|f| f[2].abs() < 0.06), "no beep on the microphone's");
        let player = snag::trimmer::audio::AudioPlayer::start(&clip, clip.audio_seek_time(0), Instant::now(), 0.0, &Mix::default());
        std::thread::sleep(Duration::from_millis(1200));
        let played = player.frames_played.load(std::sync::atomic::Ordering::Relaxed);
        player.stop_and_wait();
        assert!(played > 38_000, "preview player fed only {played} frames");
    }

    let same = Mix::default();
    let beeper = |v: f32| vec![("Beeper".to_string(), v)];
    let run = |pieces: Vec<Piece>, mode, mix| {
        let job = EditJob { pieces, mode, separate: false, encoder: enc, hevc_ok: false, mix };
        export(&job, &|_| {}, &AtomicBool::new(false)).unwrap().remove(0)
    };
    let piece = |p: &Arc<ClipProbe>, start, end| Piece { probe: p.clone(), start, end };
    for mode in [TrimMode::Fast, TrimMode::Precise] {
        // Volumes untouched: all three tracks stay, still changeable.
        let out = run(vec![piece(&clip, 60, 179)], mode, same.clone());
        let (r, p) = (verify_clip(&out, true, None).unwrap(), probe(&out).unwrap());
        println!("{mode:?} unchanged: {}", r.summary());
        assert!(r.is_ok() && r.frames == 120, "{}", r.summary());
        assert!(p.separate_audio && near(track(&out, 2).0, 1.0) && quiet(track(&out, 2).1));
        assert_eq!(p.apps(), ["Beeper"], "app tracks keep their names");

        // The voice left out: one track, beeps in sync, no hum anywhere.
        let out = run(vec![piece(&clip, 60, 179)], mode, Mix { mic: 0.0, ..same.clone() });
        let (r, p) = (verify_clip(&out, true, None).unwrap(), probe(&out).unwrap());
        println!("{mode:?} no voice: {} {:?}", r.summary(), track(&out, 0));
        assert!(r.is_ok() && r.frames == 120 && r.first_code == first.first_code.map(|c| c + 60), "{}", r.summary());
        assert!((r.audio_seconds.unwrap() - 2.0).abs() < 0.1, "{}", r.summary());
        assert!(r.worst_av_offset_ms().abs() < 25.0 && !r.av_offsets_ms.is_empty(), "{}", r.summary());
        assert_eq!((p.audio_tracks, p.separate_audio), (1, false), "the voice's own track is gone too");
        assert!(near(track(&out, 0).0, 0.0) && beep(track(&out, 0).1));
        assert_eq!(title(&out), "Test Game");
        if mode == TrimMode::Fast {
            assert_eq!(p.video_format, clip.video_format);
            assert!(p.bitrate_kbps() < clip.bitrate_kbps(), "the video was copied, not re-encoded");
        }

        // Only the voice, twice as loud (the app off).
        let out = run(vec![piece(&clip, 60, 179)], mode, Mix { mic: 2.0, apps: beeper(0.0), ..same.clone() });
        println!("{mode:?} voice x2: {:?}", track(&out, 0));
        assert!((track(&out, 0).0 - 2.0).abs() < 0.3 && track(&out, 0).1 < 0.12);
        // The app at half, the whole clip at half: beeps a quarter, hum half.
        let out = run(vec![piece(&clip, 60, 179)], mode, Mix { clip: 0.5, apps: beeper(0.5), ..same.clone() });
        let (r, t) = (verify_clip(&out, true, None).unwrap(), track(&out, 0));
        println!("{mode:?} app 50 %, clip 50 %: {t:?} {}", r.summary());
        assert!(near(t.0, 0.5) && (t.1 - 0.125 - HUM / 2.0).abs() < 0.04, "{t:?}");
        assert!(r.worst_av_offset_ms().abs() < 25.0 && !r.av_offsets_ms.is_empty(), "{}", r.summary());
        // Clips from before app tracks: PC sound off, the voice twice as loud.
        let out = run(vec![piece(&old, 60, 179)], mode, Mix { pc: 0.0, mic: 2.0, ..same.clone() });
        println!("{mode:?} older clip, voice x2: {:?}", track(&out, 0));
        assert!((track(&out, 0).0 - 2.0).abs() < 0.3 && track(&out, 0).1 < 0.12);

        // Two clips with the same tracks: still separate after joining.
        let out = run(vec![piece(&clip, 0, 59), piece(&other, 60, 119)], mode, same.clone());
        let (r, p) = (verify_clip(&out, true, None).unwrap(), probe(&out).unwrap());
        println!("{mode:?} joined: {}", r.summary());
        assert!(p.separate_audio && r.frames == 120 && r.timing_errors.is_empty(), "{}", r.summary());
        assert!(near(track(&out, 1).0, 0.0) && near(track(&out, 2).0, 1.0) && p.apps() == ["Beeper"]);
        // Different tracks (an older clip without app tracks): one track.
        let out = run(vec![piece(&clip, 0, 59), piece(&old, 60, 119)], mode, same.clone());
        let (r, p) = (verify_clip(&out, true, None).unwrap(), probe(&out).unwrap());
        println!("{mode:?} joined with an older clip: {}", r.summary());
        assert_eq!((p.audio_tracks, r.frames), (1, 120));
        assert!(r.worst_av_offset_ms().abs() < 30.0 && near(track(&out, 0).0, 1.0), "{}", r.summary());

        // ...joined with one that only has the mix: one track with it all.
        let out = run(vec![piece(&clip, 0, 59), piece(&plain, 60, 119)], mode, same.clone());
        let (r, p) = (verify_clip(&out, true, None).unwrap(), probe(&out).unwrap());
        println!("{mode:?} joined with a one-track clip: {}", r.summary());
        assert_eq!((p.audio_tracks, p.separate_audio, r.frames), (1, false, 120));
        assert!(r.worst_av_offset_ms().abs() < 30.0, "{}", r.summary());
        // ...and with the voice left out of the part that has it.
        let out = run(vec![piece(&clip, 0, 59), piece(&plain, 60, 119)], mode, Mix { mic: 0.0, ..same.clone() });
        let (r, p) = (verify_clip(&out, true, None).unwrap(), probe(&out).unwrap());
        println!("{mode:?} joined, no voice: {}", r.summary());
        assert_eq!((p.audio_tracks, r.frames), (1, 120));
        assert!(r.worst_av_offset_ms().abs() < 30.0 && near(track(&out, 0).0, 0.0), "{}", r.summary());
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "needs a hardware HEVC encoder and ~10 seconds; run with --ignored"]
fn hevc_clips_record_and_edit() {
    snag::logging::init("test-hevc");
    let probes = snag::encode::detect::probe_all();
    let enc = probes.iter().find(|p| p.works).expect("an encoder");
    if !enc.hevc {
        println!("SKIPPED: {} can't do HEVC here", enc.kind.label());
        return;
    }
    let root = std::env::temp_dir().join(format!("snag-hevc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let clip = Arc::new(probe(&record(&root, "a", 1280, 720, true, false)).unwrap());
    let h264 = Arc::new(probe(&record_clip(&root, "b", 1280, 720)).unwrap());
    let r = verify_clip(&clip.path, true, None).unwrap();
    println!("recorded: {} ({})", r.summary(), clip.video_format);
    assert!(r.is_ok() && r.worst_av_offset_ms().abs() < 25.0, "{}", r.summary());
    assert!(clip.is_hevc() && !h264.is_hevc());
    assert_eq!(clip.keyframes[..3], [0, 60, 120], "keyframe every second");
    assert_eq!(tag(&clip.path), "hvc1");
    let first = r.first_code.unwrap();
    let run = |pieces: Vec<Piece>, mode, hevc_ok| {
        let job = EditJob { pieces, mode, separate: false, encoder: enc.kind, hevc_ok, mix: Mix::default() };
        export(&job, &|_| {}, &AtomicBool::new(false)).map(|mut v| v.remove(0))
    };
    let piece = |p: &Arc<ClipProbe>, start, end| Piece { probe: p.clone(), start, end };
    for (mode, start, hevc_ok, stays) in [
        (TrimMode::Fast, 60, true, true),
        (TrimMode::Precise, 75, true, true),
        // No HEVC encoder (another PC): a precise trim makes it H.264.
        (TrimMode::Precise, 75, false, false),
    ] {
        let out = run(vec![piece(&clip, start, 150)], mode, hevc_ok).unwrap();
        let (r, p) = (verify_clip(&out, true, None).unwrap(), probe(&out).unwrap());
        println!("{mode:?}: {} ({})", r.summary(), p.video_format);
        assert!(r.is_ok() && r.frames == 151 - start && r.first_code == Some(first + start as u32), "{}", r.summary());
        assert_eq!(p.is_hevc(), stays);
        assert_eq!(tag(&out), if stays { "hvc1" } else { "avc1" });
    }
    // Two pieces of it join losslessly; with an H.264 clip only in Precise.
    let out = run(vec![piece(&clip, 0, 59), piece(&clip, 120, 179)], TrimMode::Fast, true).unwrap();
    let r = verify_clip(&out, true, None).unwrap();
    println!("joined: {}", r.summary());
    assert!(r.frames == 120 && r.timing_errors.is_empty() && r.unreadable_frames.is_empty(), "{}", r.summary());
    assert_eq!(tag(&out), "hvc1");
    let mixed = vec![piece(&h264, 0, 59), piece(&clip, 0, 59)];
    assert!(run(mixed.clone(), TrimMode::Fast, true).is_err());
    let out = run(mixed, TrimMode::Precise, true).unwrap();
    let (r, p) = (verify_clip(&out, false, None).unwrap(), probe(&out).unwrap());
    println!("joined with H.264: {} ({})", r.summary(), p.video_format);
    assert!(!p.is_hevc() && p.frame_count() == 120, "like the first clip");
    let _ = std::fs::remove_dir_all(&root);
}

/// The video's codec tag ("hvc1", "avc1").
fn tag(path: &std::path::Path) -> String {
    let out = std::process::Command::new(snag::paths::ffprobe_exe())
        .args(["-v", "error", "-select_streams", "v:0", "-show_entries", "stream=codec_tag_string", "-of", "default=nw=1:nk=1"])
        .arg(path)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// The file's title tag (the game it came from).
fn title(path: &std::path::Path) -> String {
    let out = std::process::Command::new(snag::paths::ffprobe_exe())
        .args(["-v", "error", "-show_entries", "format_tags=title", "-of", "default=nw=1:nk=1"])
        .arg(path)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Every timeline picture shows the frame it says, for a short clip (one
/// ffmpeg run) and a long one (a seek per picture), and stopping lets go of
/// the file.
#[test]
#[ignore = "needs ffmpeg and ~10 seconds; run with --ignored"]
fn timeline_pictures_show_their_moment() {
    let root = std::env::temp_dir().join(format!("snag-film-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    for secs in [8, 130] {
        // 10 fps, a keyframe every second.
        let clip = root.join(format!("{secs}.mp4"));
        let ffmpeg = || std::process::Command::new(snag::paths::ffmpeg_exe());
        let ok = ffmpeg()
            .args(["-v", "error", "-nostdin", "-y", "-f", "lavfi", "-i", &format!("testsrc2=s=320x180:r=10:d={secs},hue=H=t/9")])
            .args(["-c:v", "libx264", "-preset", "ultrafast", "-g", "10", "-keyint_min", "10", "-sc_threshold", "0", "-bf", "0", "-pix_fmt", "yuv420p"])
            .arg(&clip)
            .status()
            .unwrap();
        assert!(ok.success());
        let probe = Arc::new(probe(&clip).unwrap());
        assert_eq!(probe.keyframes.len(), secs);

        let t0 = Instant::now();
        let film = Filmstrip::start(probe.clone(), || {});
        while film.running() {
            assert!(t0.elapsed() < Duration::from_secs(60), "never finished");
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut thumbs = film.take();
        println!("{secs} s clip: {} pictures in {:?}", thumbs.len(), t0.elapsed());
        thumbs.sort_by_key(|t| t.frame);
        assert_eq!(thumbs.len(), secs.min(40));
        assert!(thumbs.windows(2).all(|w| w[0].frame < w[1].frame));

        // Every frame, decoded the plain way at the same size.
        let (w, h) = (thumbs[0].width as usize, thumbs[0].height as usize);
        let all = ffmpeg()
            .args(["-v", "error", "-nostdin", "-i"])
            .arg(&clip)
            .args(["-vf", &format!("scale={w}:{h}:flags=area"), "-fps_mode", "passthrough", "-pix_fmt", "rgba", "-f", "rawvideo", "pipe:1"])
            .output()
            .unwrap()
            .stdout;
        let frames: Vec<&[u8]> = all.chunks_exact(w * h * 4).collect();
        assert_eq!(frames.len(), secs * 10);
        for t in &thumbs {
            assert!(probe.keyframes.contains(&t.frame));
            assert_eq!(t.rgba.len(), w * h * 4);
            let diff = |f: &[u8]| t.rgba.iter().zip(f).map(|(a, b)| u64::from(a.abs_diff(*b))).sum::<u64>();
            let best = (0..frames.len()).min_by_key(|&i| diff(frames[i])).unwrap();
            assert_eq!(best, t.frame, "the picture of frame {} shows frame {best}", t.frame);
        }

        // Stopped early, the clip can be replaced right away.
        let mut film = Filmstrip::start(probe.clone(), || {});
        std::thread::sleep(Duration::from_millis(60));
        film.stop_and_wait();
        assert!(!film.running());
        std::fs::remove_file(&clip).expect("ffmpeg still holds the clip");
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// While a clip plays, the graphics card takes over decoding: every frame
/// comes once, in order, and looks the same as before.
#[test]
#[ignore = "needs ffmpeg and ~20 seconds; run with --ignored"]
fn the_graphics_card_takes_over_frame_for_frame() {
    use snag::trimmer::player::Decoder;
    let root = std::env::temp_dir().join(format!("snag-relay-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let ffmpeg = || std::process::Command::new(snag::paths::ffmpeg_exe());
    let (w, h) = (320usize, 180usize);
    for (name, codec) in [("h264", vec!["-c:v", "libx264", "-preset", "ultrafast", "-bf", "2"]), ("hevc", vec!["-c:v", "libx265", "-preset", "ultrafast", "-x265-params", "log-level=none"])] {
        let clip = root.join(format!("{name}.mp4"));
        let ok = ffmpeg()
            .args(["-v", "error", "-nostdin", "-y", "-f", "lavfi", "-i", "testsrc2=s=1280x720:r=60:d=6,hue=H=t/3"])
            .args(&codec)
            .args(["-g", "60", "-pix_fmt", "yuv420p"])
            .arg(&clip)
            .status()
            .unwrap();
        assert!(ok.success());
        let probe = probe(&clip).unwrap();
        let n = probe.frame_count();
        assert_eq!(n, 360);
        let plain = ffmpeg()
            .args(["-v", "error", "-nostdin", "-i"])
            .arg(&clip)
            .args(["-vf", &format!("scale={w}:{h}:flags=bilinear"), "-fps_mode", "passthrough", "-pix_fmt", "rgba", "-f", "rawvideo", "pipe:1"])
            .output()
            .unwrap()
            .stdout;
        let plain: Vec<&[u8]> = plain.chunks_exact(w * h * 4).collect();
        assert_eq!(plain.len(), n);

        // From the start, and from the middle of a group of pictures.
        for start in [0usize, 97] {
            let mut d = Decoder::start(&probe, start, (w as u32, h as u32)).unwrap();
            let t0 = Instant::now();
            let (mut next, mut gpu_from, mut worst) = (start, None, 0.0f64);
            // How long the switch holds up the window, and the frames after it.
            let (mut switch_ms, mut late_ms) = (0.0, 0.0f64);
            while next < n {
                assert!(t0.elapsed() < Duration::from_secs(20), "{name}: stuck at frame {next}");
                d.playing(&probe, n - 1);
                // At the clip's speed, as the editor asks for them.
                let due = start + (t0.elapsed().as_secs_f64() * 60.0) as usize;
                let asked = Instant::now();
                match (next <= due).then(|| d.try_next()).flatten() {
                    Some(f) => {
                        let took = asked.elapsed().as_secs_f64() * 1000.0;
                        let late = (t0.elapsed().as_secs_f64() - (next - start) as f64 / 60.0) * 1000.0;
                        if d.on_gpu() && gpu_from.is_none() {
                            switch_ms = took;
                        }
                        if gpu_from.is_none_or(|g| next < g + 10) && next >= start + 50 {
                            late_ms = late_ms.max(late);
                        }
                        assert_eq!(f.index, next, "{name}: frames come in order");
                        let diff = |i: usize| f.rgba.iter().zip(plain[i]).map(|(a, b)| f64::from(a.abs_diff(*b))).sum::<f64>() / f.rgba.len() as f64;
                        let own = diff(next);
                        worst = worst.max(own);
                        assert!(own < 1.5, "{name}: frame {next} differs by {own:.2} (graphics card: {})", d.on_gpu());
                        for other in [next.wrapping_sub(1), next + 1] {
                            assert!(other >= n || own < diff(other), "{name}: frame {next} shows frame {other}");
                        }
                        if d.on_gpu() && gpu_from.is_none() {
                            gpu_from = Some(next);
                        }
                        next += 1;
                    }
                    None => std::thread::sleep(Duration::from_millis(1)),
                }
            }
            println!("{name} from {start}: taken over at frame {gpu_from:?}, the switch took {switch_ms:.1} ms, frames around it at most {late_ms:.1} ms late, largest difference {worst:.3} of 255, {:.2} s", t0.elapsed().as_secs_f64());
            assert!(gpu_from.is_some_and(|f| f < start + 180), "{name}: never taken over");
        }
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "needs ffmpeg and ~10 seconds; run with --ignored"]
fn a_damaged_clip_is_never_saved_without_its_picture() {
    let root = std::env::temp_dir().join(format!("snag-damaged-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let whole = record_clip(&root, "session", 640, 360);
    let bytes = std::fs::read(&whole).unwrap();
    // A download that stopped halfway: the list of frames is all there
    // (it comes first), the second half of the pictures isn't.
    let half = root.join("half.mp4");
    std::fs::write(&half, &bytes[..bytes.len() / 2]).unwrap();
    let p = probe(&half).unwrap();
    let n = p.frame_count();
    assert!(n >= 230, "{n} frames");
    let encoder = snag::encode::detect::probe_all().iter().find(|p| p.works).unwrap().kind;
    let cancel = AtomicBool::new(false);
    let files = || std::fs::read_dir(&root).unwrap().flatten().filter(|f| f.path().is_file()).count();
    let before = files();
    for mode in [TrimMode::Fast, TrimMode::Precise] {
        let job = |start, end, output| TrimJob { start, end, mode, output, encoder, hevc_ok: false, mix: Mix::default() };
        // The missing part, then a part that's only half there.
        for (start, says) in [(n - 50, "can't be read"), (10, "is damaged after 0:0")] {
            for output in [Output::NewFile, Output::Overwrite] {
                let e = format!("{:#}", trim(&p, &job(start, n - 1, output), &|_| {}, &cancel).unwrap_err());
                assert!(e.contains(says), "{mode:?} from {start}: {e}");
            }
        }
        let pieces = vec![Piece::whole(Arc::new(p.clone())), Piece::whole(Arc::new(probe(&whole).unwrap()))];
        let edit = EditJob { pieces, mode, separate: false, encoder, hevc_ok: false, mix: Mix::default() };
        assert!(export(&edit, &|_| {}, &cancel).is_err(), "{mode:?}: joined");
        // Nothing was written or left behind; the clip is as it was.
        assert_eq!(files(), before, "{mode:?}");
        assert_eq!(std::fs::read(&half).unwrap(), &bytes[..bytes.len() / 2]);
        assert_eq!(take_out_of_recycle_bin(&half), 0);
        // What's there can still be saved.
        let good = trim(&p, &job(0, 60, Output::NewFile), &|_| {}, &cancel).unwrap();
        assert!(probe(&good).unwrap().frame_count() >= 60);
        std::fs::remove_file(good).unwrap();
    }
    // A clip another program cut between two keyframes hides the frames
    // before the cut: it isn't damaged.
    let cut = root.join("cut.mp4");
    let mut cmd = std::process::Command::new(snag::paths::ffmpeg_exe());
    cmd.args(["-v", "error", "-nostdin", "-ss", "1.5", "-i"]).arg(&whole).args(["-map", "0", "-c", "copy"]).arg(&cut);
    assert!(cmd.status().unwrap().success());
    let p = probe(&cut).unwrap();
    for mode in [TrimMode::Fast, TrimMode::Precise] {
        let job = TrimJob { start: 0, end: p.frame_count() - 1, mode, output: Output::NewFile, encoder, hevc_ok: false, mix: Mix::default() };
        let out = trim(&p, &job, &|_| {}, &cancel).unwrap();
        assert!(probe(&out).unwrap().frame_count() >= 140, "{mode:?}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// How many files deleted from `path` are in the Recycle Bin; takes them out
/// for good (only those: `path` is this test's own).
fn take_out_of_recycle_bin(path: &std::path::Path) -> usize {
    use std::os::windows::ffi::OsStrExt;
    // Next to each "$R..." file, "$I..." holds where it was, in UTF-16.
    let name: Vec<u8> = path.as_os_str().encode_wide().flat_map(|c| c.to_le_bytes()).collect();
    let drive = path.components().next().unwrap().as_os_str().to_string_lossy().into_owned();
    let mut found = 0;
    for user in std::fs::read_dir(format!(r"{drive}\$Recycle.Bin")).unwrap().flatten() {
        for f in std::fs::read_dir(user.path()).into_iter().flatten().flatten() {
            let file = f.file_name().to_string_lossy().into_owned();
            let Some(rest) = file.strip_prefix("$I") else { continue };
            if std::fs::read(f.path()).is_ok_and(|b| b.windows(name.len()).any(|w| w == name)) {
                let _ = std::fs::remove_file(user.path().join(format!("$R{rest}")));
                let _ = std::fs::remove_file(f.path());
                found += 1;
            }
        }
    }
    found
}
