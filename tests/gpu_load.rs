//! Does recording keep its frame rate while a game keeps the graphics card,
//! its memory or the processor busy? A second Direct3D device plays the game (long frames of nothing but
//! big texture copies, no window), while the real converter, pacer and
//! encoder record a pattern whose brightness counts the frames.
//!
//! What matters is how many *different* pictures reach the video each second,
//! not just the drop counter. Nothing shows on screen, but the graphics card
//! and then every processor thread are fully used for about 80 seconds: close
//! games first. `SNAG_LOADS=Cpu,Memory` runs only those loads. Run with:
//!
//! ```text
//! cargo test --release --test gpu_load -- --ignored --nocapture
//! ```

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use snag::buffer::source::{FrameSource, Produced};
use snag::buffer::{Recorder, RecorderConfig, SourceFactory};
use snag::capture::convert::{Nv12Converter, Readback, delay_ticks};
use snag::capture::d3d::D3D;
use snag::encode::Nv12Frame;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;

const W: u32 = 1920;
const H: u32 = 1080;

fn texture(d3d: &D3D, w: u32, h: u32, format: DXGI_FORMAT) -> ID3D11Texture2D {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut t = None;
    // SAFETY: a fully initialized description and a valid out-param.
    unsafe { d3d.device.CreateTexture2D(&desc, None, Some(&mut t)).expect("texture") };
    t.expect("texture")
}

/// What the pretend game does each frame.
#[derive(Clone, Copy, Debug)]
enum Load {
    None,
    /// This many big texture copies.
    Copies(u32),
    /// `jobs` compute jobs of `rounds` steps each (long ones can't be interrupted).
    Compute { jobs: u32, rounds: u32 },
    /// Copies between textures that together don't fit in video memory.
    Memory(u32),
    /// No graphics work: this many busy threads a little above normal priority.
    Cpu(usize),
}

const SHADER: &str = "RWTexture2D<float4> t : register(u0); cbuffer c : register(b0) { uint rounds; uint3 pad; };
[numthreads(8,8,1)] void main(uint3 id : SV_DispatchThreadID) {
  float4 v = t[id.xy] + id.xyxy * 0.001;
  for (uint i = 0; i < rounds; i++) v = sin(v * 1.0001 + 0.1) + cos(v.wzyx);
  t[id.xy] = v; }";

/// Sets up the compute work on `d3d`.
fn compute(d3d: &D3D, rounds: u32) {
    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    use windows::core::s;
    let desc = D3D11_TEXTURE2D_DESC {
        Width: 1024, Height: 1024, MipLevels: 1, ArraySize: 1,
        Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_UNORDERED_ACCESS.0 as u32,
        ..Default::default()
    };
    let bytes = [rounds, 0, 0, 0];
    let cb = D3D11_BUFFER_DESC { ByteWidth: 16, Usage: D3D11_USAGE_DEFAULT, BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32, ..Default::default() };
    let data = D3D11_SUBRESOURCE_DATA { pSysMem: bytes.as_ptr() as *const _, ..Default::default() };
    let (mut blob, mut tex, mut uav, mut buf, mut cs) = (None, None, None, None, None);
    // SAFETY: valid descriptions, source text and out-params; the context keeps its own references.
    unsafe {
        D3DCompile(SHADER.as_ptr() as *const _, SHADER.len(), None, None, None, s!("main"), s!("cs_5_0"), 0, 0, &mut blob, None).expect("shader");
        let blob = blob.expect("shader");
        let code = std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize());
        d3d.device.CreateComputeShader(code, None, Some(&mut cs)).expect("shader");
        d3d.device.CreateTexture2D(&desc, None, Some(&mut tex)).expect("texture");
        d3d.device.CreateUnorderedAccessView(tex.as_ref().expect("texture"), None, Some(&mut uav)).expect("view");
        d3d.device.CreateBuffer(&cb, Some(&data), Some(&mut buf)).expect("buffer");
        d3d.context.CSSetShader(cs.as_ref(), None);
        d3d.context.CSSetConstantBuffers(0, Some(&[buf]));
        d3d.context.CSSetUnorderedAccessViews(0, 1, Some(&uav), None);
    }
}

