//! Build Docker/OCI archives offline. The base image is already verified and cached by
//! fetch-deps. Reuse its layers unchanged, adding a single reproducible tar layer on top.
//! Nothing executes the target binaries during cross-packaging.

mod verify;

use std::collections::BTreeSet;
use std::fs;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use crate::cache::{Cache, sha256_bytes, sha256_file};
use crate::lock::Lock;
use crate::package::archive::{self, Entry, MODE_EXECUTABLE, MODE_FILE};
use crate::package::{
    Arch, Artifact, Layout, OCI_IMAGE, Output, Repository, Scratch, Version, contents, sbom, source_date_epoch,
};
use crate::package_linux::layout;
use crate::tools::{OciLayout, base_image_layout};
use crate::verify::{Report, Request};
use crate::workspace::{Os, Workspace, parse_targets};

const BASE: &str = "distroless-cc";
const CONFIG_MEDIA: &str = "application/vnd.oci.image.config.v1+json";
const MANIFEST_MEDIA: &str = "application/vnd.oci.image.manifest.v1+json";

#[derive(Debug, clap::Args)]
pub struct Args {
    /// Target triple to package; repeatable [default: both Linux targets]
    #[arg(long = "target", value_name = "TRIPLE")]
    pub targets: Vec<String>,
}

pub fn run(workspace: &Workspace, args: &Args) -> Result<()> {
    let targets = if args.targets.is_empty() {
        Arch::ALL.iter().map(|a| a.target(Os::Linux)).collect()
    } else {
        parse_targets(&args.targets)?
    };
    let layout = Layout::new(workspace)?;
    let source = Repository::load(workspace)?.url();
    let revision = revision(&workspace.root);
    let epoch = source_date_epoch(&workspace.root)?;
    let lock = Lock::load(&workspace.lock_path())?;
    let base = base_image_layout(workspace, &lock, &Cache::from_env()?, BASE, false)?;
    let scratch = Scratch::create(workspace, "package-oci")?;
    for target in targets {
        ensure!(target.os()? == Os::Linux, "package-oci expects a Linux target, got {target}");
        let arch = Arch::of(&target)?;
        let artifact = Artifact::LinuxTarball(arch);
        let tarball = layout.path_of(artifact);
        let file = artifact.file_name(&layout.version);
        let stem = file.strip_suffix(".tar.xz").context("invalid Linux tarball name")?;
        let work = scratch.join(target.triple());
        let unpacked = contents::unpack(&tarball, artifact, &work).with_context(|| {
            format!("reading {}; run cargo xtask package-linux --target {target} --format tar first", tarball.display())
        })?;
        let root = unpacked.root.join(stem);
        let files = payload(&root, &work, arch)?;
        let layer = work.join("layer.tar");
        archive::write_tar(BufWriter::new(fs::File::create(&layer)?), files, epoch)?.flush()?;
        let output = Output::create(&layout, Artifact::OciImage(arch))?;
        let settings = Image { arch, version: layout.version, source: &source, revision: &revision, epoch };
        settings.write(&base, &layer, output.part())?;
        let component = json!({
            "type": "container", "bom-ref": format!("{}@{}", base.reference, base.digest),
            "name": base.reference, "version": base.digest,
            "hashes": [{"alg":"SHA-256","content":hex_digest(&base.digest)?}],
        });
        output.finish(&sbom::Contents { dists: vec![&work], components: vec![component] })?;
    }
    scratch.finish()
}

fn revision(root: &Path) -> String {
    if let Ok(sha) = std::env::var("GITHUB_SHA") {
        return sha;
    }
    Command::new("git")
        .current_dir(root)
        .args(["rev-parse", "--verify", "HEAD"])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        .unwrap_or_default()
}

/// The CLI uses lighter-app as its headless Wasmtime host. Keep those binaries and their
/// SBOMs together, without the desktop integration files from the Linux tarball.
fn payload(root: &Path, work: &Path, arch: Arch) -> Result<Vec<Entry>> {
    let mut entries = vec![
        Entry::dir("data"),
        Entry::dir("opt"),
        Entry::dir("opt/lighter"),
        Entry::bytes("opt/lighter/channel", b"oci\n".to_vec(), MODE_FILE),
    ];
    fs::create_dir_all(work.join("sbom"))?;
    for name in layout::EXECUTABLES {
        let path = root.join(name);
        let mut header = [0u8; 64];
        std::io::Read::read_exact(&mut fs::File::open(&path)?, &mut header)?;
        ensure!(layout::elf_arch(&header)? == arch, "{name} is not for {arch}");
        let sbom = format!("sbom/{name}.cdx.json");
        fs::copy(root.join(&sbom), work.join(&sbom))?;
        entries.push(Entry::file(format!("opt/lighter/{name}"), path, MODE_EXECUTABLE));
    }
    for file in layout::NOTICES {
        entries.push(Entry::file(format!("opt/lighter/{file}"), root.join(file), MODE_FILE));
    }
    for file in ["tools/ffmpeg/ffmpeg", "tools/ffmpeg/ffprobe", "tools/qpdf/qpdf"] {
        ensure!(root.join(file).is_file(), "missing {file} in the Linux tarball");
    }
    for sub in ["tools", "licenses"] {
        entries.extend(layout::tree(&root.join(sub), &format!("opt/lighter/{sub}"))?);
    }
    Ok(layout::with_parents(entries))
}

