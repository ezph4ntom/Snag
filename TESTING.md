# Testing Snag: quick guide

Thanks for testing! This takes about 5 minutes to set up.

## 1. Install

1. **Install ffmpeg** (the video encoder Snag uses). Open *PowerShell*
   or *Terminal* and run:

   ```
   winget install Gyan.FFmpeg
   ```

2. **Download** `Snag-v….zip` from the repository's **Releases** page
   (right side of the repo page) and unzip it anywhere, e.g. your Desktop.
3. **Run** `Snag\snag.exe`.
   * Windows may show *"Windows protected your PC"* because the app isn't
     code-signed. Click **More info → Run anyway**.
   * Nothing opens except a **tray icon** (bottom-right, maybe behind the `^`
     arrow) and, the first time, a window showing what quality settings
     were picked for your PC and why.

Requirements: Windows 10 (version 1903+) or Windows 11, any GPU with up-to-date drivers.

## 2. Use it

| Do this | Result |
|---|---|
| Play a game for a minute, press **Ctrl+F10** | The last 30 seconds (video + PC sound) are saved to `Videos\Snag`, with a chime |
| Press **Ctrl+F11** | A screenshot is saved to `Pictures\Snag` |
| Left-click the tray icon | Opens the window: clips + trimmer, settings, quality, themes |
| Right-click the tray icon | Opens the menu: turn the replay buffer or a recording on and off, open the clips folder or the settings, quit |

Hotkeys can be changed in **Settings**: click a hotkey and press **any**
key or combination (Esc cancels).

## 3. Things worth testing

- [ ] Clips from a fullscreen game and a borderless-window game look right (no black, frozen or glitched frames)
- [ ] Game sound is in the clip and in sync with the picture
- [ ] With two monitors: Alt-Tab to the other monitor, then save a clip (capture should follow you)
- [ ] The trimmer: drag the handles, step frames with the arrow keys, save in *Fast* and *Precise* mode
- [ ] Rebinding a hotkey to an unusual key (a mouse-less key like Print Screen, F12, or Right Ctrl)
- [ ] A mouse side button (Mouse4/Mouse5) as a hotkey
- [ ] Clips include your voice (microphone) and Discord, even if Discord uses a different output device
- [ ] Sound tab: untick "Whole PC audio", tick only some apps, and check the next clip has only those
- [ ] Sound tab: play and talk on Discord for 2 minutes, press "Balance for me": the sliders move, the line under it says what changed, and a clip saved 2 minutes later has your voice and Discord about as loud; pressing it again right away says too little was recorded since; "Undo balance" puts the volumes back
- [ ] Trimmer: pressing Play also plays the clip's sound
- [ ] Trimmer: the full-screen button (or F) fills the screen with the clip; the controls hide while it plays and come back when you move the mouse; Esc goes back
- [ ] Trimmer: drag the Microphone slider to 0 on a clip you talk in, save it: your voice is gone, the game's sound isn't
- [ ] Trimmer: on a new clip with Discord or Spotify playing, each app has its own row with a waveform; turn one app down, save it: only that app is quieter
- [ ] Trimmer: "Balance sound" on a clip where you talk quietly over a loud game: the sliders move, and the saved clip has your voice and the game at about the same loudness; "Undo balance" puts them back; a track at 0 % stays muted
- [ ] Trimmer: change a volume, then trim: Ctrl+Z takes back the trim, then the volume
- [ ] Trimmer: with an unsaved edit, close the window: it asks first ("Keep editing" / "Close without saving"); the same while a clip is being saved
- [ ] Upload a clip, trim it and choose Overwrite: its card offers Upload again, and the Uploads list marks the old link "Older version"
- [ ] Trimmer: one click on the video plays/pauses it; clicking the clip's pictures doesn't move the playhead, clicking the time marks above them does; dragging a handle moves the video with it
- [ ] Trimmer: click the clip's name to rename it (Enter saves, Esc cancels); a name that's taken turns red
- [ ] Trimmer: the mouse's back button (or the Library button) goes back to your clips and pauses the clip; the forward button brings the edit back
- [ ] Uploads: delete a clip you uploaded to Streamable: its card in the Uploads list keeps its picture
- [ ] Recording: **Ctrl+F9** starts a recording, **Ctrl+F9** again stops and saves it (also the Live tab button)
- [ ] Settings > Recording > "Record my whole session": Snag records from the start; **Ctrl+F9** saves everything so far
- [ ] Live tab: the preview looks sharp; "Hide preview" / "Enable preview" work
- [ ] Window: drag the tab bar to another edge; maximize/snap/resize the window
- [ ] Does your game's FPS drop noticeably while Snag runs? (Try the Performance preset in the Quality tab if so.)
- [ ] Switching themes in Settings → Appearance

## 4. Send feedback

Open an **Issue** in the repository (Issues tab → New issue) and pick
*Bug report* or *Feedback*. For bugs, please attach:

1. The log files: press `Win+R`, paste `%LOCALAPPDATA%\Snag\logs`, press
   Enter, and attach `core.log` (and `ui.log` if the window misbehaved).
2. Your hardware detection: in the window's **Quality** tab, or run
   `snag.exe --detect` in a terminal and paste the output.
3. What you did, what you expected, what happened. A short clip of the problem helps a lot.

To quit Snag: right-click the tray icon → **Quit**. To uninstall:
delete the folder, plus `%APPDATA%\Snag` (settings) and
`%LOCALAPPDATA%\Snag` (logs).
