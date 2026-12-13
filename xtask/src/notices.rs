//! Licence texts and the `THIRD_PARTY_NOTICES.txt` that ships with every dist folder: the
//! bundled programs and their components, the fonts, every Rust crate compiled into a shipped
//! executable, with the licence texts they carry, what the Linux packages add (the AppImage
//! runtime, the container base image), and where the corresponding source of the release is
//! (GPLv3 §6(d)).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Context, Result, bail};

use crate::lock::{AppImageRuntime, DepsLock, Lock, Pinned, Source, Tool};
use crate::metadata::{Graph, Key, Metadata};
use crate::spdx::{Expr, base_license};
use crate::tools::PreparedTools;
use crate::workspace::{Os, Target, Workspace};

/// Where releases are published: `<repository>/releases/tag/v<version>`.
pub const REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");

/// A standard licence text; `copyright` lines go above bodies that need them.
pub struct StandardText {
    pub id: &'static str,
    pub body: &'static str,
    pub needs_copyright: bool,
}

const TEXTS: [StandardText; 7] = [
    StandardText { id: "Apache-2.0", body: include_str!("../../LICENSE-APACHE"), needs_copyright: false },
    StandardText { id: "GPL-3.0", body: include_str!("../licenses/GPL-3.0.txt"), needs_copyright: false },
    StandardText { id: "LGPL-2.1", body: include_str!("../licenses/LGPL-2.1.txt"), needs_copyright: false },
    StandardText { id: "LGPL-3.0", body: include_str!("../licenses/LGPL-3.0.txt"), needs_copyright: false },
    StandardText { id: "MIT", body: include_str!("../licenses/MIT.txt"), needs_copyright: true },
    StandardText { id: "BSD-3-Clause", body: include_str!("../licenses/BSD-3-Clause.txt"), needs_copyright: true },
    StandardText { id: "Zlib", body: include_str!("../licenses/Zlib.txt"), needs_copyright: true },
];

/// The standard text for an SPDX identifier (`GPL-3.0-or-later` uses the GPL-3.0 text).
pub fn standard_text(id: &str) -> Option<&'static StandardText> {
    let base = base_license(id);
    TEXTS.iter().find(|t| t.id.eq_ignore_ascii_case(base))
}

/// LGPL-3.0 is a set of additional permissions on top of the GPL-3.0, so it ships with both.
fn with_implied(ids: Vec<String>) -> Vec<String> {
    let mut out = ids.clone();
    if ids.iter().any(|id| base_license(id).eq_ignore_ascii_case("LGPL-3.0"))
        && !out.iter().any(|i| base_license(i) == "GPL-3.0")
    {
        out.push("GPL-3.0".to_owned());
    }
    out
}

