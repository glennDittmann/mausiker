# mausiker

`mausiker` is a terminal music-library manager built with [Ratatui].

![Filtered album view with song playback](assets/filtered_album_view_song_playing.png)

## Current capabilities

- Recursively scan common audio files and read their metadata without changing them.
- Browse a library grouped by album and primary artist; expand multi-disc albums into discs and tracks.
- Show track numbers, album duration, file size, format, and release year.
- Search album titles, primary artists, and featured track artists.
- Filter tracks missing a release date, genre, or embedded cover artwork.
- Edit metadata from the terminal:
  - Album edits update the album artist, title, genre, and release date across all tracks in that album.
  - Single-disc album edits can assign disc number, disc total, and disc subtitle across the ripped disc in one save.
  - Multi-disc albums expand into separately editable disc rows; album-level edits preserve their different disc tags.
  - Track edits update the title, artist, album, genre, track number, release date, and disc metadata for that track only.
  - Release dates are validated as `YYYY`, `YYYY-MM`, or `YYYY-MM-DD` before saving.
  - Disc numbers are validated as positive whole numbers, with the disc number no greater than the disc total.
  - Track numbers are read from the audio metadata, shown in the library and track editor, and validated as positive whole numbers.
  - Edit fields have a blinking cursor; use `←` and `→` to insert, backspace, or delete text in place.
  - In the focused field, use your terminal's paste shortcut (usually `Ctrl+Shift+V` on Linux) to insert text at the cursor. Pasted line breaks and tabs become spaces.
  - Press `Ctrl+C` to copy the whole focused field. This requires a terminal and, if used, a terminal multiplexer that allow OSC 52 clipboard writes.
- Rename a selected track or all tracks in a selected album to `NN_Title.ext`, or `disc_D_NN_Title.ext` for multi-disc albums, preserving the audio-file extension and removing Android-incompatible question marks.
- Inspect the full file path for a selected track or album before renaming.
- Compare selected album or track metadata with MusicBrainz, including ranked release-group genres; press `g` in the comparison to apply only the top genre to the selected album, disc, or track.
- Play the selected album's track list continuously from a chosen track, with an animated playback indicator and scrolling now-playing title.
- Switch to a filesystem-oriented folder view, expanding top-level grouping folders into their albums and tracks.
- Exclude configured folders before scanning or reading metadata.
- Queue MP3, FLAC, WAV, and other non-M4A tracks for verified AAC/M4A conversion in a separate output library.

## Controls

| Key | Action |
| --- | --- |
| `j / ↓ · k / ↑` | Move selection |
| `Enter` | Toggle selected album, disc, or folder |
| `→ / l` | Expand selected album, disc, or folder |
| `← / h` | Collapse selected album, disc, or folder |
| `Space` | Play or stop the selected album's track list |
| `e` | Edit selected album, disc, or track metadata |
| `i` | Show selected file path(s) |
| `m` | Compare metadata and fetch MusicBrainz genres |
| `a` | Fetch and review missing album covers |
| `r` | Review and rename selected track(s) |
| `v` | Toggle album-metadata and folder views |
| `f` | Choose a track filter |
| `c` | Toggle selected track, disc, album, or folder in the M4A queue |
| `C` | Review queued conversions, then start ready tracks |
| `d` | Review verified originals before deletion |
| `Ctrl-K` | Search albums and artists |
| `?` | Open or close this help |
| `Esc` | Cancel, clear search, or quit |
| `q` | Quit |

## Repairing split multi-disc albums

If a rip appears as one album per disc, edit each album row and give both discs the same album
title and album artist. In the same dialog, set the first disc to `1` of `2` and the second to
`2` of `2`; optionally give each a distinct disc subtitle. After both saves, Mausiker groups the
tracks into one album with separately expandable disc rows. Selecting a disc row and pressing `e`
updates that disc without changing the other disc's number or subtitle.

## Playback requirement

Playback uses `ffplay`, and conversion uses `ffmpeg`; both are distributed with FFmpeg. Install FFmpeg and make sure `ffplay` and `ffmpeg` are available on your `PATH`. This works on Linux, macOS, or Windows when FFmpeg is installed.

## Excluding folders

