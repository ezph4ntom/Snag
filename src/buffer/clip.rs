//! Turning the rolling buffer into a finished clip file.
//!
//! 1. Work out which segments cover `[pressed - N s, pressed]`.
//! 2. Wait for the segment containing the moment you pressed the key to be
//!    finished (at most one segment length, ~1 s), so the clip includes it.
//! 3. `init.mp4` + those segments, byte-concatenated, are a valid fragmented
//!    MP4: ffmpeg reads them that way straight from the buffer (`concat:`,
//!    up to 400 files), or Snag hands them over through a pipe (longer clips).
//! 4. Remux (no re-encode, ~0.2 s for a minute) into a regular MP4 with the
//!    index at the front, so it plays and seeks everywhere. The index goes
//!    into room reserved for it at the start (`-moov_size`), so the clip is
//!    written once; `+faststart` would write it all a second time to move the
//!    index there. Written as `.part` and renamed: a clip file is either
//!    complete or absent.
//!
//! If that fails (room too small, an old ffmpeg...), the old way: a joined
//! copy of the segments, remuxed with `+faststart`.
//!
//! None of this touches the recording pipeline's threads. A save reads and
//! writes the clip's size once on disk.

use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use super::Session;
use super::playlist;
use crate::win::{BELOW_NORMAL_PRIORITY_CLASS, CREATE_NO_WINDOW};

#[derive(Clone, Debug)]
pub struct ClipResult {
    pub path: PathBuf,
    pub seconds: f64,
    pub segments: usize,
    pub bytes: u64,
    pub took: Duration,
    pub warnings: Vec<String>,
}

/// Saves the `seconds` before `pressed_at` from `session` into `out_dir`.
/// `app`: the game/program the clip came from, stored as the file's title.
pub fn save_clip(session: &Session, pressed_at: Instant, seconds: f64, out_dir: &Path, app: Option<&str>) -> Result<ClipResult> {
    let started = Instant::now();
    let stream_start = session.start_instant().context("the replay buffer hasn't started recording yet")?;
    let seg_len = session.segment_seconds as f64;
    let mut warnings = Vec::new();

    // Stream time of the key press (frame n is at n / fps; the pacer locks
    // frames to the wall clock, so wall time maps 1:1 to stream time).
    let t_press = pressed_at.saturating_duration_since(stream_start).as_secs_f64();
    let last_needed = (t_press / seg_len).floor() as u64;
    let first_needed = ((t_press - seconds).max(0.0) / seg_len).floor() as u64;

    // Wait for the segment that contains the key press to be completed.
    let deadline = Instant::now() + Duration::from_secs_f64(seg_len * 2.0 + 3.0);
    let pl = loop {
        let pl = playlist::read(&session.dir)?;
        if pl.last_seq().is_some_and(|s| s >= last_needed) || pl.ended {
            break pl;
        }
        if Instant::now() > deadline || !session.is_running() {
            warnings.push("encoder fell behind; the newest second may be missing".to_string());
            break pl;
        }
        std::thread::sleep(Duration::from_millis(25));
    };

    let segs: Vec<_> = pl
        .segments
        .iter()
        .filter(|s| s.seq >= first_needed && s.seq <= last_needed)
        .cloned()
        .collect();
    if segs.is_empty() {
        bail!("no recorded segments available yet");
    }
    if segs[0].seq > first_needed {
        // Normal right after the buffer starts: it simply isn't full yet.
        let have: f64 = segs.iter().map(|s| s.duration).sum();
        warnings.push(format!("buffer held only {have:.1} s of the requested {seconds:.0} s"));
    }
    for pair in segs.windows(2) {
        if pair[1].seq != pair[0].seq + 1 {
            bail!("segment gap between {} and {} (disk full or encoder restart?)", pair[0].seq, pair[1].seq);
        }
    }

    // 3 + 4. init + segments, read by ffmpeg as one fragmented MP4, remuxed
    // into a normal MP4.
    std::fs::create_dir_all(out_dir).with_context(|| format!("creating {}", out_dir.display()))?;
    let final_path = crate::win::unique_path(out_dir, &format!("Clip_{}", crate::win::file_timestamp()), "mp4");
    let part = std::path::absolute(final_path.with_extension("mp4.part"))?;
    let names: Vec<&str> = std::iter::once(crate::encode::ffmpeg::INIT_SEGMENT)
        .chain(segs.iter().map(|s| s.file.as_str()))
        .collect();
    let seconds_saved: f64 = segs.iter().map(|s| s.duration).sum();
    let from = segs[0].seq as f64 * seg_len;
    let (streams, tracks) = stream_args(session, from, from + seconds_saved);
    write_clip(&session.dir, &names, &part, app, &streams, index_room(seconds_saved + seg_len, session.fps, tracks))?;
    std::fs::rename(&part, &final_path).with_context(|| format!("finalizing {}", final_path.display()))?;

    let bytes = std::fs::metadata(&final_path).map(|m| m.len()).unwrap_or(0);
    Ok(ClipResult {
        path: final_path,
        seconds: seconds_saved,
        segments: segs.len(),
        bytes,
        took: started.elapsed(),
        warnings,
    })
}

