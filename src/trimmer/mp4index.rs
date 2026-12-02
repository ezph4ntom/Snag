//! A video's frame times and keyframes, read from the MP4's index (the
//! `moov` box: about 1 MB for 10 minutes of a Snag clip) instead of having
//! ffprobe read every packet, which means reading the whole file (1.4 GB for
//! 10 minutes) each time a clip opens in the editor.
//!
//! Only plain MP4/MOV files with the usual layout: one video track, no
//! fragments, at most one edit that every frame falls inside. Anything else
//! is None, and the caller asks ffprobe as before. The times come out as
//! ffprobe prints them (`pts_time`, to the microsecond), so the editor sees
//! the same numbers either way (`matches_ffprobe` checks real files).

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// Largest index read (2 hours of 144 fps with 3 sound tracks is ~20 MB).
const MAX_INDEX: u64 = 256 << 20;

/// Each video frame's presentation time in seconds and whether it's a
/// keyframe, in file order: what ffprobe's `-select_streams v:0
/// -show_entries packet=pts_time,flags` lists.
pub fn video_packets(path: &Path) -> Option<Vec<(f64, bool)>> {
    parse(&read_moov(path)?)
}

/// The body of the file's `moov` box.
fn read_moov(path: &Path) -> Option<Vec<u8>> {
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let mut at = 0u64;
    while at + 8 <= len {
        f.seek(SeekFrom::Start(at)).ok()?;
        let mut h = [0u8; 16];
        f.read_exact(&mut h[..8]).ok()?;
        let (mut size, mut header) = (u32::from_be_bytes(h[..4].try_into().ok()?) as u64, 8);
        if size == 1 {
            f.read_exact(&mut h[8..]).ok()?;
            (size, header) = (u64::from_be_bytes(h[8..].try_into().ok()?), 16);
        } else if size == 0 {
            size = len - at;
        }
        if size < header || size > len - at {
            return None;
        }
        match &h[4..8] {
            b"moov" if size - header <= MAX_INDEX => {
                let mut body = vec![0; (size - header) as usize];
                f.read_exact(&mut body).ok()?;
                return Some(body);
            }
            // A fragmented file's frames are listed in its fragments.
            b"moov" | b"moof" => return None,
            _ => at += size,
        }
    }
    None
}

/// The boxes inside `data`, as (type, body). Stops at padding too short to
/// be a box.
fn children(mut data: &[u8]) -> Option<Vec<([u8; 4], &[u8])>> {
    let mut out = Vec::new();
    while data.len() >= 8 {
        let (mut size, mut header) = (u32::from_be_bytes(data[..4].try_into().ok()?) as u64, 8);
        let kind: [u8; 4] = data[4..8].try_into().ok()?;
        if size == 1 {
            (size, header) = (u64::from_be_bytes(data.get(8..16)?.try_into().ok()?), 16);
        } else if size == 0 {
            size = data.len() as u64;
        }
        if size < header as u64 || size > data.len() as u64 {
            return None;
        }
        out.push((kind, &data[header..size as usize]));
        data = &data[size as usize..];
    }
    Some(out)
}

fn find<'a>(boxes: &[([u8; 4], &'a [u8])], kind: &[u8; 4]) -> Option<&'a [u8]> {
    boxes.iter().find(|(k, _)| k == kind).map(|(_, b)| *b)
}

fn u32_at(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

fn u64_at(data: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(data.get(at..at + 8)?.try_into().ok()?))
}

/// A full box's table: its entry count and the entries after it, checked
/// to be all there.
fn table(body: &[u8], header: usize, entry: usize) -> Option<(usize, &[u8])> {
    let count = u32_at(body, header)? as usize;
    let entries = body.get(header + 4..)?;
    (entries.len() >= count.checked_mul(entry)?).then_some((count, entries))
}

/// `mvhd` / `mdhd`: the time scale (units per second).
fn time_scale(body: &[u8]) -> Option<u64> {
    let at = if body.first()? == &1 { 20 } else { 12 };
    Some(u32_at(body, at)? as u64).filter(|s| *s > 0)
}