Create a `.mausiker-exclude` file in the scanned music-library root. Add one relative or absolute folder per line; blank lines and lines beginning with `#` are ignored.

```text
# Do not include spoken-word content
Podcasts
Audiobooks
/mnt/archive/old-music
```

Excluded folders are skipped before Mausiker reads their audio metadata.

## Conversion queue

Select a track or expanded album and press `c` to queue its non-M4A tracks. Press `C` to review each proposed output and any conflicts, then confirm conversion of ready tracks to AAC at 192 kbps. Each M4A is saved beside its original file; Mausiker maps metadata and attached artwork streams, then verifies each generated file before marking it complete.

Original files are always kept after conversion. Press `d` only when you are ready to remove successfully verified originals; the app asks for an explicit `y` confirmation and verifies each output once more before deletion. Existing output files are never overwritten.

## Portable album covers

Press `f` and choose **No embedded cover** to show albums with at least one track missing embedded artwork. Expanding an album shows only the matching tracks. A local `cover.jpg` alone does not count as embedded artwork. The filter refreshes after embedding, so completed albums disappear automatically.

Select an album, disc, or track and press `a`. Mausiker first checks matching tracks in the same directory for embedded front artwork. Otherwise it uses the first `.jpg` or `.jpeg` in filename order, or the first `.png` if there is no JPEG. Extensions are case-insensitive, hidden files are ignored, and no rename is needed. If no local cover is found, Mausiker fetches a 1200-pixel front cover from [Cover Art Archive](https://musicbrainz.org/doc/Cover_Art_Archive/API) using an exact MusicBrainz album-title and artist match. No API key is needed. An online match can still be a different release edition: inspect the image and release link before confirming. Spotify and Wikipedia lookup are not implemented.

MusicBrainz requests are spaced at least 1.1 seconds apart within the running app. Temporary HTTP 429/502/503/504 responses receive at most two retries, with 2- and 4-second backoff or a longer `Retry-After` delay. A requested delay over 60 seconds or an HTTP-date stops automatic retries and is shown in the error. Persistent failures include available rate-limit diagnostics. Local cover files bypass MusicBrainz entirely.

The preview shows the artwork, source, dimensions, size per track, affected paths, and skipped files. Ghostty displays the cover inline using the Kitty graphics protocol. Terminals without a supported graphics protocol show a colored half-block preview instead. Press `y` to embed or `Esc` to cancel; use arrow keys to scroll. Mixed album tags or directories require selecting a single disc or track. Only M4A files are updated, and any existing artwork is preserved. No artwork is fetched or written during ordinary library scans.

If the preview is blank in Ghostty, check that `NO_COLOR` is unset. The Kitty protocol uses terminal colors to identify the image to display.

Covers are reduced to at most 1000 pixels on the longest edge, preserving aspect ratio without upscaling. Mausiker chooses the smallest of the source file (when no resize is needed), PNG, and quality-88 JPEG. If either side of the resulting cover is under 500 pixels, the preview warns that it may look soft when enlarged. Press `y` to embed it anyway. Inputs are limited to 8 MiB with bounded image decoding; embedded images are limited to 1 MiB.

Each track gets its own standard MP4 `covr` image, so artwork travels with individual files. Audio is not re-encoded. Before replacing a track, Mausiker writes a temporary copy in the same directory, verifies the cover, audio properties, and a SHA-256 hash of the compressed media payload, and checks that the original has not changed since preview. Each track is committed separately; the result dialog reports successes and failures. Existing partial files are never overwritten.

When `a` uses a local image, `y` also confirms deleting that source file after every listed embed succeeds. Mausiker keeps the image if any write fails or the source changed after preview. Other image files and embedded sources are not deleted. Conversion never deletes cover images.

Conversion preserves existing artwork and fills missing covers from matching sibling tracks or local cover files before output verification. It does not fetch online covers automatically; use `a` on the resulting M4As for online lookup and review.

## Run

Scan the current directory:

```sh
cargo run
```

Or scan a specific music directory:

```sh
cargo run -- /path/to/music
```

[Ratatui]: https://ratatui.rs

## License

Copyright (c) glennDittmann <glenn.dittmann@posteo.de>

This project is licensed under the MIT license ([LICENSE] or <http://opensource.org/licenses/MIT>)

[LICENSE]: ./LICENSE
