# Developing Snag

Everything technical: building, packaging, tests, and how Snag works inside.
For using Snag, see the [README](../README.md); for testers, [TESTING.md](../TESTING.md).

## Build and run

### Requirements

| What | Why | Install |
|---|---|---|
| Windows 10 1903+ or Windows 11 | Windows Graphics Capture API | (Windows 11 24H2+ recommended, see limitations) |
| Rust (stable, MSVC toolchain) | compiler | `winget install Rustlang.Rustup` (then open a **new** terminal) |
| Visual Studio 2022 Build Tools, "Desktop development with C++" + a Windows SDK | Rust's MSVC linker | `winget install Microsoft.VisualStudio.2022.BuildTools --override "--add Microsoft.VisualStudio.Workload.VCTools --includeRecommended --passive"` |
| ffmpeg **full** build (with `h264_nvenc`, `h264_amf`, `h264_qsv`, `libx264`) | encoding sidecar | `winget install Gyan.FFmpeg` |
| Up-to-date GPU driver | hardware encoder | from NVIDIA / AMD / Intel |

Any of these already installed? Skip it. Check with `rustc --version`,
`cargo --version`, `ffmpeg -version`.

Snag uses whichever ffmpeg it finds (`bin\` next to the exe, then `PATH`),
so testers may run any version: avoid options that changed between
releases. ffmpeg 9.1 rejects `-thread_queue_size` on an input (a no-op since
7.0), so the recorder only passes it to ffmpeg 6 and older
(`encode::ffmpeg::input_queue`). To test another version, point
`SNAG_FFMPEG_DIR` at its `bin` folder.

### Steps

```powershell
cd C:\Snag   # wherever you cloned the repository

# 1. (Optional) bundle ffmpeg next to the app; otherwise it's found on PATH
powershell -ExecutionPolicy Bypass -File scripts\bundle-ffmpeg.ps1

# 2. Build (the first build compiles all dependencies: a few minutes)
cargo build --release

# 3. Run: a tray icon appears; on first launch the Quality tab opens
#    showing what auto-tune picked and why.
.\target\release\snag.exe
```

During development `cargo run` works too (debug builds keep a console
window with the live log). Other command-line options:

```powershell
snag.exe --detect   # print hardware detection + the three presets, then exit
snag.exe --quit     # ask the running instance to exit cleanly
```

The exe links the C runtime statically (`.cargo/config.toml`), so it runs
on PCs without the Visual C++ Redistributable.

### Installer (easiest for friends)

```powershell
winget install JRSoftware.InnoSetup                                 # once
powershell -ExecutionPolicy Bypass -File scripts\installer.ps1     # -> dist\Snag-Setup-<version>.exe
```

The installer needs no administrator rights. It installs to
`%LOCALAPPDATA%\Programs\Snag` and adds a Start menu shortcut, plus an
optional desktop shortcut and "start with Windows". If ffmpeg is missing,
it offers to install it with winget. It looks where Snag does: `bin\` next
to the app, winget's `Links` folder, its own PATH and the PATH saved in the
registry. (The PATH it inherits can be stale: an update once "installed"
ffmpeg again, which upgraded it while Snag was starting.) It updates in place
(a running Snag is closed first) and has a normal uninstaller; settings and
clips are kept. The script is `installer\snag.iss`.

Installed copies update themselves (`src/update.rs`): the window asks the
GitHub API for the latest release when it opens (unless it checked in the
last 30 minutes) and hourly after that, retrying a failed check after 10
minutes; the title bar offers
"Update to X" when it is newer than the build's `Cargo.toml` version. A
click downloads that release's `Snag-Setup-*.exe`, checks its SHA-256
against GitHub's digest and runs it with `/SILENT /RELAUNCH=1`, so a release
only needs the installer attached. `/RELAUNCH=1` starts Snag again at the
end of `CurStepChanged(ssPostInstall)`, after winget (Inno runs `[Run]`
entries before that step, so Snag would start while ffmpeg is being
installed). It starts Snag through `explorer.exe` (so does the "Start Snag
now" box): Inno 6.4+ turns on Windows' RedirectionGuard for Setup, and
everything Setup starts itself inherits it (even `ExecAsOriginalUser` when
Setup isn't elevated). A Snag with it can't follow links made without admin
rights, such as winget's `Links\ffmpeg.exe`: error 448 "untrusted mount
point", so no ffmpeg until it is restarted by hand. (Not visible on a PC
with UAC off: there every link is made as admin.) The updater passes
`/LOG` so each update leaves `logs\install.log` (what the ffmpeg check
found, winget's exit code). `.dev\inno-test.ps1` (local) tests all this with
a renamed copy of the script. Portable copies get the release page
opened instead. To see the button without a newer release, start the
window as an older version: `snag.exe --ui --pretend-version 0.1.0`.

### Portable package (for testers)

```powershell
powershell -ExecutionPolicy Bypass -File scripts\package.ps1          # without ffmpeg (~5 MB zip)
powershell -ExecutionPolicy Bypass -File scripts\package.ps1 -WithFfmpeg
```

creates `dist\Snag\` and `dist\Snag-v<version>.zip`. Without ffmpeg,
testers install it once with `winget install Gyan.FFmpeg`. While it's
missing, Snag looks for it every 2 s (`paths::ffmpeg_exe` remembers only a
found path; `Controller::wait_for_ffmpeg`) and starts the buffer as soon as
it's there, no restart needed; after 20 s it shows a message with that
exact command. (ffmpeg full builds are
GPL-licensed: bundling them means also shipping their license and a source link.)

### Running on another PC: hardware detection

Yes, detection works on any PC you move the app to, automatically:

* Settings live in that PC's `%APPDATA%\Snag`, not in the app folder,
  so a copied app starts fresh there: it detects the GPU (DXGI), runs a
  real test encode with every encoder (so it only picks one that actually
  works there), reads CPU threads, RAM and monitors, then picks a preset.
* It also re-detects by itself when the saved results don't fit the PC
  anymore: different GPU, or no working encoder last time (e.g. ffmpeg
  wasn't installed yet).
* The **Re-detect hardware** button in the Quality tab runs it on demand.

### Publishing a new version on GitHub

The repository is private; invite testers under *Settings → Collaborators*.

```powershell
# commit your changes
git add -A
git commit -m "Describe the change"
git push

# bump `version` in Cargo.toml, then build the zip and publish a release
powershell -ExecutionPolicy Bypass -File scripts\package.ps1
gh release create v0.3.0 dist\Snag-v0.3.0.zip --title "Snag v0.3.0" --notes "What changed..."
```

Testers report back through **Issues** (bug report and feedback templates
are in `.github/ISSUE_TEMPLATE`).

### Tests

```powershell
cargo test                                                         # unit tests (fast)
cargo test --release --test reliability -- --ignored --nocapture   # 50-clip tests (~2 min)
cargo test --release --test trimmer -- --ignored --nocapture --test-threads=1 # trim exactness, preview sound, joins, separate tracks, HEVC, timeline pictures, the graphics card taking over playback (~2 min)
cargo test --release --test recording -- --ignored --nocapture     # long recordings: snapshot + stop; the capture delay keeps sound in sync (~30 s)
cargo test --release --test audio_capture -- --ignored --nocapture # apps on two devices, mic, app tracks (plays quiet tones; saves app icons in the real %LOCALAPPDATA%\Snag\icons)
cargo test --release --test window_capture -- --ignored --nocapture # "only this app": covered, minimized, resized (stretched), closed, reopened (~20 s)
cargo test --release --test window_gone -- --ignored --nocapture --test-threads=1 # the app's window hidden, hung, busy but drawing, destroyed, process killed/exited, leftovers (~2 min)
cargo test --release --test usage -- --ignored --nocapture --exact record_monitor # 1080p60 for a minute; measure CPU/GPU/memory from outside
cargo test --release --test gpu_load -- --ignored --nocapture      # frame rate while a pretend game uses the whole graphics card, its memory, every CPU thread (~80 s, close games)
cargo test --release --lib -- --ignored tray_menu_timing --nocapture # how long the tray menu takes to open and redraw
cargo test --lib -- --ignored hover_preview --nocapture             # the Clips tab's hover preview: first frame, no stall between bits, ffmpeg gone on drop (~10 s)
```

The window tests show small windows in the corner of the primary monitor
(Windows Graphics Capture gets no frames from a window that is off every
monitor). `usage` only records and prints frame counts: read the process's
CPU time, memory and handles, and the `Win32_PerfFormattedData_GPUPerformanceCounters_GPUEngine`
WMI counters (locale independent) for its pid and its ffmpeg child, while
it runs. `SNAG_TEST_HEVC=1` runs the 50-clip tests in
HEVC. `SNAG_USAGE_PREVIEW=1` also makes Live-tab preview frames (not
while Snag itself runs: they go to its real preview block);
`SNAG_USAGE_AUDIO=1` also records the PC's sound with a track per app
(never the microphone; saves app icons like `audio_capture`).

* `fifty_clips_synthetic`: records a synthetic 1080p60 source whose every
  frame carries a barcode of its frame number, plus a beep at every whole
  second, and saves **50 clips in a row** (one per second, overlapping,
  while recording continues and while earlier clips are decoded on all
  cores). Every frame of every clip is checked: no black frames, no
  duplicates, no gaps, keyframe first, constant frame rate. The audio must
  cover the clip, and each beep must line up with the video frame from the
  same instant (A/V sync).
* `fifty_clips_live_capture`: the same through **real screen capture and
  real PC audio**: a 640x360 test-pattern window flashes in the top-left
  corner for about a minute while the primary monitor is recorded.
* `SNAG_TEST_ENCODER=nvenc|amf|qsv|x264` picks the encoder (default: best available).

Last results on the development PC (NVENC): **synthetic 50/50**, **live
50/50**, 0 dropped frames, 0 repeated frames, worst A/V offset 6 ms,
average save time 0.65 s. Trims: frame-exact in both modes, audio kept in sync.


## Architecture

### Two processes

| Process | Contains | Why |
|---|---|---|
| `snag.exe` (core) | tray icon, hotkeys, focus tracking, capture, audio, replay buffer | always running, so it has no window, no GPU UI context, no fonts (its tray menu creates its small window and loads the fonts when it opens, and frees them when it closes) |
| `snag.exe --ui` | egui window: trimmer, settings, quality, themes | started on demand, exits when closed. An egui window costs ~80 MB, which only matters while you're looking at it |
| `ffmpeg.exe` (sidecar) | H.264 (or HEVC) + AAC encoding, segment writing | v1 encoder; swappable (see below) |

The core and UI talk over the UI's stdin/stdout, one JSON message per line
(`src/app/ipc.rs`), so there are no sockets or files to clean up.

### The recording pipeline

```
 Windows Graphics Capture        GPU (Direct3D 11)                     CPU                 ffmpeg
 ------------------------   -------------------------------   --------------------   ------------------------
 frame when screen changes ->  copy -> one small shader:     ->  read back NV12   ->  upload to encoder GPU
 (newest only, mailbox)        BGRA -> NV12, stretch to fill     (0.1 s behind,       NVENC/AMF/QSV/x264
                                                                 never waits)         + AAC audio
                                     ^                                                -> 1 s fMP4 segments
                         pacer thread: exactly `fps` ticks/s                             (rolling, on disk)
 WASAPI loopback (PC audio) -> audio thread: packets placed on the same clock -----^ (named pipe, WAV)
```

* **Capture stays on the GPU** through color conversion and scaling (one
  pixel shader that draws the NV12 bytes). Only the final encoder-sized NV12
  image (1.5 bytes/pixel instead of 4) is read back, because ffmpeg runs as a
  separate process. Copy, draw and readback are one piece of work on purpose:
  the D3D11 video processor used before needs several turns on the card per
  picture, and next to a game that keeps the card full (Rust without an FPS
  limit) it only managed about 33 pictures a second.
* **Enough capture buffers** (`capture/wgc.rs`, `pool_buffers`): a buffer
  comes back only when the card is done with it. With too few, Windows skips
  pictures and nothing counts them as dropped, because the recorder just sees
  no new picture. The log line "the screen moved but gave less than 5 in 6 of
  the pictures" is the sign of that.
* **Never waiting for the card** (`capture/convert.rs`): a picture is read
  back a fixed number of ticks after it was converted (`delay_ticks`: 6 up
  to 1920x1200, 3 above), with `D3D11_MAP_FLAG_DO_NOT_WAIT`. A game that
  holds the card for a few frames then costs nothing; only a picture that
  isn't there after that delay repeats the last one. The staging textures
  ask to stay in video memory when it runs over. The pacer, writer and
  audio threads run time-critical (`run_on_time`), a hardware encoder's
  ffmpeg at high priority: they do little, but must do it on time.
  `core.log` gets one line a minute while frames drop, with the longest
  waits. `tests/gpu_load.rs` measures all this.
* **Constant frame rate**: the pacer thread ticks at exactly `fps`, locked
  to the wall clock (tick *n* is at `start + n/fps`). Each tick emits the
  newest frame, or repeats the last one if the screen didn't change. If the
  pacer is ever late, it fills the missed ticks (so timestamps stay
  correct) and **logs them as dropped**. The Live tab counts only the drops
  still inside the replay window (`buffer::RecentDrops`, per second of
  video), in amber only when one second has a visible hitch (`is_hitch`: a
  picture held 100 ms or more, or a fifth of the second's frames repeated).
* **Audio sync**: every captured audio packet carries the time it was
  played (the same performance-counter clock as the video ticks), so it's
  written at exactly the matching position. When nothing plays, Windows
  delivers no audio at all; those stretches are filled with silence so the
  track stays continuous. Audio is delayed by exactly the video's delay
  (`FrameSource::latency_ticks`) so sound lines up with the picture.
* **Which apps** (when not recording the whole PC): the user's last choice
  per exe (`settings.audio.apps`, kept after the app closes), and ticked
  for an app never chosen for (`AudioSettings::app_included`; Snag's own
  window only by hand). The recorder re-checks open apps every 2 s. The
  Sound tab lists only open apps: one leaves the list as soon as its
  process exits (`win::running_exe_path`) or a minute after its last
  sound session, and comes back with the choice it was left with.
* **Separate tracks** (`settings.audio.separate_tracks`, on by default):
  the mixer keeps the microphone, the PC and each app apart (`TrackMixer`)
  and sends one 18-channel stream; ffmpeg splits it into nine AAC tracks:
  the mix ("All sound", first and default, so any player plays it), "PC
  sound", "Microphone" and six app tracks. One pipe and one input, because
  ffmpeg synchronizes inputs with each other (see "Audio goes in" below).
  **App tracks** (0.8.5): an app gets a track the first time it makes a
  sound (`audio::APP_TRACKS` = 6: five apps, the sixth "Other apps" for
  any more); a track goes to another app only after its app has been
  silent longer than the replay buffer, so a saved clip never mixes two
  apps on one track. App sound only ever comes from per-app captures
  (process loopback): subtracting an app from the device's sound doesn't
  work, because the two captures' timing differs by ~16 ms and changes
  per session. With "Whole PC", each app playing on an included device is
  captured a second time just for its own track (`extra` packets: never
  added to All/PC). The buffer logs which app held which track when
  (`Session.app_tracks`); saving a clip (`clip::stream_args`) maps only the
  tracks used in that span and names them after the app (`title` +
  `handler_name`: the app's display name, never its path). Silent tracks
  cost ~0.2 % of a core each; measured with the real pipeline, ffmpeg went
  from ~12 % to ~16 % of one core and +15 MB with all nine tracks. When the
  recorder first hears an app it saves the app's icon (`audio/icons.rs`,
  48 px PNG in `%LOCALAPPDATA%\Snag\icons`, named by a hash of the app's
  name); the editor draws the name's first letter when there's none.
  The editor recognizes such clips by the tracks' handler names
  (`audio::TRACK_NAMES` first, then app names; 0.8.0-0.8.4 clips have only
  the first three). "Clip audio" scales everything; "Advanced sound
  options" has a slider per app plus "Your voice" (`trimmer::Mix`): once an
  app's volume changes, the sound is rebuilt from the app tracks and the
  voice instead of "PC sound". Changing a volume saves **one** remixed
  track: a muted voice isn't hidden in the file, it's gone from it.
* **HEVC** (`settings.video.hevc`, off by default): the same encoder with
  its HEVC variant at 75 % of the H.264 bitrate (`encode::video_kbps`),
  tagged `hvc1` (what Apple players expect). It's only offered when a
  startup test encode works (`HardwareInfo::hevc`), and only on hardware
  encoders: software x265 costs too much CPU while gaming. Measured on an RTX 3070 Ti: equal
  quality (VMAF) needs about 90 % of the bitrate, at 75 % it loses 0.5-1.5
  points, far below what the eye can see.
* **Playback** (`trimmer/player.rs`): the CPU decodes the first picture
  (~70 ms, for stepping and scrubbing); while a clip plays, a second ffmpeg
  starts on the graphics card a second ahead and takes over frame for
  frame (less than half the CPU time). If it can't, the CPU goes on.
* **Timeline pictures** (`trimmer/filmstrip.rs`): a below-normal-priority
  worker decodes at most 40 keyframes at thumbnail size, once per opened
  clip: in one ffmpeg run up to 120 keyframes, else with one seek each, so
  an hour of video isn't read for it. Then nothing runs.
* **Waveforms** (`trimmer/waves.rs`): for clips with separate tracks, one
  below-normal-priority ffmpeg reads every sound track at 8 kHz mono, side
  by side (`amerge`), into 100 levels a second (0-255 on a decibel scale
  from -60 dB), once per opened clip. The editor draws all rows against the
  clip's loudest level, so a quiet game track still shows. Then nothing runs.
* **Keyframes**: an IDR keyframe exactly every second, no B-frames, scene-cut
  detection off. Every segment, and therefore every clip, starts on a
  clean frame.
* **Crash-safe buffer**: ffmpeg's HLS muxer writes 1-second fragmented-MP4
  segments to `%LOCALAPPDATA%\Snag\buffer`. A segment only appears under
  its final name when it's complete, so a crash can't corrupt anything
  already written. Old segments are deleted automatically.
* **Saving a clip** (`src/buffer/clip.rs`): the clip sound plays at the key
  press (the press settles what the clip holds; a failed save still beeps).
  Then wait for the segment containing the key press to finish (at most
  1 s, so the moment you pressed is included) and remux `init.mp4` +
  segments to a normal MP4, written once: up to 400 files ffmpeg reads them
  back to back itself (`concat:` protocol, which opens them all at once),
  longer clips Snag pipes to it one file at a time. The index goes into
  room reserved at the front (`-moov_size`, `index_room`: ~24 bytes per
  frame or audio packet, ~0.2 % of the clip), so there's no `+faststart`
  rewrite of the whole file. Compared with 0.8.0: half the disk writes up
  to 400 segments, a third above (where a joined temp copy was written
  first: a 10-minute clip wrote ~4 GB and could stall a PC), and 20-40 %
  faster. Any failure falls back to the old way (joined copy +
  `+faststart`). Then rename into place. It never touches the recording
  pipeline's threads. `long_clips` (`--ignored` lib test) checks 30 s to
  15 min against the old way, packet for packet.
* **Opening a clip in the editor** (`trimmer::probe`): frame times and
  keyframes come from the MP4's index (`trimmer/mp4index.rs`: ~1 MB for 10
  minutes) instead of ffprobe listing every packet (which reads the whole
  file). Plain MP4/MOV only (one video track, no fragments, at most one
  edit containing every frame); anything else goes to ffprobe as before.
  Same numbers as ffprobe (`matches_ffprobe` tests; `SNAG_INDEX_CHECK_DIR`
  checks a folder of real clips).
* **"Only one app" and hung windows**: Windows calls a window "not
  responding" when its message loop is stuck for 5 s, which games do while
  loading even though they keep drawing (Fortnite). `WgcSource` lets go of
  a window only when it is not responding *and* gave no new picture for 2 s
  (`FROZEN_AFTER`), and doesn't attach to that frozen window again until it
  responds. `tests/window_gone.rs` covers both (`busy_window_keeps_recording`).
* **Monitor switching**: the encoder size is fixed. A new capture session
  starts on the other monitor while the pacer repeats the last frame
  (about 20 ms), and a monitor (or app window) with a different aspect ratio
  is stretched to fill the clip, the way a "stretched res" game looks.
  The stream never restarts, so a clip can span a switch.

### Encoder abstraction

`encode::VideoEncoder` (`src/encode/mod.rs`) is the seam: `prime`, `encode`,
`finish`, `take_audio_sink`, plus a documented on-disk segment contract. To
replace the ffmpeg sidecar with an in-process Media Foundation or NVENC
encoder, implement that trait (ideally taking the NV12 GPU texture
directly, which also removes the readback) and change `create_encoder`.

ffmpeg details that matter (all measured; see comments in `src/encode/ffmpeg.rs`):
1. Color tags are set with a `setparams` filter. Asking for BT.709 on the
   *output* made ffmpeg insert a hidden software color conversion: 3+ CPU
   cores at 1080p60.
2. For NVENC/AMF, frames are uploaded as D3D11 textures (`hwupload`). The
   default path creates a CUDA context and doubles ffmpeg's memory (~410 MB → ~200 MB peak).
3. The encoder is "primed" before the clock starts: ffmpeg needs ~0.2 s to
   load. Without priming, the first ticks were late (5 dropped frames at startup).
4. Audio goes in as a streaming **WAV** over a named pipe, not raw PCM:
   ffmpeg's raw PCM reader works in ~85 ms chunks, and since ffmpeg pauses
   an input that runs ~100 ms ahead of the others, the *video* input kept
   stalling (measured: ~10 dropped frames/s). The WAV reader uses 11 ms packets.

### Module layout

| Module | Contents | Milestone |
|---|---|---|
| `capture/` | monitors, D3D11 device, WGC session (monitor or one window), GPU NV12 converter, screenshots, app window list (`window.rs`) | 1 capture |
| `encode/` | `VideoEncoder` trait, ffmpeg sidecar, encoder detection | 1 capture |
| `buffer/` | pacer + recorder + audio thread, frame sources, HLS playlist, clip saving | 2 buffer + clips |
| `audio/` | WASAPI loopback capture, mixing (volumes up to 200 %: boosted sources get a soft limiter, `mixer::boost`; microphone, PC sound and each app kept apart for separate tracks, `TrackMixer`; app icons, `icons.rs`), test beep source. The Sound tab's "Balance for me" (`ui/sound_tab.rs` `balanced_volumes`) asks the core (`UiToCore::MeasureSound`) to measure the microphone and each app track over the last 2 minutes of the replay buffer recorded since the volumes last changed (`buffer::clip::measure_sound`, `waves::read_rms` on a `concat:` of the buffer files, about 1 s), then sets the volumes with the editor's `waves::balance` | audio |
| `hotkeys/`, `app/` | hotkey parsing/registration, keyboard hook; core process (tray, focus hook, controller, IPC). The tray icon's menu (`app/tray_menu.rs`) is a small popup window in the colors of the user's theme, drawn in software with Direct2D/DirectWrite; the controller sends it a `MenuState` with every tray update, so it changes while it's open. Pictures of it in every theme, state and scaling: `SNAG_MENU_SHOTS=<folder> cargo test --lib tray_menu_pictures -- --ignored` | 3 hotkeys |
| `capture/preview.rs`, `ui/live_tab.rs`, `ui/preview_layer.rs` | the Live tab's preview: the core writes small pictures into shared memory, a watcher thread in the window process has the window redraw for each new one. While another app is in front, that thread paints them itself into a click-through layered window over the preview's place (`preview_layer.rs`): Windows lets the app in front use the graphics card first, so next to a game that fills the card the window's own drawing drops to 30-40 pictures a second. The window takes over again when it's in front, pointed at, or something opens over the preview | 1 capture |
| `sound.rs` | clip sound via `PlaySound` (no audio thread while idle) | 3 hotkeys |
| `trimmer/`, `ui/trimmer_tab.rs` | probe (frame times from the MP4 index, `mp4index.rs`), preview decoder, fast/precise export of an edit (pieces of one or more clips: one trimmed clip, one joined `_edit` clip via the concat demuxer with per-part `duration`/`outpoint` so video stays frame-exact at joins, or one file per piece); the clip editor, which takes the whole window (`TrimmerTab::top_bar` in `chrome::bare_title_bar`: Library, the clip's name (click to rename), the save buttons and the saving progress / result / "Overwrite original?" in place; `TrimmerTab::body`: the video (click plays, double-click goes full screen), the player row, tools (undo/redo, split, start/end here, remove, piece chips, Fast/Precise, Add clip), time marks (click or drag moves the playhead), the clip's pictures (`filmstrip.rs`; a click only selects a piece, dragging a handle trims and moves the playhead with it) and a row per sound track with the app's own icon, its volume and a waveform in the icon's color (`waves.rs`, `Mix`); "Balance sound" sets those volumes so every track that isn't muted (0 %) is about as loud as the others over the kept parts (`waves::loudness`: EBU R128-style gated loudness from the RMS levels the waveform reader already keeps, so no extra ffmpeg run; `balance`: the tracks' average, lowered by up to 6 dB when a quiet track can't be raised that far; a track more than 15 dB under the loudest counts as background and is left alone; the button then offers "Undo balance" until a slider moves); undo/redo of every change to the pieces and volumes (a slider drag is one step, `Loaded::volumes_drawn`); a full-screen player (`fullscreen_ui`: the window goes full screen, `chrome::set_fullscreen` turns off the resize edges, a seek bar over the whole edit, controls that hide while playing)). Leaving the editor parks it (`park`: paused, files released, the edit kept for Forward or reopening the same clip); opening another clip sets an unsaved edit aside (`TrimmerTab::aside`, in memory only) until its clip is opened again; closing the window or updating asks first while an edit isn't saved, a save is running or an upload is (`ui::close_question`); a save is checked before it counts (`frames_in`: ffmpeg calls a damaged clip's empty file a success); Overwrite sends the original to the Recycle Bin (`recycle_original`) | 4 trimmer |
| `library.rs`, `ui/library_tab.rs`, `ui/hover_preview.rs` | clip library (favorites, collections, upload records and the "App names" switch in `library.json`), cards (title: file name or the app it came from, click to see the other; right-click: upload to Streamable or Litterbox), thumbnails, a silent preview on the thumbnail while the mouse rests on it (`hover_preview.rs`: 3 to 6 short bits from across the clip, one ffmpeg per bit with the graphics card's decoder when there is one, the next bit started while one plays, killed when the mouse leaves), delete to the Recycle Bin (any listed video directly in the clips folder or an added folder, `library::deletable`), Uploads list (each upload keeps its own picture in `thumbs\uploads`, so it stays after the clip is deleted; for older Streamable uploads whose clip is gone it's downloaded once from Streamable's public video info, `streamable::picture`; Litterbox has none; Forget / Remove expired delete it), Streamable login | library |
| `update.rs`, `ui/about.rs` | GitHub release check, installer download + SHA-256 check, silent install; Settings → About (version, build commit from `build.rs`, links) | updates |
| `ui/whats_new.rs` | "What's new" dialog the first time the window opens after an update (built-in notes per version, `settings.ui.last_seen_version`; a fresh install marks its version as seen); also Settings → About → What's new. **Every release adds its notes at the top of `HISTORY`** (a unit test fails until the current version has some) | updates |
| `upload/` | Streamable web-flow uploader, Litterbox (its server errors, HTTP 5xx, become a plain "isn't working right now" on the Retry hover), multipart HTTP over Windows TLS, Credential Manager | uploads |
| `ui/search.rs` | the settings search (keywords and synonyms per section) | settings |
| `themes/`, `ui/appearance_tab.rs` | JSON themes, egui styling, hot reload; the theme picker in Settings → Appearance | 5 themes |
| `tune/`, `ui/quality_tab.rs` | hardware detection, presets, recommendation | 6 auto-tune |
| `config/` | settings struct, load/save (atomic, BOM-tolerant) | all |
| `verify.rs` | barcode test frames, clip verification (video + audio sync), live test-pattern window | tests |
| `ui/mod.rs`, `ui/chrome.rs` | the window: own title bar with the tabs (`chrome::title_bar`; the editor uses `bare_title_bar`), Back / Forward between the tabs and the editor (mouse side buttons or Alt+Left/Right, `Place` history; the editor pauses when you leave it), dialogs | all |
| `paths.rs`, `logging.rs`, `win.rs` | file locations, file logger, Win32 helpers | all |

### Why these choices (short)

* **Rust + windows-rs**: direct access to WGC/D3D11/WASAPI/Win32 with no runtime and no GC pauses.
* **egui** (OpenGL backend): native, small, immediate-mode. The whole UI is plain Rust code, with no markup or webview.
* **RegisterHotKey first, keyboard hook only when needed**: zero
  per-keystroke cost in the common case; the hook makes any key possible.
* **PlaySound from memory** for the clip chime: no audio stream kept open, so idle cost is zero.
* **Disk segments** instead of a RAM ring buffer: keeps memory flat (a 30 s
  buffer at 18.5 Mbps would be ~70 MB of RAM) and survives crashes.


## Known limitations

1. **Hook-only hotkeys** (keys Windows won't register, lone modifiers,
   mouse buttons) don't fire while a program running as administrator is
   focused. Settings shows a warning and offers *Restart Snag as
   administrator*.
2. **Per-app audio** needs Windows 10 version 2004 or newer; older systems
   record the whole devices those apps play on.
3. **One GPU→CPU→GPU round trip per frame**, because the encoder is a
   separate ffmpeg process (~190 MB/s of NV12 at 1080p60). An in-process
   encoder would remove it.
4. **Windows 10 and Windows 11 before 24H2** deliver captured frames at
   ~60 fps at most, so an occasional frame can repeat when a game renders
   faster.
5. **Protected content and old exclusive-fullscreen games** may capture
   black (a Windows Graphics Capture restriction). Borderless windowed works.
6. **HDR** is captured as 8-bit SDR; output is 8-bit H.264 or HEVC. Some
   sites, apps and older players can't play HEVC.
7. **AMD AMF and Intel Quick Sync** were only checked against ffmpeg's
   option list on the NVIDIA development PC. A startup test encode disables
   any encoder that fails, so they fall back rather than break (the same
   goes for their HEVC variants).
8. **Changing video settings restarts the buffer** (its contents are
   discarded; a running recording is saved first).
9. **Long recordings** are remuxed into a normal MP4 when saved: that takes
   a few seconds per GB and briefly needs twice the file's size on disk.
10. Not code-signed, so SmartScreen warns on first run.

## Ideas for later

* In-process encoder (Media Foundation or the NVENC/AMF SDKs): no readback,
  no ffmpeg process.
* AV1 and HDR capture.
* Editor: hardware-decoded preview, crop/speed/filters.
* Per-game profiles, window-only capture, auto-update, code signing.
