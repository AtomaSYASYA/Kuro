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

## Troubleshooting

### YouTube playback fails (`No player URL`, `Sign in to confirm`, `nsig`, `HTTP 403`)
- Update `yt-dlp` inside Kuro: **`Settings → OTHER → YT-DLP UPDATER → UPDATE NOW`**.
- If YouTube blocks your IP/VPN with `LOGIN_REQUIRED`, sign in to YouTube in your browser and select that browser in **`Settings → NETWORK → Cookies`** (or configure a proxy).
- On Android, make sure cookies are logged in via the in-app YouTube login in Settings if your IP requires auth.

### `yt-dlp` update check fails
- Kuro checks `https://github.com/yt-dlp/yt-dlp/releases/latest` via HTTP redirect to avoid GitHub API rate limits.
- If it still fails, check your proxy/firewall settings under **`Settings → NETWORK`**, or download `yt-dlp.exe` manually into `bin/`.

### Wi-Fi Sync doesn't connect
- Make sure both PC and phone are on the **same local Wi-Fi network**.
- Check Windows Firewall and allow inbound connections for `kuro.exe` on Private networks.
- Prefer **`MERGE (RECOMMENDED)`** mode unless you specifically want to overwrite the entire library.

### SoundCloud track fails to play
- Kuro automatically offers a fallback search/prompt on timeout or error (20s countdown on YouTube failures).
- Try updating `yt-dlp` in **`Settings → OTHER`** or toggling your proxy if your region blocks SoundCloud.

### Visualizer doesn't react
- Check that **`VISUALIZER`** is enabled in **`Settings → APPEARANCE`**.
- On Android, grant the microphone (`RECORD_AUDIO`) permission when enabling the visualizer — Android's `Visualizer` API requires it to capture audio output.

### Android playback stalls with the screen off
- Disable aggressive battery optimization / background restrictions for **Kuro** in your phone's system settings (especially on HiOS / MIUI / OneUI).
- Kuro holds `PARTIAL_WAKE_LOCK` + `WifiLock` while playing, resolving, or loading radio, and releases them automatically when paused.

### Nuclear reset (broken tools or corrupt cache)
- **PC**: Close Kuro, delete `bin/` and let Kuro re-download fresh `mpv.exe`, `yt-dlp.exe`, and `deno.exe` on launch. Your library stays safe in `data/library.json`.
- **Android**: Clear app cache (not app data!) in system settings, or remove & re-download any broken offline track inside `Library → DOWNLOADS`.

