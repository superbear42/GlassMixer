# GlassMixer

[繁體中文](README.md) | **English**

A small, translucent glass widget that sits on your desktop and lets you adjust the volume of each app live. It is a single executable with nothing to install.

<p align="center"><img src="docs/screenshot.png" width="296" alt="GlassMixer with one slider each for master volume, system sounds, Steam and Google Chrome (Chinese interface)"></p>

For Windows 11. Written in Rust, drawn with Direct2D and the compositor built into Windows.

The interface is in English or Chinese and follows your Windows display language. The screenshot shows the Chinese one.

## Controls

| Action | Result |
| --- | --- |
| Drag the title bar or an empty area | Moves the widget. It glides when released and snaps to screen edges |
| Drag or click a slider | Sets the volume |
| Mouse wheel over a slider | Fine adjustment, 2% per notch |
| Click the icon on the left | Mutes or unmutes |
| Pin | Keeps the widget above normal windows, or lets them cover it |
| Sliders icon at the top right, or right-click | Opens the settings |

The settings cover glass density, background blur, light glass, starting with Windows, and quitting.

An app appears in the list only while it is using sound, the same as in the Windows volume mixer.

## Does it get in the way of other windows?

- Normally it stays on the desktop and any window can cover it. Press Win+D to show the desktop and see it.
- When pinned, it floats above normal windows but steps aside for full-screen apps such as games and videos.
- It floats on top for the first 4 seconds after starting, so you can see where it is.
- If it is covered and you can't find it, open `GlassMixer.exe` again and it will come to the front.

## What it changes on your computer

- Settings are saved in `%APPDATA%\GlassMixer\settings.ini`.
- Only if you turn on "Start with Windows", it adds a `GlassMixer` entry under `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`. Turning it off removes the entry.
- It does not use the network and does not need administrator rights.

To remove it, turn off "Start with Windows", quit, then delete the program and the settings file above.

## Building

Install [Rust](https://rustup.rs), then run this in the project folder:

```
cargo build --release
```

The result is `target\release\GlassMixer.exe`.

## Source guide

Code comments are in Traditional Chinese.

| File | Contents |
| --- | --- |
| `src/main.rs` | Window, mouse messages, drag inertia, frame loop |
| `src/ui.rs` | Layout, spring animations, slider drawing |
| `src/gfx.rs` | Direct2D drawing and the compositor's glass blur |
| `src/audio.rs` | Core Audio: finds apps using sound, reads and sets their volume |
| `src/procinfo.rs` | App names, icons and accent colors |
| `src/settings.rs` | Settings file, starting with Windows |
| `src/lang.rs` | English and Chinese interface text |
