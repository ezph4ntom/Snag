//! The clip editor (opened from the Clips tab; it takes the whole window).
//! Its title bar: "Library" (back), the clip's name (click to rename the
//! file) and the two save buttons, always in the same place: Save as new +
//! Overwrite for one piece, Save individual + Save in one clip for several.
//! Under the video: the time, play, skip back / forward, the preview's
//! volume, full screen. Then the tools (undo, redo, split, start here, end
//! here, remove, the pieces, Fast | Precise, Add clip), the time marks (click
//! or drag there to move the playhead), the clip's pictures with the
//! selected piece's two handles (drag them to trim: the video follows), and
//! a row per sound track with its volume in the saved clip and a picture of
//! its sound.
//!
//! An edit starts as the whole clip you opened; Split cuts the selected
//! piece at the playhead, Remove drops a piece (split twice and remove the
//! middle to cut a part out), "Add clip" puts another clip after the others,
//! and the arrows beside the pieces change the order. Play runs through the
//! pieces in order. Saving writes one clip with every piece, or each piece as
//! its own file (fast/lossless or precise: see `trimmer`).
//!
//! Keyboard: Space play/pause · ←/→ one frame · Shift+←/→ one second ·
//! I / O set start / end at the playhead · S split · Delete remove the
//! piece · Home / End jump to the piece's start / end · Ctrl+Z undo ·
//! Ctrl+Y (or Ctrl+Shift+Z) redo · F full screen. A click on the video
//! plays or pauses; a double-click goes full screen.
//!
//! Full screen (the button under the video, F, or a double-click on the
//! video): the window covers the screen with just the video and a player
//! bar (seek bar over the whole edit, play, time, volume, exit) that fades
//! out while playing and the mouse is still. There: Space play/pause · ←/→
//! 5 s · ↑/↓ volume · M mute · Home back to the start · Esc, F, the mouse's
//! back button or a double-click to leave. A click on the video plays/pauses.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, CursorIcon, Key, Pos2, Rect, RichText, Sense, Stroke, TextureHandle, TextureOptions, pos2, vec2};

use super::library_tab::LibraryTab;
use super::{Shared, dim};
use crate::config::Settings;
use crate::themes::{Colors, Theme};
use crate::trimmer::audio::AudioPlayer;
use crate::trimmer::filmstrip::Filmstrip;
use crate::trimmer::player::{Decoder, Frame, decode_size, preview_size};
use crate::trimmer::waves::Waves;
use crate::trimmer::{ClipProbe, EditJob, Mix, Output, Piece, TrimJob, TrimMode, export, fast_join_problem, probe, trim};

/// Memory for recently decoded preview frames (kept for instant stepping
/// back): about 48 MB, i.e. ~6 frames at 1080p, ~24 at 960x540.
const CACHE_BYTES: usize = 48 * 1024 * 1024;

/// Smooth when the full-resolution frame is drawn smaller than it is
/// (mipmaps avoid the shimmer plain down-scaling gives).
const PREVIEW_FILTER: TextureOptions = TextureOptions::LINEAR.with_mipmap_mode(Some(egui::TextureFilter::Linear));

/// Clips whose timeline pictures are kept (about 3 MB each).
const MAX_STRIPS: usize = 6;

/// A clip's timeline pictures.
struct Strip {
    probe: Arc<ClipProbe>,
    film: Filmstrip,
    /// (frame, picture), in order.
    thumbs: Vec<(usize, TextureHandle)>,
}

impl Strip {
    /// The picture nearest to `frame`.
    fn near(&self, frame: usize) -> Option<&TextureHandle> {
        self.thumbs.iter().min_by_key(|(f, _)| f.abs_diff(frame)).map(|(_, t)| t)
    }
}

/// Edits kept for Ctrl+Z.
const UNDO_LIMIT: usize = 200;

/// A volume changed again this soon belongs to the same undo step (the
/// first click of a double-click moves the slider, the second resets it).
const VOLUME_STEP: Duration = Duration::from_millis(500);

/// The edit at one moment, for undo/redo.
#[derive(Clone)]
struct Snapshot {
    pieces: Vec<Piece>,
    sel: usize,
    playhead: usize,
    mix: Mix,
}

/// The same pieces (same clips, same frames), in the same order.
fn same_pieces(a: &[Piece], b: &[Piece]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| Arc::ptr_eq(&x.probe, &y.probe) && x.start == y.start && x.end == y.end)
}

/// A trim handle being dragged.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Drag {
    Start,
    End,
}

struct Loaded {
    /// The clip this edit was opened from: opening it again comes back here.
    opened: PathBuf,
    /// The edit, in order. Never empty.
    pieces: Vec<Piece>,
    /// The pieces and volumes when it was opened or last saved.
    saved: (Vec<Piece>, Mix),
    /// The selected piece: its clip is on the timeline and in the preview.
    sel: usize,
    /// The selected piece's clip.
    probe: Arc<ClipProbe>,
    /// Size the preview is decoded at (see `decode_size`).
    size: (u32, u32),
    /// The preview area, in physical pixels (what `size` is chosen for).
    area_px: (f32, f32),
    playhead: usize,
    shown: Option<usize>,
    texture: Option<TextureHandle>,
    decoder: Option<Decoder>,
    decoder_next: usize,
    decoder_started: Instant,
    /// Recently decoded frames, so stepping backwards is instant.
    cache: VecDeque<Frame>,
    /// Playing since (instant, frame at that instant).
    playing: Option<(Instant, usize)>,
    /// The clip's sound while playing (follows `playing`).
    audio: Option<AudioPlayer>,
    /// How loud the clip's sound, each app and the voice are in the saved
    /// clip.
    mix: Mix,
    /// Timeline pictures, the most recently shown clip last.
    strips: Vec<Strip>,
    /// Pictures of each clip's sound tracks (clips with separate tracks).
    waves: Vec<(Arc<ClipProbe>, Waves)>,
    /// "Balance sound" was pressed: the volumes before and after (while
    /// they're still as it set them, the button offers to undo it), and a
    /// word on the tracks it left alone.
    balanced: Option<(Mix, Mix, String)>,
    /// Whether any track that isn't muted has sound in the clips read so
    /// far, for that many finished clips and those muted tracks (worked out
    /// once, not every frame).
    sound_check: Option<(usize, Vec<bool>, bool)>,
    drag: Option<Drag>,
    /// The time marks are pressed: whether it was playing before (it goes
    /// on when they're let go).
    scrub_resume: Option<bool>,
    /// The edit before a handle drag started (undone as one step).
    drag_before: Option<Snapshot>,
    /// The edit before a volume slider was pressed (the same).
    volume_before: Option<Snapshot>,
    /// When the last undo step was recorded, if it was a volume.
    volume_step: Option<Instant>,
    /// Ctrl+Z / Ctrl+Y.
    undo: Vec<Snapshot>,
    redo: Vec<Snapshot>,
    /// Last time the playhead moved; an idle decoder is stopped after a few
    /// seconds so a paused clip holds no ffmpeg process (or its memory).
    last_activity: Instant,
}

impl Loaded {
    fn new(probe: Arc<ClipProbe>) -> Loaded {
        Loaded {
            opened: probe.path.clone(),
            pieces: vec![Piece::whole(probe.clone())],
            saved: (vec![Piece::whole(probe.clone())], Mix::default()),
            sel: 0,
            size: preview_size(probe.width, probe.height),
            area_px: (0.0, 0.0),
            probe,
            playhead: 0,
            shown: None,
            texture: None,
            decoder: None,
            decoder_next: 0,
            decoder_started: Instant::now(),
            cache: VecDeque::new(),
            playing: None,
            audio: None,
            mix: Mix::default(),
            strips: Vec::new(),
            waves: Vec::new(),
            balanced: None,
            sound_check: None,
            drag: None,
            scrub_resume: None,
            drag_before: None,
            volume_before: None,
            volume_step: None,
            undo: Vec::new(),
            redo: Vec::new(),
            last_activity: Instant::now(),
        }
    }

    /// Changed since it was opened or last saved.
    fn unsaved(&self) -> bool {
        !same_pieces(&self.pieces, &self.saved.0) || self.mix != self.saved.1
    }

    /// Stops everything and lets go of the files and pictures (all of it is
    /// read again when the edit comes back).
    fn put_to_sleep(&mut self) {
        self.playing = None;
        self.scrub_resume = None;
        self.drag = None;
        if let Some(before) = self.drag_before.take().or(self.volume_before.take()) {
            self.record(before);
        }
        self.release(None, false);
        self.strips.clear();
        self.waves.clear();
        self.sound_check = None;
        self.texture = None;
        self.shown = None;
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot { pieces: self.pieces.clone(), sel: self.sel, playhead: self.playhead, mix: self.mix.clone() }
    }

    fn is_at(&self, s: &Snapshot) -> bool {
        same_pieces(&s.pieces, &self.pieces) && s.mix == self.mix
    }

    /// Runs `f` as one undoable step (if it changed the pieces or volumes).
    fn edit<R>(&mut self, f: impl FnOnce(&mut Loaded) -> R) -> R {
        let before = self.snapshot();
        let r = f(self);
        self.record(before);
        r
    }

    /// Remembers `before` for Ctrl+Z if the pieces or volumes have changed
    /// since.
    fn record(&mut self, before: Snapshot) {
        if !self.is_at(&before) {
            self.undo.push(before);
            if self.undo.len() > UNDO_LIMIT {
                self.undo.remove(0);
            }
            self.redo.clear();
            self.volume_step = None;
        }
    }

    /// The volume sliders were drawn; the volumes were `before` until then.
    /// `held`: a mouse button is down, so a slider may still be moving (all
    /// of a drag is one undo step).
    fn volumes_drawn(&mut self, before: Mix, held: bool) {
        if before != self.mix && self.volume_before.is_none() {
            self.volume_before = Some(Snapshot { mix: before, ..self.snapshot() });
        }
        if held {
            return;
        }
        let Some(before) = self.volume_before.take() else { return };
        if self.volume_step.take().is_some_and(|t| t.elapsed() < VOLUME_STEP) {
            // Part of the step before; none at all if that's undone by it.
            if self.undo.last().is_some_and(|s| self.is_at(s)) {
                self.undo.pop();
            }
        } else if !self.is_at(&before) {
            self.record(before);
            self.volume_step = Some(Instant::now());
        }
    }

    /// Ctrl+Z: back to before the last edit. False if there's none.
    fn undo(&mut self, mode: TrimMode) -> bool {
        let Some(s) = self.undo.pop() else { return false };
        self.redo.push(self.snapshot());
        self.restore(s, mode);
        true
    }

    /// Ctrl+Y: the edit Ctrl+Z took back.
    fn redo(&mut self, mode: TrimMode) -> bool {
        let Some(s) = self.redo.pop() else { return false };
        self.undo.push(self.snapshot());
        self.restore(s, mode);
        true
    }

    fn restore(&mut self, s: Snapshot, mode: TrimMode) {
        self.volume_before = None;
        self.volume_step = None;
        self.mix = s.mix;
        if same_pieces(&s.pieces, &self.pieces) {
            return; // only volumes: playback goes on
        }
        self.playing = None;
        self.drag = None;
        self.drag_before = None;
        self.pieces = s.pieces;
        self.select(s.sel, mode); // swaps the preview if it's another clip
        self.playhead = s.playhead.min(self.probe.frame_count().saturating_sub(1));
    }

    /// Lets go of the clips' files (all of them, or `path`'s): the preview's
    /// decoder and sound, and the pictures still being read (they start
    /// again when needed). `wait`: until their ffmpegs have closed the files.
    fn release(&mut self, path: Option<&std::path::Path>, wait: bool) {
        let hit = |p: &ClipProbe| path.is_none_or(|x| p.path == x);
        if hit(&self.probe) {
            self.decoder = None;
            self.audio = None;
            self.cache.clear();
        }
        let mut i = 0;
        while i < self.strips.len() {
            let s = &mut self.strips[i];
            if hit(&s.probe) && s.film.running() {
                if wait {
                    s.film.stop_and_wait();
                }
                self.strips.remove(i);
            } else {
                i += 1;
            }
        }
        let mut i = 0;
        while i < self.waves.len() {
            let (p, w) = &mut self.waves[i];
            if hit(p) && w.running() {
                if wait {
                    w.stop_and_wait();
                }
                self.waves.remove(i);
            } else {
                i += 1;
            }
        }
    }

    /// The clip at `from` is now at `to` (renamed): the edit, its undo
    /// steps and its pictures follow it.
    fn repath(&mut self, from: &std::path::Path, to: &std::path::Path) {
        let mut map: Vec<(Arc<ClipProbe>, Arc<ClipProbe>)> = Vec::new();
        let mut swap = |a: &mut Arc<ClipProbe>| {
            if a.path != from {
                return;
            }
            if let Some((_, new)) = map.iter().find(|(old, _)| Arc::ptr_eq(old, a)) {
                *a = new.clone();
                return;
            }
            let new = Arc::new(ClipProbe { path: to.to_path_buf(), ..(**a).clone() });
            map.push((a.clone(), new.clone()));
            *a = new;
        };
        if self.opened == from {
            self.opened = to.to_path_buf();
        }
        swap(&mut self.probe);
        for p in self.pieces.iter_mut().chain(&mut self.saved.0) {
            swap(&mut p.probe);
        }
        let saved = self.undo.iter_mut().chain(self.redo.iter_mut()).chain(self.drag_before.iter_mut()).chain(self.volume_before.iter_mut());
        for s in saved {
            for p in &mut s.pieces {
                swap(&mut p.probe);
            }
        }
        for s in &mut self.strips {
            swap(&mut s.probe);
        }
        for (p, _) in &mut self.waves {
            swap(p);
        }
    }

    /// Starts the shown clip's timeline pictures (and, for clips with
    /// separate tracks, its sound pictures), or picks up what has arrived.
    fn update_pictures(&mut self, ctx: &egui::Context) {
        if self.probe.separate_audio && !self.waves.iter().any(|(p, _)| Arc::ptr_eq(p, &self.probe)) {
            let wake = ctx.clone();
            self.waves.push((self.probe.clone(), Waves::start(self.probe.clone(), move || wake.request_repaint())));
            if self.waves.len() > MAX_STRIPS {
                self.waves.remove(0);
            }
        }
        match self.strips.iter().position(|s| Arc::ptr_eq(&s.probe, &self.probe)) {
            Some(i) if i + 1 == self.strips.len() => {}
            Some(i) => self.strips[i..].rotate_left(1),
            None => {
                let wake = ctx.clone();
                let film = Filmstrip::start(self.probe.clone(), move || wake.request_repaint());
                self.strips.push(Strip { probe: self.probe.clone(), film, thumbs: Vec::new() });
                if self.strips.len() > MAX_STRIPS {
                    self.strips.remove(0);
                }
            }
        }
        for strip in &mut self.strips {
            for t in strip.film.take() {
                let image = egui::ColorImage::from_rgba_premultiplied([t.width as usize, t.height as usize], &t.rgba);
                let at = strip.thumbs.partition_point(|(f, _)| *f < t.frame);
                strip.thumbs.insert(at, (t.frame, ctx.load_texture("timeline", image, TextureOptions::LINEAR)));
            }
        }
    }

    fn piece(&self) -> &Piece {
        &self.pieces[self.sel]
    }

    /// Decodes at the size that suits a preview area of `area` points.
    fn fit_to(&mut self, area: egui::Vec2, ppp: f32) {
        self.area_px = (area.x * ppp, area.y * ppp);
        let fit = self.fit_size();
        if fit != self.size {
            // Window resized past a step: decode at the new size.
            self.size = fit;
            self.decoder = None;
            self.cache.clear();
            self.shown = None;
        }
    }

    /// The decode size for this clip in the current preview area.
    fn fit_size(&self) -> (u32, u32) {
        let full = preview_size(self.probe.width, self.probe.height);
        let (w, h) = (full.0 as f32, full.1 as f32);
        let scale = (self.area_px.0 / w).min(self.area_px.1 / h);
        if !scale.is_finite() || scale <= 0.0 {
            return full; // not laid out yet
        }
        decode_size(full, (w * scale, h * scale))
    }

    /// Selects piece `i` and puts the playhead on its first frame. Another
    /// clip's piece swaps the preview over to that clip.
    fn select(&mut self, i: usize, mode: TrimMode) {
        self.sel = i.min(self.pieces.len() - 1);
        let probe = self.pieces[self.sel].probe.clone();
        if !Arc::ptr_eq(&probe, &self.probe) {
            self.probe = probe;
            self.size = self.fit_size();
            self.decoder = None;
            self.cache.clear();
            self.shown = None;
            self.audio = None;
        }
        self.playhead = self.pieces[self.sel].first(mode);
    }

    fn set_start(&mut self, frame: usize) {
        let p = &mut self.pieces[self.sel];
        p.start = frame.min(p.end.saturating_sub(1));
    }

    fn set_end(&mut self, frame: usize) {
        let n = self.probe.frame_count();
        let p = &mut self.pieces[self.sel];
        p.end = frame.max(p.start + 1).min(n - 1);
    }

    /// Where Split would cut the selected piece: at the playhead or, in
    /// Fast mode, at the keyframe at or before it (a lossless piece can only
    /// start on a keyframe, so cutting anywhere else would repeat the frames
    /// in between). None if that isn't inside the piece.
    fn split_point(&self, mode: TrimMode) -> Option<usize> {
        let at = match mode {
            TrimMode::Fast => self.probe.keyframe_at_or_before(self.playhead),
            TrimMode::Precise => self.playhead,
        };
        self.piece().split_at(at).map(|_| at)
    }

    /// Splits the selected piece (see `split_point`); the second half
    /// becomes the selected piece. False if there's nowhere to split.
    fn split(&mut self, mode: TrimMode) -> bool {
        let Some(at) = self.split_point(mode) else { return false };
        let Some((a, b)) = self.piece().split_at(at) else { return false };
        self.pieces[self.sel] = a;
        self.pieces.insert(self.sel + 1, b);
        self.sel += 1;
        self.playing = None;
        self.playhead = at;
        true
    }

    fn remove(&mut self, mode: TrimMode) {
        if self.pieces.len() > 1 {
            self.playing = None;
            self.pieces.remove(self.sel);
            self.select(self.sel.min(self.pieces.len() - 1), mode);
        }
    }

    /// Moves the selected piece one place earlier (-1) or later (+1).
    fn move_by(&mut self, by: isize) {
        let to = self.sel as isize + by;
        if to >= 0 && (to as usize) < self.pieces.len() {
            self.pieces.swap(self.sel, to as usize);
            self.sel = to as usize;
        }
    }

    /// The clips in the edit, each once.
    fn paths(&self) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = Vec::new();
        for p in &self.pieces {
            if !out.contains(&p.probe.path) {
                out.push(p.probe.path.clone());
            }
        }
        out
    }
}

const DECODER_IDLE: Duration = Duration::from_secs(3);

enum ExportMsg {
    Progress(f32),
    Done(Result<Vec<PathBuf>, String>),
}

/// An unsaved edit of another clip, kept while this window is open.
struct Aside {
    edit: Loaded,
    /// How big its clips were (in `paths` order): an edit of a file that
    /// was replaced since doesn't fit it any more.
    sizes: Vec<Option<u64>>,
}

/// Unsaved edits kept at most (the oldest goes first).
const ASIDE_LIMIT: usize = 20;

fn file_sizes(paths: &[PathBuf]) -> Vec<Option<u64>> {
    paths.iter().map(|p| std::fs::metadata(p).ok().map(|m| m.len())).collect()
}

/// The buttons of "Overwrite original?" don't work for this long, so a
/// double-click on Overwrite can't answer it.
const CONFIRM_AFTER: Duration = Duration::from_millis(600);

struct Export {
    /// The edit being saved: the clip it was opened from, its pieces and
    /// volumes.
    state: (PathBuf, Vec<Piece>, Mix),
    /// The clips being read.
    sources: Vec<PathBuf>,
    rx: Receiver<ExportMsg>,
    progress: f32,
    cancel: Arc<AtomicBool>,
    overwrite: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Save {
    /// One piece of one clip, replacing that clip.
    Overwrite,
    /// One clip with every piece (or `_trim` for a single piece).
    Joined,
    /// Each piece as its own file.
    Separate,
}

/// The "Add clip" list.
#[derive(Default)]
struct Picker {
    query: String,
    browse: Option<Receiver<PathBuf>>,
}

type Probing = (PathBuf, Receiver<Result<ClipProbe, String>>);

/// What the editor asks the window to do.
pub enum Event {
    /// Back to the library (the "Library" button).
    Back,
    /// Rename the clip at `.0` to `.1` (a name without the extension). The
    /// editor has let go of the file already.
    Rename(PathBuf, String),
}

/// A line in the top bar after saving (it fades out), or what went wrong.
struct Note {
    text: String,
    error: bool,
    /// The saved file, for "Show in folder".
    path: Option<PathBuf>,
    at: Instant,
}

impl Note {
    fn new(text: String, error: bool, path: Option<PathBuf>) -> Note {
        Note { text, error, path, at: Instant::now() }
    }

    fn lasts(&self) -> Duration {
        Duration::from_secs(if self.error { 10 } else { 5 })
    }

