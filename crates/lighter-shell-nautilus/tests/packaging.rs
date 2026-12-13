//! Keeps packaging/linux consistent with the extension, the CLI and the brand mark: every file
//! carries the application id, the icons the code names exist, every command-line file manager
//! runs the same command, and the icon SVGs are exactly what `lighter-shell-win`'s art writes for
//! the mark.

use std::path::{Path, PathBuf};

/// The application id: desktop file, icons, AppStream id, window class.
const ID: &str = "io.github.lighter_app.lighter";

fn packaging() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packaging/linux")
}

fn read(relative: &str) -> String {
    let path = packaging().join(relative);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// The value of the first `key=` line in a desktop-entry style file.
fn key<'a>(text: &'a str, key: &str) -> &'a str {
    text.lines()
        .find_map(|line| line.strip_prefix(key).and_then(|rest| rest.strip_prefix('=')))
        .unwrap_or_else(|| panic!("no {key}= line"))
}

/// A Rust string constant of a source file: `const NAME: &str = "value";` (or `&CStr = c"value"`).
fn constant(source: &str, name: &str) -> String {
    let line = source
        .lines()
        .find(|l| l.trim_start().starts_with(&format!("const {name}:")) || l.contains(&format!(" const {name}:")))
        .unwrap_or_else(|| panic!("no const {name}"));
    let value = &line[line.find('"').expect("string literal") + 1..];
    value[..value.find('"').expect("closing quote")].to_owned()
}

const DESKTOP: &str = "share/applications/io.github.lighter_app.lighter.desktop";
const METAINFO: &str = "share/metainfo/io.github.lighter_app.lighter.metainfo.xml";
const DOLPHIN: &str = "share/kio/servicemenus/io.github.lighter_app.lighter.desktop";
const NEMO: &str = "share/nemo/actions/io.github.lighter_app.lighter.nemo_action";
const ACTIONS: &str = "share/file-manager/actions/io.github.lighter_app.lighter.desktop";
const CONTRACT: &str = "share/contractor/io.github.lighter_app.lighter.contract";
const ICON: &str = "share/icons/hicolor/scalable/apps/io.github.lighter_app.lighter.svg";
const SYMBOLIC: &str = "share/icons/hicolor/symbolic/apps/io.github.lighter_app.lighter-symbolic.svg";
const THUNAR: &str = "thunar/uca-action.xml";

#[allow(dead_code)]
#[path = "../../lighter-shell-win/src/art.rs"]
mod art;

#[test]
fn every_shared_file_is_named_after_the_application_id() {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            if entry.path().is_dir() {
                walk(&entry.path(), out);
            } else {
                out.push(entry.path());
            }
        }
    }
    let mut files = Vec::new();
    walk(&packaging().join("share"), &mut files);
    let mut names: Vec<String> = files.iter().map(|f| f.file_name().unwrap().to_string_lossy().into_owned()).collect();
    names.sort();
    for name in &names {
        assert!(name.starts_with(&format!("{ID}.")) || name.starts_with(&format!("{ID}-")), "{name}");
    }
    assert_eq!(names.len(), 8, "{names:?}");
}

#[test]
fn symbolic_icon_is_the_16_px_mark_in_one_ink() {
    // GNOME recolours #2e3436 in symbolic icons to the theme's foreground.
    assert_eq!(read(SYMBOLIC), art::mark_svg(16, "#2e3436"));
}

#[test]
fn app_icon_is_the_plated_mark_at_128_px() {
    assert_eq!(read(ICON), art::plated_svg(128));
}

#[test]
fn every_icon_name_used_is_installed() {
    let installed = |name: &str| {
        ["scalable", "symbolic"]
            .iter()
            .any(|dir| packaging().join(format!("share/icons/hicolor/{dir}/apps/{name}.svg")).is_file())
    };
    let menu_icon = constant(include_str!("../src/menu.rs"), "ICON");
    let notification_icon = constant(include_str!("../src/module.rs"), "APP_ICON");
    let toast_icon = constant(include_str!("../../lighter-cli/src/toast/linux.rs"), "APP_ID");
    for name in [menu_icon.as_str(), &notification_icon, &toast_icon] {
        assert!(installed(name), "{name}");
    }
    for (file, field) in
        [(DESKTOP, "Icon"), (DOLPHIN, "Icon"), (NEMO, "Icon-Name"), (ACTIONS, "Icon"), (CONTRACT, "Icon")]
    {
        assert!(installed(key(&read(file), field)), "{file}");
    }
    let thunar = read(THUNAR);
    let thunar_icon = thunar.split("<icon>").nth(1).and_then(|s| s.split("</icon>").next()).expect("<icon>");
    assert!(installed(thunar_icon), "{thunar_icon}");
}

#[test]
fn notifications_name_the_desktop_file() {
    // The `desktop-entry` hint is the desktop file's name without `.desktop`.
    let toast = include_str!("../../lighter-cli/src/toast/linux.rs");
    assert!(toast.contains("\"desktop-entry\", Value::from(APP_ID)"));
    assert!(packaging().join(format!("share/applications/{}.desktop", constant(toast, "APP_ID"))).is_file());
}