fn hex_digest(digest: &str) -> Result<&str> {
    digest
        .strip_prefix("sha256:")
        .filter(|v| v.len() == 64 && v.bytes().all(|x| x.is_ascii_hexdigit()))
        .context("invalid SHA-256 descriptor in image")
}

fn blob_name(digest: &str) -> Result<String> {
    Ok(format!("blobs/sha256/{}", hex_digest(digest)?))
}

fn blob(descriptor: &Value) -> Result<String> {
    blob_name(descriptor["digest"].as_str().context("image descriptor has no digest")?)
}

fn add_json(entries: &mut Vec<Entry>, document: &Value, media: &str) -> Result<Value> {
    let bytes = serde_json::to_vec(document)?;
    let digest = format!("sha256:{}", sha256_bytes(&bytes));
    let size = bytes.len();
    entries.push(Entry::bytes(blob_name(&digest)?, bytes, MODE_FILE));
    Ok(json!({"mediaType":media,"size":size,"digest":digest}))
}

fn tags(version: Version) -> Vec<String> {
    let mut tags = vec![format!("{OCI_IMAGE}:{version}")];
    if !version.is_prerelease() {
        tags.push(format!("{OCI_IMAGE}:latest"));
    }
    tags
}

struct Image<'a> {
    arch: Arch,
    version: Version,
    source: &'a str,
    revision: &'a str,
    epoch: u64,
}