/// Files written next to a bundled program: the standard texts of its licences when its
/// archive ships none, and `COMPONENTS.txt` for separately licensed libraries inside it.
pub fn tool_license_files(tool: &Tool) -> Result<Vec<(String, String)>> {
    let mut files = Vec::new();
    let mut written = BTreeSet::new();
    let mut add_text = |id: &str, files: &mut Vec<(String, String)>| -> Result<()> {
        let text = standard_text(id).with_context(|| format!("{}: no standard text for {id}", tool.label()))?;
        if !text.needs_copyright && written.insert(text.id) {
            files.push((format!("LICENSE-{}.txt", text.id), text.body.to_owned()));
        }
        Ok(())
    };
    if tool.notices.is_empty() {
        let has_text = |id: &str| standard_text(id).is_some_and(|t| !t.needs_copyright);
        let chosen = Expr::parse(&tool.license)?.choose(&has_text).with_context(|| {
            format!(
                "{}: no bundled text satisfies {}; list the archive's licence file in notices",
                tool.label(),
                tool.license
            )
        })?;
        for id in with_implied(chosen) {
            let text = standard_text(&id).with_context(|| format!("{}: no standard text for {id}", tool.label()))?;
            if text.needs_copyright {
                bail!(
                    "{}: {id} needs the program's own copyright notice; list its licence file in notices",
                    tool.label()
                );
            }
            add_text(&id, &mut files)?;
        }
    }
    if !tool.component.is_empty() {
        let mut out = format!(
            "{} {} includes these separately licensed libraries. Their sources are available at the\naddresses below.\n",
            tool.name, tool.version
        );
        for component in &tool.component {
            let documented = |id: &str| standard_text(id).is_some() || component.notice.is_some();
            let chosen = Expr::parse(&component.license)?.choose(&documented).with_context(|| {
                format!(
                    "{}: component {}: no standard text for {}; add a notice",
                    tool.label(),
                    component.name,
                    component.license
                )
            })?;
            let ids = with_implied(chosen);
            write!(
                out,
                "\n{} {}\n  License: {}\n  Files: {}\n  Source: {}\n",
                component.name,
                component.version,
                component.license,
                component.files.join(", "),
                component.source
            )?;
            if let Some(notice) = &component.notice {
                writeln!(out, "\n{}", indent(notice.trim()))?;
            }
            for id in ids {
                match standard_text(&id) {
                    Some(text) if text.needs_copyright => {
                        if component.copyright.is_empty() {
                            bail!("{}: component {} ({id}) needs copyright lines", tool.label(), component.name);
                        }
                        writeln!(
                            out,
                            "\n{}\n\n{}",
                            indent(&component.copyright.join("\n")),
                            indent(text.body.trim_end())
                        )?;
                    }
                    Some(text) => {
                        writeln!(out, "  The {} text is in LICENSE-{}.txt.", text.id, text.id)?;
                        add_text(&id, &mut files)?;
                    }
                    None if component.notice.is_some() => {}
                    None => {
                        bail!("{}: component {}: no standard text for {id}; add a notice", tool.label(), component.name)
                    }
                }
            }
        }
        files.push(("COMPONENTS.txt".to_owned(), out));
    }
    Ok(files)
}

fn indent(text: &str) -> String {
    text.lines().map(|l| if l.is_empty() { String::new() } else { format!("  {l}") }).collect::<Vec<_>>().join("\n")
}

/// Folders whose licence files describe test data or tooling rather than code that ends up in a
/// binary.
const NOT_SHIPPED_DIRS: [&str; 14] = [
    "tests",
    "test",
    "testdata",
    "test-data",
    "testing",
    "examples",
    "example",
    "benches",
    "bench",
    "fuzz",
    "docs",
    "doc",
    "ci",
    "target",
];

/// How deep below a crate's root licence files are looked for: vendored C libraries keep theirs
/// in their own folder (`libwebp-sys/vendor/COPYING`, `wasm-opt-sys/binaryen/third_party/FP16/`).
const MAX_LICENSE_DEPTH: usize = 3;

/// Extensions of source and build files that happen to be named like licences (`license.rs`).
const SOURCE_EXTENSIONS: [&str; 22] = [
    "RS", "C", "H", "CC", "CPP", "HPP", "PY", "JS", "TS", "TOML", "JSON", "YML", "YAML", "HTML", "SH", "GO", "JAVA",
    "IN", "CMAKE", "AM", "AC", "M4",
];

/// `LICENSE`, `COPYING.txt`, `LICENSE-MIT`, `NOTICE.md`, but not `src/license.rs`.
fn is_license_file(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    let named =
        ["LICENSE", "LICENCE", "COPYING", "NOTICE", "COPYRIGHT", "UNLICENSE"].iter().any(|p| upper.starts_with(p));
    let code = upper.rsplit_once('.').is_some_and(|(_, ext)| SOURCE_EXTENSIONS.contains(&ext));
    named && !code
}

/// Licence files a crate package ships: in its root, and in the folders of code it vendors
/// (C libraries inside `-sys` crates, copied third-party modules), as `(relative path, text)`.
fn crate_license_files(dir: &Path, declared: Option<&Path>) -> Vec<(String, String)> {
    let mut found: BTreeMap<String, String> = BTreeMap::new();
    if let Some(path) = declared
        && let Ok(bytes) = std::fs::read(path)
    {
        let name = path.strip_prefix(dir).unwrap_or(path);
        found.insert(slash(name), String::from_utf8_lossy(&bytes).into_owned());
    }
    collect_license_files(dir, dir, 0, &mut found);
    found.into_iter().collect()
}

