//! `cargo xtask sbom`: a CycloneDX 1.5 JSON SBOM per shipped executable,
//! from the executable's own `cargo tree -p` resolution (features included), plus the bundled
//! programs it starts and the fonts it embeds, with their hashes.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::cache::{Cache, sha256_bytes, sha256_file};
use crate::executables::{self, Executable};
use crate::lock::DepsLock;
use crate::metadata::{Graph, Key, Metadata, Package};
use crate::spdx::Expr;
use crate::tools::{self, PreparedTools};
use crate::ui;
use crate::workspace::{Target, Workspace, select_targets};

#[derive(Debug, clap::Args)]
pub struct Args {
    /// Target triple to describe (repeatable) [default: the host]
    #[arg(long = "target", value_name = "TRIPLE")]
    pub targets: Vec<String>,
    /// Write the SBOMs here instead of <dist>/sbom (one subfolder per target when several)
    #[arg(long, value_name = "DIR")]
    pub out: Option<PathBuf>,
}

pub fn run(workspace: &Workspace, args: &Args) -> Result<()> {
    let metadata = Metadata::load(workspace)?;
    let lock = DepsLock::load(&workspace.lock_path())?;
    let cache = Cache::from_env()?;
    let targets = select_targets(workspace, &args.targets, false)?;
    for target in &targets {
        let tools = tools::prepare(workspace, &lock, &cache, target, false)?;
        let dist = workspace.dist_dir(target);
        let binaries = dist.is_dir().then_some(dist.as_path());
        let out = match &args.out {
            Some(out) if targets.len() > 1 => out.join(target.triple()),
            Some(out) => out.clone(),
            None if binaries.is_some() => dist.join("sbom"),
            None => {
                // Never create a dist folder that holds only SBOMs: other commands would take it
                // for a build.
                let out = workspace.target_dir.join("sbom").join(target.triple());
                ui::note(format!(
                    "no dist folder for {target}; the SBOMs go to {} without the binaries' hashes",
                    ui::path(&out)
                ));
                out
            }
        };
        let graphs = executables::for_target(target)
            .into_iter()
            .map(|exe| Ok((exe, Graph::resolve(workspace, exe.package, target)?)))
            .collect::<Result<Vec<_>>>()?;
        write_all(workspace, target, &lock, &metadata, &tools, &graphs, binaries, &out)?;
        if args.out.is_none() && binaries.is_some() {
            crate::checksums::write(&dist)?;
        }
    }
    Ok(())
}

/// Writes `<out>/<executable>.cdx.json` for each executable of `target`. `binaries` is the dist
/// folder holding the built files, whose hashes the SBOMs record.
#[allow(clippy::too_many_arguments)]
pub fn write_all(
    workspace: &Workspace,
    target: &Target,
    lock: &DepsLock,
    metadata: &Metadata,
    tools: &PreparedTools,
    graphs: &[(&Executable, Graph)],
    binaries: Option<&Path>,
    out: &Path,
) -> Result<()> {
    std::fs::create_dir_all(out).with_context(|| format!("creating {}", out.display()))?;
    for (exe, graph) in graphs {
        let bom = build(&Inputs { workspace, target, metadata, lock, tools, exe, graph, binaries })?;
        let path = out.join(format!("{}.cdx.json", exe.name()));
        std::fs::write(&path, serde_json::to_string_pretty(&bom)? + "\n")?;
        let count = bom["components"].as_array().map_or(0, Vec::len);
        ui::status("Wrote", format!("sbom/{}.cdx.json ({count} components)", exe.name()));
    }
    Ok(())
}

