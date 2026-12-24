//! GPU color conversion and scaling: captured BGRA -> encoder-sized NV12.
//!
//! The D3D11 *video processor* is fixed-function hardware (the same block
//! video players use for scaling), so conversion costs almost no shader time
//! and doesn't compete with the game's rendering much.
//!
//! Readback is pipelined: `submit()` queues GPU work and returns immediately,
//! and `read_pending()` collects the result a fixed number of ticks later
//! ([`delay_ticks`]; the recorder delays the sound by the same time). The GPU
//! normally needs under 1 ms, but a game that wants more video memory than
//! there is makes everyone wait 100 ms and more while Windows moves textures
//! around. With the delay such waits don't reach the video, and nothing here
//! ever blocks the recorder on the GPU.

use std::collections::VecDeque;
use std::mem::ManuallyDrop;

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::{DXGI_ERROR_WAS_STILL_DRAWING, DXGI_RESOURCE_PRIORITY_MAXIMUM};
use windows::core::{BOOL, Interface};

use super::d3d::D3D;
use super::screenshot::BgraImage;

/// How many ticks after `submit` a picture comes out: 100 ms at 1080p60.
/// Every tick of it costs one frame of memory (3 MB at 1080p, 12 at 4K), so
/// bigger videos get fewer.
pub fn delay_ticks(out_w: u32, out_h: u32) -> u32 {
    if out_w * out_h <= 1920 * 1200 { 6 } else { 3 }
}

/// What `read_pending` found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Readback {
    /// `out` holds the next picture.
    Done,
    /// No picture is due (nothing new was submitted back then).
    Nothing,
    /// A picture is due, but the GPU hasn't finished it yet.
    Late,
}

pub struct Nv12Converter {
    d3d: D3D,
    video_context: ID3D11VideoContext1,
    processor: ID3D11VideoProcessor,
    // Kept alive because views/processor were created from it.
    _enumerator: ID3D11VideoProcessorEnumerator,
    pub in_w: u32,
    pub in_h: u32,
    pub out_w: u32,
    pub out_h: u32,
    input_tex: ID3D11Texture2D,
    input_view: ID3D11VideoProcessorInputView,
    output_tex: ID3D11Texture2D,
    output_view: ID3D11VideoProcessorOutputView,
    staging: Vec<ID3D11Texture2D>,
    free: Vec<usize>,
    /// Submitted and not read yet, oldest first: the tick each is due, its slot.
    pending: VecDeque<(i64, usize)>,
    /// The newest tick seen (see `at`).
    clock: i64,
    has_input: bool,
}

// SAFETY: all D3D11 objects here belong to a device with multithread
// protection enabled; we only ever use the converter from one thread at a time.
unsafe impl Send for Nv12Converter {}

fn texture(
    d3d: &D3D,
    w: u32,
    h: u32,
    format: DXGI_FORMAT,
    usage: D3D11_USAGE,
    bind: u32,
    cpu: u32,
) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: usage,
        BindFlags: bind,
        CPUAccessFlags: cpu,
        MiscFlags: 0,
    };
    let mut tex = None;
    // SAFETY: desc is fully initialized; out-param is a valid Option.
    unsafe { d3d.device.CreateTexture2D(&desc, None, Some(&mut tex))? };
    tex.context("CreateTexture2D returned null")
}

/// Where the captured picture goes in the output: all of it. Every source
/// (a monitor or one app's window) is stretched to fill the clip frame, so a
/// game at a custom resolution (e.g. 4:3 "stretched res") looks the way the
/// player sees it, with no black bars. The output size is even (NV12), so
/// the edges stay chroma-aligned.
pub fn fill_rect(out_w: u32, out_h: u32) -> RECT {
    RECT { left: 0, top: 0, right: out_w as i32, bottom: out_h as i32 }
}