    /// How visible it is now: 1, fading to 0 over its last half second.
    fn alpha(&self) -> f32 {
        ((self.lasts().as_secs_f32() - self.at.elapsed().as_secs_f32()) / 0.5).clamp(0.0, 1.0)
    }
}

/// Renaming the clip in the top bar.
struct Renaming {
    path: PathBuf,
    /// The name typed so far (no extension).
    text: String,
    /// The text box got the keyboard already.
    focused: bool,
}

pub struct TrimmerTab {
    loaded: Option<Loaded>,
    /// Unsaved edits of other clips, the oldest first.
    aside: Vec<Aside>,
    loading: Option<Probing>,
    /// A clip being added to the edit (probed on a worker thread).
    adding: Option<Probing>,
    picker: Option<Picker>,
    precise: bool,
    export: Option<Export>,
    /// After saving (or a failure), in the top bar; a clip that couldn't
    /// be opened, in the middle.
    note: Option<Note>,
    /// "Overwrite original?" is asked, since when.
    confirm_overwrite: Option<Instant>,
    /// Full screen is on (see `fullscreen_ui`).
    full: Option<Full>,
    /// Left for the library or another tab: paused, its files let go of,
    /// kept for the mouse's forward button (or opening the clip again).
    parked: bool,
    renaming: Option<Renaming>,
    /// The preview volume before the speaker muted it.
    unmuted: f32,
    /// App icons for the sound rows, by app name (None: none saved).
    icons: Icons,
}

/// An app's icon and the color it's mostly (None: a gray icon).
type Icons = std::collections::HashMap<String, Option<(TextureHandle, Option<Color32>)>>;

/// The full-screen player's state.
struct Full {
    /// Where the mouse was and when it last moved (the controls show for a
    /// while after).
    pointer: Option<Pos2>,
    moved: Instant,
    /// Dragging the seek bar: whether it was playing before (it resumes).
    resume: Option<bool>,
}

/// The player bar hides this long after the mouse stops (while playing).
const CONTROLS_FOR: Duration = Duration::from_millis(2500);

fn fmt_time(t: f64) -> String {
    // Rounded first, or 599.9999 s would read "09:60.000".
    let ms = (t.max(0.0) * 1000.0).round() as u64;
    format!("{:02}:{:02}.{:03}", ms / 60_000, ms / 1000 % 60, ms % 1000)
}

/// "1:05.3", a moment in a clip.
fn fmt_clock(t: f64) -> String {
    let t = (t.max(0.0) * 10.0).round() / 10.0;
    let m = (t / 60.0).floor();
    format!("{}:{:04.1}", m as u32, t - m * 60.0)
}

/// "1:05.3" (or "12.0 s" under a minute), for lengths.
fn fmt_length(t: f64) -> String {
    let t = (t.max(0.0) * 10.0).round() / 10.0;
    if t < 60.0 { format!("{t:.1} s") } else { fmt_clock(t) }
}

/// A timeline label: "0:45", "12:30", or "1:02:30" in a clip of an hour
/// or more (`dur`).
fn fmt_mark(t: f64, dur: f64) -> String {
    let t = t.round() as u64;
    if dur >= 3600.0 { format!("{}:{:02}:{:02}", t / 3600, t / 60 % 60, t % 60) } else { format!("{}:{:02}", t / 60, t % 60) }
}

/// Seconds between labelled marks (`major`, at least `label_px` apart) and
/// between the small marks (`minor`, dividing `major`, at least 10 px
/// apart) for a timeline drawn at `px_per_s`.
fn mark_steps(px_per_s: f64, label_px: f64) -> (f64, f64) {
    const MAJOR: [f64; 14] = [1.0, 2.0, 5.0, 10.0, 15.0, 30.0, 60.0, 120.0, 300.0, 600.0, 900.0, 1800.0, 3600.0, 7200.0];
    const MINOR: [f64; 13] = [0.1, 0.25, 0.5, 1.0, 2.0, 5.0, 10.0, 15.0, 30.0, 60.0, 300.0, 600.0, 1800.0];
    let major = MAJOR.into_iter().find(|s| s * px_per_s >= label_px).unwrap_or(7200.0);
    let divides = |m: f64| m < major && ((major / m) - (major / m).round()).abs() < 1e-9;
    let minor = MINOR.into_iter().find(|&m| divides(m) && m * px_per_s >= 10.0).unwrap_or(major);
    (major, minor)
}

fn probe_in_background(path: PathBuf) -> Probing {
    let (tx, rx) = channel();
    let p = path.clone();
    std::thread::spawn(move || {
        let _ = tx.send(probe(&p).map_err(|e| format!("{e:#}")));
    });
    (path, rx)
}

impl TrimmerTab {
    pub fn new(settings: &Settings) -> Self {
        TrimmerTab {
            loaded: None,
            aside: Vec::new(),
            loading: None,
            adding: None,
            picker: None,
            precise: settings.trimmer.precise_by_default,
            export: None,
            note: None,
            confirm_overwrite: None,
            full: None,
            parked: false,
            renaming: None,
            unmuted: 1.0,
            icons: Icons::new(),
        }
    }

    /// The full-screen player is on.
    pub fn is_fullscreen(&self) -> bool {
        self.full.is_some()
    }

    fn enter_fullscreen(&mut self, ctx: &egui::Context) {
        if self.full.is_none() && self.loaded.is_some() {
            self.full = Some(Full { pointer: None, moved: Instant::now(), resume: None });
            window_fullscreen(ctx, true);
        }
    }

    /// Back to the editor (the window as it was).
    pub fn leave_fullscreen(&mut self, ctx: &egui::Context) {
        if self.full.take().is_some() {
            window_fullscreen(ctx, false);
        }
    }

