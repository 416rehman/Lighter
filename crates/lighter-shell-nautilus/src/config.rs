//! The `[shell]` settings, read from the global config the app and the CLI write, located the
//! way `lighter-core` locates it: `$LIGHTER_CONFIG_DIR/config.toml`, else
//! `$XDG_CONFIG_HOME/lighter/config.toml`, else `~/.config/lighter/config.toml`. Nautilus asks
//! for menu items on every selection change, so the file is parsed again only when it changes;
//! the steady state is one `stat`.

use std::ffi::OsString;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use lighter_shell_ext::ShellSettings;
use lighter_shell_ext::settings::MAX_CONFIG_BYTES;

const CONFIG_FILE: &str = "config.toml";

/// How long after its last modification a file's stamp is trusted. Modification times advance
/// in coarse kernel ticks, so an edit in place that keeps the size and lands in the same tick as
/// the previous one leaves the stamp unchanged; until the file is this old it is parsed on every
/// call (Git's "racily clean" rule).
const SETTLED_AFTER: Duration = Duration::from_secs(1);

/// `config.toml` for the given environment and home directory. `None` when neither an override
/// nor a home directory exists, in which case the defaults apply.
pub(crate) fn config_file(
    env: impl Fn(&str) -> Option<OsString>,
    home: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    let absolute = |name: &str| env(name).map(PathBuf::from).filter(|dir| dir.is_absolute());
    // A relative override names a directory relative to some other process's working
    // directory, so like the Explorer handler only an absolute one counts.
    if let Some(dir) = absolute("LIGHTER_CONFIG_DIR") {
        return Some(dir.join(CONFIG_FILE));
    }
    // An empty or relative `$HOME` would name a file relative to Nautilus's working directory.
    let config_home = absolute("XDG_CONFIG_HOME")
        .or_else(|| home().filter(|home| home.is_absolute()).map(|home| home.join(".config")))?;
    Some(config_home.join("lighter").join(CONFIG_FILE))
}

fn current_config_file() -> Option<PathBuf> {
    config_file(|name| std::env::var_os(name), std::env::home_dir)
}

/// Identity and version of the file last parsed: a replaced file (atomic save) gets a new
/// inode, an edit in place a new size or modification time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
    dev: u64,
    ino: u64,
    size: u64,
    modified: Option<SystemTime>,
}

impl Stamp {
    /// Whether no later edit can share this stamp (see [`SETTLED_AFTER`]).
    fn is_settled(&self, now: SystemTime) -> bool {
        self.modified.and_then(|modified| now.duration_since(modified).ok()).is_some_and(|age| age >= SETTLED_AFTER)
    }
}

fn stamp(path: &Path) -> Option<Stamp> {
    let meta = std::fs::metadata(path).ok()?;
    meta.is_file().then(|| Stamp {
        dev: meta.dev(),
        ino: meta.ino(),
        size: meta.size(),
        modified: meta.modified().ok(),
    })
}

struct Cached {
    path: PathBuf,
    stamp: Option<Stamp>,
    /// The stamp identifies the parsed content for good (a missing file, or one modified long
    /// enough ago).
    settled: bool,
    settings: ShellSettings,
}

/// Settings cache for one config location.
pub(crate) struct SettingsCache {
    cached: Mutex<Option<Cached>>,
}

impl SettingsCache {
    pub(crate) const fn new() -> Self {
        Self { cached: Mutex::new(None) }
    }

    /// The settings in `path`, parsed again only when the file changed since the last call.
    /// A missing, unreadable, oversized or malformed file gives the defaults for whatever it
    /// does not set validly; it never hides the menu.
    pub(crate) fn load(&self, path: Option<&Path>) -> ShellSettings {
        let Some(path) = path else { return ShellSettings::default() };
        let current = stamp(path);
        let mut cached = self.cached.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(c) = cached.as_ref()
            && c.settled
            && c.path == path
            && c.stamp == current
        {
            return c.settings;
        }
        let settings = match current {
            Some(stamp) if stamp.size <= MAX_CONFIG_BYTES => read(path),
            _ => ShellSettings::default(),
        };
        let settled = current.is_none_or(|stamp| stamp.is_settled(SystemTime::now()));
        *cached = Some(Cached { path: path.to_owned(), stamp: current, settled, settings });
        settings
    }
}

static SETTINGS: SettingsCache = SettingsCache::new();

/// The current `[shell]` settings of this user.
pub(crate) fn shell_settings() -> ShellSettings {
    SETTINGS.load(current_config_file().as_deref())
}