impl Nv12Converter {
    pub fn new(d3d: &D3D, in_w: u32, in_h: u32, out_w: u32, out_h: u32) -> Result<Self> {
        if !out_w.is_multiple_of(2) || !out_h.is_multiple_of(2) {
            bail!("NV12 output size must be even, got {out_w}x{out_h}");
        }
        let video_device: ID3D11VideoDevice = d3d.device.cast().context("GPU has no D3D11 video device")?;
        let video_context: ID3D11VideoContext1 = d3d
            .context
            .cast()
            .context("ID3D11VideoContext1 unavailable (needs Windows 8.1+)")?;

        let rate = DXGI_RATIONAL { Numerator: 60, Denominator: 1 };
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: in_w,
            InputHeight: in_h,
            OutputFrameRate: rate,
            OutputWidth: out_w,
            OutputHeight: out_h,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        // SAFETY: content desc is fully initialized.
        let enumerator = unsafe { video_device.CreateVideoProcessorEnumerator(&content)? };
        // SAFETY: valid enumerator.
        let support = unsafe { enumerator.CheckVideoProcessorFormat(DXGI_FORMAT_NV12)? };
        if support & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0 as u32 == 0 {
            bail!("GPU video processor cannot output NV12");
        }
        // SAFETY: valid enumerator; rate conversion index 0 always exists.
        let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0)? };

        let rt = D3D11_BIND_RENDER_TARGET.0 as u32;
        let srv = D3D11_BIND_SHADER_RESOURCE.0 as u32;
        let input_tex = texture(d3d, in_w, in_h, DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_USAGE_DEFAULT, rt | srv, 0)?;
        let output_tex = texture(d3d, out_w, out_h, DXGI_FORMAT_NV12, D3D11_USAGE_DEFAULT, rt, 0)?;
        let read = D3D11_CPU_ACCESS_READ.0 as u32;
        // Two to spare, for pictures that aren't finished when they're due.
        let slots = delay_ticks(out_w, out_h) as usize + 2;
        let staging = (0..slots)
            .map(|_| texture(d3d, out_w, out_h, DXGI_FORMAT_NV12, D3D11_USAGE_STAGING, 0, read))
            .collect::<Result<Vec<_>>>()?;
        // When a game overfills the video memory, Windows moves textures out
        // to main memory. Ours are few and used every tick: keep them in.
        for t in [&input_tex, &output_tex] {
            // SAFETY: plain setter on a valid texture.
            unsafe { t.SetEvictionPriority(DXGI_RESOURCE_PRIORITY_MAXIMUM.0) };
        }

        let in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 },
            },
        };
        let mut input_view = None;
        // SAFETY: texture and enumerator are valid; desc initialized.
        unsafe { video_device.CreateVideoProcessorInputView(&input_tex, &enumerator, &in_desc, Some(&mut input_view))? };
        let out_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut output_view = None;
        // SAFETY: as above.
        unsafe { video_device.CreateVideoProcessorOutputView(&output_tex, &enumerator, &out_desc, Some(&mut output_view))? };

        // SAFETY: plain state setters on valid objects.
        unsafe {
            let vc = &video_context;
            vc.VideoProcessorSetStreamFrameFormat(&processor, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            // Disable driver "enhancements" (sharpening, color tweaks) so the
            // clip looks exactly like the screen.
            vc.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            // Desktop = full-range sRGB in; BT.709 limited-range YUV out. The
            // encoder args tag the stream the same way so players match.
            vc.VideoProcessorSetStreamColorSpace1(&processor, 0, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
            vc.VideoProcessorSetOutputColorSpace1(&processor, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709);
            let src = RECT { left: 0, top: 0, right: in_w as i32, bottom: in_h as i32 };
            vc.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&src));
            let dst = fill_rect(out_w, out_h);
            vc.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dst));
            vc.VideoProcessorSetOutputTargetRect(&processor, true, Some(&dst));
            // Nothing should show around the picture any more; if a driver
            // ever leaves an edge pixel uncovered, it's black.
            let black = D3D11_VIDEO_COLOR {
                Anonymous: D3D11_VIDEO_COLOR_0 {
                    RGBA: D3D11_VIDEO_COLOR_RGBA { R: 0.0, G: 0.0, B: 0.0, A: 1.0 },
                },
            };
            vc.VideoProcessorSetOutputBackgroundColor(&processor, false, &black);
        }

        log::debug!("NV12 converter {in_w}x{in_h} -> {out_w}x{out_h}");
        Ok(Self {
            d3d: d3d.clone(),
            video_context,
            processor,
            _enumerator: enumerator,
            in_w,
            in_h,
            out_w,
            out_h,
            input_tex,
            input_view: input_view.context("null input view")?,
            output_tex,
            output_view: output_view.context("null output view")?,
            staging,
            free: (0..slots).collect(),
            pending: VecDeque::with_capacity(slots),
            clock: 0,
            has_input: false,
        })
    }

    /// Whether `submit` can take a picture (false: the GPU is far behind;
    /// leave the picture with the capture, which keeps the newest).
    pub fn has_room(&self) -> bool {
        !self.free.is_empty()
    }

    /// Queues: copy `src` (a captured frame, cropped to `w`x`h`) into our input
    /// texture, convert/scale it to NV12, and copy that into a staging slot.
    /// Doesn't wait for the GPU. It comes out `delay_ticks` after `tick`.
    pub fn submit(&mut self, src: &ID3D11Texture2D, w: u32, h: u32, tick: u64) -> Result<()> {
        let now = self.at(tick);
        let Some(&slot) = self.free.last() else { return Ok(()) };
        let ctx = &self.d3d.context;
        let bx = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: w.min(self.in_w),
            bottom: h.min(self.in_h),
            back: 1,
        };
        // SAFETY: both textures are valid BGRA textures on the same device;
        // the box is clamped to the destination size.
        unsafe { ctx.CopySubresourceRegion(&self.input_tex, 0, 0, 0, 0, src, 0, Some(&bx)) };
        self.has_input = true;

        // The stream struct holds a COM pointer in a ManuallyDrop (it's a C
        // struct); we give it a clone and drop that clone ourselves after.
        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: BOOL(1),
            pInputSurface: ManuallyDrop::new(Some(self.input_view.clone())),
            ..Default::default()
        };
        // SAFETY: processor/views are valid; one stream.
        let result = unsafe {
            self.video_context
                .VideoProcessorBlt(&self.processor, &self.output_view, 0, std::slice::from_ref(&stream))
        };
        // SAFETY: we put exactly one owned reference in there above.
        unsafe { ManuallyDrop::drop(&mut stream.pInputSurface) };
        result.context("VideoProcessorBlt failed")?;

        // SAFETY: same size/format textures on the same device.
        unsafe {
            ctx.CopyResource(&self.staging[slot], &self.output_tex);
            // Kick the queued commands to the GPU now; otherwise D3D would hold
            // them until the Map() next tick and we'd stall there.
            ctx.Flush();
        }
        self.free.pop();
        self.pending.push_back((now + delay_ticks(self.out_w, self.out_h) as i64, slot));
        Ok(())
    }

    /// Maps a slot if the GPU is done with it.
    fn try_map(&self, slot: usize) -> Result<Option<D3D11_MAPPED_SUBRESOURCE>> {
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: staging texture with CPU read access.
        match unsafe {
            self.d3d.context.Map(&self.staging[slot], 0, D3D11_MAP_READ, D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32, Some(&mut mapped))
        } {
            Ok(()) => Ok(Some(mapped)),
            Err(e) if e.code() == DXGI_ERROR_WAS_STILL_DRAWING => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn unmap(&self, slot: usize) {
        // SAFETY: mapped by `try_map`.
        unsafe { self.d3d.context.Unmap(&self.staging[slot], 0) };
    }

    /// `tick` on the clock of `pending`. The recorder counts from 0 again when
    /// it's done waiting for the first picture; what's on its way then stays
    /// as many ticks away as it was.
    fn at(&mut self, tick: u64) -> i64 {
        let tick = tick as i64;
        if tick < self.clock {
            let back = self.clock + 1 - tick;
            self.pending.iter_mut().for_each(|(due, _)| *due -= back);
        }
        self.clock = tick;
        tick
    }

    /// Copies the picture due at `tick` into `out` as tightly packed NV12
    /// (`w*h` luma bytes, then `w*h/2` interleaved chroma bytes). `out` is
    /// only written for `Readback::Done`. Never waits for the GPU.
    pub fn read_pending(&mut self, out: &mut [u8], tick: u64) -> Result<Readback> {
        let now = self.at(tick);
        let due = self.pending.iter().take_while(|(d, _)| *d <= now).count();
        if due == 0 {
            return Ok(Readback::Nothing);
        }
        // Usually one. After a delay several: the newest finished one is
        // right for this tick, the ones before it are too late.
        let mut found = None;
        for i in (0..due).rev() {
            let slot = self.pending[i].1;
            if let Some(mapped) = self.try_map(slot)? {
                self.free.extend(self.pending.drain(..=i).map(|(_, s)| s));
                found = Some((slot, mapped));
                break;
            }
        }
        let Some((slot, mapped)) = found else { return Ok(Readback::Late) };
        let (w, h) = (self.out_w as usize, self.out_h as usize);
        if out.len() < w * h * 3 / 2 {
            self.unmap(slot);
            bail!("NV12 buffer too small");
        }
        let pitch = mapped.RowPitch as usize;
        let base = mapped.pData as *const u8;
        // SAFETY: a mapped NV12 texture is `pitch * h` bytes of Y followed by
        // `pitch * h/2` bytes of interleaved UV; we read `w` bytes per row.
        unsafe {
            for row in 0..h {
                let src = std::slice::from_raw_parts(base.add(row * pitch), w);
                out[row * w..row * w + w].copy_from_slice(src);
            }
            let uv_base = base.add(pitch * h);
            let uv_out = &mut out[w * h..];
            for row in 0..h / 2 {
                let src = std::slice::from_raw_parts(uv_base.add(row * pitch), w);
                uv_out[row * w..row * w + w].copy_from_slice(src);
            }
        }
        self.unmap(slot);
        Ok(Readback::Done)
    }

    /// Full-resolution BGRA copy of the most recently submitted frame. Used for
    /// screenshots, so it blocks briefly on the GPU; that's fine off the hot path.
    pub fn read_input_bgra(&self) -> Result<BgraImage> {
        if !self.has_input {
            bail!("no frame captured yet");
        }
        let read = D3D11_CPU_ACCESS_READ.0 as u32;
        let staging = texture(&self.d3d, self.in_w, self.in_h, DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_USAGE_STAGING, 0, read)?;
        let ctx = &self.d3d.context;
        let (w, h) = (self.in_w as usize, self.in_h as usize);
        let mut data = vec![0u8; w * h * 4];
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: same-size BGRA textures; staging has CPU read access.
        unsafe {
            ctx.CopyResource(&staging, &self.input_tex);
            ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let pitch = mapped.RowPitch as usize;
            let base = mapped.pData as *const u8;
            for row in 0..h {
                let src = std::slice::from_raw_parts(base.add(row * pitch), w * 4);
                data[row * w * 4..(row + 1) * w * 4].copy_from_slice(src);
            }
            ctx.Unmap(&staging, 0);
        }
        Ok(BgraImage {
            width: self.in_w,
            height: self.in_h,
            data,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::fill_rect;

    #[test]
    fn every_source_fills_the_whole_clip_frame() {
        // Whatever the captured size (4:3 stretched res, a tall window, a
        // 5:4 monitor), the picture covers the full output: no bars.
        for (out_w, out_h) in [(1920, 1080), (1280, 720), (2560, 1440), (854, 480)] {
            let r = fill_rect(out_w, out_h);
            assert_eq!((r.left, r.top, r.right, r.bottom), (0, 0, out_w as i32, out_h as i32));
        }
    }
}
