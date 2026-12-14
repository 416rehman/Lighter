//! Linux: Make Lighter in every desktop's file manager, and Lighter in the app menu, for the
//! current user.
//!
//! | Part | Per-user file | Read by |
//! | --- | --- | --- |
//! | Dolphin | `$XDG_DATA_HOME/kio/servicemenus/<id>.desktop` (`kservices5/ServiceMenus/` before KDE Frameworks 5.85) | Dolphin and KIO dialogs |
//! | Nemo | `nemo/actions/<id>.nemo_action` | Nemo |
//! | PCManFM-Qt | `file-manager/actions/<id>.desktop` | libfm-qt file managers |
//! | elementary Files | `contractor/<id>.contract` | Contractor |
//! | Thunar | an `<action>` in `$XDG_CONFIG_HOME/Thunar/uca.xml` | Thunar |
//! | GNOME Files | the lighter-app package's system-wide extension; without it, `nautilus/scripts/Make Lighter` (the Scripts submenu) | Nautilus |
//! | App menu | `applications/<id>.desktop` and the two icons | launchers, Open With |
//!
//! `<id>` is `io.github.lighter_app.lighter`. The files are those in `packaging/linux`
//! (embedded), with `Exec` pointing at this installation: the `lighter` on `PATH` when that is
//! this executable, else this executable, or `"$APPIMAGE" lighter` inside an AppImage, always as
//! an absolute path because a desktop session's `PATH` can differ from a terminal's. A part the
//! lighter-app package already installs system-wide for this same `lighter` is not copied, so no
//! menu lists Make Lighter twice. Thunar and the Nautilus script are added only where those file
//! managers exist; Thunar's login entry adds them later (`--if-missing`).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use super::{ShellOptions, exe_path};

/// The application id: desktop file, icons, AppStream component, window class.
const ID: &str = "io.github.lighter_app.lighter";

const DOLPHIN: &str =
    include_str!("../../../../packaging/linux/share/kio/servicemenus/io.github.lighter_app.lighter.desktop");
const NEMO: &str =
    include_str!("../../../../packaging/linux/share/nemo/actions/io.github.lighter_app.lighter.nemo_action");
const ACTIONS: &str =
    include_str!("../../../../packaging/linux/share/file-manager/actions/io.github.lighter_app.lighter.desktop");
const CONTRACT: &str =
    include_str!("../../../../packaging/linux/share/contractor/io.github.lighter_app.lighter.contract");
const APP: &str = include_str!("../../../../packaging/linux/share/applications/io.github.lighter_app.lighter.desktop");
const THUNAR_ACTION: &str = include_str!("../../../../packaging/linux/thunar/uca-action.xml");
const ICON: &str =
    include_str!("../../../../packaging/linux/share/icons/hicolor/scalable/apps/io.github.lighter_app.lighter.svg");
const ICON_SYMBOLIC: &str = include_str!(
    "../../../../packaging/linux/share/icons/hicolor/symbolic/apps/io.github.lighter_app.lighter-symbolic.svg"
);

/// What the packaged entries run; replaced by this installation's command in per-user copies.
const COMMAND: &str = "lighter --from-shell %F";
const THUNAR_ID: &str = "io.github.lighter_app.lighter.make-lighter";
const SCRIPT_NAME: &str = "Make Lighter";
/// Marks the Nautilus script as ours, so uninstall never removes a script the user wrote.
const SCRIPT_MARK: &str = "# Added by `lighter shell install`";

/// KIO's per-user service menus: Frameworks 5.85 and later, and before.
const KIO_MENUS: &str = "kio/servicemenus";
const KIO_MENUS_OLD: &str = "kservices5/ServiceMenus";

/// Library folders holding Nautilus's extension folders and KDE Frameworks.
const LIB_DIRS: &[&str] =
    &["/usr/lib/x86_64-linux-gnu", "/usr/lib/aarch64-linux-gnu", "/usr/lib64", "/usr/lib", "/usr/local/lib"];

/// Per-user files earlier versions wrote under generic names, removed on install and uninstall
/// when their content shows they are Lighter's.
const OLD_NAMES: &[(&str, Ownership)] = &[
    ("kio/servicemenus/lighter.desktop", Ownership::Mentions("--from-shell")),
    ("kservices5/ServiceMenus/lighter.desktop", Ownership::Mentions("--from-shell")),
    ("nemo/actions/lighter.nemo_action", Ownership::Mentions("--from-shell")),
    ("icons/hicolor/scalable/apps/lighter.svg", Ownership::Equals(ICON)),
    ("icons/hicolor/symbolic/apps/lighter-symbolic.svg", Ownership::Equals(ICON_SYMBOLIC)),
];

