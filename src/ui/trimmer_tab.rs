//! Clips tab: the clip editor. Preview, a timeline with draggable start/end
//! handles, frame stepping, and pieces: an edit starts as the whole clip you
//! opened; Split cuts the selected piece at the playhead, Remove drops a
//! piece (split twice and remove the middle to cut a part out), "Add clip"
//! puts another clip after the others, and the arrows change the order.
//! Play runs through the pieces in order. Saving writes one clip with every
//! piece, or each piece as its own file (fast/lossless or precise: see
//! `trimmer`).
//!
//! Keyboard: Space play/pause · ←/→ one frame · Shift+←/→ one second ·
//! I / O set start / end at the playhead · S split · Delete remove the
//! piece · Home / End jump to the piece's start / end · Ctrl+Z undo ·
//! Ctrl+Y (or Ctrl+Shift+Z) redo · F full screen.
//!
//! Full screen (the button in the video's corner, F, or a double-click on
//! the video): the window covers the screen with just the video and a
//! player bar (seek bar over the whole edit, play, time, volume, exit) that
//! fades out while playing and the mouse is still. There: Space play/pause
//! · ←/→ 5 s · ↑/↓ volume · M mute · Home back to the start · Esc, F or a
//! double-click to leave. A click on the video plays/pauses.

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
use crate::trimmer::audio::AudioPlayer;
use crate::trimmer::filmstrip::Filmstrip;
use crate::trimmer::player::{Decoder, Frame, decode_size, preview_size};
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

/// The edit at one moment, for undo/redo.
#[derive(Clone)]
struct Snapshot {
    pieces: Vec<Piece>,
    sel: usize,
    playhead: usize,
}

/// The same pieces (same clips, same frames), in the same order.
fn same_pieces(a: &[Piece], b: &[Piece]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| Arc::ptr_eq(&x.probe, &y.probe) && x.start == y.start && x.end == y.end)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Drag {
    Start,
    End,
    Playhead,
}

