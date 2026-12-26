//! The menu of the tray icon: a small panel of tiles in the colors of the
//! user's theme (replay buffer, record, clips folder, settings, and Quit).
//!
//! It is a plain Win32 popup of the core process, not an egui window: the
//! core has no UI toolkit loaded, and a menu has to be there the moment it's
//! asked for. Direct2D and DirectWrite draw it in software into a bitmap that
//! Windows shows as a "layered" window (per-pixel transparency, for the round
//! corners). A second window behind it holds the shadow and lets clicks
//! through. All of it is created when the menu opens and freed when it closes.
//!
//! Everything here runs on the main thread. Win32 calls such as
//! `DestroyWindow` or `SetForegroundWindow` call `wndproc` back before they
//! return, so `OPEN` is never borrowed across them.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use eframe::egui::Color32;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, Interface, PCWSTR, w};
use windows_numerics::{Matrix3x2, Vector2};

use super::controller::{Event, TrayAction};
use crate::brand;
use crate::themes::Theme;

/// What the menu shows. The controller sends it with every tray update.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MenuState {
    pub buffer: BufferState,
    pub buffer_seconds: u32,
    pub record: RecordState,
    /// The record hotkey, as shown to the user.
    pub record_key: String,
    /// Theme id (see `themes`).
    pub theme: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum BufferState {
    On,
    #[default]
    Off,
    /// Off, but it starts by itself once ffmpeg is found.
    NeedsFfmpeg,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum RecordState {
    #[default]
    Idle,
    /// Asked for; begins as soon as the replay buffer runs.
    Starting,
    Recording(Instant),
    /// Whole-session mode records all the time: the tile saves what's
    /// recorded so far instead of starting and stopping.
    Session { saving: bool },
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Item {
    Buffer,
    Record,
    Folder,
    Settings,
    Quit,
}

/// In reading order (Tab goes through them like this).
const ITEMS: [Item; 5] = [Item::Buffer, Item::Record, Item::Folder, Item::Settings, Item::Quit];

// ---- the design's measurements (at 100% scaling) ---------------------------

const WIDTH: f32 = 290.0;
const HEIGHT: f32 = 242.0;
/// Panel edge to content: the 1 px border and 10 px of padding.
const INSET: f32 = 11.0;
const GAP: f32 = 8.0;
const TILE_W: f32 = 130.0;
const TILE_H: f32 = 86.0;
/// Tile edge to content: the 1 px border and 12 px of padding.
const TILE_INSET: f32 = 13.0;
const FOOTER_H: f32 = 32.0;
/// Space between the menu and the taskbar, and to the screen's sides.
const TASKBAR_GAP: f32 = 10.0;
const SIDE_GAP: f32 = 18.0;
/// Shadow: moved down by this much, blurred (sigma), this dark.
const SHADOW_DOWN: f32 = 14.0;
const SHADOW_SIGMA: f32 = 18.0;
const SHADOW_ALPHA: f32 = 0.45;

type Rgb = [f32; 3];

fn rgb(c: Color32) -> Rgb {
    let [r, g, b, _] = c.to_srgba_unmultiplied();
    bytes([r, g, b])
}

fn bytes(c: [u8; 3]) -> Rgb {
    c.map(|v| f32::from(v) / 255.0)
}

/// A theme's colors and corners, as the menu uses them.
struct Look {
    panel: Rgb,
    tile: Rgb,
    border: Rgb,
    text: Rgb,
    dim: Rgb,
    accent: Rgb,
    on_accent: Rgb,
    error: Rgb,
    on_error: Rgb,
    glyph: Rgb,
    /// The logo's dot while nothing is recorded.
    off: Rgb,
    radius: f32,
    panel_radius: f32,
}

impl Look {
    fn of(t: &Theme) -> Look {
        let c = &t.colors;
        // Some themes (Daylight) have widgets in the panel's own color, told
        // apart by their border: tiles need to stand out more than that.
        let tile = if c.widget == c.panel { c.background } else { c.widget };
        let radius = t.corner_radius.clamp(0.0, 24.0);
        Look {
            panel: rgb(c.panel.0),
            tile: rgb(tile.0),
            border: rgb(c.border.0),
            text: rgb(c.text.0),
            dim: rgb(c.text_dim.0),
            accent: rgb(c.accent.0),
            on_accent: rgb(c.accent_text.0),
            error: rgb(c.error.0),
            on_error: if t.dark { bytes([0x1a, 0x0b, 0x0e]) } else { [1.0; 3] },
            glyph: bytes(if t.dark { brand::LIGHT } else { brand::DARK_GLYPH }),
            off: bytes(if t.dark { brand::MUTED } else { brand::MUTED_ON_LIGHT }),
            radius,
            panel_radius: radius + (radius / 2.0).min(4.0),
        }
    }
}

// ---- layout ----------------------------------------------------------------

/// A rectangle in whole pixels, so edges stay sharp at every scaling.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Area {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

impl Area {
    fn contains(&self, x: i32, y: i32) -> bool {
        let (x, y) = (x as f32, y as f32);
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }

    fn rounded(&self, grow: f32, radius: f32) -> D2D1_ROUNDED_RECT {
        let r = (radius + grow).max(0.0);
        D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: self.x - grow,
                top: self.y - grow,
                right: self.x + self.w + grow,
                bottom: self.y + self.h + grow,
            },
            radiusX: r,
            radiusY: r,
        }
    }
}

fn area(scale: f32, x: f32, y: f32, w: f32, h: f32) -> Area {
    let px = |v: f32| (v * scale).round();
    Area { x: px(x), y: px(y), w: px(x + w) - px(x), h: px(y + h) - px(y) }
}

/// Where the tiles are. (Quit's width depends on its text: `Painter::quit`.)
fn tile_area(item: Item, scale: f32) -> Area {
    let (col, row) = match item {
        Item::Buffer => (0.0, 0.0),
        Item::Record => (1.0, 0.0),
        Item::Folder => (0.0, 1.0),
        Item::Settings | Item::Quit => (1.0, 1.0),
    };
    area(scale, INSET + col * (TILE_W + GAP), INSET + row * (TILE_H + GAP), TILE_W, TILE_H)
}

/// Top-left corner for a menu of `size`, next to the tray icon: centered on
/// it as far as the screen's edge allows, on the taskbar's inner side. An
/// icon that isn't on the taskbar (the `^` overflow) gets it right above.
fn place(icon: RECT, work: RECT, monitor: RECT, size: SIZE, scale: f32) -> POINT {
    let gap = (TASKBAR_GAP * scale).round() as i32;
    let side = (SIDE_GAP * scale).round() as i32;
    let clamp = |v: i32, lo: i32, hi: i32| v.min(hi).max(lo);
    let center = |a: i32, b: i32, len: i32| (a + b - len) / 2;
    let x = clamp(center(icon.left, icon.right, size.cx), work.left + side, work.right - side - size.cx);
    let y = clamp(center(icon.top, icon.bottom, size.cy), work.top + gap, work.bottom - gap - size.cy);
    let (ix, iy) = ((icon.left + icon.right) / 2, (icon.top + icon.bottom) / 2);
    if iy >= work.bottom && work.bottom < monitor.bottom {
        POINT { x, y: work.bottom - gap - size.cy }
    } else if iy < work.top {
        POINT { x, y: work.top + gap }
    } else if ix < work.left {
        POINT { x: work.left + gap, y }
    } else if ix >= work.right {
        POINT { x: work.right - gap - size.cx, y }
    } else if icon.top - gap - size.cy >= work.top {
        POINT { x, y: icon.top - gap - size.cy }
    } else {
        POINT { x, y: clamp(icon.bottom + gap, work.top + gap, work.bottom - gap - size.cy) }
    }
}