fn collect_license_files(root: &Path, dir: &Path, depth: usize, found: &mut BTreeMap<String, String>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_dir() {
            let skip = name.starts_with('.') || NOT_SHIPPED_DIRS.contains(&name.to_ascii_lowercase().as_str());
            if depth < MAX_LICENSE_DEPTH && !skip {
                collect_license_files(root, &entry.path(), depth + 1, found);
            }
        } else if kind.is_file()
            && is_license_file(&name)
            && let Ok(bytes) = std::fs::read(entry.path())
        {
            let rel = entry.path().strip_prefix(root).map(slash).unwrap_or(name);
            found.entry(rel).or_insert_with(|| String::from_utf8_lossy(&bytes).into_owned());
        }
    }
}

fn slash(path: &Path) -> String {
    path.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect::<Vec<_>>().join("/")
}

/// Everything `THIRD_PARTY_NOTICES.txt` is built from.
pub struct NoticeInputs<'a> {
    pub workspace: &'a Workspace,
    pub target: &'a Target,
    pub lock: &'a DepsLock,
    pub metadata: &'a Metadata,
    /// The shipped executables' graphs.
    pub graphs: &'a [Graph],
    pub tools: &'a PreparedTools,
}

pub fn third_party_notices(inputs: &NoticeInputs<'_>) -> Result<String> {
    let mut out = String::new();
    writeln!(out, "THIRD-PARTY SOFTWARE NOTICES")?;
    writeln!(out, "Lighter {} for {}", inputs.workspace.version, inputs.target)?;
    writeln!(out)?;
    writeln!(
        out,
        "Lighter is licensed under the MIT License or the Apache License 2.0, at your option\n\
         (LICENSE-MIT, LICENSE-APACHE). lighter-worker-gpl links libimagequant and is therefore\n\
         licensed under the GNU General Public License version 3 or later\n\
         (licenses/lighter-worker-gpl-LICENSE.txt).\n\
         Lighter runs the bundled programs below as separate processes.\n\n\
         This file lists the third-party software included in this distribution and reproduces\n\
         the notices their licences require.\n"
    )?;

    writeln!(out, "{}\n1. Bundled programs\n{}", "=".repeat(78), "=".repeat(78))?;
    let mut tools: BTreeMap<&str, Vec<&Tool>> = BTreeMap::new();
    for tool in &inputs.tools.tools {
        tools.entry(tool.name.as_str()).or_default().push(tool);
    }
    for (name, entries) in &tools {
        let tool = entries[0];
        writeln!(out, "\n{} {} (tools/{name})", tool.name, tool.version)?;
        writeln!(out, "  License: {}", tool.license)?;
        writeln!(out, "  Source:  {}", tool.source)?;
        for entry in entries {
            writeln!(out, "  Binary:  {}", entry.url)?;
        }
        let dir = inputs.tools.dir.join(name);
        let mut files: Vec<_> = std::fs::read_dir(&dir)
            .with_context(|| format!("reading {}", dir.display()))?
            .flatten()
            .filter(|e| {
                let n = e.file_name().to_string_lossy().to_ascii_uppercase();
                n.contains("LICENSE")
                    || n.contains("LICENCE")
                    || n.contains("COPYING")
                    || n.starts_with("COMPONENTS")
                    || n.contains("NOTICE")
            })
            .map(|e| e.path())
            .collect();
        files.sort();
        for path in files {
            let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
            writeln!(
                out,
                "\n--- tools/{name}/{} ---\n\n{}",
                path.file_name().unwrap_or_default().to_string_lossy(),
                text.trim_end()
            )?;
        }
    }

    writeln!(out, "\n{}\n2. Fonts\n{}", "=".repeat(78), "=".repeat(78))?;
    writeln!(out, "\nThe fonts are embedded in lighter-app and in the `lighter serve` web page.")?;
    for font in &inputs.lock.source_font {
        let path = inputs.workspace.root.join("assets").join("fonts").join(&font.license_output);
        let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        writeln!(
            out,
            "\n{} {} ({}), subset\n  Source: {}\n\n{}",
            font.name,
            font.version,
            font.license,
            font.url,
            text.trim_end()
        )?;
    }

    writeln!(out, "\n{}\n3. Rust crates\n{}", "=".repeat(78), "=".repeat(78))?;
    let mut crates: BTreeSet<&Key> = BTreeSet::new();
    for graph in inputs.graphs {
        for node in graph.nodes.values().filter(|n| n.shipped) {
            crates.insert(&node.key);
        }
    }
    // Group crates by identical licence text so shared texts (Apache-2.0) print once.
    let mut by_text: BTreeMap<String, (String, Vec<String>)> = BTreeMap::new();
    let mut listing = String::new();
    for key in crates {
        let package = inputs.metadata.get(key)?;
        if package.workspace_member {
            continue;
        }
        let license = package.license.clone().unwrap_or_else(|| "see licence file".to_owned());
        writeln!(listing, "  {} {}  ({license})", key.name, key.version)?;
        let mut files = crate_license_files(&package.dir, package.license_file.as_deref());
        if files.is_empty() {
            files = fallback_texts(package)?;
        }
        for (file, text) in files {
            let normalized = normalize(&text);
            let digest = crate::cache::sha256_bytes(normalized.as_bytes());
            let entry = by_text.entry(digest).or_insert_with(|| (normalized, Vec::new()));
            entry.1.push(format!("{} {} ({file})", key.name, key.version));
        }
    }
    writeln!(out, "\n{listing}")?;
    let mut groups: Vec<_> = by_text.into_values().collect();
    groups.sort_by(|a, b| a.1.cmp(&b.1));
    for (text, users) in groups {
        writeln!(out, "{}\nUsed by: {}\n{}\n\n{}\n", "-".repeat(78), users.join(", "), "-".repeat(78), text)?;
    }

    let lock = Lock::load(&inputs.workspace.lock_path())?;
    let mut section = 4;
    if inputs.target.os()? == Os::Linux {
        out.push_str(&linux_packages_section(section, &lock, inputs.target)?);
        section += 1;
    }
    out.push_str(&corresponding_source_section(
        section,
        &inputs.workspace.version,
        REPOSITORY,
        &lock,
        inputs.target,
        &inputs.tools.tools,
    )?);
    Ok(out)
}

