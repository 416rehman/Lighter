//! CycloneDX 1.5 SBOMs for whole artifacts, `<artifact>.cdx.json`:
//!
//! - a package merges the per-executable SBOMs of the dist folders it carries (crates, bundled
//!   tools with their archives' hashes and source URLs, fonts) and records its own hash;
//! - an offline bundle lists the files it holds, each pointing at that file's own SBOM;
//! - the source tarball lists every crate it vendors; the third-party source tarball lists the
//!   pinned upstreams whose source it carries.
//!
//! Merging keeps crates from crates.io under their package URL (`pkg:cargo/…`), so a crate shared
//! by several executables appears once, and puts everything else (our crates, the bundled tools)
//! under the target triple it was built for, so the two slices of a universal macOS package stay
//! apart.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use super::naming::{Artifact, Version};
use crate::cache::{sha256_bytes, sha256_file};
use crate::lock::Source;

/// What a package carries, for its SBOM.
#[derive(Debug, Default)]
pub struct Contents<'a> {
    /// Dist folders (`<target-dir>/dist/<triple>`) whose executables the package holds; their
    /// `sbom/*.cdx.json` files are merged.
    pub dists: Vec<&'a Path>,
    /// Further third-party parts the package adds (the AppImage runtime, the OCI base image), as
    /// CycloneDX components with a `bom-ref`.
    pub components: Vec<Value>,
}

/// One file inside an offline bundle.
#[derive(Debug, Clone)]
pub struct Member {
    pub name: String,
    pub sha256: String,
    /// The file's own SBOM, also inside the bundle.
    pub sbom: Option<String>,
}

/// `<file>.cdx.json` beside `file`.
pub fn path_for(file: &Path) -> PathBuf {
    let mut name = file.file_name().unwrap_or_default().to_os_string();
    name.push(".cdx.json");
    file.with_file_name(name)
}

pub fn read(path: &Path) -> Result<Value> {
    let text = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_slice(&text).with_context(|| format!("parsing {}", path.display()))
}

pub fn write(path: &Path, bom: &Value) -> Result<()> {
    std::fs::write(path, serde_json::to_string_pretty(bom)? + "\n")
        .with_context(|| format!("writing {}", path.display()))
}

/// The SHA-256 an artifact SBOM records for the artifact itself.
pub fn recorded_sha256(bom: &Value) -> Option<&str> {
    bom["metadata"]["component"]["hashes"]
        .as_array()?
        .iter()
        .find(|h| h["alg"] == "SHA-256")
        .and_then(|h| h["content"].as_str())
}

/// The SBOM of a package built from `contents`.
pub fn package(artifact: Artifact, version: &Version, file: &Path, contents: &Contents<'_>) -> Result<Value> {
    let mut merge = Merge::default();
    for dist in &contents.dists {
        merge.add_dist(dist)?;
    }
    let mut parts = merge.roots.clone();
    for component in &contents.components {
        let reference = component["bom-ref"]
            .as_str()
            .with_context(|| format!("an extra SBOM component has no bom-ref: {component}"))?
            .to_owned();
        merge.insert(component.clone());
        parts.push(reference);
    }
    let kind = if matches!(artifact, Artifact::OciImage(_)) { "container" } else { "application" };
    let mut properties = vec![json!({ "name": "lighter:artifact", "value": artifact.row() })];
    if let Some(channel) = artifact.channel() {
        properties.push(json!({ "name": "lighter:channel", "value": channel.as_str() }));
    }
    let root = artifact_component(kind, file, version, properties)?;
    Ok(merge.into_bom(root, parts))
}

