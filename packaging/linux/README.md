# Linux desktop integration

Everything under `share/` installs as is into `$prefix/share/` (`/usr/share` for distribution
packages, `~/.local/share` for a per-user install). The Nautilus extension is built from
`crates/lighter-shell-nautilus`. The `lighter shell install` command merges the Thunar action
for the current user. In the table, `$id` stands for `io.github.lighter_app.lighter`.

| File | Installed as | Used by |
| --- | --- | --- |
| `libnautilus_lighter.so` (build output) | `$libdir/nautilus/extensions-4/libnautilus-lighter.so` | GNOME Files 43 and later |
| | `$libdir/nautilus/extensions-3.0/libnautilus-lighter.so` | GNOME Files 3.x – 42 |
| `share/applications/$id.desktop` | `$prefix/share/applications/` | app menus, Open With, dock grouping |
| `share/metainfo/$id.metainfo.xml` | `$prefix/share/metainfo/` | software centres (AppStream) |
| `share/icons/hicolor/scalable/apps/$id.svg` | `$prefix/share/icons/hicolor/scalable/apps/` | app icon, Dolphin and Thunar entries |
| `share/icons/hicolor/symbolic/apps/$id-symbolic.svg` | `$prefix/share/icons/hicolor/symbolic/apps/` | Nautilus and Nemo entries |
| `share/kio/servicemenus/$id.desktop` | `$prefix/share/kio/servicemenus/` | Dolphin with KDE Frameworks 5.85+ and 6 |
| `share/nemo/actions/$id.nemo_action` | `$prefix/share/nemo/actions/` | Nemo (Cinnamon) |
| `share/contractor/$id.contract` | `$prefix/share/contractor/` | elementary Files (Pantheon) |
| `share/file-manager/actions/$id.desktop` | `$prefix/share/file-manager/actions/` | PCManFM-Qt |
| `thunar/uca-action.xml` | merged into `~/.config/Thunar/uca.xml` | Thunar (Xfce) |

Packages run the usual triggers after installing: `gtk-update-icon-cache` for hicolor and
`update-desktop-database` for the MIME associations.

## GNOME Files extension

```sh
cargo build -p lighter-shell-nautilus --release
install -Dm644 target/release/libnautilus_lighter.so \
  "$(pkg-config --variable=extensiondir libnautilus-extension-4)/libnautilus-lighter.so"
```

Without the `-dev` package, the directory is `/usr/lib/x86_64-linux-gnu/nautilus/extensions-4`
on Debian and Ubuntu, `/usr/lib64/nautilus/extensions-4` on Fedora and openSUSE, and
`/usr/lib/nautilus/extensions-4` on Arch. Nautilus reads only that compiled-in directory (there
is no per-user extension folder) and loads extensions at startup: `nautilus -q` makes the next
window pick up a new install.

- **No build-time GNOME dependency.** The extension declares the GLib, GObject, GIO and
  `libnautilus-extension` functions itself and resolves them with `dlsym` in the libraries
  Nautilus has already loaded. Building needs only Rust; `readelf -d` lists glibc and
  `libgcc_s` as the only dependencies. Like any Rust build it needs at least the glibc it was
  built against (2.34 for a build on Ubuntu 24.04, because of `dlopen@GLIBC_2.34` and the
  pthread symbols), and an older Nautilus host fails to load it with "version `GLIBC_2.34' not
  found". Build packages on the oldest distribution they target; for Nautilus 3.x on
  glibc 2.31 (Debian 11, Ubuntu 20.04) that means building there.
- **One binary for both ABIs.** It checks which `libnautilus-extension` the process loaded
  (`.so.4` for Nautilus 43+, `.so.1` before) and registers the matching `get_file_items`
  signature, so the same file can be installed into `extensions-4` and `extensions-3.0`.
- **Menu.** "Make Lighter" for local files, folders and mixed selections; selections with
  nothing local (network locations, Trash) show no entry; Recent and Starred items count as the
  files they point to.
  With `submenu = true` in the `[shell]` table of `~/.config/lighter/config.toml` (Global
  Defaults → Shell) it becomes Lighter ▸ Make Lighter / Make Lighter (Aggressive) / Open in
  Lighter…; by default Make Lighter opens the selection in the app (`mode = "app"`), while `mode = "background"` compresses silently. Changes apply on
  the next right-click.