struct Loaded {
    /// The edit, in order. Never empty.
    pieces: Vec<Piece>,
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
    /// "Advanced sound options" is open.
    sound_open: bool,
    /// App icons for the sound options, by app name (None: none saved).
    icons: std::collections::HashMap<String, Option<TextureHandle>>,
    /// Timeline pictures, the most recently shown clip last.
    strips: Vec<Strip>,
    drag: Option<Drag>,
    /// The edit before a handle drag started (undone as one step).
    drag_before: Option<Snapshot>,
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
            pieces: vec![Piece::whole(probe.clone())],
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
            sound_open: false,
            icons: Default::default(),
            strips: Vec::new(),
            drag: None,
            drag_before: None,
            undo: Vec::new(),
            redo: Vec::new(),
            last_activity: Instant::now(),
        }
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot { pieces: self.pieces.clone(), sel: self.sel, playhead: self.playhead }
    }

    /// Runs `f` as one undoable step (if it changed the pieces).
    fn edit<R>(&mut self, f: impl FnOnce(&mut Loaded) -> R) -> R {
        let before = self.snapshot();
        let r = f(self);
        self.record(before);
        r
    }

    /// Remembers `before` for Ctrl+Z if the pieces have changed since.
    fn record(&mut self, before: Snapshot) {
        if !same_pieces(&before.pieces, &self.pieces) {
            self.undo.push(before);
            if self.undo.len() > UNDO_LIMIT {
                self.undo.remove(0);
            }
            self.redo.clear();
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
        self.playing = None;
        self.drag = None;
        self.drag_before = None;
        self.pieces = s.pieces;
        self.select(s.sel, mode); // swaps the preview if it's another clip
        self.playhead = s.playhead.min(self.probe.frame_count().saturating_sub(1));
    }

    /// Starts the shown clip's timeline pictures, or picks up the ones that
    /// have arrived.
    fn update_strip(&mut self, ctx: &egui::Context) {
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

struct Export {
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

pub struct TrimmerTab {
    loaded: Option<Loaded>,
    loading: Option<Probing>,
    /// A clip being added to the edit (probed on a worker thread).
    adding: Option<Probing>,
    picker: Option<Picker>,
    precise: bool,
    export: Option<Export>,
    message: Option<(String, bool, Option<PathBuf>)>,
    confirm_overwrite: bool,
    /// Height the controls under the preview took last frame.
    controls_h: f32,
    /// Width the Mode + save buttons took last frame, all on one row.
    save_w: f32,
    /// They shared the selection's row last frame.
    save_inline: bool,
    /// Full screen is on (see `fullscreen_ui`).
    full: Option<Full>,
}

/// The full-screen player's state.
struct Full {
    /// Where the mouse was and when it last moved (the controls show for a
    /// while after).
    pointer: Option<Pos2>,
    moved: Instant,
    /// Dragging the seek bar: whether it was playing before (it resumes).
    resume: Option<bool>,
    /// The volume before M / the speaker muted it.
    unmuted: f32,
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
            loading: None,
            adding: None,
            picker: None,
            precise: settings.trimmer.precise_by_default,
            export: None,
            message: None,
            confirm_overwrite: false,
            controls_h: 300.0,
            save_w: 620.0,
            save_inline: false,
            full: None,
        }
    }

    /// The full-screen player is on.
    pub fn is_fullscreen(&self) -> bool {
        self.full.is_some()
    }

    fn enter_fullscreen(&mut self, ctx: &egui::Context) {
        if self.full.is_none() && self.loaded.is_some() {
            self.full = Some(Full { pointer: None, moved: Instant::now(), resume: None, unmuted: 1.0 });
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
                volume = if volume > 0.0 { full.unmuted = volume; 0.0 } else { full.unmuted.max(0.1) };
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
                    volume = if volume > 0.0 { full.unmuted = volume; 0.0 } else { full.unmuted.max(0.1) };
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

    /// Starts loading a clip (ffprobe runs on a worker thread). Replaces the
    /// edit that's open.
    pub fn load(&mut self, path: PathBuf) {
        self.loading = Some(probe_in_background(path));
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
    pub fn poll_background(&mut self, _settings: &Settings) {
        if let Some((path, rx)) = &self.loading {
            if let Ok(result) = rx.try_recv() {
                match result {
                    Ok(p) if p.frame_count() > 0 => {
                        self.loaded = Some(Loaded::new(Arc::new(p)));
                        self.message = None;
                    }
                    Ok(_) => self.message = Some((format!("{} has no frames", path.display()), true, None)),
                    Err(e) => self.message = Some((format!("Can't open {}: {e}", path.display()), true, None)),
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
                        self.message = None;
                    }
                    (Ok(_), _) => self.message = Some((format!("{} has no frames", path.display()), true, None)),
                    (Err(e), _) => self.message = Some((format!("Can't add {}: {e}", path.display()), true, None)),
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
                let overwrite = ex.overwrite;
                self.export = None;
                match r {
                    Ok(paths) => {
                        let first = paths.first().cloned();
                        let text = match paths.as_slice() {
                            [one] => format!("Saved {}", one.file_name().unwrap_or_default().to_string_lossy()),
                            many => format!("Saved {} files", many.len()),
                        };
                        self.message = Some((text, false, first.clone()));
                        if let (true, Some(path)) = (overwrite && self.loaded.is_some(), first) {
                            self.load(path);
                        }
                    }
                    Err(e) => self.message = Some((format!("Export failed: {e}"), true, None)),
                }
            }
        }
    }

    /// The "Add clip" list is open (it shows the library's clips).
    pub fn wants_clip_list(&self) -> bool {
        self.picker.is_some()
    }

    /// A clip is open (or opening) in the editor.
    pub fn is_open(&self) -> bool {
        self.loaded.is_some() || self.loading.is_some()
    }

    /// Files the editor is using (open, opening, being added or exported).
    pub fn files_in_use(&self) -> Vec<PathBuf> {
        let mut out = self.loaded.as_ref().map(|l| l.paths()).unwrap_or_default();
        out.extend(self.loading.as_ref().map(|(p, _)| p.clone()));
        out.extend(self.adding.as_ref().map(|(p, _)| p.clone()));
        if let Some(e) = &self.export {
            out.extend(e.sources.iter().cloned());
        }
        out
    }

    /// Back to the library: closes the edit (and its decoder).
    pub fn close(&mut self) {
        self.loaded = None;
        self.loading = None;
        self.adding = None;
        self.picker = None;
        self.message = None;
    }

    /// The editor; returns true when "back to the library" was pressed.
    pub fn ui(&mut self, ui: &mut egui::Ui, shared: &mut Shared, library: &LibraryTab) -> bool {
        if self.loading.is_some() || self.adding.is_some() || self.export.is_some() {
            ui.ctx().request_repaint_after(Duration::from_millis(30));
        }
        let mut back = false;
        ui.horizontal(|ui| {
            let b = egui::Button::new("\u{2039}  Library").corner_radius(egui::CornerRadius::same(14)).min_size(vec2(0.0, 28.0));
            if ui.add(b).on_hover_text("Back to all clips").clicked() {
                back = true;
            }
            let name_of = |p: &PathBuf| p.file_name().unwrap_or_default().to_string_lossy().to_string();
            let title = match (&self.loaded, &self.loading) {
                (Some(l), _) => {
                    let paths = l.paths();
                    match paths.len() {
                        1 => name_of(&paths[0]),
                        2 => format!("{} + 1 more clip", name_of(&paths[0])),
                        n => format!("{} + {} more clips", name_of(&paths[0]), n - 1),
                    }
                }
                (None, Some((p, _))) => name_of(p),
                _ => String::new(),
            };
            if !title.is_empty() {
                ui.add_space(6.0);
                ui.add(egui::Label::new(RichText::new(title).strong()).truncate());
            }
        });
        ui.add_space(8.0);
        if self.loaded.is_some() {
            self.editor(ui, shared);
        } else if self.loading.is_some() {
            ui.centered_and_justified(|ui| ui.spinner());
        } else if let Some((msg, _, _)) = &self.message {
            ui.label(RichText::new(msg).color(shared.theme.colors.error.0));
        }
        self.overwrite_dialog(ui.ctx(), shared);
        self.picker_dialog(ui.ctx(), shared, library);
        back
    }

    fn editor(&mut self, ui: &mut egui::Ui, shared: &mut Shared) {
        let mode = self.mode();
        let exporting_overwrite = self.export.as_ref().is_some_and(|e| e.overwrite);
        let busy = self.export.is_some();
        let ctx = ui.ctx().clone();
        let typing = ctx.memory(|m| m.focused().is_some());
        let dialog_open = self.picker.is_some() || self.confirm_overwrite;
        let colors = shared.theme.colors.clone();
        let adding = self.adding.is_some();
        let mut open_picker = false;
        let l = self.loaded.as_mut().expect("checked by caller");

        if !typing && !dialog_open {
            handle_keys(&ctx, l, mode);
        }
        // The preview area: the controls below take what they took last
        // frame (rows wrap on narrow windows); the preview gets the rest.
        // (At the smallest window size the controls need nearly all of it.)
        let avail = ui.available_size();
        let short = avail.y < 470.0;
        let area = vec2(avail.x, (avail.y - self.controls_h).max(if short { 60.0 } else { 80.0 }));
        l.fit_to(area, ctx.pixels_per_point());
        if !exporting_overwrite {
            pump(&ctx, l, mode);
        }
        sync_audio(l, shared.settings.trimmer.preview_volume);
        let several = l.pieces.len() > 1;

        // ---- preview -------------------------------------------------------
        let (w, h) = (l.size.0 as f32, l.size.1 as f32);
        let scale = (area.x / w).min(area.y / h);
        let img_size = vec2(w * scale, h * scale);
        let (rect, _) = ui.allocate_exact_size(area, Sense::hover());
        let img_rect = Rect::from_center_size(rect.center(), img_size);
        ui.painter().rect_filled(img_rect, 0.0, Color32::BLACK);
        if let Some(tex) = &l.texture {
            ui.painter().image(tex.id(), img_rect, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
        } else {
            ui.put(img_rect, egui::Spinner::new());
        }
        // Full screen: a double-click on the video, F, or the button in its
        // bottom-right corner (clearer while the mouse is over the video).
        let video = ui.interact(img_rect, ui.scope_id().with("video"), Sense::click());
        let mut go_full = video.double_clicked();
        if !typing && !dialog_open && ctx.input(|i| i.key_pressed(Key::F) && !i.modifiers.command) {
            go_full = true;
        }
        const FULL_BTN: f32 = 30.0;
        if img_rect.width() > 4.0 * FULL_BTN && img_rect.height() > 2.5 * FULL_BTN {
            let btn = Rect::from_min_size(img_rect.right_bottom() - vec2(FULL_BTN + 8.0, FULL_BTN + 8.0), vec2(FULL_BTN, FULL_BTN));
            let r = ui.interact(btn, ui.scope_id().with("full-screen"), Sense::click());
            r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "Full screen"));
            let near = r.hovered() || video.hovered();
            let p = ui.painter();
            p.rect_filled(btn, 7.0, Color32::from_black_alpha(if r.hovered() { 210 } else if near { 150 } else { 95 }));
            icon_expand(p, btn.shrink(8.5), Color32::from_white_alpha(if near { 255 } else { 190 }));
            if r.on_hover_cursor(CursorIcon::PointingHand).on_hover_text("Full screen (F, or double-click the video)").clicked() {
                go_full = true;
            }
        }

        // ---- transport -------------------------------------------------------
        let p = l.probe.clone();
        let n = p.frame_count();
        let controls_top = ui.cursor().top();
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            if ui.button("|<").on_hover_text("Go to the piece's start (Home)").clicked() {
                let f = l.piece().first(mode);
                stop_and_seek(l, f);
            }
            if ui.button("<").on_hover_text("Previous frame (Left arrow; Shift: 1 s)").clicked() {
                stop_and_seek(l, l.playhead.saturating_sub(1));
            }
            let play_label = if l.playing.is_some() { "Pause" } else { "Play" };
            let play_tip = if several { "Space. Plays through the pieces in order." } else { "Space" };
            if ui.add(egui::Button::new(play_label).min_size(vec2(80.0, 0.0))).on_hover_text(play_tip).clicked() {
                toggle_play(l, mode);
            }
            if ui.button(">").on_hover_text("Next frame (Right arrow; Shift: 1 s)").clicked() {
                stop_and_seek(l, (l.playhead + 1).min(n - 1));
            }
            if ui.button(">|").on_hover_text("Go to the piece's end (End)").clicked() {
                let f = l.piece().end;
                stop_and_seek(l, f);
            }
            ui.separator();
            if ui.button("Start [I]").on_hover_text("Start the piece at the playhead").clicked() {
                l.edit(|l| l.set_start(l.playhead));
            }
            if ui.button("End [O]").on_hover_text("End the piece at the playhead").clicked() {
                l.edit(|l| l.set_end(l.playhead));
            }
            let split_tip = match mode {
                TrimMode::Fast => "Cut the piece in two at the keyframe before the playhead (Fast mode cuts on keyframes, one per second). To remove a part, split before and after it.",
                TrimMode::Precise => "Cut the piece in two at the playhead. To remove a part, split before and after it.",
            };
            let split = ui
                .add_enabled(l.split_point(mode).is_some(), egui::Button::new("Split [S]"))
                .on_hover_text(split_tip)
                .on_disabled_hover_text("Move the playhead inside the piece (past its first second in Fast mode) to split it there");
            if split.clicked() {
                l.edit(|l| l.split(mode));
            }
            ui.separator();
            // The volume slider is a few widgets side by side: start a new
            // row rather than let it run past the window's edge.
            if p.audio_tracks > 0 && ui.available_size_before_wrap().x < 200.0 {
                ui.end_row();
            }
            if p.audio_tracks == 0 {
                ui.label(dim(shared, "No sound in this clip"));
            } else {
                let mut pct = (shared.settings.trimmer.preview_volume * 100.0).round() as u32;
                ui.label("Sound").on_hover_text("Preview volume (doesn't change the clip)");
                ui.spacing_mut().slider_width = 90.0;
                if ui.add(egui::Slider::new(&mut pct, 0..=100).suffix(" %")).changed() {
                    shared.settings.trimmer.preview_volume = pct as f32 / 100.0;
                    shared.mark_dirty();
                }
            }
            // Never split mid-text; on a narrow window it moves down whole
            // (without a divider at the start of the new row).
            let time = RichText::new(format!("{} / {}", fmt_time(p.time_of(l.playhead)), fmt_time(p.duration()))).monospace();
            let time_w = super::widgets::text_width(ui, time.clone(), egui::TextStyle::Monospace);
            if ui.available_size_before_wrap().x < time_w + 16.0 {
                ui.end_row();
            } else {
                ui.separator();
            }
            ui.add(egui::Label::new(time).wrap_mode(egui::TextWrapMode::Extend));
        });

        // ---- timeline ----------------------------------------------------------
        ui.add_space(4.0);
        if !exporting_overwrite {
            l.update_strip(&ctx);
        }
        timeline(ui, l, &colors, mode, shared.theme.corner_radius, short);

        // ---- pieces, and the clip's own sound beside them when it fits ----------
        // (on its own row under them otherwise): the rows saved go to the
        // preview.
        ui.add_space(6.0);
        let has_mix = l.pieces.iter().any(|p| p.probe.audio_tracks > 0);
        let can_add = !adding && !busy;
        const MIX_GAP: f32 = 24.0;
        if has_mix && pieces_width(ui, l.pieces.len()) + MIX_GAP + mix_width(ui) <= ui.available_width() {
            ui.horizontal(|ui| {
                if pieces_strip(ui, l, &colors, mode, can_add, short) {
                    open_picker = true;
                }
                ui.add_space(MIX_GAP);
                ui.vertical(|ui| {
                    // Level with the middle of the cards.
                    ui.add_space(((card_size(short).y - 28.0) / 2.0).max(0.0));
                    mix_row(ui, l, shared, short);
                });
            });
        } else {
            if pieces_strip(ui, l, &colors, mode, can_add, short) {
                open_picker = true;
            }
            if has_mix {
                mix_row(ui, l, shared, short);
            }
        }

        // ---- selection info + export -----------------------------------------
        let piece = l.piece().clone();
        let eff = piece.first(mode);
        let join_problem = if several && mode == TrimMode::Fast { fast_join_problem(&l.pieces, &l.mix) } else { None };
        // The selection, then Mode + the save buttons on the same row when
        // they fit (moving down whole when they don't), then the status.
        let mut save = None;
        let mut reveal = None;
        let mut save_w = 0.0;
        ui.horizontal_wrapped(|ui| {
            if self.save_inline {
                // The small buttons and labels level with the save buttons.
                ui.set_row_height(ui.text_style_height(&egui::TextStyle::Button) + 2.0 * ui.spacing().button_padding.y);
            }
            if ui.add_enabled(!l.undo.is_empty(), egui::Button::new("Undo").small()).on_hover_text("Undo the last change (Ctrl+Z)").clicked() {
                l.undo(mode);
            }
            if ui.add_enabled(!l.redo.is_empty(), egui::Button::new("Redo").small()).on_hover_text("Redo (Ctrl+Y)").clicked() {
                l.redo(mode);
            }
            ui.separator();
            if several {
                if ui.add_enabled(l.sel > 0, egui::Button::new("Earlier").small()).on_hover_text("Move the piece one place earlier").clicked() {
                    l.edit(|l| l.move_by(-1));
                }
                if ui.add_enabled(l.sel + 1 < l.pieces.len(), egui::Button::new("Later").small()).on_hover_text("Move the piece one place later").clicked() {
                    l.edit(|l| l.move_by(1));
                }
                if ui.add(egui::Button::new("Remove").small()).on_hover_text("Leave this piece out (Delete)").clicked() {
                    l.edit(|l| l.remove(mode));
                }
                ui.label(RichText::new(format!("Piece {} of {}:", l.sel + 1, l.pieces.len())).strong());
            }
            let info = format!(
                "Start {}   End {}   Length {}",
                fmt_time(p.time_of(eff)),
                fmt_time(p.time_of(piece.end) + p.frame_duration()),
                fmt_time(piece.seconds(mode))
            );
            whole_label(ui, info);
            if mode == TrimMode::Fast && eff != piece.start {
                whole_label(ui, dim(shared, "(start snapped back to a keyframe)"));
            }
            if several {
                let total: f64 = l.pieces.iter().map(|p| p.seconds(mode)).sum();
                whole_label(ui, RichText::new(format!("Total {}", fmt_length(total))).strong());
            }

            // Mode + save buttons, all together here or on the next row.
            // Their width is the sum of theirs (as measured last frame), so
            // where they go doesn't change it.
            let sp = ui.spacing().item_spacing.x;
            let inline = ui.available_size_before_wrap().x >= self.save_w + 16.0;
            if inline {
                ui.separator();
            } else {
                ui.end_row();
            }
            if inline != self.save_inline {
                // The row's height for the next frame.
                self.save_inline = inline;
                ui.ctx().request_repaint();
            }
            let mut w = |r: egui::Response| {
                save_w += r.rect.width() + sp;
                r
            };
            w(ui.label("Mode:"));
            w(ui.radio_value(&mut self.precise, false, "Fast"))
                .on_hover_text("Lossless and instant. Starts snap to the previous keyframe (one per second).");
            w(ui.radio_value(&mut self.precise, true, "Precise"))
                .on_hover_text("Frame-exact starts, and joins any clips. Re-encodes with your encoder at high bitrate (takes a few seconds).");
            w(ui.separator());
            let accent = |text: &str| egui::Button::new(RichText::new(text).color(colors.accent_text.0)).fill(colors.accent.0);
            if several {
                let one = w(ui.add_enabled(!busy && join_problem.is_none(), accent("Save as one clip")))
                    .on_hover_text("Every piece in order, in a new file (the originals stay)");
                if one.clicked() {
                    save = Some(Save::Joined);
                }
                if w(ui.add_enabled(!busy, egui::Button::new("Save each piece"))).on_hover_text("One new file per piece").clicked() {
                    save = Some(Save::Separate);
                }
            } else {
                if w(ui.add_enabled(!busy, egui::Button::new("Save as new file"))).clicked() {
                    save = Some(Save::Joined);
                }
                if w(ui.add_enabled(!busy, accent("Overwrite original"))).clicked() {
                    self.confirm_overwrite = true;
                }
            }
            if w(ui.button("Show in folder")).clicked() {
                crate::win::reveal_in_explorer(&p.path);
            }

            // The status: export progress, the last result, why the clips
            // can't be joined losslessly, or a clip being added. After the
            // buttons when there's room, else on a line of its own; there
            // even when empty, so the preview doesn't jump when something
            // shows up in it.
            if ui.available_size_before_wrap().x < STATUS_MIN_W {
                ui.end_row();
            }
            let status_w = ui.available_size_before_wrap().x;
            ui.allocate_ui_with_layout(vec2(status_w, 26.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                ui.set_min_size(vec2(status_w, 26.0));
                if let Some(ex) = &self.export {
                    let bar_w = (status_w - 90.0).clamp(80.0, 320.0);
                    ui.add(egui::ProgressBar::new(ex.progress).desired_width(bar_w).show_percentage());
                    if ui.button("Cancel").clicked() {
                        ex.cancel.store(true, Ordering::Relaxed);
                    }
                } else if let Some((msg, is_err, path)) = &self.message {
                    let col = if *is_err { colors.error.0 } else { colors.success.0 };
                    // Shortened to leave room for "Show" (hover: all of it).
                    let show_w = match path {
                        Some(_) => super::widgets::button_width(ui, "Show") + ui.spacing().item_spacing.x,
                        None => 0.0,
                    };
                    let text_w = (ui.available_width() - show_w).max(40.0);
                    ui.allocate_ui_with_layout(vec2(text_w, 26.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.add(egui::Label::new(RichText::new(msg).color(col)).truncate());
                    });
                    if let Some(p) = path {
                        if ui.small_button("Show").clicked() {
                            reveal = Some(p.clone());
                        }
                    }
                } else if let Some(why) = &join_problem {
                    let text = format!("{why}, so they can only be joined in Precise mode.");
                    ui.add(egui::Label::new(RichText::new(text).color(colors.warning.0)).truncate());
                } else if adding {
                    ui.spinner();
                    ui.label(dim(shared, "Adding clip..."));
                }
            });
        });
        self.save_w = save_w;
        if let Some(p) = reveal {
            crate::win::reveal_in_explorer(&p);
        }
        let used = ui.cursor().top() - controls_top;
        if (used - self.controls_h).abs() > 0.5 {
            self.controls_h = used;
            ctx.request_repaint();
        }
        if open_picker {
            self.picker = Some(Picker::default());
        }
        if let Some(s) = save {
            self.start_export(s, shared);
        }
        if go_full {
            self.enter_fullscreen(&ctx);
        }
    }

    fn overwrite_dialog(&mut self, ctx: &egui::Context, shared: &mut Shared) {
        if !self.confirm_overwrite {
            return;
        }
        let name = self
            .loaded
            .as_ref()
            .map(|l| l.probe.path.file_name().unwrap_or_default().to_string_lossy().to_string())
            .unwrap_or_default();
        let mut choice = None;
        egui::Modal::new(egui::Id::unique("confirm_overwrite")).show(ctx, |ui| {
            ui.set_width(380.0);
            ui.heading("Overwrite original?");
            ui.label(format!("{name} will be replaced by the trimmed version. This can't be undone."));
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("Overwrite").clicked() {
                    choice = Some(true);
                }
                if ui.button("Cancel").clicked() {
                    choice = Some(false);
                }
            });
        });
        if let Some(yes) = choice {
            self.confirm_overwrite = false;
            if yes {
                self.start_export(Save::Overwrite, shared);
            }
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
            l.decoder = None;
            l.strips.iter_mut().for_each(|s| s.film.stop_and_wait());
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
        self.message = None;
        self.export = Some(Export { sources: l.paths(), rx, progress: 0.0, cancel, overwrite });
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
    let streaming = l.decoder.is_some() && l.decoder_next <= want && want - l.decoder_next <= (fps * 1.5) as usize;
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

/// How loud the clip's sound is in the saved clip ("Clip audio") and, for
/// clips with separate tracks, "Advanced sound options": each app, the PC
/// sound of clips recorded before app tracks, and your voice.
fn mix_row(ui: &mut egui::Ui, l: &mut Loaded, shared: &Shared, short: bool) {
    let theme = shared.theme.clone();
    let separate = l.pieces.iter().any(|p| p.probe.separate_audio);
    ui.horizontal_wrapped(|ui| {
        // Labels, sliders and the button share a middle line.
        ui.set_row_height(28.0);
        ui.label("Clip audio").on_hover_text(CLIP_TIP);
        volume_slider(ui, &theme, &mut l.mix.clip, CLIP_TIP);
        if separate {
            if ui.available_size_before_wrap().x < super::widgets::button_width(ui, ADVANCED) {
                ui.end_row();
            }
            let button = egui::Button::new(ADVANCED).selected(l.sound_open);
            let resp = ui.add(button).on_hover_text("Each app's sound and your voice");
            if resp.clicked() {
                l.sound_open = !l.sound_open;
            }
            let Loaded { pieces, mix, icons, sound_open, .. } = l;
            egui::Popup::from_response(&resp)
                .open_bool(sound_open)
                .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                .show(|ui| sound_options(ui, pieces, mix, icons, shared));
        }
        let some_plain = l.pieces.iter().any(|p| p.probe.audio_tracks > 0 && !p.probe.separate_audio);
        let beyond_clip = Mix { clip: 1.0, ..l.mix.clone() }.changed();
        if some_plain && beyond_clip {
            ui.label(dim(shared, "(clips recorded without separate tracks: only Clip audio)"));
        }
    });
    ui.add_space(if short { 0.0 } else { 4.0 });
}

const ADVANCED: &str = "Advanced sound options";
const CLIP_TIP: &str = "How loud the clip's sound is in the saved clip. Double-click: as recorded.";

/// A 0-200 % volume slider and its value.
fn volume_slider(ui: &mut egui::Ui, theme: &crate::themes::Theme, value: &mut f32, tip: &str) {
    if super::widgets::pill_slider_to(ui, theme, value, Mix::MAX, MIX_SLIDER_W).on_hover_text(tip).changed() {
        *value = (*value * 100.0).round() / 100.0;
    }
    super::widgets::label_w(ui, &format!("{:.0} %", *value * 100.0), MIX_VALUE_W);
}

/// What a row of the sound options stands for (its icon).
enum Who<'a> {
    App(&'a str),
    Others,
    Pc,
    Voice,
}

/// The "Advanced sound options" popup: one row per app (in the order the
/// pieces have them), the PC sound for clips without app tracks, your voice.
fn sound_options(
    ui: &mut egui::Ui,
    pieces: &[Piece],
    mix: &mut Mix,
    icons: &mut std::collections::HashMap<String, Option<TextureHandle>>,
    shared: &Shared,
) {
    const TIP: &str = "How loud this is in the saved clip. Double-click: as recorded.";
    let theme = shared.theme.clone();
    let mut apps: Vec<&str> = Vec::new();
    for p in pieces {
        for a in p.probe.apps() {
            if !apps.contains(&a.as_str()) {
                apps.push(a);
            }
        }
    }
    let old = pieces.iter().any(|p| p.probe.separate_audio && p.probe.apps().is_empty());
    ui.set_min_width(330.0);
    ui.label(RichText::new("Sound in the saved clip").strong());
    ui.add_space(4.0);
    let name_w = apps
        .iter()
        .map(|a| super::widgets::text_width(ui, *a, egui::TextStyle::Body))
        .chain(["PC sound", "Your voice"].map(|t| super::widgets::text_width(ui, t, egui::TextStyle::Body)))
        .fold(0.0f32, f32::max)
        .min(170.0);
    let row = |ui: &mut egui::Ui, who: Who, label: &str, value: &mut f32, icons: &mut std::collections::HashMap<String, Option<TextureHandle>>| {
        ui.horizontal(|ui| {
            ui.set_height(30.0);
            row_icon(ui, &who, icons, &theme);
            ui.allocate_ui_with_layout(vec2(name_w, 28.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                ui.set_min_width(name_w);
                ui.add(egui::Label::new(label).truncate()).on_hover_text(label);
            });
            volume_slider(ui, &theme, value, TIP);
        });
    };
    for name in &apps {
        let who = if *name == crate::audio::OTHER_APPS { Who::Others } else { Who::App(name) };
        let mut v = mix.app(name);
        row(ui, who, name, &mut v, icons);
        if v != mix.app(name) {
            *mix.app_mut(name) = v;
        }
    }
    if old {
        let label = if apps.is_empty() { "PC sound" } else { "PC sound (older clips)" };
        row(ui, Who::Pc, label, &mut mix.pc, icons);
    }
    row(ui, Who::Voice, "Your voice", &mut mix.mic, icons);
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        let muted = mix.mic == 0.0;
        let c = &shared.theme.colors;
        let mute = match muted {
            true => egui::Button::new(RichText::new("Mute voice").color(c.accent_text.0)).fill(c.accent.0),
            false => egui::Button::new("Mute voice"),
        };
        if ui.add(mute.small().selected(muted)).on_hover_text("Leave your voice out of the saved clip").clicked() {
            mix.mic = if muted { 1.0 } else { 0.0 };
        }
        let reset = Mix { clip: mix.clip, ..Mix::default() };
        if ui.add_enabled(*mix != reset, egui::Button::new("As recorded").small()).on_hover_text("Every app and your voice at 100 %").clicked() {
            *mix = reset;
        }
    });
    if apps.is_empty() && !old {
        ui.label(dim(shared, "No app had its own track in these clips."));
    }
}

