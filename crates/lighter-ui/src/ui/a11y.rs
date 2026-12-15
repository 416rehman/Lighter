//! AccessKit tree: window, controls, the slab, tiles or bands, and a polite live
//! region that announces progress and batch completion.

use crate::measured::{format_change, format_transition};
use accesskit::{
    Action, ActionData, ActionRequest, HasPopup, Live, Node, NodeId, Rect as AkRect, Role, Toggled, TreeId, TreeInfo,
    TreeUpdate,
};
use lighter_core::format::format_file_count;
use lighter_plugin_sdk::bytesize::format_count_grouped;
use lighter_plugin_sdk::{ParamKind, ParamValue};

use super::panel::{AboutItem, FileTab, Stop, Target, Tool};
use super::{Focus, ResultAction, Ui, chrome};
use crate::backend::Scope;
use crate::layout::Rect;
use crate::theme::group_display_name;

pub const WINDOW: NodeId = NodeId(1);
const CONTROLS: [NodeId; 3] = [NodeId(2), NodeId(3), NodeId(4)];
pub const GEAR: NodeId = NodeId(5);
pub const SLAB: NodeId = NodeId(6);
pub const STATUS: NodeId = NodeId(7);
pub const PROGRESS: NodeId = NodeId(8);
pub const COMPARTMENT: NodeId = NodeId(9);
pub const GROUP_TOGGLE: NodeId = NodeId(10);
pub const REMOVE_SELECTED: NodeId = NodeId(11);
pub const ADD_FILES: NodeId = NodeId(12);
const BAND_BASE: u64 = 0x100;
const BATCH_BASE: u64 = 0x10;
const TILE_BASE: u64 = 0x1000;
/// Compartment nodes: fixed ones, About items, tabs, chips, then parameters (64 ids each:
/// the parameter, then its options).
const PANEL_BASE: u64 = 0x2_0000;
const RESET: u64 = 1;
const APPLY: u64 = 2;
const DISCARD: u64 = 9;
const COMBINE_PDF: u64 = 10;
const INPUT: u64 = 3;
const TABS: u64 = 4;
const MORE: u64 = 5;
const STATUS_TEXT: u64 = 6;
const CHIPS: u64 = 7;
const CHIP_MORE: u64 = 8;
const ABOUT_BASE: u64 = 0x10;
const RESULT_NAME: u64 = 0x20;
const COPY_ERROR: u64 = 0x30;
const ORIGINAL_NAME: u64 = 0x31;
const RESULT_MORE: u64 = 0x2a;
const PLAY_TRIM: u64 = 0x2b;
const FILE_TABS: u64 = 0x2d;
const RESULT_MENU: u64 = 0x2e;
const FILE_TAB_BASE: u64 = 0x38;
const RESULT_BASE: u64 = RESULT_NAME + 1;
const TAB_BASE: u64 = 0x40;
const CHIP_BASE: u64 = 0x1000;
const TOOL_BASE: u64 = 0x7000;
const RESIZE_SUMMARY: u64 = 0x7800;
const RESOLUTION_BASE: u64 = RESIZE_SUMMARY + 1;
const PARAM_BASE: u64 = 0x8000;
const PARAM_IDS: u64 = 64;
const ABOUT_ITEMS: [AboutItem; 6] = [
    AboutItem::Version,
    AboutItem::License,
    AboutItem::Notices,
    AboutItem::Settings,
    AboutItem::Releases,
    AboutItem::Formats,
];

fn tile_id(i: usize) -> NodeId {
    NodeId(TILE_BASE + i as u64)
}

fn panel_id(offset: u64) -> NodeId {
    NodeId(PANEL_BASE + offset)
}

fn param_id(p: usize, option: Option<usize>) -> NodeId {
    panel_id(PARAM_BASE + p as u64 * PARAM_IDS + option.map_or(0, |o| 1 + o as u64))
}

fn about_index(item: AboutItem) -> u64 {
    ABOUT_ITEMS.iter().position(|&a| a == item).unwrap_or(0) as u64
}

/// What a compartment node stands for.
#[derive(Clone, Copy, Debug, PartialEq)]
enum PanelNode {
    Stop(Stop, Option<Target>),
    Chip(usize),
    Tab(usize),
    Option(usize, usize),
}

