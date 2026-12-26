//! The live preview while Snag isn't the window in front.
//!
//! Windows lets the app in front use the graphics card first. Next to a game
//! that keeps the card full, everything Snag's window draws waits its turn,
//! and the preview shows 30 to 40 of its 60 pictures a second until the user
//! switches to Snag. So while another app is in front, the preview is painted
//! by the processor instead: into a small layered window that lies exactly
//! over the preview's place (made like the tray menu). Windows' own
//! compositor, which doesn't wait for the game, puts it on screen.
//!
//! The layer lets the mouse through, never takes the focus and belongs to
//! Snag's window (it's minimized, covered and closed with it). As soon as
//! Snag is in front, the mouse is over it or anything opens on top of the
//! preview, the window draws the picture itself again.

use std::cell::RefCell;
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::Result;
use eframe::egui::{self, Rect};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

use crate::app::tray_menu::Surface;
use crate::capture::preview::Reader;

const CLASS_NAME: PCWSTR = w!("Snag.PreviewLayer");

/// The preview's place in the window, in pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Place {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    /// Of its two bottom corners (the status bar joins it on top).
    radius: f32,
}

#[derive(Default)]
struct State {
    /// The layer's window (0: not made yet).
    hwnd: isize,
    /// Set while the layer is in use.
    place: Option<Place>,
    /// The size of the picture in the layer (None: nothing to show yet).
    painted: Option<(i32, i32)>,
    /// The window takes over and is drawing its first picture.
    leaving: bool,
    /// Windows refused the layer: the window always draws the preview.
    failed: bool,
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

/// The window's side: decides when the layer is used, shows and hides it
/// (always on the window's own thread).
#[derive(Default)]
pub struct PreviewLayer {
    state: Arc<Mutex<State>>,
    /// Where it's shown on screen (None: hidden).
    shown: Option<(POINT, Place)>,
}

impl PreviewLayer {
    /// What `preview::watch` calls for each new picture: puts it into the
    /// layer while that's in use, else has the window redraw.
    pub fn painter(&self, redraw: impl Fn() + Send + 'static) -> impl Fn() + Send + 'static {
        let state = self.state.clone();
        move || {
            if paint(&state) {
                redraw();
            }
        }
    }

    /// Once per window pass, before it draws. `preview`: where the last pass
    /// drew a preview picture and its corner radius, in points (None: it
    /// drew none, or something covers it).
    pub fn update(&mut self, ctx: &egui::Context, owner: isize, preview: Option<(Rect, f32)>) {
        let owner = HWND(owner as *mut _);
        // SAFETY: a plain query.
        let in_front = unsafe { GetForegroundWindow() } == owner;
        let pointed_at = ctx.input(|i| i.pointer.has_pointer());
        let wanted = preview.filter(|_| !in_front && !pointed_at).map(|(r, radius)| {
            let scale = ctx.pixels_per_point();
            let px = |v: f32| (v * scale).round() as i32;
            let (x, y) = (px(r.left()), px(r.top()));
            Place { x, y, w: px(r.right()) - x, h: px(r.bottom()) - y, radius: radius * scale }
        });
        let mut st = lock(&self.state);
        match wanted.filter(|p| !st.failed && p.w > 0 && p.h > 0) {
            Some(place) => {
                if st.hwnd == 0 {
                    match create(owner) {
                        Ok(h) => st.hwnd = h.0 as isize,
                        Err(e) => {
                            log::warn!("preview layer: {e:#}; the window draws the preview itself");
                            st.failed = true;
                            return;
                        }
                    }
                }
                st.place = Some(place);
                st.leaving = false;
                let (hwnd, ready) = (HWND(st.hwnd as *mut _), st.painted == Some((place.w, place.h)));
                drop(st); // (showing and moving call back into Windows)
                if ready {
                    self.show(hwnd, owner, place);
                }
            }
            // The window draws the newest picture in this pass; the layer
            // goes in the next one, so no old picture flashes up between.
            None if self.shown.is_some() && !st.leaving => {
                st.leaving = true;
                ctx.request_repaint();
            }
            None => {
                if st.place.is_some() {
                    ctx.request_repaint();
                }
                let hwnd = HWND(st.hwnd as *mut _);
                (st.place, st.painted, st.leaving) = (None, None, false);
                drop(st);
                if self.shown.take().is_some() {
                    // SAFETY: our own window, on its thread.
                    unsafe {
                        let _ = ShowWindow(hwnd, SW_HIDE);
                    }
                }
            }
        }
    }

    /// Shows the layer over `place`, or moves it there.
    fn show(&mut self, hwnd: HWND, owner: HWND, place: Place) {
        let mut at = POINT { x: place.x, y: place.y };
        // SAFETY: our own windows, on their thread.
        unsafe {
            let _ = ClientToScreen(owner, &mut at);
            if self.shown == Some((at, place)) {
                return;
            }
            // Right above Snag's window, so under everything that covers it.
            let mut flags = SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW;
            let above = GetWindow(owner, GW_HWNDPREV).ok();
            if above == Some(hwnd) {
                flags |= SWP_NOZORDER;
            }
            if SetWindowPos(hwnd, Some(above.unwrap_or(HWND_TOP)), at.x, at.y, 0, 0, flags).is_ok() {
                self.shown = Some((at, place));
            }
        }
    }
}

/// Nothing Snag drew in the last pass (a menu, a dialog, a tooltip) lies
/// over `rect`.
pub fn uncovered(ctx: &egui::Context, rect: Rect) -> bool {
    let popup = egui::Popup::is_any_open(ctx);
    ctx.memory(|m| {
        !popup
            && m.top_modal_layer().is_none()
            && !m
                .areas()
                .visible_layer_ids()
                .iter()
                .any(|l| l.order != egui::Order::Background && m.area_rect(l.id).is_some_and(|r| r.intersects(rect)))
    })
}

fn create(owner: HWND) -> Result<HWND> {
    static CLASS: std::sync::Once = std::sync::Once::new();
    // SAFETY: a standard class and a popup window of it.
    unsafe {
        let instance = GetModuleHandleW(None)?.into();
        CLASS.call_once(|| {
            RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: instance, lpszClassName: CLASS_NAME, ..Default::default() });
        });
        let style = WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;
        Ok(CreateWindowExW(style, CLASS_NAME, w!(""), WS_POPUP, 0, 0, 0, 0, Some(owner), None, Some(instance), None)?)
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: default processing.
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

// ---- painting (the watcher's thread) -----------------------------------------

#[derive(Default)]
struct Painter {
    reader: Reader,
    surface: Option<Surface>,
    scaler: Scaler,
}

thread_local! {
    static PAINTER: RefCell<Painter> = RefCell::new(Painter::default());
}

/// Puts the newest picture into the layer. True: the window has to redraw
/// (it draws the preview itself, or the layer is ready to be shown).
fn paint(state: &Mutex<State>) -> bool {
    let (hwnd, place) = {
        let st = lock(state);
        let Some(place) = st.place else { return true };
        (HWND(st.hwnd as *mut _), place)
    };
    let size = (place.w, place.h);
    // The state isn't locked meanwhile: Windows may have to ask the window's
    // thread, which could be waiting for that lock.
    let painted = PAINTER.with_borrow_mut(|p| -> Result<bool> {
        if p.surface.as_ref().is_none_or(|s| s.size() != size) {
            p.surface = Some(Surface::new(size.0, size.1)?);
        }
        let Some(surface) = p.surface.as_mut() else { return Ok(false) };
        let (out, scaler) = (surface.pixels(), &mut p.scaler);
        let got = p.reader.next_frame_with(|w, h, px| scaler.scale(px, (w as usize, h as usize), out, (size.0 as usize, size.1 as usize)));
        if got.is_none() {
            return Ok(false); // nothing new, or overwritten while reading
        }
        round_bottom(out, size.0 as usize, size.1 as usize, place.radius);
        surface.show_in(hwnd, None)?;
        Ok(true)
    });
    let mut st = lock(state);
    match painted {
        Ok(true) if st.place.is_some() => {
            let first = st.painted != Some(size);
            st.painted = Some(size);
            first || st.leaving
        }
        Ok(_) => st.place.is_none() || st.leaving,
        Err(e) => {
            if !st.failed {
                log::warn!("preview layer: {e:#}; the window draws the preview itself");
            }
            st.failed = true;
            true
        }
    }
}

/// Resizes pictures smoothly (bilinear, like the graphics card does for the
/// window's own preview).
#[derive(Default)]
struct Scaler {
    /// For each output column: the left source pixel and how much of the
    /// right one (of 256). For the sizes in `for_widths`.
    columns: Vec<(u32, u32)>,
    for_widths: (usize, usize),
    /// One line between two source lines.
    line: Vec<u32>,
}

/// For output pixel `i` of `out`: the source pixel (of `src`) before it and
/// how much of the next one to mix in, of 256.
fn between(i: usize, src: usize, out: usize) -> (usize, u32) {
    let at = (((2 * i + 1) * src * 128 / out) as i64 - 128).clamp(0, (src as i64 - 1) * 256) as usize;
    ((at / 256).min(src.saturating_sub(2)), (at - (at / 256).min(src.saturating_sub(2)) * 256) as u32)
}

/// Mixes two pixels: `f` of 256 parts `b`.
#[inline(always)]
fn mix(a: u32, b: u32, f: u32) -> u32 {
    const M: u32 = 0x00ff_00ff;
    let low = ((a & M) * (256 - f) + (b & M) * f) >> 8 & M;
    let high = (((a >> 8) & M) * (256 - f) + ((b >> 8) & M) * f) & !M;
    low | high
}

impl Scaler {
    /// RGBA `src` to opaque BGRA `out` (4 bytes a pixel, no gaps).
    fn scale(&mut self, src: &[u8], (sw, sh): (usize, usize), out: &mut [u8], (w, h): (usize, usize)) {
        if sw < 2 || sh < 2 || src.len() < sw * sh * 4 {
            return;
        }
        if self.for_widths != (sw, w) {
            self.for_widths = (sw, w);
            self.columns = (0..w).map(|x| between(x, sw, w)).map(|(x, f)| (x as u32, f)).collect();
        }
        self.line.resize(sw, 0);
        let src = src.as_chunks::<4>().0;
        for (y, dst) in out.chunks_exact_mut(w * 4).take(h).enumerate() {
            let (sy, fy) = between(y, sh, h);
            let (a, b) = (&src[sy * sw..][..sw], &src[(sy + 1) * sw..][..sw]);
            for ((l, a), b) in self.line.iter_mut().zip(a).zip(b) {
                *l = mix(u32::from_le_bytes(*a), u32::from_le_bytes(*b), fy);
            }
            for (o, &(x, f)) in dst.as_chunks_mut::<4>().0.iter_mut().zip(&self.columns) {
                let x = (x as usize).min(sw - 2);
                let [r, g, b, _] = mix(self.line[x], self.line[x + 1], f).to_le_bytes();
                *o = [b, g, r, 255];
            }
        }
    }
}

/// Cuts smooth round corners out of the picture's bottom edge (premultiplied
/// BGRA: the window shows through).
fn round_bottom(px: &mut [u8], w: usize, h: usize, radius: f32) {
    let n = (radius.ceil() as usize).min(w / 2).min(h);
    for y in 0..n {
        for x in 0..n {
            let (dx, dy) = (radius - x as f32 - 0.5, radius - y as f32 - 0.5);
            let inside = if dx > 0.0 && dy > 0.0 { (radius - dx.hypot(dy) + 0.5).clamp(0.0, 1.0) } else { 1.0 };
            if inside < 1.0 {
                for x in [x, w - 1 - x] {
                    let at = ((h - 1 - y) * w + x) * 4;
                    px[at..at + 4].iter_mut().for_each(|v| *v = (*v as f32 * inside).round() as u8);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scaled(src: &[u8], s: (usize, usize), o: (usize, usize)) -> Vec<u8> {
        let mut out = vec![0; o.0 * o.1 * 4];
        Scaler::default().scale(src, s, &mut out, o);
        out
    }

    #[test]
    fn scaling_keeps_the_picture() {
        // The same size: the same pixels, red and blue swapped.
        let src: Vec<u8> = (0..64 * 36 * 4).map(|i| if i % 4 == 3 { 255 } else { (i * 7 % 251) as u8 }).collect();
        let same = scaled(&src, (64, 36), (64, 36));
        for (a, b) in src.as_chunks::<4>().0.iter().zip(same.as_chunks::<4>().0) {
            assert_eq!([a[2], a[1], a[0], 255], *b);
        }
        // Against exact math, smaller and bigger.
        for (w, h) in [(47, 26), (150, 85), (64, 85), (3, 2)] {
            let out = scaled(&src, (64, 36), (w, h));
            for y in 0..h {
                for x in 0..w {
                    let at = |i: usize, s: usize, o: usize| ((i as f64 + 0.5) * s as f64 / o as f64 - 0.5).clamp(0.0, s as f64 - 1.0);
                    let (fx, fy) = (at(x, 64, w), at(y, 36, h));
                    let p = |x: usize, y: usize| src[(y.min(35) * 64 + x.min(63)) * 4 + 1] as f64;
                    let (x0, y0) = (fx as usize, fy as usize);
                    let (tx, ty) = (fx.fract(), fy.fract());
                    let want = (p(x0, y0) * (1.0 - tx) + p(x0 + 1, y0) * tx) * (1.0 - ty) + (p(x0, y0 + 1) * (1.0 - tx) + p(x0 + 1, y0 + 1) * tx) * ty;
                    let got = out[(y * w + x) * 4 + 1] as f64;
                    assert!((want - got).abs() < 4.0, "{w}x{h} at {x},{y}: {got}, not {want:.1}");
                }
            }
        }
    }

    #[test]
    fn only_the_bottom_corners_are_cut() {
        let mut px = vec![255u8; 40 * 30 * 4];
        round_bottom(&mut px, 40, 30, 12.0);
        let alpha = |x: usize, y: usize| px[(y * 40 + x) * 4 + 3];
        assert_eq!((alpha(0, 0), alpha(39, 0)), (255, 255));
        assert_eq!((alpha(0, 29), alpha(39, 29)), (0, 0));
        assert_eq!((alpha(20, 29), alpha(0, 15), alpha(6, 23)), (255, 255, 255));
        assert_eq!(alpha(3, 27), alpha(36, 27), "both sides alike");
    }

    #[test]
    #[ignore = "timing only: cargo test --release --lib -- --ignored layer_speed --nocapture"]
    fn layer_speed() {
        let src = vec![90u8; 960 * 540 * 4];
        let mut s = Scaler::default();
        for (w, h) in [(736, 414), (1200, 675)] {
            let mut out = vec![0; w * h * 4];
            let t = std::time::Instant::now();
            for _ in 0..200 {
                s.scale(&src, (960, 540), &mut out, (w, h));
            }
            println!("960x540 to {w}x{h}: {:.2} ms", t.elapsed().as_secs_f64() * 5.0);
        }
    }
}