/// `4:12` is shown as `04:12`; from an hour on, `1:04:12`.
fn fmt_elapsed(seconds: u64) -> String {
    let (h, m, s) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m:02}:{s:02}") }
}

// ---- drawing ---------------------------------------------------------------

/// A bitmap Direct2D can draw into and a layered window can show
/// (premultiplied BGRA, top row first).
pub(crate) struct Surface {
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    size: SIZE,
}

impl Surface {
    pub(crate) fn new(w: i32, h: i32) -> Result<Surface> {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // negative: top row first
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        // SAFETY: a memory DC with our own bitmap selected; Drop frees both.
        unsafe {
            let dc = CreateCompatibleDC(None);
            ensure!(!dc.is_invalid(), "CreateCompatibleDC failed");
            let mut bits = std::ptr::null_mut();
            match CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) {
                Ok(bitmap) => {
                    let old = SelectObject(dc, bitmap.into());
                    Ok(Surface { dc, bitmap, old, bits: bits.cast(), size: SIZE { cx: w, cy: h } })
                }
                Err(e) => {
                    let _ = DeleteDC(dc);
                    Err(e).context("CreateDIBSection")
                }
            }
        }
    }

    /// (width, height) in pixels.
    pub(crate) fn size(&self) -> (i32, i32) {
        (self.size.cx, self.size.cy)
    }

    pub(crate) fn pixels(&mut self) -> &mut [u8] {
        // SAFETY: the bitmap has w * h * 4 bytes for as long as we own it;
        // GdiFlush finishes any drawing still queued for it.
        unsafe {
            let _ = GdiFlush();
            std::slice::from_raw_parts_mut(self.bits, (self.size.cx * self.size.cy * 4) as usize)
        }
    }

    /// Shows the bitmap as the contents of a layered window. `at`: also move
    /// the window there (and give it the bitmap's size).
    pub(crate) fn show_in(&self, hwnd: HWND, at: Option<POINT>) -> Result<()> {
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let origin = POINT::default();
        // SAFETY: every pointer is to a local that outlives the call.
        unsafe {
            UpdateLayeredWindow(
                hwnd,
                None,
                at.as_ref().map(|p| p as *const _),
                Some(&self.size),
                Some(self.dc),
                Some(&origin),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            )
        }
        .context("UpdateLayeredWindow")
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        // SAFETY: freeing what `new` created, bitmap deselected first.
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

/// One step of an icon's outline, in the icon's own 24-unit grid.
enum Seg {
    Move(f32, f32),
    Line(f32, f32),
    /// Circle arc to `(x, y)` with radius `r`: the long way around,
    /// counterclockwise (all the icons need).
    Arc(f32, f32, f32),
    Circle(f32, f32, f32),
    Close,
}
use Seg::{Arc, Circle, Close, Line, Move};

const ICON_REPLAY: &[Seg] = &[
    Move(4.0, 12.0),
    Arc(6.6, 6.1, 8.0),
    Move(4.0, 4.0),
    Line(4.0, 8.5),
    Line(8.5, 8.5),
    Move(12.0, 8.0),
    Line(12.0, 12.0),
    Line(15.0, 14.0),
];
const ICON_FOLDER: &[Seg] =
    &[Move(3.0, 6.0), Line(9.0, 6.0), Line(11.0, 8.0), Line(21.0, 8.0), Line(21.0, 19.0), Line(3.0, 19.0), Close];
const ICON_SETTINGS: &[Seg] = &[
    Move(4.0, 7.0),
    Line(13.0, 7.0),
    Move(19.0, 7.0),
    Line(20.0, 7.0),
    Move(4.0, 17.0),
    Line(5.0, 17.0),
    Move(11.0, 17.0),
    Line(20.0, 17.0),
    Circle(16.0, 7.0, 2.6),
    Circle(8.0, 17.0, 2.6),
];
const ICON_QUIT: &[Seg] = &[Move(12.0, 4.0), Line(12.0, 12.0), Move(7.0, 7.0), Arc(17.0, 7.0, 7.0)];

fn vec2(x: f32, y: f32) -> Vector2 {
    Vector2 { X: x, Y: y }
}

fn ellipse(x: f32, y: f32, r: f32) -> D2D1_ELLIPSE {
    D2D1_ELLIPSE { point: vec2(x, y), radiusX: r, radiusY: r }
}

#[derive(Clone, Copy)]
enum Weight {
    Medium,
    Bold,
}

/// A line of text, measured and ready to draw.
struct Text {
    layout: IDWriteTextLayout,
    width: f32,
    /// From the layout's top to the baseline.
    baseline: f32,
    /// Above and below the baseline, in whole pixels (as browsers do it).
    ascent: f32,
    descent: f32,
}

#[derive(Clone)]
struct Font {
    collection: IDWriteFontCollection1,
    family: HSTRING,
}

/// Fonts loaded from memory. DirectWrite wants the loader unregistered
/// before it goes away.
struct Fonts {
    dwrite: IDWriteFactory5,
    loader: IDWriteInMemoryFontFileLoader,
}

impl Fonts {
    fn new() -> Result<Fonts> {
        // SAFETY: plain COM creation.
        unsafe {
            let dwrite: IDWriteFactory5 = DWriteCreateFactory(DWRITE_FACTORY_TYPE_ISOLATED).context("DWriteCreateFactory")?;
            let loader = dwrite.CreateInMemoryFontFileLoader()?;
            dwrite.RegisterFontFileLoader(&loader)?;
            Ok(Fonts { dwrite, loader })
        }
    }

    /// One font file as a collection of its own, so asking for its family
    /// can't silently give another font.
    fn load(&self, data: &[u8]) -> Result<Font> {
        // SAFETY: with no owner object, DirectWrite copies `data`.
        unsafe {
            let file = self.loader.CreateInMemoryFontFileReference(&self.dwrite, data.as_ptr().cast(), data.len() as u32, None)?;
            let set = self.dwrite.CreateFontSetBuilder()?;
            set.AddFontFile(&file)?;
            let collection = self.dwrite.CreateFontCollectionFromFontSet(&set.CreateFontSet()?)?;
            ensure!(collection.GetFontFamilyCount() > 0, "no font in the file");
            let names = collection.GetFontFamily(0)?.GetFamilyNames()?;
            let mut name = vec![0u16; names.GetStringLength(0)? as usize + 1];
            names.GetString(0, &mut name)?;
            name.pop();
            Ok(Font { collection, family: HSTRING::from_wide(&name) })
        }
    }
}

impl Drop for Fonts {
    fn drop(&mut self) {
        // SAFETY: registered in `new`.
        unsafe {
            let _ = self.dwrite.UnregisterFontFileLoader(&self.loader);
        }
    }
}

struct Painter {
    scale: f32,
    look: Look,
    target: ID2D1DCRenderTarget,
    d2d: ID2D1Factory,
    round: ID2D1StrokeStyle,
    logo: ID2D1Geometry,
    medium: Font,
    bold: Font,
    fonts: Fonts,
    surface: Surface,
    /// The Quit button: as wide as its text needs, at the right.
    quit: Area,
}

impl Painter {
    fn new(theme: &Theme, scale: f32) -> Result<Painter> {
        let size = area(scale, 0.0, 0.0, WIDTH, HEIGHT);
        let surface = Surface::new(size.w as i32, size.h as i32)?;
        let fonts = Fonts::new()?;
        // A theme can bring its own font file; without one it's DM Sans.
        let own = theme.fonts.family.as_ref().and_then(|file| {
            let path = crate::paths::themes_dir().join(file);
            let data = std::fs::read(&path).map_err(|e| log::warn!("theme font {}: {e}", path.display())).ok()?;
            let font = fonts.load(&data).map_err(|e| log::warn!("theme font {}: {e:#}", path.display())).ok()?;
            Some((font.clone(), font))
        });
        let (medium, bold) = match own {
            Some(f) => f,
            None => (fonts.load(crate::themes::DM_SANS_MEDIUM)?, fonts.load(crate::themes::DM_SANS_BOLD)?),
        };
        // SAFETY: COM calls with pointers to locals.
        unsafe {
            let d2d: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).context("D2D1CreateFactory")?;
            let target = d2d.CreateDCRenderTarget(&D2D1_RENDER_TARGET_PROPERTIES {
                // In software: a menu this small doesn't need the graphics
                // card, which has a game to draw.
                r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
                dpiX: 96.0,
                dpiY: 96.0,
                ..Default::default()
            })?;
            // ClearType needs an opaque background; this window has none.
            target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            let round = d2d.CreateStrokeStyle(
                &D2D1_STROKE_STYLE_PROPERTIES {
                    startCap: D2D1_CAP_STYLE_ROUND,
                    endCap: D2D1_CAP_STYLE_ROUND,
                    dashCap: D2D1_CAP_STYLE_ROUND,
                    lineJoin: D2D1_LINE_JOIN_ROUND,
                    miterLimit: 10.0,
                    ..Default::default()
                },
                None,
            )?;
            let logo = logo_shape(&d2d, &round)?;
            let quit = tile_area(Item::Folder, scale); // measured next
            let mut p = Painter { scale, look: Look::of(theme), target, d2d, round, logo, medium, bold, fonts, surface, quit };
            let w = p.quit_text()?.width / scale + 10.0 + 15.0 + 7.0 + 10.0;
            p.quit = area(scale, WIDTH - INSET - w, INSET + 2.0 * (TILE_H + GAP), w, FOOTER_H);
            Ok(p)
        }
    }

    fn px(&self, v: f32) -> f32 {
        v * self.scale
    }

    /// A 1 px line of the design: whole pixels, never thinner than one.
    fn line(&self) -> f32 {
        self.scale.floor().max(1.0)
    }

    fn brush(&self, c: Rgb, alpha: f32) -> Result<ID2D1SolidColorBrush> {
        let color = D2D1_COLOR_F { r: c[0], g: c[1], b: c[2], a: alpha };
        // SAFETY: COM call with a pointer to a local.
        Ok(unsafe { self.target.CreateSolidColorBrush(&color, None) }?)
    }

    fn text(&self, s: &str, weight: Weight, size: f32, max_width: f32) -> Result<Text> {
        let (font, w) = match weight {
            Weight::Medium => (&self.medium, DWRITE_FONT_WEIGHT_MEDIUM),
            Weight::Bold => (&self.bold, DWRITE_FONT_WEIGHT_BOLD),
        };
        let wide: Vec<u16> = s.encode_utf16().collect();
        // SAFETY: COM calls with pointers to locals.
        unsafe {
            let format = self.fonts.dwrite.CreateTextFormat(
                &font.family,
                &font.collection,
                w,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                self.px(size),
                w!("en-us"),
            )?;
            format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
            // Too long (a hotkey with many keys): "Ctrl+Shift+...".
            let dots = self.fonts.dwrite.CreateEllipsisTrimmingSign(&format)?;
            let trimming = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, ..Default::default() };
            format.SetTrimming(&trimming, &dots)?;
            let layout = self.fonts.dwrite.CreateTextLayout(&wide, &format, max_width, 1000.0)?;
            let mut m = DWRITE_TEXT_METRICS::default();
            layout.GetMetrics(&mut m)?;
            let (mut line, mut n) = ([DWRITE_LINE_METRICS::default()], 0);
            layout.GetLineMetrics(Some(&mut line), &mut n)?;
            Ok(Text {
                layout,
                width: m.width,
                baseline: line[0].baseline,
                ascent: line[0].baseline.round(),
                descent: (line[0].height - line[0].baseline).round(),
            })
        }
    }

    /// Draws `t` with its baseline at `y`.
    fn draw_text(&self, t: &Text, x: f32, y: f32, color: Rgb) -> Result<()> {
        let brush = self.brush(color, 1.0)?;
        let top = y.round() - t.baseline;
        // SAFETY: COM call; drawing happens between BeginDraw and EndDraw.
        unsafe { self.target.DrawTextLayout(vec2(x, top), &t.layout, &brush, D2D1_DRAW_TEXT_OPTIONS_NONE) };
        Ok(())
    }

    /// Draws with `(x, y)` (pixels) as the origin and `unit` pixels per unit.
    fn at(&self, x: f32, y: f32, unit: f32, draw: impl FnOnce()) {
        // SAFETY: COM calls with pointers to locals.
        unsafe {
            self.target.SetTransform(&Matrix3x2 { M11: unit, M12: 0.0, M21: 0.0, M22: unit, M31: x, M32: y });
            draw();
            self.target.SetTransform(&Matrix3x2::identity());
        }
    }

    fn icon(&self, segs: &[Seg], x: f32, y: f32, size: f32, color: Rgb) -> Result<()> {
        let shape = outline(&self.d2d, segs)?;
        let brush = self.brush(color, 1.0)?;
        // SAFETY: COM call; drawing happens between BeginDraw and EndDraw.
        self.at(x, y, self.px(size) / 24.0, || unsafe { self.target.DrawGeometry(&shape, &brush, 1.8, &self.round) });
        Ok(())
    }

    /// Fills a rounded box and draws its border just inside the edge.
    fn boxed(&self, a: &Area, radius: f32, fill: Rgb, border: Rgb) -> Result<()> {
        let line = self.line();
        let (fill, border) = (self.brush(fill, 1.0)?, self.brush(border, 1.0)?);
        // SAFETY: COM calls with pointers to locals.
        unsafe {
            self.target.FillRoundedRectangle(&a.rounded(0.0, radius), &fill);
            self.target.DrawRoundedRectangle(&a.rounded(-line / 2.0, radius), &border, line, None);
        }
        Ok(())
    }

    fn quit_text(&self) -> Result<Text> {
        self.text("Quit", Weight::Medium, 13.0, self.px(100.0))
    }

    fn area_of(&self, item: Item) -> Area {
        match item {
            Item::Quit => self.quit,
            _ => tile_area(item, self.scale),
        }
    }

    fn item_at(&self, x: i32, y: i32) -> Option<Item> {
        ITEMS.into_iter().find(|&i| self.area_of(i).contains(x, y))
    }

    fn paint(&mut self, state: &MenuState, hot: Option<Item>, focus: Option<Item>) -> Result<()> {
        let bounds = RECT { left: 0, top: 0, right: self.surface.size.cx, bottom: self.surface.size.cy };
        // SAFETY: the DC and its bitmap live as long as `self`; every
        // BeginDraw gets its EndDraw.
        unsafe {
            self.target.BindDC(self.surface.dc, &bounds)?;
            self.target.BeginDraw();
            self.target.Clear(Some(&D2D1_COLOR_F::default()));
            let drawn = self.draw(state, hot, focus);
            self.target.EndDraw(None, None)?;
            drawn
        }
    }

    fn draw(&self, state: &MenuState, hot: Option<Item>, focus: Option<Item>) -> Result<()> {
        let l = &self.look;
        self.boxed(&area(self.scale, 0.0, 0.0, WIDTH, HEIGHT), self.px(l.panel_radius), l.panel, l.border)?;
        for item in [Item::Buffer, Item::Record, Item::Folder, Item::Settings] {
            self.tile(item, state, hot == Some(item))?;
        }
        self.footer(state, hot == Some(Item::Quit))?;
        if let Some(a) = focus.map(|i| self.area_of(i)) {
            let brush = self.brush(bytes([0x9e, 0xc5, 0xff]), 1.0)?;
            // 2 px wide, 1 px away from the button.
            // SAFETY: COM call with a pointer to a local.
            unsafe { self.target.DrawRoundedRectangle(&a.rounded(self.px(2.0), self.px(l.radius)), &brush, self.px(2.0), None) };
        }
        Ok(())
    }

    fn tile(&self, item: Item, state: &MenuState, hot: bool) -> Result<()> {
        let l = &self.look;
        // (fill, text, second line)
        let plain = (l.tile, l.text, l.dim);
        let (title, sub, (fill, fg, sub_fg)) = match item {
            Item::Buffer => match state.buffer {
                BufferState::On => (
                    "Replay buffer",
                    format!("On · {} s", state.buffer_seconds),
                    (l.accent, l.on_accent, l.on_accent),
                ),
                BufferState::Off => ("Replay buffer", "Off".into(), (l.tile, l.text, l.text)),
                BufferState::NeedsFfmpeg => ("Replay buffer", "Needs ffmpeg".into(), (l.tile, l.text, l.text)),
            },
            Item::Record => match state.record {
                RecordState::Idle => ("Record", state.record_key.clone(), plain),
                RecordState::Starting => ("Record", "Starting...".into(), plain),
                RecordState::Recording(since) => (
                    "Recording",
                    format!("{} · Stop", fmt_elapsed(since.elapsed().as_secs())),
                    (l.error, l.on_error, l.on_error),
                ),
                RecordState::Session { saving: false } => ("Save session", state.record_key.clone(), plain),
                RecordState::Session { saving: true } => ("Save session", "Saving...".into(), plain),
            },
            Item::Folder => ("Clips folder", "Open in Explorer".into(), plain),
            Item::Settings | Item::Quit => ("Settings", "Open Snag".into(), plain),
        };
        // The mouse over a tile makes all of it a little brighter.
        let lit = |c: Rgb| if hot { c.map(|v| (v * 1.09).min(1.0)) } else { c };

        let a = tile_area(item, self.scale);
        self.boxed(&a, self.px(l.radius), lit(fill), lit(l.border))?;
        let (x, y) = (a.x + self.px(TILE_INSET), a.y + self.px(TILE_INSET));
        match item {
            Item::Buffer => self.icon(ICON_REPLAY, x, y, 18.0, lit(fg))?,
            Item::Folder => self.icon(ICON_FOLDER, x, y, 18.0, lit(fg))?,
            Item::Settings | Item::Quit => self.icon(ICON_SETTINGS, x, y, 18.0, lit(fg))?,
            Item::Record => {
                // A red dot; a square ("stop") while recording.
                let (color, r) = match state.record {
                    RecordState::Recording(_) => (l.on_error, 2.0),
                    _ => (l.error, 7.0),
                };
                let dot = Area { x: x + self.px(2.0), y: y + self.px(2.0), w: self.px(14.0), h: self.px(14.0) };
                let brush = self.brush(lit(color), 1.0)?;
                // SAFETY: COM call with a pointer to a local.
                unsafe { self.target.FillRoundedRectangle(&dot.rounded(0.0, self.px(r)), &brush) };
            }
        }
        let max = a.w - 2.0 * self.px(TILE_INSET);
        let title = self.text(title, Weight::Bold, 14.0, max)?;
        let sub = self.text(&sub, Weight::Medium, 12.0, max)?;
        let bottom = a.y + a.h - self.px(TILE_INSET);
        let title_y = bottom - sub.descent - sub.ascent - self.px(1.0) - title.descent;
        self.draw_text(&title, x, title_y, lit(fg))?;
        self.draw_text(&sub, x, bottom - sub.descent, lit(sub_fg))
    }

    /// The logo and "snag" at the left, Quit at the right.
    fn footer(&self, state: &MenuState, quit_hot: bool) -> Result<()> {
        let l = &self.look;
        let (quit, quit_text) = (&self.quit, self.quit_text()?);
        let middle = quit.y + quit.h / 2.0;

        // The logo's 92 x 104 units fit into 15 x 17.
        let unit = self.px(15.0) / 92.0;
        let x = self.px(INSET + 6.0);
        let (glyph, dot) = (self.brush(l.glyph, 1.0)?, self.brush(self.dot_color(state), 1.0)?);
        // SAFETY: COM calls; drawing happens between BeginDraw and EndDraw.
        self.at(x - 20.0 * unit, middle - 60.0 * unit, unit, || unsafe {
            self.target.FillGeometry(&self.logo, &glyph, None);
            self.target.FillEllipse(&ellipse(74.0, 37.0, 8.0), &dot);
        });

        let baseline = |t: &Text| middle + (t.ascent - t.descent) / 2.0;
        let name = self.text("snag", Weight::Bold, 14.0, self.px(100.0))?;
        self.draw_text(&name, x + self.px(15.0 + 8.0), baseline(&name), l.text)?;

        if quit_hot {
            let brush = self.brush(bytes([135, 138, 155]), 0.17)?;
            // SAFETY: COM call with a pointer to a local.
            unsafe { self.target.FillRoundedRectangle(&quit.rounded(0.0, self.px(l.radius)), &brush) };
        }
        let x = quit.x + self.px(10.0);
        self.icon(ICON_QUIT, x, middle - self.px(7.5), 15.0, l.dim)?;
        self.draw_text(&quit_text, x + self.px(15.0 + 7.0), baseline(&quit_text), l.dim)
    }

    /// Ember while the buffer or a recording runs, like the tray icon.
    fn dot_color(&self, state: &MenuState) -> Rgb {
        let on = state.buffer == BufferState::On || matches!(state.record, RecordState::Recording(_));
        if on { bytes(brand::EMBER) } else { self.look.off }
    }
}