#[derive(Clone, Copy)]
enum Ownership {
    Mentions(&'static str),
    Equals(&'static str),
}

/// Where things are, for this user and this system.
#[derive(Clone, Debug)]
struct Env {
    /// This `lighter`, symlinks resolved.
    exe: PathBuf,
    data_home: PathBuf,
    config_home: PathBuf,
    /// `$XDG_DATA_DIRS`: where packages install the system-wide entries.
    data_dirs: Vec<PathBuf>,
    /// The absolute folders of `$PATH`.
    path: Vec<PathBuf>,
    /// The AppImage file, when this `lighter` runs from one.
    appimage: Option<PathBuf>,
    lib_dirs: Vec<PathBuf>,
}

impl Env {
    fn current() -> Result<Env, String> {
        let exe = exe_path()?;
        let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
        let home = var("HOME").map(PathBuf::from).filter(|h| h.is_absolute());
        let xdg = |name: &str, fallback: &str| {
            var(name).map(PathBuf::from).filter(|p| p.is_absolute()).or_else(|| home.as_ref().map(|h| h.join(fallback)))
        };
        const NO_HOME: &str = "cannot find your home folder (HOME is not set)";
        let appimage = super::appimage_of(&exe, var("APPIMAGE"), var("APPDIR"));
        // An AppImage's AppRun may put its own share folder first; that is not the system's.
        let appdir = appimage.as_ref().and(var("APPDIR")).map(PathBuf::from);
        let data_dirs = var("XDG_DATA_DIRS")
            .map(|v| std::env::split_paths(&v).collect::<Vec<_>>())
            .unwrap_or_else(|| vec![PathBuf::from("/usr/local/share"), PathBuf::from("/usr/share")])
            .into_iter()
            .filter(|d| d.is_absolute() && !appdir.as_ref().is_some_and(|a| d.starts_with(a)))
            .collect();
        Ok(Env {
            data_home: xdg("XDG_DATA_HOME", ".local/share").ok_or(NO_HOME)?,
            config_home: xdg("XDG_CONFIG_HOME", ".config").ok_or(NO_HOME)?,
            data_dirs,
            path: var("PATH")
                .map(|p| std::env::split_paths(&p).filter(|d| d.is_absolute()).collect())
                .unwrap_or_default(),
            appimage,
            lib_dirs: LIB_DIRS.iter().map(PathBuf::from).collect(),
            exe,
        })
    }

    /// The first `name` on `PATH`.
    fn which(&self, name: &str) -> Option<PathBuf> {
        self.path.iter().map(|d| d.join(name)).find(|p| is_executable(p))
    }

    /// `name` on `PATH` when it is `target` (through any symlinks).
    fn on_path_as(&self, name: &str, target: &Path) -> Option<PathBuf> {
        let found = self.which(name)?;
        let same = fs::canonicalize(&found).ok()? == fs::canonicalize(target).ok()?;
        same.then_some(found)
    }

    /// How file managers start this installation.
    fn launch(&self) -> Result<Launch, String> {
        if let Some(appimage) = &self.appimage {
            check_path(appimage)?;
            return Ok(Launch {
                cli: vec![appimage.clone(), "lighter".into()],
                app: Some(appimage.clone()),
                shared: false,
            });
        }
        let on_path = self.on_path_as("lighter", &self.exe);
        let shared = on_path.is_some();
        let cli = on_path.unwrap_or_else(|| self.exe.clone());
        check_path(&cli)?;
        let app = self.exe.with_file_name("lighter-app");
        let app = is_executable(&app).then(|| self.on_path_as("lighter-app", &app).unwrap_or(app));
        if let Some(app) = &app {
            check_path(app)?;
        }
        Ok(Launch { cli: vec![cli], app, shared })
    }

    /// A system-wide copy of a file below the data folders.
    fn system_copy(&self, relative: &str) -> Option<PathBuf> {
        self.data_dirs.iter().map(|d| d.join(relative)).find(|p| p.is_file())
    }

    /// Nautilus's own extension folders hold Lighter's extension (installed by the package).
    fn nautilus_extension(&self) -> Option<PathBuf> {
        self.lib_dirs
            .iter()
            .flat_map(|d| {
                ["extensions-4", "extensions-3.0"]
                    .iter()
                    .map(move |v| d.join("nautilus").join(v).join("libnautilus-lighter.so"))
            })
            .find(|p| p.exists())
    }

    fn has_nautilus(&self) -> bool {
        self.which("nautilus").is_some()
    }

    fn uca_xml(&self) -> PathBuf {
        self.config_home.join("Thunar/uca.xml")
    }

    fn has_thunar(&self) -> bool {
        self.which("thunar").is_some() || self.config_home.join("Thunar").is_dir()
    }

    /// KIO's per-user service menu folder for the installed KDE Frameworks: 5.85 and later (and
    /// 6) read `kio/servicemenus`, older ones `kservices5/ServiceMenus`.
    fn kio_menus(&self) -> &'static str {
        let minors = |prefix: &str| -> Vec<u32> {
            self.lib_dirs
                .iter()
                .filter_map(|d| fs::read_dir(d).ok())
                .flatten()
                .filter_map(|e| {
                    let name = e.ok()?.file_name().into_string().ok()?;
                    name.strip_prefix(prefix)?.split('.').next()?.parse().ok()
                })
                .collect()
        };
        let kf6 = !minors("libKF6KIOCore.so.").is_empty();
        let old_kf5 = minors("libKF5KIOCore.so.5.").into_iter().any(|minor| minor < 85);
        if old_kf5 && !kf6 { KIO_MENUS_OLD } else { KIO_MENUS }
    }
}

/// The command lines file manager entries run.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Launch {
    /// `lighter`, or the AppImage followed by `lighter` (its AppRun picks the CLI by that).
    cli: Vec<PathBuf>,
    /// `lighter-app`, or the AppImage; `None` for a CLI-only installation.
    app: Option<PathBuf>,
    /// The packaged system-wide entries (which run `lighter` from `PATH`) start this
    /// installation, so per-user copies are not needed.
    shared: bool,
}