fn panel_node(id: NodeId) -> Option<PanelNode> {
    let off = id.0.checked_sub(PANEL_BASE)?;
    Some(match off {
        RESET => PanelNode::Stop(Stop::Reset, Some(Target::Reset)),
        COMBINE_PDF => PanelNode::Stop(Stop::CombinePdf, Some(Target::CombinePdf)),
        COPY_ERROR => PanelNode::Stop(Stop::CopyError, Some(Target::CopyError)),
        RESULT_MORE => PanelNode::Stop(Stop::ResultMore, Some(Target::ResultMore)),
        PLAY_TRIM => PanelNode::Stop(Stop::PlayTrim, Some(Target::PlayTrim)),
        APPLY => PanelNode::Stop(Stop::Apply, Some(Target::Apply)),
        DISCARD => PanelNode::Stop(Stop::Discard, Some(Target::Discard)),
        INPUT => PanelNode::Stop(Stop::Input, None),
        TABS => PanelNode::Stop(Stop::Tabs, None),
        MORE => PanelNode::Stop(Stop::More, Some(Target::More)),
        CHIP_MORE => PanelNode::Stop(Stop::Chips, Some(Target::ChipMore)),
        o if (ABOUT_BASE..ABOUT_BASE + ABOUT_ITEMS.len() as u64).contains(&o) => {
            let item = ABOUT_ITEMS[(o - ABOUT_BASE) as usize];
            PanelNode::Stop(Stop::About(item), Some(Target::About(item)))
        }
        o if (RESULT_BASE..RESULT_BASE + ResultAction::ALL.len() as u64).contains(&o) => {
            let action = ResultAction::ALL[(o - RESULT_BASE) as usize];
            PanelNode::Stop(Stop::Result(action), Some(Target::Result(action)))
        }
        o if (FILE_TAB_BASE..FILE_TAB_BASE + FileTab::ALL.len() as u64).contains(&o) => {
            let tab = FileTab::ALL[(o - FILE_TAB_BASE) as usize];
            PanelNode::Stop(Stop::FileTab(tab), Some(Target::FileTab(tab)))
        }
        o if (TAB_BASE..CHIP_BASE).contains(&o) => PanelNode::Tab((o - TAB_BASE) as usize),
        o if (TOOL_BASE..TOOL_BASE + Tool::ALL.len() as u64).contains(&o) => {
            let action = Tool::ALL[(o - TOOL_BASE) as usize];
            PanelNode::Stop(Stop::Tool(action), Some(Target::Tool(action)))
        }
        o if (RESOLUTION_BASE..RESOLUTION_BASE + super::panel::resize::PRESETS.len() as u64).contains(&o) => {
            let i = (o - RESOLUTION_BASE) as usize;
            PanelNode::Stop(Stop::Resolution(i), Some(Target::Resolution(i)))
        }
        o if (CHIP_BASE..TOOL_BASE).contains(&o) => PanelNode::Chip((o - CHIP_BASE) as usize),
        o if o >= PARAM_BASE => {
            let p = ((o - PARAM_BASE) / PARAM_IDS) as usize;
            match (o - PARAM_BASE) % PARAM_IDS {
                0 => PanelNode::Stop(Stop::Param(p), Some(Target::Value(p))),
                k => PanelNode::Option(p, k as usize - 1),
            }
        }
        _ => return None,
    })
}

// A file action commits the whole draft, including changes on other tabs.
fn apply_label(count: u64) -> String {
    match count {
        0 => "Apply all changes".to_owned(),
        1 => "Apply all changes to 1 file".to_owned(),
        n => format!("Apply all changes to {} files", format_count_grouped(n)),
    }
}

impl Ui {
    fn ak_rect(&self, r: Rect) -> AkRect {
        let s = f64::from(self.scale);
        AkRect {
            x0: f64::from(r.x) * s,
            y0: f64::from(r.y) * s,
            x1: f64::from(r.right()) * s,
            y1: f64::from(r.bottom()) * s,
        }
    }

    fn focus_node(&self) -> NodeId {
        match self.focus {
            Some(Focus::Control(c)) => CONTROLS[chrome::Control::ALL.iter().position(|&x| x == c).unwrap_or(0)],
            Some(Focus::Gear) => GEAR,
            Some(Focus::AddFiles) => ADD_FILES,
            Some(Focus::GroupToggle) => GROUP_TOGGLE,
            Some(Focus::RemoveSelected) => REMOVE_SELECTED,
            Some(Focus::Batch(a)) => NodeId(BATCH_BASE + a as u64),
            Some(Focus::Slab) => SLAB,
            Some(Focus::Tile(i)) if i < self.tiles.len() => tile_id(i),
            Some(Focus::Panel(stop)) => match stop {
                Stop::Reset => panel_id(RESET),
                Stop::CombinePdf => panel_id(COMBINE_PDF),
                Stop::Apply => panel_id(APPLY),
                Stop::Discard => panel_id(DISCARD),
                Stop::Input => panel_id(INPUT),
                Stop::Tabs => panel_id(TAB_BASE + self.panel.tabs().1 as u64),
                Stop::Chips => self.panel.focused_chip().map_or(panel_id(CHIPS), |i| panel_id(CHIP_BASE + i as u64)),
                Stop::More => panel_id(MORE),
                Stop::About(item) => panel_id(ABOUT_BASE + about_index(item)),
                Stop::Result(action) => panel_id(RESULT_BASE + action as u64),
                Stop::ResultMore => panel_id(RESULT_MORE),
                Stop::FileTab(tab) => panel_id(FILE_TAB_BASE + tab as u64),
                Stop::Tool(tool) => panel_id(TOOL_BASE + tool as u64),
                Stop::PlayTrim => panel_id(PLAY_TRIM),
                Stop::Resolution(i) => panel_id(RESOLUTION_BASE + i as u64),
                Stop::CopyError => panel_id(COPY_ERROR),
                Stop::Param(p) => param_id(p, None),
            },
            _ => WINDOW,
        }
    }

