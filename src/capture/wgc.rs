//! One Windows Graphics Capture session for one monitor or one window.
//!
//! WGC queues a frame in its pool whenever the screen changes (up to the
//! refresh rate). Frames are collected two ways, and both just swap the
//! frame into a one-slot mailbox holding only the newest frame:
//! * the `FrameArrived` callback (a system thread-pool thread), and
//! * the pacer itself, which drains the pool at every tick
//!   (`take_latest`). The callback can be scheduled late; without this the
//!   pacer would sometimes find no new frame although one was waiting.
//!
//! Older frames are closed immediately so their buffers go back to the pool.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Context, Result};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem,
    GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::core::IInspectable;

use super::d3d::D3D;

const PIXEL_FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;

/// How many pictures Windows may have in flight for us. A buffer comes back
/// only when the graphics card is done with it, not when we close the frame.
/// With 3, a game that keeps the card full used them all up: capture stalled
/// ~20 ms at a time and clips had 35 different pictures a second instead of 60
/// (Rust, 2026-12). With 8 they had 60. A buffer is 8 MB at 1080p and 33 MB at
/// 4K, so big screens get fewer.
fn pool_buffers(size: SizeInt32) -> i32 {
    if size.Width as i64 * size.Height as i64 <= 2560 * 1600 { 8 } else { 6 }
}

/// State shared by the callback thread and the pacer thread.
struct Shared {
    latest: Mutex<Option<Direct3D11CaptureFrame>>,
    closed: AtomicBool,
    /// Size the pool's buffers were created with.
    pool_size: Mutex<SizeInt32>,
    /// The WinRT device (needed to recreate the pool on resolution change).
    device: IDirect3DDevice,
    // Diagnostics, logged when the session ends.
    arrived: AtomicU64,
    long_gaps: AtomicU64,
    max_gap_us: AtomicU64,
    last_arrival: Mutex<Option<Instant>>,
}

// SAFETY: IDirect3DDevice wraps a D3D11 device, which is free-threaded;
// windows-rs just doesn't mark the WinRT wrapper Send/Sync. Everything else
// here is Send + Sync already.
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

impl Shared {
    /// Stores `frame` as the newest frame and closes the one it replaces.
    fn accept(&self, pool: &Direct3D11CaptureFramePool, frame: Direct3D11CaptureFrame) {
        // If the monitor resolution changed, the pool's buffers are the wrong
        // size from now on. Recreate them; this frame stays valid, and the
        // converter crops it to ContentSize.
        if let (Ok(content), Ok(mut ps)) = (frame.ContentSize(), self.pool_size.lock()) {
            if content.Width != ps.Width || content.Height != ps.Height {
                let new = SizeInt32 { Width: content.Width.max(1), Height: content.Height.max(1) };
                if pool.Recreate(&self.device, PIXEL_FORMAT, pool_buffers(new), new).is_ok() {
                    log::info!("capture size changed to {}x{}", new.Width, new.Height);
                    *ps = new;
                }
            }
        }
        self.arrived.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut last) = self.last_arrival.lock() {
            let now = Instant::now();
            if let Some(prev) = last.replace(now) {
                let gap = (now - prev).as_micros() as u64;
                if gap > 16_667 {
                    self.long_gaps.fetch_add(1, Ordering::Relaxed);
                }
                self.max_gap_us.fetch_max(gap, Ordering::Relaxed);
            }
        }
        let previous = self.latest.lock().ok().and_then(|mut slot| slot.replace(frame));
        if let Some(old) = previous {
            let _ = old.Close(); // buffer back to the pool right away
        }
    }

    /// Moves every frame waiting in the pool into the mailbox.
    fn drain(&self, pool: &Direct3D11CaptureFramePool) {
        // TryGetNextFrame returns an error (null) once the pool is empty.
        while let Ok(frame) = pool.TryGetNextFrame() {
            self.accept(pool, frame);
        }
    }
}

pub struct WgcCapture {
    /// HMONITOR (as integer) this session captures; 0 for a window.
    pub monitor: isize,
    /// HWND (as integer) this session captures; 0 for a monitor.
    pub window: isize,
    item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    shared: Arc<Shared>,
    frame_token: i64,
    closed_token: i64,
}

impl WgcCapture {
    /// Starts capturing `monitor`. Frames begin arriving asynchronously.
    pub fn start(d3d: &D3D, monitor: isize, capture_cursor: bool) -> Result<Self> {
        let interop = interop()?;
        // SAFETY: monitor handle came from EnumDisplayMonitors/MonitorFromWindow.
        let item: GraphicsCaptureItem = unsafe { interop.CreateForMonitor(HMONITOR(monitor as *mut _)) }
            .context("CreateForMonitor failed (monitor disconnected?)")?;
        Self::begin(d3d, item, monitor, 0, capture_cursor)
    }

