# Lighter User Manual

Detailed desktop, format conversion, PDF page tools, clipboard, CLI, and server usage reference. For installation see [INSTALL.md](INSTALL.md).

## First batch

1. Select **Browse**, drop files or folders, or paste with **Ctrl+V**. Once files are on screen, use the folder with a **+** beside the gear to add more. **Ctrl+O** works throughout the app. On macOS, use Command in place of Ctrl.
2. Lighter starts compressing new files automatically. To choose settings first, turn off **Auto start** under the gear’s **Output** tab before adding files. Select a file, change its settings, then save. The toolbar’s **Start** button applies pending edits and runs all waiting files.
3. Use **Compress**, **Convert**, **Resize**, **Trim**, or **Pages** in any order. A dot marks edited tabs. The title shows **Unsaved changes** when you edit a single waiting, stopped, or completed file. Hover over the main button or focus it with Tab for a summary. **Apply** runs pending edits together. **Discard** drops them. The gear changes defaults for future files.
4. The file panel shows **Ready**, progress, **Saved**, or **Done · Unchanged**. A saved copy has a name, size, and change in bytes. **Open result** opens it outside Lighter. The folder icon reveals it in your file manager. **Ctrl+Enter** opens the result and **Ctrl+Shift+C** copies its path.

### Make another version

- To convert a clip to MP4 and then GIF, keep the original clip selected. Choose **Convert → MP4**, save, then choose **GIF** and save again. **Beside original** keeps both files. **Save another** numbers repeated names, such as `clip.lighter (2).gif`. If you reopen `clip.lighter.mp4` from disk and convert it to a GIF, Lighter names the copy `clip.lighter.gif` when available.
- To edit the exported file itself, click its name or the **+** next to it. The copy opens in Lighter, ready for your next edit. For exported pages, one click selects the whole set. For a batch, select the files and click **+** beside the result count. No automatic conversion starts.
- Click **Output** to switch to **Overwrite original** where available. Exports that require a separate file show **New copy**. **Undo** (**Ctrl+Z** or `lighter undo`) can restore an overwritten original while it remains in the Recycle Bin or Trash. For multiple exports of the same source, undo affects the latest set and leaves earlier copies in place.
- Hold **Space** on a visual result for the split comparison and SSIMULACRA2 score. Drag finished results to another folder or open **…** for more file actions.

**Intensity** controls the tradeoff between quality and file size. **Balanced** is the default. **Aggressive** favors smaller files. For lossless compression, choose **Lossless** and leave **Max size** off. **Max size** accepts a fixed target like `2 MB` or a whole percentage from `1%` to `100%`. For example, `60%` targets 6 MB for a 10 MB file and 3 MB for a 5 MB file. Results can exceed the target. Some formats can lower quality or downscale images to try to meet that target even with Lossless selected. Review metadata settings separately.

Hover a setting or focus it with the keyboard to see what it changes. In SVG files, **Precision** controls coordinate rounding. Higher values keep more detail. **Paths** controls whether Lighter can remove redundant points from the lines and curves. Hover a failed file for the full error and click the red error text in the file panel to copy it.

## Choosing a format

Open the gear and choose **About → File types** to see the 136 built-in input extensions available on this computer. For output choices, select a file and open **Convert**. Keep **Beside original** when changing formats. A converted file can be larger than its source.

| Selected file | What you can do |
| --- | --- |
| Raster image | Choose JPEG, PNG, WebP, AVIF, JPEG XL, or GIF. JPEG fills transparent areas with white. GIF supports up to 256 colors per frame. Use Balanced or Aggressive for lossy conversion. |
| Animated GIF | Use **Trim** to select a time range within each loop. **Resize** scales or crops every frame. Choose **Keep** for GIF or convert to animated WebP or PNG. |
| SVG or SVGZ | Render a PNG, GIF, or PDF at the original dimensions or use **Resize** to scale or crop it. |
| Video | Choose MP4, MOV, MKV, WebM, AVI, or a silent looping GIF. WebM uses AV1 and AVI uses H.264. Select **Mute** to drop audio, or choose MP3, WAV, or FLAC to save only the first audio track. **Trim** also applies to extraction. |
| Audio | Choose Opus, AAC, FLAC, MP3, or WAV. Converting a lossy recording to WAV or FLAC cannot restore lost detail. |
| Font | Choose WOFF2, WOFF, or **Desktop**. Desktop restores the appropriate TTF or OTF container for the font. |
| PDF, Word DOCX, OpenDocument ODT, or UTF-8 TXT | Select a destination in **Convert** and save the copy. Text conversion preserves body text and explicit page breaks. To keep a PDF page’s appearance, export it as a PDF, PNG, or JPEG. |