fn outline(d2d: &ID2D1Factory, segs: &[Seg]) -> Result<ID2D1PathGeometry> {
    // SAFETY: COM calls; every figure that is begun is ended.
    unsafe {
        let path = d2d.CreatePathGeometry()?;
        let sink = path.Open()?;
        let mut open = false;
        for seg in segs {
            if open && matches!(seg, Move(..) | Circle(..) | Close) {
                sink.EndFigure(if matches!(seg, Close) { D2D1_FIGURE_END_CLOSED } else { D2D1_FIGURE_END_OPEN });
                open = false;
            }
            let arc = |x, y, r, long: bool| D2D1_ARC_SEGMENT {
                point: vec2(x, y),
                size: D2D_SIZE_F { width: r, height: r },
                rotationAngle: 0.0,
                sweepDirection: D2D1_SWEEP_DIRECTION_COUNTER_CLOCKWISE,
                arcSize: if long { D2D1_ARC_SIZE_LARGE } else { D2D1_ARC_SIZE_SMALL },
            };
            match *seg {
                Move(x, y) => {
                    sink.BeginFigure(vec2(x, y), D2D1_FIGURE_BEGIN_HOLLOW);
                    open = true;
                }
                Line(x, y) => sink.AddLine(vec2(x, y)),
                Arc(x, y, r) => sink.AddArc(&arc(x, y, r, true)),
                Circle(x, y, r) => {
                    sink.BeginFigure(vec2(x - r, y), D2D1_FIGURE_BEGIN_HOLLOW);
                    sink.AddArc(&arc(x + r, y, r, false));
                    sink.AddArc(&arc(x - r, y, r, false));
                    sink.EndFigure(D2D1_FIGURE_END_CLOSED);
                }
                Close => {}
            }
        }
        if open {
            sink.EndFigure(D2D1_FIGURE_END_OPEN);
        }
        sink.Close()?;
        Ok(path)
    }
}

