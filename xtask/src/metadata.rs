//! What an executable is made of: `cargo tree -p <package> --target <triple>` (the same
//! feature resolution as its own `cargo build -p`), joined with `cargo metadata` for licence
//! files and repositories and with `Cargo.lock` for registry checksums.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};

use crate::workspace::{Target, Workspace, output};

/// `name@version`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Key {
    pub name: String,
    pub version: String,
}

impl std::fmt::Display for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.name, self.version)
    }
}

/// A package from `cargo metadata`.
#[derive(Debug, Clone)]
pub struct Package {
    pub key: Key,
    pub license: Option<String>,
    pub license_file: Option<PathBuf>,
    pub dir: PathBuf,
    pub repository: Option<String>,
    pub authors: Vec<String>,
    pub description: Option<String>,
    /// `registry+https://…`, `git+https://…`, `None` for path packages.
    pub source: Option<String>,
    /// SHA-256 of the `.crate` file, from `Cargo.lock` (registry packages).
    pub checksum: Option<String>,
    pub workspace_member: bool,
}

#[derive(Debug, Clone)]
pub struct Metadata {
    pub packages: BTreeMap<Key, Package>,
}

impl Metadata {
    pub fn load(workspace: &Workspace) -> Result<Metadata> {
        let json = output(workspace.cargo("metadata").args(["--format-version", "1"]))?;
        let meta: serde_json::Value = serde_json::from_str(&json).context("parsing cargo metadata")?;
        let members: BTreeSet<&str> =
            meta["workspace_members"].as_array().into_iter().flatten().filter_map(|v| v.as_str()).collect();
        let checksums = lock_checksums(workspace)?;
        let mut packages = BTreeMap::new();
        for p in meta["packages"].as_array().context("cargo metadata has no packages")? {
            let key = Key {
                name: p["name"].as_str().context("package without name")?.to_owned(),
                version: p["version"].as_str().context("package without version")?.to_owned(),
            };
            let manifest = PathBuf::from(p["manifest_path"].as_str().context("package without manifest_path")?);
            let dir = manifest.parent().context("manifest without directory")?.to_path_buf();
            let source = p["source"].as_str().map(str::to_owned);
            let package = Package {
                license: p["license"].as_str().map(str::to_owned),
                license_file: p["license_file"].as_str().map(|f| dir.join(f)),
                repository: p["repository"].as_str().map(str::to_owned),
                authors: p["authors"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|a| a.as_str())
                    .map(str::to_owned)
                    .collect(),
                description: p["description"].as_str().map(str::to_owned),
                checksum: checksums.get(&(key.clone(), source.clone().unwrap_or_default())).cloned(),
                workspace_member: p["id"].as_str().is_some_and(|id| members.contains(id)),
                source,
                dir,
                key: key.clone(),
            };
            packages.insert(key, package);
        }
        Ok(Metadata { packages })
    }

    pub fn get(&self, key: &Key) -> Result<&Package> {
        self.packages.get(key).with_context(|| format!("{key} is in cargo tree but not in cargo metadata"))
    }
}

fn lock_checksums(workspace: &Workspace) -> Result<BTreeMap<(Key, String), String>> {
    let path = workspace.root.join("Cargo.lock");
    let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let lock: toml::Value = toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    let mut out = BTreeMap::new();
    for p in lock.get("package").and_then(|p| p.as_array()).into_iter().flatten() {
        let (Some(name), Some(version), Some(checksum)) = (
            p.get("name").and_then(|v| v.as_str()),
            p.get("version").and_then(|v| v.as_str()),
            p.get("checksum").and_then(|v| v.as_str()),
        ) else {
            continue;
        };
        let source = p.get("source").and_then(|v| v.as_str()).unwrap_or_default().to_owned();
        out.insert((Key { name: name.into(), version: version.into() }, source), checksum.to_owned());
    }
    Ok(out)
}

/// One package in an executable's dependency graph.
#[derive(Debug, Clone)]
pub struct Node {
    pub key: Key,
    /// `license` as cargo tree reports it.
    pub license: Option<String>,
    pub features: BTreeSet<String>,
    /// Compiled into the shipped binary (a normal, non-proc-macro dependency path from the
    /// root). False for build scripts' and proc-macros' dependencies.
    pub shipped: bool,
    pub deps: BTreeSet<Key>,
}

/// An executable's resolved dependency graph for one target.
#[derive(Debug, Clone)]
pub struct Graph {
    pub root: Key,
    pub nodes: BTreeMap<Key, Node>,
}

impl Graph {
    pub fn resolve(workspace: &Workspace, package: &str, target: &Target) -> Result<Graph> {
        Self::resolve_for(workspace, package, target, false)
    }

    pub fn resolve_for(workspace: &Workspace, package: &str, target: &Target, system_codecs: bool) -> Result<Graph> {
        let full = tree(workspace, package, target, "normal,build", system_codecs)?;
        let shipped = tree(workspace, package, target, "normal,no-proc-macro", system_codecs)?;
        let mut graph = full;
        for (key, node) in &mut graph.nodes {
            node.shipped = shipped.nodes.contains_key(key);
        }
        Ok(graph)
    }

