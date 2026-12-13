//! The menu Nautilus shows, mirroring the Explorer command: one `Make Lighter` entry, or with
//! the Shell submenu setting on, `Lighter ▸ Make Lighter / Make Lighter (Aggressive) / Open in
//! Lighter…`. Both read the same `[shell]` keys of the global config.

use lighter_ipc::Mode;
use lighter_shell_ext::{ShellMode, ShellSettings};

/// Icon name installed by the Linux packages
/// (`hicolor/symbolic/apps/io.github.lighter_app.lighter-symbolic.svg`). GTK 3 menus show it when
/// the desktop enables menu images; Nautilus 43 and later show labels only.
pub(crate) const ICON: &str = "io.github.lighter_app.lighter-symbolic";

/// One clickable entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    /// `NautilusMenuItem` name: unique, stable, `Extension::Item` as Nautilus documents.
    pub name: &'static str,
    pub label: &'static str,
    pub tip: &'static str,
    pub mode: Mode,
}

/// What `get_file_items` returns for a selection with local items.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Layout {
    Single(Entry),
    Submenu { name: &'static str, label: &'static str, tip: &'static str, entries: [Entry; 3] },
}

const MAKE_LIGHTER: Entry = Entry {
    name: "Lighter::MakeLighter",
    label: lighter_shell_ext::TITLE,
    tip: "Optimize the selected files with your Global Defaults",
    mode: Mode::Instant,
};

const MAKE_LIGHTER_AGGRESSIVE: Entry = Entry {
    name: "Lighter::MakeLighterAggressive",
    label: "Make Lighter (Aggressive)",
    tip: "Optimize the selected files with Aggressive intensity",
    mode: Mode::Aggressive,
};

const OPEN_IN_LIGHTER: Entry = Entry {
    name: "Lighter::OpenInLighter",
    label: "Open in Lighter…",
    tip: "Open the selected files in Lighter to inspect and adjust them",
    mode: Mode::Slab,
};

pub(crate) fn layout(settings: ShellSettings) -> Layout {
    if settings.submenu {
        return Layout::Submenu {
            name: "Lighter::Menu",
            label: "Lighter",
            tip: "Optimize the selected files with Lighter",
            entries: [MAKE_LIGHTER, MAKE_LIGHTER_AGGRESSIVE, OPEN_IN_LIGHTER],
        };
    }
    // The single command does what Global Defaults → Shell → MODE says; its title stays
    // `Make Lighter` either way, as in Explorer.
    match settings.mode {
        ShellMode::Instant => Layout::Single(MAKE_LIGHTER),
        ShellMode::Aggressive => Layout::Single(Entry { mode: Mode::Aggressive, ..MAKE_LIGHTER }),
        ShellMode::Slab => Layout::Single(Entry { mode: Mode::Slab, tip: OPEN_IN_LIGHTER.tip, ..MAKE_LIGHTER }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_one_make_lighter_entry_that_optimizes_in_the_background() {
        let Layout::Single(entry) = layout(ShellSettings::default()) else { panic!("expected one entry") };
        assert_eq!(entry.label, "Make Lighter");
        assert_eq!(entry.mode, Mode::Instant);
    }

    #[test]
    fn slab_mode_keeps_the_title_and_opens_the_slab() {
        let settings = ShellSettings { mode: ShellMode::Slab, submenu: false };
        let Layout::Single(entry) = layout(settings) else { panic!("expected one entry") };
        assert_eq!(entry.label, "Make Lighter");
        assert_eq!(entry.mode, Mode::Slab);
    }

    #[test]
    fn submenu_mirrors_the_explorer_entries() {
        for mode in [ShellMode::Instant, ShellMode::Slab] {
            let Layout::Submenu { label, entries, .. } = layout(ShellSettings { mode, submenu: true }) else {
                panic!("expected a submenu")
            };
            assert_eq!(label, "Lighter");
            let shown: Vec<_> = entries.iter().map(|e| (e.label, e.mode)).collect();
            assert_eq!(
                shown,
                [
                    ("Make Lighter", Mode::Instant),
                    ("Make Lighter (Aggressive)", Mode::Aggressive),
                    ("Open in Lighter…", Mode::Slab)
                ]
            );
        }
    }

    #[test]
    fn item_names_are_unique_and_namespaced() {
        let Layout::Submenu { name, entries, .. } = layout(ShellSettings { submenu: true, ..Default::default() })
        else {
            panic!("expected a submenu")
        };
        let mut names = vec![name];
        names.extend(entries.iter().map(|e| e.name));
        assert!(names.iter().all(|n| n.starts_with("Lighter::")));
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), 4);
    }
}
