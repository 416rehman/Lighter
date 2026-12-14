//! The menu Nautilus shows, mirroring the Explorer command: one `Make Lighter` entry, or with
//! the Shell submenu setting on, `Lighter ▸ Make Lighter / Make Lighter (Aggressive) / Open in
//! Lighter…`. Both read the same `[shell]` keys of the global config.

use lighter_ipc::Mode;
use lighter_shell_ext::{SelectionGroup, ShellAction, ShellMode, ShellSettings};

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
    pub action: Option<&'static str>,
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
    action: None,
};

const MAKE_LIGHTER_AGGRESSIVE: Entry = Entry {
    name: "Lighter::MakeLighterAggressive",
    label: "Make Lighter (Aggressive)",
    tip: "Optimize the selected files with Aggressive intensity",
    mode: Mode::Aggressive,
    action: None,
};

const OPEN_IN_LIGHTER: Entry = Entry {
    name: "Lighter::OpenInLighter",
    label: "Open in Lighter…",
    tip: "Open the selected files in Lighter to inspect and adjust them",
    mode: Mode::Slab,
    action: None,
};

fn to_ipc_mode(mode: ShellMode) -> Mode {
    match mode {
        ShellMode::Instant => Mode::Instant,
        ShellMode::Aggressive => Mode::Aggressive,
        ShellMode::Slab => Mode::Slab,
    }
}

pub(crate) fn layout(settings: ShellSettings, group: Option<SelectionGroup>) -> Layout {
    let action = settings.action_for(group);
    let audio = group == Some(SelectionGroup::Audio);
    if settings.submenu {
        let primary = if matches!(action, ShellAction::Default | ShellAction::Aggressive | ShellAction::Open) {
            MAKE_LIGHTER
        } else {
            Entry {
                label: action.menu_title(audio),
                mode: Mode::Instant,
                action: Some(action.as_str()),
                ..MAKE_LIGHTER
            }
        };
        return Layout::Submenu {
            name: "Lighter::Menu",
            label: "Lighter",
            tip: "Optimize the selected files with Lighter",
            entries: [primary, MAKE_LIGHTER_AGGRESSIVE, OPEN_IN_LIGHTER],
        };
    }
    if action != ShellAction::Default {
        let (mode, slug) = settings.resolve_action(group);
        let label = action.menu_title(audio);
        let tip = match mode {
            ShellMode::Slab => OPEN_IN_LIGHTER.tip,
            ShellMode::Aggressive => MAKE_LIGHTER_AGGRESSIVE.tip,
            ShellMode::Instant => MAKE_LIGHTER.tip,
        };
        return Layout::Single(Entry { label, tip, mode: to_ipc_mode(mode), action: slug, ..MAKE_LIGHTER });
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
        let Layout::Single(entry) = layout(ShellSettings::default(), None) else { panic!("expected one entry") };
        assert_eq!(entry.label, "Make Lighter");
        assert_eq!(entry.mode, Mode::Instant);
        assert_eq!(entry.action, None);
    }

    #[test]
    fn slab_mode_keeps_the_title_and_opens_the_slab() {
        let settings = ShellSettings { mode: ShellMode::Slab, submenu: false, ..ShellSettings::default() };
        let Layout::Single(entry) = layout(settings, None) else { panic!("expected one entry") };
        assert_eq!(entry.label, "Make Lighter");
        assert_eq!(entry.mode, Mode::Slab);
        assert_eq!(entry.action, None);
    }

    #[test]
    fn per_type_action_customizes_matching_selection() {
        let settings = ShellSettings { video_action: ShellAction::Gif, ..ShellSettings::default() };
        let Layout::Single(entry) = layout(settings, Some(SelectionGroup::Video)) else {
            panic!("expected one entry");
        };
        assert_eq!(entry.label, "Compress to GIF");
        assert_eq!(entry.mode, Mode::Instant);
        assert_eq!(entry.action, Some("gif"));

        let Layout::Single(mixed) = layout(settings, None) else { panic!("expected one entry") };
        assert_eq!(mixed.label, "Make Lighter");
        assert_eq!(mixed.action, None);
    }

    #[test]
    fn submenu_mirrors_the_explorer_entries() {
        for mode in [ShellMode::Instant, ShellMode::Slab] {
            let Layout::Submenu { label, entries, .. } =
                layout(ShellSettings { mode, submenu: true, ..ShellSettings::default() }, None)
            else {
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
        let Layout::Submenu { name, entries, .. } = layout(ShellSettings { submenu: true, ..Default::default() }, None)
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
