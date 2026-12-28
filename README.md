# LiteWall

A tiny live wallpaper app for Windows 10/11, written in Rust.

Plays a video behind your desktop icons using Windows' built-in Media Foundation
(hardware video decoding). One small exe, no extra DLLs.

## Features
- Video wallpaper behind desktop icons (MP4 recommended; MKV, MOV, WMV, WebM also work if Windows can play them)
- Auto-pauses when a game or fullscreen app is in front
- Always muted
- Tray menu: pick wallpaper, pause/resume, start with Windows
- Still images (JPG/PNG/BMP) set the normal Windows wallpaper
- Portable: settings saved in `litewall.cfg` next to the exe

## Usage
1. Run `litewall.exe`. An icon appears in the tray (near the clock, maybe under `^`).
2. Put videos in the `wallpapers` folder next to the exe.
3. Right-click the tray icon → **Wallpapers** → pick one, or **Pick a file...**

If the video is black or not showing, toggle **Compatibility mode** in the tray menu.

## Limitations
- Primary monitor only
- GIF not supported yet (convert to MP4)

## Build
Requires Rust (https://rustup.rs).

```
cargo build --release
```

The exe is at `target/release/litewall.exe`. The icon is pre-compiled in `litewall_res.o`
(regenerate with `windres litewall.rc -O coff -o litewall_res.o`).

## Author
[balbuties](https://github.com/balbuties)

## License
MIT