    /// The full-screen player: the whole window is the video, with a player
    /// bar over its bottom while the mouse moves or it's paused.
    pub fn fullscreen_ui(&mut self, ui: &mut egui::Ui, shared: &mut Shared) {
        let ctx = ui.ctx().clone();
        if self.loaded.is_none() || self.full.is_none() {
            self.leave_fullscreen(&ctx);
            return;
        }
        let mode = self.mode();
        let exporting_overwrite = self.export.as_ref().is_some_and(|e| e.overwrite);
        let accent = shared.theme.colors.accent.0;
        let l = self.loaded.as_mut().expect("checked above");
        let full = self.full.as_mut().expect("checked above");
        let rect = ui.max_rect();
        let id = ui.scope_id().with("full");

        // ---- keys -------------------------------------------------------------
        let mut exit = false;
        let mut volume = shared.settings.trimmer.preview_volume;
        let (now, total) = edit_time(l, mode);
        let keys = ctx.input(|i| {
            if i.modifiers.command || i.modifiers.alt {
                return false;
            }
            let mut any = true;
            if i.key_pressed(Key::Escape) || i.key_pressed(Key::F) {
                exit = true;
            } else if i.key_pressed(Key::Space) {
                toggle_play(l, mode);
            } else if i.key_pressed(Key::ArrowLeft) {
                seek_edit(l, mode, now - 5.0);
            } else if i.key_pressed(Key::ArrowRight) {
                seek_edit(l, mode, (now + 5.0).min(total));
            } else if i.key_pressed(Key::Home) {
                seek_edit(l, mode, 0.0);
            } else if i.key_pressed(Key::ArrowUp) {
                volume = ((volume + 0.1) * 10.0).round() / 10.0;
            } else if i.key_pressed(Key::ArrowDown) {
                volume = ((volume - 0.1) * 10.0).round() / 10.0;
            } else if i.key_pressed(Key::M) {
                volume = if volume > 0.0 { self.unmuted = volume; 0.0 } else { self.unmuted.max(0.1) };
            } else {
                any = false;
            }
            any
        });

        // The mouse moving (or a key) brings the controls back.
        let pointer = ctx.input(|i| i.pointer.latest_pos());
        if keys || pointer != full.pointer || ctx.input(|i| i.pointer.any_down()) {
            full.pointer = pointer;
            full.moved = Instant::now();
        }

        // ---- the video ----------------------------------------------------------
        l.fit_to(rect.size(), ctx.pixels_per_point());
        if !exporting_overwrite {
            pump(&ctx, l, mode);
        }
        let painter = ui.painter().clone();
        painter.rect_filled(rect, 0.0, Color32::BLACK);
        let (w, h) = (l.size.0 as f32, l.size.1 as f32);
        let scale = (rect.width() / w).min(rect.height() / h);
        let img_rect = Rect::from_center_size(rect.center(), vec2(w * scale, h * scale));
        if let Some(tex) = &l.texture {
            painter.image(tex.id(), img_rect, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
        } else {
            ui.put(Rect::from_center_size(rect.center(), vec2(32.0, 32.0)), egui::Spinner::new().color(Color32::WHITE));
        }
        // The player bar shows while paused, while the mouse moves or is over it.
        const BAR_H: f32 = 96.0;
        let bar = Rect::from_min_max(pos2(rect.left(), rect.bottom() - BAR_H), rect.right_bottom());
        let over_bar = pointer.is_some_and(|p| bar.contains(p));
        let show = l.playing.is_none() || full.resume.is_some() || over_bar || full.moved.elapsed() < CONTROLS_FOR;
        // A click on the video plays/pauses; a double-click leaves full screen.
        let video_area = if show { Rect::from_min_max(rect.min, pos2(rect.right(), bar.top())) } else { rect };
        let video = ui.interact(video_area, id.with("video"), Sense::click());
        if video.double_clicked() {
            exit = true;
        } else if video.clicked() {
            toggle_play(l, mode);
        }

        // ---- the player bar -------------------------------------------------------
        if show {
            if l.playing.is_none() {
                // Nothing else redraws a paused player: hide on time.
                ctx.request_repaint_after(CONTROLS_FOR);
            }
            let white = Color32::from_white_alpha(240);
            let soft = Color32::from_white_alpha(170);
            // Shades so white text reads over any picture.
            shade(&painter, Rect::from_min_max(pos2(rect.left(), rect.bottom() - 150.0), rect.right_bottom()), false);
            shade(&painter, Rect::from_min_max(rect.left_top(), pos2(rect.right(), rect.top() + 80.0)), true);
            let name = l.probe.path.file_name().unwrap_or_default().to_string_lossy().to_string();
            let font = egui::FontId::proportional(15.0);
            let galley = super::widgets::one_line(&painter, name, font.clone(), soft, rect.width() - 48.0);
            painter.galley(rect.left_top() + vec2(24.0, 20.0), galley, soft);

            // Seek bar: the whole edit, every piece in order.
            let track = Rect::from_min_max(pos2(rect.left() + 24.0, rect.bottom() - 62.0), pos2(rect.right() - 24.0, rect.bottom() - 58.0));
            let seek = ui.interact(track.expand2(vec2(6.0, 9.0)), id.with("seek"), Sense::click_and_drag());
            let at = |x: f32| ((x - track.left()) / track.width()).clamp(0.0, 1.0) as f64 * total;
            if seek.is_pointer_button_down_on() || seek.dragged() {
                if full.resume.is_none() {
                    full.resume = Some(l.playing.is_some());
                    l.playing = None;
                }
                if let Some(p) = seek.interact_pointer_pos() {
                    seek_edit(l, mode, at(p.x));
                }
            } else if let Some(resume) = full.resume.take() {
                if let Some(p) = seek.interact_pointer_pos().filter(|_| seek.clicked()) {
                    seek_edit(l, mode, at(p.x));
                }
                if resume {
                    toggle_play(l, mode);
                }
            }
            let (now, total) = edit_time(l, mode);
            let active = seek.hovered() || full.resume.is_some();
            let track = if active { track.expand2(vec2(0.0, 1.5)) } else { track };
            painter.rect_filled(track, 3.0, Color32::from_white_alpha(70));
            let x_of = |t: f64| track.left() + track.width() * (t / total.max(1e-6)).clamp(0.0, 1.0) as f32;
            let x = x_of(now);
            painter.rect_filled(Rect::from_min_max(track.min, pos2(x, track.bottom())), 3.0, accent);
            // Where one piece ends and the next starts.
            let mut t = 0.0;
            for p in &l.pieces[..l.pieces.len() - 1] {
                t += p.seconds(mode);
                let bx = x_of(t);
                painter.line_segment([pos2(bx, track.top() - 1.0), pos2(bx, track.bottom() + 1.0)], Stroke::new(2.0, Color32::from_black_alpha(200)));
            }
            if active {
                painter.circle_filled(pos2(x, track.center().y), 7.0, Color32::WHITE);
                // The time under the mouse, above the bar.
                if let Some(p) = seek.hover_pos().filter(|_| full.resume.is_none()) {
                    let text = fmt_player(at(p.x), total);
                    let g = painter.layout_no_wrap(text, egui::FontId::proportional(13.0), white);
                    let tip = Rect::from_center_size(pos2(p.x.clamp(track.left() + 30.0, track.right() - 30.0), track.top() - 22.0), g.size() + vec2(14.0, 8.0));
                    painter.rect_filled(tip, 5.0, Color32::from_black_alpha(200));
                    painter.galley(tip.min + vec2(7.0, 4.0), g, white);
                }
            }
            seek.on_hover_cursor(CursorIcon::PointingHand);

            // Buttons and the time under it.
            let row_y = rect.bottom() - 28.0;
            let play_btn = Rect::from_center_size(pos2(rect.left() + 40.0, row_y), vec2(36.0, 36.0));
            let play = ui.interact(play_btn, id.with("play"), Sense::click());
            let playing = l.playing.is_some();
            play.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, if playing { "Pause" } else { "Play" }));
            round_hover(&painter, &play, play_btn);
            if playing { icon_pause(&painter, play_btn.shrink(11.0), white) } else { icon_play(&painter, play_btn.shrink(10.0), white) }
            if play.on_hover_cursor(CursorIcon::PointingHand).on_hover_text("Space").clicked() {
                toggle_play(l, mode);
            }
            let mut x = play_btn.right() + 10.0;
            let time = painter.layout_no_wrap(format!("{} / {}", fmt_player(now, total), fmt_player(total, total)), egui::FontId::monospace(14.0), white);
            painter.galley(pos2(x, row_y - time.size().y / 2.0), time.clone(), white);
            x += time.size().x;
            if l.pieces.len() > 1 {
                let g = painter.layout_no_wrap(format!("Piece {} of {}", l.sel + 1, l.pieces.len()), font.clone(), soft);
                x += 16.0;
                painter.galley(pos2(x, row_y - g.size().y / 2.0), g.clone(), soft);
                x += g.size().x;
            }
            if l.probe.audio_tracks > 0 {
                let spk = Rect::from_center_size(pos2(x + 34.0, row_y), vec2(34.0, 34.0));
                let s = ui.interact(spk, id.with("mute"), Sense::click());
                s.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "Mute"));
                round_hover(&painter, &s, spk);
                icon_speaker(&painter, spk.shrink(9.0), white, volume <= 0.0);
                if s.on_hover_cursor(CursorIcon::PointingHand).on_hover_text("Mute (M) · volume: ↑ / ↓").clicked() {
                    volume = if volume > 0.0 { self.unmuted = volume; 0.0 } else { self.unmuted.max(0.1) };
                }
                // A thin volume slider.
                let vt = Rect::from_min_size(pos2(spk.right() + 4.0, row_y - 2.0), vec2(90.0, 4.0));
                let v = ui.interact(vt.expand2(vec2(6.0, 10.0)), id.with("volume"), Sense::click_and_drag());
                if let Some(p) = v.interact_pointer_pos().filter(|_| v.is_pointer_button_down_on() || v.dragged() || v.clicked()) {
                    volume = (((p.x - vt.left()) / vt.width()).clamp(0.0, 1.0) * 20.0).round() / 20.0;
                }
                painter.rect_filled(vt, 2.0, Color32::from_white_alpha(70));
                let vx = vt.left() + vt.width() * volume.clamp(0.0, 1.0);
                painter.rect_filled(Rect::from_min_max(vt.min, pos2(vx, vt.bottom())), 2.0, white);
                painter.circle_filled(pos2(vx, vt.center().y), if v.hovered() || v.dragged() { 6.0 } else { 5.0 }, Color32::WHITE);
                v.on_hover_cursor(CursorIcon::PointingHand).on_hover_text(format!("Preview volume {} %", (volume * 100.0).round()));
            }
            let out_btn = Rect::from_center_size(pos2(rect.right() - 40.0, row_y), vec2(36.0, 36.0));
            let out = ui.interact(out_btn, id.with("exit"), Sense::click());
            out.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "Exit full screen"));
            round_hover(&painter, &out, out_btn);
            icon_collapse(&painter, out_btn.shrink(7.0), white);
            if out.on_hover_cursor(CursorIcon::PointingHand).on_hover_text("Exit full screen (Esc)").clicked() {
                exit = true;
            }
        } else if l.playing.is_some() {
            // Watching: no controls, no mouse pointer.
            ctx.set_cursor_icon(CursorIcon::None);
        }

        let volume = volume.clamp(0.0, 1.0);
        if volume != shared.settings.trimmer.preview_volume {
            shared.settings.trimmer.preview_volume = volume;
            shared.mark_dirty();
        }
        sync_audio(l, volume);
        if exit {
            self.leave_fullscreen(&ctx);
        }
    }

    fn mode(&self) -> TrimMode {
        if self.precise { TrimMode::Precise } else { TrimMode::Fast }
    }

    /// Opens a clip (ffprobe runs on a worker thread), or the unsaved edit
    /// of it from before, as it was. An unsaved edit of another clip that's
    /// open now is set aside; then this returns that clip's name.
    pub fn load(&mut self, path: PathBuf) -> Option<String> {
        if self.loaded.as_ref().is_some_and(|l| l.opened == path) && self.unpark() {
            return None;
        }
        let kept = self.set_aside();
        self.parked = false;
        self.adding = None;
        self.picker = None;
        self.renaming = None;
        self.confirm_overwrite = None;
        self.note = None;
        self.loading = None;
        if let Some(i) = self.aside.iter().position(|a| a.edit.opened == path) {
            let a = self.aside.remove(i);
            if a.sizes.iter().all(|s| s.is_some()) && file_sizes(&a.edit.paths()) == a.sizes {
                self.loaded = Some(a.edit);
                return kept;
            }
            log::info!("the unsaved edit of {} is dropped: a clip in it changed or is gone", path.display());
        }
        self.loading = Some(probe_in_background(path));
        kept
    }

    /// Takes the open edit off the screen; it's kept if it has changes that
    /// aren't saved (returns its clip's name).
    fn set_aside(&mut self) -> Option<String> {
        let mut edit = self.loaded.take()?;
        edit.put_to_sleep();
        if !edit.unsaved() {
            return None;
        }
        let name = edit.opened.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let sizes = file_sizes(&edit.paths());
        self.aside.push(Aside { edit, sizes });
        if self.aside.len() > ASIDE_LIMIT {
            self.aside.remove(0);
        }
        Some(name)
    }

    /// The clip at `from` was renamed to `to`: every edit follows it.
    pub fn follow_rename(&mut self, from: &std::path::Path, to: &std::path::Path) {
        for l in self.loaded.iter_mut().chain(self.aside.iter_mut().map(|a| &mut a.edit)) {
            l.repath(from, to);
        }
    }

    /// The edit in `state` was saved. `replaced`: over this clip, which the
    /// edits that used it don't fit any more; if it's still the one that's
    /// open, it's opened again.
    fn saved(&mut self, state: (PathBuf, Vec<Piece>, Mix), replaced: Option<&PathBuf>) {
        let (opened, pieces, mix) = state;
        for l in self.loaded.iter_mut().chain(self.aside.iter_mut().map(|a| &mut a.edit)) {
            if l.opened == opened {
                l.saved = (pieces.clone(), mix.clone());
            }
        }
        self.aside.retain(|a| a.edit.unsaved() && !replaced.is_some_and(|r| a.edit.paths().contains(r)));
        if let Some(path) = replaced {
            if self.loaded.as_ref().is_some_and(|l| l.opened == opened) {
                self.loading = Some(probe_in_background(path.clone()));
            }
        }
    }

    /// Puts a clip after the pieces of the edit (the whole clip).
    fn add_clip(&mut self, path: PathBuf) {
        let mode = self.mode();
        let Some(l) = self.loaded.as_mut() else { return };
        // Already in the edit: no need to read it again.
        if let Some(p) = l.pieces.iter().find(|p| p.probe.path == path) {
            let piece = Piece::whole(p.probe.clone());
            l.playing = None;
            l.edit(|l| {
                l.pieces.push(piece);
                l.select(l.pieces.len() - 1, mode);
            });
            return;
        }
        self.adding = Some(probe_in_background(path));
    }

    /// Work that must happen even while the window is minimized.
    /// Whether a save has just ended.
    pub fn poll_background(&mut self, _settings: &Settings) -> bool {
        let mut saved = false;
        if let Some((path, rx)) = &self.loading {
            if let Ok(result) = rx.try_recv() {
                match result {
                    Ok(p) if p.frame_count() > 0 => {
                        self.loaded = Some(Loaded::new(Arc::new(p)));
                        // A "Saved" note stays (Overwrite opens the new file).
                        if self.note.as_ref().is_some_and(|n| n.error) {
                            self.note = None;
                        }
                    }
                    Ok(_) => self.note = Some(Note::new(format!("{} has no frames", path.display()), true, None)),
                    Err(e) => self.note = Some(Note::new(format!("Can't open {}: {e}", path.display()), true, None)),
                }
                self.loading = None;
            }
        }
        if let Some((path, rx)) = &self.adding {
            if let Ok(result) = rx.try_recv() {
                let mode = self.mode();
                match (result, self.loaded.as_mut()) {
                    (Ok(p), Some(l)) if p.frame_count() > 0 => {
                        l.playing = None;
                        l.edit(|l| {
                            l.pieces.push(Piece::whole(Arc::new(p)));
                            l.select(l.pieces.len() - 1, mode);
                        });
                    }
                    (Ok(_), _) => self.note = Some(Note::new(format!("{} has no frames", path.display()), true, None)),
                    (Err(e), _) => self.note = Some(Note::new(format!("Can't add {}: {e}", path.display()), true, None)),
                }
                self.adding = None;
            }
        }
        if let Some(l) = self.loaded.as_mut() {
            if l.playing.is_none() && l.decoder.is_some() && l.last_activity.elapsed() > DECODER_IDLE {
                l.decoder = None;
                l.cache.clear();
                l.cache.shrink_to_fit();
            }
            // Notes over an open clip go away on time (a clip that couldn't
            // be opened keeps saying so).
            if self.note.as_ref().is_some_and(|n| n.at.elapsed() > n.lasts()) {
                self.note = None;
            }
        }
        if let Some(ex) = &mut self.export {
            let mut done = None;
            while let Ok(msg) = ex.rx.try_recv() {
                match msg {
                    ExportMsg::Progress(p) => ex.progress = p,
                    ExportMsg::Done(r) => done = Some(r),
                }
            }
            if let Some(r) = done {
                saved = true;
                let ex = self.export.take().expect("just used");
                self.note = Some(match r {
                    Ok(paths) => {
                        let first = paths.first().cloned();
                        let text = match paths.as_slice() {
                            [_] if ex.overwrite => "Saved. The original is in the Recycle Bin".to_string(),
                            [one] => format!("Saved as {}", one.file_name().unwrap_or_default().to_string_lossy()),
                            many => format!("Saved {} files", many.len()),
                        };
                        self.saved(ex.state, first.as_ref().filter(|_| ex.overwrite));
                        Note::new(text, false, first)
                    }
                    Err(e) if e.ends_with("cancelled") => Note::new("Saving cancelled".into(), false, None),
                    Err(e) => Note::new(format!("Couldn't save: {e}"), true, None),
                });
            }
        }
        saved
    }

    /// The "Add clip" list is open (it shows the library's clips).
    pub fn wants_clip_list(&self) -> bool {
        self.picker.is_some()
    }

    /// A clip is open (or opening) in the editor, maybe left for now.
    pub fn is_open(&self) -> bool {
        self.loaded.is_some() || self.loading.is_some()
    }

    /// The editor is what the Clips tab shows (not left for the library).
    pub fn showing(&self) -> bool {
        !self.parked && self.is_open()
    }

    /// Leaves the editor for the library or another tab: playback pauses,
    /// the clips' files are let go of (so the library can delete or rename
    /// them), and the edit stays for the mouse's forward button.
    pub fn park(&mut self) {
        match self.loaded.as_mut() {
            Some(l) => {
                l.playing = None;
                l.release(None, false);
                self.parked = true;
            }
            None => self.loading = None,
        }
        self.adding = None;
        self.picker = None;
        self.renaming = None;
        self.confirm_overwrite = None;
    }

    /// Stops playback (the window left the editor for another tab).
    pub fn pause(&mut self) {
        if let Some(l) = self.loaded.as_mut() {
            l.playing = None;
            l.scrub_resume = None;
            l.audio = None;
        }
    }

    /// Back to the edit left before. False (and the edit closed) when one
    /// of its clips is gone (deleted or renamed in the meantime).
    pub fn unpark(&mut self) -> bool {
        let Some(l) = &self.loaded else { return false };
        if l.paths().iter().all(|p| p.exists()) {
            self.parked = false;
            true
        } else {
            self.close();
            false
        }
    }

    /// An edit was left and can be gone back to.
    pub fn has_parked(&self) -> bool {
        self.parked && self.loaded.is_some()
    }

    /// The clips whose edits aren't saved, which closing the window would
    /// lose (the open one first). An edit that's being saved right now
    /// isn't one of them, nor one whose clip is gone.
    pub fn unsaved_edits(&self) -> Vec<String> {
        let being_saved = |l: &Loaded| {
            self.export.as_ref().is_some_and(|e| e.state.0 == l.opened && same_pieces(&e.state.1, &l.pieces) && e.state.2 == l.mix)
        };
        self.loaded
            .iter()
            .chain(self.aside.iter().rev().map(|a| &a.edit))
            .filter(|l| l.unsaved() && !being_saved(l) && l.paths().iter().all(|p| p.exists()))
            .map(|l| l.opened.file_name().unwrap_or_default().to_string_lossy().into_owned())
            .collect()
    }

    /// A clip is being saved.
    pub fn saving(&self) -> bool {
        self.export.is_some()
    }

    /// Stops the save (it takes a moment: see `saving`).
    pub fn cancel_save(&self) {
        if let Some(e) = &self.export {
            e.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Files the editor is using (open, opening, being added or exported).
    /// A parked edit holds none of them open.
    pub fn files_in_use(&self) -> Vec<PathBuf> {
        let mut out = match (&self.loaded, self.parked) {
            (Some(l), false) => l.paths(),
            _ => Vec::new(),
        };
        out.extend(self.loading.as_ref().map(|(p, _)| p.clone()));
        out.extend(self.adding.as_ref().map(|(p, _)| p.clone()));
        if let Some(e) = &self.export {
            out.extend(e.sources.iter().cloned());
        }
        out
    }

    /// Closes the edit (and its decoder).
    pub fn close(&mut self) {
        self.loaded = None;
        self.loading = None;
        self.adding = None;
        self.picker = None;
        self.note = None;
        self.parked = false;
        self.renaming = None;
        self.confirm_overwrite = None;
    }

    /// A rename the editor asked for (`Event::Rename`) is done: everything
    /// follows the clip to its new name. Or it failed: say why.
    pub fn renamed(&mut self, from: &std::path::Path, result: Result<PathBuf, String>) {
        match result {
            Ok(to) => self.follow_rename(from, &to),
            Err(e) => self.note = Some(Note::new(format!("Couldn't rename: {e}"), true, None)),
        }
    }

    /// The editor's title bar, left of the window's buttons: "Library", the
    /// clip's name (click it to rename the file) and the two save buttons,
    /// which make way for the progress, the result or "Overwrite original?".
    pub fn top_bar(&mut self, ui: &mut egui::Ui, rect: Rect, shared: &mut Shared) -> Option<Event> {
        let theme = shared.theme.clone();
        let mut event = None;
        let left_slot = Rect::from_min_max(pos2(rect.left() + 12.0, rect.top()), pos2(rect.center().x, rect.bottom()));
        let left = overlay(ui, left_slot, false, "editor-top-left", |ui| {
            let b = button(ui, &theme, "Library", Look::Plain, Some(&icon_back), true);
            if b.on_hover_text("Back to all your clips (mouse back button)").clicked() {
                event = Some(Event::Back);
            }
        });
        let right_slot = Rect::from_min_max(pos2(left.right() + 16.0, rect.top()), pos2(rect.right() - 8.0, rect.bottom()));
        let mut save = None;
        let right = overlay(ui, right_slot, true, "editor-top-right", |ui| save = self.save_buttons(ui, &theme));
        let right_left = if right.width() > 1.0 { right.left() } else { right_slot.right() };
        let mid = Rect::from_min_max(pos2(left.right() + 16.0, rect.top()), pos2((right_left - 16.0).max(left.right() + 16.0), rect.bottom()));
        if let Some(e) = self.title(ui, mid, &theme) {
            event = Some(e);
        }
        if let Some(s) = save {
            self.start_export(s, shared);
        }
        event
    }

    /// The save buttons (right to left), or what's happening instead.
    fn save_buttons(&mut self, ui: &mut egui::Ui, theme: &Theme) -> Option<Save> {
        let c = &theme.colors;
        if let Some(ex) = &self.export {
            if button(ui, theme, "Cancel", Look::Plain, None, true).on_hover_text("Stop saving").clicked() {
                self.cancel_save();
            }
            ui.label(RichText::new(format!("{:.0}%", ex.progress * 100.0)).color(c.text_dim.0));
            let (r, resp) = ui.allocate_exact_size(vec2(170.0, 6.0), Sense::hover());
            resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::ProgressIndicator, true, "Saving"));
            ui.painter().rect_filled(r, 3.0, rail_color(c));
            let done = Rect::from_min_size(r.min, vec2(r.width() * ex.progress.clamp(0.0, 1.0), r.height()));
            ui.painter().rect_filled(done, 3.0, c.accent.0);
            return None;
        }
        let l = self.loaded.as_ref()?;
        if let Some(asked) = self.confirm_overwrite {
            let wait = CONFIRM_AFTER.saturating_sub(asked.elapsed());
            let ready = wait.is_zero();
            if !ready {
                ui.ctx().request_repaint_after(wait);
            }
            let name = l.probe.path.file_name().unwrap_or_default().to_string_lossy().to_string();
            let mut save = None;
            let tip = format!("{name} is replaced by this version. The original goes to the Recycle Bin.");
            // Cancel is where Overwrite was: clicking there again is safe.
            if button(ui, theme, "Cancel", Look::Plain, None, ready).on_hover_text("Esc").clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                self.confirm_overwrite = None;
            }
            if button(ui, theme, "Overwrite", Look::Primary, None, ready).on_hover_text(tip).clicked() {
                self.confirm_overwrite = None;
                save = Some(Save::Overwrite);
            }
            ui.add_space(4.0);
            ui.label(RichText::new("Overwrite original?").strong());
            return save;
        }
        if let Some(n) = self.note.as_ref().filter(|n| n.alpha() > 0.0) {
            ui.multiply_opacity(n.alpha());
            if let Some(p) = &n.path {
                if button(ui, theme, "Show in folder", Look::Plain, None, true).clicked() {
                    crate::win::reveal_in_explorer(p);
                }
            }
            let color = if n.error { c.error.0 } else { c.success.0 };
            let w = (ui.available_width() - 30.0).clamp(40.0, 360.0);
            ui.scope(|ui| {
                ui.set_max_width(w.min(ui.available_width()));
                ui.add(egui::Label::new(RichText::new(&n.text).color(color)).truncate()).on_hover_text(&n.text);
            });
            if !n.error && n.path.is_some() {
                let (r, _) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
                icon_check(ui.painter(), r, color);
            }
            return None;
        }
        let mode = self.mode();
        let mut save = None;
        if l.pieces.len() > 1 {
            let problem = if mode == TrimMode::Fast { fast_join_problem(&l.pieces, &l.mix) } else { None };
            let one = button(ui, theme, "Save in one clip", Look::Primary, None, problem.is_none());
            let tip = match &problem {
                Some(why) => format!("{why}, so Fast mode can't join them. Switch to Precise to join them."),
                None => "Every piece in order, in one new file (the originals stay)".into(),
            };
            if one.on_hover_text(tip).clicked() {
                save = Some(Save::Joined);
            }
            if button(ui, theme, "Save individual", Look::Plain, None, true).on_hover_text("Each piece as a new file of its own").clicked() {
                save = Some(Save::Separate);
            }
        } else {
            if button(ui, theme, "Overwrite", Look::Primary, None, true).on_hover_text("Replace the original file with this version (the original goes to the Recycle Bin)").clicked() {
                self.confirm_overwrite = Some(Instant::now());
            }
            if button(ui, theme, "Save as new", Look::Plain, None, true).on_hover_text("A new file next to the original (which stays)").clicked() {
                save = Some(Save::Joined);
            }
        }
        save
    }

    /// The clip's name in the middle of the title bar: click it to rename
    /// the file (Enter saves, Esc cancels); the folder button shows it in
    /// Explorer.
    fn title(&mut self, ui: &mut egui::Ui, mid: Rect, theme: &Theme) -> Option<Event> {
        let c = &theme.colors;
        let path = match (&self.loaded, &self.loading) {
            (Some(l), _) => l.probe.path.clone(),
            (None, Some((p, _))) => p.clone(),
            _ => return None,
        };
        let stem = path.file_stem().unwrap_or_default().to_string_lossy().to_string();
        let ext = path.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
        let cy = mid.center().y;
        let painter = ui.painter().clone();

        if let Some(r) = self.renaming.as_mut().filter(|r| r.path == path) {
            let field_w = (mid.width() - 76.0).clamp(80.0, 320.0);
            let x0 = (mid.center().x - (field_w + 76.0) / 2.0).max(mid.left());
            let field = Rect::from_min_size(pos2(x0, cy - 15.0), vec2(field_w, 30.0));
            let problem = rename_problem(&path, &r.text);
            let bad = problem.as_ref().filter(|p| !p.is_empty());
            painter.rect_filled(field, 6.0, c.widget.0);
            let edge = if bad.is_some() { c.error.0 } else { c.accent.0 };
            painter.rect_stroke(field, 6.0, Stroke::new(1.5, edge), egui::StrokeKind::Inside);
            let id = egui::Id::unique("editor-rename");
            let mut child = ui.new_child(egui::UiBuilder::new().max_rect(field.shrink2(vec2(10.0, 3.0))).layout(egui::Layout::left_to_right(egui::Align::Center)));
            let edit = egui::TextEdit::singleline(&mut r.text)
                .id(id)
                .frame(egui::Frame::NONE)
                .font(egui::FontId::proportional(theme.fonts.body + 1.0))
                .desired_width(field_w - 20.0);
            let te = child.add(edit);
            if !r.focused {
                te.request_focus();
                r.focused = true;
                // All of the name selected, so typing replaces it.
                if let Some(mut state) = egui::TextEdit::load_state(ui.ctx(), id) {
                    let all = egui::text::CCursorRange::two(egui::text::CCursor::new(0), egui::text::CCursor::new(r.text.chars().count()));
                    state.cursor.set_char_range(Some(all));
                    state.store(ui.ctx(), id);
                }
            }
            let enter = te.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            let esc = ui.input(|i| i.key_pressed(Key::Escape));
            let ok_r = Rect::from_min_size(pos2(field.right() + 8.0, cy - 15.0), vec2(30.0, 30.0));
            let no_r = ok_r.translate(vec2(34.0, 0.0));
            let ok = tool_at(ui, ok_r, "editor-rename-ok", &icon_check, problem.is_none(), "Rename (Enter)", c);
            let no = tool_at(ui, no_r, "editor-rename-cancel", &icon_x, true, "Cancel (Esc)", c);
            // Under the box, over whatever is there: what's wrong, or how
            // to finish.
            let (why, color) = match bad {
                Some(why) => (why.as_str(), c.error.0),
                None => ("Enter saves, Esc cancels", c.text_dim.0),
            };
            egui::Area::new(egui::Id::unique("editor-rename-why"))
                .order(egui::Order::Tooltip)
                .fixed_pos(pos2(field.left(), field.bottom() + 6.0))
                .show(ui.ctx(), |ui| {
                    egui::Frame::new()
                        .fill(c.panel.0)
                        .stroke(Stroke::new(1.0, c.border.0))
                        .corner_radius(6)
                        .inner_margin(egui::Margin::symmetric(10, 6))
                        .show(ui, |ui| ui.label(RichText::new(why).color(color)));
                });
            if esc || no.clicked() {
                self.renaming = None;
                return None;
            }
            if (enter || ok.clicked()) && problem.is_none() {
                let name = r.text.trim().to_string();
                self.renaming = None;
                if name == stem {
                    return None;
                }
                // ffmpeg mustn't hold the file open while Windows renames it.
                if let Some(l) = self.loaded.as_mut() {
                    l.playing = None;
                    l.release(Some(&path), true);
                }
                return Some(Event::Rename(path, name));
            }
            if enter {
                te.request_focus(); // nothing to save yet: keep typing
            }
            return None;
        }

        // At rest: the name, the extension dimmer, then the folder button.
        // The mouse over the name shows a box and a pen: click to rename.
        let can_rename = self.loaded.is_some() && self.export.is_none();
        let ext_g = painter.layout_no_wrap(ext, egui::FontId::proportional(theme.fonts.body), c.text_dim.0);
        let name_room = (mid.width() - ext_g.size().x - 70.0).max(30.0);
        let name_g = super::widgets::one_line(&painter, stem.clone(), egui::FontId::new(theme.fonts.body + 1.0, crate::themes::brand_bold_family()), c.text.0, name_room);
        let box_w = 10.0 + name_g.size().x + 5.0 + ext_g.size().x + 24.0;
        let total = box_w + 4.0 + 30.0;
        let x0 = (mid.center().x - total / 2.0).max(mid.left());
        let name_box = Rect::from_min_size(pos2(x0, cy - 15.0), vec2(box_w, 30.0));
        let resp = ui.interact(name_box, egui::Id::unique("editor-title"), if can_rename { Sense::click() } else { Sense::hover() });
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, can_rename, format!("Rename {stem}")));
        let hovered = can_rename && resp.hovered();
        if hovered {
            painter.rect_filled(name_box, 6.0, c.widget.0);
            painter.rect_stroke(name_box, 6.0, Stroke::new(1.0, c.border.0), egui::StrokeKind::Inside);
            let pen = Rect::from_center_size(pos2(name_box.right() - 13.0, cy), vec2(14.0, 14.0));
            super::library_tab::paint_pen(&painter, pen, c.text_dim.0);
        }
        let name_w = name_g.size().x;
        painter.galley(pos2(name_box.left() + 10.0, cy - name_g.size().y / 2.0), name_g, c.text.0);
        painter.galley(pos2(name_box.left() + 15.0 + name_w, cy - ext_g.size().y / 2.0 + 1.0), ext_g, c.text_dim.0);
        let folder = Rect::from_min_size(pos2(name_box.right() + 4.0, cy - 15.0), vec2(30.0, 30.0));
        if tool_at(ui, folder, "editor-folder", &icon_folder, true, "Show in folder", c).clicked() {
            crate::win::reveal_in_explorer(&path);
        }
        if resp.on_hover_text("Click to rename").on_hover_cursor(CursorIcon::Text).clicked() && can_rename {
            self.renaming = Some(Renaming { path, text: stem, focused: false });
        }
        None
    }

    /// The editor under its title bar.
    pub fn body(&mut self, ui: &mut egui::Ui, shared: &mut Shared, library: &LibraryTab) {
        let ctx = ui.ctx().clone();
        if self.loading.is_some() || self.adding.is_some() || self.export.is_some() {
            ctx.request_repaint_after(Duration::from_millis(30));
        }
        if let Some(n) = &self.note {
            // Fades on time, even if nothing else redraws.
            let fade_at = n.lasts().saturating_sub(Duration::from_millis(500));
            ctx.request_repaint_after(if n.alpha() < 1.0 { Duration::from_millis(30) } else { fade_at.saturating_sub(n.at.elapsed()) });
        }
        if self.loaded.is_some() {
            self.editor(ui, shared);
        } else if self.loading.is_some() {
            ui.centered_and_justified(|ui| ui.spinner());
        } else if let Some(n) = &self.note {
            ui.centered_and_justified(|ui| ui.label(RichText::new(&n.text).color(shared.theme.colors.error.0)));
        }
        self.picker_dialog(&ctx, shared, library);
    }

    fn editor(&mut self, ui: &mut egui::Ui, shared: &mut Shared) {
        let mode = self.mode();
        let exporting_overwrite = self.export.as_ref().is_some_and(|e| e.overwrite);
        let busy = self.export.is_some();
        let ctx = ui.ctx().clone();
        // Only a text box keeps the keyboard: a clicked button doesn't (or
        // Space would press it again instead of playing).
        let typing = ctx.text_edit_focused();
        if !typing {
            if let Some(id) = ctx.memory(|m| m.focused()) {
                ctx.memory_mut(|m| m.surrender_focus(id));
            }
        }
        let dialog_open = self.picker.is_some()
            || self.confirm_overwrite.is_some()
            || self.renaming.is_some()
            || ctx.memory(|m| m.top_modal_layer().is_some());
        ui.spacing_mut().item_spacing.y = 0.0; // the rows are measured below
        let theme = shared.theme.clone();
        let c = &theme.colors;
        let adding = self.adding.is_some();
        let mut open_picker = false;
        let mut go_full = false;
        let l = self.loaded.as_mut().expect("checked by caller");

        if !typing && !dialog_open {
            handle_keys(&ctx, l, mode);
            if ctx.input(|i| i.key_pressed(Key::F) && !i.modifiers.command) {
                go_full = true;
            }
        }
        // The video takes what the controls leave, but never less than 40 %
        // of the height: then the sound rows scroll instead.
        let mut rows = track_rows(&l.pieces, theme.dark);
        // An app's waveform in its icon's color (Discord blue...).
        for row in &mut rows {
            if let Track::App(name) = &row.track
                && let Some((_, Some(color))) = app_icon(&ctx, &mut self.icons, name)
            {
                row.color = for_theme(*color, theme.dark);
            }
        }
        let avail = ui.available_size();
        let fixed = PLAYER_H + TOOLS_H + RULER_H + STRIP_H + 6.0;
        let rows_h = if rows.is_empty() { 0.0 } else { rows.len() as f32 * ROW_H + 6.0 };
        let video_h = (avail.y - fixed - rows_h).max((avail.y * 0.4).max(100.0).min(avail.y - fixed)).max(60.0);
        let rows_room = (avail.y - fixed - video_h).clamp(0.0, rows_h);
        let several = l.pieces.len() > 1;

        // ---- the video ----------------------------------------------------------
        let (panel, _) = ui.allocate_exact_size(vec2(avail.x, video_h), Sense::hover());
        ui.painter().rect_filled(panel, 8.0, c.preview.0);
        l.fit_to(panel.size(), ctx.pixels_per_point());
        if !exporting_overwrite {
            pump(&ctx, l, mode);
        }
        sync_audio(l, shared.settings.trimmer.preview_volume);
        let (w, h) = (l.size.0 as f32, l.size.1 as f32);
        let scale = (panel.width() / w).min(panel.height() / h);
        let img_rect = Rect::from_center_size(panel.center(), vec2(w * scale, h * scale));
        if let Some(tex) = &l.texture {
            // Rounded where the picture reaches the panel's rounded corners.
            let (dx, dy) = (img_rect.left() - panel.left(), img_rect.top() - panel.top());
            let round = if (dx < 1.0 && dy < 8.0) || (dy < 1.0 && dx < 8.0) { 8 } else { 0 };
            let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
            ui.painter().add(egui::epaint::RectShape::filled(img_rect, round, Color32::WHITE).with_texture(tex.id(), uv));
        } else {
            ui.put(Rect::from_center_size(panel.center(), vec2(28.0, 28.0)), egui::Spinner::new());
        }
        // A click plays or pauses; a double-click goes full screen.
        let video = ui.interact(img_rect, egui::Id::unique("editor-video"), Sense::click());
        video.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "Video"));
        if video.clicked() {
            toggle_play(l, mode);
        }
        if video.double_clicked() {
            go_full = true;
        }
        video.on_hover_cursor(CursorIcon::PointingHand);

        // ---- under it: time, play, volume, full screen -----------------------------
        let (row, _) = ui.allocate_exact_size(vec2(avail.x, PLAYER_H), Sense::hover());
        let mut volume = shared.settings.trimmer.preview_volume;
        if player_row(ui, row, l, mode, &theme, &mut volume, &mut self.unmuted) {
            go_full = true;
        }
        if volume != shared.settings.trimmer.preview_volume {
            shared.settings.trimmer.preview_volume = volume;
            shared.mark_dirty();
        }
        let wide = ui.clip_rect().x_range();
        ui.painter().hline(wide, row.bottom(), Stroke::new(1.0, c.border.0));

        // ---- tools -------------------------------------------------------------------
        let (bar, _) = ui.allocate_exact_size(vec2(avail.x, TOOLS_H), Sense::hover());
        let tools = overlay(ui, bar, false, "editor-tools", |ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            if tool(ui, &icon_undo, !l.undo.is_empty(), "Undo (Ctrl+Z)", c).clicked() {
                l.undo(mode);
            }
            if tool(ui, &icon_redo, !l.redo.is_empty(), "Redo (Ctrl+Y)", c).clicked() {
                l.redo(mode);
            }
            let (sep, _) = ui.allocate_exact_size(vec2(14.0, 20.0), Sense::hover());
            ui.painter().vline(sep.center().x, sep.y_range(), Stroke::new(1.0, c.border.0));
            let can_split = l.split_point(mode).is_some();
            let split_tip = match (can_split, mode) {
                (false, _) => "Split: move the playhead inside the piece first (past its first second in Fast mode) (S)",
                (true, TrimMode::Fast) => "Split at the keyframe before the playhead (S). To cut a part out, split before and after it.",
                (true, TrimMode::Precise) => "Split at the playhead (S). To cut a part out, split before and after it.",
            };
            if tool(ui, &icon_scissors, can_split, split_tip, c).clicked() {
                l.edit(|l| l.split(mode));
            }
            if tool(ui, &icon_set_start, true, "Start here: the piece starts at the playhead (I)", c).clicked() {
                l.edit(|l| l.set_start(l.playhead));
            }
            if tool(ui, &icon_set_end, true, "End here: the piece ends at the playhead (O)", c).clicked() {
                l.edit(|l| l.set_end(l.playhead));
            }
            let tip = if several { "Remove this piece (Delete)" } else { "Remove a piece: split first, the only piece can't be removed (Delete)" };
            if tool(ui, &icon_trash, several, tip, c).clicked() {
                l.edit(|l| l.remove(mode));
            }
        });
        let right = overlay(ui, bar, true, "editor-mode-add", |ui| {
            let add = button(ui, &theme, "Add clip", Look::Outline, Some(&icon_plus), !adding && !busy);
            if add.on_hover_text("Put another clip after this one, to join them").clicked() {
                open_picker = true;
            }
            ui.add_space(6.0);
            segmented(ui, &theme, &mut self.precise);
            if !rows.is_empty() {
                ui.add_space(6.0);
                balance_button(ui, &theme, l, &rows, mode);
            }
        });
        // Between them: the pieces (when there are several) and a word on
        // what's going on.
        let middle = Rect::from_min_max(pos2(tools.right() + 14.0, bar.top()), pos2((right.left() - 14.0).max(tools.right() + 14.0), bar.bottom()));
        let problem = if several && mode == TrimMode::Fast { fast_join_problem(&l.pieces, &l.mix) } else { None };
        let status = overlay(ui, middle, true, "editor-status", |ui| {
            if adding {
                ui.label(dim(shared, "Adding clip..."));
                ui.spinner();
            } else if let Some(why) = &problem {
                let text = RichText::new("These clips differ. Switch to Precise to join them.").color(c.warning.0);
                ui.add(egui::Label::new(text).truncate()).on_hover_text(format!("{why}, so Fast mode can't join them losslessly."));
            } else if !several {
                let p = l.piece();
                if p.start > 0 || p.end + 1 < p.probe.frame_count() {
                    let first = p.first(mode);
                    let text = format!(
                        "{} \u{2013} {}  ·  {}",
                        fmt_clock(p.probe.time_of(first)),
                        fmt_clock(p.probe.time_of(p.end) + p.probe.frame_duration()),
                        fmt_length(p.seconds(mode))
                    );
                    let tip = if mode == TrimMode::Fast && first != p.start {
                        "What gets saved. Fast mode starts at the keyframe before the start handle."
                    } else {
                        "What gets saved"
                    };
                    ui.add(egui::Label::new(dim(shared, text)).truncate()).on_hover_text(tip);
                }
            }
        });
        if several {
            let chips = Rect::from_min_max(middle.min, pos2((status.left() - 12.0).max(middle.left()), middle.bottom()));
            overlay(ui, chips, false, "editor-chips", |ui| piece_chips(ui, l, &theme, mode));
        }

        // ---- the timeline: time marks, the clip's pictures, its sound -------------------
        if !exporting_overwrite {
            l.update_pictures(&ctx);
        }
        ui.add_space(6.0);
        let (ruler_row, _) = ui.allocate_exact_size(vec2(avail.x, RULER_H), Sense::hover());
        let (strip_row, _) = ui.allocate_exact_size(vec2(avail.x, STRIP_H), Sense::hover());
        let track_x = egui::Rangef::new(ruler_row.left() + LABEL_W, ruler_row.right());
        let ruler = Rect::from_x_y_ranges(track_x, ruler_row.y_range());
        let strip = Rect::from_x_y_ranges(track_x, strip_row.y_range());
        let has_sound = l.pieces.iter().any(|p| p.probe.audio_tracks > 0);
        let all_label = Rect::from_min_max(strip_row.min, pos2(track_x.min, strip_row.bottom()));
        let all = Row { track: Track::All, name: "All sound".into(), letter: String::new(), color: c.text.0 };
        let volumes = l.mix.clone();
        track_label(ui, all_label, &theme, &all, true, &mut self.icons, if has_sound { Some(&mut l.mix.clip) } else { None });
        ruler_ui(ui, ruler, l, mode, c);
        strip_ui(ui, strip, l, c, mode);

        let mut bottom = strip.bottom();
        if !rows.is_empty() && rows_room > ROW_H / 2.0 {
            ui.add_space(6.0);
            let kept = kept_ranges(l, mode, track_x);
            let levels = l.waves.iter().find(|(p, _)| Arc::ptr_eq(p, &l.probe)).map(|(_, w)| w);
            // Each row's loudness, worked out before the volumes are borrowed.
            let heights: Vec<Option<Vec<f32>>> = rows
                .iter()
                .map(|r| {
                    let gain = r.track.volume(&l.mix) * l.mix.clip;
                    let index = r.track.index_in(&l.probe)?;
                    levels.and_then(|w| {
                        w.with(|all| {
                            // Each row on its own scale: its loudest moment
                            // fills it (a near-silent track isn't blown up).
                            let lv = all.get(index)?;
                            let top = lv.iter().max().map_or(1.0, |m| crate::trimmer::waves::height_of(*m, 1.0)).max(0.4);
                            Some(wave_heights(lv, &l.probe, track_x.span(), gain, top))
                        })
                    })
                })
                .collect();
            let out = ui.scope(|ui| {
                ui.spacing_mut().scroll = egui::style::ScrollStyle::floating();
                egui::ScrollArea::vertical().id_salt("editor-tracks").max_height(rows_room - 6.0).auto_shrink([false, true]).show(ui, |ui| {
                    for (row, heights) in rows.iter().zip(&heights) {
                        let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_H), Sense::hover());
                        let wave = Rect::from_x_y_ranges(track_x, r.y_range().shrink(3.0));
                        draw_wave(ui.painter(), wave, heights.as_deref(), row.color, c, &kept);
                        let label = Rect::from_min_max(r.min, pos2(track_x.min, r.bottom()));
                        let mut v = row.track.volume(&l.mix);
                        track_label(ui, label, &theme, row, false, &mut self.icons, Some(&mut v));
                        if v != row.track.volume(&l.mix) {
                            row.track.set_volume(&mut l.mix, v);
                        }
                    }
                })
            });
            bottom = out.inner.inner_rect.bottom();
        }
        l.volumes_drawn(volumes, ctx.input(|i| i.pointer.any_down()));
        // The playhead, from the time marks down through every row.
        let px = track_x.min + track_x.span() * (l.playhead as f32 / (l.probe.frame_count() - 1).max(1) as f32);
        draw_playhead(ui.painter(), px, ruler.bottom() - 9.0, bottom, c);

        if open_picker {
            self.picker = Some(Picker::default());
        }
        if go_full {
            self.enter_fullscreen(&ctx);
        }
    }

    /// "Add clip": the library's clips (newest first), or any video.
    fn picker_dialog(&mut self, ctx: &egui::Context, shared: &Shared, library: &LibraryTab) {
        let Some(picker) = self.picker.as_mut() else { return };
        if let Some(path) = picker.browse.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.picker = None;
            self.add_clip(path);
            return;
        }
        if picker.browse.is_some() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        let theme = shared.theme.clone();
        let c = &theme.colors;
        let mut chosen = None;
        let mut close = false;
        let screen = ctx.content_rect();
        let resp = egui::Modal::new(egui::Id::unique("add-clip")).show(ctx, |ui| {
            ui.set_width(560.0_f32.min(screen.width() - 80.0));
            ui.label(RichText::new("Add a clip").family(crate::themes::brand_bold_family()).size(theme.fonts.body + 5.0));
            ui.label(dim(shared, "It goes after the pieces you have. Clips of the same size and frame rate join losslessly."));
            ui.add_space(8.0);
            super::widgets::search_box(ui, &theme, &mut picker.query, ui.available_width().min(280.0), false, "Search clips");
            ui.add_space(6.0);
            let q = picker.query.trim().to_lowercase();
            let clips: Vec<_> = library
                .clip_choices()
                .into_iter()
                .filter(|ch| q.is_empty() || ch.name.to_lowercase().contains(&q) || ch.detail.to_lowercase().contains(&q))
                .collect();
            let row_h = 52.0;
            let list_h = (screen.height() - 260.0).clamp(120.0, 420.0);
            if clips.is_empty() {
                ui.add_space(8.0);
                ui.label(dim(shared, if q.is_empty() { "No clips in the library yet." } else { "No clips match." }));
                ui.add_space(8.0);
            } else {
                egui::ScrollArea::vertical().max_height(list_h).auto_shrink([false, true]).show_rows(ui, row_h, clips.len(), |ui, range| {
                    for ch in &clips[range] {
                        let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), row_h), Sense::click());
                        resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &ch.name));
                        let p = ui.painter();
                        if resp.hovered() {
                            p.rect_filled(rect, 8.0, c.widget_hover.0);
                        }
                        let thumb = Rect::from_min_size(rect.min + vec2(6.0, 5.0), vec2(74.0, 42.0));
                        p.rect_filled(thumb, 5.0, c.preview.0);
                        if let Some(t) = &ch.thumb {
                            p.add(
                                egui::epaint::RectShape::filled(thumb, 5.0, Color32::WHITE)
                                    .with_texture(t.id(), Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0))),
                            );
                        }
                        let x = thumb.right() + 12.0;
                        let w = (rect.right() - x - 8.0).max(10.0);
                        let name = super::widgets::one_line(p, ch.name.clone(), egui::FontId::proportional(theme.fonts.body), c.text.0, w);
                        let detail = super::widgets::one_line(p, ch.detail.clone(), egui::FontId::proportional(theme.fonts.body - 2.0), c.text_dim.0, w);
                        p.with_clip_rect(rect).galley(pos2(x, rect.top() + 8.0), name, c.text.0);
                        p.with_clip_rect(rect).galley(pos2(x, rect.top() + 28.0), detail, c.text_dim.0);
                        if resp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                            chosen = Some(ch.path.clone());
                        }
                    }
                });
            }
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui.add_enabled(picker.browse.is_none(), egui::Button::new("Browse...")).on_hover_text("Any video file").clicked() {
                    picker.browse = Some(super::dialogs::pick_video(&shared.settings.clips_dir));
                }
                if ui.button("Cancel").clicked() {
                    close = true;
                }
            });
        });
        if let Some(path) = chosen {
            self.picker = None;
            self.add_clip(path);
        } else if close || resp.should_close() {
            self.picker = None;
        }
    }

    fn start_export(&mut self, save: Save, shared: &Shared) {
        let mode = self.mode();
        let Some(l) = self.loaded.as_mut() else { return };
        l.playing = None;
        let overwrite = save == Save::Overwrite;
        if overwrite {
            // ffmpeg's preview decoder holds the file open; Windows won't
            // replace a file that's open, so release it first.
            l.release(None, true);
        }
        let encoder = shared.settings.video.encoder;
        let hevc_ok = shared.settings.hardware.as_ref().is_some_and(|h| h.can_hevc(encoder));
        let mix = l.mix.clone();
        let pieces = l.pieces.clone();
        let (tx, rx) = channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let c = cancel.clone();
        std::thread::spawn(move || {
            let ptx = tx.clone();
            let progress = move |p| {
                let _ = ptx.send(ExportMsg::Progress(p));
            };
            let result = if overwrite {
                let p = &pieces[0];
                let job = TrimJob { start: p.start, end: p.end, mode, output: Output::Overwrite, encoder, hevc_ok, mix };
                trim(&p.probe, &job, &progress, &c).map(|p| vec![p])
            } else {
                let job = EditJob { pieces, mode, separate: save == Save::Separate, encoder, hevc_ok, mix };
                export(&job, &progress, &c)
            };
            let _ = tx.send(ExportMsg::Done(result.map_err(|e| format!("{e:#}"))));
        });
        self.note = None;
        self.confirm_overwrite = None;
        self.renaming = None;
        let state = (l.opened.clone(), l.pieces.clone(), l.mix.clone());
        self.export = Some(Export { state, sources: l.paths(), rx, progress: 0.0, cancel, overwrite });
    }
}

