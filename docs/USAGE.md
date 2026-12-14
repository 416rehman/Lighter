# Lighter User Manual

Detailed desktop, format conversion, PDF page tools, clipboard, CLI, and server usage reference. For installation see [INSTALL.md](INSTALL.md).

## First batch

1. Select **Browse** (`Ctrl+O`), drop files or folders onto the window, or paste with `Ctrl+V`. On macOS use Command instead of Ctrl. The default **Beside** output writes a smaller copy such as `photo.lighter.jpg`. If compression cannot save space, Lighter keeps the original.
2. Select a file to see its name, type, original size, result size, and savings. **Open result** opens the saved copy. The folder icon selects it in Explorer on Windows (or reveals it in your file manager). Open **…** to copy its path or work with the original. If the file is unchanged, the actions refer to that one file. After **Overwrite**, use **Undo** (`Ctrl+Z` / `lighter undo`) to restore the original. **Ctrl+Enter** opens the result and **Ctrl+Shift+C** copies its path (use Command on macOS).
3. Select a file to see the tools for its type. Click **Output** to switch between **Beside original** and **Overwrite original**. Type a value or drag it horizontally. **Recompress**, **Convert**, and **Apply all** run pending settings together. **Discard** drops pending edits. The gear opens global defaults, which save automatically for future files.
4. Hold **Space** on a visual result to compare it with the original using the split loupe and SSIMULACRA2 score. Drag finished results to another folder. With **Overwrite**, keep originals in the Recycle Bin or Trash until you are satisfied.

**Intensity** controls the tradeoff between quality and file size. **Balanced** is the default. **Aggressive** favors smaller files. For lossless compression, choose **Lossless** and leave **Max size** off. **Max size** accepts a fixed target like `2 MB` or a whole percentage from `1%` to `100%`. For example, `60%` targets 6 MB for a 10 MB file and 3 MB for a 5 MB file. Results can exceed the target. Some formats can lower quality or downscale images to try to meet that target even with Lossless selected. Review metadata settings separately.

Hover a setting or focus it with the keyboard to see what it changes. In SVG files, **Precision** controls coordinate rounding. Higher values keep more detail. **Paths** controls whether Lighter can remove redundant points from the lines and curves. Hover a failed file for the full error and click the red error text in the file panel to copy it.

## Choosing a format

Open the gear and choose **About → File types** to see the 136 built-in input extensions available on this computer. For output choices, select a file and open **Convert**. Keep **Beside original** when changing formats. A converted file can be larger than its source.

| Selected file | What you can do |
| --- | --- |
| Raster image | Choose JPEG, PNG, WebP, AVIF, JPEG XL, or GIF. JPEG fills transparent areas with white. GIF supports up to 256 colors per frame. Use Balanced or Aggressive for lossy conversion. |
| Animated GIF | Use **Trim** to select a time range within each loop. **Resize** scales or crops every frame. Choose **Keep** for GIF or convert to animated WebP or PNG. |
| SVG or SVGZ | Render a still PNG or GIF at the original dimensions or use **Resize** to scale or crop it. |
| Video | Choose MP4, MOV, MKV, WebM, AVI, or a silent looping GIF. WebM uses AV1 and AVI uses H.264. Select **Mute** to drop audio, or choose MP3, WAV, or FLAC to save only the first audio track. **Trim** also applies to extraction. |
| Audio | Choose Opus, AAC, FLAC, MP3, or WAV. Converting a lossy recording to WAV or FLAC cannot restore lost detail. |
| Font | Choose WOFF2, WOFF, or **Desktop**. Desktop restores the appropriate TTF or OTF container for the font. |
| PDF, Word DOCX, OpenDocument ODT, or UTF-8 TXT | Choose one of the other three formats and click **Convert a copy**. This desktop tool reflows body text and explicit page breaks. Layout, tables, images, scans without selectable text, and legacy Word DOC are outside its scope. |

Formats with only optimization tools, including ZIP archives, JSON, and XML, keep their own format. Document conversion reads up to 128 MiB of input, 8 MiB of extracted text, and 4,096 pages. PDF export requires characters supported by the bundled Inter font.

## Working with PDF pages

Select a PDF on disk and open **Pages**. Enter a selection such as `1, 3-5` or leave the field blank for every page. The count updates before you save.

- **Extract** saves the selection in the order you entered it.
- **Split** creates one PDF per comma-separated range. A blank selection creates one file per page.
- **Combine** lets you **Add PDFs**, use **Previous** and **Next** to select pages from each, and change their order with **Move up** and **Move down**. Check the combined page count before saving.

Page tools preserve the appearance of the selected pages. Forms, signatures, and bookmarks may be omitted. Unlock protected PDFs first. Document tools always create new files beside the selected original, adding a number if the name is taken.