/// After signing changed the binaries: records the new hashes of the executables and of the
/// bundled files in the dist folder's existing SBOMs (new serial number and timestamp), without
/// resolving anything again, so the SBOMs keep describing what was built. Returns how many
/// SBOMs were updated.
pub fn refresh_hashes(dist: &Path, target: &Target) -> Result<usize> {
    let mut updated = 0;
    for exe in executables::for_target(target) {
        let path = dist.join("sbom").join(format!("{}.cdx.json", exe.name()));
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        let mut bom: Value = serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        let binary = dist.join(exe.shipped_file(target));
        if binary.is_file() {
            bom["metadata"]["component"]["hashes"] = json!([{ "alg": "SHA-256", "content": sha256_file(&binary)? }]);
        }
        if let Some(components) = bom["components"].as_array_mut() {
            refresh_files(dist, components)?;
        }
        set_identity(&mut bom)?;
        std::fs::write(&path, serde_json::to_string_pretty(&bom)? + "\n")?;
        updated += 1;
    }
    Ok(updated)
}

/// `file` components named by their path in the dist folder (`tools/qpdf/qpdf.exe`) get the
/// file's current hash.
fn refresh_files(dist: &Path, components: &mut [Value]) -> Result<()> {
    for component in components {
        if component["type"] == "file"
            && let Some(name) = component["name"].as_str()
            && name.starts_with("tools/")
            && !name.split('/').any(|part| part == "..")
        {
            let file = dist.join(name);
            if file.is_file() {
                component["hashes"] = json!([{ "alg": "SHA-256", "content": sha256_file(&file)? }]);
            }
        }
        if let Some(children) = component["components"].as_array_mut() {
            refresh_files(dist, children)?;
        }
    }
    Ok(())
}

/// Serial number (a UUID derived from the content, so the same inputs give the same SBOM) and
/// timestamp.
fn set_identity(bom: &mut Value) -> Result<()> {
    if let Some(map) = bom.as_object_mut() {
        map.remove("serialNumber");
    }
    if let Some(meta) = bom["metadata"].as_object_mut() {
        meta.remove("timestamp");
    }
    let digest = sha256_bytes(serde_json::to_string(bom)?.as_bytes());
    bom["serialNumber"] = json!(format!("urn:uuid:{}", uuid_v8(&digest)));
    bom["metadata"]["timestamp"] = json!(timestamp()?);
    Ok(())
}

struct Inputs<'a> {
    workspace: &'a Workspace,
    target: &'a Target,
    metadata: &'a Metadata,
    lock: &'a DepsLock,
    tools: &'a PreparedTools,
    exe: &'a Executable,
    graph: &'a Graph,
    binaries: Option<&'a Path>,
}

fn bom_ref(package: &Package) -> String {
    if package.source.is_some() {
        purl(&package.key)
    } else {
        format!("path:{}@{}", package.key.name, package.key.version)
    }
}

fn purl(key: &Key) -> String {
    format!("pkg:cargo/{}@{}", key.name, key.version)
}

/// CycloneDX `licenses`: a listed SPDX identifier as `license.id`; anything else (a
/// `LicenseRef-`, which `id` may not hold, or a compound expression) as an `expression`.
fn licenses(expression: Option<&str>) -> Value {
    match expression.map(Expr::parse) {
        Some(Ok(Expr::License(id))) if !id.starts_with("LicenseRef-") && !id.starts_with("DocumentRef-") => {
            json!([{ "license": { "id": id } }])
        }
        Some(Ok(expr)) => json!([{ "expression": expr.to_string() }]),
        Some(Err(_)) => json!([{ "license": { "name": expression.unwrap_or_default() } }]),
        None => json!([]),
    }
}

