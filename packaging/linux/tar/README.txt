Lighter for Linux
=================

Version @VERSION@, @ARCH@.

Lighter makes images, videos, documents and audio smaller. It runs locally and includes
FFmpeg and qpdf for offline conversions. This build needs @ARCH@ Linux with glibc 2.28 or
later. The desktop app also needs a graphical session and working graphics drivers.
X11 sessions need libxkbcommon-x11 (libxkbcommon-x11-0 on Debian and Ubuntu).

Set up
------

1. Move this folder wherever you keep programs, for example ~/Applications or /opt.
2. From this folder, add Make Lighter to your file manager and Lighter to your app menu.

     ./lighter shell install

   This writes entries for your account only (no root needed) for GNOME Files, Dolphin,
   Nemo, Thunar, PCManFM-Qt and elementary Files, plus the app menu entry and icons, all
   pointing at this folder. Run it again after moving the folder.
3. If ~/.local/bin is on your PATH, add a link there to use Lighter from any terminal.

     mkdir -p ~/.local/bin
     ln -s "$PWD/lighter" ~/.local/bin/lighter

Use
---

  lighter photo.jpg video.mp4 report.pdf    shrink files from a terminal
  lighter --help                            every option
  ./lighter-app                             the desktop app (also in your app menu)
  lighter serve                             the web interface on http://127.0.0.1:8080

Update
------

Run ./lighter update to find the release page. Extract the new version into its own
folder, run ./lighter shell install there and update any links you made in step 3.
Test the new copy before deleting the old one.

Remove
------

Run ./lighter shell uninstall from this folder. Remove any links you made in step 3,
then delete the extracted lighter-@VERSION@-linux-@ARCH@ folder. The default locations
for settings, history and cache are ~/.config/lighter, ~/.local/share/lighter and
~/.cache/lighter. These folders stay in place across updates and removals.

What is here
------------

  lighter, lighter-app                the command line tool and the desktop app
  lighter-worker, lighter-worker-gpl  the sandboxed conversion workers
  tools/                              FFmpeg, ffprobe and qpdf, with their licences
  libnautilus-lighter.so              the GNOME Files extension (system packages only;
                                      `shell install` adds a Scripts entry instead)
  share/                              desktop entry, AppStream metadata, icons and file
                                      manager entries, as the .deb and .rpm install them
  LICENSE-MIT, LICENSE-APACHE         Lighter's licence (either one)
  THIRD_PARTY_NOTICES.txt, licenses/  everything else this folder contains, and where its
                                      source is
  sbom/                               CycloneDX software bills of materials

Source and issues are available at @HOMEPAGE@