    /// The compartment's nodes: a group named by its header holding its buttons,
    /// the filter input and type chips, the tabs, and one control per parameter.
    fn panel_nodes(&self, nodes: &mut Vec<(NodeId, Node)>) -> Option<NodeId> {
        let area = self.compartment_rect()?;
        if !self.panel.is_open() {
            return None;
        }
        let top = area.y;
        let at = |r: Rect| self.ak_rect(Rect::new(r.x, r.y + top, r.w, r.h));
        let bounds = |n: &mut Node, r: Option<Rect>| {
            if let Some(r) = r {
                n.set_bounds(at(r));
            }
        };
        let mut group = Node::new(Role::Group);
        group.set_label(self.panel.header_text());
        if self.panel.is_global() {
            group.set_description("Global defaults are saved automatically for future files.");
        }
        group.set_bounds(self.ak_rect(area));
        let mut children = Vec::new();
        let mut push = |nodes: &mut Vec<(NodeId, Node)>, id: NodeId, node: Node| {
            nodes.push((id, node));
            children.push(id);
        };

        if let Some(filter) = self.panel.filter() {
            let mut input = Node::new(Role::SearchInput);
            input.set_label("Filter types and files");
            input.set_value(filter.query());
            input.set_placeholder(format!(
                "Filter {} types or {} files",
                filter.chips().len(),
                format_count_grouped(self.file_count() as u64)
            ));
            bounds(&mut input, self.panel.stop_rect(Stop::Input));
            input.add_action(Action::Focus);
            input.add_action(Action::SetValue);
            push(nodes, panel_id(INPUT), input);
            let mut chips = Node::new(Role::Toolbar);
            chips.set_label("File types");
            let mut ids = Vec::new();
            for &i in self.panel.chip_order() {
                let Some(c) = filter.chips().get(i) else { continue };
                let mut chip = Node::new(Role::Button);
                chip.set_label(format!("{}, {}", c.name, format_file_count(c.files)));
                chip.set_toggled(if filter.selected() == Some(c.id.as_str()) { Toggled::True } else { Toggled::False });
                bounds(&mut chip, self.panel.target_rect(Target::Chip(i)));
                chip.add_action(Action::Click);
                chip.add_action(Action::Focus);
                let id = panel_id(CHIP_BASE + i as u64);
                nodes.push((id, chip));
                ids.push(id);
            }
            let hidden = self.panel.chips_hidden();
            if hidden > 0 {
                let mut more = Node::new(Role::Button);
                more.set_label(format!("Show {} more types", format_count_grouped(hidden as u64)));
                bounds(&mut more, self.panel.target_rect(Target::ChipMore));
                more.add_action(Action::Click);
                let id = panel_id(CHIP_MORE);
                nodes.push((id, more));
                ids.push(id);
            }
            chips.set_children(ids);
            push(nodes, panel_id(CHIPS), chips);
        }

        let (tabs, active) = self.panel.tabs();
        if self.panel.is_global() && !tabs.is_empty() {
            let mut list = Node::new(Role::TabList);
            list.set_label("Global defaults");
            let mut ids = Vec::new();
            for (i, t) in tabs.iter().enumerate() {
                let mut tab = Node::new(Role::Tab);
                tab.set_label(t.label.clone());
                tab.set_selected(i == active);
                bounds(&mut tab, self.panel.target_rect(Target::Tab(i)));
                tab.add_action(Action::Click);
                tab.add_action(Action::Focus);
                let id = panel_id(TAB_BASE + i as u64);
                nodes.push((id, tab));
                ids.push(id);
            }
            list.set_children(ids);
            push(nodes, panel_id(TABS), list);
        }

        if let Some(message) = self.panel.error_text() {
            let mut error = Node::new(Role::Button);
            error.set_label("Copy error message");
            error.set_description(message);
            bounds(&mut error, self.panel.error_rect());
            error.add_action(Action::Click);
            error.add_action(Action::Focus);
            push(nodes, panel_id(COPY_ERROR), error);
        }
        let categorized = matches!(self.panel.scope(), Some(Scope::File(_) | Scope::Selection { .. }));
        let mut menu_items = Vec::new();
        let primary = self.panel.result().or_else(|| self.panel.original()).map(|result| result.actions());
        for result in [self.panel.result(), self.panel.original()].into_iter().flatten() {
            let mut label = Node::new(Role::Label);
            label.set_value(format!("{}, {}, {}", result.heading, result.name, result.size));
            push(nodes, panel_id(if result.original { ORIGINAL_NAME } else { RESULT_NAME }), label);
        }
        if primary.is_some() || self.panel.saved_count() > 0 {
            for action in ResultAction::ALL {
                let Some(rect) = self.panel.stop_rect(Stop::Result(action)) else { continue };
                let in_menu = self.panel.more_open()
                    && action != ResultAction::UseResult
                    && !primary.is_some_and(|[open, reveal, _]| action == open || action == reveal);
                let mut button = Node::new(if in_menu { Role::MenuItem } else { Role::Button });
                let group = action == ResultAction::UseResult && primary.is_none();
                button.set_label(if group { "Use saved results" } else { action.label() });
                if group {
                    let count = self.panel.saved_count();
                    button.set_description(format!(
                        "Edit {} saved {} in Lighter",
                        count,
                        if count == 1 { "file" } else { "files" }
                    ));
                } else if let Some(res) = if action.original() { self.panel.original() } else { self.panel.result() } {
                    if action == ResultAction::UseResult {
                        button.set_description(if res.count > 1 {
                            format!("Edit all {} saved files in Lighter", res.count)
                        } else {
                            format!("Edit {} in Lighter", res.name)
                        });
                    } else {
                        button.set_description(res.name.clone());
                    }
                }
                button.set_bounds(at(rect));
                button.add_action(Action::Click);
                button.add_action(Action::Focus);
                let id = panel_id(RESULT_BASE + action as u64);
                if in_menu {
                    nodes.push((id, button));
                    menu_items.push(id);
                } else {
                    push(nodes, id, button);
                }
            }
        }
        if let Some(rect) = self.panel.stop_rect(Stop::ResultMore) {
            let mut more = Node::new(Role::Button);
            more.set_label("More file actions");
            more.set_has_popup(HasPopup::Menu);
            more.set_expanded(self.panel.more_open());
            more.set_bounds(at(rect));
            more.add_action(Action::Click);
            more.add_action(Action::Focus);
            push(nodes, panel_id(RESULT_MORE), more);
        }
        if !menu_items.is_empty() {
            let mut menu = Node::new(Role::Menu);
            menu.set_label("File actions");
            menu.set_children(menu_items);
            push(nodes, panel_id(RESULT_MENU), menu);
        }
        if categorized || self.panel.is_global() {
            let mut ids = Vec::new();
            for tab in FileTab::ALL {
                let Some(rect) = self.panel.stop_rect(Stop::FileTab(tab)) else { continue };
                let mut node = Node::new(Role::Tab);
                node.set_label(tab.label());
                node.set_selected(self.panel.file_tab() == tab);
                node.set_bounds(at(rect));
                node.add_action(Action::Focus);
                node.add_action(Action::Click);
                let id = panel_id(FILE_TAB_BASE + tab as u64);
                nodes.push((id, node));
                ids.push(id);
            }
            if !ids.is_empty() {
                let mut list = Node::new(Role::TabList);
                list.set_label("File settings");
                list.set_children(ids);
                push(nodes, panel_id(FILE_TABS), list);
            }
        }
        if matches!(self.panel.scope(), Some(Scope::File(_))) {
            let play = if self.panel.playing_trim() { "Pause trim preview" } else { "Play trim preview" };
            let info = self.panel.plan_status();
            if !info.is_empty() {
                let mut status = Node::new(Role::Label);
                status.set_value(info);
                push(nodes, panel_id(TOOL_BASE + Tool::ALL.len() as u64), status);
            }
            for tool in Tool::ALL {
                let Some(rect) = self.panel.stop_rect(Stop::Tool(tool)) else { continue };
                let Some(label) = self.panel.tool_label(tool) else { continue };
                let mut node = Node::new(if tool == Tool::Range { Role::TextInput } else { Role::Button });
                if tool == Tool::Range {
                    node.set_label("Pages");
                    node.set_value(self.panel.page_range());
                } else {
                    node.set_label(label);
                }
                node.set_description(tool.help());
                node.set_bounds(at(rect));
                node.add_action(Action::Focus);
                node.add_action(Action::Click);
                push(nodes, panel_id(TOOL_BASE + tool as u64), node);
            }
            if let Some(rect) = self.panel.stop_rect(Stop::PlayTrim) {
                let mut button = Node::new(Role::Button);
                button.set_label(play);
                button.set_bounds(at(rect));
                button.add_action(Action::Click);
                button.add_action(Action::Focus);
                push(nodes, panel_id(PLAY_TRIM), button);
            }
        }
        for (i, preset) in super::panel::resize::PRESETS.iter().enumerate() {
            let Some(rect) = self.panel.stop_rect(Stop::Resolution(i)) else { continue };
            let mut button = Node::new(Role::Button);
            button.set_label(preset.name);
            button.set_description(preset.help);
            button.set_toggled(if self.panel.resolution_selected() == Some(i) {
                Toggled::True
            } else {
                Toggled::False
            });
            button.set_bounds(at(rect));
            button.add_action(Action::Click);
            button.add_action(Action::Focus);
            push(nodes, panel_id(RESOLUTION_BASE + i as u64), button);
        }
        if let Some(summary) = self.panel.resize_summary() {
            let mut label = Node::new(Role::Label);
            label.set_value(summary);
            push(nodes, panel_id(RESIZE_SUMMARY), label);
        }
        if self.panel.stop_rect(Stop::Reset).is_some() {
            let mut reset = Node::new(Role::Button);
            reset.set_label(self.panel.reset_label());
            reset.set_description(self.panel.reset_help());
            if !self.panel.has_overrides() {
                reset.set_disabled();
            }
            bounds(&mut reset, self.panel.stop_rect(Stop::Reset));
            reset.add_action(Action::Click);
            reset.add_action(Action::Focus);
            push(nodes, panel_id(RESET), reset);
        }
        if let Some(rect) = self.panel.stop_rect(Stop::CombinePdf) {
            let mut button = Node::new(Role::Button);
            button.set_label("Combine to PDF");
            button.set_bounds(at(rect));
            button.add_action(Action::Click);
            button.add_action(Action::Focus);
            push(nodes, panel_id(COMBINE_PDF), button);
        }
        if let Some(count) = self.panel.pending() {
            let label = apply_label(count);
            for (id, stop, label) in
                [(DISCARD, Stop::Discard, "Discard all changes"), (APPLY, Stop::Apply, label.as_str())]
            {
                let Some(rect) = self.panel.stop_rect(stop) else { continue };
                let mut node = Node::new(Role::Button);
                if categorized && stop == Stop::Apply {
                    node.set_label(self.panel.apply_label());
                    node.set_description(self.panel.save_hint());
                } else {
                    node.set_label(label);
                }
                node.set_bounds(at(rect));
                node.add_action(Action::Click);
                node.add_action(Action::Focus);
                push(nodes, panel_id(id), node);
            }
        } else if let Some(rerun) = self.panel.rerun_label()
            && let Some(rect) = self.panel.stop_rect(Stop::Apply)
        {
            let mut node = Node::new(Role::Button);
            node.set_label(rerun);
            node.set_description(self.panel.save_hint());
            node.set_bounds(at(rect));
            node.add_action(Action::Click);
            node.add_action(Action::Focus);
            push(nodes, panel_id(APPLY), node);
        }
        if let Some(status) = self.panel.status() {
            // A label's text is its value: screen readers name it from there.
            let mut label = Node::new(Role::Label);
            label.set_value(status);
            push(nodes, panel_id(STATUS_TEXT), label);
        }

        if let Some(about) = self.panel.about() {
            for item in ABOUT_ITEMS {
                let (role, label) = match item {
                    AboutItem::Version => (Role::Button, "Copy version".to_owned()),
                    AboutItem::Formats => (
                        Role::Button,
                        if self.panel.formats.is_empty() {
                            "List supported file types".into()
                        } else {
                            "Hide supported file types".into()
                        },
                    ),
                    AboutItem::License => (Role::Label, format!("License: {}", about.license)),
                    AboutItem::Notices if about.notices.is_some() => (Role::Button, "Open third-party notices".into()),
                    AboutItem::Settings if about.settings_file.is_some() => (Role::Button, "Show settings file".into()),
                    AboutItem::Releases => (Role::Link, "Open releases page".into()),
                    AboutItem::Notices | AboutItem::Settings => continue,
                };
                let mut n = Node::new(role);
                if role == Role::Label {
                    n.set_value(label);
                } else {
                    n.set_label(label);
                }
                if item == AboutItem::Version {
                    n.set_description(about.version.clone());
                }
                if item == AboutItem::Formats && !self.panel.formats.is_empty() {
                    n.set_description(
                        self.panel
                            .formats
                            .iter()
                            .map(|(group, values)| format!("{group} – {}", values.join(", ")))
                            .collect::<Vec<_>>()
                            .join(". "),
                    );
                }
                if role != Role::Label {
                    n.add_action(Action::Click);
                    n.add_action(Action::Focus);
                }
                bounds(&mut n, self.panel.target_rect(Target::About(item)));
                push(nodes, panel_id(ABOUT_BASE + about_index(item)), n);
            }
        }

        let explicit_shown = !self.panel.is_global();
        for (p, row) in self.panel.rows().iter().enumerate() {
            // A file keeps all of its settings while switching tabs. Expose only the visible
            // ones, including the numeric start and end fields for the trim handles.
            if (categorized || self.panel.is_global()) && self.panel.stop_rect(Stop::Param(p)).is_none() {
                continue;
            }
            let shown = super::panel::controls::row_display(row);
            if !self.panel.available(p) {
                let mut node = Node::new(Role::Label);
                node.set_label(row.def.label);
                node.set_value(shown);
                node.set_disabled();
                bounds(&mut node, self.panel.stop_rect(Stop::Param(p)));
                push(nodes, param_id(p, None), node);
                continue;
            }
            let mut n;
            if self.panel.is_strip(p) {
                n = Node::new(Role::RadioGroup);
                let mut ids = Vec::new();
                for (o, word) in super::panel::controls::options(&row.def).iter().enumerate() {
                    if self.panel.target_rect(Target::Option(p, o)).is_none() {
                        continue;
                    }
                    let mut option = Node::new(Role::RadioButton);
                    option.set_label(*word);
                    let selected = self.panel.selected_option(p) == Some(o);
                    option.set_toggled(if selected { Toggled::True } else { Toggled::False });
                    bounds(&mut option, self.panel.target_rect(Target::Option(p, o)));
                    option.add_action(Action::Click);
                    let id = param_id(p, Some(o));
                    nodes.push((id, option));
                    ids.push(id);
                }
                n.set_children(ids);
            } else {
                n = Node::new(Role::SpinButton);
                n.set_value(shown.clone());
                if let (ParamKind::Number { min, max, step, .. }, ParamValue::Number(v)) = (&row.def.kind, row.value) {
                    n.set_numeric_value(v);
                    n.set_min_numeric_value(*min);
                    n.set_max_numeric_value(*max);
                    n.set_numeric_value_step(*step);
                }
                if row.def.key == "max_size"
                    && let ParamValue::Number(percent) = row.value
                {
                    n.set_numeric_value(percent);
                    n.set_min_numeric_value(1.0);
                    n.set_max_numeric_value(100.0);
                    n.set_numeric_value_step(1.0);
                }
                n.add_action(Action::Increment);
                n.add_action(Action::Decrement);
                n.add_action(Action::Click);
                if matches!(row.def.kind, ParamKind::Number { .. } | ParamKind::ByteSize { .. }) {
                    n.add_action(Action::SetValue);
                }
            }
            n.set_label(row.def.label);
            let origin = if explicit_shown && row.explicit { "set here" } else { "inherited" };
            let explanation = self.panel.setting_help(p);
            n.set_description(format!("{explanation} {origin}"));
            n.add_action(Action::Focus);
            bounds(&mut n, self.panel.stop_rect(Stop::Param(p)));
            push(nodes, param_id(p, None), n);
        }
        if self.panel.stops().contains(&Stop::More) {
            let mut more = Node::new(Role::Button);
            more.set_label("Show more settings");
            bounds(&mut more, self.panel.stop_rect(Stop::More));
            more.add_action(Action::Click);
            more.add_action(Action::Focus);
            push(nodes, panel_id(MORE), more);
        }
        group.set_children(children);
        nodes.push((COMPARTMENT, group));
        Some(COMPARTMENT)
    }