fn heading(out: &mut String, number: usize, title: &str) -> Result<()> {
    writeln!(out, "\n{}\n{number}. {title}\n{}", "=".repeat(78), "=".repeat(78))?;
    Ok(())
}

/// The release assets that carry the source: the same names `cargo xtask release` writes.
pub fn source_asset_names(version: &str) -> [String; 2] {
    [format!("lighter-{version}-src.tar.xz"), format!("lighter-{version}-third-party-src.tar.xz")]
}

/// Clear directions to the corresponding source (GPLv3 §6(d)): both source assets of this
/// release, and which files of the third-party archive belong to the programs shipped here.
pub fn corresponding_source_section(
    number: usize,
    version: &str,
    repository: &str,
    lock: &Lock,
    target: &Target,
    tools: &[Tool],
) -> Result<String> {
    let mut out = String::new();
    heading(&mut out, number, "Corresponding source")?;
    let [own, third_party] = source_asset_names(version);
    writeln!(
        out,
        "\nThe complete source of this release is published with it, in the same place as\n\
         its installers and archives:\n\n  {}/releases/tag/v{version}\n\n  {own}\n    Lighter, with the source of \
         every Rust crate it is built from (libimagequant,\n    GPL-3.0-or-later, is the crate that makes \
         lighter-worker-gpl GPL).\n  {third_party}\n    The corresponding source of the programs below, \
         with the scripts that built\n    them, and of what the Linux packages add.",
        repository.trim_end_matches('/'),
    )?;
    let mut by_name: BTreeMap<&str, Vec<&Tool>> = BTreeMap::new();
    for tool in tools {
        by_name.entry(tool.name.as_str()).or_default().push(tool);
    }
    let mut listed = String::new();
    for (name, entries) in &by_name {
        let mut files: Vec<&Source> = Vec::new();
        for entry in entries {
            let locked = lock
                .deps
                .tool
                .iter()
                .find(|t| t.name == entry.name && t.target == entry.target && t.sha256 == entry.sha256)
                .with_context(|| format!("{} is not in packaging/deps.lock.toml", entry.label()))?;
            for source in lock.sources_for_tool(locked) {
                if !files.iter().any(|s| std::ptr::eq(*s, source)) {
                    files.push(source);
                }
            }
        }
        writeln!(listed, "\n  {name} {} (tools/{name})", entries[0].version)?;
        if files.is_empty() {
            writeln!(listed, "    Source: {}", entries[0].source)?;
        }
        for source in files {
            writeln!(
                listed,
                "    {}/{}  ({} {}, {})",
                source.dir,
                source.archive_name(),
                source.name,
                source.version,
                source.license
            )?;
        }
    }
    if target.os()? == Os::Linux {
        if let Some(runtime) = lock.appimage_runtime_for(target) {
            writeln!(listed, "\n  AppImage runtime {} (the start of the .AppImage file)", runtime.version)?;
            for source in lock.sources_for_runtime(runtime) {
                writeln!(
                    listed,
                    "    {}/{}  ({} {}, {})",
                    source.dir,
                    source.archive_name(),
                    source.name,
                    source.version,
                    source.license
                )?;
            }
        }
        for image in &lock.base_image {
            writeln!(listed, "\n  Container base image {} (the OCI images only)", image.reference)?;
            for source in lock.sources_for_image(image) {
                writeln!(
                    listed,
                    "    {}/{}  ({} {}, {})",
                    source.dir,
                    source.archive_name(),
                    source.name,
                    source.version,
                    source.license
                )?;
            }
        }
    }
    writeln!(out, "\nFor Lighter {version} on {target}, {third_party} holds:\n{listed}")?;
    Ok(out)
}