/// Starts the clip's sound when playback starts (or restarts from another
/// frame) and stops it when playback stops. The player lines itself up with
/// the instant playback started, like the video does.
fn sync_audio(l: &mut Loaded, volume: f32) {
    match l.playing {
        Some((t0, f0)) if l.probe.audio_tracks > 0 => {
            if l.audio.as_ref().is_none_or(|a| a.anchor != t0) {
                let from = l.probe.audio_seek_time(f0);
                l.audio = Some(AudioPlayer::start(&l.probe, from, t0, volume, &l.mix));
            }
            if let Some(a) = &l.audio {
                a.set_volume(volume);
                a.set_mix(&l.probe, &l.mix);
            }
        }
        _ => l.audio = None,
    }
}

fn stop_and_seek(l: &mut Loaded, frame: usize) {
    l.playing = None;
    l.playhead = frame.min(l.probe.frame_count().saturating_sub(1));
}

fn toggle_play(l: &mut Loaded, mode: TrimMode) {
    if l.playing.is_some() {
        l.playing = None;
    } else {
        // At (or past) the piece's end: on to the next piece, or back to
        // the first one after the last.
        if l.playhead >= l.piece().end {
            let next = if l.sel + 1 < l.pieces.len() { l.sel + 1 } else { 0 };
            l.select(next, mode);
        }
        l.playing = Some((Instant::now(), l.playhead));
    }
}

fn handle_keys(ctx: &egui::Context, l: &mut Loaded, mode: TrimMode) {
    let n = l.probe.frame_count();
    let sec = l.probe.fps.round().max(1.0) as usize;
    ctx.input(|i| {
        let shift = i.modifiers.shift;
        if i.modifiers.command {
            // Ctrl+Z undo; Ctrl+Y or Ctrl+Shift+Z redo. Nothing else
            // happens with Ctrl held (Ctrl+S isn't Split).
            if i.key_pressed(Key::Z) && !shift {
                l.undo(mode);
            } else if i.key_pressed(Key::Y) || (i.key_pressed(Key::Z) && shift) {
                l.redo(mode);
            }
            return;
        }
        let step = if shift { sec } else { 1 };
        if i.key_pressed(Key::Space) {
            toggle_play(l, mode);
        }
        if i.key_pressed(Key::ArrowLeft) {
            stop_and_seek(l, l.playhead.saturating_sub(step));
        }
        if i.key_pressed(Key::ArrowRight) {
            stop_and_seek(l, (l.playhead + step).min(n - 1));
        }
        if i.key_pressed(Key::I) {
            l.edit(|l| l.set_start(l.playhead));
        }
        if i.key_pressed(Key::O) {
            l.edit(|l| l.set_end(l.playhead));
        }
        if i.key_pressed(Key::S) {
            l.edit(|l| l.split(mode));
        }
        if i.key_pressed(Key::Delete) {
            l.edit(|l| l.remove(mode));
        }
        if i.key_pressed(Key::Home) {
            let f = l.piece().first(mode);
            stop_and_seek(l, f);
        }
        if i.key_pressed(Key::End) {
            let f = l.piece().end;
            stop_and_seek(l, f);
        }
    });
}

/// Gets the frame under the playhead onto the screen: from the cache, from
/// the running decoder, or by restarting the decoder at that frame. While
/// playing, the end of a piece moves on to the next one.
fn pump(ctx: &egui::Context, l: &mut Loaded, mode: TrimMode) {
    let fps = l.probe.fps.max(1.0);
    if let Some((t0, f0)) = l.playing {
        let target = f0 + (t0.elapsed().as_secs_f64() * fps) as usize;
        let end = l.piece().end;
        if target >= end && l.playhead <= end {
            if l.sel + 1 < l.pieces.len() {
                l.select(l.sel + 1, mode);
                l.playing = Some((Instant::now(), l.playhead));
            } else {
                l.playhead = end;
                l.playing = None;
            }
        } else if target + 1 >= l.probe.frame_count() {
            // Played on from past the piece (the time marks put it there):
            // stop at the clip's end.
            l.playhead = l.probe.frame_count() - 1;
            l.playing = None;
        } else {
            l.playhead = target;
        }
        // Draw again when the next frame is due, not at the screen's rate
        // (a 144 or 240 Hz monitor would draw each frame of a 60 fps clip
        // several times).
        if let Some((t0, f0)) = l.playing {
            let due = (l.playhead.saturating_sub(f0) + 1) as f64 / fps;
            ctx.request_repaint_after(Duration::from_secs_f64((due - t0.elapsed().as_secs_f64()).max(0.0)));
        }
    }
    let n = l.probe.frame_count();
    let fps = l.probe.fps.max(1.0);
    let want = l.playhead.min(n - 1);
    if l.shown == Some(want) {
        if l.playing.is_none() && l.decoder.is_some() && l.last_activity.elapsed() > DECODER_IDLE {
            l.decoder = None; // paused and idle: free the ffmpeg process
            // ...and the cached frames (the one on screen stays as a texture).
            l.cache.clear();
            l.cache.shrink_to_fit();
        }
        return;
    }
    l.last_activity = Instant::now();
    if let Some(i) = l.cache.iter().position(|f| f.index == want) {
        show(ctx, l, i);
        return;
    }
    // Keep streaming if the decoder is just behind the wanted frame; else seek.
    let streaming = l.decoder.as_ref().is_some_and(|d| !d.broke_off) && l.decoder_next <= want && want - l.decoder_next <= (fps * 1.5) as usize;
    if !streaming {
        // While scrubbing, don't restart ffmpeg on every mouse move: let a
        // fresh decoder deliver its first frame (or give it 120 ms) first.
        let in_flight = l.decoder.as_ref().is_some_and(|d| l.decoder_next == d.start)
            && l.decoder_started.elapsed() < Duration::from_millis(120);
        if !in_flight {
            l.decoder = None;
            match Decoder::start(&l.probe, want, l.size) {
                Ok(d) => {
                    l.decoder = Some(d);
                    l.decoder_next = want;
                    l.decoder_started = Instant::now();
                }
                Err(e) => log::error!("preview: {e:#}"),
            }
        }
    }
    if let Some(d) = l.decoder.as_mut() {
        if l.playing.is_some() {
            d.playing(&l.probe, l.pieces[l.sel].end);
        }
        for _ in 0..8 {
            let Some(f) = d.try_next() else { break };
            l.decoder_next = f.index + 1;
            let idx = f.index;
            l.cache.push_back(f);
            let frame_bytes = (l.size.0 * l.size.1 * 4) as usize;
            if l.cache.len() > (CACHE_BYTES / frame_bytes.max(1)).max(4) {
                l.cache.pop_front();
            }
            if idx >= want {
                let i = l.cache.len() - 1;
                show(ctx, l, i);
                break;
            }
        }
    }
    if l.shown != Some(want) {
        ctx.request_repaint_after(Duration::from_millis(4));
    }
}

/// Puts the window in (or out of) full screen.
fn window_fullscreen(ctx: &egui::Context, on: bool) {
    super::chrome::set_fullscreen(on);
    ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(on));
}

/// Where the playhead is in the whole edit (the pieces one after another)
/// and how long the edit is, in seconds.
fn edit_time(l: &Loaded, mode: TrimMode) -> (f64, f64) {
    let total: f64 = l.pieces.iter().map(|p| p.seconds(mode)).sum();
    let before: f64 = l.pieces[..l.sel].iter().map(|p| p.seconds(mode)).sum();
    let p = l.piece();
    let first = p.first(mode);
    let inside = p.probe.time_of(l.playhead.clamp(first, p.end)) - p.probe.time_of(first);
    (before + inside.clamp(0.0, p.seconds(mode)), total)
}

/// Moves the playhead to `t` seconds into the whole edit (selecting the
/// piece there); playback goes on from there if it was playing.
fn seek_edit(l: &mut Loaded, mode: TrimMode, t: f64) {
    let playing = l.playing.is_some();
    let mut t = t.max(0.0);
    let last = l.pieces.len() - 1;
    let mut i = 0;
    while i < last && t >= l.pieces[i].seconds(mode) {
        t -= l.pieces[i].seconds(mode);
        i += 1;
    }
    if i != l.sel {
        l.select(i, mode);
    }
    let p = l.piece();
    let first = p.first(mode);
    let frame = p.probe.frame_at(p.probe.time_of(first) + t).clamp(first, p.end);
    l.playhead = frame;
    l.playing = playing.then(|| (Instant::now(), frame));
}