    /// One-sentence summary for the live region.
    pub fn status_text(&self) -> String {
        if self.paste_job.is_some() {
            return "Processing clipboard…".into();
        }
        if let Some(n) = &self.notice {
            return n.text.clone();
        }
        if let Some(warning) = &self.unsupported {
            return warning.text.clone();
        }
        let t = &self.totals;
        if t.files == 0 {
            return if self.tier == crate::layout::Tier::Idle {
                format!("Ready. {}. Press Enter to browse.", super::idle::HINT)
            } else {
                String::new()
            };
        }
        let files = format_file_count(t.files);
        if super::caption::show_pending(*t, self.batch) && self.has_pending_edits() {
            return "Unsaved changes".into();
        }
        match self.batch {
            Some(crate::backend::RunState::Paused) => return format!("Paused. {files}"),
            Some(crate::backend::RunState::Ready) => return format!("Ready. {files}"),
            Some(crate::backend::RunState::Stopped) => return format!("Stopped. {files}"),
            _ => {}
        }
        // The live region announces only phase changes; running progress lives on the
        // progress node, which screen readers read on demand instead of every tick.
        if t.finished >= t.files && !t.discovering {
            if t.failed > 0 {
                return format!("{files}, {} failed", t.failed);
            }
            format!(
                "Done. {files}, {}, {}",
                format_transition(t.bytes_in, t.bytes_out),
                format_change(t.bytes_in, t.bytes_out)
            )
        } else {
            format!("Compressing {files}")
        }
    }

