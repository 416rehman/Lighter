Lighter @VERSION@ for macOS (Apple silicon and Intel)
=====================================================

Lighter makes files smaller on your Mac: images, documents, video, audio and more, compressed
locally. This folder is the command-line version for macOS @MINIMUM_SYSTEM_VERSION@ or later. The app, with
its window, drag and drop and the Services menu, is Lighter-@VERSION@-universal.dmg on the
release page:

  @RELEASE_URL@


Download and extract
--------------------

Lighter is published without an Apple developer account, so these programs are not notarized,
and macOS refuses to run them when the download carries the quarantine mark that web browsers
add. Use one of these:

  - Download with curl, which adds no quarantine mark:

      curl -LO @DOWNLOAD_URL@

  - Or, after downloading with a browser, remove the mark before extracting:

      xattr -d com.apple.quarantine @ARCHIVE@

Then extract it:

  tar -xf @ARCHIVE@

If macOS still says a program "cannot be opened" after you extracted it, remove the mark from the
extracted folder:

  xattr -dr com.apple.quarantine @FOLDER@


Use
---

  cd @FOLDER@
  ./lighter photo.jpg report.pdf ~/Movies      compress files and folders
  ./lighter undo                               put the originals of the last batch back
  ./lighter --help                             every option and command

Keep the folder together. The CLI runs lighter-app headlessly for SVG and WebAssembly codecs.
It also uses both workers and tools/. To run it as plain `lighter`, link it into a folder on
your PATH:

  sudo ln -s "$PWD/lighter" /usr/local/bin/lighter


Finder
------

  ./lighter shell install      adds Make Lighter to Finder's Quick Actions (right-click a file)
  ./lighter shell status       shows what is installed
  ./lighter shell uninstall    removes it again


Update
------

  ./lighter update             shows where the next version is and how to install it

Lighter never connects to the internet by itself. To update, extract the new version and remove
this folder.


Uninstall
---------

  ./lighter shell uninstall
  sudo rm /usr/local/bin/lighter        (only if you created the link above)

then delete this folder. Settings, history and plugins are in
~/Library/Application Support/Lighter and ~/Library/Caches/Lighter; delete those too to remove
every trace.


Licences
--------

Lighter is licensed under the MIT License or the Apache License 2.0, at your option
(LICENSE-MIT, LICENSE-APACHE). lighter-worker-gpl is licensed under the GNU General Public
License version 3 or later. The bundled programs in tools/ and the other third-party software are
listed, with their licences, in THIRD_PARTY_NOTICES.txt and the licenses folder.

Source code, issues and documentation: @REPOSITORY@