Formats with only optimization tools, including ZIP archives, JSON, and XML, keep their own format. Document conversion reads up to 128 MiB of input, 8 MiB of extracted text, and 4,096 pages. PDF export requires characters supported by the bundled Inter font.

## Working with PDF pages

Open a PDF on disk. **Pages** and **Convert** share the same page selection. Type a number such as `2`, a range such as `1, 3-5`, or leave it blank for every page. Lighter previews the first page in the selection when a renderer is available.

- **Keep one page as PDF.** Leave the format at **PDF**, select **Extract**, enter `1`, and click **Save PDF**. Compression applies to the one-page document.
- **Make a compressed JPEG.** Enter `2`, choose **Convert → JPEG**, and set **Intensity**, **DPI**, and an optional **Max size** in **Compress**. Click **Save JPEG**. Only page 2 is rendered and compressed. A size target applies to each image and can reduce the final dimensions. Use **PNG** for lossless output.

For multiple pages, choose how to assemble the selection.

- **Extract** saves the selection in the order you entered it.
- **Split** creates one PDF per comma-separated range. A blank selection creates one file per page.
- **Combine** lets you **Add PDFs**, use **Previous** and **Next** to select pages from each, and change their order with **Move up** and **Move down**. Check the combined page count before saving.

JPEG and PNG create one image per selected page. PDF page tools preserve page appearance, though forms, signatures, and bookmarks may be omitted. Unlock protected PDFs first. Page exports go to the configured output folder or beside the PDF, with a number added if the name is taken.

## Pasting on the desktop

- **Paths** enter the batch like a drop. Paste one local file or folder path per line. Quotes from Explorer's **Copy as path** are fine.
- **Copied files and screenshots** are compressed in memory. Lighter puts the results on the clipboard so you can paste them into another app. The source files stay intact.
- **SVG, XML, JSON, and JSON Lines** can be pasted as text. When compression saves space, paste the smaller text into your editor. Copying something else during compression keeps your newer clipboard contents.

## Working with a desktop batch

Use the controls beside the gear for the entire batch. Click a file for controls that affect just that file. Hover or tab to a control for help.

- **Pause** holds queued files and interrupts active work. **Resume** starts interrupted files over from their originals. Completed files keep their results.
- **Stop** cancels unfinished work and leaves the files in view. **Clear** also removes them from the view. Both leave originals and saved results on disk.
- **Inherit** clears the selected file’s custom settings. Apply the change to use the batch settings again.

The moving dots indicate activity even when the percentage holds steady. For a single long job, the title bar also shows elapsed time. Windows desktop file sizes follow Explorer. In **Max size**, `1 MB` still means 1,000,000 bytes and `1 MiB` means 1,048,576 bytes.

## Resizing and trimming

- For a photo, animation, or video, open **Resize** and pick **480p**, **720p**, **1080p**, **1440p**, **4K**, **Square**, or **Portrait**. Click a number to replace it, or drag horizontally. The preview reports the expected dimensions. Video dimensions round to even pixels when resizing.
- **Percent** scales both sides. **Fit** keeps the whole frame inside the box. **Crop** trims the edges around the center to fill the box. Shading shows which edges will be removed. Square and Portrait choose Crop. **Smaller only** prevents enlargement. Switch it off if a small source needs to fill a larger size.
- To make a silent GIF, select **Convert → GIF**. Use **Trim** for clips over 10 minutes. With Resize off, Balanced fits the long edge within 640 pixels and Aggressive within 480. Short clips use up to 20 or 12.5 frames per second respectively. Longer clips use fewer frames per second.
- Keep the file selected after saving a GIF to see it play. Editing the crop or trim brings back the source. With reduced motion enabled, Lighter shows the first frame. If an external viewer shows a still image, open the GIF in a web browser to check its animation.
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