#[test]
fn command_line_file_managers_run_the_same_shell_command() {
    const COMMAND: &str = "lighter --from-shell %F";
    for file in [DOLPHIN, NEMO, ACTIONS, CONTRACT] {
        assert_eq!(key(&read(file), "Exec"), COMMAND, "{file}");
    }
    assert!(read(THUNAR).contains(&format!("<command>{COMMAND}</command>")));
    // `lighter shell install` writes per-user copies with an absolute Exec and drops this line.
    assert_eq!(key(&read(NEMO), "Dependencies"), "lighter;");
}

#[test]
fn every_entry_is_labelled_like_the_explorer_command() {
    for file in [DOLPHIN, NEMO, ACTIONS, CONTRACT] {
        assert_eq!(key(&read(file), "Name"), "Make Lighter", "{file}");
    }
    assert!(read(THUNAR).contains("<name>Make Lighter</name>"));
}

#[test]
fn file_manager_entries_cover_files_and_folders() {
    let dolphin = read(DOLPHIN);
    assert_eq!(key(&dolphin, "MimeType"), "all/allfiles;inode/directory;");
    assert_eq!(key(&dolphin, "X-KDE-Protocols"), "file");
    let actions = read(ACTIONS);
    assert_eq!(key(&actions, "Type"), "Action");
    let profile = key(&actions, "Profiles").trim_end_matches(';');
    assert!(actions.contains(&format!("[X-Action-Profile {profile}]")), "{actions}");
    assert_eq!(key(&actions, "MimeTypes"), "all/all;");
    assert_eq!(key(&actions, "Schemes"), "file;");
    // A leading `!` makes the list the types the contract is not offered for.
    let contract = read(CONTRACT);
    assert!(contract.contains("[Contractor Entry]"));
    let excluded = key(&contract, "MimeType");
    assert!(excluded.starts_with('!') && !excluded.contains("inode/directory"), "{excluded}");
}

#[test]
fn app_entry_matches_the_window_and_the_appstream_component() {
    let desktop = read(DESKTOP);
    // The window's Wayland app id and X11 WM_CLASS are the application id (DESIGN.md).
    assert_eq!(key(&desktop, "StartupWMClass"), ID);
    assert_eq!(key(&desktop, "Exec"), "lighter-app %F");
    assert_eq!(key(&desktop, "TryExec"), "lighter-app");
    let mime = key(&desktop, "MimeType");
    assert!(!mime.split(';').any(|t| t == "inode/directory"), "folders must keep their file manager");
    let metainfo = read(METAINFO);
    assert!(metainfo.contains(&format!("<id>{ID}</id>")));
    assert!(metainfo.contains(&format!("<launchable type=\"desktop-id\">{ID}.desktop</launchable>")));
}

/// Opening files in Lighter starts optimizing them, and when no default app is set for a type,
/// GIO and KIO open it with any app whose desktop entry names that exact type. So the entry may
/// only claim media every desktop already opens with its own viewer or player by default; a
/// JSON, XML, archive, font, WebAssembly, office or EPUB file (no stock opener on, for example,
/// a default Ubuntu install) must never be double-clicked into Lighter.
#[test]
fn desktop_entry_never_becomes_the_opener_of_a_type() {
    const VIEWER_BACKED: &[&str] = &[
        "image/png",
        "image/jpeg",
        "image/webp",
        "image/gif",
        "image/tiff",
        "image/svg+xml",
        "video/mp4",
        "video/quicktime",
        "video/x-matroska",
        "video/webm",
        "video/vnd.avi",
        "video/x-msvideo",
        "audio/mpeg",
        "audio/flac",
        "audio/ogg",
        "audio/x-vorbis+ogg",
        "audio/x-opus+ogg",
        "audio/vnd.wave",
        "audio/x-wav",
        "audio/mp4",
        "application/pdf",
    ];
    let desktop = read(DESKTOP);
    let claimed: Vec<&str> = key(&desktop, "MimeType").split(';').filter(|t| !t.is_empty()).collect();
    assert!(claimed.contains(&"image/png"), "Lighter should stay under Open With for common media");
    // Where shared-mime-info is installed, every name is one of its types or aliases.
    let database = Path::new("/usr/share/mime");
    let aliases = std::fs::read_to_string(database.join("aliases")).ok();
    for mime in claimed {
        assert!(VIEWER_BACKED.contains(&mime), "{mime}: no stock viewer opens it, so Lighter would by default");
        if let Some(aliases) = &aliases {
            let known = database.join(format!("{mime}.xml")).is_file()
                || aliases.lines().any(|line| line.split_whitespace().next() == Some(mime));
            assert!(known, "{mime} is not a shared-mime-info type");
        }
    }
}

#[test]
fn thunar_action_uses_only_elements_every_supported_thunar_reads() {
    // Thunar before 4.18 rejects the whole uca.xml on an unknown element (e.g. <range>).
    const KNOWN: &[&str] = &[
        "action",
        "icon",
        "name",
        "unique-id",
        "command",
        "description",
        "patterns",
        "startup-notify",
        "directories",
        "audio-files",
        "image-files",
        "other-files",
        "text-files",
        "video-files",
    ];
    let xml = read(THUNAR);
    let body = &xml[xml.find("<action>").expect("<action>")..];
    for tag in body.split('<').skip(1).filter(|t| !t.starts_with('/')) {
        let name = tag.split(['>', '/', ' ']).next().expect("tag name");
        assert!(KNOWN.contains(&name), "<{name}> is not understood by Thunar 4.16");
    }
}