fn parse(moov: &[u8]) -> Option<Vec<(f64, bool)>> {
    let top = children(moov)?;
    if find(&top, b"mvex").is_some() {
        return None; // fragmented
    }
    let movie_scale = time_scale(find(&top, b"mvhd")?)?;
    let mut videos = top.iter().filter(|(k, _)| k == b"trak").filter_map(|(_, trak)| {
        let trak = children(trak).unwrap_or_default();
        let mdia = children(find(&trak, b"mdia")?).unwrap_or_default();
        (find(&mdia, b"hdlr")?.get(8..12)? == b"vide").then_some((trak, mdia))
    });
    let (trak, mdia) = videos.next()?;
    if videos.next().is_some() {
        return None; // which one would ffprobe call v:0? Let it decide.
    }
    let scale = time_scale(find(&mdia, b"mdhd")?)?;
    let stbl = children(find(&children(find(&mdia, b"minf")?)?, b"stbl")?)?;
    if find(&stbl, b"stps").is_some() {
        return None; // partial keyframes: ffmpeg's own rules
    }
    let samples = match (find(&stbl, b"stsz"), find(&stbl, b"stz2")) {
        (Some(b), _) => u32_at(b, 8)?,
        (None, Some(b)) => u32_at(b, 8)?,
        _ => return None,
    } as usize;
    if samples == 0 || samples > 50_000_000 {
        return None;
    }

    // Decode times from the frame durations.
    let (n, e) = table(find(&stbl, b"stts")?, 4, 8)?;
    let mut pts: Vec<i64> = Vec::with_capacity(samples);
    let mut dts: i64 = 0;
    for i in 0..n {
        let (count, delta) = (u32_at(e, i * 8)? as usize, u32_at(e, i * 8 + 4)?);
        if delta > i32::MAX as u32 || pts.len() + count > samples {
            return None;
        }
        for _ in 0..count {
            pts.push(dts);
            dts += delta as i64;
        }
    }
    if pts.len() != samples {
        return None;
    }
    // Presentation time = decode time + offset (B-frames).
    if let Some(ctts) = find(&stbl, b"ctts") {
        let (n, e) = table(ctts, 4, 8)?;
        let mut i = 0;
        for k in 0..n {
            let (count, offset) = (u32_at(e, k * 8)? as usize, u32_at(e, k * 8 + 4)? as i32);
            if offset < 0 || i + count > samples {
                return None; // negative offsets: ffmpeg shifts decode times
            }
            for p in &mut pts[i..i + count] {
                *p += offset as i64;
            }
            i += count;
        }
        if i != samples {
            return None;
        }
    }

    // The edit list: where the track starts on the timeline. Supported: an
    // optional empty edit (a delay), then one edit at normal speed that every
    // frame falls inside (nothing cut off, nothing to drop).
    let mut shift: i64 = 0;
    if let Some(edts) = find(&trak, b"edts") {
        let elst = find(&children(edts)?, b"elst")?;
        let v1 = elst.first()? == &1;
        let size = if v1 { 20 } else { 12 };
        let (n, e) = table(elst, 4, size)?;
        let mut delay: i64 = 0;
        let mut edit = None;
        for k in 0..n {
            let at = k * size;
            let (duration, media_time, rate) = if v1 {
                (u64_at(e, at)?, u64_at(e, at + 8)? as i64, u32_at(e, at + 16)?)
            } else {
                (u32_at(e, at)? as u64, u32_at(e, at + 4)? as i32 as i64, u32_at(e, at + 8)?)
            };
            match (media_time, &edit) {
                (-1, None) if delay == 0 => delay = i64::try_from(duration).ok()?,
                (m, None) if m >= 0 && rate == 0x0001_0000 && duration > 0 => edit = Some((m, duration)),
                _ => return None,
            }
        }
        let (media_time, duration) = edit?;
        // The edit's length is in the movie's time scale.
        let end = media_time.checked_add(i64::try_from(duration as u128 * scale as u128 / movie_scale as u128).ok()?)?;
        if pts.iter().any(|p| *p < media_time || *p >= end) {
            return None;
        }
        let delay = i64::try_from((delay as u128 * scale as u128 + movie_scale as u128 / 2) / movie_scale as u128).ok()?;
        shift = delay - media_time;
    }

    let keyframes = match find(&stbl, b"stss") {
        Some(stss) => {
            let (n, e) = table(stss, 4, 4)?;
            if n == 0 {
                return None; // ffmpeg then looks at the pictures themselves
            }
            let mut key = vec![false; samples];
            for k in 0..n {
                *key.get_mut((u32_at(e, k * 4)? as usize).checked_sub(1)?)? = true;
            }
            key
        }
        None => vec![true; samples],
    };

    // As ffprobe prints them: seconds with six decimals.
    let unit = 1.0 / scale as f64;
    Some(
        pts.iter()
            .zip(keyframes)
            .map(|(p, k)| (format!("{:.6}", (p + shift) as f64 * unit).parse().unwrap_or(0.0), k))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::parse;

    fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut b = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        b.extend_from_slice(kind);
        b.extend_from_slice(body);
        b
    }

    /// A full box: version 0, no flags, then `words`.
    fn full(kind: &[u8; 4], words: &[u32]) -> Vec<u8> {
        let body: Vec<u8> = std::iter::once(0u32).chain(words.iter().copied()).flat_map(u32::to_be_bytes).collect();
        bx(kind, &body)
    }

    fn table(kind: &[u8; 4], rows: &[&[u32]]) -> Vec<u8> {
        let mut words = vec![rows.len() as u32];
        words.extend(rows.iter().flat_map(|r| r.iter().copied()));
        full(kind, &words)
    }

    /// A movie (time scale 1000) with one track of `handler` at 15360 units
    /// a second (ffmpeg's usual for 60 fps), with these sample tables.
    fn track(handler: &[u8; 4], stbl: &[Vec<u8>], edts: Option<Vec<u8>>) -> Vec<u8> {
        let mdhd = full(b"mdhd", &[0, 0, 15360, 0, 0]);
        let hdlr = full(b"hdlr", &[0, u32::from_be_bytes(*handler), 0, 0, 0]);
        let minf = bx(b"minf", &bx(b"stbl", &stbl.concat()));
        let mdia = bx(b"mdia", &[mdhd, hdlr, minf].concat());
        let mut trak = Vec::new();
        if let Some(e) = edts {
            trak.extend(bx(b"edts", &e));
        }
        trak.extend(mdia);
        bx(b"trak", &trak)
    }

    fn movie(traks: &[Vec<u8>]) -> Vec<u8> {
        [full(b"mvhd", &[0, 0, 1000, 0]), traks.concat()].concat()
    }

    /// Four frames of 256 units (1/60 s), keyframes 1 and 3.
    fn frames() -> Vec<Vec<u8>> {
        vec![table(b"stts", &[&[4, 256]]), full(b"stsz", &[0, 4]), table(b"stss", &[&[1], &[3]])]
    }

    #[test]
    fn reads_times_and_keyframes() {
        let got = parse(&movie(&[track(b"soun", &frames(), None), track(b"vide", &frames(), None)])).unwrap();
        assert_eq!(got, [(0.0, true), (0.016667, false), (0.033333, true), (0.05, false)]);
        // No keyframe table: every frame is one.
        let all_key = [table(b"stts", &[&[2, 256]]), full(b"stsz", &[0, 2])];
        assert_eq!(parse(&movie(&[track(b"vide", &all_key, None)])).unwrap(), [(0.0, true), (0.016667, true)]);
    }

    #[test]
    fn follows_the_edit_list_and_frame_offsets() {
        // Starts 0.5 s late (empty edit of 500 ms), shown from unit 512 on,
        // with B-frame style offsets.
        let mut stbl = frames();
        stbl.push(table(b"ctts", &[&[1, 512], &[1, 1024], &[2, 512]]));
        let elst = table(b"elst", &[&[500, u32::MAX, 0x0001_0000], &[1000, 512, 0x0001_0000]]);
        let got = parse(&movie(&[track(b"vide", &stbl, Some(elst))])).unwrap();
        let t: Vec<f64> = got.iter().map(|p| p.0).collect();
        // pts 512, 1280, 1024, 1280 -> minus 512, plus 7680 (0.5 s).
        assert_eq!(t, [0.5, 0.55, 0.533333, 0.55]);
    }

    #[test]
    fn leaves_unusual_files_to_ffprobe() {
        let v = || track(b"vide", &frames(), None);
        // Fragmented, two video tracks, no video.
        assert!(parse(&[movie(&[v()]), bx(b"mvex", &[])].concat()).is_none());
        assert!(parse(&movie(&[v(), v()])).is_none());
        assert!(parse(&movie(&[track(b"soun", &frames(), None)])).is_none());
        // Frames outside the edit (ffmpeg would drop or hide them).
        let elst = table(b"elst", &[&[10, 512, 0x0001_0000]]);
        assert!(parse(&movie(&[track(b"vide", &frames(), Some(elst))])).is_none());
        // Tables that don't add up.
        let short = [table(b"stts", &[&[3, 256]]), full(b"stsz", &[0, 4])];
        assert!(parse(&movie(&[track(b"vide", &short, None)])).is_none());
        let mut negative = frames();
        negative.push(table(b"ctts", &[&[4, (-256i32) as u32]]));
        assert!(parse(&movie(&[track(b"vide", &negative, None)])).is_none());
        // Cut off in the middle.
        let m = movie(&[v()]);
        assert!(parse(&m[..m.len() - 10]).is_none());
    }
}