    /// Whole percent of finished files, while a session runs.
    pub(crate) fn progress_percent(&self) -> Option<u8> {
        let t = &self.totals;
        (t.files > 0 && (t.finished < t.files || t.discovering))
            .then(|| (t.finished.min(t.files) * 100 / t.files.max(1)) as u8)
    }

    /// The full tree (AccessKit replaces nodes wholesale; a few hundred nodes at most).
    pub fn accessibility_tree(&self) -> TreeUpdate {
        let mut nodes: Vec<(NodeId, Node)> = Vec::new();
        let mut window = Node::new(Role::Window);
        window.set_label("Lighter");
        let mut children = Vec::new();

        for (i, c) in chrome::Control::ALL.iter().enumerate() {
            let mut b = Node::new(Role::Button);
            let label = if cfg!(windows) && *c == chrome::Control::Zoom && !self.mode.resizable() {
                "Restore"
            } else {
                c.label()
            };
            b.set_label(label);
            b.set_bounds(self.ak_rect(chrome::control_target(*c, self.size.0, self.hit_params())));
            b.add_action(Action::Click);
            b.add_action(Action::Focus);
            nodes.push((CONTROLS[i], b));
            children.push(CONTROLS[i]);
        }
        let mut g = Node::new(Role::Button);
        g.set_label("Settings");
        g.set_bounds(self.ak_rect(chrome::gear_target(self.size.0, self.touch)));
        g.add_action(Action::Click);
        g.add_action(Action::Focus);
        nodes.push((GEAR, g));
        children.push(GEAR);
        if let Some(r) = chrome::add_files_target(self.size, self.hit_params()) {
            let mut button = Node::new(Role::Button);
            button.set_label("Add files");
            button.set_bounds(self.ak_rect(r));
            button.add_action(Action::Click);
            button.add_action(Action::Focus);
            nodes.push((ADD_FILES, button));
            children.push(ADD_FILES);
        }
        for (action, r) in chrome::batch_targets(self.size, self.hit_params()) {
            let id = NodeId(BATCH_BASE + action as u64);
            let mut button = Node::new(Role::Button);
            button.set_label(self.batch_help(action));
            button.set_bounds(self.ak_rect(r));
            button.add_action(Action::Click);
            button.add_action(Action::Focus);
            nodes.push((id, button));
            children.push(id);
        }
        if let Some(r) = chrome::remove_selected_target(self.size, self.hit_params()) {
            let mut button = Node::new(Role::Button);
            button.set_label("Remove selected files");
            button.set_bounds(self.ak_rect(r));
            button.add_action(Action::Click);
            button.add_action(Action::Focus);
            nodes.push((REMOVE_SELECTED, button));
            children.push(REMOVE_SELECTED);
        }
        if let Some(r) = chrome::group_toggle_target(self.size, self.hit_params()) {
            let mut button = Node::new(Role::Button);
            button.set_label("Group files by type");
            button.set_toggled(if self.grouped_tiles { Toggled::True } else { Toggled::False });
            button.set_bounds(self.ak_rect(r));
            button.add_action(Action::Click);
            button.add_action(Action::Focus);
            nodes.push((GROUP_TOGGLE, button));
            children.push(GROUP_TOGGLE);
        }

        let slab_rect = self.ak_rect(self.content_rect());
        if self.tier == crate::layout::Tier::Idle {
            let mut s = Node::new(Role::Button);
            s.set_label("Browse files");
            s.set_description(super::idle::HINT);
            s.set_bounds(slab_rect);
            s.add_action(Action::Click);
            s.add_action(Action::Focus);
            nodes.push((SLAB, s));
        } else if self.tier.is_per_file() {
            let mut list = Node::new(Role::List);
            list.set_label(format_file_count(self.tiles.len() as u64));
            list.set_bounds(slab_rect);
            let mut items = Vec::with_capacity(self.tiles.len());
            for (i, t) in self.tiles.iter().enumerate() {
                let mut item = Node::new(Role::ListItem);
                let cell = self.mirror.get(t.index).unwrap_or_default();
                let label = t
                    .info
                    .as_ref()
                    .map_or_else(|| format!("File {}", i + 1), |info| super::tiles::accessible_name(info, cell));
                item.set_label(label);
                item.set_bounds(self.ak_rect(t.current_rect()));
                item.add_action(Action::Focus);
                item.add_action(Action::Click);
                // Expanded while its FILE settings show in the compartment.
                let open = self.panel.scope() == Some(&Scope::File(t.index));
                item.set_expanded(open);
                item.add_action(if open { Action::Collapse } else { Action::Expand });
                nodes.push((tile_id(i), item));
                items.push(tile_id(i));
            }
            list.set_children(items);
            self.expandable_session(&mut list);
            nodes.push((SLAB, list));
        } else {
            let mut group = Node::new(Role::Group);
            group.set_label(format_file_count(self.totals.files));
            group.set_bounds(slab_rect);
            let mut bands = Vec::new();
            for (g, count) in self.mosaic.group_counts() {
                let id = NodeId(BAND_BASE + u64::from(g));
                let mut b = Node::new(Role::Group);
                let summary = self.groups.iter().find(|s| s.group == g);
                let name = summary.map_or_else(|| group_display_name(g).to_owned(), |s| s.name.clone());
                let savings =
                    summary.map(|s| format!(", {}", format_change(s.bytes_in, s.bytes_out))).unwrap_or_default();
                b.set_label(format!("{} {name}{savings}", format_count_grouped(count)));
                if let Some((_, r)) = self.mosaic.band_rects().find(|&(group, _)| group == g) {
                    b.set_bounds(self.ak_rect(r));
                }
                // Opens the group's session settings, as a click on the band does; expanded
                // while they show.
                b.add_action(Action::Click);
                let open = self.panel.scope() == Some(&super::band_scope(g));
                b.set_expanded(open);
                b.add_action(if open { Action::Collapse } else { Action::Expand });
                nodes.push((id, b));
                bands.push(id);
            }
            group.set_children(bands);
            self.expandable_session(&mut group);
            nodes.push((SLAB, group));
        }
        children.push(SLAB);

        if let Some(id) = self.panel_nodes(&mut nodes) {
            children.push(id);
        }

        let mut status = Node::new(Role::Status);
        status.set_label(self.status_text());
        status.set_live(Live::Polite);
        nodes.push((STATUS, status));
        children.push(STATUS);
        if let Some(pct) = self.progress_percent() {
            let mut progress = Node::new(Role::ProgressIndicator);
            progress.set_label("Compression progress");
            progress.set_numeric_value(f64::from(pct));
            progress.set_min_numeric_value(0.0);
            progress.set_max_numeric_value(100.0);
            nodes.push((PROGRESS, progress));
            children.push(PROGRESS);
        }

        window.set_children(children);
        nodes.push((WINDOW, window));
        TreeUpdate { nodes, tree: Some(TreeInfo::new(WINDOW)), tree_id: TreeId::ROOT, focus: self.focus_node() }
    }