/// The `-map` arguments of a file saved from `session` between stream
/// seconds `from` and `to`, and how many sound tracks it gets. With
/// separate tracks: the video, the mix, PC sound and voice, then only the
/// app tracks used in that time, each named after its app.
pub fn stream_args(session: &Session, from: f64, to: f64) -> (Vec<String>, usize) {
    let fixed = crate::audio::TRACK_NAMES.len();
    if session.audio_tracks <= fixed {
        return (vec!["-map".into(), "0".into()], session.audio_tracks);
    }
    let log = session.app_tracks.lock().map(|l| l.clone()).unwrap_or_default();
    let apps = crate::audio::mixer::app_tracks_in(&log, from, to);
    let mut a: Vec<String> = vec!["-map".into(), "0:v".into()];
    for i in 0..fixed {
        a.extend(["-map".into(), format!("0:a:{i}")]);
    }
    for (k, (track, name)) in apps.iter().enumerate() {
        let out = fixed + k;
        a.extend(["-map".into(), format!("0:a:{}", fixed + track)]);
        a.extend([format!("-metadata:s:a:{out}"), format!("title={name}")]);
        a.extend([format!("-metadata:s:a:{out}"), format!("handler_name={name}")]);
    }
    (a, fixed + apps.len())
}

/// How loud your voice and each app were over the last `seconds` of the
/// buffer (at most; less if it holds less), for the Sound tab's "Balance
/// for me". Needs separate tracks. Apps that shared a track in that time
/// (and "Other apps") aren't measured: their sound can't be told apart.
pub fn measure_sound(session: &Session, seconds: f64) -> Result<crate::app::ipc::SoundHeard> {
    use crate::app::ipc::{HeardApp, SoundHeard};
    use crate::audio::{APP_TRACKS, TRACK_NAMES};
    use crate::trimmer::waves;
    if session.audio_tracks <= TRACK_NAMES.len() {
        bail!("Turn on \"Keep your voice and each app on separate tracks\" first: Snag needs them to hear each one");
    }
    let seg_len = session.segment_seconds as f64;
    let pl = playlist::read(&session.dir)?;
    let want = (seconds / seg_len).ceil().max(1.0) as usize;
    let segs: Vec<_> = pl.segments.iter().rev().take(want.min(MAX_CONCAT_FILES - 1)).rev().cloned().collect();
    if segs.is_empty() {
        bail!("nothing recorded yet");
    }
    let heard: f64 = segs.iter().map(|s| s.duration).sum();
    let from = segs[0].seq as f64 * seg_len;
    let names: Vec<&str> = std::iter::once(crate::encode::ffmpeg::INIT_SEGMENT)
        .chain(segs.iter().map(|s| s.file.as_str()))
        .collect();
    let url = concat_url(&names).context("too many buffer files")?;
    // The microphone, then each app track one app had to itself.
    let mic = TRACK_NAMES.iter().position(|n| *n == "Microphone").unwrap_or(2);
    let log = session.app_tracks.lock().map(|l| l.clone()).unwrap_or_default();
    let mut apps: Vec<(usize, &crate::audio::mixer::AppTrackUse)> = Vec::new();
    for track in 0..APP_TRACKS - 1 {
        let uses: Vec<_> = log.iter().filter(|u| u.track == track && u.from <= from + heard && u.to >= from).collect();
        if let Some(first) = uses.first()
            && uses.iter().all(|u| u.exe == first.exe)
        {
            apps.push((TRACK_NAMES.len() + track, first));
        }
    }
    let streams: Vec<usize> = std::iter::once(mic).chain(apps.iter().map(|(i, _)| *i)).collect();
    let levels = waves::read_rms(&session.dir, std::ffi::OsStr::new(&url), &streams)?;
    let loud = |k: usize| levels.get(k).and_then(|l| waves::loudness(&[l]));
    Ok(SoundHeard {
        seconds: heard,
        mic: loud(0),
        apps: apps
            .iter()
            .enumerate()
            .map(|(k, (_, u))| HeardApp { exe: u.exe.clone(), name: u.name.clone(), loudness: loud(k + 1) })
            .collect(),
    })
}