/// "0:07" (or "1:02:07" in an edit of an hour or more: `total`), a player's
/// clock: whole seconds, rounded down.
fn fmt_player(t: f64, total: f64) -> String {
    let s = t.max(0.0).floor() as u64;
    if total >= 3600.0 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

/// A dark fade over the picture, so white controls read on any frame:
/// darkest at the bottom (or at the top, `top`).
fn shade(painter: &egui::Painter, rect: Rect, top: bool) {
    let (a, b) = if top { (Color32::from_black_alpha(150), Color32::TRANSPARENT) } else { (Color32::TRANSPARENT, Color32::from_black_alpha(190)) };
    let mut mesh = egui::Mesh::default();
    mesh.colored_vertex(rect.left_top(), a);
    mesh.colored_vertex(rect.right_top(), a);
    mesh.colored_vertex(rect.left_bottom(), b);
    mesh.colored_vertex(rect.right_bottom(), b);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(1, 3, 2);
    painter.add(egui::Shape::mesh(mesh));
}

/// A soft round highlight behind a player button under the mouse.
fn round_hover(painter: &egui::Painter, resp: &egui::Response, rect: Rect) {
    if resp.hovered() {
        painter.circle_filled(rect.center(), rect.width() / 2.0, Color32::from_white_alpha(if resp.is_pointer_button_down_on() { 50 } else { 30 }));
    }
}

/// Four corners pointing out: "full screen".
fn icon_expand(p: &egui::Painter, r: Rect, color: Color32) {
    let s = Stroke::new(2.0, color);
    let k = r.width() * 0.36;
    for (c, dx, dy) in [(r.left_top(), 1.0, 1.0), (r.right_top(), -1.0, 1.0), (r.left_bottom(), 1.0, -1.0), (r.right_bottom(), -1.0, -1.0)] {
        p.line(vec![c + vec2(0.0, k * dy), c, c + vec2(k * dx, 0.0)], s);
    }
}

/// Four corners pointing in: "leave full screen".
fn icon_collapse(p: &egui::Painter, r: Rect, color: Color32) {
    let s = Stroke::new(2.0, color);
    // The elbows a third of the way in (a clear gap in the middle), the arms
    // stopping short of the edges.
    let (k, arm) = (r.width() * 0.34, r.width() * 0.24);
    for (c, dx, dy) in [(r.left_top(), 1.0, 1.0), (r.right_top(), -1.0, 1.0), (r.left_bottom(), 1.0, -1.0), (r.right_bottom(), -1.0, -1.0)] {
        let elbow = c + vec2(k * dx, k * dy);
        p.line(vec![elbow - vec2(arm * dx, 0.0), elbow, elbow - vec2(0.0, arm * dy)], s);
    }
}

fn icon_play(p: &egui::Painter, r: Rect, color: Color32) {
    let h = r.height();
    let x = r.center().x - h * 0.35;
    p.add(egui::Shape::convex_polygon(vec![pos2(x, r.top()), pos2(x + h * 0.85, r.center().y), pos2(x, r.bottom())], color, Stroke::NONE));
}

fn icon_pause(p: &egui::Painter, r: Rect, color: Color32) {
    let w = r.width() * 0.3;
    p.rect_filled(Rect::from_min_size(r.left_top() + vec2(r.width() * 0.1, 0.0), vec2(w, r.height())), 1.5, color);
    p.rect_filled(Rect::from_min_size(pos2(r.right() - r.width() * 0.1 - w, r.top()), vec2(w, r.height())), 1.5, color);
}

/// A speaker with sound waves, or crossed out when `muted`.
fn icon_speaker(p: &egui::Painter, r: Rect, color: Color32, muted: bool) {
    let (h, c) = (r.height(), r.center());
    let x0 = r.left();
    p.add(egui::Shape::convex_polygon(
        vec![pos2(x0, c.y - h * 0.18), pos2(x0 + h * 0.25, c.y - h * 0.18), pos2(x0 + h * 0.55, c.y - h * 0.48), pos2(x0 + h * 0.55, c.y + h * 0.48), pos2(x0 + h * 0.25, c.y + h * 0.18), pos2(x0, c.y + h * 0.18)],
        color,
        Stroke::NONE,
    ));
    let s = Stroke::new(1.8, color);
    let cx = x0 + h * 0.62;
    if muted {
        let m = pos2(cx + h * 0.22, c.y);
        let d = h * 0.17;
        p.line_segment([m + vec2(-d, -d), m + vec2(d, d)], s);
        p.line_segment([m + vec2(-d, d), m + vec2(d, -d)], s);
    } else {
        for rad in [h * 0.22, h * 0.42] {
            let pts = (0..=8).map(|i| {
                let a = (-50.0 + i as f32 * 12.5_f32).to_radians();
                pos2(cx + rad * a.cos(), c.y + rad * a.sin())
            });
            p.line(pts.collect(), s);
        }
    }
}

fn show(ctx: &egui::Context, l: &mut Loaded, cache_index: usize) {
    let f = &l.cache[cache_index];
    // Video frames are opaque, so "premultiplied" is the same picture
    // without egui checking every pixel's alpha.
    let image = egui::ColorImage::from_rgba_premultiplied([f.width as usize, f.height as usize], &f.rgba);
    match &mut l.texture {
        Some(t) => t.set(image, PREVIEW_FILTER),
        None => l.texture = Some(ctx.load_texture("preview", image, PREVIEW_FILTER)),
    }
    l.shown = Some(f.index);
}

/// A piece's number on the timeline; on pictures (no `color`) white on a
/// dark patch, readable whatever is behind it.
fn piece_number(painter: &egui::Painter, at: Pos2, n: usize, color: Option<Color32>) {
    let galley = painter.layout_no_wrap(n.to_string(), egui::FontId::proportional(10.0), color.unwrap_or(Color32::WHITE));
    if color.is_none() {
        let patch = Rect::from_min_size(at, galley.size()).expand2(vec2(3.0, 0.0)).translate(vec2(2.0, 0.0));
        painter.rect_filled(patch, 3.0, Color32::from_black_alpha(170));
    }
    let shift = if color.is_none() { 2.0 } else { 1.0 };
    painter.galley(at + vec2(shift, 0.0), galley, Color32::WHITE);
}

/// What `taken` (ranges, any order, possibly overlapping) leaves of
/// `from..to`.
fn gaps(from: f32, to: f32, mut taken: Vec<(f32, f32)>) -> Vec<(f32, f32)> {
    taken.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut out = Vec::new();
    let mut at = from;
    for (left, right) in taken {
        if left > at {
            out.push((at, left.min(to)));
        }
        at = at.max(right);
    }
    if at < to {
        out.push((at, to));
    }
    out
}

// ---- the editor's rows ---------------------------------------------------------------

/// Heights of the rows under the video.
const PLAYER_H: f32 = 56.0;
const TOOLS_H: f32 = 48.0;
const RULER_H: f32 = 26.0;
const STRIP_H: f32 = 58.0;
const ROW_H: f32 = 40.0;
/// The column of names and volumes left of the timeline.
const LABEL_W: f32 = 280.0;
/// Pixels per bar of a sound picture.
const WAVE_STEP: f32 = 2.0;

/// Under the video: the time on the left, play with skip back / forward in
/// the middle, the preview's volume and full screen on the right. True when
/// full screen was asked for.
fn player_row(ui: &mut egui::Ui, row: Rect, l: &mut Loaded, mode: TrimMode, theme: &Theme, volume: &mut f32, unmuted: &mut f32) -> bool {
    let c = &theme.colors;
    let p = ui.painter().clone();
    let cy = row.center().y;

    // "00:12.345 / 02:01.000": where the playhead is in this clip.
    let font = egui::FontId::monospace(theme.fonts.mono.max(13.0));
    let now = p.layout_no_wrap(fmt_time(l.probe.time_of(l.playhead)), font.clone(), c.text.0);
    let total = p.layout_no_wrap(format!(" / {}", fmt_time(l.probe.duration())), font, c.text_dim.0);
    let now_w = now.size().x;
    p.galley(pos2(row.left() + 2.0, cy - now.size().y / 2.0), now, c.text.0);
    p.galley(pos2(row.left() + 2.0 + now_w, cy - total.size().y / 2.0), total, c.text_dim.0);

    // Play, round and bright, between skip back and skip forward.
    let several = l.pieces.len() > 1;
    let play = Rect::from_center_size(pos2(row.center().x, cy), vec2(40.0, 40.0));
    let pr = ui.interact(play, egui::Id::unique("editor-play"), Sense::click());
    let playing = l.playing.is_some();
    pr.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, if playing { "Pause" } else { "Play" }));
    let fill = if pr.is_pointer_button_down_on() { c.text.0.gamma_multiply(0.8) } else if pr.hovered() { c.text.0 } else { c.text.0.gamma_multiply(0.92) };
    p.circle_filled(play.center(), 19.0, fill);
    if playing {
        icon_pause(&p, play.shrink(13.0), c.background.0);
    } else {
        icon_play(&p, play.shrink(12.5).translate(vec2(1.5, 0.0)), c.background.0);
    }
    let tip = if several { "Play / pause (Space). Plays through the pieces in order." } else { "Play / pause (Space)" };
    if pr.on_hover_text(tip).on_hover_cursor(CursorIcon::PointingHand).clicked() {
        toggle_play(l, mode);
    }
    let back = Rect::from_center_size(pos2(play.left() - 28.0, cy), vec2(34.0, 34.0));
    if tool_at(ui, back, "editor-skip-back", &icon_skip_back, true, "To the piece's start, or the piece before (Home)", c).clicked() {
        let first = l.piece().first(mode);
        if l.playhead <= first && l.sel > 0 {
            l.playing = None;
            l.select(l.sel - 1, mode);
        } else {
            stop_and_seek(l, first);
        }
    }
    let fwd = Rect::from_center_size(pos2(play.right() + 28.0, cy), vec2(34.0, 34.0));
    if tool_at(ui, fwd, "editor-skip-fwd", &icon_skip_fwd, true, "To the piece's end, or the next piece (End)", c).clicked() {
        let end = l.piece().end;
        if l.playhead >= end && l.sel + 1 < l.pieces.len() {
            l.playing = None;
            l.select(l.sel + 1, mode);
        } else {
            stop_and_seek(l, end);
        }
    }

    // Full screen at the right edge; the speaker before it, with a volume
    // slider while the mouse is near.
    let full = Rect::from_center_size(pos2(row.right() - 18.0, cy), vec2(34.0, 34.0));
    let go_full = tool_at(ui, full, "editor-full", &icon_expand, true, "Full screen (F, or double-click the video)", c).clicked();
    if l.probe.audio_tracks > 0 {
        let spk = Rect::from_center_size(pos2(full.left() - 22.0, cy), vec2(34.0, 34.0));
        let slider = Rect::from_min_max(pos2(spk.left() - 96.0, cy - 9.0), pos2(spk.left() - 4.0, cy + 9.0));
        let id = egui::Id::unique("editor-preview-volume");
        let near = ui.ctx().is_being_dragged(id) || ui.rect_contains_pointer(slider.union(spk).expand(6.0));
        let muted = *volume <= 0.0;
        let tip = if muted { "Unmute the preview" } else { "Mute the preview (the saved clip keeps its sound)" };
        let s = tool_at(ui, spk, "editor-mute", &|p: &egui::Painter, r: Rect, col: Color32| icon_speaker(p, r.shrink(1.0), col, muted), true, tip, c);
        if s.clicked() {
            *volume = if *volume > 0.0 {
                *unmuted = *volume;
                0.0
            } else {
                unmuted.max(0.1)
            };
        }
        if near {
            let mut v = *volume;
            let r = level_slider(ui, slider, id, &mut v, 1.0, c.text.0, c);
            if r.changed() {
                *volume = v;
            }
            r.on_hover_text(format!("Preview volume {:.0} % (doesn't change the clip)", v * 100.0));
        }
    }
    go_full
}

/// A sound track of the edit, with its volume in the saved clip.
#[derive(Clone, PartialEq)]
enum Track {
    /// All of the clip's sound.
    All,
    Mic,
    /// The PC's sound, in clips recorded before apps had tracks.
    Pc,
    App(String),
}

impl Track {
    fn volume(&self, mix: &Mix) -> f32 {
        match self {
            Track::All => mix.clip,
            Track::Mic => mix.mic,
            Track::Pc => mix.pc,
            Track::App(name) => mix.app(name),
        }
    }

    fn set_volume(&self, mix: &mut Mix, v: f32) {
        match self {
            Track::All => mix.clip = v,
            Track::Mic => mix.mic = v,
            Track::Pc => mix.pc = v,
            Track::App(name) => *mix.app_mut(name) = v,
        }
    }

    /// Which of `probe`'s sound tracks this is (None: the clip has no such
    /// track).
    fn index_in(&self, probe: &ClipProbe) -> Option<usize> {
        match self {
            Track::All => (probe.audio_tracks > 0).then_some(0),
            Track::Pc => probe.separate_audio.then_some(1),
            Track::Mic => probe.separate_audio.then_some(2),
            Track::App(name) => probe.apps().iter().position(|a| a == name).map(|i| crate::audio::TRACK_NAMES.len() + i),
        }
    }
}

/// A row under the timeline: a track, its name, its badge and color.
struct Row {
    track: Track,
    name: String,
    letter: String,
    color: Color32,
}

/// The rows for the edit's clips: your voice, then each app (in the order
/// the pieces have them), then the PC sound of older clips. None for clips
/// recorded with all their sound on one track.
fn track_rows(pieces: &[Piece], dark: bool) -> Vec<Row> {
    let mut rows = Vec::new();
    if !pieces.iter().any(|p| p.probe.separate_audio) {
        return rows;
    }
    let hex = |light: u32, dark_: u32| {
        let v = if dark { dark_ } else { light };
        Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
    };
    // (light theme, dark theme)
    const APPS: [(u32, u32); 6] = [(0x0284c7, 0x38bdf8), (0xd97706, 0xfbbf24), (0xdb2777, 0xf472b6), (0x7c3aed, 0xa78bfa), (0x0d9488, 0x2dd4bf), (0xea580c, 0xfb923c)];
    rows.push(Row { track: Track::Mic, name: "Microphone".into(), letter: "M".into(), color: hex(0x16a34a, 0x4ade80) });
    let mut apps: Vec<&str> = Vec::new();
    for p in pieces {
        for a in p.probe.apps() {
            if !apps.contains(&a.as_str()) {
                apps.push(a);
            }
        }
    }
    // "Other apps" last, also when a later clip brings more apps.
    apps.sort_by_key(|a| *a == crate::audio::OTHER_APPS);
    let mut i = 0;
    for name in &apps {
        let (letter, color) = if *name == crate::audio::OTHER_APPS {
            ("+".to_string(), hex(0x6b7280, 0x9ca3af))
        } else {
            let (l, d) = APPS[i % APPS.len()];
            i += 1;
            (name.chars().next().unwrap_or('?').to_uppercase().to_string(), hex(l, d))
        };
        rows.push(Row { track: Track::App(name.to_string()), name: name.to_string(), letter, color });
    }
    if pieces.iter().any(|p| p.probe.separate_audio && p.probe.apps().is_empty()) {
        let name = if apps.is_empty() { "PC sound" } else { "PC sound (older clips)" };
        rows.push(Row { track: Track::Pc, name: name.into(), letter: "P".into(), color: hex(0x64748b, 0x94a3b8) });
    }
    rows
}

/// A row's label left of the timeline: its badge, its name, its volume in
/// the saved clip (a slider and the percentage), or "No sound".
fn track_label(ui: &mut egui::Ui, rect: Rect, theme: &Theme, row: &Row, all: bool, icons: &mut Icons, value: Option<&mut f32>) {
    let c = &theme.colors;
    let p = ui.painter().clone();
    let cy = rect.center().y;
    let badge = Rect::from_min_size(pos2(rect.left() + 2.0, cy - 11.0), vec2(22.0, 22.0));
    if all {
        p.rect_filled(badge, 6.0, c.widget_active.0);
        p.text(badge.center(), egui::Align2::CENTER_CENTER, "\u{03a3}", egui::FontId::proportional(14.0), c.text.0);
    } else {
        row_icon(ui, &p, badge, row, icons, theme);
    }
    const PCT_W: f32 = 38.0;
    let slider_w = ((rect.width() - 30.0) * 0.32).clamp(56.0, 84.0);
    let pct_right = rect.right() - 12.0;
    let slider = Rect::from_min_max(pos2(pct_right - PCT_W - 6.0 - slider_w, cy - 9.0), pos2(pct_right - PCT_W - 6.0, cy + 9.0));
    let name_x = badge.right() + 9.0;
    let name_w = (slider.left() - 10.0 - name_x).max(10.0);
    let g = super::widgets::one_line(&p, row.name.clone(), egui::FontId::proportional(theme.fonts.body), c.text.0, name_w);
    let name_rect = Rect::from_min_size(pos2(name_x, cy - g.size().y / 2.0), g.size());
    p.galley(name_rect.min, g, c.text.0);
    ui.interact(name_rect, egui::Id::unique(("editor-track-name", &row.name)), Sense::hover()).on_hover_text(&row.name);
    match value {
        Some(v) => {
            let id = egui::Id::unique(("editor-volume", &row.name));
            let color = if all { c.text.0 } else { row.color };
            let r = level_slider(ui, slider, id, v, Mix::MAX, color, c);
            let tip = if all {
                "How loud all of the clip's sound is in the saved clip. Double-click: as recorded.".to_string()
            } else {
                format!("How loud {} is in the saved clip. Double-click: as recorded.", row.name)
            };
            r.on_hover_text(tip);
            let pct = format!("{:.0}%", *v * 100.0);
            let color = if *v > 1.0 { c.warning.0 } else { c.text_dim.0 };
            p.text(pos2(pct_right, cy), egui::Align2::RIGHT_CENTER, pct, egui::FontId::proportional(theme.fonts.small.max(12.0)), color);
        }
        None => {
            p.text(pos2(slider.left(), cy), egui::Align2::LEFT_CENTER, "No sound", egui::FontId::proportional(theme.fonts.small.max(12.0)), c.text_dim.0);
        }
    }
}

/// A row's icon: the app's own (saved by the recorder when it captured
/// the app), else its initial on the row's color; a microphone for your
/// voice, a grid for other apps, a speaker for the PC sound.
fn row_icon(ui: &egui::Ui, p: &egui::Painter, badge: Rect, row: &Row, icons: &mut Icons, theme: &Theme) {
    let c = &theme.colors;
    let letter = |p: &egui::Painter| {
        p.rect_filled(badge, 6.0, row.color);
        let ink = if theme.dark { Color32::from_black_alpha(220) } else { Color32::WHITE };
        p.text(badge.center(), egui::Align2::CENTER_CENTER, &row.letter, egui::FontId::new(12.5, crate::themes::brand_bold_family()), ink);
    };
    match &row.track {
        Track::App(name) if name == crate::audio::OTHER_APPS => {
            let s = badge.shrink(4.0);
            let cell = (s.width() - 2.0) / 2.0;
            for (x, y) in [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
                let min = s.min + vec2(x * (cell + 2.0), y * (cell + 2.0));
                p.rect_filled(Rect::from_min_size(min, vec2(cell, cell)), 2.0, row.color);
            }
        }
        Track::App(name) => {
            match app_icon(ui.ctx(), icons, name) {
                Some((t, _)) => {
                    p.image(t.id(), badge, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
                }
                None => letter(p),
            }
        }
        Track::Mic => {
            // A microphone: capsule, cradle, stand.
            let u = badge.width() / 20.0;
            let at = |x: f32, y: f32| badge.center() + vec2(x, y) * u;
            let stroke = Stroke::new(1.8 * u.max(0.75), row.color);
            p.rect_filled(Rect::from_min_max(at(-3.5, -9.0), at(3.5, 3.0)), 3.5 * u, row.color);
            let cradle: Vec<Pos2> = (0..=12).map(|i| std::f32::consts::PI * i as f32 / 12.0).map(|a| at(-6.5 * a.cos(), 6.5 * a.sin() - 0.5)).collect();
            p.add(egui::Shape::line(cradle, stroke));
            p.line_segment([at(0.0, 6.0), at(0.0, 9.5)], stroke);
        }
        Track::Pc => super::chrome::paint_icon(p, badge, super::chrome::Icon::Sound, c.text_dim.0),
        Track::All => letter(p),
    }
}

/// `name`'s icon as saved by the recorder (loaded once).
fn app_icon<'a>(ctx: &egui::Context, icons: &'a mut Icons, name: &str) -> Option<&'a (TextureHandle, Option<Color32>)> {
    icons
        .entry(name.to_string())
        .or_insert_with(|| {
            let (w, h, rgba) = read_icon(&crate::audio::icons::path_for(name))?;
            let img = egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba);
            Some((ctx.load_texture(format!("app-icon-{name}"), img, TextureOptions::LINEAR), icon_color(&rgba)))
        })
        .as_ref()
}

/// The color an icon (RGBA pixels) mostly is, from its colorful pixels;
/// None when it's mostly gray, white or black.
fn icon_color(rgba: &[u8]) -> Option<Color32> {
    let (mut sum, mut weight, mut opaque) = ([0.0f32; 3], 0.0f32, 0usize);
    for px in rgba.as_chunks::<4>().0.iter().filter(|px| px[3] > 128) {
        opaque += 1;
        let [r, g, b] = [px[0], px[1], px[2]].map(|v| f32::from(v) / 255.0);
        let max = r.max(g).max(b);
        let sat = if max > 0.0 { (max - r.min(g).min(b)) / max } else { 0.0 };
        let w = sat * sat * max;
        for (s, v) in sum.iter_mut().zip([r, g, b]) {
            *s += w * v;
        }
        weight += w;
    }
    if opaque == 0 || weight < 0.08 * opaque as f32 {
        return None;
    }
    let [r, g, b] = sum.map(|s| s / weight);
    Some(Color32::from_rgb((r * 255.0) as u8, (g * 255.0) as u8, (b * 255.0) as u8))
}

/// An icon's color made to read on the theme: bright enough on a dark
/// one, dark enough on a light one.
fn for_theme(color: Color32, dark: bool) -> Color32 {
    let max = color.r().max(color.g()).max(color.b()).max(1) as f32;
    let target = if dark { max.max(215.0) } else { max.min(185.0) };
    let k = target / max;
    let f = |v: u8| (f32::from(v) * k).round().min(255.0) as u8;
    Color32::from_rgb(f(color.r()), f(color.g()), f(color.b()))
}

/// A saved app icon (a small RGBA PNG).
fn read_icon(path: &std::path::Path) -> Option<(u32, u32, Vec<u8>)> {
    let decoder = png::Decoder::new(std::io::BufReader::new(std::fs::File::open(path).ok()?));
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    (info.color_type == png::ColorType::Rgba && info.width <= 256 && info.height <= 256)
        .then(|| (info.width, info.height, buf[..(info.width * info.height * 4) as usize].to_vec()))
}

/// "Balance sound": brings your voice and each app to about the same
/// loudness in one click (their sliders move; you can still change them),
/// then offers to undo it until a slider is moved.
fn balance_button(ui: &mut egui::Ui, theme: &Theme, l: &mut Loaded, rows: &[Row], mode: TrimMode) {
    if let Some((before, _, left)) = l.balanced.as_ref().filter(|(_, after, _)| *after == l.mix) {
        let (before, tip) = (before.clone(), format!("Put the volumes back the way they were.{left}"));
        let b = button(ui, theme, "Undo balance", Look::Plain, Some(&icon_undo), true);
        if b.on_hover_text(tip).clicked() {
            // (`balanced` stays: the button is right again after Ctrl+Z.)
            l.edit(|l| l.mix = before);
            if l.balanced.as_ref().is_some_and(|b| b.1 == l.mix) {
                l.balanced = None; // it had changed nothing
            }
        }
        return;
    }
    let reading = l.pieces.iter().any(|p| l.waves.iter().any(|(q, w)| Arc::ptr_eq(q, &p.probe) && w.running()));
    let has_sound = !reading && has_sound(l, rows);
    let tip = if reading {
        "Reading the clip's sound..."
    } else if !has_sound {
        "These tracks have no sound to balance (tracks at 0 % stay muted)"
    } else {
        "Makes your voice and each app about as loud as each other, in the parts you keep. Tracks at 0 % stay muted. You can still move the sliders after."
    };
    let b = button(ui, theme, "Balance sound", Look::Outline, Some(&icon_balance), has_sound);
    if b.on_hover_text(tip).clicked() {
        l.edit(|l| balance_sound(l, rows, mode));
    }
}

/// The track is turned all the way down: Balance sound leaves it there.
fn is_muted(l: &Loaded, row: &Row) -> bool {
    row.track.volume(&l.mix) <= 0.0
}

/// The lines the Undo balance tip adds about tracks it left alone ("" when
/// every track was balanced), each starting on a new line.
fn left_alone(muted: &[&str], quiet: &[&str], silent: &[&str]) -> String {
    let mut out = String::new();
    if !muted.is_empty() {
        out += &format!("\n\n{} stayed muted (0 %).", muted.join(", "));
    }
    if !quiet.is_empty() {
        out += &format!("\n\n{} stayed as it was: far quieter than the rest, so it counts as background.", quiet.join(", "));
    }
    if !silent.is_empty() {
        out += &format!("\n\n{} stayed as it was: no sound in the parts you keep.", silent.join(", "));
    }
    out
}

/// Whether any row's track that isn't muted has sound (louder than -50 dB)
/// in the clips read so far; worked out again only when another clip has
/// been read or a track is muted or turned up.
fn has_sound(l: &mut Loaded, rows: &[Row]) -> bool {
    let done = l.waves.len();
    let muted: Vec<bool> = rows.iter().map(|r| is_muted(l, r)).collect();
    if let Some((n, m, yes)) = &l.sound_check
        && *n == done
        && *m == muted
    {
        return *yes;
    }
    let loud = crate::trimmer::waves::level_of(10f32.powf(-50.0 / 20.0));
    let yes = l.waves.iter().any(|(probe, w)| {
        let tracks: Vec<usize> = rows.iter().zip(&muted).filter(|(_, m)| !**m).filter_map(|(r, _)| r.track.index_in(probe)).collect();
        w.with_rms(|all| tracks.iter().any(|&i| all.get(i).is_some_and(|t| t.iter().any(|v| *v > loud))))
    });
    l.sound_check = Some((done, muted, yes));
    yes
}

