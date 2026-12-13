//! Id cleanup: unreferenced ids are dropped and referenced ones get the shortest free names,
//! with every reference (href, `url()`, CSS selectors, animation timing, ARIA) rewritten.
//!
//! Ids other documents may address stay: `<symbol>` and `<view>` ids, and in sprite sheets every
//! top-level id.

use std::collections::{HashMap, HashSet};

use super::analyze::Facts;
use super::css;
use super::dom::{Element, Node, Ns};
use super::props;

fn protected(e: &Element<'_>, top_level: bool, sprite: bool) -> bool {
    e.is_any(&["symbol", "view"]) || (sprite && top_level)
}

pub(crate) fn remove_unreferenced(root: &mut Element<'_>, facts: &Facts, sprite: bool) {
    fn visit(e: &mut Element<'_>, facts: &Facts, sprite: bool, is_root: bool, top_level: bool) {
        if e.ns != Ns::Svg || e.is("foreignObject") {
            return;
        }
        if !protected(e, top_level, sprite) && e.attr("id").is_some_and(|id| !facts.is_referenced(id)) {
            e.remove_attr("id");
        }
        let children_top = is_root || (top_level && e.is("defs"));
        for c in e.elements_mut() {
            visit(c, facts, sprite, false, children_top);
        }
    }
    visit(root, facts, sprite, true, false);
}

/// Shortest names first: `a`-`z`, `A`-`Z`, then two characters and so on.
struct Names {
    next: usize,
}

impl Names {
    const FIRST: &'static [u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
    const REST: &'static [u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";

    fn name(mut n: usize) -> String {
        let mut s = vec![Self::FIRST[n % Self::FIRST.len()]];
        n /= Self::FIRST.len();
        while n > 0 {
            n -= 1;
            s.push(Self::REST[n % Self::REST.len()]);
            n /= Self::REST.len();
        }
        String::from_utf8(s).unwrap_or_default()
    }

    fn take(&mut self, taken: &HashSet<String>) -> String {
        loop {
            let name = Self::name(self.next);
            self.next += 1;
            if !taken.contains(&name) {
                return name;
            }
        }
    }
}

pub(crate) fn shorten(root: &mut Element<'_>, facts: &Facts, sprite: bool) {
    let mut renamable: HashMap<String, usize> = HashMap::new();
    let mut keep: HashSet<String> = HashSet::new();
    fn collect(
        e: &Element<'_>,
        facts: &Facts,
        sprite: bool,
        is_root: bool,
        top_level: bool,
        out: &mut HashMap<String, usize>,
        keep: &mut HashSet<String>,
    ) {
        if e.ns != Ns::Svg || e.is("foreignObject") {
            return;
        }
        if let Some(id) = e.attr("id") {
            match facts.refs.get(id) {
                Some(n) if !protected(e, top_level, sprite) => {
                    out.entry(id.to_owned()).or_insert(*n);
                }
                _ => {
                    keep.insert(id.to_owned());
                }
            }
        }
        let children_top = is_root || (top_level && e.is("defs"));
        for c in e.elements() {
            collect(c, facts, sprite, false, children_top, out, keep);
        }
    }
    collect(root, facts, sprite, true, false, &mut renamable, &mut keep);
    // An id shared with a protected element keeps its name everywhere.
    let mut renamable: Vec<(String, usize)> = renamable.into_iter().filter(|(id, _)| !keep.contains(id)).collect();
    renamable.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    // New names never collide with any id of the original document.
    let mut taken: HashSet<String> = facts.ids.clone();

    let mut names = Names { next: 0 };
    let mut map: HashMap<String, String> = HashMap::new();
    for (id, _) in renamable {
        let name = names.take(&taken);
        if name.len() < id.len() {
            taken.insert(name.clone());
            map.insert(id, name);
        } else {
            names.next -= 1;
        }
    }
    if !map.is_empty() {
        rewrite(root, &map);
    }
}

fn rewrite(e: &mut Element<'_>, map: &HashMap<String, String>) {
    if e.ns != Ns::Svg || e.is("foreignObject") {
        return;
    }
    let animation = e.is_any(props::ANIMATIONS);
    for a in &mut e.attrs {
        let is_href = a.name == "href" && (a.ns == Ns::None || a.ns == Ns::XLink);
        if a.ns != Ns::None && !is_href {
            continue;
        }
        let value = a.value.as_ref();
        let new: Option<String> = match a.name {
            "id" => map.get(value).cloned(),
            "href" => value.strip_prefix('#').and_then(|id| map.get(id)).map(|n| format!("#{n}")),
            "begin" | "end" if animation => Some(rewrite_timing(value, map)),
            "values" | "from" | "to" | "by" if animation => Some(
                value
                    .split(';')
                    .map(|part| {
                        let t = part.trim();
                        match t.strip_prefix('#').and_then(|id| map.get(id)) {
                            Some(n) => format!("#{n}"),
                            None if t.contains("url(") => css::rewrite_declaration_ids(part, map),
                            None => part.to_owned(),
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(";"),
            ),
            name if props::ID_LIST_ATTRIBUTES.contains(&name) => Some(
                value
                    .split_ascii_whitespace()
                    .map(|id| map.get(id).map_or(id, String::as_str))
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
            _ if value.contains("url(") || value.contains("URL(") => Some(css::rewrite_declaration_ids(value, map)),
            _ => None,
        };
        if let Some(new) = new
            && new != value
        {
            a.value = new.into();
        }
    }
    if e.is("style") {
        for c in &mut e.children {
            if let Node::Text(t) = c {
                let new = css::rewrite_stylesheet_ids(t, map);
                if new != *t {
                    *t = new.into();
                }
            }
        }
    }
    for c in e.elements_mut() {
        rewrite(c, map);
    }
}

fn rewrite_timing(value: &str, map: &HashMap<String, String>) -> String {
    value
        .split(';')
        .map(|part| {
            let lead = part.len() - part.trim_start().len();
            let t = &part[lead..];
            match t.split_once('.') {
                Some((head, rest)) if map.contains_key(head) => format!("{}{}.{}", &part[..lead], map[head], rest),
                _ => part.to_owned(),
            }
        })
        .collect::<Vec<_>>()
        .join(";")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_shortest_first() {
        assert_eq!(Names::name(0), "a");
        assert_eq!(Names::name(51), "Z");
        assert_eq!(Names::name(52), "aa");
        let mut names = Names { next: 0 };
        let taken: HashSet<String> = ["a".to_owned(), "b".to_owned()].into();
        assert_eq!(names.take(&taken), "c");
    }

    #[test]
    fn timing_references() {
        let map: HashMap<String, String> = [("longName".to_owned(), "a".to_owned())].into();
        assert_eq!(rewrite_timing("longName.end+1s; 2s;longName.click", &map), "a.end+1s; 2s;a.click");
    }
}