/// The SBOM of an offline bundle: the files it holds, each pointing at its own SBOM.
pub fn bundle(artifact: Artifact, version: &Version, file: &Path, members: &[Member]) -> Result<Value> {
    let mut merge = Merge::default();
    let mut parts = Vec::new();
    for member in members {
        let reference = format!("file:{}", member.name);
        let mut component = json!({
            "type": "file",
            "bom-ref": reference,
            "name": member.name,
            "version": version.to_string(),
            "hashes": [{ "alg": "SHA-256", "content": member.sha256 }],
        });
        if let Some(sbom) = &member.sbom {
            component["externalReferences"] =
                json!([{ "type": "bom", "url": sbom, "comment": "CycloneDX SBOM of this file, in the same bundle" }]);
        }
        merge.insert(component);
        parts.push(reference);
    }
    let properties = vec![json!({ "name": "lighter:artifact", "value": artifact.row() })];
    let root = artifact_component("file", file, version, properties)?;
    Ok(merge.into_bom(root, parts))
}

/// The SBOM of the source tarball: every package in `Cargo.lock`, which `cargo vendor` copies.
pub fn source(version: &Version, file: &Path, cargo_lock: &Path) -> Result<Value> {
    let text = std::fs::read_to_string(cargo_lock).with_context(|| format!("reading {}", cargo_lock.display()))?;
    let lock: toml::Value = toml::from_str(&text).with_context(|| format!("parsing {}", cargo_lock.display()))?;
    let mut merge = Merge::default();
    let mut parts = Vec::new();
    for package in lock.get("package").and_then(toml::Value::as_array).into_iter().flatten() {
        let field = |key: &str| package.get(key).and_then(toml::Value::as_str);
        let (Some(name), Some(version)) = (field("name"), field("version")) else {
            bail!("{} has a package without a name or version", cargo_lock.display());
        };
        let mut component = match field("source") {
            Some(source) => {
                let mut c = json!({
                    "type": "library",
                    "bom-ref": format!("pkg:cargo/{name}@{version}"),
                    "name": name,
                    "version": version,
                    "purl": format!("pkg:cargo/{name}@{version}"),
                    "description": "Vendored in vendor/",
                });
                if let Some(git) = source.strip_prefix("git+") {
                    c["externalReferences"] = json!([{ "type": "vcs", "url": git }]);
                }
                c
            }
            None => json!({
                "type": "library",
                "bom-ref": format!("path:{name}@{version}"),
                "name": name,
                "version": version,
                "description": "Lighter workspace crate",
            }),
        };
        if let Some(checksum) = field("checksum") {
            component["hashes"] = json!([{ "alg": "SHA-256", "content": checksum }]);
        }
        parts.push(component["bom-ref"].as_str().unwrap_or_default().to_owned());
        merge.insert(component);
    }
    let properties = vec![json!({ "name": "lighter:artifact", "value": Artifact::Source.row() })];
    let root = artifact_component("file", file, version, properties)?;
    Ok(merge.into_bom(root, parts))
}

/// The SBOM of the GPL corresponding-source tarball: one component per pinned upstream archive
/// it carries (`[[source]]` in `packaging/deps.lock.toml`), with what each is the source of.
pub fn third_party_source(version: &Version, file: &Path, sources: &[Source]) -> Result<Value> {
    let mut merge = Merge::default();
    let mut parts = Vec::new();
    for source in sources {
        let reference = format!("source:{}/{}", source.dir, source.archive_name());
        let covers: Vec<Value> =
            source.covers.iter().map(|c| json!({ "name": "lighter:corresponding-source-of", "value": c })).collect();
        merge.insert(json!({
            "type": "file",
            "bom-ref": reference,
            "name": format!("{}/{}", source.dir, source.archive_name()),
            "version": source.version,
            "description": format!("Source of {} {}", source.name, source.version),
            "hashes": [{ "alg": "SHA-256", "content": source.sha256 }],
            "licenses": [{ "expression": source.license }],
            "externalReferences": [{ "type": "source-distribution", "url": source.url }],
            "properties": covers,
        }));
        parts.push(reference);
    }
    let properties = vec![json!({ "name": "lighter:artifact", "value": Artifact::ThirdPartySource.row() })];
    let root = artifact_component("file", file, version, properties)?;
    Ok(merge.into_bom(root, parts))
}

