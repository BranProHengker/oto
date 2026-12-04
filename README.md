<div align="center">

<img src="./.github/readme-icon.svg" alt="Oto Logo" width="80" height="80">

<h1>Oto</h1>

<p align="center">
  A native music streaming client and local player built with Rust and GPUI.
</p>

[![License](https://img.shields.io/badge/license-GPL--3.0-blue.svg?style=flat-square)](./COPYING)
[![Rust](https://img.shields.io/badge/rust-2024_edition-orange.svg?style=flat-square)](https://www.rust-lang.org/)
[![GPUI](https://img.shields.io/badge/GUI-GPUI-purple.svg?style=flat-square)](https://github.com/zed-industries/zed)

</div>

<div align="center">
  <table>
    <tr>
      <td width="50%">
        <p align="center"><b>Fullscreen Furigana & Ruby Karaoke Sweep</b></p>
        <img alt="Oto Fullscreen Furigana Lyrics View" src="./.github/screenshots/fullscreen-furigana.jpg" />
      </td>
      <td width="50%">
        <p align="center"><b>Fullscreen Karaoke, Backing Vocals & Motion Bloom</b></p>
        <img alt="Oto Fullscreen Lyrics View" src="./.github/screenshots/fullscreen.jpg" />
      </td>
    </tr>
    <tr>
      <td width="50%">
        <p align="center"><b>Playlists Grid, Island Bar & Dual Preview (Lyrics + Queue)</b></p>
        <img alt="Oto Playlists Grid & Dual Preview" src="./.github/screenshots/albums.jpg" />
      </td>
      <td width="50%">
        <p align="center"><b>Settings, Appearance & Island Bar (Gruvbox Dark Hard)</b></p>
        <img alt="Oto Settings Appearance" src="./.github/screenshots/theme-gruvbox.jpg" />
      </td>
    </tr>
  </table>

  <details>
    <summary><b>Theme variants (click to expand)</b></summary>
    <br/>
    <table>
      <tr>
        <td width="50%">
          <p align="center"><b>Catppuccin Mocha</b></p>
          <img alt="Theme - Catppuccin Mocha" src="./.github/screenshots/theme-mocha.jpg" />
        </td>
        <td width="50%">
          <p align="center"><b>Nord</b></p>
          <img alt="Theme - Nord" src="./.github/screenshots/theme-nord.jpg" />
        </td>
      </tr>
      <tr>
        <td width="50%">
          <p align="center"><b>Rosé Pine Moon</b></p>
          <img alt="Theme - Rosé Pine Moon" src="./.github/screenshots/theme-rose-pine.jpg" />
        </td>
        <td width="50%">
          <p align="center"><b>Gruvbox Dark</b></p>
          <img alt="Theme - Gruvbox Dark" src="./.github/screenshots/theme-gruvbox.jpg" />
        </td>
      </tr>
    </table>
  </details>
</div>

> [!NOTE]
> Oto is a fork of [Sonora](https://github.com/sonorahq/sonora) with additional features and fixes on top of Sonora's engine:
> - Automix crossfading with dynamic DJ bass dip, leading silence trimming, `1.35×` volume gain headroom, and a higher default playback volume.
> - Side-by-side Queue and live Lyrics panels in the right sidebar with dynamic ordering and responsive layout.
> - Four lyrics animation presets (`Motion`, `Legacy wave`, `Boring`, `Plain`) synced to native display VSync, with continuous wave physics, held-note bloom, duet voice alignment (`{agent:v1}`, `{agent:v2}`, `{agent:both}`), proportional auto-scroll for unsynced plain lyrics, and a live preview in Settings.
> - Code style lyrics mode that turns local and streaming lyrics into syntax-highlighted TypeScript (`.ts`) or Rust (`.rs`) expressions in JetBrains Mono. It uses an offline rule-based formatter by default and supports an optional OpenAI-compatible AI rewriter (Gemini, Groq, OpenRouter, OpenAI, Ollama Local, or a custom endpoint) with SQLite caching, `Typing cursor` or `Lyrics preset` animation, `// comment` backing-vocal lanes, and a live status indicator (`AI`, `AI…`, `Cooldown`, `Offline`).
> - Word-by-word furigana sweep, dual-line `.lrc` merging, and compound-title or multi-artist fallback across lyrics providers.
> - In-panel lyrics source switcher, one-click sidecar save and overwrite (`Standard .lrc`, `Enhanced .lrc`, `Native .krc` preserving backing vocals and `v1:`/`v2:` singer tags while cleaning stale sidecars), local `.lrc` inspection in Song Details, and a built-in LRC Studio editor.
> - Playlist importer for public URLs (Spotify, YouTube Music, Apple Music, Deezer), M3U/M3U8 files, and local music folders including subfolders, alongside Smart Shuffle weighted by genre, artist, album, folder proximity, and duration.
> - Internet radio view across services with station management, `.pls`/`.m3u` import and export, pinning, and live ICY now-playing titles.
> - Global `Ctrl + Scroll` volume capture, `Ctrl + Q` quit binding, Linux StatusNotifierItem (SNI) tray integration, and Discord Rich Presence with provider badges and iTunes/Deezer artwork fallback.

## Features

- Streams from Apple Music, Spotify, YouTube Music, Deezer, Tidal, Plex, Subsonic/Navidrome, internet radio, offline local files (with batch album-artist tag editing), and `soloistd` headless playback.
- Tracks New Releases from followed artists on Spotify and Apple Music with type filters, records play history across Spotify and YouTube Music, and creates public Navidrome share links from Copy link menus.
- Uses a GPU-rendered GPUI interface with floating island or classic player bars, adaptive themes, blur/vibrancy, custom icon packs, a blurred full-size cover viewer across song, album, and artist pages, random library sorting, radio station search, and configurable keybinds.
- Handles automix crossfade, gapless playback, loudness normalization, bit-perfect WASAPI exclusive mode on Windows with sample-rate matching, a parametric equalizer, and scrobbling to Last.fm, Libre.fm, ListenBrainz, Maloja, and teal.fm (with MusicBrainz ID support and a persistent SQLite retry backlog).

## Keyboard shortcuts

| Shortcut | Action |
| :--- | :--- |
| <kbd>Space</kbd> | Play / Pause |
| <kbd>l</kbd> | Toggle Lyrics panel |
| <kbd>Ctrl</kbd> + <kbd>l</kbd> | Toggle Repeat / Loop |
| <kbd>q</kbd> | Toggle Queue panel |
| <kbd>f</kbd> | Toggle Fullscreen Lyrics & Karaoke view |
| <kbd>Shift</kbd> + <kbd>Enter</kbd> | Queue selected track in Search or Quick Search |
| <kbd>Shift</kbd> + <kbd>→</kbd> / <kbd>←</kbd> | Seek forward / backward by 5 seconds |
| <kbd>Ctrl</kbd> + <kbd>→</kbd> / <kbd>←</kbd> | Next / Previous track |
| <kbd>Ctrl</kbd> + <kbd>↑</kbd> / <kbd>↓</kbd> | Volume Up / Down (works anywhere) |
| <kbd>Ctrl</kbd> + <kbd>Scroll</kbd> | Adjust Volume with mouse wheel |
| <kbd>Ctrl</kbd> + <kbd>m</kbd> | Toggle Mute / Unmute |
| <kbd>Ctrl</kbd> + <kbd>s</kbd> / <kbd>Ctrl</kbd> + <kbd>,</kbd> | Open Settings |
| <kbd>Ctrl</kbd> + <kbd>k</kbd> | Focus Search bar |
| <kbd>Ctrl</kbd> + <kbd>q</kbd> | Quit application completely |
| <kbd>Escape</kbd> | Exit Fullscreen / Close modal dialog |

## CLI control

Oto can be controlled from scripts, keybinds, or the terminal:

```sh
# Playback
oto play "/path/to/song.flac"   # Play file immediately
oto toggle                     # Play / Pause toggle
oto next                       # Skip to next track
oto prev                       # Previous track
oto seek 1:30                  # Jump to timestamp (or +10 / -10)
oto volume 75                  # Set volume percentage

# Status inspection
oto current                    # Output current track & state as JSON
oto watch                      # Stream playback state changes live
```

## Installation

Prebuilt binaries and packages are available on the [Releases](https://github.com/BranProHengker/oto/releases/latest) page.

### Linux

#### Flatpak

Download the `.flatpak` bundle from [Releases](https://github.com/BranProHengker/oto/releases/latest) and install it:

```sh
flatpak install --user oto-*.flatpak
```

#### AppImage

Download the `.AppImage` from [Releases](https://github.com/BranProHengker/oto/releases/latest), make it executable, and run it:

```sh
chmod +x oto-*.AppImage
./oto-*.AppImage
```

#### Debian / Ubuntu (.deb)

Download the `.deb` package from [Releases](https://github.com/BranProHengker/oto/releases/latest) and install it:

```sh
sudo dpkg -i oto_*_amd64.deb
```

#### Standalone binary

Download the prebuilt executable (`oto-*-unknown-linux-gnu`) from [Releases](https://github.com/BranProHengker/oto/releases/latest) and place it in your path:

```sh
chmod +x oto-*-unknown-linux-gnu
mv oto-*-unknown-linux-gnu ~/.local/bin/oto
```

### Windows

#### Installer

Download and run [Oto-Setup.exe](https://github.com/BranProHengker/oto/releases/latest/download/Oto-Setup.exe) (x64) or [Oto-Setup-arm64.exe](https://github.com/BranProHengker/oto/releases/latest/download/Oto-Setup-arm64.exe) (ARM64) from the [latest release](https://github.com/BranProHengker/oto/releases/latest).

#### Portable

Download the `windows-msvc.exe` binary for your architecture from [Releases](https://github.com/BranProHengker/oto/releases/latest) and run it directly without installing.

### macOS

Download the `.dmg` image from [Releases](https://github.com/BranProHengker/oto/releases/latest), open it, and drag Oto to your Applications folder.

If macOS blocks the app on first launch:

```sh
xattr -dr com.apple.quarantine /Applications/Oto.app
```

## Building from source

### Prerequisites

- Rust toolchain (Edition 2024 support)
- C/C++ compiler (for Widevine CDM parsing and system bindings)
- Mold linker (recommended on Linux for faster linking)
- Sound server headers (`pipewire-alsa` or `pulseaudio-alsa`)

### Build & run

```sh
# Clone this repository
git clone https://github.com/BranProHengker/oto.git
cd oto

# Run directly
cargo run --locked --package sonora --bin oto

# Build optimized release binary
cargo build --release --locked --package sonora --bin oto
```

The built binary is written to `target/release/oto` (or `target/debug/oto`).

## Credits and upstream

Oto builds on these open-source projects:

- [Sonora](https://github.com/sonorahq/sonora): the original native streaming music player.
- [Zed](https://github.com/zed-industries/zed): creators of [GPUI](https://github.com/zed-industries/zed/tree/main/crates/gpui), the GPU rendering framework.
- [librespot](https://github.com/librespot-org/librespot): Spotify playback and metadata integration.
- [ytmusic-rs](https://github.com/sonorahq/ytmusic-rs): YouTube Music API implementation.

## License

Oto is free software licensed under the [GNU General Public License version 3 or later](COPYING).