/// ffmpeg arguments that tag a saved file: the app it came from (as the
/// title, which the clip library shows) and when it was made.
pub fn tag_args(app: Option<&str>) -> Vec<String> {
    let mut a = vec!["-metadata".to_string(), "creation_time=now".to_string()];
    if let Some(app) = app.map(str::trim).filter(|s| !s.is_empty()) {
        a.push("-metadata".into());
        a.push(format!("title={app}"));
    }
    a
}

/// Remuxes the buffer files `names` (in `dir`, `init.mp4` first) into the
/// clip `part`, writing it once (see the top of this file); if that fails,
/// the old way.
fn write_clip(dir: &Path, names: &[&str], part: &Path, app: Option<&str>, streams: &[String], room: u64) -> Result<()> {
    let one_pass = match concat_url(names) {
        Some(url) => remux(std::ffi::OsStr::new(&url), dir, part, app, streams, Index::Reserve(room)),
        None => remux_piped(dir, names, part, app, streams, room),
    };
    if let Err(e) = one_pass {
        log::warn!("saving the clip in one pass failed ({e:#}); joining the segments first");
        remux_joined(dir, names, part, app, streams)?;
    }
    Ok(())
}

/// Bytes to reserve at the start of a clip for its index: Snag's clips need
/// about 9 per video frame or audio packet (measured: 1.13 MB for 10 min of
/// 60 fps with 3 sound tracks); 24 to be safe, about 0.2 % of a clip. Too
/// little room fails the first try (then the old way saves it); too much
/// only leaves some empty space in the file.
fn index_room(seconds: f64, fps: u32, audio_tracks: usize) -> u64 {
    const PER_PACKET: f64 = 24.0;
    // AAC packets of 1024 samples per track.
    let audio_packets = audio_tracks as f64 * crate::audio::SAMPLE_RATE as f64 / 1024.0;
    let packets = seconds.max(1.0) * (fps.max(1) as f64 + audio_packets);
    (packets * PER_PACKET) as u64 + 64 * 1024
}

/// Where the remuxed file's index goes.
enum Index {
    /// Into this much room left at the start (the file is written once).
    Reserve(u64),
    /// At the end first, then moved to the start (the file is written twice).
    Faststart,
}

impl Index {
    fn args(&self) -> [String; 2] {
        match self {
            Index::Reserve(bytes) => ["-moov_size".into(), bytes.to_string()],
            Index::Faststart => ["-movflags".into(), "+faststart".into()],
        }
    }
}

/// Most files ffmpeg's `concat:` protocol may open at once: it opens every
/// part up front, and the C runtime allows 512 open files per process.
const MAX_CONCAT_FILES: usize = 400;