/// The Snag logo's play button in its 120-unit grid (see `brand`): a
/// triangle rounded by a 14-unit stroke, with a bite of radius 18 taken out.
fn logo_shape(d2d: &ID2D1Factory, round: &ID2D1StrokeStyle) -> Result<ID2D1Geometry> {
    const FINE: f32 = 0.05;
    // SAFETY: COM calls; each sink is closed before its path is used.
    unsafe {
        let new_path = || -> Result<(ID2D1PathGeometry, ID2D1GeometrySink)> {
            let path = d2d.CreatePathGeometry()?;
            let sink = path.Open()?;
            Ok((path, sink))
        };
        let (triangle, sink) = new_path()?;
        sink.BeginFigure(vec2(34.0, 22.0), D2D1_FIGURE_BEGIN_FILLED);
        sink.AddLine(vec2(34.0, 98.0));
        sink.AddLine(vec2(98.0, 60.0));
        sink.EndFigure(D2D1_FIGURE_END_CLOSED);
        sink.Close()?;

        let (edge, sink) = new_path()?;
        triangle.Widen(14.0, round, None, FINE, &sink)?;
        sink.Close()?;
        let (body, sink) = new_path()?;
        triangle.CombineWithGeometry(&edge, D2D1_COMBINE_MODE_UNION, None, FINE, &sink)?;
        sink.Close()?;
        let bite = d2d.CreateEllipseGeometry(&ellipse(74.0, 37.0, 18.0))?;
        let (logo, sink) = new_path()?;
        body.CombineWithGeometry(&bite, D2D1_COMBINE_MODE_EXCLUDE, None, FINE, &sink)?;
        sink.Close()?;
        Ok(logo.cast()?)
    }
}