/// Compares with ffprobe on real files (`--ignored`: needs ffmpeg).
#[cfg(test)]
mod matches_ffprobe {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use super::video_packets;

    /// ffprobe's list, read the way `trimmer::probe` reads it.
    fn ffprobe(path: &Path) -> Vec<(f64, bool)> {
        let out = Command::new(crate::paths::ffprobe_exe())
            .args(["-v", "error", "-select_streams", "v:0", "-show_entries", "packet=pts_time,flags", "-of", "json"])
            .arg(path)
            .output()
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        json["packets"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|p| Some((p["pts_time"].as_str()?.parse().ok()?, p["flags"].as_str().unwrap_or("").contains('K'))))
            .collect()
    }

    fn ffmpeg(dir: &Path, args: &[&str]) {
        let ok = Command::new(crate::paths::ffmpeg_exe())
            .current_dir(dir)
            .args(["-hide_banner", "-loglevel", "error", "-y"])
            .args(args)
            .status()
            .unwrap()
            .success();
        assert!(ok, "ffmpeg {args:?}");
    }

    /// Checks one file: Some(true) same as ffprobe, Some(false) different,
    /// None when it's left to ffprobe.
    fn check(path: &Path) -> Option<bool> {
        let ours = video_packets(path)?;
        let theirs = ffprobe(path);
        if ours != theirs {
            let first = ours.iter().zip(&theirs).position(|(a, b)| a != b);
            println!("  DIFFERENT {}: {} vs {} packets, first difference at {first:?}", path.display(), ours.len(), theirs.len());
            if let Some(i) = first {
                println!("    ours {:?} ffprobe {:?}", &ours[i..(i + 3).min(ours.len())], &theirs[i..(i + 3).min(theirs.len())]);
            }
        }
        Some(ours == theirs)
    }