/// A row's icon: the app's own (saved by the recorder), else its initial;
/// a grid for other apps, a speaker for the PC sound, a microphone.
fn row_icon(ui: &mut egui::Ui, who: &Who, icons: &mut std::collections::HashMap<String, Option<TextureHandle>>, theme: &crate::themes::Theme) {
    let (rect, _) = ui.allocate_exact_size(vec2(22.0, 22.0), Sense::hover());
    let p = ui.painter();
    let c = &theme.colors;
    match who {
        Who::App(name) => {
            let tex = icons.entry(name.to_string()).or_insert_with(|| {
                let (w, h, rgba) = read_icon(&crate::audio::icons::path_for(name))?;
                let img = egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba);
                Some(ui.ctx().load_texture(format!("app-icon-{name}"), img, TextureOptions::LINEAR))
            });
            match tex {
                Some(t) => {
                    p.image(t.id(), rect, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
                }
                None => {
                    p.rect_filled(rect.shrink(1.0), 5.0, c.accent.0);
                    let letter = name.chars().next().unwrap_or('?').to_uppercase().to_string();
                    p.text(rect.center(), egui::Align2::CENTER_CENTER, letter, egui::FontId::proportional(13.0), c.accent_text.0);
                }
            }
        }
        Who::Others => {
            let s = rect.shrink(4.0);
            let cell = (s.width() - 2.0) / 2.0;
            for (x, y) in [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
                let min = s.min + vec2(x * (cell + 2.0), y * (cell + 2.0));
                p.rect_filled(Rect::from_min_size(min, vec2(cell, cell)), 2.0, c.text_dim.0);
            }
        }
        Who::Pc => super::chrome::paint_icon(p, rect, super::chrome::Icon::Sound, c.text_dim.0),
        Who::Voice => {
            // A microphone: capsule, cradle, stand.
            let u = rect.width() / 20.0;
            let at = |x: f32, y: f32| rect.center() + vec2(x, y) * u;
            let stroke = Stroke::new(1.6 * u.max(0.75), c.text_dim.0);
            p.rect_filled(Rect::from_min_max(at(-3.0, -8.0), at(3.0, 3.0)), 3.0 * u, c.text_dim.0);
            let cradle: Vec<Pos2> =
                (0..=12).map(|i| std::f32::consts::PI * i as f32 / 12.0).map(|a| at(-6.0 * a.cos(), 0.0 + 6.0 * a.sin())).collect();
            p.add(egui::Shape::line(cradle, stroke));
            p.line_segment([at(0.0, 6.0), at(0.0, 9.0)], stroke);
        }
    }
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

/// A piece's card in [`pieces_strip`] (flatter in a `short` window).
fn card_size(short: bool) -> egui::Vec2 {
    vec2(168.0, if short { 40.0 } else { 50.0 })
}

/// The narrowest the status goes after the save buttons (else it takes a
/// line of its own). Long messages shorten to fit; hover shows them whole.
const STATUS_MIN_W: f32 = 150.0;

/// A label that never splits mid-text: on a narrow window it moves to the
/// next row whole.
fn whole_label(ui: &mut egui::Ui, text: impl Into<egui::WidgetText>) {
    let text = text.into();
    if ui.available_size_before_wrap().x < super::widgets::text_width(ui, text.clone(), egui::TextStyle::Body) {
        ui.end_row();
    }
    ui.add(egui::Label::new(text).wrap_mode(egui::TextWrapMode::Extend));
}

/// The "+ Add clip" card's width.
const ADD_CARD_W: f32 = 120.0;

/// How wide [`pieces_strip`] is with `n` pieces (it scrolls when wider than
/// the window).
fn pieces_width(ui: &egui::Ui, n: usize) -> f32 {
    let sp = ui.spacing().item_spacing.x;
    n as f32 * (card_size(false).x + 4.0 + sp) + ADD_CARD_W + sp
}

/// How wide [`mix_row`] is on one row (without the note it shows for clips
/// recorded without separate tracks: that one may wrap).
fn mix_width(ui: &egui::Ui) -> f32 {
    let sp = ui.spacing().item_spacing.x;
    let text = |t: &str| super::widgets::text_width(ui, t, egui::TextStyle::Body);
    text("Clip audio") + MIX_SLIDER_W + MIX_VALUE_W + super::widgets::button_width(ui, ADVANCED) + 4.0 * sp
}

const MIX_SLIDER_W: f32 = 120.0;
const MIX_VALUE_W: f32 = 44.0;

/// The pieces in order, as cards (click one to select it; flatter in a
/// `short` window), then an "Add clip" card. Returns true when that was
/// clicked.
fn pieces_strip(ui: &mut egui::Ui, l: &mut Loaded, colors: &crate::themes::Colors, mode: TrimMode, can_add: bool, short: bool) -> bool {
    let card = card_size(short);
    let (head_y, sub_y) = if short { (4.0, 21.0) } else { (8.0, 28.0) };
    let mut clicked = None;
    let mut add = false;
    egui::ScrollArea::horizontal().id_salt("pieces").max_height(card.y + 6.0).show(ui, |ui| {
        ui.horizontal(|ui| {
            for (i, piece) in l.pieces.iter().enumerate() {
                let (rect, resp) = ui.allocate_exact_size(card, Sense::click());
                resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, i == l.sel, format!("Piece {}", i + 1)));
                let selected = i == l.sel;
                let p = ui.painter_at(rect.expand(1.0));
                let bg = if selected {
                    colors.timeline_selection.0
                } else if resp.hovered() {
                    colors.widget_active.0
                } else {
                    colors.widget_hover.0
                };
                p.rect_filled(rect, 8.0, bg);
                if selected {
                    p.rect_stroke(rect, 8.0, Stroke::new(2.0, colors.accent.0), egui::StrokeKind::Inside);
                }
                let probe = &piece.probe;
                let name = probe.path.file_stem().unwrap_or_default().to_string_lossy().to_string();
                let text_w = rect.width() - 16.0;
                let head = super::widgets::one_line(&p, format!("{}  {name}", i + 1), egui::FontId::proportional(12.5), colors.text.0, text_w);
                let first = piece.first(mode);
                let sub = format!(
                    "{}\u{2013}{} · {}",
                    fmt_clock(probe.time_of(first)),
                    fmt_clock(probe.time_of(piece.end) + probe.frame_duration()),
                    fmt_length(piece.seconds(mode))
                );
                let sub = super::widgets::one_line(&p, sub, egui::FontId::proportional(11.0), colors.text_dim.0, text_w);
                let clip = rect.shrink2(vec2(8.0, 0.0));
                p.with_clip_rect(clip).galley(rect.min + vec2(8.0, head_y), head, colors.text.0);
                p.with_clip_rect(clip).galley(rect.min + vec2(8.0, sub_y), sub, colors.text_dim.0);
                if resp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                    clicked = Some(i);
                }
                ui.add_space(4.0);
            }
            // "+ Add clip": a dashed card after the pieces.
            let (rect, resp) = ui.allocate_exact_size(vec2(ADD_CARD_W, card.y), if can_add { Sense::click() } else { Sense::hover() });
            resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, can_add, "Add clip..."));
            let p = ui.painter_at(rect.expand(1.0));
            if can_add && resp.hovered() {
                p.rect_filled(rect, 8.0, colors.widget_hover.0);
            }
            let fg = if can_add { colors.text.0 } else { colors.text_dim.0 };
            let dashes = egui::Shape::dashed_line(
                &[rect.left_top(), rect.right_top(), rect.right_bottom(), rect.left_bottom(), rect.left_top()].map(|q| q + vec2(0.5, 0.5)),
                Stroke::new(1.0, colors.border.0),
                5.0,
                4.0,
            );
            p.extend(dashes);
            p.text(rect.center(), egui::Align2::CENTER_CENTER, "+  Add clip", egui::FontId::proportional(12.5), fg);
            let resp = resp.on_hover_text("Put another clip after the pieces, to join them");
            if can_add && resp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                add = true;
            }
        });
    });
    if let Some(i) = clicked {
        l.playing = None;
        l.select(i, mode);
    }
    add
}