/// How loud each row's track is (dB) over the parts of the clips the edit
/// keeps; None for a track with no sound there.
fn rows_loudness(l: &Loaded, rows: &[Row], mode: TrimMode) -> Vec<Option<f32>> {
    let per = crate::trimmer::waves::PER_SECOND;
    rows.iter()
        .map(|row| {
            let mut parts: Vec<Vec<u8>> = Vec::new();
            for p in &l.pieces {
                let Some(i) = row.track.index_in(&p.probe) else { continue };
                let Some((_, w)) = l.waves.iter().find(|(q, _)| Arc::ptr_eq(q, &p.probe)) else { continue };
                let off = p.probe.video_offset;
                let a = ((p.probe.time_of(p.first(mode)) + off).max(0.0) * per).floor() as usize;
                let b = ((p.probe.time_of(p.end) + p.probe.frame_duration() + off).max(0.0) * per).ceil() as usize;
                w.with_rms(|all| {
                    if let Some(t) = all.get(i) {
                        let b = b.min(t.len());
                        if a < b {
                            parts.push(t[a..b].to_vec());
                        }
                    }
                });
            }
            let parts: Vec<&[u8]> = parts.iter().map(Vec::as_slice).collect();
            crate::trimmer::waves::loudness(&parts)
        })
        .collect()
}

/// Sets each row's volume so the tracks end up about equally loud. Muted
/// tracks stay muted (and don't count for the others): a voice turned off
/// must not come back.
fn balance_sound(l: &mut Loaded, rows: &[Row], mode: TrimMode) {
    let mut loud = rows_loudness(l, rows, mode);
    let mut muted = Vec::new();
    for (row, loud) in rows.iter().zip(&mut loud) {
        if is_muted(l, row) {
            *loud = None;
            muted.push(row.name.as_str());
        }
    }
    let gains: Vec<Option<f32>> = crate::trimmer::waves::balance(&loud, &vec![Mix::MAX; loud.len()])
        .into_iter()
        .map(|g| g.map(|g| (g.max(0.05) * 100.0).round() / 100.0))
        .collect();
    if gains.iter().all(Option::is_none) {
        return;
    }
    let before = l.mix.clone();
    let (mut quiet, mut silent) = (Vec::new(), Vec::new());
    for ((row, gain), loud) in rows.iter().zip(gains).zip(&loud) {
        match (gain, loud) {
            (Some(g), _) => row.track.set_volume(&mut l.mix, g),
            (None, Some(_)) => quiet.push(row.name.as_str()),
            (None, None) if muted.contains(&row.name.as_str()) => {}
            (None, None) => silent.push(row.name.as_str()),
        }
    }
    l.balanced = Some((before, l.mix.clone(), left_alone(&muted, &quiet, &silent)));
}

/// A thin slider from 0 to `max` (a mark at 1 = 100 %, which it snaps to;
/// double-click: back to 100 %).
fn level_slider(ui: &mut egui::Ui, rect: Rect, id: egui::Id, value: &mut f32, max: f32, color: Color32, c: &Colors) -> egui::Response {
    let mut resp = ui.interact(rect, id, Sense::click_and_drag());
    resp.widget_info(|| egui::WidgetInfo::slider(true, f64::from(*value) * 100.0, "Volume"));
    let rail = Rect::from_min_max(pos2(rect.left() + 6.0, rect.center().y - 2.0), pos2(rect.right() - 6.0, rect.center().y + 2.0));
    if let Some(at) = resp.interact_pointer_pos().filter(|_| resp.is_pointer_button_down_on() || resp.dragged()) {
        let t = ((at.x - rail.left()) / rail.width()).clamp(0.0, 1.0);
        let mut v = (t * max * 100.0).round() / 100.0;
        if max > 1.0 && (v - 1.0).abs() < 0.04 * max {
            v = 1.0;
        }
        if v != *value {
            *value = v;
            resp.mark_changed();
        }
    }
    if resp.double_clicked() && *value != 1.0 {
        *value = 1.0;
        resp.mark_changed();
    }
    let p = ui.painter();
    p.rect_filled(rail, 2.0, rail_color(c));
    let x = rail.left() + rail.width() * (*value / max).clamp(0.0, 1.0);
    p.rect_filled(Rect::from_min_max(rail.min, pos2(x, rail.bottom())), 2.0, color);
    if max > 1.0 {
        let mark = rail.left() + rail.width() / max;
        p.line_segment([pos2(mark, rail.top() - 3.0), pos2(mark, rail.bottom() + 3.0)], Stroke::new(1.0, c.text_dim.0.gamma_multiply(0.7)));
    }
    let hot = resp.hovered() || resp.dragged();
    p.circle(pos2(x, rail.center().y), if hot { 7.0 } else { 6.0 }, Color32::WHITE, Stroke::new(1.0, c.border.0));
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

/// Runs `add` in a row laid over `rect` (space already taken), without
/// moving the ui's cursor (a scope would: an empty one even moves it up to
/// the row's middle). The space the row's widgets used.
fn overlay(ui: &mut egui::Ui, rect: Rect, rtl: bool, salt: &str, add: impl FnOnce(&mut egui::Ui)) -> Rect {
    let layout = if rtl { egui::Layout::right_to_left(egui::Align::Center) } else { egui::Layout::left_to_right(egui::Align::Center) };
    let mut child = ui.new_child(egui::UiBuilder::new().id_salt(salt).max_rect(rect).layout(layout));
    add(&mut child);
    child.min_rect()
}

fn rail_color(c: &Colors) -> Color32 {
    c.widget_active.0
}

/// The time marks over the timeline ("0:00 ... 2:00"). Click or drag here
/// to move the playhead (playback goes on from there after a click).
fn ruler_ui(ui: &mut egui::Ui, rect: Rect, l: &mut Loaded, mode: TrimMode, c: &Colors) {
    let last = (l.probe.frame_count() - 1).max(1) as f32;
    let x_of = |f: usize| rect.left() + rect.width() * (f as f32 / last);
    let f_of = |x: f32| (((x - rect.left()) / rect.width()).clamp(0.0, 1.0) * last).round() as usize;
    let resp = ui.interact(rect.expand2(vec2(4.0, 0.0)), egui::Id::unique("editor-ruler"), Sense::click_and_drag());
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Slider, true, "Time"));
    let painter = ui.painter_at(rect.expand2(vec2(8.0, 0.0)));
    let dur = l.probe.duration();
    let font = egui::FontId::proportional(11.0);
    let widest = painter.layout_no_wrap(fmt_mark(dur, dur), font.clone(), c.text_dim.0).size().x;
    let (major, minor) = mark_steps(f64::from(rect.width()) / dur.max(0.001), f64::from(widest) + 28.0);
    let per_major = (major / minor).round() as u64;
    let mut i = 0u64;
    while i as f64 * minor <= dur + 1e-6 {
        let t = i as f64 * minor;
        let x = x_of(l.probe.frame_at(t));
        let big = i.is_multiple_of(per_major);
        let h = if big { 7.0 } else { 4.0 };
        let tick = c.text_dim.0.gamma_multiply(if big { 0.9 } else { 0.55 });
        painter.line_segment([pos2(x, rect.bottom() - h), pos2(x, rect.bottom())], Stroke::new(1.0, tick));
        if big {
            let g = painter.layout_no_wrap(fmt_mark(t, dur), font.clone(), c.text_dim.0);
            let left = (x - g.size().x / 2.0).clamp(rect.left(), rect.right() - g.size().x);
            painter.galley(pos2(left, rect.top() + 2.0), g, c.text_dim.0);
        }
        i += 1;
    }

    // Pressed: the playhead follows the mouse (paused meanwhile); let go:
    // the piece there is selected and playback goes on if it was playing.
    if resp.is_pointer_button_down_on() || resp.dragged() {
        if l.scrub_resume.is_none() {
            l.scrub_resume = Some(l.playing.is_some());
            l.playing = None;
        }
        if let Some(p) = resp.interact_pointer_pos() {
            l.playhead = f_of(p.x);
        }
    } else if let Some(resume) = l.scrub_resume.take() {
        if let Some(i) = piece_at(l, l.playhead, mode) {
            l.sel = i; // a piece of the same clip: the preview stays
        }
        if resume {
            toggle_play(l, mode);
        }
    } else if let Some(p) = resp.interact_pointer_pos().filter(|_| resp.clicked()) {
        // A click quicker than a frame.
        let playing = l.playing.is_some();
        l.playing = None;
        l.playhead = f_of(p.x);
        if let Some(i) = piece_at(l, l.playhead, mode) {
            l.sel = i;
        }
        if playing {
            toggle_play(l, mode);
        }
    }
    if let Some(p) = resp.hover_pos() {
        let t = l.probe.time_of(f_of(p.x));
        resp.on_hover_cursor(CursorIcon::PointingHand).on_hover_text_at_pointer(fmt_time(t));
    }
}

/// The piece of the shown clip that has frame `f` (the selected one first).
fn piece_at(l: &Loaded, f: usize, mode: TrimMode) -> Option<usize> {
    let has = |q: &Piece| Arc::ptr_eq(&q.probe, &l.probe) && (q.first(mode)..=q.end).contains(&f);
    if has(l.piece()) {
        return Some(l.sel);
    }
    l.pieces.iter().position(has)
}

/// The timeline's pictures of the clip with the selected piece framed and
/// its two handles: drag a handle to trim (the video follows it). A click
/// selects the piece under it; it never moves the playhead.
fn strip_ui(ui: &mut egui::Ui, track: Rect, l: &mut Loaded, c: &Colors, mode: TrimMode) {
    let last = (l.probe.frame_count() - 1).max(1) as f32;
    let x_of = |f: usize| track.left() + track.width() * (f as f32 / last);
    let f_of = |x: f32| (((x - track.left()) / track.width()).clamp(0.0, 1.0) * last).round() as usize;
    let resp = ui.interact(track.expand2(vec2(6.0, 0.0)), egui::Id::unique("editor-strip"), Sense::click_and_drag());
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Slider, true, "Trim"));
    let painter = ui.painter_at(track.expand2(vec2(8.0, 2.0)));
    const R: f32 = 8.0;
    let ends = |r: Rect| {
        let at = |yes: bool| if yes { R as u8 } else { 0 };
        let (left, right) = (at(r.left() <= track.left() + 0.5), at(r.right() >= track.right() - 0.5));
        egui::CornerRadius { nw: left, sw: left, ne: right, se: right }
    };

    painter.rect_filled(track, R, c.timeline.0);
    let strip = l.strips.last().filter(|s| Arc::ptr_eq(&s.probe, &l.probe) && !s.thumbs.is_empty());
    if let Some(strip) = strip {
        // Pictures side by side, each of the moment it covers; the last one
        // is cut off at the clip's end.
        let shape = l.probe.width.max(1) as f32 / l.probe.height.max(1) as f32;
        let tile = (track.height() * shape).clamp(8.0, track.width().max(8.0));
        let mut left = track.left();
        while left < track.right() - 0.5 {
            let right = (left + tile).min(track.right());
            let r = Rect::from_min_max(pos2(left, track.top()), pos2(right, track.bottom()));
            if let Some(t) = strip.near(f_of(r.center().x)) {
                let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(r.width() / tile, 1.0));
                painter.add(egui::epaint::RectShape::filled(r, ends(r), Color32::WHITE).with_texture(t.id(), uv));
            }
            left += tile;
        }
    }
    // Keyframes as small ticks at the bottom (left out when they'd be a
    // solid comb: long clips have one every second).
    if track.width() / l.probe.keyframes.len().max(1) as f32 >= 6.0 {
        let tick = if strip.is_some() { Color32::from_white_alpha(150) } else { c.text_dim.0 };
        for &k in &l.probe.keyframes {
            let x = x_of(k);
            painter.line_segment([pos2(x, track.bottom() - 5.0), pos2(x, track.bottom())], Stroke::new(1.0, tick));
        }
    }

    // What isn't saved is washed out; other pieces of this clip show a
    // little less so, numbered when there are several.
    let several = l.pieces.len() > 1;
    let piece = l.piece().clone();
    let sel = Rect::from_min_max(pos2(x_of(piece.start), track.top()), pos2(x_of(piece.end), track.bottom()));
    let mut kept = vec![(sel.left(), sel.right())];
    for (i, q) in l.pieces.iter().enumerate() {
        if i == l.sel || !Arc::ptr_eq(&q.probe, &l.probe) {
            continue;
        }
        let r = Rect::from_min_max(pos2(x_of(q.first(mode)), track.top()), pos2(x_of(q.end), track.bottom()));
        kept.push((r.left(), r.right()));
        painter.rect_filled(r, ends(r), if strip.is_some() { c.timeline.0.gamma_multiply(0.35) } else { c.timeline_selection.0.gamma_multiply(0.45) });
        painter.rect_stroke(r, ends(r), Stroke::new(1.0, c.accent.0.gamma_multiply(0.45)), egui::StrokeKind::Inside);
        piece_number(&painter, r.left_top() + vec2(3.0, 2.0), i + 1, if strip.is_some() { None } else { Some(c.text_dim.0) });
    }
    for (left, right) in gaps(track.left(), track.right(), kept) {
        let r = Rect::from_min_max(pos2(left, track.top()), pos2(right, track.bottom()));
        painter.rect_filled(r, ends(r), if strip.is_some() { c.timeline.0.gamma_multiply(0.78) } else { Color32::TRANSPARENT });
    }
    if strip.is_none() {
        painter.rect_filled(sel, ends(sel), c.timeline_selection.0);
    }
    painter.rect_stroke(track, R, Stroke::new(1.0, c.border.0), egui::StrokeKind::Inside);
    painter.rect_stroke(sel, 4.0, Stroke::new(2.0, c.accent.0), egui::StrokeKind::Inside);
    let eff = piece.first(mode);
    if eff != piece.start {
        // Fast mode starts at the keyframe before the handle.
        let x = x_of(eff);
        let dashes = egui::Shape::dashed_line(&[pos2(x, track.top()), pos2(x, track.bottom())], Stroke::new(1.5, c.accent.0), 3.0, 3.0);
        painter.extend(dashes);
    }
    if several {
        piece_number(&painter, sel.left_top() + vec2(9.0, 3.0), l.sel + 1, if strip.is_some() { None } else { Some(c.text.0) });
    }
    let hovering = resp.hover_pos();
    let near = |p: Pos2, f: usize| (p.x - x_of(f)).abs() <= 10.0;
    for (f, which) in [(piece.start, Drag::Start), (piece.end, Drag::End)] {
        let x = x_of(f).clamp(track.left() + 5.0, track.right() - 5.0);
        let handle = Rect::from_center_size(pos2(x, track.center().y), vec2(10.0, track.height() + 6.0));
        let hot = l.drag == Some(which) || (l.drag.is_none() && hovering.is_some_and(|p| near(p, f)));
        painter.rect_filled(handle.expand(if hot { 1.0 } else { 0.0 }), 4.0, c.accent.0);
        for dx in [-1.5, 1.5] {
            let gx = handle.center().x + dx;
            painter.line_segment([pos2(gx, handle.center().y - 6.0), pos2(gx, handle.center().y + 6.0)], Stroke::new(1.0, c.accent_text.0));
        }
    }

    // ---- the mouse ----
    if let Some(p) = hovering {
        if l.drag.is_some() || near(p, piece.start) || near(p, piece.end) {
            ui.ctx().set_cursor_icon(CursorIcon::ResizeHorizontal);
        }
    }
    if resp.drag_started() {
        // Where the button went down: a drag starts a few pixels later.
        if let Some(p) = ui.input(|i| i.pointer.press_origin()).or(resp.interact_pointer_pos()) {
            let drag = if near(p, piece.end) && (p.x >= x_of(piece.end) || !near(p, piece.start)) {
                Some(Drag::End)
            } else if near(p, piece.start) {
                Some(Drag::Start)
            } else {
                None
            };
            if drag.is_some() {
                l.drag_before = Some(l.snapshot());
                l.playing = None;
            }
            l.drag = drag;
        }
    }
    if let (Some(drag), Some(p)) = (l.drag, resp.interact_pointer_pos()) {
        // The video shows the frame at the handle.
        let f = f_of(p.x);
        match drag {
            Drag::Start => {
                l.set_start(f);
                l.playhead = l.piece().start;
            }
            Drag::End => {
                l.set_end(f);
                l.playhead = l.piece().end;
            }
        }
    }
    if resp.drag_stopped() {
        l.drag = None;
        if let Some(before) = l.drag_before.take() {
            l.record(before); // the whole drag is one undo step
        }
    }
    if resp.clicked() {
        if let Some(i) = resp.interact_pointer_pos().and_then(|p| piece_at(l, f_of(p.x), mode)) {
            l.sel = i; // a piece of the same clip: the preview stays
        }
    }
    if l.drag.is_none() && hovering.is_some_and(|p| near(p, piece.start) || near(p, piece.end)) {
        resp.on_hover_text("Drag to trim");
    }
}

/// The x ranges of `track_x` the edit keeps of the shown clip.
fn kept_ranges(l: &Loaded, mode: TrimMode, track_x: egui::Rangef) -> Vec<(f32, f32)> {
    let last = (l.probe.frame_count() - 1).max(1) as f32;
    let x_of = |f: usize| track_x.min + track_x.span() * (f as f32 / last);
    l.pieces.iter().filter(|p| Arc::ptr_eq(&p.probe, &l.probe)).map(|p| (x_of(p.first(mode)), x_of(p.end))).collect()
}

/// One bar height (0..=1) per [`WAVE_STEP`] px of a timeline `width` px
/// wide over all of `probe`, from a track's `levels` at `gain`, with `top`
/// (a height as `waves::height_of` gives it) as the full height; -1 where
/// the levels haven't been read yet.
fn wave_heights(levels: &[u8], probe: &ClipProbe, width: f32, gain: f32, top: f32) -> Vec<f32> {
    let cols = (width / WAVE_STEP).floor().max(1.0) as usize;
    let dur = probe.duration().max(1e-6);
    let per = crate::trimmer::waves::PER_SECOND;
    (0..cols)
        .map(|i| {
            let t0 = (dur * i as f64 / cols as f64 + probe.video_offset).max(0.0);
            let t1 = (dur * (i + 1) as f64 / cols as f64 + probe.video_offset).max(0.0);
            let a = (t0 * per).floor() as usize;
            let b = ((t1 * per).ceil() as usize).max(a + 1);
            match levels.get(a..b.min(levels.len())).and_then(|s| s.iter().max().copied()) {
                Some(peak) => (crate::trimmer::waves::height_of(peak, gain) / top.max(0.01)).min(1.0),
                None => -1.0,
            }
        })
        .collect()
}

/// Smooths a track's bar heights into an outline: each point takes the
/// loudest one near it (so a short word keeps its height), then a short
/// bell-shaped blur rounds it off into a soft shape. Heights not read yet
/// count as silence, and a whisper of noise as none.
fn smooth_wave(h: &[f32]) -> Vec<f32> {
    const WIDEN: isize = 2;
    const WEIGHTS: [f32; 9] = [0.04, 0.08, 0.12, 0.16, 0.2, 0.16, 0.12, 0.08, 0.04];
    let at = |v: &[f32], i: isize| if i < 0 { 0.0 } else { v.get(i as usize).copied().unwrap_or(0.0).max(0.0) };
    let wide: Vec<f32> = (0..h.len() as isize).map(|i| (-WIDEN..=WIDEN).map(|k| at(h, i + k)).fold(0.0, f32::max)).collect();
    let half = WEIGHTS.len() as isize / 2;
    (0..h.len() as isize)
        .map(|i| {
            let v: f32 = WEIGHTS.iter().enumerate().map(|(k, w)| w * at(&wide, i + k as isize - half)).sum();
            if v < 0.03 { 0.0 } else { v }
        })
        .collect()
}

/// A track's sound picture: a soft shape mirrored around a line in the
/// track's color (filled lightly, outlined), dimmer where the edit doesn't
/// keep the clip.
fn draw_wave(p: &egui::Painter, rect: Rect, heights: Option<&[f32]>, color: Color32, c: &Colors, kept: &[(f32, f32)]) {
    p.rect_filled(rect, 6.0, c.timeline.0);
    let mid = rect.center().y;
    let span = rect.x_range().shrink(4.0);
    let kept: Arc<Vec<(f32, f32)>> = Arc::new(kept.to_vec());
    let inside = {
        let kept = kept.clone();
        move |x: f32| kept.iter().any(|&(a, b)| x >= a - 0.5 && x <= b + 0.5)
    };
    let line = |width: f32, on: Color32, off: Color32| {
        let inside = inside.clone();
        egui::epaint::PathStroke::new_uv(width, move |_, at| if inside(at.x) { on } else { off })
    };
    let Some(h) = heights.filter(|h| !h.is_empty()) else {
        p.add(egui::Shape::line(vec![pos2(span.min, mid), pos2(span.max, mid)], line(1.5, color.gamma_multiply(0.5), color.gamma_multiply(0.2))));
        return;
    };
    let v = smooth_wave(h);
    let room = rect.height() / 2.0 - 2.0;
    let step = span.span() / (v.len().max(2) - 1) as f32;
    let fill_on = color.gamma_multiply(0.42);
    let fill_off = color.gamma_multiply(0.12);
    let mut mesh = egui::Mesh::default();
    let mut top = Vec::with_capacity(v.len());
    let mut bottom = Vec::with_capacity(v.len());
    for (i, &h) in v.iter().enumerate() {
        let x = span.min + i as f32 * step;
        let d = h * room;
        let fill = if inside(x) { fill_on } else { fill_off };
        let n = mesh.vertices.len() as u32;
        mesh.colored_vertex(pos2(x, mid - d), fill);
        mesh.colored_vertex(pos2(x, mid + d), fill);
        if i > 0 {
            mesh.add_triangle(n - 2, n - 1, n);
            mesh.add_triangle(n - 1, n, n + 1);
        }
        top.push(pos2(x, mid - d));
        bottom.push(pos2(x, mid + d));
    }
    p.add(egui::Shape::mesh(mesh));
    let edge = line(1.2, color, color.gamma_multiply(0.35));
    p.add(egui::Shape::line(top, edge.clone()));
    p.add(egui::Shape::line(bottom, edge));
    p.add(egui::Shape::line(vec![pos2(span.min, mid), pos2(span.max, mid)], line(1.5, color, color.gamma_multiply(0.35))));
}

/// The playhead: a grip on the time marks and a line down through the rows.
fn draw_playhead(p: &egui::Painter, x: f32, top: f32, bottom: f32, c: &Colors) {
    let color = c.playhead.0;
    p.line_segment([pos2(x, top + 8.0), pos2(x, bottom)], Stroke::new(2.0, color));
    let grip = Rect::from_center_size(pos2(x, top + 5.0), vec2(12.0, 12.0));
    p.add(egui::Shape::convex_polygon(
        vec![grip.left_top(), grip.right_top(), pos2(grip.right(), grip.center().y + 1.0), pos2(x, grip.bottom() + 3.0), pos2(grip.left(), grip.center().y + 1.0)],
        color,
        Stroke::NONE,
    ));
}