- **Hand-over.** One click sends the whole selection to the running Lighter over
  `$XDG_RUNTIME_DIR/lighter/ipc.sock`. With none running, the extension writes
  `$TMPDIR/lighter-batch-<uuid>.list` and starts `lighter --from-list <list> --mode <mode>`
  detached (own session, no inherited descriptors, no zombie left in Nautilus). It runs
  `<prefix>/bin/lighter` of the prefix it is installed under (`/usr` for
  `/usr/lib/x86_64-linux-gnu/nautilus/extensions-4`), else the first `lighter` on `PATH`. If
  that fails too, Nautilus shows a notification saying why.

## Dolphin, Nemo, Thunar, elementary Files and PCManFM-Qt

These file managers run a command line, so their entries call
`lighter --from-shell <paths...>`: the CLI does what the Nautilus extension does (hand the paths
to the running instance, else process them in the background with one notification) and picks
the mode from the same `[shell]` setting. They always show the single Make Lighter entry.
Because the paths travel on a command line, a selection larger than the kernel's argument
limit (`getconf ARG_MAX`, usually 2 MiB: about 13,000 files with 150-character paths) cannot
be launched at all. The Nautilus extension has no such limit, since it hands paths over
through the socket or a list file.

- **Dolphin**: the service menu is limited to local files (`X-KDE-Protocols=file`) and shown at
  the top level of the context menu. Older Frameworks releases use
  `$prefix/share/kservices5/ServiceMenus/`. Installing in both directories duplicates the
  menu entry on Frameworks 5.85+. A copy in the
  per-user directory (`~/.local/share/kio/servicemenus/`) must be executable, or Dolphin
  ignores it.
- **Nemo**: `Dependencies=lighter;` hides the entry while `lighter` is not on `PATH`.
- **Thunar** keeps custom actions in one per-user file. `lighter shell install` adds the
  `<action>` from `thunar/uca-action.xml` to `~/.config/Thunar/uca.xml` (creating it if needed)
  and `lighter shell uninstall` removes the action with unique-id
  `io.github.lighter_app.lighter.make-lighter`. The snippet uses only elements Thunar 4.16+
  understands, because an unknown element makes Thunar discard the whole file.

## Desktop entry and AppStream

`io.github.lighter_app.lighter.desktop` launches `lighter-app` with the opened files, which starts optimizing them.
It lists only the image, video, audio and PDF types every desktop already opens with its own
viewer or player, so Lighter appears under Open With without ever becoming what a double-click
runs: when no default is set for a type, GIO and KIO open it with any app that names that exact
type, and on a default Ubuntu install nothing else names JSON, XML, archive, font, office or
EPUB types. Those files reach Lighter through Make Lighter instead. `tests/packaging.rs`
enforces the list. `StartupWMClass=io.github.lighter_app.lighter` matches the Wayland app id
and X11 `WM_CLASS` the app sets. The AppStream component is `io.github.lighter_app.lighter`
with `io.github.lighter_app.lighter.desktop` as its launchable. Check the file with
`appstreamcli validate --no-net share/metainfo/io.github.lighter_app.lighter.metainfo.xml`.

## Testing the extension

`cargo test -p lighter-shell-nautilus` runs the unit tests and `tests/nautilus_host.rs`, which
loads the built extension into a GObject host the way Nautilus does, through the real
`libnautilus-extension`: menu entries for every setting, the request a running instance
receives, the detached batch process and the release of every file reference. It needs
`libnautilus-extension.so.4` or `.so.1` installed (otherwise it reports a skip; set
`LIGHTER_TEST_REQUIRE_NAUTILUS=1` on machines that have Nautilus, such as CI runners, so a
missing library fails the run instead);
`LIGHTER_TEST_NAUTILUS_LIB=/path/to/libnautilus-extension.so.1` tests a specific library.