/// The timeline: pictures of the clip, keyframe ticks, the pieces of this
/// clip (the selected one with two draggable handles) and the playhead.
/// Click or drag anywhere else to scrub; a click inside another piece
/// selects it. Flatter in a `short` window.
fn timeline(ui: &mut egui::Ui, l: &mut Loaded, colors: &crate::themes::Colors, mode: TrimMode, radius: f32, short: bool) {
    let n = l.probe.frame_count();
    let last = (n - 1).max(1) as f32;
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), if short { 56.0 } else { 70.0 }), Sense::click_and_drag());
    let track = Rect::from_min_max(pos2(rect.left() + 10.0, rect.top() + 16.0), pos2(rect.right() - 10.0, rect.bottom() - 10.0));
    let x_of = |f: usize| track.left() + track.width() * (f as f32 / last);
    let f_of = |x: f32| (((x - track.left()) / track.width()).clamp(0.0, 1.0) * last).round() as usize;
    let painter = ui.painter_at(rect);
    let dim = colors.text_dim.0;
    // The corners of `r`: round where it's at one of the track's ends.
    let ends = |track: Rect, r: Rect| {
        let round = radius.min(8.0) as u8;
        let at = |yes: bool| if yes { round } else { 0 };
        let (left, right) = (at(r.left() <= track.left()), at(r.right() >= track.right()));
        egui::CornerRadius { nw: left, sw: left, ne: right, se: right }
    };

    painter.rect_filled(track, radius.min(8.0), colors.timeline.0);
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
                painter.add(egui::epaint::RectShape::filled(r, ends(track, r), Color32::WHITE).with_texture(t.id(), uv));
            }
            left += tile;
        }
    }
    // Outline, so the track stays visible when it's the same color as the
    // background (OLED black).
    painter.rect_stroke(track, radius.min(8.0), Stroke::new(1.0, colors.border.0), egui::StrokeKind::Inside);
    // Time marks along the top: a labelled mark every few seconds, spaced
    // so the labels never crowd (a 10 s clip: every second; 5 minutes:
    // every 30 s), and small marks between them.
    let dur = l.probe.duration();
    let font = egui::FontId::proportional(10.5);
    let widest = painter.layout_no_wrap(fmt_mark(dur, dur), font.clone(), dim).size().x;
    let (major, minor) = mark_steps(f64::from(track.width()) / dur.max(0.001), f64::from(widest) + 28.0);
    let per_major = (major / minor).round() as u64;
    let mut i = 0u64;
    while i as f64 * minor <= dur + 1e-6 {
        let t = i as f64 * minor;
        let x = x_of(l.probe.frame_at(t));
        let is_major = i.is_multiple_of(per_major);
        let tick = if is_major { 6.0 } else { 3.0 };
        painter.line_segment([pos2(x, track.top() - tick), pos2(x, track.top())], Stroke::new(1.0, dim));
        if is_major && i > 0 {
            let galley = painter.layout_no_wrap(fmt_mark(t, dur), font.clone(), dim);
            let w = galley.size().x;
            let left = (x - w / 2.0).clamp(rect.left(), rect.right() - w);
            painter.galley(pos2(left, rect.top()), galley, dim);
        }
        i += 1;
    }
    // Keyframes as small ticks at the bottom of the track (left out when
    // they'd be a solid comb: long clips have one every second).
    if track.width() / l.probe.keyframes.len().max(1) as f32 >= 6.0 {
        let tick = if strip.is_some() { Color32::from_white_alpha(150) } else { dim };
        for &k in &l.probe.keyframes {
            let x = x_of(k);
            painter.line_segment([pos2(x, track.bottom() - 5.0), pos2(x, track.bottom())], Stroke::new(1.0, tick));
        }
    }

    // The other pieces of this clip, dimmer, numbered when there are several.
    let several = l.pieces.len() > 1;
    // Where the pictures stay (the pieces); the rest of the track is washed
    // out, the more so as it isn't saved.
    let mut kept: Vec<(f32, f32)> = Vec::new();
    for (i, piece) in l.pieces.iter().enumerate() {
        if i == l.sel || !Arc::ptr_eq(&piece.probe, &l.probe) {
            continue;
        }
        let r = Rect::from_min_max(pos2(x_of(piece.first(mode)), track.top()), pos2(x_of(piece.end), track.bottom()));
        if strip.is_some() {
            kept.push((r.left(), r.right()));
            painter.rect_filled(r, 0.0, colors.timeline.0.gamma_multiply(0.35));
        } else {
            painter.rect_filled(r, 0.0, colors.timeline_selection.0.gamma_multiply(0.45));
        }
        piece_number(&painter, r.left_top() + vec2(3.0, 2.0), i + 1, if strip.is_some() { None } else { Some(dim) });
    }
    let piece = l.piece().clone();
    let eff = piece.first(mode);
    let sel = Rect::from_min_max(pos2(x_of(eff), track.top()), pos2(x_of(piece.end), track.bottom()));
    if strip.is_some() {
        kept.push((sel.left(), sel.right()));
        for (left, right) in gaps(track.left(), track.right(), kept) {
            let r = Rect::from_min_max(pos2(left, track.top()), pos2(right, track.bottom()));
            painter.rect_filled(r, ends(track, r), colors.timeline.0.gamma_multiply(0.75));
        }
        painter.rect_stroke(sel, 0.0, Stroke::new(2.0, colors.accent.0), egui::StrokeKind::Inside);
    } else {
        painter.rect_filled(sel, 0.0, colors.timeline_selection.0);
    }
    if several {
        piece_number(&painter, sel.left_top() + vec2(6.0, 3.0), l.sel + 1, if strip.is_some() { None } else { Some(colors.text.0) });
    }
    if mode == TrimMode::Fast && eff != piece.start {
        // Where the handle was dragged to, before snapping.
        let x = x_of(piece.start);
        painter.line_segment([pos2(x, track.top()), pos2(x, track.bottom())], Stroke::new(1.0, colors.accent.0.gamma_multiply(0.5)));
    }
    for f in [eff, piece.end] {
        let handle = Rect::from_center_size(pos2(x_of(f), track.center().y), vec2(8.0, track.height() + 8.0));
        painter.rect_filled(handle, 3.0, colors.accent.0);
        for dy in [-4.0, 0.0, 4.0] {
            let y = handle.center().y + dy;
            painter.line_segment([pos2(handle.left() + 2.0, y), pos2(handle.right() - 2.0, y)], Stroke::new(1.0, colors.accent_text.0));
        }
    }
    let px = x_of(l.playhead);
    painter.line_segment([pos2(px, track.top() - 4.0), pos2(px, rect.bottom())], Stroke::new(2.0, colors.playhead.0));
    painter.add(egui::Shape::convex_polygon(
        vec![pos2(px - 5.0, track.top() - 9.0), pos2(px + 5.0, track.top() - 9.0), pos2(px, track.top() - 3.0)],
        colors.playhead.0,
        Stroke::NONE,
    ));

    // ---- interaction ----
    let near = |p: Pos2, f: usize| (p.x - x_of(f)).abs() <= 8.0;
    if let Some(p) = resp.hover_pos() {
        if near(p, eff) || near(p, piece.end) {
            ui.ctx().set_cursor_icon(CursorIcon::ResizeHorizontal);
        }
    }
    if resp.drag_started() {
        if let Some(p) = resp.interact_pointer_pos() {
            let drag = if near(p, piece.end) {
                Drag::End
            } else if near(p, eff) {
                Drag::Start
            } else {
                Drag::Playhead
            };
            if drag != Drag::Playhead {
                l.drag_before = Some(l.snapshot());
            }
            l.drag = Some(drag);
            l.playing = None;
        }
    }
    if let (Some(drag), Some(p)) = (l.drag, resp.interact_pointer_pos()) {
        let f = f_of(p.x);
        match drag {
            Drag::Start => {
                l.set_start(f);
                l.playhead = l.piece().first(mode);
            }
            Drag::End => {
                l.set_end(f);
                l.playhead = l.piece().end;
            }
            Drag::Playhead => l.playhead = f,
        }
    }
    if resp.drag_stopped() {
        l.drag = None;
        if let Some(before) = l.drag_before.take() {
            l.record(before); // the whole drag is one undo step
        }
    }
    if resp.clicked() {
        if let Some(p) = resp.interact_pointer_pos() {
            let f = f_of(p.x);
            let in_selected = (eff..=piece.end).contains(&f);
            let other = l
                .pieces
                .iter()
                .enumerate()
                .find(|(i, q)| *i != l.sel && Arc::ptr_eq(&q.probe, &l.probe) && (q.first(mode)..=q.end).contains(&f))
                .map(|(i, _)| i);
            if let (false, Some(i)) = (in_selected, other) {
                l.sel = i; // same clip: no preview change needed
            }
            stop_and_seek(l, f);
        }
    }
    if let Some(p) = resp.hover_pos() {
        let f = f_of(p.x);
        resp.on_hover_text_at_pointer(fmt_time(l.probe.time_of(f)));
    }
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
}
