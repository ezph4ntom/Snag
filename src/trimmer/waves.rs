//! The loudness of each of a clip's sound tracks over time, for the
//! editor's track rows (the microphone, each app).
//!
//! A worker thread runs one ffmpeg over the clip: every audio track is
//! mixed down to mono at a low sample rate and all of them come back
//! side by side, one channel per track. Each 10 ms keeps its loudest moment,
//! as a level from 0 (silence, or quieter than [`FLOOR_DB`]) to 255 (full
//! scale), on a decibel scale so quiet voices still show, and its average
//! loudness (RMS) on the same scale, for "Balance sound" ([`loudness`]).
//! The levels arrive as they're read, so the rows fill in from the left;
//! afterwards nothing runs.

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
    /// One list of levels per track: the loudest moment of each 10 ms.
    levels: Mutex<Vec<Vec<u8>>>,
    /// The same for the average loudness (RMS) of each 10 ms.
    rms: Mutex<Vec<Vec<u8>>>,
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

/// A level back in dB of full scale (None: silence).
pub fn db_of(level: u8) -> Option<f32> {
    (level > 0).then(|| FLOOR_DB + f32::from(level) / 255.0 * -FLOOR_DB)
}

/// How loud a track is over `parts` (pieces of its RMS levels, one per
/// kept part of the edit), in dB of full scale, the way loudness meters
/// judge it (EBU R128's gating): 400 ms blocks, blocks quieter than -50 dB
/// left out (pauses, background hiss), then blocks more than 10 dB under
/// the average of the rest left out too (so a voice is judged by its
/// talking, not by the gaps between words). None: nothing loud enough.
pub fn loudness(parts: &[&[u8]]) -> Option<f32> {
    const BLOCK: usize = PER_SECOND as usize * 4 / 10;
    let power = |level: u8| db_of(level).map_or(0.0, |db| 10f64.powf(f64::from(db) / 10.0));
    let blocks: Vec<f64> = parts
        .iter()
        .flat_map(|part| part.chunks(BLOCK))
        .filter(|b| b.len() >= BLOCK / 4)
        .map(|b| b.iter().map(|l| power(*l)).sum::<f64>() / b.len() as f64)
        .filter(|e| *e > 1e-5) // -50 dB
        .collect();
    let mean = |v: &mut dyn Iterator<Item = f64>| {
        let (sum, n) = v.fold((0.0, 0usize), |(s, n), e| (s + e, n + 1));
        (n > 0).then(|| sum / n as f64)
    };
    let first = mean(&mut blocks.iter().copied())?;
    let kept = mean(&mut blocks.iter().copied().filter(|e| *e > first / 10.0))?;
    Some((10.0 * kept.log10()) as f32)
}

/// How far under the loudest track a track counts as background (a game
/// turned way down, music far off): it's left as it is. Bringing it up to
/// the others (or them down to it) makes the clip sound wrong: a game
/// recorded 23 dB under the voice once came out at 200 % with the voice
/// at 15 %.
pub const BACKGROUND_DB: f32 = 15.0;

