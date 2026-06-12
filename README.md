# lynxprobe

**Fast Rust media inspector — ffprobe-speed codec/HDR/Dolby Vision analysis and subtitle extraction in one binary.**

```bash
lynxprobe info  movie.mkv          # full media info: video, audio, HDR format, Dolby Vision profile & BL-compat
lynxprobe list  movie.mkv --json   # all subtitle tracks (codec, language, forced/SDH flags)
lynxprobe extract movie.mkv -t 2 -o out.srt
```

## Why

- **Fast**: native Matroska/MP4 parsing — answers in milliseconds where `ffprobe` spawns and scans
- **Dolby Vision native**: reports DV profile (5/7/8), base-layer compatibility, and whether a file needs P7→P8.1 conversion for broad device support
- **One static binary**: no Python, no ffmpeg dependency for inspection
- Battle-tested as the analysis engine of [Cinelynx](https://github.com/Mx4flav0r) — verifying every download's real codec instead of trusting release names

## Install

```bash
cargo install --path .
```

## Roadmap

- `dv-convert`: native P7→P8.1 BL-compatible RPU conversion (libdovi)
