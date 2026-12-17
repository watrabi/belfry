# Belfry

Belfry is a live video mixer and multistreamer for churches and small
studios. It opens XSplit Broadcaster scene files, so you can keep the scenes
you already built, and sends one show to YouTube, Facebook and any other
RTMP server at the same time.

It's written in Rust and leaves all capture, decoding and encoding to
ffmpeg, which runs as a separate program. Belfry isn't affiliated with XSplit
or SplitmediaLabs.

![Belfry in split mode: preview stage, Push Live and the live stage on top; audio, sources and scene tiles underneath](docs/screenshot.png)

## What you get

- **Laid out like XSplit Broadcaster.** File, Outputs, Tools, View and Help
  menus; the audio strip and source list bottom left with XSplit's buttons
  (Add Source, Copy, Paste, Remove, Rename, Settings, up and down); scene
  tiles with live thumbnails bottom right; and a status bar with display and
  output frame rates, bitrate, dropped frames, and the CPU and memory Belfry
  uses.
- **Split mode or Classic mode,** like XSplit. In split mode the preview
  stage sits beside the live stage: build or fix the next scene while the
  congregation sees the live side, then press **Push Live** (or Ctrl+Enter).
  Click a scene tile, or use **Change Preview scene to**, to pick what comes
  next; double-click a tile to put it live at once. Cut or fade, with an
  optional swap. Classic mode has one stage, and clicking a scene puts it
  live.
- **Layered scenes.** Cameras, microphones, screens, windows (Windows only),
  video and audio files, playlists, images, slideshows, text, colour fills,
  network streams (RTMP, RTSP, HLS) and scenes inside other scenes. Drag a
  layer in the preview to move it, drag the corners to resize, arrow keys to
  nudge (Shift for 10 px), Shift while dragging turns off snapping. Each
  layer has crop, opacity, keep-aspect, show/hide and lock. Double-click a
  source, or press **Settings**, for its properties.
- **Videos start from the beginning** when their scene goes live, so
  countdowns and bumpers play from the top (turn this off in Settings).
  **Restart video** in a video's properties plays it again.
- **Blackmagic DeckLink inputs.** XSplit saves which input of a multi-input
  card (like the DeckLink Quad HDMI Recorder) each camera uses; Belfry keeps
  that and opens the same input.
- **Multistream.** One encode goes to every destination you turn on. YouTube
  and Facebook presets fill in the server (Facebook needs `rtmps://`, which
  the preset uses). Belfry tells ffmpeg to keep the other destinations going if one drops,
  and shows which one disconnected.
- **Recording.** Optionally records the same output to an `.mkv` file
  while you stream (mkv survives a crash; remux to mp4 later if needed).
- **Audio.** Per-source volume, mute and meters, a live-mix meter, and
  "always-on" microphones that are heard in every scene. **Monitor** plays
  the live mix on your headphones or speakers.
- **Screenshots** of the live output as PNG, one click.
- **Encoders:** x264 (CPU), NVIDIA NVENC, Intel Quick Sync, AMD AMF.

## Getting started

1. Download the Windows zip from the latest build (it includes `ffmpeg.exe`
   next to `belfry.exe`) and unzip it anywhere.
   On Linux, install ffmpeg from your package manager.
2. Run `belfry.exe`.
3. **File > Import XSplit presentation…** and pick your XSplit scenes file. XSplit
   keeps them in `Placements.bpres`, normally in
   `C:\ProgramData\SplitMediaLabs\XSplit\Presentation2.0\` (the dialog starts
   there when that folder exists). Copy it from the XSplit computer if Belfry
   runs on another one.
4. Belfry lists anything it couldn't bring over. Check each scene, fix
   device names in the source's **Settings** if they differ on this computer, then
   **File > Save** to keep it as a Belfry project (`.belfry.json`).
5. **Outputs > Set up outputs…**: add your YouTube and Facebook stream
   keys, pick the encoder and bitrate. Tick the ones to use in the
   **Outputs** menu.
6. **Start streaming** (top right). Stopping asks first.

To check what a scenes file imports as without opening the window:

```
belfry --check Placements.bpres
```

## What works today, and what doesn't yet

Tested on Linux in this release: importing, compositing, fades, the audio
mixer and meters, screenshots, streaming to two RTMP servers at once while
recording, and the window itself. The Windows build compiles from the same
code, but cameras, DirectShow audio and screen capture on Windows
haven't been tried on a real machine yet. Please try it on the church PC
before a Sunday.

| Feature | Status |
| --- | --- |
| XSplit scenes, positions, visibility, z-order, volume/mute | Imported |
| XSplit text (font, size, colour, outline, bold, alignment) | Imported |
| XSplit's Background source | Imported as a black fill |
| Blackmagic DeckLink inputs saved by XSplit | Opened by their saved device path on Windows; not tried on a real card yet |
| RTMP/RTSP camera feeds | Work. XSplit's delay setting is imported and applied, and can be changed under the source's Settings (Delay) |
| Cameras, microphones (DirectShow on Windows, V4L2/PulseAudio on Linux) | Works through ffmpeg |
| Screen capture | Windows (Desktop Duplication, falls back to GDI), Linux X11. Not Wayland |
| Window capture | Windows only, matched by window title |
| XSplit game capture | Imported as a window capture |
| Video, audio, playlists, images, slideshows, text, colours | Works |
| Scenes inside scenes | Works (up to 8 deep) |
| Web page (HTML) sources | Drawn as a still picture of the page, taken again every 5 seconds by the Edge or Chrome already on the PC (headless, with its own empty profile). Video on the page won't move; capture a browser window for that |
| NDI | **Not supported yet** |
| Layer rotation | Kept but **not drawn yet** |
| XSplit crop, keep-aspect and opacity | Read when present, but the attribute names are a best guess until we see a real file from your setup |
| Transitions | Cut and fade |
| Saving back to XSplit's format | Not planned; Belfry saves its own project file |

If an XSplit file imports wrongly, a copy of it (with anything private
removed) is the fastest way to get it fixed: it becomes a test in
`crates/belfry-scene/tests/fixtures/`.

## Where things are kept

- Settings, including stream keys, are in Belfry's settings file on that
  computer only (`%APPDATA%\Belfry\Belfry\config\settings.json` on Windows,
  `~/.config/belfry/settings.json` on Linux). The keys are stored as plain
  text there, like most streaming apps, so keep that account private. Keys
  are hidden in the window and removed from the log.
- Recordings and screenshots go to `Videos\Belfry` and `Pictures\Belfry` by
  default; change both in Settings.
- Projects are plain JSON you can keep anywhere.

## Building from source

You need Rust 1.95 or newer.

```
cargo build --release -p belfry
cargo test --workspace
```

On Linux you also need the ALSA and GTK development packages
(`libasound2-dev libgtk-3-dev` on Debian/Ubuntu), and ffmpeg for the
streaming test. Put `ffmpeg.exe` next to `belfry.exe` on Windows, or set its
path in Settings.

The code is in three crates:

- `belfry-scene`: the project model and the XSplit importer (no other
  dependencies, fully unit-tested).
- `belfry-engine`: the compositor, audio mixer, ffmpeg inputs and the
  multistream output, on a steady clock at the canvas frame rate.
- `belfry`: the window (egui).

## License

MIT, see `LICENSE`. The Windows zip also contains an ffmpeg build, which is
GPL; its license is included as `FFMPEG-LICENSE.txt`.
