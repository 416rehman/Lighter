//! The registry's groups and codecs as the slab names them, read once when the engine is up.

use lighter_core::session::Engine;
use lighter_plugin_sdk::groups;

use crate::backend::SurfaceKind;

pub(crate) struct GroupEntry {
    pub name: &'static str,
    pub kind: SurfaceKind,
}

pub(crate) struct CodecEntry {
    pub extensions: &'static [&'static str],
    pub id: &'static str,
    pub name: &'static str,
    pub group: u8,
}

/// Groups and codecs by registry index (equal to cell `group_id` and the cascade's indices).
pub(crate) struct Catalog {
    pub groups: Vec<GroupEntry>,
    pub codecs: Vec<CodecEntry>,
    /// Where files without a group are drawn (unreadable headers).
    pub misc: u8,
}

impl Catalog {
    pub fn new(engine: &Engine) -> Catalog {
        let registry = engine.registry();
        let groups: Vec<GroupEntry> = registry
            .groups()
            .iter()
            .map(|g| GroupEntry {
                name: g.display_name,
                kind: match g.id {
                    groups::IMAGES => SurfaceKind::Image,
                    groups::VIDEO => SurfaceKind::Video,
                    groups::DOCS => SurfaceKind::Document,
                    groups::AUDIO => SurfaceKind::Audio,
                    _ => SurfaceKind::Other,
                },
            })
            .collect();
        let codecs = registry
            .codecs()
            .iter()
            .map(|c| CodecEntry {
                id: c.plugin.id(),
                name: c.plugin.display_name(),
                group: c.group,
                extensions: c.plugin.extensions(),
            })
            .collect();
        let misc = registry.group_by_id(groups::MISC).map_or_else(|| groups.len().saturating_sub(1) as u8, |g| g.index);
        Catalog { groups, codecs, misc }
    }

    /// The group a file is drawn in (`None`: no group, drawn as misc).
    pub fn ui_group(&self, group: Option<u8>) -> u8 {
        group.unwrap_or(self.misc)
    }

    pub fn kind(&self, group: u8) -> SurfaceKind {
        self.groups.get(group as usize).map_or(SurfaceKind::Other, |g| g.kind)
    }

    pub fn codec_index(&self, id: &str) -> Option<u16> {
        self.codecs.iter().position(|c| c.id == id).map(|i| i as u16)
    }
}