/// Plays the game as fast as it goes, two frames queued ahead like a real
/// one, at normal graphics priority. Returns its average frame ms.
fn game(load: Load, stop: &AtomicBool) -> f64 {
    if let Load::Cpu(threads) = load {
        std::thread::scope(|s| {
            for _ in 0..threads {
                s.spawn(|| {
                    use windows::Win32::System::Threading::*;
                    // SAFETY: pseudo-handle of the current thread.
                    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST).expect("priority") };
                    let mut x = 1.0f64;
                    while !stop.load(Ordering::Relaxed) {
                        for _ in 0..1000 {
                            x = std::hint::black_box(x.sin() + 1.0);
                        }
                    }
                });
            }
        });
        return 0.0;
    }
    let d3d = D3D::new().expect("device");
    // SAFETY: valid interface; Snag's own devices ask for 7, games don't.
    unsafe {
        use windows::core::Interface;
        let dxgi: windows::Win32::Graphics::Dxgi::IDXGIDevice = d3d.device.cast().expect("dxgi");
        let _ = dxgi.SetGPUThreadPriority(0);
    }
    let count = if let Load::Memory(n) = load { n as usize } else { 2 };
    let big: Vec<_> = (0..count).map(|_| texture(&d3d, 4096, 4096, DXGI_FORMAT_R16G16B16A16_FLOAT)).collect();
    if let Load::Compute { rounds, .. } = load {
        compute(&d3d, rounds);
    }
    let desc = D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 };
    let fences: Vec<ID3D11Query> = (0..2)
        .map(|_| {
            let mut q = None;
            // SAFETY: valid description and out-param.
            unsafe { d3d.device.CreateQuery(&desc, Some(&mut q)).expect("query") };
            q.expect("query")
        })
        .collect();
    let (t, mut n) = (Instant::now(), 0usize);
    while !stop.load(Ordering::Relaxed) {
        // SAFETY: same-size textures and queries of this device.
        unsafe {
            match load {
                Load::Copies(c) => (0..c as usize).for_each(|i| d3d.context.CopyResource(&big[i % 2], &big[(i + 1) % 2])),
                Load::Memory(c) => (0..c as usize).for_each(|i| d3d.context.CopyResource(&big[i], &big[(i + 1) % count])),
                Load::Compute { jobs, .. } => (0..jobs).for_each(|_| d3d.context.Dispatch(128, 128, 1)),
                Load::None | Load::Cpu(_) => {}
            }
            d3d.context.End(&fences[n % 2]);
            d3d.context.Flush();
        }
        n += 1;
        while n >= 2 && !stop.load(Ordering::Relaxed) && !done(&d3d, &fences[n % 2]) {
            std::thread::sleep(Duration::from_micros(300));
        }
    }
    t.elapsed().as_secs_f64() * 1000.0 / n.max(1) as f64
}

fn done(d3d: &D3D, q: &ID3D11Query) -> bool {
    let mut ok = windows::core::BOOL(0);
    // SAFETY: an event query returns one BOOL.
    unsafe {
        let _ = d3d.context.GetData(q, Some(&mut ok as *mut _ as *mut _), 4, 0);
    }
    ok.as_bool()
}

#[derive(Default)]
struct Seen {
    pictures: AtomicU64,
    skipped: AtomicU64,
    backwards: AtomicU64,
    read_ms: Mutex<Vec<f64>>,
    submit_ms: Mutex<Vec<f64>>,
    /// Ticks between a picture going to the graphics card and coming back.
    lag: Mutex<Vec<u64>>,
}

/// Brightness steps of the pattern: picture n has level (n % STEPS) * 8.
const STEPS: u64 = 30;

/// A new picture every tick, through the real converter.
struct Pattern {
    d3d: D3D,
    tex: ID3D11Texture2D,
    view: ID3D11RenderTargetView,
    conv: Nv12Converter,
    /// The tick the last picture was drawn at.
    last: Option<u64>,
    seen: Arc<Seen>,
}