/// How much to turn each track up or down (a factor) so tracks of
/// loudness `loud` (dB as heard, as [`loudness`] gives; None = no sound,
/// left alone) end up at one level: the average of the main tracks,
/// lowered (by up to 6 dB) when one of them can't be turned up that far
/// (`room`: how far each may go up, as a factor). Background tracks (more
/// than [`BACKGROUND_DB`] under the loudest) are left alone too.
pub fn balance(loud: &[Option<f32>], room: &[f32]) -> Vec<Option<f32>> {
    let room = |i: usize| room.get(i).copied().unwrap_or(1.0).max(1.0);
    let Some(loudest) = loud.iter().flatten().copied().reduce(f32::max) else {
        return vec![None; loud.len()];
    };
    let main_track = |l: f32| l >= loudest - BACKGROUND_DB;
    let main: Vec<(usize, f32)> = loud.iter().enumerate().filter_map(|(i, l)| l.filter(|l| main_track(*l)).map(|l| (i, l))).collect();
    let mean = main.iter().map(|(_, l)| l).sum::<f32>() / main.len() as f32;
    let reach = main.iter().map(|(i, l)| l + 20.0 * room(*i).log10()).fold(f32::INFINITY, f32::min);
    let target = reach.clamp(mean - 6.0, mean);
    loud.iter()
        .enumerate()
        .map(|(i, l)| l.filter(|l| main_track(*l)).map(|l| 10f32.powf((target - l) / 20.0).min(room(i))))
        .collect()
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

    /// Already read, with these RMS levels.
    #[cfg(test)]
    pub fn with_levels(rms: Vec<Vec<u8>>) -> Waves {
        let shared = Arc::new(Shared::default());
        *shared.rms.lock().unwrap() = rms;
        Waves { shared, thread: None }
    }

    /// Runs `f` with the average loudness (RMS) levels so far.
    pub fn with_rms<R>(&self, f: impl FnOnce(&[Vec<u8>]) -> R) -> R {
        f(&self.shared.rms.lock().unwrap_or_else(|e| e.into_inner()))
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
    filter_of(&(0..tracks).collect::<Vec<_>>())
}

/// The same for the audio tracks `streams` (their numbers among the
/// file's audio tracks), in that order.
fn filter_of(streams: &[usize]) -> String {
    let mut f: String = streams
        .iter()
        .enumerate()
        .map(|(k, i)| format!("[0:a:{i}]aresample={RATE},aformat=sample_fmts=s16:channel_layouts=mono[a{k}];"))
        .collect();
    if streams.len() == 1 {
        f.push_str("[a0]anull[out]");
    } else {
        f.extend((0..streams.len()).map(|k| format!("[a{k}]")));
        f.push_str(&format!("amerge=inputs={}[out]", streams.len()));
    }
    f
}

/// The average loudness (RMS) levels, one per 10 ms, of the audio tracks
/// `streams` of `input` (ffmpeg run in `cwd`, so `input` may be a
/// `concat:` list of files there), read all at once. For the Sound tab's
/// "Balance for me", over the replay buffer.
pub fn read_rms(cwd: &std::path::Path, input: &std::ffi::OsStr, streams: &[usize]) -> Result<Vec<Vec<u8>>> {
    let tracks = streams.len();
    if tracks == 0 {
        return Ok(Vec::new());
    }
    let mut cmd = Command::new(crate::paths::ffmpeg_exe());
    cmd.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS)
        .current_dir(cwd)
        .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-threads", "1", "-i"])
        .arg(input)
        .args(["-filter_complex", &filter_of(streams), "-map", "[out]", "-f", "s16le", "-acodec", "pcm_s16le", "pipe:1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = KillOnDrop(cmd.spawn().context("could not start ffmpeg")?);
    let mut pcm = Vec::new();
    child.0.stdout.take().context("no ffmpeg stdout")?.read_to_end(&mut pcm)?;
    let status = child.0.wait()?;
    anyhow::ensure!(status.success() || !pcm.is_empty(), "ffmpeg couldn't read the sound ({status})");
    Ok(rms_levels(&pcm, tracks))
}

/// RMS levels per 10 ms of `tracks` interleaved s16 mono tracks.
fn rms_levels(pcm: &[u8], tracks: usize) -> Vec<Vec<u8>> {
    let mut out = vec![Vec::new(); tracks];
    for block in pcm.chunks(tracks * 2 * PER_LEVEL) {
        let frames = block.len() / (tracks * 2);
        if frames == 0 {
            break;
        }
        let mut squares = vec![0f64; tracks];
        for sample in block.chunks_exact(tracks * 2) {
            for (t, pair) in sample.as_chunks::<2>().0.iter().enumerate() {
                let v = f64::from(i16::from_le_bytes(*pair));
                squares[t] += v * v;
            }
        }
        for (t, sq) in squares.iter().enumerate() {
            out[t].push(level_of(((sq / frames as f64).sqrt() / 32768.0) as f32));
        }
    }
    out
}

fn read(probe: &ClipProbe, shared: &Shared, wake: &dyn Fn()) -> Result<()> {
    let tracks = probe.audio_tracks;
    if tracks == 0 {
        return Ok(());
    }
    *shared.levels.lock().unwrap_or_else(|e| e.into_inner()) = vec![Vec::new(); tracks];
    *shared.rms.lock().unwrap_or_else(|e| e.into_inner()) = vec![Vec::new(); tracks];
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
    let mut squares = vec![0f64; tracks];
    let mut in_level = 0;
    let rms_of = |sum: f64, n: usize| level_of(((sum / n.max(1) as f64).sqrt() / 32768.0) as f32);
    loop {
        if shared.stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        let n = out.read(&mut buf[have..])?;
        let end = n == 0;
        have += n;
        let whole = have / frame * frame;
        let mut new: Vec<Vec<u8>> = vec![Vec::new(); tracks];
        let mut new_rms: Vec<Vec<u8>> = vec![Vec::new(); tracks];
        for sample in buf[..whole].chunks_exact(frame) {
            for (t, pair) in sample.as_chunks::<2>().0.iter().enumerate() {
                let v = i32::from(i16::from_le_bytes(*pair)).abs();
                peaks[t] = peaks[t].max(v);
                squares[t] += f64::from(v) * f64::from(v);
            }
            in_level += 1;
            if in_level == PER_LEVEL {
                for (t, p) in peaks.iter_mut().enumerate() {
                    new[t].push(level_of(*p as f32 / 32768.0));
                    new_rms[t].push(rms_of(squares[t], in_level));
                    *p = 0;
                    squares[t] = 0.0;
                }
                in_level = 0;
            }
        }
        buf.copy_within(whole..have, 0);
        have -= whole;
        if end && in_level > 0 {
            for (t, p) in peaks.iter().enumerate() {
                new[t].push(level_of(*p as f32 / 32768.0));
                new_rms[t].push(rms_of(squares[t], in_level));
            }
        }
        if new.first().is_some_and(|v| !v.is_empty()) {
            let mut levels = shared.levels.lock().unwrap_or_else(|e| e.into_inner());
            for (all, more) in levels.iter_mut().zip(new) {
                all.extend(more);
            }
            drop(levels);
            let mut rms = shared.rms.lock().unwrap_or_else(|e| e.into_inner());
            for (all, more) in rms.iter_mut().zip(new_rms) {
                all.extend(more);
            }
            drop(rms);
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
    fn loudness_is_judged_while_there_is_sound() {
        // -20 dB steady for 2 s.
        let level = |db: f32| ((db - FLOOR_DB) / -FLOOR_DB * 255.0).round() as u8;
        let steady = vec![level(-20.0); 200];
        let l = loudness(&[&steady]).unwrap();
        assert!((l + 20.0).abs() < 0.2, "{l}");
        // The same voice with long pauses (and hiss in them) between
        // words: still about -20 dB, not dragged down by the pauses.
        let mut talk = Vec::new();
        for _ in 0..5 {
            talk.extend(vec![level(-20.0); 80]);
            talk.extend(vec![level(-58.0); 120]);
        }
        let l = loudness(&[&talk]).unwrap();
        assert!((l + 20.0).abs() < 1.5, "{l}");
        // Only hiss or silence: nothing to judge.
        assert_eq!(loudness(&[&vec![level(-58.0); 300]]), None);
        assert_eq!(loudness(&[&vec![0u8; 300]]), None);
        assert_eq!(loudness(&[]), None);
        // Parts add up: a loud part and a quiet one land in between.
        let loud = vec![level(-10.0); 100];
        let quiet = vec![level(-16.0); 100];
        let both = loudness(&[&loud, &quiet]).unwrap();
        assert!(both > -16.0 && both < -10.0, "{both}");
        assert_eq!(db_of(0), None);
        assert!((db_of(255).unwrap()).abs() < 1e-6);
    }

    #[test]
    fn balance_brings_tracks_to_one_level() {
        let db = |g: Option<f32>| 20.0 * g.unwrap().log10();
        let two = [2.0; 4];
        // Voice -26, game -14, music -20: all to the average, -20 dB.
        let g = balance(&[Some(-26.0), Some(-14.0), Some(-20.0), None], &two);
        assert!((db(g[0]) - 6.0).abs() < 0.1, "{g:?}");
        assert!((db(g[1]) + 6.0).abs() < 0.1, "{g:?}");
        assert!((g[2].unwrap() - 1.0).abs() < 1e-4, "{g:?}");
        // A silent track is left alone.
        assert_eq!(g[3], None);
        // Main tracks 8 dB apart: they meet exactly.
        let g = balance(&[Some(-24.0), Some(-16.0)], &two);
        assert!(((-24.0 + db(g[0])) - (-16.0 + db(g[1]))).abs() < 0.1, "{g:?}");
        // One 12 dB under can only go up 6 dB (x2): the level is lowered to
        // meet it, by no more than 6 dB.
        let g = balance(&[Some(-22.0), Some(-10.0)], &two);
        assert!((g[0].unwrap() - 2.0).abs() < 0.01, "{g:?}");
        assert!(((-10.0 + db(g[1])) + 16.0).abs() < 0.1, "{g:?}");
        // Less room (a source already at 130 % of 200 %): it goes up less,
        // and the others come down to meet it.
        let g = balance(&[Some(-20.0), Some(-32.0)], &[2.0, 2.0 / 1.3]);
        assert!((g[1].unwrap() - 2.0 / 1.3).abs() < 1e-4, "{g:?}");
        assert!(((-20.0 + db(g[0])) - (-32.0 + db(g[1]))).abs() < 0.1, "{g:?}");
        // A real clip (Deadlock recorded very quietly, pausing when
        // alt-tabbed): voice -24.9, game -47.7, Discord -38.6. The game is
        // background and stays as it is (it used to go to 200 % and the
        // voice to 15 %); voice and Discord meet.
        let g = balance(&[Some(-24.9), Some(-47.7), Some(-38.6)], &two);
        assert!(g[1].is_none() && (g[2].unwrap() - 2.0).abs() < 1e-4, "{g:?}");
        assert!(((-24.9 + db(g[0])) - (-38.6 + 6.02)).abs() < 0.2, "{g:?}");
        // Nothing with sound: nothing changes.
        assert_eq!(balance(&[None, None], &two), [None, None]);
        assert!(balance(&[], &two).is_empty());
    }

    #[test]
    fn rms_levels_come_per_10_ms_per_track() {
        // Two tracks, 25 ms: a steady half-scale tone on the first, silence
        // on the second.
        let mut pcm = Vec::new();
        for _ in 0..200 {
            pcm.extend(16384i16.to_le_bytes());
            pcm.extend(0i16.to_le_bytes());
        }
        let l = rms_levels(&pcm, 2);
        assert_eq!((l[0].len(), l[1].len()), (3, 3));
        assert!((db_of(l[0][0]).unwrap() + 6.02).abs() < 0.3, "{:?}", db_of(l[0][0]));
        assert_eq!(l[1], [0, 0, 0]);
        assert_eq!(filter_of(&[2, 4]), "[0:a:2]aresample=8000,aformat=sample_fmts=s16:channel_layouts=mono[a0];[0:a:4]aresample=8000,aformat=sample_fmts=s16:channel_layouts=mono[a1];[a0][a1]amerge=inputs=2[out]");
    }

    #[test]
    fn tracks_are_put_side_by_side() {
        assert_eq!(filter(1), format!("[0:a:0]aresample={RATE},aformat=sample_fmts=s16:channel_layouts=mono[a0];[a0]anull[out]"));
        let f = filter(3);
        assert!(f.contains("[0:a:2]aresample") && f.ends_with("[a0][a1][a2]amerge=inputs=3[out]"), "{f}");
    }
}
