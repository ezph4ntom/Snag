//! GPU color conversion and scaling: captured BGRA -> encoder-sized NV12.
//!
//! One small pixel shader draws the whole NV12 picture (luma rows, then the
//! interleaved chroma rows) into one single-channel texture. Copy, draw and
//! readback go to the graphics card as one piece of work. That matters next
//! to a game that keeps the card full: the D3D11 *video processor* used here
//! before needs several turns on the card for every picture, and with Rust at
//! 99 % it only got through about 33 pictures a second. The shader gets all 60,
//! 1 to 2 ticks after they were sent.
//!
//! Readback is pipelined: `submit()` queues GPU work and returns immediately,
//! and `read_pending()` collects the result a fixed number of ticks later
//! ([`delay_ticks`]; the recorder delays the sound by the same time). The GPU
//! normally needs under 1 ms, but a game that wants more video memory than
//! there is makes everyone wait 100 ms and more while Windows moves textures
//! around. With the delay such waits don't reach the video, and nothing here
//! ever blocks the recorder on the GPU.

use std::collections::VecDeque;

use anyhow::{Context, Result, bail};
use windows::Win32::Graphics::Direct3D::D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::{DXGI_ERROR_WAS_STILL_DRAWING, DXGI_RESOURCE_PRIORITY_MAXIMUM};
use windows::core::PCSTR;

use super::d3d::D3D;
use super::screenshot::BgraImage;

/// Draws one triangle over the whole target. A target pixel is one byte of the
/// NV12 picture: Y in the first `size.y` rows, then U and V by turns.
/// Desktop = full-range sRGB in; BT.709 limited-range YUV out, chroma sited
/// left. The encoder args tag the stream the same way so players match.
const SHADER: &str = "
Texture2D<float4> screen : register(t0);
SamplerState smooth : register(s0);
cbuffer c : register(b0) { float2 size; float2 spread; };

float4 vs(uint i : SV_VertexID) : SV_Position {
    return float4((i >> 1) * 4.0 - 1.0, (i & 1) * 4.0 - 1.0, 0, 1);
}

// The average of four samples around p (in output pixels).
float3 around(float2 p, float2 d) {
    return (screen.Sample(smooth, (p + float2(-d.x, -d.y)) / size).rgb
          + screen.Sample(smooth, (p + float2( d.x, -d.y)) / size).rgb
          + screen.Sample(smooth, (p + float2(-d.x,  d.y)) / size).rgb
          + screen.Sample(smooth, (p + float2( d.x,  d.y)) / size).rgb) * 0.25;
}

float ps(float4 pos : SV_Position) : SV_Target {
    const float3 luma = float3(0.2126, 0.7152, 0.0722);
    if (pos.y < size.y)
        return (dot(around(pos.xy, spread), luma) * 219.0 + 16.0) / 255.0;
    float2 pair = floor(float2(pos.x * 0.5, pos.y - size.y));
    float3 rgb = around(pair * 2.0 + float2(0.5, 1.0), 0.5);
    float y = dot(rgb, luma);
    float v = frac(floor(pos.x) * 0.5) < 0.25 ? (rgb.b - y) / 1.8556 : (rgb.r - y) / 1.5748;
    return (v * 224.0 + 128.0) / 255.0;
}
";

/// How many ticks after `submit` a picture comes out: 100 ms at 1080p60.
/// Every tick of it costs one frame of memory (3 MB at 1080p, 12 at 4K), so
/// bigger videos get fewer.
pub fn delay_ticks(out_w: u32, out_h: u32) -> u32 {
    if out_w * out_h <= 1920 * 1200 { 6 } else { 3 }
}

/// How many ticks late a picture may still be shown. A card that's a little
/// behind often finishes pictures two at a time; showing them one after the
/// other, a tick or two late, keeps every one of them. Showing only the newest
/// would lose half, and the video would drop to 30 pictures a second.
const MAX_BEHIND: i64 = 3;

