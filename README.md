# Kuro (Desktop)

Lightweight native Windows music player built with **Rust** (`eframe`/`egui`), **mpv**, and **yt-dlp**.  
Brutalist monochrome UI with real-time FFT audio visualization, DSP effects, offline downloads, and Wi-Fi library sync with Kuro Android.

## Features
- **YouTube & SoundCloud** search, playlists, profile subscriptions & releases, and continuous anchored radio
- **Native DSP audio FX** via `mpv` + `libavfilter` (loudness normalization, reverb, lo-fi filter, tape pitch/speed presets, bass/EQ)
- **Real-time 1024-pt FFT visualizer** & multi-band harmonic wave
- **Offline downloads** & local audio library support
- **Library search** across Liked, Playlists, Downloads, and Profiles
- **Wi-Fi sync** with Kuro Android (`MERGE` / `REPLACE` modes)
- **Banned tracks manager** & automatic removal from queues/radio
- **Built-in `yt-dlp` updater** in `Settings → OTHER` (auto-check via GitHub releases redirect)

## Build
Requires Rust (stable, `x86_64-pc-windows-gnullvm` or `x86_64-pc-windows-msvc`).

```powershell
cargo build --release --bin kuro
```

Place `mpv.exe`, `yt-dlp.exe`, and `deno.exe` (or `node.exe`) into `bin/` next to `kuro.exe` — or let Kuro download them automatically on first launch.

## Releases
Prebuilt portable archives (`Kuro-portable.zip`) and Android APKs are published under **GitHub Releases** — not committed to this repository.