fn artifact_component(kind: &str, file: &Path, version: &Version, properties: Vec<Value>) -> Result<Value> {
    let name = file.file_name().context("artifact without a file name")?.to_string_lossy().into_owned();
    Ok(json!({
        "type": kind,
        "bom-ref": format!("artifact:{name}"),
        "name": name,
        "version": version.to_string(),
        "hashes": [{ "alg": "SHA-256", "content": sha256_file(file)? }],
        "properties": properties,
    }))
}

#[derive(Default)]
struct Merge {
    components: BTreeMap<String, Value>,
    dependencies: BTreeMap<String, BTreeSet<String>>,
    /// The executables merged, in order.
    roots: Vec<String>,
}

impl Merge {
    fn add_dist(&mut self, dist: &Path) -> Result<()> {
        let namespace = dist.file_name().context("dist folder without a name")?.to_string_lossy().into_owned();
        let dir = dist.join("sbom");
        let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
            .with_context(|| format!("reading {}; `cargo xtask dist` writes the SBOMs", dir.display()))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.to_string_lossy().ends_with(".cdx.json"))
            .collect();
        files.sort();
        if files.is_empty() {
            bail!("{} holds no SBOMs; `cargo xtask dist` writes them", dir.display());
        }
        // A crate can be both a library dependency and a separately shipped file. The
        // Windows CLI links lighter-shell-win, and Explorer loads its DLL. Find these
        // collisions before merging so either file order preserves both dependency graphs.
        let mut boms = Vec::with_capacity(files.len());
        let mut libraries = BTreeSet::new();
        for file in files {
            let bom = read(&file)?;
            for component in bom["components"].as_array().into_iter().flatten() {
                if component["type"] == "library"
                    && let Some(id) = component["bom-ref"].as_str()
                {
                    libraries.insert(id.to_owned());
                }
            }
            boms.push((file, bom));
        }
        for (file, bom) in boms {
            self.add_executable(&namespace, bom, &libraries).with_context(|| format!("merging {}", file.display()))?;
        }
        Ok(())
    }

    fn add_executable(&mut self, namespace: &str, bom: Value, libraries: &BTreeSet<String>) -> Result<()> {
        let shared = bom["metadata"]["component"]["bom-ref"].as_str().filter(|id| libraries.contains(*id));
        let rename = |reference: &str| {
            if Some(reference) == shared {
                format!("{namespace}/application:{reference}")
            } else if reference.starts_with("pkg:") {
                reference.to_owned()
            } else {
                format!("{namespace}/{reference}")
            }
        };
        let mut root = bom["metadata"]["component"].clone();
        if !root.is_object() {
            bail!("no metadata.component");
        }
        rename_refs(&mut root, &rename);
        if let Some(properties) = root["properties"].as_array_mut() {
            properties.push(json!({ "name": "lighter:dist", "value": namespace }));
        }
        let root_ref = root["bom-ref"].as_str().context("the executable has no bom-ref")?.to_owned();
        self.roots.push(root_ref);
        self.insert(root);
        for component in bom["components"].as_array().into_iter().flatten() {
            let mut component = component.clone();
            rename_refs(&mut component, &rename);
            self.insert(component);
        }
        for dependency in bom["dependencies"].as_array().into_iter().flatten() {
            let Some(reference) = dependency["ref"].as_str() else { continue };
            let on = dependency["dependsOn"].as_array().into_iter().flatten().filter_map(Value::as_str).map(rename);
            self.dependencies.entry(rename(reference)).or_default().extend(on);
        }
        Ok(())
    }

    /// Adds a component once per bom-ref. A crate that one executable only builds with and
    /// another ships counts as shipped.
    fn insert(&mut self, component: Value) {
        let Some(reference) = component["bom-ref"].as_str().map(str::to_owned) else { return };
        match self.components.get_mut(&reference) {
            Some(existing) => {
                if component["scope"] == "required" && existing["scope"] == "excluded" {
                    existing["scope"] = json!("required");
                }
            }
            None => {
                self.components.insert(reference, component);
            }
        }
    }

    fn into_bom(mut self, root: Value, parts: Vec<String>) -> Value {
        let root_ref = root["bom-ref"].as_str().unwrap_or_default().to_owned();
        self.dependencies.entry(root_ref).or_default().extend(parts);
        let dependencies: Vec<Value> = self
            .dependencies
            .into_iter()
            .map(|(reference, on)| json!({ "ref": reference, "dependsOn": on.into_iter().collect::<Vec<_>>() }))
            .collect();
        let mut bom = json!({
            "bomFormat": "CycloneDX",
            "specVersion": "1.5",
            "version": 1,
            "metadata": {
                "tools": { "components": [{ "type": "application", "name": "cargo-xtask (Lighter)", "version": env!("CARGO_PKG_VERSION") }] },
                "component": root,
            },
            "components": self.components.into_values().collect::<Vec<_>>(),
            "dependencies": dependencies,
        });
        set_identity(&mut bom);
        bom
    }
}