    /// Starts capturing one window: only its own pixels, even when other
    /// windows cover it or it's on another monitor. When it's resized, the
    /// pool is recreated (see `Shared::accept`) and the converter stretches
    /// it to the fixed output size.
    pub fn start_for_window(d3d: &D3D, hwnd: isize, capture_cursor: bool) -> Result<Self> {
        let interop = interop()?;
        // SAFETY: a window handle from EnumWindows; a stale one just fails.
        let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(HWND(hwnd as *mut _)) }
            .context("CreateForWindow failed (window closed?)")?;
        Self::begin(d3d, item, 0, hwnd, capture_cursor)
    }

    fn begin(d3d: &D3D, item: GraphicsCaptureItem, monitor: isize, window: isize, capture_cursor: bool) -> Result<Self> {
        let size = item.Size()?;

        // "Free-threaded" pool: no dispatcher queue / message loop needed, and
        // any thread may call TryGetNextFrame.
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&d3d.winrt_device, PIXEL_FORMAT, pool_buffers(size), size)?;
        let session = pool.CreateCaptureSession(&item)?;

        let shared = Arc::new(Shared {
            latest: Mutex::new(None),
            closed: AtomicBool::new(false),
            pool_size: Mutex::new(size),
            device: d3d.winrt_device.clone(),
            arrived: AtomicU64::new(0),
            long_gaps: AtomicU64::new(0),
            max_gap_us: AtomicU64::new(0),
            last_arrival: Mutex::new(None),
        });

        let sh = shared.clone();
        let frame_token = pool.FrameArrived(&TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(
            move |pool, _| {
                if let Some(pool) = pool.as_ref() {
                    sh.drain(pool);
                }
                Ok(())
            },
        ))?;

        let sh = shared.clone();
        let closed_token = item.Closed(&TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(
            move |_, _| {
                // Fires when the monitor is disconnected or the window closes.
                sh.closed.store(true, Ordering::Relaxed);
                Ok(())
            },
        ))?;

        let _ = session.SetIsCursorCaptureEnabled(capture_cursor);
        // Win11: no yellow capture border. Not available on Win10 (ignored).
        let _ = session.SetIsBorderRequired(false);
        // By default WGC delivers at most ~60 frames/s whatever the refresh
        // rate. Sampling that at 60 fps with an unsynchronized clock means
        // some ticks see no new frame (a repeat). Letting WGC deliver every
        // composition (Windows 11 24H2+) gives every tick a fresh frame.
        if session
            .SetMinUpdateInterval(windows::Foundation::TimeSpan { Duration: 10_000 }) // 1 ms, in 100 ns units
            .is_err()
        {
            log::info!("MinUpdateInterval unsupported (pre-24H2 Windows): capture limited to ~60 fps");
        }
        session.StartCapture()?;
        log::info!("capture started on {} ({}x{})", what(monitor, window), size.Width, size.Height);

        Ok(Self {
            monitor,
            window,
            item,
            pool,
            session,
            shared,
            frame_token,
            closed_token,
        })
    }

    /// Takes the newest frame, if a new one arrived since the last call.
    /// Call `Close()` on it when done so its buffer returns to the pool.
    pub fn take_latest(&self) -> Option<Direct3D11CaptureFrame> {
        self.shared.drain(&self.pool);
        self.shared.latest.lock().ok().and_then(|mut slot| slot.take())
    }

    /// True once the captured monitor or window went away.
    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::Relaxed)
    }
}

impl Drop for WgcCapture {
    fn drop(&mut self) {
        let _ = self.pool.RemoveFrameArrived(self.frame_token);
        let _ = self.item.RemoveClosed(self.closed_token);
        if let Some(f) = self.shared.latest.lock().ok().and_then(|mut s| s.take()) {
            let _ = f.Close();
        }
        let _ = self.session.Close();
        let _ = self.pool.Close();
        log::info!(
            "capture stopped on {}: {} frames delivered, {} gaps > 16.7 ms, longest gap {:.1} ms",
            what(self.monitor, self.window),
            self.shared.arrived.load(Ordering::Relaxed),
            self.shared.long_gaps.load(Ordering::Relaxed),
            self.shared.max_gap_us.load(Ordering::Relaxed) as f64 / 1000.0
        );
    }
}

fn interop() -> Result<IGraphicsCaptureItemInterop> {
    if !GraphicsCaptureSession::IsSupported().unwrap_or(false) {
        anyhow::bail!("Windows Graphics Capture is not supported on this system (needs Windows 10 1903+)");
    }
    // "Interop" interfaces are how Win32 code creates WinRT capture items
    // from raw HMONITOR/HWND handles.
    Ok(windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?)
}

fn what(monitor: isize, window: isize) -> String {
    if window != 0 { format!("window {window:#x}") } else { format!("monitor {monitor:#x}") }
}
