<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/logo-dark.svg">
    <img src="docs/images/logo-light.svg" width="72" alt="Snag logo">
  </picture>
</p>

<h1 align="center">snag</h1>

<p align="center">
  <b>Catch the play. Keep the game smooth.</b><br>
  A small, fast clipping app for Windows: instant replays, full-session recording,<br>
  screenshots and a built-in trimmer, with hardware encoding that barely touches your FPS.
</p>

<p align="center">
  <a href="https://github.com/ezph4ntom/Snag/releases/latest"><img alt="Download for Windows" src="https://img.shields.io/badge/Download-Windows%2010%20%26%2011-d9441f?style=for-the-badge&logo=windows&logoColor=white"></a>
</p>

<p align="center">
  <a href="https://github.com/ezph4ntom/Snag/releases/latest"><img alt="Latest version" src="https://img.shields.io/github/v/release/ezph4ntom/Snag?label=version&color=1b1c1f"></a>
  <img alt="Made with Rust" src="https://img.shields.io/badge/made%20with-Rust-1b1c1f">
  <img alt="Size" src="https://img.shields.io/badge/installer-5%20MB-1b1c1f">
</p>

<p align="center">
  <img src="docs/images/live-graphite.png" width="880" alt="Snag's Live tab: live preview, sources, sound sliders and the save, screenshot and record buttons">
</p>

## What it does

**Never miss a play.** Snag quietly keeps the last 30 seconds. Press <kbd>Ctrl</kbd>+<kbd>F10</kbd> and it's saved as an MP4, without interrupting anything.

**Record whole sessions.** Start and stop a recording with <kbd>Ctrl</kbd>+<kbd>F9</kbd>, or let Snag record everything from the moment it starts and keep only what you want.

**Your sound, your way.** Game, Discord, Spotify and your microphone, mixed into every clip. Record the whole PC, or tick just the apps you want, each with its own volume (up to 200 % for a quiet mic), even when they play on different headsets or speakers. Your voice and each app are kept on their own tracks, so you can lower or mute any of them afterwards in the editor.

**Light on your PC.** Uses your graphics card's video encoder (NVIDIA, AMD or Intel) and picks the best quality your hardware handles. While you play, Snag is just a tray icon.

**All your clips in one place.** A clip library grouped by day, tagged with the game you were playing, with favorites, search, sorting and your own folders. Rename a clip right on its card.

**Share with a link.** Press **Upload** on a clip and the link is copied for you. Connect your Streamable account for links that last, or skip it and get a temporary Litterbox link.

**Edit in seconds.** A built-in clip editor with sound and a timeline that shows what's where: trim, split and cut parts out, join clips together in any order, and save one clip or each piece, with <kbd>Ctrl</kbd>+<kbd>Z</kbd> when a cut goes wrong. Watch the result full screen before you save. Cut losslessly in an instant, or frame-exact. Edited clips keep their original date.

**Any key you like.** Any key or mouse button works as a hotkey, and it works inside games.

**Make it yours.** Five themes, a tab bar you can drag to any edge, an icons-only mode, adjustable size, clips up to 15 minutes long, and a settings search that finds anything (try "mic" or "monitor").

**Updates in one click.** When a new version is out, **Update to …** appears in the title bar. Click it and Snag downloads the installer from GitHub, checks it, installs it and starts again.

## Get started

1. **[Download Snag-Setup.exe](https://github.com/ezph4ntom/Snag/releases/latest)** and run it. No administrator rights needed.
2. Keep **Install ffmpeg** ticked if it's offered (Snag uses it to encode).
3. Play. Snag lives in the tray, and the replay buffer is already running.

| To | Press |
|---|---|
| Save the last 30 seconds | <kbd>Ctrl</kbd>+<kbd>F10</kbd> |
| Screenshot | <kbd>Ctrl</kbd>+<kbd>F11</kbd> |
| Start / stop recording | <kbd>Ctrl</kbd>+<kbd>F9</kbd> |
| Open Snag | click the tray icon |

Clips land in `Videos\Snag`. Hotkeys, clip length, folders and everything else are in **Settings**.

## Themes

Daylight is the default. Prefer the dark side? Pick **Graphite**, **Forge**, **Onyx** or **Plum Neon** in **Settings → Appearance**, or [make your own](themes/README.md).

<p align="center">
  <img src="docs/images/themes-dark.png" width="880" alt="Snag in the Forge and Plum Neon themes">
</p>

## Questions

<details>
<summary><b>Windows says "Windows protected your PC"</b></summary>
<br>
Snag isn't code-signed yet, so SmartScreen doesn't know it. Click <b>More info</b>, then <b>Run anyway</b>.
</details>

<details>
<summary><b>Does it lower my FPS?</b></summary>
<br>
Barely. Video is encoded on your graphics card's dedicated encoder; Snag and its encoder together use about 1–2% CPU while recording. Auto-tune picks settings your PC handles comfortably, and you can always choose a lighter preset in <b>Quality</b>.
</details>

<details>
<summary><b>A hotkey doesn't work in one game</b></summary>
<br>
That game probably runs as administrator. Pick a key combination with Ctrl, Alt or Shift, or use <b>Settings → Hotkeys → Restart Snag as administrator</b>.
</details>

<details>
<summary><b>Clips have no sound, or are missing Discord</b></summary>
<br>
Open the <b>Sound</b> tab. "Recording now" lists everything being captured. With <i>Whole PC audio</i> on, every output is recorded; otherwise tick the apps you want.
</details>

<details>
<summary><b>Is the Streamable login safe?</b></summary>
<br>
Streamable has no official upload API, so Snag signs in the way the Streamable website does. Your password is stored in Windows Credential Manager and only ever sent to streamable.com. A password you don't use anywhere else is safest. Snag never asks for Google logins: if you signed up with Google, set a Streamable password first, or skip the login and use Litterbox links.
</details>

<details>
<summary><b>What do I need?</b></summary>
<br>
Windows 10 (October 2018 update or newer) or Windows 11, and ffmpeg, which the installer sets up for you.
</details>

## Feedback

Found a bug or have an idea? [Open an issue](https://github.com/ezph4ntom/Snag/issues/new/choose). For bugs, attaching `%LOCALAPPDATA%\Snag\logs\core.log` helps a lot.

Want to build Snag yourself or see how it works? Read [DEVELOPING.md](docs/DEVELOPING.md).