    /// Executes an assistive-technology action on a compartment node.
    fn panel_action(&mut self, node: PanelNode, request: &ActionRequest) {
        let now = self.now;
        let focus = match node {
            PanelNode::Stop(stop, _) => Some(stop),
            PanelNode::Chip(_) => Some(Stop::Chips),
            PanelNode::Tab(_) => Some(Stop::Tabs),
            PanelNode::Option(p, _) => Some(Stop::Param(p)),
        };
        // A screen reader can still send an action for the previous tab or a closed menu.
        if let Some(stop) = focus
            && (matches!(
                stop,
                Stop::Resolution(_)
                    | Stop::FileTab(_)
                    | Stop::Tool(_)
                    | Stop::Result(_)
                    | Stop::ResultMore
                    | Stop::PlayTrim
            ) || matches!(stop, Stop::Param(_)) && matches!(self.panel.scope(), Some(Scope::File(_))))
            && self.panel.stop_rect(stop).is_none()
        {
            return;
        }
        let target = match node {
            PanelNode::Stop(_, t) => t,
            PanelNode::Chip(i) => Some(Target::Chip(i)),
            PanelNode::Tab(i) => Some(Target::Tab(i)),
            PanelNode::Option(p, o) => Some(Target::Option(p, o)),
        };
        let backend = &mut *self.backend;
        match (request.action, node) {
            (Action::Focus, _) => {
                if let PanelNode::Chip(i) = node {
                    self.panel.focus_chip(i);
                }
                self.focus = focus.map(Focus::Panel);
                self.focus_visible = true;
            }
            (Action::Click, _) => {
                if let Some(t) = target {
                    self.panel.activate(t, backend, now);
                }
            }
            (Action::Increment | Action::Decrement, PanelNode::Stop(Stop::Param(p), _)) => {
                let delta = if request.action == Action::Increment { 1 } else { -1 };
                self.panel.step_value(p, delta, backend);
            }
            (Action::SetValue, PanelNode::Stop(Stop::Param(p), _)) => {
                let text = match &request.data {
                    Some(ActionData::Value(v)) => v.to_string(),
                    Some(ActionData::NumericValue(v))
                        if self.panel.rows().get(p).is_some_and(|row| {
                            row.def.key == "max_size" && matches!(row.value, ParamValue::Number(_))
                        }) =>
                    {
                        format!("{v}%")
                    }
                    Some(ActionData::NumericValue(v)) => v.to_string(),
                    _ => return,
                };
                self.panel.set_value_text(p, &text, backend);
            }
            (Action::SetValue, PanelNode::Stop(Stop::Input, _)) => {
                if let Some(ActionData::Value(v)) = &request.data {
                    self.panel.set_query(v);
                }
            }
            _ => return,
        }
        self.redraw |= self.panel.take_redraw();
        self.a11y_dirty = true;
    }