/// `concat:init.mp4|seg_000001.m4s|...`: ffmpeg reads the buffer files
/// (relative to the session folder) back to back as one file, which is the
/// fragmented MP4 we want, without a joined copy on disk. None when there
/// are too many files, or the command line would get too long.
fn concat_url(names: &[&str]) -> Option<String> {
    let url = format!("concat:{}", names.join("|"));
    (names.len() <= MAX_CONCAT_FILES && url.len() < 30_000 && !names.iter().any(|n| n.contains('|'))).then_some(url)
}

/// Longer clips: Snag reads the buffer files one after another and hands
/// them to ffmpeg through a pipe, so only one is open at a time and nothing
/// extra is written. (Measured: as fast per GB as `concat:` within 25 %.)
fn remux_piped(dir: &Path, names: &[&str], output: &Path, app: Option<&str>, streams: &[String], room: u64) -> Result<()> {
    let mut child = std::process::Command::new(crate::paths::ffmpeg_exe())
        .creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS)
        .current_dir(dir)
        .args(["-hide_banner", "-loglevel", "error", "-y", "-i", "pipe:0"])
        .args(streams)
        .args(["-c", "copy"])
        .args(tag_args(app))
        .args(Index::Reserve(room).args())
        .args(["-f", "mp4"])
        .arg(output)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("could not run ffmpeg for remux")?;
    // Read ffmpeg's messages alongside, so it can never block on them.
    let stderr = child.stderr.take();
    let messages = std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(mut s) = stderr {
            let _ = s.read_to_string(&mut text);
        }
        text
    });
    let mut stdin = child.stdin.take().context("no ffmpeg stdin")?;
    let fed = names.iter().try_for_each(|name| -> Result<()> {
        let bytes = std::fs::read(dir.join(name)).with_context(|| format!("reading buffer file {name}"))?;
        stdin.write_all(&bytes).context("ffmpeg stopped reading")
    });
    if fed.is_err() {
        // Closing the pipe would look like the end of the clip: a shorter
        // clip would be written. Stop ffmpeg first.
        let _ = child.kill();
    }
    drop(stdin);
    let status = child.wait().context("waiting for ffmpeg")?;
    let messages = messages.join().unwrap_or_default();
    let failed = match fed {
        Err(e) => Some(format!("{e:#} {}", messages.trim())),
        Ok(()) if !status.success() => Some(messages.trim().to_string()),
        Ok(()) => None,
    };
    if let Some(why) = failed {
        let _ = std::fs::remove_file(output);
        bail!("remux failed: {}", why.trim());
    }
    Ok(())
}

/// The fallback: byte-concatenate the files into one temp file next to the
/// buffer, then remux that the old way.
fn remux_joined(dir: &Path, names: &[&str], part: &Path, app: Option<&str>, streams: &[String]) -> Result<()> {
    let first = names.get(1).copied().unwrap_or("clip");
    let joined = dir.join(format!("clip_{}.tmp.mp4", first.trim_end_matches(".m4s")));
    let written = (|| -> Result<()> {
        let mut out = std::io::BufWriter::new(
            std::fs::File::create(&joined).with_context(|| format!("creating {}", joined.display()))?,
        );
        for name in names {
            let bytes = std::fs::read(dir.join(name)).with_context(|| format!("reading buffer file {name}"))?;
            out.write_all(&bytes)?;
        }
        out.flush()?;
        Ok(())
    })();
    let result = written.and_then(|()| remux(joined.as_os_str(), dir, part, app, streams, Index::Faststart));
    let _ = std::fs::remove_file(&joined);
    result
}