/// After this many ticks in which the pictures were ready in time again, one is
/// skipped to get back on time.
const CATCH_UP_AFTER: u32 = 60;

/// Which of the pictures that are due to show at `now`. `due`: when each was
/// due, oldest first, up to the newest finished one. `in_time`: how many ticks
/// in a row the newest due picture was ready.
fn pick(due: &[i64], now: i64, in_time: u32) -> usize {
    let oldest = due.iter().position(|d| now - d <= MAX_BEHIND).unwrap_or(due.len() - 1);
    if in_time >= CATCH_UP_AFTER { (oldest + 1).min(due.len() - 1) } else { oldest }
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
    vertex: ID3D11VertexShader,
    pixel: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    /// The shader's `size` and `spread`.
    constants: ID3D11Buffer,
    pub in_w: u32,
    pub in_h: u32,
    pub out_w: u32,
    pub out_h: u32,
    input_tex: ID3D11Texture2D,
    input_view: ID3D11ShaderResourceView,
    /// `out_w` x `out_h * 3 / 2` bytes: the NV12 picture.
    output_tex: ID3D11Texture2D,
    output_view: ID3D11RenderTargetView,
    staging: Vec<ID3D11Texture2D>,
    free: Vec<usize>,
    /// Submitted and not read yet, oldest first: the tick each is due, its slot.
    pending: VecDeque<(i64, usize)>,
    /// The newest tick seen (see `at`).
    clock: i64,
    /// Ticks in a row in which the newest due picture was ready (see `pick`).
    in_time: u32,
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

/// Compiles one function of `SHADER` (a few ms, once per converter).
fn compile(entry: PCSTR, target: PCSTR) -> Result<Vec<u8>> {
    let (mut code, mut errors) = (None, None);
    // SAFETY: the source is valid for its length, the names are
    // NUL-terminated, the out-params are valid Options.
    let done = unsafe {
        D3DCompile(SHADER.as_ptr() as *const _, SHADER.len(), None, None, None, entry, target, 0, 0, &mut code, Some(&mut errors))
    };
    // SAFETY: a blob owns `GetBufferSize` bytes at `GetBufferPointer`.
    let bytes = |b: &windows::Win32::Graphics::Direct3D::ID3DBlob| unsafe {
        std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()).to_vec()
    };
    if let Err(e) = done {
        let why = errors.as_ref().map(|b| String::from_utf8_lossy(&bytes(b)).into_owned()).unwrap_or_default();
        bail!("the color conversion shader doesn't compile: {e} {why}");
    }
    Ok(bytes(code.as_ref().context("D3DCompile returned nothing")?))
}

/// What the shader needs to know: the output size, and how far around a luma
/// pixel to sample (in output pixels). Shrinking averages all the screen
/// pixels an output pixel covers; at 1:1 the pixel itself is taken.
///
/// The whole capture always fills the whole output: a game at a custom
/// resolution (e.g. 4:3 "stretched res") looks the way the player sees it,
/// with no black bars.
fn shader_constants(in_w: u32, in_h: u32, out_w: u32, out_h: u32) -> [f32; 4] {
    let spread = |i: u32, o: u32| if i > o { 0.25 } else { 0.0 };
    [out_w as f32, out_h as f32, spread(in_w, out_w), spread(in_h, out_h)]
}