    /// The session's files expand into SESSION · ALL (what Ctrl+A opens).
    fn expandable_session(&self, node: &mut Node) {
        let open = self.panel.scope() == Some(&Scope::SessionAll);
        node.set_expanded(open);
        node.add_action(if open { Action::Collapse } else { Action::Expand });
    }

    /// The settings scope the slab, a tile or a band node opens (Expand), if `target` is one.
    fn expandable_scope(&self, target: NodeId) -> Option<Scope> {
        if target == SLAB {
            return (self.tier != crate::layout::Tier::Idle && self.file_count() > 0).then_some(Scope::SessionAll);
        }
        if let Some(i) = target.0.checked_sub(TILE_BASE).filter(|_| target.0 < PANEL_BASE) {
            return self.tiles.get(i as usize).map(|t| Scope::File(t.index));
        }
        let g = target.0.checked_sub(BAND_BASE).filter(|&g| g <= u64::from(u8::MAX))?;
        (self.shows_mosaic() && self.mosaic.group_counts().any(|(group, _)| u64::from(group) == g))
            .then(|| super::band_scope(g as u8))
    }

    /// Executes an assistive-technology action.
    pub fn accessibility_action(&mut self, request: &ActionRequest) {
        let target = request.target_node;
        if let Some(node) = panel_node(target).filter(|_| self.panel.is_open()) {
            self.panel_action(node, request);
            return;
        }
        if let Some(scope) = self.expandable_scope(target) {
            let band = (BAND_BASE..TILE_BASE).contains(&target.0);
            match request.action {
                Action::Expand => return self.open_scope(scope),
                Action::Collapse => {
                    if self.panel.scope() == Some(&scope) {
                        self.close_panel();
                    }
                    return;
                }
                Action::Click if band => return self.open_scope(scope),
                // A tile's Focus and Click (open the file location) follow.
                _ => {}
            }
        }
        let focus = if let Some(i) = CONTROLS.iter().position(|&c| c == target) {
            Some(Focus::Control(chrome::Control::ALL[i]))
        } else if target == GEAR {
            Some(Focus::Gear)
        } else if target == ADD_FILES && chrome::add_files_target(self.size, self.hit_params()).is_some() {
            Some(Focus::AddFiles)
        } else if target == REMOVE_SELECTED && chrome::remove_selected_target(self.size, self.hit_params()).is_some() {
            Some(Focus::RemoveSelected)
        } else if target == GROUP_TOGGLE && chrome::group_toggle_target(self.size, self.hit_params()).is_some() {
            Some(Focus::GroupToggle)
        } else if let Some((action, _)) =
            chrome::batch_targets(self.size, self.hit_params()).find(|(a, _)| target == NodeId(BATCH_BASE + *a as u64))
        {
            Some(Focus::Batch(action))
        } else if target == SLAB && self.tier == crate::layout::Tier::Idle {
            Some(Focus::Slab)
        } else if target.0 >= TILE_BASE && ((target.0 - TILE_BASE) as usize) < self.tiles.len() {
            Some(Focus::Tile((target.0 - TILE_BASE) as usize))
        } else {
            None
        };
        let Some(focus) = focus else { return };
        match request.action {
            Action::Focus => {
                self.focus = Some(focus);
                self.focus_visible = true;
                self.a11y_dirty = true;
            }
            Action::Click => self.activate(focus),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{NoBackend, Waker};
    use crate::text::TextSystem;
    use crate::ui::panel::tests::Store;
    use crate::ui::{UiAction, UiOptions};

    #[test]
    fn file_controls_round_trip_focus_and_click_targets() {
        let mut ui = Ui::new(Box::new(NoBackend), TextSystem::new(), UiOptions::default(), Waker::new(|| {}), 0.0);
        let mut check = |id, stop, target| {
            ui.focus = Some(Focus::Panel(stop));
            assert_eq!(ui.focus_node(), panel_id(id));
            assert_eq!(panel_node(panel_id(id)), Some(PanelNode::Stop(stop, Some(target))));
        };
        for tab in FileTab::ALL {
            check(FILE_TAB_BASE + tab as u64, Stop::FileTab(tab), Target::FileTab(tab));
        }
        check(RESULT_MORE, Stop::ResultMore, Target::ResultMore);
        check(PLAY_TRIM, Stop::PlayTrim, Target::PlayTrim);
    }

    #[test]
    fn file_tree_follows_the_overflow_menu_and_reports_the_full_draft() {
        let mut store = Store::new(0, 2);
        store.input = Some("before.pdf".into());
        store.output = Some("after.pdf".into());
        store.pending = 2;
        let mut ui = Ui::new(Box::new(store), TextSystem::new(), UiOptions::default(), Waker::new(|| {}), 0.0);
        ui.set_size((1280.0, 720.0), 1.0);
        ui.set_reduced_motion(true);
        ui.update(0.0);
        ui.open_scope(Scope::File(0));
        ui.update(0.1);
        ui.update(0.4);
        let tree = ui.accessibility_tree();
        let find = |offset| tree.nodes.iter().find(|(id, _)| *id == panel_id(offset)).map(|(_, n)| n);
        assert_eq!(find(RESULT_MORE).unwrap().label(), Some("More file actions"));
        assert!(find(RESULT_BASE + ResultAction::Open as u64).is_some());
        assert!(find(RESULT_BASE + ResultAction::Reveal as u64).is_some());
        let copy = RESULT_BASE + ResultAction::CopyPath as u64;
        assert!(find(copy).is_none() && find(RESULT_MENU).is_none());
        assert!(find(PLAY_TRIM).is_none());
        for tab in FileTab::ALL {
            let visible = ui.panel.stop_rect(Stop::FileTab(tab)).is_some();
            assert_eq!(find(FILE_TAB_BASE + tab as u64).is_some(), visible);
        }
        let apply = find(APPLY).unwrap();
        assert_eq!(apply.label(), Some("Apply"));
        assert!(apply.description().is_some_and(|s| s.contains("2 files")));
        let click = |offset| ActionRequest {
            action: Action::Click,
            target_tree: TreeId::ROOT,
            target_node: panel_id(offset),
            data: None,
        };
        ui.accessibility_action(&click(copy));
        ui.update(0.5);
        assert!(!ui.take_actions().contains(&UiAction::CopyText("after.pdf".into())));
        ui.accessibility_action(&click(RESULT_MORE));
        ui.update(0.6);
        let tree = ui.accessibility_tree();
        let menu = tree.nodes.iter().find(|(id, _)| *id == panel_id(RESULT_MENU)).unwrap();
        assert!(menu.1.children().contains(&panel_id(copy)));
        ui.accessibility_action(&click(copy));
        ui.update(0.7);
        assert!(ui.take_actions().contains(&UiAction::CopyText("after.pdf".into())));
    }

    #[test]
    fn idle_tree_has_window_controls_slab_and_status() {
        let mut ui = Ui::new(Box::new(NoBackend), TextSystem::new(), UiOptions::default(), Waker::new(|| {}), 0.0);
        ui.set_size((920.0, 336.0), 2.0);
        let tree = ui.accessibility_tree();
        let labels: Vec<String> = tree.nodes.iter().filter_map(|(_, n)| n.label().map(str::to_owned)).collect();
        assert!(labels.iter().any(|l| l == "Close"));
        assert!(labels.iter().any(|l| l == "Browse files"));
        let browse = tree.nodes.iter().find(|(id, _)| *id == SLAB).unwrap();
        assert_eq!(browse.1.description(), Some(super::super::idle::HINT));
        assert_eq!(tree.focus, WINDOW);
        let close = tree.nodes.iter().find(|(id, _)| *id == CONTROLS[0]).unwrap();
        let b = close.1.bounds().unwrap();
        let bounds = if cfg!(windows) { (1748.0, 0.0, 1840.0, 72.0) } else { (16.0, 18.0, 72.0, 86.0) };
        assert_eq!((b.x0, b.y0, b.x1, b.y1), bounds, "the close target at 2x");

        ui.accessibility_action(&ActionRequest {
            action: Action::Click,
            target_tree: TreeId::ROOT,
            target_node: SLAB,
            data: None,
        });
        assert!(ui.take_actions().contains(&UiAction::OpenPicker));
        ui.accessibility_action(&ActionRequest {
            action: Action::Focus,
            target_tree: TreeId::ROOT,
            target_node: CONTROLS[1],
            data: None,
        });
        assert_eq!(ui.accessibility_tree().focus, CONTROLS[1]);
    }
}