/// Parses at most `MAX_CONFIG_BYTES`, even if the file grew after its size was checked.
fn read(path: &Path) -> ShellSettings {
    let mut bytes = Vec::new();
    let read = std::fs::File::open(path).and_then(|file| file.take(MAX_CONFIG_BYTES + 1).read_to_end(&mut bytes));
    match read {
        Ok(len) if len as u64 <= MAX_CONFIG_BYTES => ShellSettings::parse(&String::from_utf8_lossy(&bytes)),
        _ => ShellSettings::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lighter_shell_ext::ShellMode;
    use std::collections::HashMap;

    fn resolve(vars: &[(&str, &str)], home: Option<&str>) -> Option<PathBuf> {
        let vars: HashMap<String, OsString> = vars.iter().map(|(k, v)| (k.to_string(), OsString::from(v))).collect();
        config_file(|name| vars.get(name).cloned(), || home.map(PathBuf::from))
    }

    #[test]
    fn config_location_matches_lighter_core() {
        assert_eq!(resolve(&[], Some("/home/ana")), Some("/home/ana/.config/lighter/config.toml".into()));
        assert_eq!(
            resolve(&[("XDG_CONFIG_HOME", "/srv/cfg")], Some("/home/ana")),
            Some("/srv/cfg/lighter/config.toml".into())
        );
        assert_eq!(
            resolve(&[("LIGHTER_CONFIG_DIR", "/opt/portable/config"), ("XDG_CONFIG_HOME", "/srv/cfg")], None),
            Some("/opt/portable/config/config.toml".into())
        );
    }

    #[test]
    fn relative_or_empty_overrides_are_ignored() {
        let home = Some("/home/ana");
        let default = Some(PathBuf::from("/home/ana/.config/lighter/config.toml"));
        assert_eq!(resolve(&[("LIGHTER_CONFIG_DIR", "cfg")], home), default);
        assert_eq!(resolve(&[("LIGHTER_CONFIG_DIR", "")], home), default);
        assert_eq!(resolve(&[("XDG_CONFIG_HOME", "relative/dir")], home), default);
        assert_eq!(resolve(&[], None), None);
        assert_eq!(resolve(&[], Some("")), None, "empty $HOME");
        assert_eq!(resolve(&[], Some("relative/home")), None, "relative $HOME");
        assert_eq!(resolve(&[("XDG_CONFIG_HOME", "/srv/cfg")], Some("")), Some("/srv/cfg/lighter/config.toml".into()));
    }

    #[test]
    fn settings_follow_the_file_and_fall_back_to_defaults() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join(CONFIG_FILE);
        let cache = SettingsCache::new();

        assert_eq!(cache.load(Some(&path)), ShellSettings::default(), "missing file");
        assert_eq!(cache.load(None), ShellSettings::default(), "no location");

        std::fs::write(&path, "[shell]\nmode = \"background\"\nsubmenu = true\n").expect("write config");
        assert_eq!(
            cache.load(Some(&path)),
            ShellSettings { mode: ShellMode::Instant, submenu: true, ..ShellSettings::default() }
        );

        // Saved the way lighter-core saves: a new file renamed over the old one.
        let next = dir.path().join("config.toml.new");
        std::fs::write(&next, "[shell]\nsubmenu = true\n").expect("write config");
        std::fs::rename(&next, &path).expect("replace config");
        assert_eq!(
            cache.load(Some(&path)),
            ShellSettings { mode: ShellMode::Slab, submenu: true, ..ShellSettings::default() }
        );

        std::fs::write(&path, "[shell\nthis is not toml").expect("write config");
        assert_eq!(cache.load(Some(&path)), ShellSettings::default(), "malformed file");

        std::fs::write(&path, vec![b'#'; MAX_CONFIG_BYTES as usize + 1]).expect("write config");
        assert_eq!(cache.load(Some(&path)), ShellSettings::default(), "oversized file");
    }

    #[test]
    fn unchanged_file_is_not_parsed_again() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join(CONFIG_FILE);
        std::fs::write(&path, "[shell]\nsubmenu = true\n").expect("write config");
        set_modified(&path, SystemTime::now() - Duration::from_secs(10));
        let cache = SettingsCache::new();
        assert!(cache.load(Some(&path)).submenu);
        // Same stamp, different cached value: only a re-parse could restore `submenu`.
        cache.cached.lock().expect("lock").as_mut().expect("cached").settings.submenu = false;
        assert!(!cache.load(Some(&path)).submenu);
    }

    fn set_modified(path: &Path, time: SystemTime) {
        let file = std::fs::File::options().write(true).open(path).expect("open config");
        file.set_modified(time).expect("set modification time");
    }

    #[test]
    fn an_edit_that_keeps_size_and_timestamp_is_still_seen() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join(CONFIG_FILE);
        let cache = SettingsCache::new();
        // Two saves in place of the same length within one timestamp tick.
        let tick = SystemTime::now();
        std::fs::write(&path, "[shell]\nsubmenu = false\n").expect("write config");
        set_modified(&path, tick);
        assert!(!cache.load(Some(&path)).submenu);
        std::fs::write(&path, "[shell]\nsubmenu = true \n").expect("write config");
        set_modified(&path, tick);
        assert!(cache.load(Some(&path)).submenu, "the second save was hidden by the cache");
    }
}