/// The pieces as small chips (click one to select it), then arrows that
/// move the selected one earlier or later.
fn piece_chips(ui: &mut egui::Ui, l: &mut Loaded, theme: &Theme, mode: TrimMode) {
    let c = &theme.colors;
    let font = egui::FontId::proportional(theme.fonts.small.max(12.0));
    let mut pick = None;
    let arrows_w = 2.0 * 30.0 + 8.0;
    for (i, piece) in l.pieces.iter().enumerate() {
        let g = ui.painter().layout_no_wrap(format!("{}  {}", i + 1, fmt_length(piece.seconds(mode))), font.clone(), Color32::PLACEHOLDER);
        let size = vec2(g.size().x + 20.0, 28.0);
        if ui.available_width() < size.x + arrows_w + 20.0 {
            ui.label(RichText::new(format!("+{}", l.pieces.len() - i)).color(c.text_dim.0));
            break;
        }
        let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
        let selected = i == l.sel;
        resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, selected, format!("Piece {}", i + 1)));
        let p = ui.painter();
        let fill = if selected { c.timeline_selection.0 } else if resp.hovered() { c.widget_hover.0 } else { c.widget.0 };
        p.rect_filled(rect, 7.0, fill);
        p.rect_stroke(rect, 7.0, Stroke::new(if selected { 1.5 } else { 1.0 }, if selected { c.accent.0 } else { c.border.0 }), egui::StrokeKind::Inside);
        p.galley(pos2(rect.left() + 10.0, rect.center().y - g.size().y / 2.0), g, if selected { c.text.0 } else { c.text_dim.0 });
        let name = piece.probe.path.file_name().unwrap_or_default().to_string_lossy().to_string();
        let first = piece.first(mode);
        let tip = format!(
            "{name}\n{} \u{2013} {}",
            fmt_clock(piece.probe.time_of(first)),
            fmt_clock(piece.probe.time_of(piece.end) + piece.probe.frame_duration())
        );
        if resp.on_hover_text(tip).on_hover_cursor(CursorIcon::PointingHand).clicked() {
            pick = Some(i);
        }
        ui.add_space(4.0);
    }
    ui.add_space(4.0);
    if tool(ui, &icon_left, l.sel > 0, "Move this piece earlier", c).clicked() {
        l.edit(|l| l.move_by(-1));
    }
    if tool(ui, &icon_right, l.sel + 1 < l.pieces.len(), "Move this piece later", c).clicked() {
        l.edit(|l| l.move_by(1));
    }
    if let Some(i) = pick {
        l.playing = None;
        l.select(i, mode);
    }
}

// ---- buttons --------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Look {
    /// Filled like a widget, with a border.
    Plain,
    /// The accent color: the main action.
    Primary,
    /// Just a border.
    Outline,
}

type IconFn<'a> = &'a dyn Fn(&egui::Painter, Rect, Color32);

/// A rounded 32 px button: text, maybe an icon before it.
fn button(ui: &mut egui::Ui, theme: &Theme, text: &str, look: Look, icon: Option<IconFn>, enabled: bool) -> egui::Response {
    let c = &theme.colors;
    let galley = ui.painter().layout_no_wrap(text.to_string(), egui::FontId::proportional(theme.fonts.button), Color32::PLACEHOLDER);
    let icon_w = if icon.is_some() { 20.0 } else { 0.0 };
    let size = vec2(galley.size().x + icon_w + 28.0, 32.0);
    let (id, rect) = ui.allocate_space(size);
    if !enabled {
        // Takes the clicks, or they'd reach the title bar behind it.
        ui.interact(rect, id.with("off"), Sense::click());
    }
    let resp = ui.interact(rect, id, if enabled { Sense::click() } else { Sense::hover() });
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, text));
    let hovered = enabled && resp.hovered();
    let down = enabled && resp.is_pointer_button_down_on();
    let (fill, fg, edge) = match look {
        Look::Primary => {
            let fill = if down { c.accent.0.gamma_multiply(0.85) } else if hovered { c.accent.0.lerp_to_gamma(Color32::WHITE, 0.12) } else { c.accent.0 };
            (fill, c.accent_text.0, None)
        }
        Look::Plain => (if down { c.widget_active.0 } else if hovered { c.widget_hover.0 } else { c.widget.0 }, c.text.0, Some(c.border.0)),
        Look::Outline => (if down { c.widget_active.0 } else if hovered { c.widget_hover.0 } else { Color32::TRANSPARENT }, c.text.0, Some(c.border.0)),
    };
    let alpha = if enabled { 1.0 } else { 0.45 };
    let p = ui.painter();
    p.rect_filled(rect, 8.0, fill.gamma_multiply(alpha));
    if let Some(edge) = edge {
        p.rect_stroke(rect, 8.0, Stroke::new(1.0, edge), egui::StrokeKind::Inside);
    }
    let fg = fg.gamma_multiply(alpha);
    let mut x = rect.left() + 14.0;
    if let Some(icon) = icon {
        icon(p, Rect::from_center_size(pos2(x + 7.0, rect.center().y), vec2(14.0, 14.0)), fg);
        x += icon_w;
    }
    p.galley(pos2(x, rect.center().y - galley.size().y / 2.0), galley, fg);
    if enabled { resp.on_hover_cursor(CursorIcon::PointingHand) } else { resp }
}

/// A 32 px icon button in a row.
fn tool(ui: &mut egui::Ui, icon: IconFn, enabled: bool, tip: &str, c: &Colors) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(32.0, 32.0), if enabled { Sense::click() } else { Sense::hover() });
    paint_tool(ui, rect, &resp, icon, enabled, c);
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, tip));
    let resp = resp.on_hover_text(tip);
    if enabled { resp.on_hover_cursor(CursorIcon::PointingHand) } else { resp }
}

/// An icon button at `rect`.
fn tool_at(ui: &mut egui::Ui, rect: Rect, id: &str, icon: IconFn, enabled: bool, tip: &str, c: &Colors) -> egui::Response {
    let resp = ui.interact(rect, egui::Id::unique(id), if enabled { Sense::click() } else { Sense::hover() });
    paint_tool(ui, rect, &resp, icon, enabled, c);
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, tip));
    let resp = resp.on_hover_text(tip);
    if enabled { resp.on_hover_cursor(CursorIcon::PointingHand) } else { resp }
}

fn paint_tool(ui: &egui::Ui, rect: Rect, resp: &egui::Response, icon: IconFn, enabled: bool, c: &Colors) {
    let p = ui.painter();
    if enabled && resp.hovered() {
        p.rect_filled(rect, 7.0, if resp.is_pointer_button_down_on() { c.widget_active.0 } else { c.widget_hover.0 });
    }
    let fg = if enabled { c.text.0 } else { c.text_dim.0.gamma_multiply(0.55) };
    let side = (rect.width().min(rect.height()) - 14.0).clamp(10.0, 18.0);
    icon(p, Rect::from_center_size(rect.center(), vec2(side, side)), fg);
}

/// "Fast | Precise".
fn segmented(ui: &mut egui::Ui, theme: &Theme, precise: &mut bool) {
    let c = &theme.colors;
    let font = egui::FontId::proportional(theme.fonts.button);
    let parts = [
        ("Fast", false, "Lossless and instant. Starts snap to the keyframe before (one per second)."),
        ("Precise", true, "Frame-exact starts, and joins any clips. Re-encodes with your encoder at a high bitrate (takes a few seconds)."),
    ];
    let galleys: Vec<_> = parts.iter().map(|(t, ..)| ui.painter().layout_no_wrap(t.to_string(), font.clone(), Color32::PLACEHOLDER)).collect();
    let widths: Vec<f32> = galleys.iter().map(|g| g.size().x + 26.0).collect();
    let (rect, _) = ui.allocate_exact_size(vec2(widths.iter().sum::<f32>() + 6.0, 32.0), Sense::hover());
    let p = ui.painter().clone();
    p.rect_filled(rect, 8.0, c.widget.0);
    p.rect_stroke(rect, 8.0, Stroke::new(1.0, c.border.0), egui::StrokeKind::Inside);
    let mut x = rect.left() + 3.0;
    for (((text, value, tip), g), w) in parts.iter().zip(galleys).zip(widths) {
        let r = Rect::from_min_size(pos2(x, rect.top() + 3.0), vec2(w, rect.height() - 6.0));
        x += w;
        let resp = ui.interact(r, egui::Id::unique(("editor-mode", *text)), Sense::click());
        let on = *precise == *value;
        resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::RadioButton, true, on, *text));
        if on {
            p.rect_filled(r, 6.0, c.widget_active.0);
        } else if resp.hovered() {
            p.rect_filled(r, 6.0, c.widget_hover.0);
        }
        p.galley(pos2(r.center().x - g.size().x / 2.0, r.center().y - g.size().y / 2.0), g, if on { c.text.0 } else { c.text_dim.0 });
        if resp.on_hover_text(*tip).on_hover_cursor(CursorIcon::PointingHand).clicked() {
            *precise = *value;
        }
    }
}