/// The soft shadow of a `w` x `h` box, and how far it reaches past the box
/// on every side. Blurred with three box blurs, which is as good as Gaussian.
fn shadow(w: i32, h: i32, radius: f32, sigma: f32) -> Result<(Surface, i32)> {
    let window = ((sigma * 3.0 * (2.0 * std::f32::consts::PI).sqrt() / 4.0 + 0.5) as usize) | 1; // odd: stays centered
    let pad = 3 * (window / 2) + 1;
    let (sw, sh) = (w as usize + 2 * pad, h as usize + 2 * pad);
    let mut a = vec![0f32; sw * sh];
    for y in 0..h as usize {
        for x in 0..w as usize {
            // Distance into the corner circle, 0 along the straight edges.
            let corner = |v: usize, len: i32| {
                let v = v as f32 + 0.5;
                (radius - v).max(v - (len as f32 - radius)).max(0.0)
            };
            let (cx, cy) = (corner(x, w), corner(y, h));
            a[(y + pad) * sw + x + pad] = (radius - (cx * cx + cy * cy).sqrt() + 0.5).clamp(0.0, 1.0);
        }
    }
    let mut line = Vec::new();
    // Rows, then columns: (how many lines, step between them, length, step along).
    for (lines, next, len, step) in [(sh, sw, sw, 1), (sw, 1, sh, sw)] {
        for i in 0..lines {
            for _ in 0..3 {
                line.clear();
                line.extend((0..len).map(|k| a[i * next + k * step]));
                let half = window / 2;
                let mut sum: f32 = line[..half.min(len)].iter().sum();
                for k in 0..len {
                    sum += line.get(k + half).copied().unwrap_or(0.0);
                    a[i * next + k * step] = sum / window as f32;
                    if k >= half {
                        sum -= line[k - half];
                    }
                }
            }
        }
    }
    let mut surface = Surface::new(sw as i32, sh as i32)?;
    for (px, a) in surface.pixels().as_chunks_mut::<4>().0.iter_mut().zip(&a) {
        *px = [0, 0, 0, (a * SHADOW_ALPHA * 255.0).round().clamp(0.0, 255.0) as u8];
    }
    Ok((surface, pad as i32))
}

// ---- the window ------------------------------------------------------------

const CLASS_NAME: PCWSTR = w!("SnagTrayMenu");
const SHADOW_CLASS_NAME: PCWSTR = w!("SnagTrayMenuShadow");
const CLOCK_TIMER: usize = 1;
/// A tile that was just clicked ignores more clicks until the core answers
/// (starting the buffer takes a moment; a second, impatient click would stop
/// it again), but never longer than this.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(3);

struct Open {
    hwnd: HWND,
    /// Owns `hwnd`, so it always stays behind it; destroying it closes both.
    shadow: HWND,
    painter: Painter,
    hot: Option<Item>,
    pressed: Option<Item>,
    /// The item the keyboard is on.
    focus: Option<Item>,
    /// A clicked tile the core hasn't answered yet.
    waiting: Option<(Item, Instant)>,
    /// Recording time on screen, in seconds.
    shown_seconds: u64,
}

thread_local! {
    static STATE: RefCell<MenuState> = RefCell::new(MenuState::default());
    static OPEN: RefCell<Option<Open>> = const { RefCell::new(None) };
}

fn with_open<R>(f: impl FnOnce(&mut Open) -> R) -> Option<R> {
    OPEN.with(|o| o.try_borrow_mut().ok()?.as_mut().map(f))
}

impl Open {
    fn repaint(&mut self) {
        let state = STATE.with(|s| s.borrow().clone());
        if let RecordState::Recording(since) = state.record {
            self.shown_seconds = since.elapsed().as_secs();
        }
        let shown = self.painter.paint(&state, self.hot, self.focus).and_then(|()| self.painter.surface.show_in(self.hwnd, None));
        if let Err(e) = shown {
            log::warn!("tray menu: {e:#}");
        }
    }

    fn set_hot(&mut self, item: Option<Item>) {
        if self.hot != item {
            self.hot = item;
            self.repaint();
        }
    }
}

/// New state from the controller; an open menu shows it right away.
pub fn set_state(state: MenuState) {
    let changed = STATE.with(|s| s.replace(state.clone()) != state);
    with_open(|o| {
        o.waiting = None;
        if changed {
            o.repaint();
        }
    });
}

/// Opens the menu next to the tray icon (`icon`: its place on the screen).
pub fn open(icon: RECT) {
    if let Err(e) = show(icon, true) {
        log::error!("tray menu: {e:#}");
        close();
    }
}

fn show(icon: RECT, activate: bool) -> Result<()> {
    close();
    let started = Instant::now();
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    let (mut dpi, mut dpi_y) = (96, 96);
    // SAFETY: plain queries into locals.
    unsafe {
        let monitor = MonitorFromRect(&icon, MONITOR_DEFAULTTONEAREST);
        ensure!(GetMonitorInfoW(monitor, &mut info).as_bool(), "GetMonitorInfoW failed");
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y);
    }
    let scale = dpi as f32 / 96.0;
    let state = STATE.with(|s| s.borrow().clone());
    let theme = crate::themes::load(&crate::themes::existing_or_default(&state.theme)).0;
    let mut painter = Painter::new(&theme, scale)?;
    painter.paint(&state, None, None)?;
    let size = painter.surface.size;
    // Tests put the menu far outside every monitor: exactly where they say.
    let at = if activate { place(icon, info.rcWork, info.rcMonitor, size, scale) } else { POINT { x: icon.left, y: icon.top } };
    let (soft, pad) = shadow(size.cx, size.cy, painter.px(painter.look.panel_radius), painter.px(SHADOW_SIGMA))?;

    register_classes()?;
    let style = WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST;
    let create = |class, title, style, owner| {
        // SAFETY: a popup window of a class registered above.
        unsafe { CreateWindowExW(style, class, title, WS_POPUP, 0, 0, 0, 0, owner, None, Some(GetModuleHandleW(None)?.into()), None) }
    };
    // The shadow lets the mouse through to whatever is under it.
    let shadow_hwnd = create(SHADOW_CLASS_NAME, w!(""), style | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE, None)?;
    let hwnd = match create(CLASS_NAME, w!("Snag menu"), style, Some(shadow_hwnd)) {
        Ok(h) => h,
        Err(e) => {
            // SAFETY: our own window, created above.
            unsafe {
                let _ = DestroyWindow(shadow_hwnd);
            }
            return Err(e.into());
        }
    };
    let open = Open { hwnd, shadow: shadow_hwnd, painter, hot: None, pressed: None, focus: None, waiting: None, shown_seconds: 0 };
    // From here on `close` cleans up.
    OPEN.with(|o| *o.borrow_mut() = Some(open));

    let down = (SHADOW_DOWN * scale).round() as i32;
    soft.show_in(shadow_hwnd, Some(POINT { x: at.x - pad, y: at.y - pad + down }))?;
    OPEN.with(|o| o.borrow().as_ref().map(|o| o.painter.surface.show_in(hwnd, Some(at))).unwrap_or(Ok(())))?;
    // SAFETY: our own windows; nothing is borrowed (these call wndproc).
    unsafe {
        let _ = ShowWindow(shadow_hwnd, SW_SHOWNOACTIVATE);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        // The focus is what makes a click elsewhere (or Esc) close it.
        if activate && !SetForegroundWindow(hwnd).as_bool() {
            log::warn!("tray menu: Windows didn't give it the focus");
        }
        // For the recording time.
        SetTimer(Some(hwnd), CLOCK_TIMER, 200, None);
    }
    log::debug!("tray menu opened in {} ms", started.elapsed().as_millis());
    Ok(())
}