/// Desktop files hold one line per value; file names with line breaks cannot be expressed.
fn check_path(path: &Path) -> Result<(), String> {
    if path.to_string_lossy().chars().any(char::is_control) {
        return Err(format!(
            "{} has a line break or control character in its path, which file manager entries cannot hold; \
             move Lighter to a folder without one",
            path.display()
        ));
    }
    Ok(())
}

/// One argument as desktop entries and GLib's command-line parser read it: bare when it has no
/// reserved character, else double-quoted with `"`, `` ` ``, `$` and `\` escaped.
fn quote_arg(arg: &str) -> String {
    const RESERVED: &str = " \t\"'\\><~|&;$*?#()`";
    if !arg.is_empty() && !arg.chars().any(|c| RESERVED.contains(c)) {
        return arg.to_owned();
    }
    let mut out = String::from("\"");
    for c in arg.chars() {
        if matches!(c, '"' | '`' | '$' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

fn args(argv: &[PathBuf]) -> Vec<String> {
    argv.iter().map(|a| a.to_string_lossy().into_owned()).collect()
}

/// A command line in the shell-like syntax Thunar and Nemo parse.
fn command_line(argv: &[PathBuf], rest: &str) -> String {
    let mut words: Vec<String> = args(argv).iter().map(|a| quote_arg(a)).collect();
    words.push(rest.to_owned());
    words.join(" ")
}

/// A desktop-entry `Exec` value: `%` in arguments doubled, arguments quoted, then every `\`
/// escaped again because `Exec` is a string value.
fn desktop_exec(argv: &[PathBuf], rest: &str) -> String {
    let mut words: Vec<String> = args(argv).iter().map(|a| quote_arg(&a.replace('%', "%%"))).collect();
    words.push(rest.to_owned());
    words.join(" ").replace('\\', "\\\\")
}

/// A key-file string value (`TryExec`).
fn keyfile_string(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "\\\\")
}

fn sh_quote(arg: &str) -> String {
    format!("'{}'", arg.replace('\'', "'\\''"))
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// The `<action>` element of the packaging file, without the comment above it.
fn thunar_action(command: &str) -> String {
    let body = THUNAR_ACTION.rfind("-->").map_or(THUNAR_ACTION, |i| &THUNAR_ACTION[i + "-->".len()..]);
    let start = body.find("<action>").unwrap_or(0);
    let end = body.rfind("</action>").map_or(body.len(), |i| i + "</action>".len());
    body[start..end].replace(COMMAND, &xml_escape(command))
}

/// Byte range of our `<action>` (with its leading indentation and trailing newline) in uca.xml.
fn find_thunar_action(doc: &str) -> Option<std::ops::Range<usize>> {
    let id_at = doc.find(&format!("<unique-id>{THUNAR_ID}</unique-id>"))?;
    let start = doc[..id_at].rfind("<action")?;
    let end = id_at + doc[id_at..].find("</action>")? + "</action>".len();
    let line_start = doc[..start].rfind('\n').map_or(0, |i| i + 1);
    let start = if doc[line_start..start].trim().is_empty() { line_start } else { start };
    let end = if doc[end..].starts_with('\n') { end + 1 } else { end };
    Some(start..end)
}

/// uca.xml with our action added or replaced.
fn merge_thunar(existing: Option<&str>, command: &str) -> Result<String, String> {
    let action = thunar_action(command);
    let indented: String = action.lines().map(|l| format!("{l}\n")).collect();
    let Some(doc) = existing.filter(|d| d.contains("<actions")) else {
        return Ok(format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<actions>\n{indented}</actions>\n"));
    };
    let mut doc = doc.to_owned();
    if let Some(range) = find_thunar_action(&doc) {
        doc.replace_range(range, "");
    }
    if let Some(i) = doc.find("<actions/>") {
        doc.replace_range(i..i + "<actions/>".len(), &format!("<actions>\n{indented}</actions>"));
        return Ok(doc);
    }
    let close = doc.rfind("</actions>").ok_or("~/.config/Thunar/uca.xml has no </actions>; not changing it")?;
    doc.insert_str(close, &indented);
    Ok(doc)
}

/// A per-user file under `$XDG_DATA_HOME`.
struct FilePart {
    /// What it is, for `status`.
    label: &'static str,
    relative: String,
    /// `None` when this installation cannot provide it (no `lighter-app` for the launcher).
    content: Option<String>,
    executable: bool,
    /// A file manager's context menu entry (not the launcher or an icon).
    menu_entry: bool,
    /// A system-wide copy makes the per-user one unnecessary (not for the Nautilus script,
    /// which the system-wide extension replaces instead).
    system_relative: Option<String>,
}

fn file_parts(env: &Env, launch: &Launch) -> Vec<FilePart> {
    let exec = desktop_exec(&launch.cli, "--from-shell %F");
    let in_template = |template: &str| template.replace(&format!("Exec={COMMAND}"), &format!("Exec={exec}"));
    let nemo = {
        let exec = command_line(&launch.cli, "--from-shell %F").replace('\\', "\\\\");
        // `Dependencies=lighter;` hides the entry while `lighter` is not on PATH; this copy runs an
        // absolute path instead.
        NEMO.replace(&format!("Exec={COMMAND}"), &format!("Exec={exec}"))
            .lines()
            .filter(|l| !l.starts_with("Dependencies="))
            .map(|l| format!("{l}\n"))
            .collect::<String>()
    };
    let app = launch.app.as_ref().map(|app| {
        APP.replace("Exec=lighter-app %F", &format!("Exec={}", desktop_exec(std::slice::from_ref(app), "%F")))
            .replace("TryExec=lighter-app", &format!("TryExec={}", keyfile_string(app)))
    });
    let kio = env.kio_menus();
    let mut parts = vec![
        FilePart {
            label: "Dolphin",
            menu_entry: true,
            relative: format!("{kio}/{ID}.desktop"),
            content: Some(in_template(DOLPHIN)),
            // KIO ignores a per-user service menu that is not executable.
            executable: true,
            system_relative: Some(format!("{kio}/{ID}.desktop")),
        },
        FilePart {
            label: "Nemo",
            menu_entry: true,
            relative: format!("nemo/actions/{ID}.nemo_action"),
            content: Some(nemo),
            executable: false,
            system_relative: Some(format!("nemo/actions/{ID}.nemo_action")),
        },
        FilePart {
            label: "PCManFM-Qt",
            menu_entry: true,
            relative: format!("file-manager/actions/{ID}.desktop"),
            content: Some(in_template(ACTIONS)),
            executable: false,
            system_relative: Some(format!("file-manager/actions/{ID}.desktop")),
        },
        FilePart {
            label: "elementary Files",
            menu_entry: true,
            relative: format!("contractor/{ID}.contract"),
            content: Some(in_template(CONTRACT)),
            executable: false,
            system_relative: Some(format!("contractor/{ID}.contract")),
        },
        FilePart {
            label: "App menu",
            menu_entry: false,
            relative: format!("applications/{ID}.desktop"),
            content: app,
            executable: false,
            system_relative: Some(format!("applications/{ID}.desktop")),
        },
        FilePart {
            label: "App icon",
            menu_entry: false,
            relative: format!("icons/hicolor/scalable/apps/{ID}.svg"),
            content: Some(ICON.to_owned()),
            executable: false,
            system_relative: Some(format!("icons/hicolor/scalable/apps/{ID}.svg")),
        },
        FilePart {
            label: "Menu icon",
            menu_entry: false,
            relative: format!("icons/hicolor/symbolic/apps/{ID}-symbolic.svg"),
            content: Some(ICON_SYMBOLIC.to_owned()),
            executable: false,
            system_relative: Some(format!("icons/hicolor/symbolic/apps/{ID}-symbolic.svg")),
        },
    ];
    if env.has_nautilus() && env.nautilus_extension().is_none() {
        let mut argv: Vec<String> = args(&launch.cli).iter().map(|a| sh_quote(a)).collect();
        argv.push("--from-shell \"$@\"".to_owned());
        parts.push(FilePart {
            label: "GNOME Files",
            menu_entry: true,
            relative: format!("nautilus/scripts/{SCRIPT_NAME}"),
            content: Some(format!(
                "#!/bin/sh\n{SCRIPT_MARK}: Make Lighter for GNOME Files, under Scripts.\n\
                 # `lighter shell uninstall` removes it.\nexec {}\n",
                argv.join(" ")
            )),
            executable: true,
            system_relative: None,
        });
    }
    parts
}

/// Writes a file atomically (temp file in the same folder, then rename).
fn write_atomic(path: &Path, content: &str, executable: bool) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let dir = path.parent().ok_or_else(|| format!("{} has no folder", path.display()))?;
    fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let tmp = dir.join(format!(".{}.lighter-tmp", path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default()));
    let result = (|| -> std::io::Result<()> {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(if executable { 0o755 } else { 0o644 }))?;
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.map_err(|e| format!("cannot write {}: {e}", path.display()))
}

fn remove(path: &Path) -> Result<bool, String> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("cannot remove {}: {e}", path.display())),
    }
}

/// Removes earlier versions' files that are recognizably Lighter's.
fn remove_old_names(env: &Env) -> Result<bool, String> {
    let mut removed = false;
    for (relative, ownership) in OLD_NAMES {
        let path = env.data_home.join(relative);
        let Ok(text) = fs::read_to_string(&path) else { continue };
        let ours = match ownership {
            Ownership::Mentions(mark) => text.contains(mark),
            Ownership::Equals(content) => text == *content,
        };
        if ours {
            removed |= remove(&path)?;
        }
    }
    Ok(removed)
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

fn install_in(env: &Env, options: &ShellOptions) -> Result<String, String> {
    let launch = env.launch()?;
    remove_old_names(env)?;
    let mut wrote = false;
    let mut shown_in: Vec<&str> = Vec::new();
    let mut system_wide = false;
    for part in file_parts(env, &launch) {
        let target = env.data_home.join(&part.relative);
        let system = part.system_relative.as_deref().and_then(|r| env.system_copy(r));
        if launch.shared && system.is_some() {
            // The package's copy runs this same lighter; a per-user copy would only shadow it.
            if !options.if_missing {
                remove(&target)?;
            }
            system_wide = true;
        } else if let Some(content) = &part.content
            && !(options.if_missing && target.exists())
        {
            write_atomic(&target, content, part.executable)?;
            wrote = true;
        }
        if part.menu_entry && (system.is_some() || target.exists()) {
            shown_in.push(part.label);
        }
    }
    // The other KIO folder, so a Frameworks upgrade never shows the entry twice.
    let other_kio = if env.kio_menus() == KIO_MENUS { KIO_MENUS_OLD } else { KIO_MENUS };
    if !options.if_missing {
        remove(&env.data_home.join(format!("{other_kio}/{ID}.desktop")))?;
    }
    if env.nautilus_extension().is_some() {
        if !options.if_missing {
            remove_script(env)?;
        }
        shown_in.push("GNOME Files");
    }

    let mut thunar_changed = false;
    if env.has_thunar() {
        let uca = env.uca_xml();
        let existing = fs::read_to_string(&uca).ok();
        let present = existing.as_deref().is_some_and(|doc| find_thunar_action(doc).is_some());
        if !(options.if_missing && present) {
            let merged = merge_thunar(existing.as_deref(), &command_line(&launch.cli, "--from-shell %F"))?;
            if existing.as_deref() != Some(merged.as_str()) {
                write_atomic(&uca, &merged, false)?;
                thunar_changed = true;
                wrote = true;
            }
        }
        shown_in.push("Thunar");
    }

    if options.if_missing && !wrote {
        return Ok("Make Lighter is already set up for this user\n".to_owned());
    }
    let mut out = format!("Make Lighter is set up for {}\n", join_names(&shown_in));
    out.push_str(&format!("  Runs {}\n", command_line(&launch.cli, "--from-shell <files>")));
    if shown_in.contains(&"GNOME Files") && env.nautilus_extension().is_none() {
        out.push_str("  GNOME Files lists it under Scripts; the lighter-app package adds it to the menu itself\n");
    }
    if system_wide {
        out.push_str("  The entries the lighter-app package installed system-wide are used as they are\n");
    }
    if thunar_changed {
        out.push_str("  Restart Thunar (thunar -q) if it was open\n");
    }
    Ok(out)
}

fn join_names(names: &[&str]) -> String {
    match names {
        [] => "no file manager found on this system".to_owned(),
        [one] => (*one).to_owned(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// Removes the Nautilus script if it is ours.
fn remove_script(env: &Env) -> Result<bool, String> {
    let script = env.data_home.join(format!("nautilus/scripts/{SCRIPT_NAME}"));
    match fs::read_to_string(&script) {
        Ok(text) if text.contains(SCRIPT_MARK) => remove(&script),
        _ => Ok(false),
    }
}

fn uninstall_in(env: &Env) -> Result<String, String> {
    let mut removed = remove_old_names(env)?;
    let mut launcher_removed = false;
    let launch = Launch { cli: vec![env.exe.clone()], app: None, shared: false };
    for part in file_parts(env, &launch) {
        if part.system_relative.is_some() {
            let gone = remove(&env.data_home.join(&part.relative))?;
            launcher_removed |= gone && part.label == "App menu";
            removed |= gone;
        }
    }
    for kio in [KIO_MENUS, KIO_MENUS_OLD] {
        removed |= remove(&env.data_home.join(format!("{kio}/{ID}.desktop")))?;
    }
    removed |= remove_script(env)?;
    let uca = env.uca_xml();
    if let Ok(doc) = fs::read_to_string(&uca)
        && let Some(range) = find_thunar_action(&doc)
    {
        let mut doc = doc;
        doc.replace_range(range, "");
        write_atomic(&uca, &doc, false)?;
        removed = true;
    }
    let mut out = if removed {
        "Removed Make Lighter for this user\n".to_owned()
    } else {
        "Make Lighter was not installed for this user\n".to_owned()
    };
    if launcher_removed {
        let app = env.exe.with_file_name("lighter-app");
        out.push_str(&match &env.appimage {
            Some(appimage) => {
                format!("  Lighter is no longer in the app menu; open {} to start it\n", appimage.display())
            }
            None if is_executable(&app) => {
                format!("  Lighter is no longer in the app menu; start it with {}\n", app.display())
            }
            None => "  Lighter is no longer in the app menu\n".to_owned(),
        });
    }
    let system =
        file_parts(env, &launch).iter().find_map(|p| p.system_relative.as_deref().and_then(|r| env.system_copy(r)));
    if system.is_some() || env.nautilus_extension().is_some() {
        out.push_str("  The lighter-app package's system-wide entries stay until the package is removed\n");
    }
    Ok(out)
}

fn status_in(env: &Env) -> String {
    let launch = Launch { cli: vec![env.exe.clone()], app: None, shared: false };
    let mut out = String::new();
    let mut line = |label: &str, state: String| out.push_str(&format!("{label:<17}{state}\n"));
    for part in file_parts(env, &launch) {
        if part.label == "GNOME Files" {
            continue;
        }
        let user = env.data_home.join(&part.relative);
        let state = if user.is_file() {
            format!("installed ({})", user.display())
        } else if let Some(system) = part.system_relative.as_deref().and_then(|r| env.system_copy(r)) {
            format!("system-wide ({})", system.display())
        } else {
            "not installed".to_owned()
        };
        line(part.label, state);
    }
    let thunar = env.uca_xml();
    line(
        "Thunar",
        if fs::read_to_string(&thunar).is_ok_and(|doc| find_thunar_action(&doc).is_some()) {
            format!("installed ({})", thunar.display())
        } else if env.has_thunar() {
            "not installed".to_owned()
        } else {
            "not installed (Thunar not found)".to_owned()
        },
    );
    let script = env.data_home.join(format!("nautilus/scripts/{SCRIPT_NAME}"));
    line(
        "Nautilus",
        match env.nautilus_extension() {
            Some(extension) => format!("system-wide extension ({})", extension.display()),
            None if script.is_file() => format!("Scripts menu ({})", script.display()),
            None if env.has_nautilus() => "not installed".to_owned(),
            None => "not installed (GNOME Files not found)".to_owned(),
        },
    );
    if let Some(appimage) = &env.appimage {
        line("This lighter", format!("{} (AppImage)", appimage.display()));
    } else {
        line("This lighter", env.exe.display().to_string());
    }
    out
}

fn menu_installed_in(env: &Env) -> bool {
    let launch = Launch { cli: vec![env.exe.clone()], app: None, shared: false };
    let desktop_menu = file_parts(env, &launch).iter().any(|part| {
        part.menu_entry
            && (env.data_home.join(&part.relative).is_file()
                || part.system_relative.as_deref().and_then(|r| env.system_copy(r)).is_some())
    });
    let nautilus =
        env.nautilus_extension().is_some() || env.data_home.join(format!("nautilus/scripts/{SCRIPT_NAME}")).is_file();
    let thunar = fs::read_to_string(env.uca_xml()).is_ok_and(|doc| find_thunar_action(&doc).is_some());
    desktop_menu || nautilus || thunar
}

pub fn install(options: &ShellOptions) -> Result<String, String> {
    install_in(&Env::current()?, options)
}

pub fn uninstall(_options: &ShellOptions) -> Result<String, String> {
    uninstall_in(&Env::current()?)
}

pub fn menu_installed() -> Result<bool, String> {
    Ok(menu_installed_in(&Env::current()?))
}

pub fn status() -> Result<String, String> {
    Ok(status_in(&Env::current()?))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn touch_exe(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A user with a tarball in "<root>/my apps/lighter" (lighter and lighter-app), nothing on
    /// PATH, no system entries, and Nautilus and Thunar installed.
    fn tarball_env(root: &Path) -> Env {
        let dir = root.join("my apps/lighter");
        touch_exe(&dir.join("lighter"));
        touch_exe(&dir.join("lighter-app"));
        let bin = root.join("bin");
        touch_exe(&bin.join("nautilus"));
        touch_exe(&bin.join("thunar"));
        Env {
            exe: fs::canonicalize(dir.join("lighter")).unwrap(),
            data_home: root.join("home/.local/share"),
            config_home: root.join("home/.config"),
            data_dirs: vec![root.join("usr/share")],
            path: vec![bin],
            appimage: None,
            lib_dirs: vec![root.join("usr/lib")],
        }
    }

    fn read(path: PathBuf) -> String {
        fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
    }

    fn key<'a>(text: &'a str, key: &str) -> &'a str {
        text.lines().find_map(|l| l.strip_prefix(key).and_then(|r| r.strip_prefix('='))).unwrap_or("")
    }

    #[test]
    fn thunar_merge_adds_replaces_and_removes() {
        let fresh = merge_thunar(None, COMMAND).unwrap();
        assert!(fresh.starts_with("<?xml") && fresh.contains(THUNAR_ID) && fresh.trim_end().ends_with("</actions>"));
        let other = "<?xml version=\"1.0\"?>\n<actions>\n<action>\n\t<name>Other</name>\n\t<unique-id>x</unique-id>\n</action>\n</actions>\n";
        let merged = merge_thunar(Some(other), "/opt/l/lighter --from-shell %F").unwrap();
        assert!(merged.contains("<name>Other</name>") && merged.contains("/opt/l/lighter --from-shell %F"));
        let again = merge_thunar(Some(&merged), COMMAND).unwrap();
        assert_eq!(again.matches(THUNAR_ID).count(), 1);
        let mut removed = again.clone();
        removed.replace_range(find_thunar_action(&again).unwrap(), "");
        assert_eq!(removed, other);
        let empty = merge_thunar(Some("<actions/>\n"), COMMAND).unwrap();
        assert!(empty.contains(THUNAR_ID) && empty.contains("</actions>"));
    }

    #[test]
    fn exec_values_survive_the_desktop_entry_and_shell_parsers() {
        let plain = [PathBuf::from("/usr/bin/lighter")];
        assert_eq!(desktop_exec(&plain, "--from-shell %F"), "/usr/bin/lighter --from-shell %F");
        let spaced = [PathBuf::from("/home/a b/50% off/$x/lighter")];
        assert_eq!(desktop_exec(&spaced, "--from-shell %F"), r#""/home/a b/50%% off/\\$x/lighter" --from-shell %F"#);
        assert_eq!(command_line(&spaced, "--from-shell %F"), r#""/home/a b/50% off/\$x/lighter" --from-shell %F"#);
        let quote = [PathBuf::from("/q\"/b\\s/lighter")];
        assert_eq!(desktop_exec(&quote, "%F"), r#""/q\\"/b\\\\s/lighter" %F"#);
        assert_eq!(sh_quote("/a b/it's"), "'/a b/it'\\''s'");
        assert!(check_path(Path::new("/a\nb/lighter")).is_err());
        assert!(check_path(Path::new("/a b/lighter")).is_ok());
    }

    #[test]
    fn tarball_install_writes_every_entry_with_absolute_paths() {
        let root = tempfile::tempdir().unwrap();
        let env = tarball_env(root.path());
        let text = install_in(&env, &ShellOptions::default()).unwrap();
        assert!(text.contains("Dolphin, Nemo, PCManFM-Qt, elementary Files, GNOME Files and Thunar"), "{text}");
        let exe = format!("\"{}\"", env.exe.display());
        let data = &env.data_home;

        let dolphin = data.join(format!("kio/servicemenus/{ID}.desktop"));
        assert_eq!(key(&read(dolphin.clone()), "Exec"), format!("{exe} --from-shell %F"));
        assert_ne!(fs::metadata(&dolphin).unwrap().permissions().mode() & 0o111, 0, "KIO needs +x");
        let nemo = read(data.join(format!("nemo/actions/{ID}.nemo_action")));
        assert_eq!(key(&nemo, "Exec"), format!("{exe} --from-shell %F"));
        assert!(!nemo.contains("Dependencies="), "an absolute Exec has no PATH dependency");
        assert_eq!(
            key(&read(data.join(format!("file-manager/actions/{ID}.desktop"))), "Exec"),
            format!("{exe} --from-shell %F")
        );
        assert_eq!(
            key(&read(data.join(format!("contractor/{ID}.contract"))), "Exec"),
            format!("{exe} --from-shell %F")
        );
        let app = read(data.join(format!("applications/{ID}.desktop")));
        let app_exe = env.exe.with_file_name("lighter-app");
        assert_eq!(key(&app, "Exec"), format!("\"{}\" %F", app_exe.display()));
        assert_eq!(key(&app, "TryExec"), app_exe.display().to_string());
        assert_eq!(key(&app, "Icon"), ID);
        assert_eq!(read(data.join(format!("icons/hicolor/scalable/apps/{ID}.svg"))), ICON);
        assert_eq!(read(data.join(format!("icons/hicolor/symbolic/apps/{ID}-symbolic.svg"))), ICON_SYMBOLIC);
        let script = data.join("nautilus/scripts/Make Lighter");
        assert_eq!(
            read(script.clone()).lines().last().unwrap(),
            format!("exec '{}' --from-shell \"$@\"", env.exe.display())
        );
        assert_ne!(fs::metadata(&script).unwrap().permissions().mode() & 0o111, 0);
        let uca = read(env.uca_xml());
        assert!(uca.contains(&format!("<command>{exe} --from-shell %F</command>")), "{uca}");

        let status = status_in(&env);
        assert!(!status.contains("not installed"), "{status}");
        assert!(menu_installed_in(&env));

        let text = uninstall_in(&env).unwrap();
        assert!(text.starts_with("Removed"), "{text}");
        assert!(!menu_installed_in(&env));
        let left: Vec<_> = walk(data);
        assert!(left.is_empty(), "left behind: {left:?}");
        assert!(!read(env.uca_xml()).contains(THUNAR_ID));
        assert!(uninstall_in(&env).unwrap().starts_with("Make Lighter was not installed"));
    }

    #[test]
    fn menu_installed_starts_false_for_empty_env() {
        let root = tempfile::tempdir().unwrap();
        let env = tarball_env(root.path());
        assert!(!menu_installed_in(&env));
    }

    fn walk(dir: &Path) -> Vec<PathBuf> {
        let Ok(entries) = fs::read_dir(dir) else { return Vec::new() };
        entries.flatten().flat_map(|e| if e.path().is_dir() { walk(&e.path()) } else { vec![e.path()] }).collect()
    }

    #[test]
    fn appimage_entries_run_the_appimage() {
        let root = tempfile::tempdir().unwrap();
        let mut env = tarball_env(root.path());
        let appimage = root.path().join("Apps dir/Lighter-1.0.0-x86_64.AppImage");
        touch_exe(&appimage);
        env.appimage = Some(appimage.clone());
        install_in(&env, &ShellOptions::default()).unwrap();
        let quoted = format!("\"{}\"", appimage.display());
        let dolphin = read(env.data_home.join(format!("kio/servicemenus/{ID}.desktop")));
        assert_eq!(key(&dolphin, "Exec"), format!("{quoted} lighter --from-shell %F"));
        let app = read(env.data_home.join(format!("applications/{ID}.desktop")));
        assert_eq!(key(&app, "Exec"), format!("{quoted} %F"));
        assert_eq!(key(&app, "TryExec"), appimage.display().to_string());
        let script = read(env.data_home.join("nautilus/scripts/Make Lighter"));
        assert!(script.contains(&format!("exec '{}' 'lighter' --from-shell \"$@\"", appimage.display())), "{script}");
        assert!(read(env.uca_xml()).contains(&format!("{quoted} lighter --from-shell %F")));
    }

    #[test]
    fn package_install_adds_only_what_the_package_cannot() {
        let root = tempfile::tempdir().unwrap();
        let mut env = tarball_env(root.path());
        // /usr/bin/lighter -> /usr/lib/lighter/lighter, with the packaged share/ and extension.
        let usr = root.path().join("usr");
        let lib = usr.join("lib/lighter");
        touch_exe(&lib.join("lighter"));
        touch_exe(&lib.join("lighter-app"));
        fs::create_dir_all(usr.join("bin")).unwrap();
        std::os::unix::fs::symlink(lib.join("lighter"), usr.join("bin/lighter")).unwrap();
        std::os::unix::fs::symlink(lib.join("lighter-app"), usr.join("bin/lighter-app")).unwrap();
        env.exe = fs::canonicalize(lib.join("lighter")).unwrap();
        env.path.insert(0, usr.join("bin"));
        let launch = env.launch().unwrap();
        assert!(launch.shared && launch.cli == [usr.join("bin/lighter")], "{launch:?}");
        for part in file_parts(&env, &launch) {
            if let Some(relative) = &part.system_relative {
                let system = usr.join("share").join(relative);
                fs::create_dir_all(system.parent().unwrap()).unwrap();
                fs::write(system, "packaged").unwrap();
            }
        }
        let extension = usr.join("lib/nautilus/extensions-4/libnautilus-lighter.so");
        fs::create_dir_all(extension.parent().unwrap()).unwrap();
        fs::write(&extension, b"").unwrap();
        // An earlier per-user copy would shadow the package's.
        let stale = env.data_home.join(format!("nemo/actions/{ID}.nemo_action"));
        fs::create_dir_all(stale.parent().unwrap()).unwrap();
        fs::write(&stale, "old").unwrap();

        let text = install_in(&env, &ShellOptions::default()).unwrap();
        assert!(text.contains("used as they are"), "{text}");
        assert!(read(env.uca_xml()).contains(&format!("{} --from-shell %F", usr.join("bin/lighter").display())));
        assert_eq!(walk(&env.data_home), Vec::<PathBuf>::new(), "only Thunar's file is per user");
        let status = status_in(&env);
        assert!(status.contains("system-wide (") && status.contains("system-wide extension"), "{status}");
    }

    #[test]
    fn if_missing_adds_only_missing_parts_and_keeps_the_users_edits() {
        let root = tempfile::tempdir().unwrap();
        let env = tarball_env(root.path());
        install_in(&env, &ShellOptions::default()).unwrap();
        let options = ShellOptions { quiet: true, if_missing: true, ..ShellOptions::default() };
        assert_eq!(install_in(&env, &options).unwrap(), "Make Lighter is already set up for this user\n");
        let nemo = env.data_home.join(format!("nemo/actions/{ID}.nemo_action"));
        fs::write(&nemo, "edited").unwrap();
        let contract = env.data_home.join(format!("contractor/{ID}.contract"));
        fs::remove_file(&contract).unwrap();
        let uca = env.uca_xml();
        let before = fs::metadata(&uca).unwrap().modified().unwrap();
        assert!(install_in(&env, &options).unwrap().starts_with("Make Lighter is set up for"));
        assert_eq!(read(nemo), "edited");
        assert!(contract.is_file());
        assert_eq!(fs::metadata(&uca).unwrap().modified().unwrap(), before, "uca.xml untouched");
    }

    #[test]
    fn old_names_are_removed_only_when_they_are_ours() {
        let root = tempfile::tempdir().unwrap();
        let env = tarball_env(root.path());
        let ours = env.data_home.join("kio/servicemenus/lighter.desktop");
        let theirs = env.data_home.join("nemo/actions/lighter.nemo_action");
        let icon = env.data_home.join("icons/hicolor/scalable/apps/lighter.svg");
        for (path, text) in [(&ours, "Exec=lighter --from-shell %F"), (&theirs, "Exec=other-lighter"), (&icon, ICON)] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        install_in(&env, &ShellOptions::default()).unwrap();
        assert!(!ours.exists() && !icon.exists());
        assert!(theirs.exists());
        uninstall_in(&env).unwrap();
        assert!(theirs.exists());
    }

    #[test]
    fn kde_frameworks_before_5_85_get_the_old_service_menu_folder() {
        let root = tempfile::tempdir().unwrap();
        let mut env = tarball_env(root.path());
        let lib = root.path().join("usr/lib");
        fs::create_dir_all(&lib).unwrap();
        env.lib_dirs = vec![lib.clone()];
        assert_eq!(env.kio_menus(), KIO_MENUS);
        fs::write(lib.join("libKF5KIOCore.so.5.78.0"), b"").unwrap();
        assert_eq!(env.kio_menus(), KIO_MENUS_OLD);
        install_in(&env, &ShellOptions::default()).unwrap();
        assert!(env.data_home.join(format!("kservices5/ServiceMenus/{ID}.desktop")).is_file());
        assert!(!env.data_home.join(format!("kio/servicemenus/{ID}.desktop")).exists());
        fs::write(lib.join("libKF5KIOCore.so.5.115.0"), b"").unwrap();
        fs::write(lib.join("libKF6KIOCore.so.6"), b"").unwrap();
        assert_eq!(env.kio_menus(), KIO_MENUS);
        // After the Frameworks upgrade, install moves the entry so it is listed once.
        install_in(&env, &ShellOptions::default()).unwrap();
        assert!(!env.data_home.join(format!("kservices5/ServiceMenus/{ID}.desktop")).exists());
        assert!(env.data_home.join(format!("kio/servicemenus/{ID}.desktop")).is_file());
    }

    #[test]
    fn without_thunar_or_nautilus_their_parts_are_left_out() {
        let root = tempfile::tempdir().unwrap();
        let mut env = tarball_env(root.path());
        env.path = Vec::new();
        let text = install_in(&env, &ShellOptions::default()).unwrap();
        assert!(!text.contains("Thunar") && !text.contains("GNOME Files"), "{text}");
        assert!(!env.uca_xml().exists());
        assert!(!env.data_home.join("nautilus").exists());
    }

    #[test]
    fn a_cli_only_installation_has_no_launcher() {
        let root = tempfile::tempdir().unwrap();
        let env = tarball_env(root.path());
        fs::remove_file(env.exe.with_file_name("lighter-app")).unwrap();
        install_in(&env, &ShellOptions::default()).unwrap();
        assert!(!env.data_home.join(format!("applications/{ID}.desktop")).exists());
        assert!(env.data_home.join(format!("kio/servicemenus/{ID}.desktop")).is_file());
    }
}