impl Pattern {
    fn new(seen: Arc<Seen>) -> Result<Pattern> {
        let d3d = D3D::new()?;
        let tex = texture(&d3d, W, H, DXGI_FORMAT_B8G8R8A8_UNORM);
        let mut view = None;
        // SAFETY: a render-target texture of this device.
        unsafe { d3d.device.CreateRenderTargetView(&tex, None, Some(&mut view))? };
        let conv = Nv12Converter::new(&d3d, W, H, W, H)?;
        Ok(Pattern { d3d, tex, view: view.expect("view"), conv, last: None, seen })
    }
}

impl FrameSource for Pattern {
    fn size(&self) -> (u32, u32) {
        (W, H)
    }

    fn produce(&mut self, tick: u64, out: &mut Nv12Frame) -> Result<Produced> {
        // Ticks start over once, after the first picture; the pictures of the
        // first few ticks are still from the warm-up before that.
        let warm_up = tick < delay_ticks(W, H) as u64;
        if warm_up {
            self.last = None;
        }
        let t = Instant::now();
        let read = self.conv.read_pending(&mut out.data, tick)?;
        let filled = read == Readback::Done;
        self.seen.read_ms.lock().unwrap().push(t.elapsed().as_secs_f64() * 1000.0);
        if filled {
            // Luma back to the step it came from (16 + 219/255 per level).
            let y = out.data[(W * H / 2 + W / 2) as usize] as f64;
            let step = (((y - 16.0) * 255.0 / 219.0) / 8.0).round() as u64 % STEPS;
            // The brightness only tells the tick within STEPS, but a picture is
            // never that old, so the tick asked for tells the rest. (Comparing
            // brightnesses alone takes a long stall for a step back.)
            let lag = (tick % STEPS + STEPS - step) % STEPS;
            if !warm_up && lag <= tick {
                let drawn = tick - lag;
                match self.last {
                    Some(last) if drawn < last => {
                        println!("  backwards: tick {tick} shows {drawn} after {last}");
                        self.seen.backwards.fetch_add(1, Ordering::Relaxed);
                    }
                    Some(last) if drawn > last => {
                        self.seen.pictures.fetch_add(1, Ordering::Relaxed);
                        self.seen.skipped.fetch_add(drawn - last - 1, Ordering::Relaxed);
                    }
                    _ => {}
                }
                self.last = Some(drawn);
            }
            self.seen.lag.lock().unwrap().push(lag);
        }
        let v = ((tick % STEPS) * 8) as f32 / 255.0;
        let t = Instant::now();
        // SAFETY: our own render target.
        unsafe { self.d3d.context.ClearRenderTargetView(&self.view, &[v, v, v, 1.0]) };
        if self.conv.has_room() {
            self.conv.submit(&self.tex, W, H, tick)?;
        }
        self.seen.submit_ms.lock().unwrap().push(t.elapsed().as_secs_f64() * 1000.0);
        Ok(match read {
            Readback::Done => Produced::New,
            Readback::Nothing => Produced::Unchanged,
            Readback::Late => Produced::Late,
        })
    }

    fn latency_ticks(&self) -> u32 {
        delay_ticks(W, H)
    }
}

fn pct(v: &Mutex<Vec<f64>>, p: f64) -> f64 {
    let mut v = v.lock().unwrap().clone();
    v.sort_by(f64::total_cmp);
    v.get(((v.len() as f64 - 1.0) * p) as usize).copied().unwrap_or(0.0)
}