pub fn close() {
    // Taken out first: DestroyWindow calls wndproc, which looks at OPEN.
    if let Some(o) = OPEN.with(|o| o.try_borrow_mut().ok().and_then(|mut o| o.take())) {
        // SAFETY: our own window; the menu window it owns goes with it.
        unsafe {
            let _ = DestroyWindow(o.shadow);
        }
    }
}

fn register_classes() -> Result<()> {
    static DONE: std::sync::Once = std::sync::Once::new();
    // SAFETY: standard class registration.
    unsafe {
        let instance = GetModuleHandleW(None)?.into();
        let cursor = LoadCursorW(None, IDC_ARROW)?;
        DONE.call_once(|| {
            for (name, wndproc) in [(CLASS_NAME, wndproc as _), (SHADOW_CLASS_NAME, shadow_wndproc as _)] {
                RegisterClassW(&WNDCLASSW {
                    lpfnWndProc: Some(wndproc),
                    hInstance: instance,
                    hCursor: cursor,
                    lpszClassName: name,
                    ..Default::default()
                });
            }
        });
    }
    Ok(())
}

unsafe extern "system" fn shadow_wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: default processing.
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let (x, y) = (i32::from(lp.0 as i16), i32::from((lp.0 >> 16) as i16));
    match msg {
        WM_MOUSEMOVE => {
            let over = with_open(|o| {
                let item = o.painter.item_at(x, y);
                o.set_hot(item);
                item.is_some()
            });
            // SAFETY: cursor + "tell me when the mouse leaves" for our window.
            unsafe {
                if let Ok(c) = LoadCursorW(None, if over == Some(true) { IDC_HAND } else { IDC_ARROW }) {
                    SetCursor(Some(c));
                }
                let mut track = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut track);
            }
        }
        // WM_MOUSEMOVE sets the cursor; the default would reset it each time.
        WM_SETCURSOR if (lp.0 & 0xffff) as u32 == HTCLIENT => return LRESULT(1),
        WM_MOUSELEAVE => {
            with_open(|o| o.set_hot(None));
        }
        WM_LBUTTONDOWN => {
            with_open(|o| {
                o.pressed = o.painter.item_at(x, y);
                if o.focus.take().is_some() {
                    o.repaint();
                }
            });
        }
        WM_LBUTTONUP => {
            let clicked = with_open(|o| o.pressed.take().filter(|&p| o.painter.item_at(x, y) == Some(p))).flatten();
            if let Some(item) = clicked {
                choose(item);
            }
        }
        WM_KEYDOWN => on_key(VIRTUAL_KEY(wp.0 as u16)),
        WM_TIMER if wp.0 == CLOCK_TIMER => {
            let elapsed = STATE.with(|s| match s.borrow().record {
                RecordState::Recording(since) => Some(since.elapsed().as_secs()),
                _ => None,
            });
            with_open(|o| {
                if elapsed.is_some_and(|s| s != o.shown_seconds) {
                    o.repaint();
                }
            });
        }
        // Clicked elsewhere, Alt+Tab... Posted, so that Windows is done
        // switching windows before this one goes away.
        WM_ACTIVATE if (wp.0 & 0xffff) as u32 == WA_INACTIVE => {
            // SAFETY: posting to our own window.
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
        WM_CLOSE | WM_DISPLAYCHANGE => {
            // (Not a menu opened since then.)
            if with_open(|o| o.hwnd == hwnd) == Some(true) {
                close();
            }
        }
        // SAFETY: default processing for everything else.
        _ => return unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
    LRESULT(0)
}

fn on_key(key: VIRTUAL_KEY) {
    // SAFETY: plain key state query.
    let shift = unsafe { GetKeyState(i32::from(VK_SHIFT.0)) } < 0;
    match key {
        VK_ESCAPE => close(),
        VK_RETURN | VK_SPACE => {
            if let Some(item) = with_open(|o| o.focus).flatten() {
                choose(item);
            }
        }
        _ => {
            with_open(|o| {
                if let Some(next) = next_focus(o.focus, key, shift) {
                    o.focus = Some(next);
                    o.repaint();
                }
            });
        }
    }
}

/// Where Tab and the arrow keys go from `from` (`None`: not a key for this).
fn next_focus(from: Option<Item>, key: VIRTUAL_KEY, shift: bool) -> Option<Item> {
    let n = ITEMS.len();
    let i = from.and_then(|f| ITEMS.iter().position(|&x| x == f));
    let to = match (key, i) {
        (VK_TAB, None) => if shift { n - 1 } else { 0 },
        (VK_TAB, Some(i)) => (i + if shift { n - 1 } else { 1 }) % n,
        (VK_LEFT | VK_RIGHT | VK_UP | VK_DOWN, None) => 0,
        // Two columns of tiles, Quit under the right one.
        (VK_LEFT, Some(i @ (1 | 3))) => i - 1,
        (VK_RIGHT, Some(i @ (0 | 2))) => i + 1,
        (VK_UP, Some(4)) => 3,
        (VK_UP, Some(i @ (2 | 3))) => i - 2,
        (VK_DOWN, Some(i @ (0 | 1))) => i + 2,
        (VK_DOWN, Some(2 | 3)) => 4,
        (VK_LEFT | VK_RIGHT | VK_UP | VK_DOWN, Some(i)) => i,
        _ => return None,
    };
    Some(ITEMS[to])
}