fn build(inputs: &Inputs<'_>) -> Result<Value> {
    let Inputs { workspace, target, metadata, lock, tools, exe, graph, binaries } = *inputs;
    let mut components = Vec::new();
    let mut refs: BTreeMap<&Key, String> = BTreeMap::new();
    for key in graph.nodes.keys() {
        refs.insert(key, bom_ref(metadata.get(key)?));
    }
    for node in graph.nodes.values().filter(|n| n.key != graph.root) {
        let package = metadata.get(&node.key)?;
        let mut c = json!({
            "type": "library",
            "bom-ref": refs[&node.key],
            "name": node.key.name,
            "version": node.key.version,
            // Build scripts and proc-macros run at build time; they are not in the binary.
            "scope": if node.shipped { "required" } else { "excluded" },
            "licenses": licenses(node.license.as_deref().or(package.license.as_deref())),
        });
        if package.source.is_some() {
            c["purl"] = json!(purl(&node.key));
        }
        if let Some(sum) = &package.checksum {
            c["hashes"] = json!([{ "alg": "SHA-256", "content": sum }]);
        }
        if let Some(description) = &package.description {
            c["description"] = json!(description.trim());
        }
        if !package.authors.is_empty() {
            c["author"] = json!(package.authors.join(", "));
        }
        let mut external = Vec::new();
        if let Some(repo) = &package.repository {
            external.push(json!({ "type": "vcs", "url": repo }));
        }
        if let Some(source) = package.source.as_deref().filter(|s| s.starts_with("registry+")) {
            external.push(json!({ "type": "distribution", "url": format!("https://crates.io/crates/{}/{}", node.key.name, node.key.version), "comment": source }));
        }
        if !external.is_empty() {
            c["externalReferences"] = json!(external);
        }
        if !node.features.is_empty() {
            c["properties"] = json!([{ "name": "cargo:features", "value": node.features.iter().cloned().collect::<Vec<_>>().join(",") }]);
        }
        components.push(c);
    }

    let mut dependencies: Vec<Value> = graph
        .nodes
        .values()
        .map(
            |n| json!({ "ref": refs[&n.key], "dependsOn": n.deps.iter().map(|d| refs[d].clone()).collect::<Vec<_>>() }),
        )
        .collect();
    let root_ref = refs[&graph.root].clone();
    let mut root_extra = Vec::new();

    if exe.runs_tools {
        let mut by_name: BTreeMap<&str, Vec<&crate::lock::Tool>> = BTreeMap::new();
        for tool in &tools.tools {
            by_name.entry(tool.name.as_str()).or_default().push(tool);
        }
        for (name, entries) in by_name {
            let first = entries[0];
            let tool_ref = format!("tool:{name}@{}", first.version);
            let files: Vec<Value> = tools
                .files_of(name)
                .map(|f| json!({ "type": "file", "bom-ref": format!("{tool_ref}:{}", f.path), "name": format!("tools/{}", f.path), "hashes": [{ "alg": "SHA-256", "content": f.sha256 }] }))
                .collect();
            let parts: Vec<Value> = entries
                .iter()
                .flat_map(|t| &t.component)
                .map(|c| {
                    json!({
                        "type": "library",
                        "bom-ref": format!("{tool_ref}:{}@{}", c.name, c.version),
                        "name": c.name,
                        "version": c.version,
                        "licenses": licenses(Some(&c.license)),
                        "externalReferences": [{ "type": "source-distribution", "url": c.source }],
                    })
                })
                .collect();
            let mut external: Vec<Value> = entries
                .iter()
                .map(|t| json!({ "type": "distribution", "url": t.url, "hashes": [{ "alg": "SHA-256", "content": t.sha256 }] }))
                .collect();
            external.push(json!({ "type": "source-distribution", "url": first.source }));
            components.push(json!({
                "type": "application",
                "bom-ref": tool_ref,
                "name": name,
                "version": first.version,
                "scope": "required",
                "licenses": licenses(Some(&first.license)),
                "description": format!("Bundled program, run as a separate sandboxed process from tools/{name}/"),
                "externalReferences": external,
                "components": files.into_iter().chain(parts).collect::<Vec<_>>(),
            }));
            root_extra.push(tool_ref);
        }
    }

    // Fonts: lighter-ui embeds the TTFs, lighter-server (the `lighter serve` page) the WOFF2s.
    let has = |name: &str| graph.nodes.keys().any(|k| k.name == name);
    for (crate_name, ext) in [("lighter-ui", "ttf"), ("lighter-server", "woff2")] {
        if !has(crate_name) {
            continue;
        }
        for font in &lock.source_font {
            let file = workspace.root.join("assets").join("fonts").join(format!("{}.{ext}", font.output));
            let font_ref = format!("font:{}.{ext}", font.output);
            components.push(json!({
                "type": "file",
                "bom-ref": font_ref,
                "name": format!("{}.{ext}", font.output),
                "version": font.version,
                "scope": "required",
                "description": format!("{} {} subset, embedded by {crate_name}", font.name, font.version),
                "licenses": licenses(Some(&font.license)),
                "hashes": [{ "alg": "SHA-256", "content": sha256_file(&file)? }],
                "externalReferences": [{ "type": "distribution", "url": font.url, "hashes": [{ "alg": "SHA-256", "content": font.sha256 }] }],
            }));
            root_extra.push(font_ref);
        }
    }
    if let Some(root) = dependencies.iter_mut().find(|d| d["ref"] == root_ref.as_str())
        && let Some(list) = root["dependsOn"].as_array_mut()
    {
        list.extend(root_extra.into_iter().map(Value::from));
    }

    let root_package = metadata.get(&graph.root)?;
    let mut root = json!({
        "type": "application",
        "bom-ref": root_ref,
        "name": exe.name(),
        "version": graph.root.version,
        "description": root_package.description.clone().unwrap_or_default(),
        "licenses": licenses(root_package.license.as_deref()),
        "properties": [
            { "name": "cargo:package", "value": exe.package },
            { "name": "cargo:profile", "value": exe.profile },
            { "name": "cargo:target", "value": target.triple() },
        ],
    });
    let root_features = &graph.nodes[&graph.root].features;
    if !root_features.is_empty()
        && let Some(properties) = root["properties"].as_array_mut()
    {
        let list = root_features.iter().cloned().collect::<Vec<_>>().join(",");
        properties.push(json!({ "name": "cargo:features", "value": list }));
    }
    if let Some(binary) = binaries.map(|dir| dir.join(exe.shipped_file(target)))
        && binary.is_file()
    {
        root["hashes"] = json!([{ "alg": "SHA-256", "content": sha256_file(&binary)? }]);
    }
    if let Some(repo) = &root_package.repository {
        root["externalReferences"] = json!([{ "type": "vcs", "url": repo }]);
    }

    let mut bom = json!({
        "bomFormat": "CycloneDX",
        "specVersion": "1.5",
        "version": 1,
        "metadata": {
            "tools": { "components": [{ "type": "application", "name": "cargo-xtask (Lighter)", "version": env!("CARGO_PKG_VERSION") }] },
            "component": root,
        },
        "components": components,
        "dependencies": dependencies,
    });
    set_identity(&mut bom)?;
    Ok(bom)
}