/// What the Linux packages contain besides the dist folder: the AppImage runtime with the
/// libraries linked into it, and the container base image (whose Debian packages carry their
/// own copyright files under /usr/share/doc inside the image).
pub fn linux_packages_section(number: usize, lock: &Lock, target: &Target) -> Result<String> {
    let mut out = String::new();
    heading(&mut out, number, "Linux packages")?;
    if let Some(runtime) = lock.appimage_runtime_for(target) {
        writeln!(
            out,
            "\nThe AppImage starts with the AppImage type2 runtime {} ({}), which mounts the\n\
             image. It is linked statically with the libraries listed after it.\n  Source: {}\n",
            runtime.version, runtime.license, runtime.source
        )?;
        out.push_str(&license_block(&runtime_label(runtime), &runtime.license, &runtime.copyright, None)?);
        for part in &runtime.part {
            writeln!(out, "\n{} {} ({})\n  Source: {}\n", part.name, part.version, part.license, part.source)?;
            out.push_str(&license_block(
                &format!("{} in the AppImage runtime", part.name),
                &part.license,
                &part.copyright,
                part.notice.as_deref(),
            )?);
        }
    }
    for image in &lock.base_image {
        writeln!(
            out,
            "\nThe container images are built on {}@{}. Its Debian packages carry\n\
             their copyright and licence files in /usr/share/doc inside the image.",
            image.reference, image.digest
        )?;
    }
    Ok(out)
}

fn runtime_label(runtime: &AppImageRuntime) -> String {
    format!("AppImage runtime {}", runtime.version)
}

/// The licence of a part: the standard text of the first licence of the expression that has
/// one (with its copyright lines where the text needs them), else the given notice.
fn license_block(what: &str, license: &str, copyright: &[String], notice: Option<&str>) -> Result<String> {
    let mut out = String::new();
    let documented = |id: &str| standard_text(id).is_some_and(|t| !t.needs_copyright || !copyright.is_empty());
    match Expr::parse(license)?.choose(&documented) {
        Some(ids) => {
            for id in with_implied(ids) {
                let text = standard_text(&id).with_context(|| format!("{what}: no standard text for {id}"))?;
                if text.needs_copyright {
                    writeln!(out, "{}\n", indent(&copyright.join("\n")))?;
                }
                writeln!(out, "{}", indent(text.body.trim_end()))?;
            }
        }
        None => {
            let notice = notice.with_context(|| format!("{what}: no standard text fits {license}; add a notice"))?;
            if !copyright.is_empty() {
                writeln!(out, "{}\n", indent(&copyright.join("\n")))?;
            }
            writeln!(out, "{}", indent(notice.trim_end()))?;
        }
    }
    Ok(out)
}