/// An item was clicked (or chosen with the keyboard). The two switches keep
/// the menu open and show their new state; the rest closes it.
fn choose(item: Item) {
    let (action, stays) = match item {
        Item::Buffer => (TrayAction::ToggleBuffer, true),
        Item::Record => (TrayAction::Record, true),
        Item::Folder => (TrayAction::OpenClipsFolder, false),
        Item::Settings => (TrayAction::OpenSettings, false),
        Item::Quit => (TrayAction::Quit, false),
    };
    if stays {
        let busy = with_open(|o| {
            let busy = o.waiting.is_some_and(|(i, t)| i == item && t.elapsed() < ANSWER_TIMEOUT);
            if !busy {
                o.waiting = Some((item, Instant::now()));
            }
            busy
        });
        if busy == Some(true) {
            return;
        }
    }
    super::send(Event::Tray(action));
    if !stays {
        close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHIPPED: [&str; 5] = ["onyx", "graphite", "forge", "plum-neon", "daylight"];

    fn theme(id: &str) -> Theme {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("themes");
        crate::themes::load_file(&dir.join(format!("{id}.json"))).unwrap()
    }

    fn state(buffer: BufferState, record: RecordState) -> MenuState {
        MenuState { buffer, buffer_seconds: 120, record, record_key: "Ctrl+F9".into(), theme: "onyx".into() }
    }

    fn pixel(p: &mut Painter, x: i32, y: i32) -> [u8; 4] {
        let i = ((y * p.surface.size.cx + x) * 4) as usize;
        let px = &p.surface.pixels()[i..i + 4];
        [px[2], px[1], px[0], px[3]]
    }

    fn close_to(a: [u8; 4], b: Rgb) -> bool {
        a[3] == 255 && (0..3).all(|i| (f32::from(a[i]) - b[i] * 255.0).abs() <= 1.5)
    }

    #[test]
    fn tiles_show_the_state_in_every_theme() {
        for id in SHIPPED {
            for scale in [1.0, 1.25, 1.5, 2.0] {
                let mut p = Painter::new(&theme(id), scale).unwrap();
                let at = |v: f32| (v * scale) as i32;
                // Empty spots of each tile: right of the icons.
                let spots = [(100.0, 24.0), (238.0, 24.0), (100.0, 118.0), (238.0, 118.0)].map(|(x, y)| (at(x), at(y)));
                let mut check = |s: MenuState, want: [fn(&Look) -> Rgb; 4]| {
                    p.paint(&s, None, None).unwrap();
                    for ((x, y), want) in spots.into_iter().zip(want) {
                        let (got, want) = (pixel(&mut p, x, y), want(&p.look));
                        assert!(close_to(got, want), "{id} at {scale}: {got:?} at {x},{y} instead of {want:?}");
                    }
                    assert_eq!(pixel(&mut p, 0, 0)[3], 0, "round corner");
                };
                let tile = |l: &Look| l.tile;
                let recording = RecordState::Recording(Instant::now());
                check(state(BufferState::On, RecordState::Idle), [|l| l.accent, tile, tile, tile]);
                check(state(BufferState::On, recording), [|l| l.accent, |l| l.error, tile, tile]);
                check(state(BufferState::Off, RecordState::Idle), [tile; 4]);
                check(state(BufferState::NeedsFfmpeg, RecordState::Starting), [tile; 4]);
                check(state(BufferState::On, RecordState::Session { saving: true }), [|l| l.accent, tile, tile, tile]);
            }
        }
    }

    #[test]
    fn corners_match_the_design() {
        for (id, radius, panel) in [("onyx", 8.0, 12.0), ("forge", 4.0, 6.0), ("plum-neon", 12.0, 16.0)] {
            let l = Look::of(&theme(id));
            assert_eq!((l.radius, l.panel_radius), (radius, panel), "{id}");
        }
        // Daylight's widgets are as white as its panel.
        let l = Look::of(&theme("daylight"));
        assert_ne!(l.tile, l.panel);
    }

    #[test]
    fn dm_sans_is_really_used() {
        let p = Painter::new(&theme("onyx"), 1.0).unwrap();
        assert!(p.medium.family.to_string_lossy().starts_with("DM Sans"), "{}", p.medium.family);
        assert!(p.bold.family.to_string_lossy().starts_with("DM Sans"), "{}", p.bold.family);
        // 14 px DM Sans has an 18 px line; the design's height builds on it.
        let t = p.text("Replay buffer", Weight::Bold, 14.0, 104.0).unwrap();
        assert_eq!((t.ascent, t.descent), (14.0, 4.0));
        // The longest texts fit; a very long hotkey is cut, not spilled.
        for (s, w, size) in [("Replay buffer", Weight::Bold, 14.0), ("Save session", Weight::Bold, 14.0), ("Open in Explorer", Weight::Medium, 12.0), ("1:04:12 · Stop", Weight::Medium, 12.0)] {
            assert!(p.text(s, w, size, 1000.0).unwrap().width <= 104.0, "{s}");
        }
        assert!(p.text("Ctrl+Shift+Alt+NumSubtract", Weight::Medium, 12.0, 104.0).unwrap().width <= 104.5);
    }

    #[test]
    fn clicks_find_their_item() {
        let p = Painter::new(&theme("onyx"), 1.5).unwrap();
        for item in ITEMS {
            let a = p.area_of(item);
            assert_eq!(p.item_at((a.x + a.w / 2.0) as i32, (a.y + a.h / 2.0) as i32), Some(item));
        }
        assert_eq!(p.item_at(3, 3), None, "the panel's edge");
    }

    #[test]
    fn placed_next_to_the_icon_and_on_screen() {
        let rect = |l, t, r, b| RECT { left: l, top: t, right: r, bottom: b };
        let monitor = rect(0, 0, 1920, 1080);
        let size = SIZE { cx: 290, cy: 242 };
        // Taskbar at the bottom, icon near the corner: 18 px from the side.
        let p = place(rect(1800, 1040, 1824, 1072), rect(0, 0, 1920, 1032), monitor, size, 1.0);
        assert_eq!((p.x, p.y), (1920 - 18 - 290, 1032 - 10 - 242));
        // Further left: centered on the icon.
        let p = place(rect(1500, 1040, 1524, 1072), rect(0, 0, 1920, 1032), monitor, size, 1.0);
        assert_eq!(p.x, 1512 - 145);
        // In the ^ overflow: above the icon, not over it.
        let p = place(rect(1700, 940, 1740, 980), rect(0, 0, 1920, 1032), monitor, size, 1.0);
        assert_eq!(p.y, 940 - 10 - 242);
        // Taskbar at the top, left and right.
        let p = place(rect(1800, 8, 1824, 40), rect(0, 48, 1920, 1080), monitor, size, 1.0);
        assert_eq!(p.y, 58);
        let p = place(rect(10, 1000, 40, 1030), rect(60, 0, 1920, 1080), monitor, size, 1.0);
        assert_eq!((p.x, p.y), (70, 1080 - 10 - 242));
        let p = place(rect(1880, 1000, 1910, 1030), rect(0, 0, 1860, 1080), monitor, size, 1.0);
        assert_eq!(p.x, 1860 - 10 - 290);
        // A monitor to the left of the main one.
        let p = place(rect(-120, 1040, -96, 1072), rect(-1920, 0, 0, 1032), rect(-1920, 0, 0, 1080), size, 1.0);
        assert_eq!(p.x, -18 - 290);
    }

    #[test]
    fn keyboard_reaches_everything() {
        let mut at = None;
        for item in ITEMS {
            at = next_focus(at, VK_TAB, false);
            assert_eq!(at, Some(item));
        }
        assert_eq!(next_focus(at, VK_TAB, false), Some(Item::Buffer), "around");
        assert_eq!(next_focus(None, VK_TAB, true), Some(Item::Quit));
        assert_eq!(next_focus(Some(Item::Buffer), VK_RIGHT, false), Some(Item::Record));
        assert_eq!(next_focus(Some(Item::Record), VK_DOWN, false), Some(Item::Settings));
        assert_eq!(next_focus(Some(Item::Folder), VK_DOWN, false), Some(Item::Quit));
        assert_eq!(next_focus(Some(Item::Quit), VK_UP, false), Some(Item::Settings));
        assert_eq!(next_focus(Some(Item::Buffer), VK_A, false), None);
    }

    #[test]
    fn elapsed_time() {
        assert_eq!(fmt_elapsed(0), "00:00");
        assert_eq!(fmt_elapsed(252), "04:12");
        assert_eq!(fmt_elapsed(3852), "1:04:12");
    }

    #[test]
    fn shadow_is_soft_and_centered() {
        let (mut s, pad) = shadow(290, 242, 12.0, SHADOW_SIGMA).unwrap();
        let (w, h) = (s.size.cx, s.size.cy);
        assert_eq!((w, h), (290 + 2 * pad, 242 + 2 * pad));
        let px = s.pixels();
        let at = |x: i32, y: i32| px[((y * w + x) * 4 + 3) as usize];
        assert_eq!(at(0, 0), 0);
        assert!(at(w / 2, h / 2) > 108, "45% black in the middle: {}", at(w / 2, h / 2));
        let edge = at(pad, h / 2);
        assert!((50..=64).contains(&edge), "half of that at the edge: {edge}");
        assert_eq!(at(pad, h / 2), at(w - 1 - pad, h / 2));
    }

    /// The real window, far outside every monitor and never focused: hover,
    /// clicks and keys arrive as posted messages.
    #[test]
    fn window_reacts_to_mouse_and_keys() {
        fn pump() {
            let mut msg = MSG::default();
            // SAFETY: this thread's own message queue.
            unsafe {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                }
            }
        }
        let (tx, rx) = std::sync::mpsc::channel();
        assert!(super::super::EVENTS.set(tx).is_ok(), "only this test sets the event channel");
        set_state(state(BufferState::On, RecordState::Idle));
        let far = RECT { left: 20000, top: 100, right: 20000, bottom: 100 };
        let post = |msg, wp: usize, item: Item| {
            let (hwnd, a) = with_open(|o| (o.hwnd, o.painter.area_of(item))).unwrap();
            let (x, y) = ((a.x + a.w / 2.0) as isize, (a.y + a.h / 2.0) as isize);
            // SAFETY: posting to our own window.
            unsafe { PostMessageW(Some(hwnd), msg, WPARAM(wp), LPARAM(y << 16 | x)).unwrap() };
            pump();
        };
        let click = |item| {
            post(WM_LBUTTONDOWN, 1, item);
            post(WM_LBUTTONUP, 0, item);
        };
        // (Other tests, running at the same time, may send events of their own.)
        let sent = || rx.try_iter().filter_map(|e| if let Event::Tray(a) = e { Some(format!("{a:?}")) } else { None }).collect::<Vec<_>>();

        show(far, false).unwrap();
        post(WM_MOUSEMOVE, 0, Item::Folder);
        // (Windows may say "the mouse left" at once: the real one isn't here.)
        click(Item::Buffer);
        click(Item::Buffer);
        assert_eq!(sent(), ["ToggleBuffer"], "a second click waits for the core's answer");
        set_state(state(BufferState::Off, RecordState::Idle));
        click(Item::Buffer);
        click(Item::Record);
        assert_eq!(sent(), ["ToggleBuffer", "Record"]);
        assert!(with_open(|_| ()).is_some(), "stays open");

        // Pressed on one tile, released on another: nothing.
        post(WM_LBUTTONDOWN, 1, Item::Folder);
        post(WM_LBUTTONUP, 0, Item::Settings);
        assert!(sent().is_empty());

        for (item, action) in [(Item::Folder, "OpenClipsFolder"), (Item::Settings, "OpenSettings"), (Item::Quit, "Quit")] {
            show(far, false).unwrap();
            click(item);
            assert_eq!(sent(), [action]);
            assert!(with_open(|_| ()).is_none(), "{action} closes it");
        }

        show(far, false).unwrap();
        for key in [VK_TAB, VK_DOWN, VK_RETURN] {
            post(WM_KEYDOWN, usize::from(key.0), Item::Quit);
        }
        assert_eq!(sent(), ["OpenClipsFolder"]);
        show(far, false).unwrap();
        post(WM_KEYDOWN, usize::from(VK_ESCAPE.0), Item::Quit);
        assert!(with_open(|_| ()).is_none(), "Esc closes it");
        show(far, false).unwrap();
        let hwnd = with_open(|o| o.hwnd).unwrap();
        // SAFETY: posting to our own window.
        unsafe { PostMessageW(Some(hwnd), WM_ACTIVATE, WPARAM(0), LPARAM(0)).unwrap() };
        pump();
        assert!(with_open(|_| ()).is_none(), "losing the focus closes it");
        // SAFETY: plain query.
        assert!(!unsafe { IsWindow(Some(hwnd)) }.as_bool(), "and the window is gone");
    }

    /// How long opening the menu, repainting it and a mouse move take
    /// (median, ms): `cargo test --release --lib tray_menu_timing -- --ignored --nocapture`
    #[test]
    #[ignore = "a measurement, not a check"]
    fn tray_menu_timing() {
        fn median(mut f: impl FnMut()) -> f64 {
            let mut t: Vec<f64> = (0..40)
                .map(|_| {
                    let at = Instant::now();
                    f();
                    at.elapsed().as_secs_f64() * 1000.0
                })
                .collect();
            t.sort_by(f64::total_cmp);
            t[t.len() / 2]
        }
        let (theme, s) = (theme("onyx"), state(BufferState::On, RecordState::Idle));
        for scale in [1.0, 1.5] {
            let new = median(|| drop(Painter::new(&theme, scale).unwrap()));
            let mut p = Painter::new(&theme, scale).unwrap();
            let size = p.surface.size;
            let soft = median(|| drop(shadow(size.cx, size.cy, 14.0 * scale, SHADOW_SIGMA * scale).unwrap()));
            let mut hot = false;
            let paint = median(|| {
                hot = !hot;
                p.paint(&s, hot.then_some(Item::Folder), None).unwrap();
            });
            let find = median(|| assert_eq!(p.item_at(5, 5), None));
            println!("{:.0} %: painter {new:.2}, shadow {soft:.2}, paint {paint:.2}, find the item under the mouse {find:.4}", scale * 100.0);
        }
    }

    /// Pictures of the menu in every theme and state, to look at:
    /// `SNAG_MENU_SHOTS=<folder> cargo test --lib tray_menu_pictures -- --ignored`
    /// (`SNAG_MENU_THEMES=<folder>`: of the themes in there instead.)
    #[test]
    #[ignore = "writes pictures for a person to look at"]
    fn tray_menu_pictures() {
        let dir = std::path::PathBuf::from(std::env::var_os("SNAG_MENU_SHOTS").expect("SNAG_MENU_SHOTS"));
        let since = Instant::now().checked_sub(Duration::from_secs(252)).unwrap();
        let states = [
            ("normal", state(BufferState::On, RecordState::Idle), None, None),
            ("recording", state(BufferState::On, RecordState::Recording(since)), None, None),
            ("off-hover", state(BufferState::Off, RecordState::Idle), Some(Item::Quit), Some(Item::Record)),
            ("starting-hover", state(BufferState::NeedsFfmpeg, RecordState::Starting), Some(Item::Folder), None),
            ("session", state(BufferState::On, RecordState::Session { saving: false }), Some(Item::Buffer), Some(Item::Quit)),
        ];
        let themes = std::env::var_os("SNAG_MENU_THEMES").map(std::path::PathBuf::from);
        let themes = themes.unwrap_or_else(|| std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("themes"));
        let files = std::fs::read_dir(themes).unwrap().flatten().map(|e| e.path());
        for path in files.filter(|p| p.extension().is_some_and(|x| x == "json")) {
            let id = path.file_stem().unwrap().to_string_lossy();
            let theme = crate::themes::load_file(&path).unwrap();
            for scale in [1.0, 1.25, 1.5, 2.0] {
                let mut p = Painter::new(&theme, scale).unwrap();
                for (name, state, hot, focus) in &states {
                    p.paint(state, *hot, *focus).unwrap();
                    let (w, h) = (p.surface.size.cx as u32, p.surface.size.cy as u32);
                    // Over the mock-up's backdrop color, so it can be compared.
                    let rgb: Vec<u8> = p
                        .surface
                        .pixels()
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .flat_map(|c| [(c[2], 0x34u8), (c[1], 0x3b), (c[0], 0x66)].map(|(v, back)| v + (u32::from(back) * u32::from(255 - c[3]) / 255) as u8))
                        .collect();
                    let file = std::fs::File::create(dir.join(format!("{id}-{name}-{}.png", (scale * 100.0) as u32))).unwrap();
                    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w, h);
                    enc.set_color(png::ColorType::Rgb);
                    enc.write_header().unwrap().write_image_data(&rgb).unwrap();
                }
            }
        }
    }
}