    #[test]
    #[ignore = "needs ffmpeg; run with --ignored"]
    fn made_by_ffmpeg() {
        let dir: PathBuf = std::env::temp_dir().join(format!("snag-mp4index-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = ["-f", "lavfi", "-i", "testsrc2=s=320x180:r=60", "-f", "lavfi", "-i", "sine=440:r=48000", "-t", "8"];
        let three = ["-map", "0:v", "-map", "1:a", "-map", "1:a", "-map", "1:a"];
        let make = |name: &str, extra: &[&str]| {
            let mut a: Vec<&str> = src.to_vec();
            a.extend_from_slice(extra);
            a.push(name);
            ffmpeg(&dir, &a);
        };
        let x264 = ["-c:v", "libx264", "-preset", "ultrafast", "-g", "60", "-pix_fmt", "yuv420p", "-c:a", "aac"];
        // Like Snag's clips: no B-frames, index at the front.
        make("snag.mp4", &[&three[..], &x264[..], &["-bf", "0", "-movflags", "+faststart"][..]].concat());
        make("room.mp4", &[&three[..], &x264[..], &["-bf", "0", "-moov_size", "200000"][..]].concat());
        // Index at the end, B-frames, HEVC, 30 fps, odd frame rate.
        make("end.mp4", &[&three[..], &x264[..], &["-bf", "0"][..]].concat());
        make("bframes.mp4", &[&x264[..], &["-preset", "medium", "-bf", "3"][..]].concat());
        make("hevc.mp4", &["-c:v", "libx265", "-preset", "ultrafast", "-x265-params", "log-level=none", "-tag:v", "hvc1", "-c:a", "aac"]);
        make("ntsc.mp4", &[&x264[..], &["-r", "30000/1001"][..]].concat());
        // Not plain MP4: left to ffprobe.
        make("frag.mp4", &[&x264[..], &["-movflags", "frag_keyframe+empty_moov"][..]].concat());
        make("clip.mkv", &x264);
        // The editor's exports: cut without re-encoding (edit lists), and
        // joined with the concat demuxer.
        ffmpeg(&dir, &["-ss", "2.5", "-i", "bframes.mp4", "-t", "3", "-map", "0", "-c", "copy", "-movflags", "+faststart", "cut.mp4"]);
        ffmpeg(&dir, &["-ss", "2.5", "-i", "snag.mp4", "-t", "3", "-map", "0", "-c", "copy", "-movflags", "+faststart", "cut_snag.mp4"]);
        std::fs::write(dir.join("list.txt"), "file 'snag.mp4'\noutpoint 3\nfile 'snag.mp4'\ninpoint 5\n").unwrap();
        ffmpeg(&dir, &["-f", "concat", "-safe", "0", "-i", "list.txt", "-map", "0", "-c", "copy", "-movflags", "+faststart", "joined.mp4"]);

        let mut same = 0;
        for (name, plain) in [
            ("snag.mp4", true),
            ("room.mp4", true),
            ("end.mp4", true),
            ("bframes.mp4", false),
            ("hevc.mp4", false),
            ("ntsc.mp4", true),
            ("frag.mp4", false),
            ("clip.mkv", false),
            ("cut.mp4", false),
            ("cut_snag.mp4", false),
            ("joined.mp4", false),
        ] {
            let result = check(&dir.join(name));
            println!("{name}: {}", match result {
                Some(true) => "same as ffprobe",
                Some(false) => "DIFFERENT",
                None => "left to ffprobe",
            });
            assert_ne!(result, Some(false), "{name}");
            // Snag's own kind of file must be read from the index.
            if plain {
                assert_eq!(result, Some(true), "{name} should be read from its index");
            }
            same += usize::from(result == Some(true));
        }
        assert!(same >= 4);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Every video in `SNAG_INDEX_CHECK_DIR` (read only): never different
    /// from ffprobe.
    #[test]
    #[ignore = "reads every video in SNAG_INDEX_CHECK_DIR; run with --ignored"]
    fn files_in_a_folder() {
        let Ok(dir) = std::env::var("SNAG_INDEX_CHECK_DIR") else {
            println!("set SNAG_INDEX_CHECK_DIR");
            return;
        };
        let (mut same, mut left, mut different) = (0, 0, 0);
        let mut files: Vec<PathBuf> = std::fs::read_dir(dir).unwrap().filter_map(|e| Some(e.ok()?.path())).collect();
        files.sort();
        for path in files.iter().filter(|p| p.extension().is_some_and(|x| ["mp4", "mov", "m4v", "mkv"].iter().any(|v| x.eq_ignore_ascii_case(v)))) {
            match check(path) {
                Some(true) => same += 1,
                Some(false) => different += 1,
                None => {
                    left += 1;
                    println!("  left to ffprobe: {}", path.file_name().unwrap().to_string_lossy());
                }
            }
        }
        println!("{same} same as ffprobe, {left} left to ffprobe, {different} different");
        assert_eq!(different, 0);
    }
}
