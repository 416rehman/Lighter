# Conversion fixtures

`cargo xtask verify-install` converts these four files with the installed `lighter` (step V2,
docs/DISTRIBUTION.md §4) and fails unless each one comes out smaller and still a complete file of
its format. Each is synthetic, encoded wastefully on purpose, and under 64 KB
(docs/ARCHITECTURE.md §0).

| File | What it is | Made with |
|---|---|---|
| `photo.png` | 160×120 `testsrc2` frame, RGB, deflate level 0 (stored) | `ffmpeg -f lavfi -i "testsrc2=size=160x120:rate=1" -frames:v 1 -pix_fmt rgb24 -compression_level 0 photo.png` |
| `photo.jpg` | 320×240 `testsrc2` frame, quality scale 1, default Huffman tables | `ffmpeg -f lavfi -i "testsrc2=size=320x240:rate=1" -frames:v 1 -q:v 1 -huffman default photo.jpg` |
| `clip.mp4` | 1 s of 160×120 `testsrc2` at 24 fps, H.264 ultrafast CRF 16, no audio | `ffmpeg -f lavfi -i "testsrc2=size=160x120:rate=24" -t 1 -c:v libx264 -preset ultrafast -crf 16 -pix_fmt yuv420p -movflags +faststart -map_metadata -1 -fflags +bitexact -flags:v +bitexact clip.mp4` |
| `document.pdf` | one A4 page of Helvetica text and filled rectangles, uncompressed content stream | a hand-written PDF normalised by `qpdf --stream-data=uncompress --object-streams=disable --deterministic-id raw.pdf document.pdf` |

ffmpeg was the bundled FFmpeg 8.1 build and qpdf was 12.4.3. Regenerating them gives different
bytes; any replacement must still be smaller than 64 KB and something Lighter compresses, which
`cargo test -p xtask` (sizes and formats) and `verify-install` (compression) check.
