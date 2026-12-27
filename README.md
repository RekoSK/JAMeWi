# JAMeWi

**Just Another Media Widget**

JAMeWi is a Rust media Dynamic Island for Linux Wayland, forked from JANODI and sharing ReCircles's theme, frosted glass material, Wayland background blur, and spring choreography. When playback starts over MPRIS (`org.mpris.MediaPlayer2.Player`), a circular icon at the top of the display expands into a compact media pill. It shows the artwork beside the current lyric, subtitle, or track title, with a progress bar and timer underneath.

## Install

Download the package for your system from [v1.2.1](https://github.com/RekoSK/JAMeWi/releases/tag/v1.2.1). These builds are for x86-64 Linux on Wayland with layer-shell support.

On Debian 13, enable [trixie-backports](https://backports.debian.org/Instructions/) for a recent version of `yt-dlp`, then run `sudo apt install ./linux-amd64.deb yt-dlp/trixie-backports`. The package pulls in QuickJS for YouTube captions.

On Arch Linux, run `sudo pacman -U ./jamewi-1.2.1-1-x86_64.pkg.tar.zst`.

You can also extract `linux-x86_64.tar.gz` and run `./jamewi`. The archive uses your system’s GTK 3, gtk-layer-shell, Wayland, curl, FFmpeg and a recent yt-dlp with its JavaScript components and Deno or QuickJS and glibc 2.39 or newer.

Start `jamewi` and play a track in an MPRIS player, or run `jamewi --demo` to try the controls offline.

Titles and lyrics use your installed fonts. If some characters appear as boxes, install a font that covers them. On Arch Linux, use `noto-fonts-cjk` for Chinese, Japanese and Korean, or `noto-fonts` for other scripts.

## Build and try it

On Arch Linux, the native and build packages are `gtk3`, `gtk-layer-shell`, `wayland`, `pkgconf`, and Rust 1.88 or newer (`cargo`). The required runtime tools are `curl` (online LRCLIB lyrics and remote artwork), `ffmpeg` (embedded local video subtitles and embedded lyrics tags), and `yt-dlp` with `yt-dlp-ejs` and `deno` (YouTube search, track discovery, and timed subtitle retrieval).

Run these commands from the project root on Arch Linux. The package manager installs `yt-dlp`, `yt-dlp-ejs` and Deno along with the other required dependencies.

```sh
cd packaging
makepkg -si
```

The package installs `/usr/bin/jamewi` together with `LICENSE` and `LICENSES/` under `/usr/share/licenses/jamewi/`.

You can also try the offline demo from the project root.

```sh
cargo run --locked -- --demo
```

Demo mode starts at `0:50/1:30` in an original, silent karaoke sample. The compact pill stays strictly on the lyrics and follows the syllables across verses. Hover to expand and see the track title on top, the smoothly scrolling 3-verse lyrics reel between the progress bar and transport buttons (scroll through the lyrics, or click a verse to seek to its start), or drag the progress bar to scrub. The demo works offline. Click **Next track** once from the opening track to play **Paper Boats (Plain Lyrics)**. Scroll over the verses in the expanded Island with your mouse wheel or trackpad.

## Lyrics and video captions

When lyrics or captions are available, the compact Dynamic Island pill shows only the lyrics (holding cleanly through vocal pauses without switching back to the song title). Opening the full view shows the track title on top and a 3-verse scrolling lyrics reel (previous, current, and upcoming verse) between the progress bar and transport buttons. Click the previous or upcoming verse to jump playback directly to the start of that verse. Words and syllables with timestamps light up in the reading direction as their letters rise, and held ones swell and glow. Lines without word timing light up whole, with no sweep. The other verses rest out of focus, and three dots count down longer pauses between the lines of a song. Long lines shrink to fit, and lines that are still too long pan with the voice. Reduced motion snaps cleanly between verses and uses a discrete highlight.

Scroll over the lyrics in the full view with a mouse wheel or trackpad to read ahead or back while the music plays on. Click any verse to continue from there. The lyrics follow playback again once the verse being sung is back in the middle, or when the island returns to the compact pill.

`jamewi status --json` includes the full current line in `caption` while a cue is active.

| Playing media | How JAMeWi gets the text |
| --- | --- |
| Music in an MPRIS player | Uses `curl` to look up the recording on LRCLIB using title, artist, album and duration when available. Coverage and timing detail depend on the recording. [LRCLIB API](https://lrclib.net/docs) |
| Local video | Uses the file URL supplied by the player. `ffprobe` and `ffmpeg` read embedded text tracks automatically. Language preferences and the container’s default track guide selection. A matching SRT, WebVTT or ASS/SSA subtitle beside the video also works. |
| Public YouTube video | Uses `yt-dlp` to find and fetch subtitles only. When a browser omits the video URL, JAMeWi searches by title and channel and checks the duration when available. It prefers creator captions, then tries automatic captions with word timing when available. |

When only plain untimed lyrics are available—from LRCLIB, the player's `xesam:asText` metadata, or an embedded lyrics tag on a local file—the expanded Island displays them between the progress bar and playback controls. Scroll over the lyrics with a mouse wheel or trackpad to read more.

MPRIS has no standard property for a web player's selected subtitle language, so you can cycle discovered caption languages directly inside JAMeWi's expanded view. When captions are disabled, JAMeWi skips all YouTube requests while local subtitles and `mpv` synchronization continue working independently. Image-based subtitles, including text burned into the video, require OCR and are outside the supported text formats. To log `yt-dlp` requests for debugging, start JAMeWi with `JAMEWI_YTDLP_DEBUG=1`.

## Live MPRIS mode

```sh
cargo run --locked
```

- **Auto-show / auto-hide**: Appears with the circular pop-in → X-axis pill expansion whenever any MPRIS player or `mpv` enters `Playing`, and collapses back to the circular icon before popping out when playback pauses or stops.
- **Built-in `mpv` integration**: Automatically installs a lightweight Lua IPC bridge (`~/.config/mpv/scripts/jamewi.lua`, ignoring non-`mpv` libmpv hosts like `mpvpaper`) so `mpv` works without `mpv-mpris`. Follows `mpv`'s active embedded or external subtitle track, subtitle visibility, subtitle delay (`z`/`Z`), playback speed, seeking, and live stream subtitle fallback.
- **Icon fallback chain**: Uses `mpris:artUrl` clip/album art (`file://`, `data:`, or `http(s)://`) when available, otherwise resolves the player's application icon (`DesktopEntry` / `Identity`), and falls back to a built-in vector music note glyph.
- **Hover to enlarge & media controls**: Hovering over the pill morphs it smoothly in place into the full media box with `Previous`, `Play / Pause`, and `Next` controls under the progress bar/timer.
- **Minimize to top screen edge**: Clicking the top-right minimize button in the full view tucks the Dynamic Island into a slim curved lip at the very top edge of the screen. Hovering that minimized lip expands it back to the full view, and moving the cursor away leaves it as the normal Dynamic Island pill again until minimized again. If ReIsland is rolled up too, both share one wider lip, and hovering it brings both back as pills. JAMeWi sits below the lip while only ReIsland is rolled up.
- **Side-by-side coexistence with JANODI**: Coordinates with JANODI over session D-Bus (`dev.rekosk.Jamewi` ↔ `dev.rekosk.Janodi`). When both islands are visible at once, whichever showed up first shifts smoothly to the left so both sit centered together without overlapping.
- **Shared ReCircles theme**: Reads and live-reloads `$XDG_CONFIG_HOME/reko/reko.json` (`~/.config/reko/reko.json` by default) and `~/.config/reko/themes/*.json`.
- **CLI inspection**: `jamewi status` / `jamewi status --json`, and `--no-animation` for immediate transitions and static reduced-motion rendering.

## License

JAMeWi is licensed under the [GNU General Public License, version 3.0 only](LICENSE).

Copyright © 2026 Andrej "Reko" Revák.

Third-party licenses and binary release instructions are in [LICENSES](LICENSES/README.md).
