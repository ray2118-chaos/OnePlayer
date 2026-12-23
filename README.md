<div align="center">

<img src="./.github/readme-icon.svg" alt="" width="60" height="60">

<h1>OnePlayer</h1>

<p align="center">
  A feature-rich fork of <a href="https://github.com/sonorahq/sonora">Sonora</a> — a native Rust &amp; GPUI music streaming client.
</p>

[![Build](https://img.shields.io/github/actions/workflow/status/ray2118-chaos/OnePlayer/release.yml?style=flat-square&label=build)](https://github.com/ray2118-chaos/OnePlayer/actions/workflows/release.yml)
[![Release](https://img.shields.io/github/v/release/ray2118-chaos/OnePlayer?style=flat-square&label=release)](https://github.com/ray2118-chaos/OnePlayer/releases/latest)
[![License](https://img.shields.io/github/license/ray2118-chaos/OnePlayer?style=flat-square&label=license&cacheSeconds=3600)](./COPYING)

### Stream from your favorite services, download with yt-dlp, and live-display lyrics &amp; visualizers right on your Windows taskbar.
</div>

<div align="center">
    <table>
      <tr>
        <td colspan="2">
          <img width="1660" height="1030" alt="Fullscreen lyrics" src="./.github/screenshots/now-playing.png" />
        </td>
      </tr>
      <tr>
        <td width="50%">
          <img width="1660" height="1030" alt="Album view with queue" src="./.github/screenshots/album.png" />
        </td>
        <td width="50%">
          <img width="1660" height="1030" alt="Artist view with romanized lyrics" src="./.github/screenshots/artist.png" />
        </td>
      </tr>
    </table>
</div>

## What's Added in OnePlayer

- **Native Windows 10 & 11 Taskbar Mini-Player Strip**
  - Transparent `UpdateLayeredWindow` strip with UI Automation + Win32 occupancy avoidance (stays clear of Start, Task View, `Links`, centered icons, Argus Monitor, and system tray).
  - Real-time 60 FPS karaoke word/line lyrics synced directly to `playback.live_position()` with smooth slide animations and horizontal offset adjustment.
  - Toggleable **Hover track card** (cover art, track info, Prev/Play-Pause/Next, interactive seek bar, Like, Repeat, and Settings gear).
  - Toggleable **Audio Visualizer** with 4 distinct styles (`Waveform`, segmented LED `Bars` + peak caps, `Dots` LED matrix, filled `Line` ribbon), preset colors, and a **Custom `#RRGGBB` color picker** with quick swatches.
- **On-Demand `yt-dlp` Downloader Suite**
  - No bundled 160 MiB binaries — downloads & SHA-256 verifies `yt-dlp` (and optional Deno JS runtime) on demand.
  - Format selector (`M4A`, `Opus`, `MP3`, `FLAC`, `Original`), custom download folder, filename layouts, `lofty` metadata + JPEG cover art + synced LRC lyrics embedding, concurrency queue, retry, and automatic local library watcher (`notify`).
  - **Spotify Free Bridge:** Plays and downloads Spotify tracks by matching them automatically through YouTube Music + `yt-dlp` while preserving Spotify metadata, artwork, and lyrics.
- **Custom App Branding**
  - Change the **App name** and **App icon** at runtime (**Settings → General → Branding**) using built-in presets (`Sonora`, `Spotify`, `YouTube Music`, `Apple Music`, `SoundCloud`, `Vinyl`) or any custom PNG/ICO/SVG/JPEG image.
- **Windows Polish**
  - Dark/light theme-aware native system tray menu, unified library/offline refresh button, and `strip = "symbols"` release builds.

## Installation

### Windows

Download the latest `OnePlayer` Windows build from [Releases](https://github.com/ray2118-chaos/OnePlayer/releases/latest) (built automatically via GitHub Actions).

### Linux

Download the latest Linux binary from [Releases](https://github.com/ray2118-chaos/OnePlayer/releases/latest), make it executable, and run it.

### Building from source

```sh
git clone https://github.com/ray2118-chaos/OnePlayer.git
cd OnePlayer
cargo build --release --package sonora
```

> **Note:** `crates/widevine` compiles C++, so a C++ toolchain is required. On Windows, linking with `rust-lld.exe` significantly speeds up release builds.

## Updates & Source

This fork checks [ray2118-chaos/OnePlayer Releases](https://github.com/ray2118-chaos/OnePlayer/releases) for updates and links to this repository under **Settings → About**.

## Maintainers & Credits

- **OnePlayer Maintainer:** [@ray2118-chaos](https://github.com/ray2118-chaos)
- **Upstream Project:** [sonorahq/sonora](https://github.com/sonorahq/sonora) by [@nolight132](https://github.com/nolight132) and all [Sonora Contributors](https://github.com/sonorahq/sonora/graphs/contributors)
- **Built with:** [Zed / GPUI](https://github.com/zed-industries/zed), [yt-dlp](https://github.com/yt-dlp/yt-dlp), [lofty](https://github.com/Serial-ATA/lofty-rs), and [resvg](https://github.com/linebender/resvg)

## License

Copyright (C) 2026 OnePlayer & Sonora Contributors.

Released under the [GNU General Public License version 3 or later](COPYING).
This is an unofficial client. See [`docs/THIRD-PARTY.md`](docs/THIRD-PARTY.md) for bundled dependencies and icon packs.