/// Why `name` can't be the clip's new name (without the extension): what's
/// wrong, or "" while there's nothing to save yet (empty). None: it can.
fn rename_problem(path: &std::path::Path, name: &str) -> Option<String> {
    let name = name.trim();
    if name.is_empty() {
        return Some(String::new());
    }
    if name.chars().any(|ch| r#"\/:*?"<>|"#.contains(ch) || ch.is_control()) {
        return Some(r#"Names can't use \ / : * ? " < > |"#.into());
    }
    if name.ends_with('.') {
        return Some("Names can't end with a dot.".into());
    }
    let ext = path.extension().map(|e| e.to_string_lossy().into_owned()).unwrap_or_else(|| "mp4".into());
    let to = path.with_file_name(format!("{name}.{ext}"));
    if to != path && to.exists() && !to.to_string_lossy().eq_ignore_ascii_case(&path.to_string_lossy()) {
        return Some("A clip with that name already exists.".into());
    }
    None
}

// ---- icons (line drawings on a 20 x 20 grid) --------------------------------------------

/// The point (x, y) of a 20 x 20 grid centered in `r`, and a line of the
/// grid's weight.
fn grid(r: Rect, color: Color32) -> (impl Fn(f32, f32) -> Pos2, Stroke) {
    let u = r.width() / 20.0;
    let c = r.center();
    (move |x, y| c + vec2(x, y) * u, Stroke::new((1.8 * u).max(1.3), color))
}

fn icon_back(p: &egui::Painter, r: Rect, color: Color32) {
    let (at, s) = grid(r, color);
    p.line(vec![at(3.0, -7.0), at(-4.0, 0.0), at(3.0, 7.0)], s);
}

fn icon_left(p: &egui::Painter, r: Rect, color: Color32) {
    let (at, s) = grid(r, color);
    p.line(vec![at(3.0, -6.0), at(-3.0, 0.0), at(3.0, 6.0)], s);
}

fn icon_right(p: &egui::Painter, r: Rect, color: Color32) {
    let (at, s) = grid(r, color);
    p.line(vec![at(-3.0, -6.0), at(3.0, 0.0), at(-3.0, 6.0)], s);
}

fn icon_check(p: &egui::Painter, r: Rect, color: Color32) {
    let (at, s) = grid(r, color);
    p.line(vec![at(-7.0, 0.5), at(-2.5, 5.0), at(7.0, -5.5)], s);
}

fn icon_x(p: &egui::Painter, r: Rect, color: Color32) {
    let (at, s) = grid(r, color);
    p.line_segment([at(-6.0, -6.0), at(6.0, 6.0)], s);
    p.line_segment([at(-6.0, 6.0), at(6.0, -6.0)], s);
}

fn icon_plus(p: &egui::Painter, r: Rect, color: Color32) {
    let (at, s) = grid(r, color);
    p.line_segment([at(0.0, -7.0), at(0.0, 7.0)], s);
    p.line_segment([at(-7.0, 0.0), at(7.0, 0.0)], s);
}

fn icon_folder(p: &egui::Painter, r: Rect, color: Color32) {
    let (at, s) = grid(r, color);
    p.add(egui::Shape::closed_line(vec![at(-8.0, -6.0), at(-2.5, -6.0), at(-0.5, -3.5), at(8.0, -3.5), at(8.0, 6.5), at(-8.0, 6.5)], s));
}

/// An arrow curling back (undo), or forward (`mirror`: redo).
fn curl(p: &egui::Painter, r: Rect, color: Color32, mirror: bool) {
    let (at, s) = grid(r, color);
    let m = if mirror { -1.0 } else { 1.0 };
    let at = |x: f32, y: f32| at(x * m, y);
    let mut body = vec![at(-6.0, -3.0)];
    body.extend((0..=12).map(|i| {
        let a = -std::f32::consts::FRAC_PI_2 + std::f32::consts::PI * i as f32 / 12.0;
        at(2.0 + 4.5 * a.cos(), 1.5 + 4.5 * a.sin())
    }));
    body.push(at(-4.0, 6.0));
    p.line(body, s);
    p.line(vec![at(-3.0, -6.5), at(-6.5, -3.0), at(-3.0, 0.5)], s);
}

/// Three level sliders at one height: sound balanced.
fn icon_balance(p: &egui::Painter, r: Rect, color: Color32) {
    let (at, s) = grid(r, color);
    for (x, knob) in [(-6.0, 2.5), (0.0, -3.0), (6.0, 1.0)] {
        p.line_segment([at(x, -8.0), at(x, 8.0)], s);
        p.circle_filled(at(x, knob), s.width * 1.6, color);
    }
}

fn icon_undo(p: &egui::Painter, r: Rect, color: Color32) {
    curl(p, r, color, false);
}

fn icon_redo(p: &egui::Painter, r: Rect, color: Color32) {
    curl(p, r, color, true);
}

fn icon_scissors(p: &egui::Painter, r: Rect, color: Color32) {
    super::chrome::paint_icon(p, r, super::chrome::Icon::Scissors, color);
}

/// "[←": the piece starts here (or "→]", `end`: it ends here).
fn bracket(p: &egui::Painter, r: Rect, color: Color32, end: bool) {
    let (at, s) = grid(r, color);
    let m = if end { -1.0 } else { 1.0 };
    let at = |x: f32, y: f32| at(x * m, y);
    p.line(vec![at(-4.0, -7.5), at(-7.5, -7.5), at(-7.5, 7.5), at(-4.0, 7.5)], s);
    p.line_segment([at(7.5, 0.0), at(-3.0, 0.0)], s);
    p.line(vec![at(0.5, -3.5), at(-3.0, 0.0), at(0.5, 3.5)], s);
}

fn icon_set_start(p: &egui::Painter, r: Rect, color: Color32) {
    bracket(p, r, color, false);
}

fn icon_set_end(p: &egui::Painter, r: Rect, color: Color32) {
    bracket(p, r, color, true);
}

fn icon_trash(p: &egui::Painter, r: Rect, color: Color32) {
    let (at, s) = grid(r, color);
    p.line_segment([at(-7.5, -5.0), at(7.5, -5.0)], s);
    p.line(vec![at(-2.5, -5.0), at(-2.5, -7.5), at(2.5, -7.5), at(2.5, -5.0)], s);
    p.line(vec![at(-5.5, -5.0), at(-4.5, 7.5), at(4.5, 7.5), at(5.5, -5.0)], s);
    p.line_segment([at(-1.5, -1.5), at(-1.5, 4.0)], s);
    p.line_segment([at(1.5, -1.5), at(1.5, 4.0)], s);
}

/// "|◀" (or "▶|", `fwd`).
fn skip(p: &egui::Painter, r: Rect, color: Color32, fwd: bool) {
    let (at, s) = grid(r, color);
    let m = if fwd { -1.0 } else { 1.0 };
    let at = |x: f32, y: f32| at(x * m, y);
    p.line_segment([at(-6.5, -6.5), at(-6.5, 6.5)], Stroke::new(s.width * 1.2, color));
    let tri = vec![at(6.5, -6.5), at(6.5, 6.5), at(-4.0, 0.0)];
    p.add(egui::Shape::convex_polygon(if fwd { tri.into_iter().rev().collect() } else { tri }, color, Stroke::NONE));
}

fn icon_skip_back(p: &egui::Painter, r: Rect, color: Color32) {
    skip(p, r, color, false);
}

fn icon_skip_fwd(p: &egui::Painter, r: Rect, color: Color32) {
    skip(p, r, color, true);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_round_up_to_the_next_minute() {
        assert_eq!(fmt_time(599.9999), "10:00.000");
        assert_eq!(fmt_time(59.9994), "00:59.999");
        assert_eq!(fmt_time(65.25), "01:05.250");
        assert_eq!(fmt_time(-1.0), "00:00.000");
    }

    #[test]
    fn the_rest_of_the_track_is_washed_out() {
        assert_eq!(gaps(0.0, 100.0, vec![(20.0, 40.0)]), [(0.0, 20.0), (40.0, 100.0)]);
        assert_eq!(gaps(0.0, 100.0, vec![(60.0, 100.0), (0.0, 30.0)]), [(30.0, 60.0)]);
        // Overlapping pieces (Fast mode can start one before the last ends).
        assert_eq!(gaps(0.0, 100.0, vec![(10.0, 50.0), (40.0, 45.0)]), [(0.0, 10.0), (50.0, 100.0)]);
        assert!(gaps(0.0, 100.0, vec![(0.0, 100.0)]).is_empty());
    }

    fn clip(name: &str, frames: usize) -> Arc<ClipProbe> {
        Arc::new(ClipProbe {
            path: PathBuf::from(name),
            width: 1920,
            height: 1080,
            fps: 60.0,
            times: (0..frames).map(|i| i as f64 / 60.0).collect(),
            keyframes: (0..frames).step_by(60).collect(),
            bytes: 0,
            video_offset: 0.0,
            audio_tracks: 1,
            video_format: String::new(),
            audio_formats: Vec::new(),
            separate_audio: false,
            track_names: Vec::new(),
            title: None,
        })
    }

    #[test]
    fn cut_out_the_middle_then_add_and_reorder_a_clip() {
        let mode = TrimMode::Precise;
        let mut l = Loaded::new(clip("a.mp4", 600));
        // Split at 2 s and at 4 s, remove the middle: 0-119 and 240-599 stay.
        l.playhead = 120;
        assert!(l.split(mode));
        l.playhead = 240;
        assert!(l.split(mode));
        assert_eq!(l.sel, 2);
        l.select(1, mode);
        l.remove(mode);
        let ranges: Vec<_> = l.pieces.iter().map(|p| (p.start, p.end)).collect();
        assert_eq!(ranges, [(0, 119), (240, 599)]);
        // The selection moved to the piece after the removed one.
        assert_eq!((l.sel, l.playhead), (1, 240));
        // Splitting outside the piece does nothing.
        l.playhead = 50;
        assert!(!l.split(mode));

        // Fast mode splits on the keyframe before the playhead (no frames
        // in both halves); not at all within a piece's first second.
        let mut f = Loaded::new(clip("c.mp4", 600));
        f.playhead = 150;
        assert_eq!(f.split_point(TrimMode::Fast), Some(120));
        assert!(f.split(TrimMode::Fast));
        assert_eq!((f.pieces[0].end, f.pieces[1].start, f.playhead), (119, 120, 120));
        f.playhead = 150;
        assert_eq!(f.split_point(TrimMode::Fast), None);
        assert_eq!(f.split_point(TrimMode::Precise), Some(150));

        // Another clip: selecting it switches the preview to it.
        l.pieces.push(Piece::whole(clip("b.mp4", 300)));
        l.select(2, mode);
        assert_eq!(l.probe.path, PathBuf::from("b.mp4"));
        assert_eq!(l.paths(), [PathBuf::from("a.mp4"), PathBuf::from("b.mp4")]);
        l.move_by(-1);
        l.move_by(-1);
        assert_eq!(l.sel, 0);
        assert_eq!(l.pieces[0].probe.path, PathBuf::from("b.mp4"));
        l.move_by(-1); // already first
        assert_eq!(l.sel, 0);
        // End handle can't go before the start or past the clip.
        l.set_end(10_000);
        assert_eq!(l.piece().end, 299);
        l.set_start(299);
        assert_eq!(l.piece().start, 298);
    }

    #[test]
    fn undo_and_redo_edits() {
        let mode = TrimMode::Precise;
        let mut l = Loaded::new(clip("a.mp4", 600));
        // Nothing to undo yet; an edit that changes nothing isn't recorded.
        assert!(!l.undo(mode));
        l.playhead = 0;
        l.edit(|l| l.set_start(0));
        assert!(l.undo.is_empty());
        // Split, then cut the end: two steps.
        l.playhead = 120;
        assert!(l.edit(|l| l.split(mode)));
        l.playhead = 300;
        l.edit(|l| l.set_end(300));
        let ranges = |l: &Loaded| l.pieces.iter().map(|p| (p.start, p.end)).collect::<Vec<_>>();
        assert_eq!(ranges(&l), [(0, 119), (120, 300)]);
        assert!(l.undo(mode));
        assert_eq!(ranges(&l), [(0, 119), (120, 599)]);
        assert!(l.undo(mode));
        assert_eq!(ranges(&l), [(0, 599)]);
        assert_eq!(l.playhead, 120); // where it was before the split
        assert!(!l.undo(mode));
        assert!(l.redo(mode));
        assert!(l.redo(mode));
        assert_eq!(ranges(&l), [(0, 119), (120, 300)]);
        assert!(!l.redo(mode));
        // A new edit after an undo drops what could be redone.
        l.undo(mode);
        l.edit(|l| l.remove(mode));
        assert!(l.redo.is_empty());
        // Undoing an added clip goes back to the first clip's preview.
        let b = clip("b.mp4", 300);
        l.edit(|l| {
            l.pieces.push(Piece::whole(b.clone()));
            l.select(l.pieces.len() - 1, mode);
        });
        assert_eq!(l.probe.path, PathBuf::from("b.mp4"));
        l.undo(mode);
        assert_eq!(l.probe.path, PathBuf::from("a.mp4"));
        assert_eq!(l.paths(), [PathBuf::from("a.mp4")]);
    }

    #[test]
    fn undo_covers_the_volumes() {
        let mode = TrimMode::Precise;
        let mut l = Loaded::new(clip("a.mp4", 600));
        // One frame with a slider at `v`.
        let slide = |l: &mut Loaded, v: f32, held: bool| {
            let before = l.mix.clone();
            l.mix.mic = v;
            l.volumes_drawn(before, held);
        };
        l.playhead = 120;
        l.edit(|l| l.split(mode));
        // A whole drag is one step, also when the button is let go later.
        for v in [0.9, 0.6, 0.3, 0.3] {
            slide(&mut l, v, true);
        }
        assert_eq!(l.undo.len(), 1);
        slide(&mut l, 0.3, false);
        slide(&mut l, 0.3, false);
        assert_eq!(l.undo.len(), 2);
        // The volume comes back first, then the cut.
        assert!(l.undo(mode));
        assert_eq!((l.mix.mic, l.pieces.len()), (1.0, 2));
        assert!(l.undo(mode));
        assert_eq!((l.mix.mic, l.pieces.len()), (1.0, 1));
        assert!(l.redo(mode) && l.redo(mode) && !l.redo(mode));
        assert_eq!((l.mix.mic, l.pieces.len()), (0.3, 2));
        // Undoing only a volume leaves the playhead (and playback) alone.
        l.playhead = 300;
        l.playing = Some((Instant::now(), 300));
        assert!(l.undo(mode));
        assert!(l.playing.is_some() && l.playhead == 300);
        // A double-click: its first click moves the slider, the second one
        // resets it. One step in all, or none if that changes nothing.
        l.undo.clear();
        slide(&mut l, 0.7, true);
        slide(&mut l, 0.7, false);
        slide(&mut l, 1.0, false);
        assert!(l.undo.is_empty());
        l.mix.mic = 0.4;
        slide(&mut l, 0.7, false);
        slide(&mut l, 1.0, false);
        assert_eq!(l.undo.len(), 1);
        assert!(l.undo(mode) && l.mix.mic == 0.4);
        // Leaving the editor during a drag keeps the step.
        slide(&mut l, 0.8, true);
        l.put_to_sleep();
        assert!(l.undo(mode) && l.mix.mic == 0.4);
    }

    #[test]
    fn balance_sound_leaves_muted_tracks_muted() {
        let names = ["All sound", "PC sound", "Microphone", "Game", "Discord"].map(String::from).to_vec();
        let p = Arc::new(ClipProbe { audio_tracks: 5, separate_audio: true, track_names: names, ..(*clip("a.mp4", 600)).clone() });
        let mode = TrimMode::Precise;
        // The voice is loudest, Discord the quietest.
        let level = |db: f32| vec![crate::trimmer::waves::level_of(10f32.powf(db / 20.0)); 1000];
        let load = || {
            let mut l = Loaded::new(p.clone());
            l.waves = vec![(p.clone(), Waves::with_levels([-18.0, -20.0, -18.0, -22.0, -30.0].map(level).to_vec()))];
            l
        };
        let rows = track_rows(&load().pieces, true);
        let row = |name: &str| rows.iter().find(|r| r.name == name).unwrap_or_else(|| panic!("no {name}"));
        let volume = |l: &Loaded, name: &str| row(name).track.volume(&l.mix);
        let (mic, game, discord) = ("Microphone", "Game", "Discord");

        let mut l = load();
        l.edit(|l| balance_sound(l, &rows, mode));
        assert!(volume(&l, mic) < 1.0 && volume(&l, discord) > 1.0);
        // The voice muted: it stays muted, and the others are balanced as if
        // it weren't there.
        let mut l = load();
        l.edit(|l| row(mic).track.set_volume(&mut l.mix, 0.0));
        let muted = l.mix.clone();
        assert!(has_sound(&mut l, &rows));
        l.edit(|l| balance_sound(l, &rows, mode));
        assert_eq!(volume(&l, mic), 0.0);
        assert!(volume(&l, game) < 1.0 && volume(&l, discord) > 1.0);
        assert!(l.balanced.as_ref().unwrap().2.contains("Microphone stayed muted"));
        // Ctrl+Z takes the balancing back, not the muting.
        assert!(l.undo(mode));
        assert!(l.mix == muted && l.undo(mode) && l.mix == Mix::default());
        // Everything muted: nothing to balance, until one is turned up.
        for r in &rows {
            r.track.set_volume(&mut l.mix, 0.0);
        }
        assert!(!has_sound(&mut l, &rows));
        let before = l.mix.clone();
        balance_sound(&mut l, &rows, mode);
        assert_eq!(l.mix, before);
        row(game).track.set_volume(&mut l.mix, 0.5);
        assert!(has_sound(&mut l, &rows));
    }

    #[test]
    fn timeline_marks_never_crowd() {
        // (px per second, label width) -> (labelled every, small marks every)
        assert_eq!(mark_steps(100.0, 50.0), (1.0, 0.1));
        assert_eq!(mark_steps(1000.0 / 120.0, 50.0), (10.0, 2.0)); // a 2 min clip
        assert_eq!(mark_steps(1000.0 / 300.0, 52.0), (30.0, 5.0)); // 5 minutes
        assert_eq!(mark_steps(1000.0 / 3600.0, 60.0), (300.0, 60.0)); // an hour
        for secs in [3.0, 30.0, 120.0, 600.0, 5400.0] {
            for width in [400.0, 1000.0, 2400.0] {
                let px = width / secs;
                let (major, minor) = mark_steps(px, 56.0);
                assert!(major * px >= 56.0 || major == 7200.0, "{secs} s at {width} px");
                assert!(minor * px >= 10.0 || minor == major, "{secs} s at {width} px");
                assert!(((major / minor) - (major / minor).round()).abs() < 1e-9);
            }
        }
        assert_eq!(fmt_mark(45.0, 300.0), "0:45");
        assert_eq!(fmt_mark(750.0, 900.0), "12:30");
        assert_eq!(fmt_mark(3750.0, 4000.0), "1:02:30");
    }

    #[test]
    fn play_runs_through_the_pieces() {
        let mode = TrimMode::Precise;
        let mut l = Loaded::new(clip("a.mp4", 600));
        l.pieces = vec![
            Piece { probe: l.probe.clone(), start: 0, end: 59 },
            Piece { probe: l.probe.clone(), start: 300, end: 359 },
        ];
        l.select(0, mode);
        l.playhead = 59;
        // At the end of the first piece, Play goes on to the second...
        toggle_play(&mut l, mode);
        assert_eq!((l.sel, l.playhead), (1, 300));
        // ...and at the end of the last, back to the first.
        l.playing = None;
        l.playhead = 359;
        toggle_play(&mut l, mode);
        assert_eq!((l.sel, l.playhead), (0, 0));
        assert_eq!(fmt_length(65.34), "1:05.3");
        assert_eq!(fmt_length(12.0), "12.0 s");
        assert_eq!(fmt_clock(59.97), "1:00.0");
        assert_eq!(fmt_clock(2.8), "0:02.8");
    }

    #[test]
    fn the_full_screen_seek_bar_spans_every_piece() {
        let mode = TrimMode::Precise;
        let mut l = Loaded::new(clip("a.mp4", 600));
        let b = clip("b.mp4", 300);
        // 1 s of a, 1 s from the middle of a, then all 5 s of b: 7 s.
        l.pieces = vec![
            Piece { probe: l.probe.clone(), start: 0, end: 59 },
            Piece { probe: l.probe.clone(), start: 300, end: 359 },
            Piece::whole(b.clone()),
        ];
        l.select(1, mode);
        l.playhead = 330;
        let (now, total) = edit_time(&l, mode);
        assert!((total - 7.0).abs() < 1e-9 && (now - 1.5).abs() < 1e-9, "{now} / {total}");
        // Seeking lands in the right piece, at the right frame.
        seek_edit(&mut l, mode, 0.5);
        assert_eq!((l.sel, l.playhead), (0, 30));
        seek_edit(&mut l, mode, 4.0);
        assert!(Arc::ptr_eq(&l.probe, &b));
        assert_eq!((l.sel, l.playhead), (2, 120));
        // Before the start or past the end: the first or last frame.
        seek_edit(&mut l, mode, -3.0);
        assert_eq!((l.sel, l.playhead), (0, 0));
        seek_edit(&mut l, mode, 99.0);
        assert_eq!((l.sel, l.playhead), (2, 299));
        // A playhead outside its piece counts as the piece's edge.
        l.select(1, mode);
        l.playhead = 10;
        assert!((edit_time(&l, mode).0 - 1.0).abs() < 1e-9);
        // Playing goes on from where it seeks to; paused stays paused.
        assert!(l.playing.is_none());
        l.playing = Some((Instant::now(), 0));
        seek_edit(&mut l, mode, 2.0);
        assert_eq!(l.playing.map(|(_, f)| f), Some(l.playhead));
        assert_eq!(fmt_player(65.9, 120.0), "1:05");
        assert_eq!(fmt_player(3725.0, 4000.0), "1:02:05");
    }

    /// A clip with a track per app (`apps`), or the 3 tracks of 0.8.0-0.8.4
    /// when `apps` is empty.
    fn clip_with_tracks(name: &str, apps: &[&str]) -> Arc<ClipProbe> {
        let mut c = (*clip(name, 600)).clone();
        c.separate_audio = true;
        c.track_names = crate::audio::TRACK_NAMES.iter().map(|t| t.to_string()).chain(apps.iter().map(|a| a.to_string())).collect();
        c.audio_tracks = c.track_names.len();
        Arc::new(c)
    }

    #[test]
    fn a_row_for_your_voice_and_each_app() {
        let other = crate::audio::OTHER_APPS;
        let a = clip_with_tracks("a.mp4", &["deadlock", "Discord", other]);
        let b = clip_with_tracks("b.mp4", &["Discord", "Spotify"]);
        let names = |rows: &[Row]| rows.iter().map(|r| r.name.clone()).collect::<Vec<_>>();
        let rows = track_rows(&[Piece::whole(a.clone()), Piece::whole(b.clone())], true);
        // Each app once, in the order the pieces have them; "Other apps" last.
        assert_eq!(names(&rows), ["Microphone", "deadlock", "Discord", "Spotify", other]);
        let letters: Vec<_> = rows.iter().map(|r| r.letter.as_str()).collect();
        assert_eq!(letters, ["M", "D", "D", "S", "+"]);
        // The two "D"s differ in color.
        assert_ne!(rows[1].color, rows[2].color);
        // Where each row's sound is in each clip.
        let discord = &rows[2].track;
        assert_eq!((discord.index_in(&a), discord.index_in(&b)), (Some(4), Some(3)));
        assert_eq!((rows[3].track.index_in(&a), rows[3].track.index_in(&b)), (None, Some(4)));
        assert_eq!(Track::Mic.index_in(&a), Some(2));
        assert_eq!(Track::All.index_in(&a), Some(0));

        // Clips with all their sound on one track: no rows, only "All sound".
        let plain = clip("c.mp4", 600);
        assert!(track_rows(&[Piece::whole(plain.clone())], true).is_empty());
        assert_eq!((Track::All.index_in(&plain), Track::Mic.index_in(&plain)), (Some(0), None));
        // Clips from before app tracks: voice and PC sound.
        let old = clip_with_tracks("d.mp4", &[]);
        assert_eq!(names(&track_rows(&[Piece::whole(old.clone())], false)), ["Microphone", "PC sound"]);
        assert_eq!(Track::Pc.index_in(&old), Some(1));
        let mixed = track_rows(&[Piece::whole(old), Piece::whole(b)], false);
        assert_eq!(names(&mixed), ["Microphone", "Discord", "Spotify", "PC sound (older clips)"]);

        // Volumes go to the right part of the mix.
        let mut mix = Mix::default();
        discord.set_volume(&mut mix, 0.6);
        Track::Mic.set_volume(&mut mix, 0.0);
        assert_eq!((mix.app("Discord"), mix.app("Spotify"), mix.mic, mix.clip), (0.6, 1.0, 0.0, 1.0));
        assert_eq!(discord.volume(&mix), 0.6);
    }

    #[test]
    fn sound_pictures_line_up_with_the_video() {
        use crate::trimmer::waves::height_of;
        // 10 s; loud from 5.2 s to 5.8 s, silent elsewhere.
        let probe = clip("a.mp4", 600);
        let mut levels = vec![0u8; 1000];
        levels[520..580].fill(255);
        // 20 px wide: one bar per second.
        let h = wave_heights(&levels, &probe, 20.0, 1.0, 1.0);
        assert_eq!(h.len(), 10);
        assert_eq!(h.iter().map(|v| (*v > 0.5) as u8).collect::<Vec<_>>(), [0, 0, 0, 0, 0, 1, 0, 0, 0, 0]);
        // Turned down, it's lower; drawn against a quieter clip's loudest
        // level, it's taller (never past the top).
        let quiet = wave_heights(&levels, &probe, 20.0, 0.25, 1.0)[5];
        assert!((quiet - height_of(255, 0.25)).abs() < 1e-6 && quiet < 1.0, "{quiet}");
        assert_eq!(wave_heights(&levels, &probe, 20.0, 1.0, 0.5)[5], 1.0);
        assert!((wave_heights(&levels, &probe, 20.0, 0.25, 0.5)[5] - (quiet / 0.5).min(1.0)).abs() < 1e-6);
        // Muted: flat.
        assert!(wave_heights(&levels, &probe, 20.0, 0.0, 1.0).iter().all(|v| *v == 0.0));
        // Sound that starts 0.5 s before the video: the loud part is drawn
        // half a second earlier, across seconds 4 and 5.
        let mut early = (*probe).clone();
        early.video_offset = 0.5;
        let h = wave_heights(&levels, &early, 20.0, 1.0, 1.0);
        assert_eq!(h.iter().map(|v| (*v > 0.5) as u8).collect::<Vec<_>>(), [0, 0, 0, 0, 1, 1, 0, 0, 0, 0]);
        // The drawn outline: a loud moment becomes a soft hump, full height
        // in its middle, tapering to nothing on both sides.
        let mut spike = vec![0.0; 40];
        spike[17..23].fill(1.0);
        let soft = smooth_wave(&spike);
        assert!(soft[19] > 0.99, "{}", soft[19]);
        assert!(soft[12] > 0.0 && soft[12] < soft[14] && soft[14] < soft[16]);
        assert!((soft[16] - soft[23]).abs() < 1e-6 && soft[10] == 0.0 && soft[30] == 0.0);
        // A short word keeps most of its height.
        let mut word = vec![0.0; 40];
        word[20] = 0.8;
        assert!(smooth_wave(&word)[20] > 0.6);
        // Not read yet (-1) draws as silence; faint noise as none.
        assert!(smooth_wave(&[-1.0; 12]).iter().all(|v| *v == 0.0));
        assert!(smooth_wave(&[0.02; 12]).iter().all(|v| *v == 0.0));
        // Levels still being read: the rest is marked unknown (-1).
        let h = wave_heights(&levels[..250], &probe, 20.0, 1.0, 1.0);
        assert_eq!(h[2], 0.0);
        assert!(h[3..].iter().all(|v| *v == -1.0));
    }

    #[test]
    fn clicks_on_the_time_marks_pick_the_piece_there() {
        let mode = TrimMode::Precise;
        let mut l = Loaded::new(clip("a.mp4", 600));
        l.pieces = vec![
            Piece { probe: l.probe.clone(), start: 0, end: 119 },
            Piece { probe: l.probe.clone(), start: 240, end: 599 },
            Piece::whole(clip("b.mp4", 300)),
        ];
        l.select(0, mode);
        assert_eq!(piece_at(&l, 50, mode), Some(0));
        assert_eq!(piece_at(&l, 300, mode), Some(1));
        // A part that was cut out, or past the shown clip: none.
        assert_eq!(piece_at(&l, 150, mode), None);
        assert_eq!(piece_at(&l, 700, mode), None);
        // Only pieces of the shown clip count (b's frame 50 isn't a's).
        l.select(2, mode);
        assert_eq!(piece_at(&l, 50, mode), Some(2));
        assert_eq!(piece_at(&l, 299, mode), Some(2));
    }

    #[test]
    fn waveforms_take_their_apps_icon_color() {
        // A blue icon on a transparent square, with a white logo in it.
        let mut icon = Vec::new();
        for i in 0..48 * 48 {
            let px: [u8; 4] = match i % 7 {
                0 => [0, 0, 0, 0],
                1 => [255, 255, 255, 255],
                _ => [88, 101, 242, 255],
            };
            icon.extend(px);
        }
        let blue = icon_color(&icon).unwrap();
        assert!(blue.b() > 230 && blue.r() < 100 && blue.g() < 110, "{blue:?}");
        // Gray, white or black icons have no color of their own.
        let gray: Vec<u8> = (0..48 * 48).flat_map(|i| if i % 2 == 0 { [230, 225, 215, 255] } else { [20, 20, 20, 255] }).collect();
        assert_eq!(icon_color(&gray), None);
        assert_eq!(icon_color(&[0; 64]), None);
        // Brightened for dark themes, darkened for light ones, same hue.
        let dim = Color32::from_rgb(40, 20, 100);
        assert_eq!(for_theme(dim, true), Color32::from_rgb(86, 43, 215));
        assert_eq!(for_theme(Color32::from_rgb(88, 101, 242), false), Color32::from_rgb(67, 77, 185));
        assert_eq!(for_theme(Color32::from_rgb(88, 101, 242), true), Color32::from_rgb(88, 101, 242));
    }

    #[test]
    fn rename_checks_the_new_name() {
        let dir = std::env::temp_dir().join(format!("snag-rename-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.mp4");
        std::fs::write(&a, b"").unwrap();
        std::fs::write(dir.join("b.mp4"), b"").unwrap();
        // Nothing typed yet: nothing to save, but nothing to complain about.
        assert_eq!(rename_problem(&a, "  ").as_deref(), Some(""));
        assert_eq!(rename_problem(&a, "b").as_deref(), Some("A clip with that name already exists."));
        assert!(rename_problem(&a, "clip: the best").unwrap().starts_with("Names can't use"));
        assert_eq!(rename_problem(&a, "ace.").as_deref(), Some("Names can't end with a dot."));
        assert_eq!(rename_problem(&a, "ace"), None);
        // Its own name, also in other letters (Windows names ignore case).
        assert_eq!(rename_problem(&a, "a"), None);
        assert_eq!(rename_problem(&a, "A"), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Real (tiny) files for the clips: an edit only comes back if they're there.
    fn clips_on_disk(test: &str, names: &[&str]) -> (PathBuf, Vec<Arc<ClipProbe>>) {
        let dir = std::env::temp_dir().join(format!("snag-aside-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let probes = names.iter().map(|n| {
            let path = dir.join(n);
            std::fs::write(&path, n).unwrap();
            Arc::new(ClipProbe { path, ..(*clip(n, 600)).clone() })
        });
        let probes = probes.collect();
        (dir, probes)
    }

    #[test]
    fn unsaved_edits_survive_opening_another_clip() {
        let (dir, p) = clips_on_disk("keep", &["a.mp4", "b.mp4"]);
        let (a, b) = (&p[0], &p[1]);
        let mut t = TrimmerTab::new(&Settings::default());
        // Untouched: nothing to keep.
        t.loaded = Some(Loaded::new(a.clone()));
        assert_eq!(t.load(b.path.clone()), None);
        assert!(t.aside.is_empty() && t.loading.is_some());
        // Only a volume changed: kept, and back when the clip is opened again.
        let mut l = Loaded::new(a.clone());
        l.mix.mic = 0.5;
        t.loaded = Some(l);
        assert_eq!(t.load(b.path.clone()).as_deref(), Some("a.mp4"));
        assert_eq!(t.load(a.path.clone()), None);
        assert_eq!(t.loaded.as_ref().unwrap().mix.mic, 0.5);
        assert!(t.loading.is_none() && t.aside.is_empty());
        // Two clips, the other one first: still the edit of the clip it was
        // opened from, also after that clip is renamed in the library.
        let l = t.loaded.as_mut().unwrap();
        l.edit(|l| l.pieces.insert(0, Piece::whole(b.clone())));
        t.park();
        assert!(t.load(b.path.clone()).is_some());
        let renamed = dir.join("c.mp4");
        std::fs::rename(&a.path, &renamed).unwrap();
        t.follow_rename(&a.path, &renamed);
        t.load(renamed.clone());
        let l = t.loaded.as_mut().unwrap();
        assert_eq!(l.paths(), vec![b.path.clone(), renamed.clone()]);
        assert!(l.unsaved() && l.undo(TrimMode::Precise));
        // A file that was replaced meanwhile: the edit doesn't fit it.
        assert!(t.load(b.path.clone()).is_some());
        std::fs::write(&renamed, "another, longer file").unwrap();
        t.load(renamed);
        assert!(t.loaded.is_none() && t.loading.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn closing_would_lose_every_unsaved_edit() {
        let (dir, p) = clips_on_disk("close", &["a.mp4", "b.mp4", "c.mp4"]);
        let mut t = TrimmerTab::new(&Settings::default());
        assert!(t.unsaved_edits().is_empty() && !t.saving());
        t.loaded = Some(Loaded::new(p[0].clone()));
        assert!(t.unsaved_edits().is_empty());
        // One edit set aside (only a volume), one open (also when parked).
        t.loaded.as_mut().unwrap().mix.mic = 0.0;
        t.load(p[1].path.clone());
        t.loading = None;
        let mut l = Loaded::new(p[1].clone());
        l.edit(|l| l.set_start(60));
        t.loaded = Some(l);
        t.park();
        assert_eq!(t.unsaved_edits(), ["b.mp4", "a.mp4"]);
        // The open one is being saved: it isn't lost, unless it's changed
        // again meanwhile.
        let l = t.loaded.as_ref().unwrap();
        let state = (l.opened.clone(), l.pieces.clone(), l.mix.clone());
        let cancel = Arc::new(AtomicBool::new(false));
        t.export = Some(Export { state, sources: l.paths(), rx: channel().1, progress: 0.0, cancel: cancel.clone(), overwrite: false });
        assert!(t.saving() && t.unsaved_edits() == ["a.mp4"]);
        t.loaded.as_mut().unwrap().edit(|l| l.set_start(90));
        assert_eq!(t.unsaved_edits(), ["b.mp4", "a.mp4"]);
        t.cancel_save();
        assert!(cancel.load(Ordering::Relaxed));
        // An edit whose clip was deleted can't be saved any more.
        std::fs::remove_file(&p[0].path).unwrap();
        assert_eq!(t.unsaved_edits(), ["b.mp4"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_save_that_ends_later_leaves_the_open_edit_alone() {
        let (dir, p) = clips_on_disk("late", &["a.mp4", "b.mp4"]);
        let (a, b) = (&p[0], &p[1]);
        let mut t = TrimmerTab::new(&Settings::default());
        let trimmed = |p: &Arc<ClipProbe>| {
            let mut l = Loaded::new(p.clone());
            l.edit(|l| l.set_start(60));
            l
        };
        // Overwriting A goes on while B is opened and edited.
        let l = trimmed(a);
        let state = (l.opened.clone(), l.pieces.clone(), l.mix.clone());
        t.loaded = Some(l);
        t.load(b.path.clone());
        t.loading = None;
        t.loaded = Some(trimmed(b));
        t.saved(state, Some(&a.path));
        assert!(t.loading.is_none() && t.aside.is_empty());
        assert_eq!(t.loaded.as_ref().unwrap().pieces[0].start, 60);
        // Saved as new: nothing left to keep, until it's changed again.
        let l = t.loaded.as_ref().unwrap();
        let state = (l.opened.clone(), l.pieces.clone(), l.mix.clone());
        t.saved(state, None);
        assert!(!t.loaded.as_ref().unwrap().unsaved() && t.loading.is_none());
        t.loaded.as_mut().unwrap().mix.clip = 2.0;
        assert!(t.loaded.as_ref().unwrap().unsaved());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