impl Nv12Converter {
    pub fn new(d3d: &D3D, in_w: u32, in_h: u32, out_w: u32, out_h: u32) -> Result<Self> {
        if !out_w.is_multiple_of(2) || !out_h.is_multiple_of(2) {
            bail!("NV12 output size must be even, got {out_w}x{out_h}");
        }
        let rt = D3D11_BIND_RENDER_TARGET.0 as u32;
        let srv = D3D11_BIND_SHADER_RESOURCE.0 as u32;
        let (nv12_h, bytes) = (out_h * 3 / 2, DXGI_FORMAT_R8_UNORM);
        let input_tex = texture(d3d, in_w, in_h, DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_USAGE_DEFAULT, rt | srv, 0)?;
        let output_tex = texture(d3d, out_w, nv12_h, bytes, D3D11_USAGE_DEFAULT, rt, 0)?;
        let read = D3D11_CPU_ACCESS_READ.0 as u32;
        // Some to spare, for pictures that aren't finished when they're due.
        let slots = delay_ticks(out_w, out_h) as usize + MAX_BEHIND as usize + 1;
        let staging = (0..slots)
            .map(|_| texture(d3d, out_w, nv12_h, bytes, D3D11_USAGE_STAGING, 0, read))
            .collect::<Result<Vec<_>>>()?;
        // When a game overfills the video memory, Windows moves textures out
        // to main memory. Ours are few and used every tick: keep them in.
        for t in [&input_tex, &output_tex] {
            // SAFETY: plain setter on a valid texture.
            unsafe { t.SetEvictionPriority(DXGI_RESOURCE_PRIORITY_MAXIMUM.0) };
        }

        let (vs, ps) = (compile(windows::core::s!("vs"), windows::core::s!("vs_4_0"))?, compile(windows::core::s!("ps"), windows::core::s!("ps_4_0"))?);
        let sampling = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            MaxLOD: f32::MAX,
            ..Default::default()
        };
        let values = shader_constants(in_w, in_h, out_w, out_h);
        let buffer = D3D11_BUFFER_DESC {
            ByteWidth: size_of_val(&values) as u32,
            Usage: D3D11_USAGE_IMMUTABLE,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            ..Default::default()
        };
        let data = D3D11_SUBRESOURCE_DATA { pSysMem: values.as_ptr() as *const _, ..Default::default() };
        let (mut vertex, mut pixel, mut sampler, mut constants) = (None, None, None, None);
        let (mut input_view, mut output_view) = (None, None);
        // SAFETY: initialized descriptions, compiled shader code, textures of
        // this device and valid out-params; `values` outlives the call.
        unsafe {
            let dev = &d3d.device;
            dev.CreateVertexShader(&vs, None, Some(&mut vertex))?;
            dev.CreatePixelShader(&ps, None, Some(&mut pixel))?;
            dev.CreateSamplerState(&sampling, Some(&mut sampler))?;
            dev.CreateBuffer(&buffer, Some(&data), Some(&mut constants))?;
            dev.CreateShaderResourceView(&input_tex, None, Some(&mut input_view))?;
            dev.CreateRenderTargetView(&output_tex, None, Some(&mut output_view))?;
        }