/// A crate that ships no licence file: the standard texts of its declared licences, with its
/// authors as copyright holders where the licence needs a notice.
fn fallback_texts(package: &crate::metadata::Package) -> Result<Vec<(String, String)>> {
    let Some(license) = &package.license else {
        bail!("{} declares no licence and ships no licence file", package.key);
    };
    let mut out = Vec::new();
    for id in Expr::parse(license)?.licenses() {
        match standard_text(&id) {
            Some(text) if text.needs_copyright => {
                let holders = if package.authors.is_empty() {
                    format!("The {} authors", package.key.name)
                } else {
                    package.authors.join(", ")
                };
                out.push((format!("{id} (standard text)"), format!("Copyright (c) {holders}\n\n{}", text.body)));
            }
            Some(text) => out.push((format!("{id} (standard text)"), text.body.to_owned())),
            None => out.push((
                format!("{id} (reference)"),
                format!("{} is licensed under {id}: https://spdx.org/licenses/{id}.html\n", package.key),
            )),
        }
    }
    Ok(out)
}

fn normalize(text: &str) -> String {
    let text = text.replace("\r\n", "\n");
    text.lines().map(str::trim_end).collect::<Vec<_>>().join("\n").trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lock::Component;

    fn tool(license: &str, notices: Vec<String>, component: Vec<Component>) -> Tool {
        Tool {
            name: "qpdf".into(),
            target: "x86_64-unknown-linux-gnu".into(),
            version: "12.4.3".into(),
            url: "https://example.org/q.zip".into(),
            sha256: "0".repeat(64),
            strip: String::new(),
            files: vec!["bin/qpdf".into()],
            libs: vec!["lib/*".into()],
            license: license.into(),
            notices,
            source: "https://example.org/src.tar.gz".into(),
            component,
        }
    }

    #[test]
    fn archives_without_notices_get_standard_texts() {
        let files = tool_license_files(&tool("Apache-2.0", vec![], vec![])).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].0, "LICENSE-Apache-2.0.txt");
        assert!(files[0].1.contains("Apache License"));
        assert!(tool_license_files(&tool("Apache-2.0", vec!["LICENSE.txt".into()], vec![])).unwrap().is_empty());
        let gpl = tool_license_files(&tool("GPL-3.0-or-later", vec![], vec![])).unwrap();
        assert_eq!(gpl[0].0, "LICENSE-GPL-3.0.txt");
    }

    #[test]
    fn components_carry_their_notices_and_texts() {
        let lgpl = Component {
            name: "Nettle".into(),
            version: "3.7.3".into(),
            license: "LGPL-3.0-or-later OR GPL-2.0-or-later".into(),
            files: vec!["lib/libnettle.so.8".into()],
            copyright: vec![],
            notice: None,
            source: "https://example.org/nettle".into(),
        };
        let bsd = Component {
            name: "p11-kit".into(),
            version: "0.24.0".into(),
            license: "BSD-3-Clause".into(),
            files: vec!["lib/libp11-kit.so.0".into()],
            copyright: vec!["Copyright (c) 2011 Collabora Ltd.".into()],
            notice: None,
            source: "https://example.org/p11".into(),
        };
        let files = tool_license_files(&tool("Apache-2.0", vec![], vec![lgpl.clone(), bsd])).unwrap();
        let names: Vec<_> = files.iter().map(|(n, _)| n.as_str()).collect();
        // GPL-2.0 has no bundled text, but LGPL-3.0 (with the GPL-3.0 it builds on) covers the OR.
        assert_eq!(names, ["LICENSE-Apache-2.0.txt", "LICENSE-LGPL-3.0.txt", "LICENSE-GPL-3.0.txt", "COMPONENTS.txt"]);
        let components = &files[3].1;
        assert!(
            components.contains("Copyright (c) 2011 Collabora Ltd.")
                && components.contains("Redistributions in binary form")
        );
        let mut missing = bsd_without_copyright();
        missing.copyright.clear();
        assert!(tool_license_files(&tool("Apache-2.0", vec![], vec![missing])).is_err());
    }

    #[test]
    fn vendored_library_licences_are_found_but_test_data_is_not() {
        let dir = crate::testutil::dir("notices-crate");
        for (path, text) in [
            ("LICENSE-MIT", "binding licence"),
            ("vendor/COPYING", "Copyright (c) 2010, Google Inc."),
            ("binaryen/third_party/FP16/LICENSE", "fp16"),
            ("a/b/c/d/LICENSE", "too deep"),
            ("tests/fonts/LICENSE.txt", "test font licence"),
            ("src/license.rs", "fn main() {}"),
            (".github/LICENSE", "ci"),
        ] {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let found = crate_license_files(&dir, None);
        let names: Vec<_> = found.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["LICENSE-MIT", "binaryen/third_party/FP16/LICENSE", "vendor/COPYING"]);
        assert_eq!(found[2].1, "Copyright (c) 2010, Google Inc.");
        // A declared licence file is named by its path in the package.
        let found = crate_license_files(&dir, Some(&dir.join("vendor/COPYING")));
        assert_eq!(found.iter().filter(|(n, _)| n == "vendor/COPYING").count(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_corresponding_source_section_names_both_assets_and_the_files() {
        let lock = Lock::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../packaging/deps.lock.toml")).unwrap();
        for triple in crate::workspace::RELEASE_TARGETS {
            let target = Target::new(triple).unwrap();
            let tools: Vec<Tool> = lock.deps.tools_for(&target).into_iter().cloned().collect();
            let text = corresponding_source_section(5, "1.2.3", REPOSITORY, &lock, &target, &tools).unwrap();
            assert!(text.contains(&format!("{REPOSITORY}/releases/tag/v1.2.3")), "{text}");
            assert!(text.contains("lighter-1.2.3-src.tar.xz") && text.contains("lighter-1.2.3-third-party-src.tar.xz"));
            for tool in &tools {
                for source in lock.sources_for_tool(tool) {
                    assert!(text.contains(&format!("{}/{}", source.dir, source.archive_name())), "{triple}: {text}");
                }
            }
            if target.os().unwrap() == Os::Linux {
                assert!(text.contains("AppImage runtime") && text.contains("Container base image"), "{text}");
                let linux = linux_packages_section(4, &lock, &target).unwrap();
                // libfuse is LGPL: its text must travel with the AppImage.
                assert!(linux.contains("GNU LESSER GENERAL PUBLIC LICENSE"), "{linux}");
                assert!(linux.contains("probonopd"), "{linux}");
            } else {
                assert!(!text.contains("AppImage runtime"), "{text}");
            }
        }
        // A tool the lock does not pin cannot claim a source.
        let target = Target::new("x86_64-unknown-linux-gnu").unwrap();
        let mut stray = lock.deps.tools_for(&target)[0].clone();
        stray.sha256 = "f".repeat(64);
        assert!(corresponding_source_section(4, "1.2.3", REPOSITORY, &lock, &target, &[stray]).is_err());
    }

    #[test]
    fn licences_without_a_standard_text_need_a_notice() {
        let block = license_block("squashfuse", "BSD-2-Clause", &[], Some("Redistribution and use ...")).unwrap();
        assert!(block.contains("Redistribution and use"));
        assert!(license_block("squashfuse", "BSD-2-Clause", &[], None).is_err());
        let block =
            license_block("zstd", "BSD-3-Clause OR GPL-2.0-only", &["Copyright (c) Meta".into()], None).unwrap();
        assert!(block.contains("Copyright (c) Meta") && block.contains("Redistributions"), "{block}");
        // Without copyright lines, a BSD text cannot be completed, so the GPL-2.0 branch has no
        // bundled text either and a notice is required.
        assert!(license_block("zstd", "BSD-3-Clause OR GPL-2.0-only", &[], None).is_err());
    }

    fn bsd_without_copyright() -> Component {
        Component {
            name: "x".into(),
            version: "1".into(),
            license: "BSD-3-Clause".into(),
            files: vec!["lib/x".into()],
            copyright: vec![],
            notice: None,
            source: "https://example.org/x".into(),
        }
    }
}