    /// A path of packages from the root to `key`, for explaining why something is included.
    pub fn path_to(&self, key: &Key) -> Vec<Key> {
        let mut parent: BTreeMap<&Key, &Key> = BTreeMap::new();
        let mut queue = std::collections::VecDeque::from([&self.root]);
        let mut seen = BTreeSet::from([&self.root]);
        while let Some(k) = queue.pop_front() {
            if k == key {
                break;
            }
            for d in self.nodes.get(k).map(|n| &n.deps).into_iter().flatten() {
                if seen.insert(d) {
                    parent.insert(d, k);
                    queue.push_back(d);
                }
            }
        }
        let mut path = vec![key.clone()];
        let mut at = key;
        while let Some(p) = parent.get(at) {
            path.push((*p).clone());
            at = p;
        }
        path.reverse();
        path
    }
}

const FORMAT: &str = "{p}|{l}|{f}";

fn tree(workspace: &Workspace, package: &str, target: &Target, edges: &str, system_codecs: bool) -> Result<Graph> {
    let text = output(
        workspace.cargo("tree").args(crate::executables::distribution_features_for(package, system_codecs)).args([
            "-p",
            package,
            "--target",
            target.triple(),
            "-e",
            edges,
            "--prefix",
            "depth",
            "--format",
            FORMAT,
        ]),
    )?;
    parse_tree(&text).with_context(|| format!("reading cargo tree for {package} ({target})"))
}

fn parse_tree(text: &str) -> Result<Graph> {
    let mut nodes: BTreeMap<Key, Node> = BTreeMap::new();
    let mut stack: Vec<Key> = Vec::new();
    let mut root = None;
    for line in text.lines() {
        let digits = line.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            continue;
        }
        let depth: usize = line[..digits].parse()?;
        let rest = line[digits..].trim_end();
        let rest = rest.strip_suffix(" (*)").unwrap_or(rest);
        let mut parts = rest.splitn(3, '|');
        let (Some(p), Some(license), Some(features)) = (parts.next(), parts.next(), parts.next()) else {
            bail!("unexpected cargo tree line {line:?}");
        };
        let (name, after) = p.split_once(' ').with_context(|| format!("unexpected package {p:?}"))?;
        let version = after.split_whitespace().next().unwrap_or_default().trim_start_matches('v');
        let key = Key { name: name.to_owned(), version: version.to_owned() };
        let node = nodes.entry(key.clone()).or_insert_with(|| Node {
            key: key.clone(),
            license: Some(license.to_owned()).filter(|l| !l.is_empty()),
            features: BTreeSet::new(),
            shipped: true,
            deps: BTreeSet::new(),
        });
        node.features.extend(features.split(',').filter(|f| !f.is_empty()).map(str::to_owned));
        stack.truncate(depth);
        if let Some(parent) = depth.checked_sub(1).and_then(|d| stack.get(d)) {
            let parent = parent.clone();
            if let Some(p) = nodes.get_mut(&parent) {
                p.deps.insert(key.clone());
            }
        } else if depth == 0 {
            root = Some(key.clone());
        }
        stack.push(key);
    }
    let root = root.context("cargo tree printed no root package")?;
    Ok(Graph { root, nodes })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
0lighter-ui v1.0.0 (E:\\projects\\Lighter\\crates\\lighter-ui)|MIT OR Apache-2.0|
1accesskit v0.25.2|MIT OR Apache-2.0|
2uuid v1.29.3|Apache-2.0 OR MIT|
1accesskit_winit v0.34.3|Apache-2.0|rwh_06
2accesskit v0.25.2|MIT OR Apache-2.0| (*)
2windows-implement v0.60.2 (proc-macro)|MIT OR Apache-2.0|
3syn v2.0.119|MIT OR Apache-2.0|clone-impls,default
1hashbrown v0.17.2|MIT OR Apache-2.0|default-hasher,inline-more (*)
";

    #[test]
    fn parses_depth_prefixed_trees() {
        let g = parse_tree(SAMPLE).unwrap();
        assert_eq!(g.root.name, "lighter-ui");
        assert_eq!(g.nodes.len(), 7);
        let winit = &g.nodes[&Key { name: "accesskit_winit".into(), version: "0.34.3".into() }];
        let deps: Vec<_> = winit.deps.iter().map(|k| k.name.as_str()).collect();
        assert_eq!(deps, ["accesskit", "windows-implement"]);
        let syn = &g.nodes[&Key { name: "syn".into(), version: "2.0.119".into() }];
        assert_eq!(syn.features.iter().map(String::as_str).collect::<Vec<_>>(), ["clone-impls", "default"]);
        let hashbrown = Key { name: "hashbrown".into(), version: "0.17.2".into() };
        assert!(g.nodes[&g.root].deps.contains(&hashbrown), "deduplicated lines still record the edge");
        let path: Vec<_> = g.path_to(&syn.key).into_iter().map(|k| k.name).collect();
        assert_eq!(path, ["lighter-ui", "accesskit_winit", "windows-implement", "syn"]);
    }
}