        log::debug!("NV12 converter {in_w}x{in_h} -> {out_w}x{out_h}");
        Ok(Self {
            d3d: d3d.clone(),
            vertex: vertex.context("null vertex shader")?,
            pixel: pixel.context("null pixel shader")?,
            sampler: sampler.context("null sampler")?,
            constants: constants.context("null buffer")?,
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
            in_time: 0,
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

        let view = D3D11_VIEWPORT {
            Width: self.out_w as f32,
            Height: (self.out_h * 3 / 2) as f32,
            MaxDepth: 1.0,
            ..Default::default()
        };
        // SAFETY: shaders, views and textures of this device; everything bound
        // stays alive in `self`.
        unsafe {
            ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.VSSetShader(&self.vertex, None);
            ctx.PSSetShader(&self.pixel, None);
            ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            ctx.PSSetConstantBuffers(0, Some(&[Some(self.constants.clone())]));
            ctx.PSSetShaderResources(0, Some(&[Some(self.input_view.clone())]));
            ctx.RSSetViewports(Some(&[view]));
            ctx.OMSetRenderTargets(Some(&[Some(self.output_view.clone())]), None);
            ctx.Draw(3, 0);
            // Let go of the input: the next copy writes to it.
            ctx.PSSetShaderResources(0, Some(&[None]));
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
        // Usually one. When the GPU is behind several: find the newest
        // finished one (they finish in order), then take the right one of
        // those up to it.
        let mut ready = None;
        for i in (0..due).rev() {
            if let Some(mapped) = self.try_map(self.pending[i].1)? {
                ready = Some((i, mapped));
                break;
            }
        }
        let Some((newest, mut mapped)) = ready else {
            self.in_time = 0;
            return Ok(Readback::Late);
        };
        self.in_time = if newest + 1 == due { self.in_time + 1 } else { 0 };
        let dues: Vec<i64> = self.pending.iter().take(newest + 1).map(|(d, _)| *d).collect();
        let mut i = pick(&dues, now, self.in_time);
        if i != newest {
            match self.try_map(self.pending[i].1)? {
                Some(m) => {
                    self.unmap(self.pending[newest].1);
                    mapped = m;
                }
                None => i = newest,
            }
        }
        if self.in_time >= CATCH_UP_AFTER {
            self.in_time = 0;
        }
        let slot = self.pending[i].1;
        self.free.extend(self.pending.drain(..=i).map(|(_, s)| s));
        let (w, h) = (self.out_w as usize, self.out_h as usize);
        if out.len() < w * h * 3 / 2 {
            self.unmap(slot);
            bail!("NV12 buffer too small");
        }
        let pitch = mapped.RowPitch as usize;
        let base = mapped.pData as *const u8;
        // SAFETY: the mapped texture is `pitch * h * 3 / 2` bytes; we read `w`
        // bytes per row.
        unsafe {
            for (row, line) in out[..w * h * 3 / 2].chunks_exact_mut(w).enumerate() {
                line.copy_from_slice(std::slice::from_raw_parts(base.add(row * pitch), w));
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
    use super::*;

    /// Converts one picture; `color(x, y)` gives its RGB.
    fn convert(in_w: u32, in_h: u32, out_w: u32, out_h: u32, color: impl Fn(u32, u32) -> [u8; 3]) -> Vec<u8> {
        let d3d = D3D::new().expect("device");
        let mut conv = Nv12Converter::new(&d3d, in_w, in_h, out_w, out_h).expect("converter");
        let pixels: Vec<u8> = (0..in_h).flat_map(|y| (0..in_w).map(move |x| (x, y))).flat_map(|(x, y)| {
            let [r, g, b] = color(x, y);
            [b, g, r, 255]
        }).collect();
        let src = texture(&d3d, in_w, in_h, DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_USAGE_DEFAULT, D3D11_BIND_SHADER_RESOURCE.0 as u32, 0).expect("texture");
        // SAFETY: `pixels` is the whole picture, `in_w * 4` bytes per row.
        unsafe { d3d.context.UpdateSubresource(&src, 0, None, pixels.as_ptr() as *const _, in_w * 4, 0) };
        conv.submit(&src, in_w, in_h, 0).expect("submit");
        let mut out = vec![0; (out_w * out_h * 3 / 2) as usize];
        for _ in 0..2000 {
            if conv.read_pending(&mut out, 6).expect("read") == Readback::Done {
                return out;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        panic!("no picture came back");
    }

    #[test]
    fn colors_are_bt709_limited_range() {
        for (rgb, yuv) in [
            ([255, 255, 255], [235, 128, 128]),
            ([0, 0, 0], [16, 128, 128]),
            ([255, 0, 0], [63, 102, 240]),
            ([0, 255, 0], [173, 42, 26]),
            ([0, 0, 255], [32, 240, 118]),
            ([128, 128, 128], [126, 128, 128]),
        ] {
            let out = convert(64, 32, 64, 32, |_, _| rgb);
            let (y, uv) = out.split_at(64 * 32);
            let near = |a: u8, b: i32| (a as i32 - b).abs() <= 1;
            assert!(y.iter().all(|v| near(*v, yuv[0])), "{rgb:?}: Y {} instead of {}", y[0], yuv[0]);
            assert!(uv.chunks(2).all(|c| near(c[0], yuv[1]) && near(c[1], yuv[2])), "{rgb:?}: UV {:?}", &uv[..2]);
        }
    }

    #[test]
    fn every_pixel_stays_sharp_and_in_its_place() {
        // At 1:1 the luma of a pixel is that pixel's alone.
        let out = convert(64, 32, 64, 32, |x, y| if (x + y) % 2 == 0 { [255; 3] } else { [0; 3] });
        for (i, v) in out[..64 * 32].iter().enumerate() {
            let white = (i % 64 + i / 64).is_multiple_of(2);
            assert!(v.abs_diff(if white { 235 } else { 16 }) <= 1, "pixel {i}: {v}");
        }
    }

    #[test]
    fn every_source_fills_the_whole_clip_frame() {
        // Whatever the captured size (4:3 stretched res, a tall window, a
        // bigger monitor), the picture covers the full output: no bars.
        for (w, h) in [(640, 480), (300, 900), (1280, 1024), (3840, 2160)] {
            let out = convert(w, h, 640, 360, |_, _| [255; 3]);
            assert!(out[..640 * 360].iter().all(|v| *v >= 234), "{w}x{h}");
        }
        // And the halves stay halves.
        let out = convert(1280, 1024, 640, 360, |x, _| if x < 640 { [255; 3] } else { [0; 3] });
        assert!(out[..640 * 360].chunks(640).all(|r| r[318] == 235 && r[321] == 16));
    }

    #[test]
    fn late_pictures_are_shown_in_order() {
        assert_eq!(pick(&[10], 10, 0), 0);
        // Two finished together: both get shown, one tick late.
        assert_eq!(pick(&[10, 11], 11, 0), 0);
        // Too far behind: the ones that are too late are skipped.
        assert_eq!(pick(&[5, 6, 7, 8, 9, 10], 10, 0), 2);
        assert_eq!(pick(&[1, 2], 10, 0), 1);
        // Ready in time for a while: skip one to be on time again.
        assert_eq!(pick(&[10, 11], 11, CATCH_UP_AFTER), 1);
        assert_eq!(pick(&[11], 11, CATCH_UP_AFTER), 0);
    }

    /// Plays a card that finishes pictures `lat` ms after they're sent, but
    /// only every `batch` ms. Returns the pictures shown in 10 s.
    fn shown(lat: f64, batch: f64) -> usize {
        let (mut pending, mut in_time, mut n) = (std::collections::VecDeque::new(), 0, 0);
        for tick in 0..600i64 {
            let now = tick as f64 * 1000.0 / 60.0;
            let due: Vec<i64> = pending.iter().map(|p: &(i64, f64)| p.0).filter(|d| *d <= tick).collect();
            let done = pending.iter().take(due.len()).filter(|p| p.1 <= now).count();
            if done > 0 {
                in_time = if done == due.len() { in_time + 1 } else { 0 };
                let i = pick(&due[..done], tick, in_time);
                if in_time >= CATCH_UP_AFTER {
                    in_time = 0;
                }
                pending.drain(..=i);
                n += 1;
            } else if !due.is_empty() {
                in_time = 0;
            }
            if pending.len() < 10 {
                pending.push_back((tick + 6, ((now + lat) / batch).ceil() * batch));
            }
        }
        n
    }

    #[test]
    fn a_card_that_is_a_little_behind_keeps_its_pictures() {
        assert!(shown(10.0, 1.0) >= 594);
        for (lat, batch) in [(80.0, 33.4), (90.0, 22.0), (100.0, 33.4), (110.0, 22.0)] {
            let n = shown(lat, batch);
            assert!(n > 560, "{lat} ms, every {batch} ms: only {n} of 600");
        }
    }
}