impl Image<'_> {
    fn configure(&self, config: &mut Value, digest: &str) -> Result<()> {
        let arch = self.arch.debian();
        ensure!(config["architecture"] == arch && config["os"] == "linux", "expected linux/{arch} in base config");
        let created = archive::rfc3339(self.epoch);
        config["created"] = json!(created);
        let settings = &mut config["config"];
        settings["User"] = json!("65532:65532");
        settings["WorkingDir"] = json!("/data");
        // A caller can map any host uid. Keep configuration and conversion scratch space
        // writable for that uid, outside the user's bind-mounted input directory.
        let mut env = settings["Env"].as_array().cloned().unwrap_or_default();
        env.retain(|item| !item.as_str().is_some_and(|s| s.starts_with("HOME=")));
        env.push(json!("HOME=/tmp"));
        settings["Env"] = Value::Array(env);
        settings["Entrypoint"] = json!(["/opt/lighter/lighter"]);
        settings["Cmd"] = json!(["serve", "--bind", "0.0.0.0:8080"]);
        settings["ExposedPorts"] = json!({"8080/tcp":{}});
        settings["Labels"] = json!({
            "org.opencontainers.image.title":"Lighter",
            "org.opencontainers.image.source": self.source,
            "org.opencontainers.image.version": self.version.to_string(),
            "org.opencontainers.image.created": created,
            "org.opencontainers.image.licenses":"(MIT OR Apache-2.0) AND GPL-3.0-or-later",
        });
        if !self.revision.is_empty() {
            settings["Labels"]["org.opencontainers.image.revision"] = json!(self.revision);
        }
        config["rootfs"]["diff_ids"].as_array_mut().context("no rootfs diff_ids in base")?.push(json!(digest));
        config["history"].as_array_mut().context("no history in base")?.push(json!({
            "created": created, "created_by": "COPY CLI, workers, tools and licenses /opt/lighter/"
        }));
        Ok(())
    }

    fn write(&self, base: &OciLayout, layer: &Path, destination: &Path) -> Result<()> {
        let arch = self.arch.debian();
        let index = sbom::read(&base.dir.join(blob_name(&base.digest)?))?;
        let descriptor = index["manifests"]
            .as_array()
            .context("base image index has no manifests")?
            .iter()
            .find(|m| m["platform"]["os"] == "linux" && m["platform"]["architecture"] == arch)
            .with_context(|| format!("no linux/{arch} base image"))?;
        let mut manifest = sbom::read(&base.dir.join(blob(descriptor)?))?;
        let mut config = sbom::read(&base.dir.join(blob(&manifest["config"])?))?;
        let mut entries = Vec::new();
        let mut included = BTreeSet::new();
        let mut docker_layers = Vec::new();
        let layers = manifest["layers"].as_array_mut().context("missing base layers")?;
        ensure!(
            config["rootfs"]["diff_ids"].as_array().is_some_and(|ids| ids.len() == layers.len()),
            "base layers disagree with image configuration"
        );
        for item in layers.iter() {
            let name = blob(item)?;
            if included.insert(name.clone()) {
                entries.push(Entry::file(&name, base.dir.join(&name), MODE_FILE));
            }
            docker_layers.push(name);
        }

        // A plain tar has the same layer digest and uncompressed diff ID. Keep it uncompressed
        // for docker load without requiring a gzip or zstd encoder on the build host.
        let digest = format!("sha256:{}", sha256_file(layer)?);
        let name = blob_name(&digest)?;
        entries.push(Entry::file(&name, layer, MODE_FILE));
        docker_layers.push(name);
        layers.push(json!({"mediaType":"application/vnd.oci.image.layer.v1.tar","size":fs::metadata(layer)?.len(),"digest":digest}));
        self.configure(&mut config, &digest)?;
        manifest["config"] = add_json(&mut entries, &config, CONFIG_MEDIA)?;

        let tags = tags(self.version);
        let docker = json!([{"Config":blob(&manifest["config"])?,"RepoTags":tags,"Layers":docker_layers}]);
        entries.push(Entry::bytes("manifest.json", serde_json::to_vec(&docker)?, MODE_FILE));
        let image = add_json(&mut entries, &manifest, MANIFEST_MEDIA)?;
        let mut manifests = Vec::new();
        for tag in tags {
            let mut item = image.clone();
            item["platform"] = json!({"architecture":arch,"os":"linux"});
            item["annotations"] = json!({
                "io.containerd.image.name": tag,
                "org.opencontainers.image.ref.name": tag.rsplit(':').next().context("no image tag")?,
            });
            manifests.push(item);
        }
        let index =
            json!({"schemaVersion":2,"mediaType":"application/vnd.oci.image.index.v1+json","manifests":manifests});
        entries.push(Entry::bytes("index.json", serde_json::to_vec(&index)?, MODE_FILE));
        entries.push(Entry::bytes("oci-layout", br#"{"imageLayoutVersion":"1.0.0"}"#.to_vec(), MODE_FILE));
        archive::write_tar(BufWriter::new(fs::File::create(destination)?), entries, self.epoch)?.flush()?;
        Ok(())
    }
}

pub fn verify(request: &Request<'_>, report: &mut Report) -> Result<()> {
    verify::run(request, report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn untrusted_digests_are_never_paths() {
        assert!(blob_name("sha256:../../bad").is_err());
        assert!(blob_name(&format!("sha512:{}", "a".repeat(64))).is_err());
        assert_eq!(
            blob_name(&format!("sha256:{}", "8".repeat(64))).unwrap(),
            format!("blobs/sha256/{}", "8".repeat(64))
        );
    }

    #[test]
    fn rc_images_cannot_replace_latest() {
        assert_eq!(tags(Version::parse("1.2.3-rc.1").unwrap()), ["localhost/lighter:1.2.3-rc.1"]);
        assert_eq!(tags(Version::parse("1.2.3").unwrap()), ["localhost/lighter:1.2.3", "localhost/lighter:latest"]);
    }

    #[test]
    fn config_is_headless_nonroot_and_network_access_needs_a_token() {
        let image = Image {
            arch: Arch::Aarch64,
            version: Version::parse("1.2.3").unwrap(),
            source: "local",
            revision: "abc",
            epoch: 0,
        };
        let mut config = json!({"architecture":"arm64","os":"linux","config":{"Env":["PATH=/bin"]},"rootfs":{"diff_ids":[]},"history":[]});
        image.configure(&mut config, "sha256:layer").unwrap();
        assert_eq!(config["config"]["User"], "65532:65532");
        assert_eq!(config["config"]["Env"], json!(["PATH=/bin", "HOME=/tmp"]));
        assert_eq!(config["config"]["Cmd"], json!(["serve", "--bind", "0.0.0.0:8080"]));
        assert_eq!(config["config"]["Labels"]["org.opencontainers.image.revision"], "abc");
        assert_eq!(config["rootfs"]["diff_ids"], json!(["sha256:layer"]));
    }
}