/// Records for `secs` with that load. Returns
/// different pictures per second.
fn run(load: Load, secs: u64) -> (f64, Arc<Seen>) {
    let probes = snag::encode::detect::probe_all();
    let enc = probes.iter().find(|p| p.works).expect("a working encoder");
    let root = std::env::temp_dir().join(format!("snag-gpu-load-{}", std::process::id()));
    let seen = Arc::new(Seen::default());
    let s2 = seen.clone();
    let factory: SourceFactory = Box::new(move || Ok(Box::new(Pattern::new(s2)?) as Box<dyn FrameSource>));
    let cfg = RecorderConfig {
        encoder: enc.kind,
        hevc: false,
        width: W,
        height: H,
        fps: 60,
        bitrate_kbps: 18_500,
        buffer_seconds: 30,
        segment_seconds: 1,
        session_dir: root.join("buffer"),
        gpu_upload: enc.gpu_upload,
        audio_bitrate_kbps: 160,
        separate_audio: false,
    };
    let rec = Recorder::start(cfg, factory, None).expect("recorder");
    let session = rec.session.clone();
    while session.start_instant().is_none() {
        assert!(session.error().is_none(), "{:?}", session.error());
        std::thread::sleep(Duration::from_millis(20));
    }
    let stop = Arc::new(AtomicBool::new(false));
    let playing = (!matches!(load, Load::None)).then(|| {
        let stop = stop.clone();
        std::thread::spawn(move || game(load, &stop))
    });
    std::thread::sleep(Duration::from_millis(1500)); // let both settle
    let (p0, d0) = (seen.pictures.load(Ordering::Relaxed), session.stats.frames_dropped.load(Ordering::Relaxed));
    for v in [&seen.read_ms, &seen.submit_ms] {
        v.lock().unwrap().clear();
    }
    seen.lag.lock().unwrap().clear();
    let t = Instant::now();
    std::thread::sleep(Duration::from_secs(secs));
    let per_s = (seen.pictures.load(Ordering::Relaxed) - p0) as f64 / t.elapsed().as_secs_f64();
    let dropped = session.stats.frames_dropped.load(Ordering::Relaxed) - d0;
    stop.store(true, Ordering::Relaxed);
    let frame_ms = playing.map(|l| l.join().expect("game")).unwrap_or(0.0);
    assert!(session.is_running(), "{:?}", session.error());
    assert_eq!(seen.backwards.load(Ordering::Relaxed), 0, "{load:?}: a picture came out of order");
    let lag = seen.lag.lock().unwrap().clone();
    println!(
        "{load:?} game frame {frame_ms:5.1} ms: {per_s:5.1} pictures/s, {dropped:4} dropped in {secs} s | read p50 {:.2} p95 {:.2} max {:.2} ms | submit p50 {:.2} p95 {:.2} max {:.2} ms | lag avg {:.2} max {} ticks | skipped {} backwards {}",
        pct(&seen.read_ms, 0.5), pct(&seen.read_ms, 0.95), pct(&seen.read_ms, 1.0),
        pct(&seen.submit_ms, 0.5), pct(&seen.submit_ms, 0.95), pct(&seen.submit_ms, 1.0),
        lag.iter().sum::<u64>() as f64 / lag.len().max(1) as f64, lag.iter().max().unwrap_or(&0),
        seen.skipped.load(Ordering::Relaxed), seen.backwards.load(Ordering::Relaxed),
    );
    rec.stop();
    let _ = std::fs::remove_dir_all(&root);
    (per_s, seen)
}

#[test]
#[ignore = "keeps the graphics card fully busy for ~80 s; run with --ignored"]
fn records_smoothly_while_a_game_uses_the_whole_gpu() {
    let (idle, seen) = run(Load::None, 3);
    assert!(idle > 58.0, "only {idle:.1} pictures a second with nothing else running");
    assert!(seen.lag.lock().unwrap().iter().filter(|l| **l != delay_ticks(W, H) as u64).count() < 3, "the sound is timed for exactly that delay");
    let loads = [
        Load::Copies(100),
        Load::Compute { jobs: 40, rounds: 100 },
        Load::Compute { jobs: 4, rounds: 1000 },
        Load::Compute { jobs: 1, rounds: 4000 },
        Load::Compute { jobs: 1, rounds: 8000 },
        Load::Memory(56),
        Load::Memory(60),
        Load::Memory(64),
        Load::Memory(68),
        Load::Cpu(20),
        Load::Cpu(40),
    ];
    // SNAG_LOADS=Cpu,Memory: only those.
    let only = std::env::var("SNAG_LOADS").unwrap_or_default();
    for load in loads.into_iter().filter(|l| only.is_empty() || only.split(',').any(|o| format!("{l:?}").starts_with(o))) {
        let cpu = matches!(load, Load::Cpu(_));
        let (per_s, _) = run(load, 4);
        // The one load that doesn't depend on the graphics card's size.
        assert!(!cpu || per_s > 50.0, "only {per_s:.1} pictures a second with every processor thread busy");
    }
}