/// Remuxes `input` (a file, or an ffmpeg URL relative to `dir`) to `output`
/// (an absolute path).
fn remux(input: &std::ffi::OsStr, dir: &Path, output: &Path, app: Option<&str>, streams: &[String], index: Index) -> Result<()> {
    let out = std::process::Command::new(crate::paths::ffmpeg_exe())
        .creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS)
        .current_dir(dir)
        .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y", "-i"])
        .arg(input)
        .args(streams)
        .args(["-c", "copy"])
        .args(tag_args(app))
        .args(index.args())
        .args(["-f", "mp4"])
        .arg(output)
        .output()
        .context("could not run ffmpeg for remux")?;
    if !out.status.success() {
        let _ = std::fs::remove_file(output);
        bail!("remux failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{MAX_CONCAT_FILES, concat_url, index_room};

    #[test]
    fn concat_url_lists_the_buffer_files_in_order() {
        assert_eq!(concat_url(&["init.mp4", "seg_000007.m4s", "seg_000008.m4s"]).unwrap(), "concat:init.mp4|seg_000007.m4s|seg_000008.m4s");
        // A 15-minute buffer (the maximum) is too many files at once: the
        // caller pipes them to ffmpeg instead.
        let names: Vec<String> = (0..901).map(|i| format!("seg_{i:06}.m4s")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        assert!(concat_url(&names).is_none());
        assert!(concat_url(&names[..MAX_CONCAT_FILES]).is_some());
        assert!(concat_url(&["init.mp4", "a|b.m4s"]).is_none());
    }

    #[test]
    fn index_room_fits_the_index_with_little_to_spare() {
        // Measured: 10 min of 60 fps with 3 sound tracks needed 1 125 402
        // bytes of index. The room must hold that with a good margin...
        let ten_min = index_room(600.0, 60, 3);
        assert!(ten_min > 2 * 1_125_402, "{ten_min}");
        // ...and stay a small part of the clip (2 min at 10 Mbps = 150 MB).
        assert!(index_room(120.0, 60, 3) < 150_000_000 / 200);
        // More frames or sound tracks, more room; never nothing.
        assert!(index_room(600.0, 144, 3) > ten_min);
        assert!(index_room(600.0, 60, 9) > ten_min);
        assert!(index_room(600.0, 60, 0) < ten_min);
        assert!(index_room(0.0, 0, 0) > 0);
    }
}

/// Saving long clips (`--ignored`: needs ffmpeg, writes ~1 GB in %TEMP%).
#[cfg(test)]
mod long_clips {
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::time::Instant;

    use super::{concat_url, index_room, write_clip};

    fn map_all() -> Vec<String> {
        vec!["-map".into(), "0".into()]
    }

    /// A stand-in for the buffer: `seconds` 1 s fragmented-MP4 segments at
    /// 60 fps, ~13 Mbps (small noisy pictures, quick to make) and 3 AAC
    /// tracks, like Snag's.
    fn fake_buffer(dir: &Path, seconds: u32) -> Vec<String> {
        std::fs::create_dir_all(dir).unwrap();
        let ok = Command::new(crate::paths::ffmpeg_exe())
            .current_dir(dir)
            .args(["-hide_banner", "-loglevel", "error", "-y"])
            .args(["-f", "lavfi", "-i", "nullsrc=s=320x176:r=60,noise=alls=100:allf=t", "-f", "lavfi", "-i", "sine=440:r=48000"])
            .args(["-t", &seconds.to_string(), "-map", "0:v", "-map", "1:a", "-map", "1:a", "-map", "1:a"])
            .args(["-c:v", "libx264", "-preset", "ultrafast", "-bf", "0", "-g", "60", "-sc_threshold", "0", "-b:v", "13M"])
            .args(["-maxrate", "13M", "-bufsize", "13M", "-threads", "3", "-pix_fmt", "yuv420p", "-c:a", "aac", "-b:a", "160k"])
            .args(["-f", "hls", "-hls_time", "1", "-hls_segment_type", "fmp4", "-hls_fmp4_init_filename", "init.mp4"])
            .args(["-hls_list_size", "0", "-hls_flags", "independent_segments", "-hls_segment_filename", "seg_%06d.m4s", "buffer.m3u8"])
            .status()
            .unwrap()
            .success();
        assert!(ok, "making the test buffer failed");
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|n| n.ends_with(".m4s"))
            .collect();
        names.sort();
        names
    }

    /// Every packet of every stream: time, size, flags and a hash of its data.
    fn packets(path: &Path) -> String {
        let out = Command::new(crate::paths::ffprobe_exe())
            .args(["-v", "error", "-show_entries", "packet=stream_index,pts_time,dts_time,duration_time,size,flags,data_hash"])
            .args(["-show_data_hash", "md5", "-of", "csv"])
            .arg(path)
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    }

    /// The top-level boxes of an MP4: the index (`moov`) must come before
    /// the pictures and sound (`mdat`).
    fn index_first(path: &Path) -> bool {
        let data = std::fs::read(path).unwrap();
        let mut at = 0;
        while at + 8 <= data.len() {
            let size = u32::from_be_bytes(data[at..at + 4].try_into().unwrap()) as usize;
            match &data[at + 4..at + 8] {
                b"moov" => return true,
                b"mdat" => return false,
                _ => {}
            }
            assert!(size >= 8, "bad box at {at}");
            at += size;
        }
        false
    }

    #[test]
    #[ignore = "needs ffmpeg, makes a 15-minute test buffer; run with --ignored"]
    fn long_and_short_clips_are_written_once_and_whole() {
        let dir: PathBuf = std::env::temp_dir().join(format!("snag-long-clips-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let all = fake_buffer(&dir, 905);
        for seconds in [30usize, 399, 400, 600, 900] {
            let names: Vec<&str> = std::iter::once("init.mp4").chain(all[5..5 + seconds].iter().map(String::as_str)).collect();
            let piped = concat_url(&names).is_none();
            // The old way, for comparison: a joined copy, then +faststart.
            let old = dir.join(format!("old_{seconds}.mp4"));
            super::remux_joined(&dir, &names, &old, Some("Test Game"), &map_all()).unwrap();
            let new = dir.join(format!("new_{seconds}.mp4"));
            let t = Instant::now();
            write_clip(&dir, &names, &new, Some("Test Game"), &map_all(), index_room(seconds as f64 + 1.0, 60, 3)).unwrap();
            let took = t.elapsed();
            let (old_size, new_size) = (std::fs::metadata(&old).unwrap().len(), std::fs::metadata(&new).unwrap().len());
            println!(
                "{seconds:4} s ({}): {took:?}, {:.1} MB, {:+.2} % size",
                if piped { "pipe" } else { "concat" },
                new_size as f64 / 1e6,
                (new_size as f64 / old_size as f64 - 1.0) * 100.0
            );
            assert!(index_first(&new), "{seconds} s: index not at the front");
            assert!(new_size < old_size + old_size / 100, "{seconds} s: too much room left");
            assert_eq!(packets(&new), packets(&old), "{seconds} s: the clips differ");
            // Nothing left behind in the buffer folder.
            assert!(!std::fs::read_dir(&dir).unwrap().any(|e| e.unwrap().file_name().to_string_lossy().ends_with(".tmp.mp4")));
            let _ = std::fs::remove_file(old);
            let _ = std::fs::remove_file(new);
        }
        // Too little room: the old way still saves the clip.
        let names: Vec<&str> = std::iter::once("init.mp4").chain(all[5..65].iter().map(String::as_str)).collect();
        let out = dir.join("small_room.mp4");
        write_clip(&dir, &names, &out, None, &map_all(), 1000).unwrap();
        assert!(index_first(&out));
        // A buffer file gone mid-save (deleted by the encoder): an error,
        // never a shorter clip.
        let mut broken: Vec<&str> = std::iter::once("init.mp4").chain(all[5..605].iter().map(String::as_str)).collect();
        broken[300] = "seg_gone.m4s";
        let out = dir.join("broken.mp4");
        assert!(write_clip(&dir, &broken, &out, None, &map_all(), index_room(601.0, 60, 3)).is_err());
        assert!(!out.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