## Pasting on the desktop

- **Paths** enter the batch like a drop. Paste one local file or folder path per line. Quotes from Explorer's **Copy as path** are fine.
- **Copied files and screenshots** are compressed in memory. Lighter puts the results on the clipboard so you can paste them into another app. The source files stay intact.
- **SVG, XML, JSON, and JSON Lines** can be pasted as text. When compression saves space, paste the smaller text into your editor. Copying something else during compression keeps your newer clipboard contents.

## Working with a desktop batch

Use the controls beside the gear for the entire batch. Click a file for controls that affect just that file. Hover or tab to a control for help.

- **Pause** holds queued files and interrupts active work. **Resume** starts interrupted files over from their originals. Completed files keep their results.
- **Stop** cancels unfinished work and leaves the files in view. **Clear** also removes them from the view. Both leave originals and saved results on disk.
- **Inherit** clears the selected file's custom settings. Choose **Recompress** to use the batch settings again.

The moving dots indicate activity even when the percentage holds steady. For a single long job, the title bar also shows elapsed time. Windows desktop file sizes follow Explorer. In **Max size**, `1 MB` still means 1,000,000 bytes and `1 MiB` means 1,048,576 bytes.

## Resizing and trimming

- To make a GIF from a video, select **Convert → GIF**, then select up to 30 seconds under **Trim**. Choose **Beside original**. Balanced limits the long edge to 640 pixels and the frame rate to 20 fps. Aggressive uses up to 480 pixels and 12.5 fps. A clip shorter than the limit needs no trim.
- For raster images, **Percent** scales both dimensions. **Fit** keeps the full image within a pixel box. **Crop** fills the box by trimming the edges around the center. **Smaller only** caps scaling at 100%. For small originals, Crop keeps the requested proportions and returns a smaller image.
- In **Trim**, drag the handles to choose a range or type positions in seconds or as timecodes such as `02:05.0`. An end value of `0` keeps the rest of the file. Click the timeline to seek. For videos, **Play** shows a silent preview in the selected tile. **Reset trim** restores the full length. Video trimming requires re-encoding and omits timed subtitles. Use Balanced or Aggressive and Audio Auto.
- Resize and trim are off by default. Lighter keeps an explicitly edited result even if encoding it adds bytes. Use Beside to review the edit before replacing an original.

## File manager integration

- **Windows**: The MSI sets up Explorer automatically. Right-click a supported file or folder to find **Make Lighter**. With the Shell submenu enabled, look under **Lighter**. If Windows 11 blocks the main-menu registration, use **Show more options**. The portable ZIP leaves Explorer unchanged.
- **macOS**: Drop files onto the Dock icon or use **Finder → Services → Make Lighter**.
- **Linux**: Nautilus, Dolphin, Nemo, Thunar, PCManFM-Qt, and elementary Files expose **Make Lighter**. Run `lighter shell status` or `lighter shell install` in your desktop session if needed.

On any desktop installation (outside the Windows portable ZIP), open **Settings → Shell → Context menu** to turn the right-click entry on or off anytime.

## Terminal & local web server

```sh
lighter photo.jpg report.pdf
lighter photos/ --max-size 1MB --format webp --json --fail-on-error
lighter portrait.png --format jpeg
lighter clip.mp4 --format avi
lighter clip.mp4 --format gif --video.trim-start 2 --video.trim-end 5
lighter loop.gif --gif.trim-start 0.15 --gif.trim-end 1.85
lighter interview.mp4 --format mp3
lighter demo.mp4 --video.audio mute
lighter videos/ --max-size 60%
lighter watch incoming/
lighter config path
lighter shell status
lighter serve --bind 127.0.0.1:8080
```

Open `http://127.0.0.1:8080/` while `lighter serve` runs and stop it with `Ctrl+C`. The server accepts multipart uploads at `POST /api/v1/compress`. See the [server contract](ARCHITECTURE.md) and [web client README](../crates/lighter-server/web/README.md).

`lighter --help` lists codec-specific flags. `lighter completions powershell`, `bash`, `zsh`, and `fish` generate shell completions. `lighter undo` undoes the most recent recorded batch. `lighter update` prints the appropriate download instructions offline.

## Related documentation

- [Installation guide](INSTALL.md)
- [Deployment for managed computers](ENTERPRISE.md)
- [Engine and platform architecture](ARCHITECTURE.md)
- [Design and responsive layout](DESIGN.md)
- [WebAssembly codec plugins](../plugins/README.md)
- [Distribution targets and verification](DISTRIBUTION.md)
- [Building and releasing](RELEASING.md)