fn rename_refs(component: &mut Value, rename: &dyn Fn(&str) -> String) {
    if let Some(reference) = component["bom-ref"].as_str() {
        component["bom-ref"] = json!(rename(reference));
    }
    if let Some(children) = component["components"].as_array_mut() {
        for child in children {
            rename_refs(child, rename);
        }
    }
}

/// Serial number (a UUID derived from the content, so the same inputs give the same SBOM) and
/// timestamp (`SOURCE_DATE_EPOCH`, else now).
fn set_identity(bom: &mut Value) {
    let digest = sha256_bytes(serde_json::to_string(&*bom).unwrap_or_default().as_bytes());
    let mut b: Vec<u8> = (0..16).map(|i| u8::from_str_radix(&digest[i * 2..i * 2 + 2], 16).unwrap_or(0)).collect();
    b[6] = (b[6] & 0x0f) | 0x80;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = crate::cache::hex(&b);
    bom["serialNumber"] =
        json!(format!("urn:uuid:{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32]));
    let seconds =
        std::env::var("SOURCE_DATE_EPOCH").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or_else(|| {
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
        });
    bom["metadata"]["timestamp"] = json!(super::archive::rfc3339(seconds));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A per-executable SBOM shaped like `cargo xtask sbom`'s.
    fn executable_bom(name: &str, file_hash: &str) -> Value {
        json!({
            "bomFormat": "CycloneDX",
            "specVersion": "1.5",
            "metadata": { "component": {
                "type": "application", "bom-ref": format!("path:{name}@1.0.0"), "name": name,
                "hashes": [{ "alg": "SHA-256", "content": file_hash }],
                "properties": [{ "name": "cargo:package", "value": name }],
            }},
            "components": [
                { "type": "library", "bom-ref": "pkg:cargo/serde@1.0.0", "name": "serde", "scope": if name == "lighter" { "excluded" } else { "required" } },
                { "type": "library", "bom-ref": "path:lighter-core@1.0.0", "name": "lighter-core", "scope": "required" },
                { "type": "application", "bom-ref": "tool:qpdf@12", "name": "qpdf", "components": [
                    { "type": "file", "bom-ref": "tool:qpdf@12:qpdf/qpdf", "name": "tools/qpdf/qpdf" }
                ]},
            ],
            "dependencies": [
                { "ref": format!("path:{name}@1.0.0"), "dependsOn": ["pkg:cargo/serde@1.0.0", "path:lighter-core@1.0.0", "tool:qpdf@12"] },
                { "ref": "pkg:cargo/serde@1.0.0", "dependsOn": [] },
            ],
        })
    }

    fn collect_refs(components: &[Value], out: &mut Vec<String>) {
        for c in components {
            out.push(c["bom-ref"].as_str().unwrap().to_owned());
            if let Some(children) = c["components"].as_array() {
                collect_refs(children, out);
            }
        }
    }

    /// Every bom-ref is unique and every dependency names one.
    fn assert_consistent(bom: &Value) -> Vec<String> {
        let mut refs = vec![bom["metadata"]["component"]["bom-ref"].as_str().unwrap().to_owned()];
        collect_refs(bom["components"].as_array().unwrap(), &mut refs);
        let unique: BTreeSet<&String> = refs.iter().collect();
        assert_eq!(unique.len(), refs.len(), "{refs:?}");
        for dependency in bom["dependencies"].as_array().unwrap() {
            assert!(refs.iter().any(|r| r == dependency["ref"].as_str().unwrap()), "{dependency}");
            for on in dependency["dependsOn"].as_array().unwrap() {
                assert!(refs.iter().any(|r| r == on.as_str().unwrap()), "dangling {on}");
            }
        }
        refs
    }

    #[test]
    fn a_dll_and_the_same_crate_linked_by_the_cli_keep_distinct_references() {
        let root = crate::testutil::dir("package-sbom-shell");
        let dist = root.join("x86_64-pc-windows-msvc");
        let sboms = dist.join("sbom");
        std::fs::create_dir_all(&sboms).unwrap();
        let id = "path:lighter-shell-win@1.0.0";
        let mut cli = executable_bom("lighter", &"a".repeat(64));
        cli["components"].as_array_mut().unwrap().push(json!({
            "type": "library", "name": "lighter-shell-win", "bom-ref": id, "scope": "required"
        }));
        cli["dependencies"][0]["dependsOn"].as_array_mut().unwrap().push(json!(id));
        let hash = "b".repeat(64);
        let mut dll = executable_bom("lighter-shell-win", &hash);
        dll["metadata"]["component"]["name"] = json!("lighter_shell_ext");
        let file = root.join("Lighter-1.0.0-x64.msi");
        std::fs::write(&file, b"msi").unwrap();
        let version = Version::parse("1.0.0").unwrap();
        let contents = Contents { dists: vec![&dist], components: vec![] };
        for (first, second) in [(&cli, &dll), (&dll, &cli)] {
            write(&sboms.join("a.cdx.json"), first).unwrap();
            write(&sboms.join("b.cdx.json"), second).unwrap();
            let bom = package(Artifact::Msi(crate::package::Arch::X86_64), &version, &file, &contents).unwrap();
            assert_consistent(&bom);
            let component =
                |name: &str| bom["components"].as_array().unwrap().iter().find(|c| c["name"] == name).unwrap();
            let library = &component("lighter-shell-win")["bom-ref"];
            let binary = component("lighter_shell_ext");
            assert_eq!(binary["hashes"][0]["content"], hash);
            assert_ne!(library, &binary["bom-ref"]);
            let depends = |id: &Value| {
                let dep = bom["dependencies"].as_array().unwrap().iter().find(|d| d["ref"] == *id).unwrap();
                dep["dependsOn"].as_array().unwrap()
            };
            assert!(depends(&component("lighter")["bom-ref"]).contains(library));
            assert!(depends(&bom["metadata"]["component"]["bom-ref"]).contains(&binary["bom-ref"]));
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_universal_package_keeps_both_slices_and_shares_crates() {
        let root = crate::testutil::dir("package-sbom");
        let version = Version::parse("1.0.0").unwrap();
        let mut dists = Vec::new();
        for triple in ["aarch64-apple-darwin", "x86_64-apple-darwin"] {
            let dist = root.join(triple);
            std::fs::create_dir_all(dist.join("sbom")).unwrap();
            for exe in ["lighter", "lighter-worker"] {
                let bom = executable_bom(exe, &"a".repeat(64));
                std::fs::write(dist.join(format!("sbom/{exe}.cdx.json")), bom.to_string()).unwrap();
            }
            dists.push(dist);
        }
        let file = root.join("Lighter-1.0.0-universal.dmg");
        std::fs::write(&file, b"dmg").unwrap();
        let runtime = json!({ "type": "library", "bom-ref": "extra:runtime", "name": "runtime" });
        let contents = Contents { dists: dists.iter().map(PathBuf::as_path).collect(), components: vec![runtime] };
        let bom = package(Artifact::Dmg, &version, &file, &contents).unwrap();
        let refs = assert_consistent(&bom);
        assert_eq!(recorded_sha256(&bom), Some(sha256_bytes(b"dmg").as_str()));
        assert_eq!(bom["metadata"]["component"]["name"], "Lighter-1.0.0-universal.dmg");
        assert!(refs.contains(&"aarch64-apple-darwin/path:lighter@1.0.0".to_owned()));
        assert!(refs.contains(&"x86_64-apple-darwin/tool:qpdf@12:qpdf/qpdf".to_owned()));
        assert_eq!(refs.iter().filter(|r| r.as_str() == "pkg:cargo/serde@1.0.0").count(), 1);
        let serde = bom["components"].as_array().unwrap().iter().find(|c| c["name"] == "serde").unwrap();
        assert_eq!(serde["scope"], "required", "shipped by one executable is shipped");
        let top = bom["dependencies"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["ref"] == "artifact:Lighter-1.0.0-universal.dmg")
            .unwrap();
        assert_eq!(top["dependsOn"].as_array().unwrap().len(), 5, "four executables and the extra part");
        let channel = &bom["metadata"]["component"]["properties"][1];
        assert_eq!(channel["value"], "dmg");

        // The same inputs give the same SBOM.
        let again = package(Artifact::Dmg, &version, &file, &contents).unwrap();
        assert_eq!(again["serialNumber"], bom["serialNumber"]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_dist_without_sboms_is_refused() {
        let root = crate::testutil::dir("package-sbom-missing");
        let dist = root.join("x86_64-pc-windows-msvc");
        std::fs::create_dir_all(&dist).unwrap();
        let file = root.join("Lighter-1.0.0-x64.msi");
        std::fs::write(&file, b"msi").unwrap();
        let contents = Contents { dists: vec![&dist], components: vec![] };
        let err =
            package(Artifact::Msi(crate::package::Arch::X86_64), &Version::parse("1.0.0").unwrap(), &file, &contents)
                .unwrap_err();
        assert!(format!("{err:#}").contains("cargo xtask dist"), "{err:#}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn bundles_and_sources_are_consistent() {
        let root = crate::testutil::dir("package-sbom-other");
        let version = Version::parse("1.0.0").unwrap();
        let file = root.join("lighter-1.0.0-offline-windows.zip");
        std::fs::write(&file, b"zip").unwrap();
        let members = [
            Member {
                name: "Lighter-1.0.0-x64.msi".into(),
                sha256: "b".repeat(64),
                sbom: Some("Lighter-1.0.0-x64.msi.cdx.json".into()),
            },
            Member { name: "INSTALL-OFFLINE.txt".into(), sha256: "c".repeat(64), sbom: None },
        ];
        let bom = bundle(Artifact::OfflineBundle(crate::package::Bundle::Windows), &version, &file, &members).unwrap();
        assert_consistent(&bom);
        let msi = bom["components"].as_array().unwrap().iter().find(|c| c["name"] == "Lighter-1.0.0-x64.msi").unwrap();
        assert_eq!(msi["externalReferences"][0]["type"], "bom");

        let lock = root.join("Cargo.lock");
        std::fs::write(
            &lock,
            "version = 4\n[[package]]\nname = \"lighter\"\nversion = \"1.0.0\"\n\n[[package]]\nname = \"serde\"\nversion = \"1.0.1\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"00ff\"\n",
        )
        .unwrap();
        let src = root.join("lighter-1.0.0-src.tar.xz");
        std::fs::write(&src, b"src").unwrap();
        let bom = source(&version, &src, &lock).unwrap();
        let refs = assert_consistent(&bom);
        assert!(refs.contains(&"pkg:cargo/serde@1.0.1".to_owned()) && refs.contains(&"path:lighter@1.0.0".to_owned()));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