fn uuid_v8(hex: &str) -> String {
    let mut b: Vec<u8> = (0..16).map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap_or(0)).collect();
    b[6] = (b[6] & 0x0f) | 0x80;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = crate::cache::hex(&b);
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

/// `SOURCE_DATE_EPOCH` (reproducible builds) or now, as RFC 3339 UTC.
fn timestamp() -> Result<String> {
    let secs = match std::env::var("SOURCE_DATE_EPOCH") {
        Ok(v) => v.trim().parse::<i64>().context("SOURCE_DATE_EPOCH must be whole seconds since 1970")?,
        Err(_) => std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs().try_into()?,
    };
    Ok(rfc3339(secs))
}

fn rfc3339(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // Civil-from-days (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_and_serials_are_well_formed() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(1_797_021_924), "2026-12-11T20:45:24Z");
        assert_eq!(rfc3339(951_782_400), "2000-02-29T00:00:00Z");
        let id = uuid_v8(&sha256_bytes(b"x"));
        assert_eq!(id.len(), 36);
        assert_eq!(&id[14..15], "8");
        assert!(matches!(&id[19..20], "8" | "9" | "a" | "b"));
    }

    #[test]
    fn licences_use_ids_or_normalized_expressions() {
        assert_eq!(licenses(Some("MIT")), json!([{ "license": { "id": "MIT" } }]));
        assert_eq!(licenses(Some("MIT/Apache-2.0")), json!([{ "expression": "MIT OR Apache-2.0" }]));
        assert_eq!(licenses(None), json!([]));
        // CycloneDX `license.id` only takes listed SPDX identifiers.
        assert_eq!(
            licenses(Some("LicenseRef-Microsoft-Visual-Studio-Distributable-Code")),
            json!([{ "expression": "LicenseRef-Microsoft-Visual-Studio-Distributable-Code" }])
        );
    }

    use std::collections::BTreeSet;

    use crate::lock::{Component, Tool};
    use crate::metadata::Node;
    use crate::tools::ToolFile;

    fn key(name: &str) -> Key {
        Key { name: name.into(), version: "1.0.0".into() }
    }

    fn package(name: &str, registry: bool) -> (Key, Package) {
        let package = Package {
            key: key(name),
            license: Some("MIT OR Apache-2.0".into()),
            license_file: None,
            dir: PathBuf::from(name),
            repository: None,
            authors: vec![],
            description: Some(format!("{name} crate")),
            source: registry.then(|| "registry+https://github.com/rust-lang/crates.io-index".to_owned()),
            checksum: registry.then(|| "ab".repeat(32)),
            workspace_member: !registry,
        };
        (key(name), package)
    }

    fn node(name: &str, shipped: bool, deps: &[&str]) -> (Key, Node) {
        let node = Node {
            key: key(name),
            license: Some("MIT OR Apache-2.0".into()),
            features: BTreeSet::from(["default".to_owned()]),
            shipped,
            deps: deps.iter().map(|d| key(d)).collect(),
        };
        (key(name), node)
    }

    fn collect_refs(components: &[Value], out: &mut Vec<String>) {
        for c in components {
            out.push(c["bom-ref"].as_str().unwrap().to_owned());
            if let Some(children) = c["components"].as_array() {
                collect_refs(children, out);
            }
        }
    }

    fn find_file<'a>(components: &'a [Value], name: &str) -> Option<&'a Value> {
        components.iter().find_map(|c| {
            if c["name"] == name {
                return Some(c);
            }
            c["components"].as_array().and_then(|children| find_file(children, name))
        })
    }

    #[test]
    fn sboms_are_consistent_and_follow_signing() {
        let root = crate::testutil::dir("sbom");
        let target = Target::new("x86_64-pc-windows-msvc").unwrap();
        let workspace = Workspace {
            root: root.join("repo"),
            target_dir: root.join("target"),
            host: target.clone(),
            version: "1.0.0".into(),
            locked: false,
        };
        let graph = Graph {
            root: key("lighter-cli"),
            nodes: BTreeMap::from([
                node("lighter-cli", true, &["serde", "cc"]),
                node("serde", true, &[]),
                node("cc", false, &[]),
            ]),
        };
        let metadata = Metadata {
            packages: BTreeMap::from([package("lighter-cli", false), package("serde", true), package("cc", true)]),
        };
        let runtime = Component {
            name: "Microsoft Visual C++ runtime".into(),
            version: "14".into(),
            license: "LicenseRef-Microsoft-Visual-Studio-Distributable-Code".into(),
            files: vec!["bin/vcruntime140.dll".into()],
            copyright: vec![],
            notice: Some("Distributable Code".into()),
            source: "https://visualstudio.microsoft.com/license-terms/".into(),
        };
        let tool = Tool {
            name: "qpdf".into(),
            target: target.triple().into(),
            version: "12.4.3".into(),
            url: "https://example.org/qpdf.zip".into(),
            sha256: "0".repeat(64),
            strip: String::new(),
            files: vec!["bin/qpdf.exe".into()],
            libs: vec![],
            license: "Apache-2.0".into(),
            notices: vec![],
            source: "https://example.org/qpdf.tar.gz".into(),
            component: vec![runtime],
        };
        let lock = DepsLock { tool: vec![tool.clone()], build_tool: vec![], source_font: vec![] };
        let dist = root.join("dist");
        std::fs::create_dir_all(dist.join("tools/qpdf")).unwrap();
        std::fs::write(dist.join("lighter.exe"), b"unsigned").unwrap();
        std::fs::write(dist.join("tools/qpdf/qpdf.exe"), b"qpdf").unwrap();
        let tools = PreparedTools {
            dir: root.join("tools"),
            target: target.clone(),
            tools: vec![tool],
            files: vec![ToolFile {
                path: "qpdf/qpdf.exe".into(),
                tool: "qpdf".into(),
                member: "bin/qpdf.exe".into(),
                sha256: sha256_bytes(b"qpdf"),
                size: 4,
            }],
        };
        let cli = &executables::EXECUTABLES[0];
        let inputs = Inputs {
            workspace: &workspace,
            target: &target,
            metadata: &metadata,
            lock: &lock,
            tools: &tools,
            exe: cli,
            graph: &graph,
            binaries: Some(&dist),
        };
        let bom = build(&inputs).unwrap();

        let components = bom["components"].as_array().unwrap();
        let mut refs = vec![bom["metadata"]["component"]["bom-ref"].as_str().unwrap().to_owned()];
        collect_refs(components, &mut refs);
        let unique: BTreeSet<_> = refs.iter().collect();
        assert_eq!(unique.len(), refs.len(), "bom-refs are unique: {refs:?}");
        for dep in bom["dependencies"].as_array().unwrap() {
            assert!(unique.contains(&dep["ref"].as_str().unwrap().to_owned()), "{dep}");
            for on in dep["dependsOn"].as_array().unwrap() {
                assert!(unique.contains(&on.as_str().unwrap().to_owned()), "dangling {on}");
            }
        }
        let root_deps = &bom["dependencies"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["ref"] == "path:lighter-cli@1.0.0")
            .unwrap()["dependsOn"];
        assert!(root_deps.as_array().unwrap().iter().any(|d| d == "tool:qpdf@12.4.3"), "{root_deps}");
        assert_eq!(bom["metadata"]["component"]["hashes"][0]["content"], sha256_bytes(b"unsigned"));
        let cc = components.iter().find(|c| c["name"] == "cc").unwrap();
        assert_eq!(cc["scope"], "excluded", "build-time crates are not in the binary");
        assert_eq!(components.iter().find(|c| c["name"] == "serde").unwrap()["purl"], "pkg:cargo/serde@1.0.0");
        let runtime = find_file(components, "Microsoft Visual C++ runtime").unwrap();
        assert!(runtime["licenses"][0]["expression"].is_string(), "{runtime}");
        assert!(bom["serialNumber"].as_str().unwrap().starts_with("urn:uuid:"));

        // Signing rewrites the binaries (and on macOS the bundled tools): only the hashes move.
        std::fs::create_dir_all(dist.join("sbom")).unwrap();
        std::fs::write(dist.join("sbom/lighter.cdx.json"), serde_json::to_string_pretty(&bom).unwrap()).unwrap();
        std::fs::write(dist.join("lighter.exe"), b"signed").unwrap();
        std::fs::write(dist.join("tools/qpdf/qpdf.exe"), b"qpdf, signed").unwrap();
        assert_eq!(refresh_hashes(&dist, &target).unwrap(), 1);
        let after: Value = serde_json::from_slice(&std::fs::read(dist.join("sbom/lighter.cdx.json")).unwrap()).unwrap();
        assert_eq!(after["metadata"]["component"]["hashes"][0]["content"], sha256_bytes(b"signed"));
        let qpdf = find_file(after["components"].as_array().unwrap(), "tools/qpdf/qpdf.exe").unwrap();
        assert_eq!(qpdf["hashes"][0]["content"], sha256_bytes(b"qpdf, signed"));
        assert_ne!(after["serialNumber"], bom["serialNumber"], "changed content, new serial");
        assert_eq!(after["components"].as_array().unwrap().len(), components.len());
        assert_eq!(after["dependencies"], bom["dependencies"], "the dependency graph is kept as built");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
