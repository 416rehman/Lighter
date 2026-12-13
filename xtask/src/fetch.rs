//! `cargo xtask fetch-deps`: download every pinned file the selected targets need into the cache
//! (once), verify it, and prepare the per-target tools folders. The only command that uses the
//! network; `--offline` checks that the cache is complete without it, `--mirror-only` that a
//! mirror is.
//!
//! `cargo xtask deps` runs the rest of the deps pipeline: the lock
//! hash, the `deps-<lockhash>` mirror, the from-source recipes in `packaging/deps/<recipe>/`
//! (built, published to `toolsrc-<recipe-hash>` and recorded in the lock), and the third-party
//! corresponding-source tarball.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;

use crate::cache::{Cache, Entry, cache_name, safe_file_name, sha256_bytes, sha256_file};
use crate::lock::{self, Lock, Pinned, Source, Tool};
use crate::notices::REPOSITORY;
use crate::package::archive::{self as tar_xz, MODE_EXECUTABLE, MODE_FILE};
use crate::package::{Layout, Scratch, source_date_epoch};
use crate::tools;
use crate::ui;
use crate::workspace::{Os, Target, Workspace, select_targets};

/// GitHub refuses release assets of 2 GiB or more.
const MAX_ASSET_BYTES: u64 = 2 * 1024 * 1024 * 1024;

#[derive(Debug, clap::Args)]
pub struct Args {
    /// Target triple to fetch bundled tools for (repeatable) [default: the host]
    #[arg(long = "target", value_name = "TRIPLE")]
    pub targets: Vec<String>,
    /// Fetch for every release target
    #[arg(long, conflicts_with = "targets")]
    pub all_targets: bool,
    /// Also fetch the upstream fonts `cargo xtask fonts` subsets
    #[arg(long)]
    pub fonts: bool,
    /// Also fetch the corresponding sources that `cargo xtask deps third-party-source` packs
    #[arg(long)]
    pub sources: bool,
    /// Fetch everything the lock pins: every target, the fonts, the build tools of every build
    /// host, the AppImage runtimes, the base images and the sources (what the mirror holds)
    #[arg(long, conflicts_with_all = ["targets", "all_targets"])]
    pub all: bool,
    /// Never download: verify that the cache holds every file, then prepare the tools folders
    /// from it
    #[arg(long)]
    pub offline: bool,
    /// Download only from LIGHTER_DEPS_MIRROR, never from upstream (proves a mirror complete)
    #[arg(long, conflicts_with = "offline")]
    pub mirror_only: bool,
}

pub fn run(workspace: &Workspace, args: &Args) -> Result<()> {
    let lock = Lock::load(&workspace.lock_path())?;
    let mut cache = Cache::from_env()?;
    if args.mirror_only {
        cache = cache.mirror_only()?;
    }
    let targets = select_targets(workspace, &args.targets, args.all_targets || args.all)?;
    let online = !args.offline;
    ui::status("Cache", ui::path(&cache.dir));
    if let Some(mirror) = cache.mirror() {
        ui::status("Mirror", if args.mirror_only { format!("{mirror} (only)") } else { mirror.to_owned() });
    }

    let selection = Selection {
        targets: targets.clone(),
        hosts: if args.all { lock_hosts(&lock) } else { vec![workspace.host.clone()] },
        fonts: args.fonts || args.all,
        sources: args.sources || args.all,
    };
    let files = selection.fetch(&lock, &cache, online)?;

    // The repair command: tools folders are checked file by file, not only by size.
    for target in &targets {
        tools::prepare_checked(workspace, &lock.deps, &cache, target, online, tools::Reuse::IfIntact)?;
    }
    tools::prepare_all_build_tools(workspace, &lock.deps, &cache, online)?;
    let size: u64 = files.values().filter_map(|path| std::fs::metadata(path).ok()).map(|m| m.len()).sum();
    let count = files.len();
    ui::status(
        "Finished",
        format!(
            "{count} pinned file{} verified ({}); builds and packaging now run offline",
            if count == 1 { "" } else { "s" },
            ui::bytes(size)
        ),
    );
    for target in &targets {
        ui::note(format!(
            "LIGHTER_TOOLS_DIR={} runs tests against the bundled tools",
            workspace.tools_dir(target).display()
        ));
    }
    Ok(())
}

/// What one run of `fetch-deps` (or `deps mirror`) covers.
struct Selection {
    targets: Vec<Target>,
    hosts: Vec<Target>,
    fonts: bool,
    sources: bool,
}

impl Selection {
    fn everything(lock: &Lock) -> Result<Selection> {
        Ok(Selection {
            targets: crate::workspace::parse_targets(crate::workspace::RELEASE_TARGETS)?,
            hosts: lock_hosts(lock),
            fonts: true,
            sources: true,
        })
    }

    /// Every pinned file except the base images, each once.
    fn pinned<'a>(&self, lock: &'a Lock) -> Vec<Box<dyn Pinned + 'a>> {
        let mut wanted: Vec<Box<dyn Pinned + 'a>> = Vec::new();
        for target in &self.targets {
            for tool in lock.deps.tools_for(target) {
                wanted.push(Box::new(tool.clone()));
            }
            if let Some(runtime) = lock.appimage_runtime_for(target) {
                wanted.push(Box::new(runtime.clone()));
            }
        }
        for host in &self.hosts {
            for tool in lock.deps.build_tools_for(host) {
                wanted.push(Box::new(tool.clone()));
            }
        }
        if self.fonts {
            for font in &lock.deps.source_font {
                wanted.push(Box::new(font.clone()));
            }
        }
        if self.sources {
            for source in &lock.source {
                wanted.push(Box::new(source.clone()));
            }
        }
        let mut seen = BTreeSet::new();
        wanted.retain(|item| seen.insert(cache_name(item.as_ref())));
        wanted
    }

    /// Verifies the selected files in the cache, downloading what is missing, and returns them by
    /// cache name (each file once, the base images' blobs included).
    fn fetch(&self, lock: &Lock, cache: &Cache, online: bool) -> Result<BTreeMap<String, PathBuf>> {
        let wanted = self.pinned(lock);
        check_and_fetch(cache, &wanted, online)?;
        let mut files: BTreeMap<String, PathBuf> =
            wanted.iter().map(|item| (cache_name(item.as_ref()), cache.path(item.as_ref()))).collect();
        // Base images are content-addressed below the pinned index, so they are walked, not
        // listed; platforms share some blobs.
        for image in self.images(lock) {
            for (item, path) in tools::base_image_blobs(image, cache, online)? {
                files.insert(cache_name(&item), path);
            }
        }
        Ok(files)
    }

    /// The OCI base images: the Linux packages need them.
    fn images<'a>(&self, lock: &'a Lock) -> Vec<&'a lock::BaseImage> {
        let linux = self.targets.iter().any(|t| t.os().is_ok_and(|os| os == Os::Linux));
        if linux { lock.base_image.iter().collect() } else { Vec::new() }
    }
}

/// Every build host the lock pins build tools for.
fn lock_hosts(lock: &Lock) -> Vec<Target> {
    let hosts: BTreeSet<&str> = lock.deps.build_tool.iter().flat_map(|t| t.hosts.iter().map(String::as_str)).collect();
    hosts.into_iter().filter_map(|h| Target::new(h).ok()).collect()
}

/// Checks the whole list up front (so `--offline` reports every gap at once), then downloads
/// what is missing.
fn check_and_fetch(cache: &Cache, wanted: &[Box<dyn Pinned + '_>], online: bool) -> Result<()> {
    let mut problems = Vec::new();
    let mut missing = Vec::new();
    for item in wanted {
        match cache.check(item.as_ref())? {
            Entry::Verified(_) => ui::status("Verified", item.label()),
            Entry::Missing(path) => {
                if !online {
                    problems.push(format!("{} is missing ({})", item.label(), path.display()));
                }
                missing.push(item);
            }
            Entry::Mismatch { path, actual } => {
                if !online {
                    problems.push(format!("{} is corrupt: {} has SHA-256 {actual}", item.label(), path.display()));
                    continue;
                }
                ui::warn(format!("{} in the cache is corrupt; downloading it again", item.label()));
                std::fs::remove_file(&path)?;
                missing.push(item);
            }
        }
    }
    if !problems.is_empty() {
        bail!(
            "the dependency cache is incomplete:\n  {}\nrun the same command without --offline to download {}",
            problems.join("\n  "),
            if problems.len() == 1 { "it" } else { "them" }
        );
    }
    for item in missing {
        cache.get(item.as_ref(), true).map_err(|e| match recipe_hint(item.url()) {
            Some(hint) => e.context(hint),
            None => e,
        })?;
    }
    Ok(())
}

/// For a file a recipe builds: how to build it here when it is not published yet.
fn recipe_hint(url: &str) -> Option<String> {
    let tag = url.split("/releases/download/").nth(1)?.split('/').next()?;
    tag.starts_with("toolsrc-").then(|| {
        format!(
            "{url} is built by a recipe in packaging/deps/ and published by the deps workflow; until it is, \
             `cargo xtask deps build <recipe>` builds it into the cache (docs/DISTRIBUTION.md §5.3)"
        )
    })
}

#[derive(Debug, clap::Args)]
pub struct DepsArgs {
    #[command(subcommand)]
    pub command: DepsCommand,
}

#[derive(Debug, clap::Subcommand)]
pub enum DepsCommand {
    /// Print the lock hash that names the deps-<lockhash> mirror release
    Lockhash,
    /// Copy every pinned file into a folder laid out as a mirror (the deps-<lockhash> assets),
    /// downloading what the cache lacks
    Mirror {
        /// The mirror folder (created; files already there are kept)
        #[arg(long)]
        out: PathBuf,
        /// Use the cache only
        #[arg(long)]
        offline: bool,
    },
    /// List the recipe outputs as JSON for the deps workflow: recipe, target, runner, file,
    /// release tag, and whether the lock already records that output
    Plan {
        /// The repository whose toolsrc-<hash> releases publish the outputs
        #[arg(long, env = "LIGHTER_REPOSITORY", default_value = REPOSITORY)]
        repository: String,
    },
    /// Build a recipe output (packaging/deps/<recipe>/) and put it in the cache
    Build {
        /// The recipe folder name (qpdf)
        recipe: String,
        /// The output to build [default: every output this host can build]
        #[arg(long = "target", value_name = "TRIPLE")]
        target: Option<String>,
        /// Also copy the output here
        #[arg(long)]
        out: Option<PathBuf>,
        /// Read the input archives from this folder (an extracted third-party source tarball)
        /// instead of the cache
        #[arg(long)]
        sources: Option<PathBuf>,
        /// The repository whose toolsrc-<hash> release publishes the output
        #[arg(long, env = "LIGHTER_REPOSITORY", default_value = REPOSITORY)]
        repository: String,
    },
    /// Record the recipe outputs found below a folder in packaging/deps.lock.toml
    Record {
        /// Where the built outputs are (searched recursively)
        #[arg(long)]
        dir: PathBuf,
        /// The repository whose toolsrc-<hash> releases publish the outputs
        #[arg(long, env = "LIGHTER_REPOSITORY", default_value = REPOSITORY)]
        repository: String,
    },
    /// Write lighter-<ver>-third-party-src.tar.xz, the corresponding source of the bundled
    /// programs, the AppImage runtime and the base image
    ThirdPartySource {
        /// Output folder [default: <target-dir>/packages/<ver>/source]
        #[arg(long)]
        out: Option<PathBuf>,
        /// Use the cache only
        #[arg(long)]
        offline: bool,
    },
}

pub fn run_deps(workspace: &Workspace, args: &DepsArgs) -> Result<()> {
    match &args.command {
        DepsCommand::Lockhash => {
            println!("{}", lock::lockhash(&workspace.lock_path())?);
            Ok(())
        }
        DepsCommand::Mirror { out, offline } => {
            let lock = Lock::load(&workspace.lock_path())?;
            mirror(&lock, &Cache::from_env()?, out, !offline).map(|_| ())
        }
        DepsCommand::Plan { repository } => {
            let lock = Lock::load(&workspace.lock_path())?;
            let plan = plan(workspace, &lock, repository)?;
            println!("{}", serde_json::to_string(&plan)?);
            Ok(())
        }
        DepsCommand::Build { recipe, target, out, sources, repository } => {
            let lock = Lock::load(&workspace.lock_path())?;
            let recipe = Recipe::load(workspace, &lock, recipe)?;
            let outputs: Vec<&Output> = match target {
                Some(triple) => vec![recipe.output_for(triple)?],
                None => recipe.output.iter().filter(|o| o.builds_on(&workspace.host)).collect(),
            };
            ensure!(!outputs.is_empty(), "{}: no output builds on {}; pass --target", recipe.name, workspace.host);
            let cache = Cache::from_env()?;
            for output in outputs {
                let built = build(workspace, &lock, &cache, &recipe, output, sources.as_deref())?;
                let entry = recipe.entry(output, repository, &built.sha256)?;
                let item = entry.pinned();
                let cached = cache.path(item.as_ref());
                std::fs::create_dir_all(&cache.dir)?;
                copy_atomic(&built.path, &cached)?;
                ui::status("Cached", format!("{} ({})", item.label(), ui::path(&cached)));
                if let Some(out) = out {
                    std::fs::create_dir_all(out)?;
                    copy_atomic(&built.path, &out.join(&output.file))?;
                }
                let recorded = recipe.recorded(&lock, output, repository)?;
                match recorded {
                    Some(sha) if sha == built.sha256 => {
                        ui::status("Reproduced", format!("{} {}", output.file, built.sha256))
                    }
                    Some(sha) if !output.network => bail!(
                        "{} has SHA-256 {}, but the lock records {sha} for the same recipe and inputs: \
                         the build is not reproducible",
                        output.file,
                        built.sha256
                    ),
                    // A source collection downloads from each library's servers again.
                    Some(sha) => ui::warn(format!(
                        "{} has SHA-256 {}, the lock records {sha}; `cargo xtask deps record` updates the lock",
                        output.file, built.sha256
                    )),
                    None => ui::note(format!(
                        "{} {} is not in the lock yet; `cargo xtask deps record --dir <folder>` records it",
                        output.file, built.sha256
                    )),
                }
                std::fs::remove_file(&built.path).ok();
            }
            Ok(())
        }
        DepsCommand::Record { dir, repository } => record(workspace, dir, repository).map(|_| ()),
        DepsCommand::ThirdPartySource { out, offline } => {
            let lock = Lock::load(&workspace.lock_path())?;
            let out = match out {
                Some(out) => out.clone(),
                None => Layout::new(workspace)?.source(),
            };
            let mtime = source_date_epoch(&workspace.root)?;
            third_party_source(workspace, &lock, &Cache::from_env()?, &out, mtime, !offline).map(|_| ())
        }
    }
}

/// Copies every pinned file (the base images' blobs included) to `out` under its cache name,
/// which is how `LIGHTER_DEPS_MIRROR` finds it. Returns the number of files and their size.
pub fn mirror(lock: &Lock, cache: &Cache, out: &Path, online: bool) -> Result<(usize, u64)> {
    let files = Selection::everything(lock)?.fetch(lock, cache, online)?;
    std::fs::create_dir_all(out).with_context(|| format!("creating {}", out.display()))?;
    let mut total = 0;
    for (name, path) in &files {
        let size = std::fs::metadata(path)?.len();
        ensure!(
            size < MAX_ASSET_BYTES,
            "{name} is {}; GitHub refuses release assets of 2 GiB or more",
            ui::bytes(size)
        );
        let dest = out.join(name);
        if !dest.exists() || std::fs::metadata(&dest)?.len() != size {
            copy_atomic(path, &dest)?;
        }
        total += size;
    }
    ui::status("Mirrored", format!("{} files, {} ({})", files.len(), ui::bytes(total), ui::path(out)));
    Ok((files.len(), total))
}

fn copy_atomic(from: &Path, to: &Path) -> Result<()> {
    let part = to.with_extension(format!("part-{}", std::process::id()));
    std::fs::copy(from, &part).with_context(|| format!("copying {} to {}", from.display(), part.display()))?;
    std::fs::rename(&part, to).with_context(|| format!("moving {} to {}", part.display(), to.display()))?;
    Ok(())
}

/// `packaging/deps/<name>/recipe.toml`: how one tool or source bundle is built from pinned
/// inputs, and what the lock records for it.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recipe {
    pub name: String,
    /// `[[source]]` entries of the lock (`"<name> <version>"`) whose archives the scripts read.
    #[serde(default)]
    pub inputs: Vec<String>,
    /// The lock section the outputs are recorded in.
    pub records: Records,
    /// Timestamp for everything the build writes; also the archive timestamps.
    pub source_date_epoch: u64,
    pub output: Vec<Output>,
    /// The lock entry of each output, without what the build decides (`url`, `sha256`, and for
    /// tools `target` and `strip`).
    pub template: toml::Table,
    #[serde(skip)]
    dir: PathBuf,
    #[serde(skip)]
    hash: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Records {
    Tool,
    Source,
}

#[derive(Debug, Clone, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct Output {
    /// The target triple the output is for (tools).
    #[serde(default)]
    pub target: Option<String>,
    /// The GitHub Actions runner that builds it.
    pub runner: String,
    /// Script in the recipe folder: `sh <script> <inputs dir> <output dir>`.
    pub script: String,
    /// Digest-pinned container image to run the script in (`registry/repo@sha256:…`); without
    /// one the script runs on the host, which must be of the target's OS.
    #[serde(default)]
    pub image: Option<String>,
    /// `docker --platform` for the image.
    #[serde(default)]
    pub platform: Option<String>,
    /// Whether the script may use the network (source collections); builds run without.
    #[serde(default)]
    pub network: bool,
    /// The archive name, also the release asset name.
    pub file: String,
}

impl Output {
    fn builds_on(&self, host: &Target) -> bool {
        match (&self.image, &self.target) {
            (Some(_), _) => true,
            (None, Some(target)) => Target::new(target).ok().and_then(|t| t.os().ok()) == host.os().ok(),
            (None, None) => !host.is_windows(),
        }
    }

    fn label(&self, recipe: &str) -> String {
        match &self.target {
            Some(target) => format!("{recipe} for {target}"),
            None => recipe.to_owned(),
        }
    }
}

impl Recipe {
    pub fn load(workspace: &Workspace, lock: &Lock, name: &str) -> Result<Recipe> {
        ensure!(lock::is_safe_name(name), "{name:?} is not a recipe folder name");
        let dir = workspace.root.join("packaging").join("deps").join(name);
        let path = dir.join("recipe.toml");
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {} (recipes: {})", path.display(), recipe_names(workspace).join(", ")))?;
        let mut recipe: Recipe = toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        ensure!(recipe.name == name, "{}: name must be the folder name {name:?}", path.display());
        recipe.dir = dir;
        recipe.validate(lock).with_context(|| format!("checking {}", path.display()))?;
        recipe.hash = recipe.compute_hash(lock)?;
        Ok(recipe)
    }

    fn validate(&self, lock: &Lock) -> Result<()> {
        for input in &self.inputs {
            self.input(lock, input)?;
        }
        ensure!(!self.output.is_empty(), "no [[output]]");
        let mut files = BTreeSet::new();
        for output in &self.output {
            ensure!(safe_file_name(&output.file) == output.file, "{}: use only A-Z a-z 0-9 . _ -", output.file);
            ensure!(output.file.ends_with(".tar.xz"), "{}: outputs are .tar.xz archives", output.file);
            ensure!(files.insert(&output.file), "{} is listed twice", output.file);
            ensure!(self.dir.join(&output.script).is_file(), "{} does not exist", output.script);
            match (self.records, &output.target) {
                (Records::Tool, Some(target)) => {
                    Target::new(target)?;
                }
                (Records::Tool, None) => bail!("{}: a tool output names its target", output.file),
                (Records::Source, Some(_)) => bail!("{}: a source output has no target", output.file),
                (Records::Source, None) => {}
            }
            if let Some(image) = &output.image {
                let (_, digest) = image.split_once('@').with_context(|| format!("{image}: pin the image by digest"))?;
                lock::digest_hex(digest)?;
            }
        }
        // The template must make a valid entry; checked with a placeholder output.
        self.entry(&self.output[0], REPOSITORY, &"0".repeat(64))?;
        Ok(())
    }

    fn input<'a>(&self, lock: &'a Lock, input: &str) -> Result<&'a Source> {
        let (name, version) =
            input.rsplit_once(' ').with_context(|| format!("input {input:?}: expected \"<name> <version>\""))?;
        let found: Vec<&Source> = lock.source.iter().filter(|s| s.name == name && s.version == version).collect();
        match found[..] {
            [one] => Ok(one),
            [] => bail!("input {input:?}: no [[source]] with that name and version in packaging/deps.lock.toml"),
            _ => bail!("input {input:?}: several [[source]] entries match"),
        }
    }

    /// Covers the recipe folder (LF line ends, so checkouts on any OS agree) and the pins of
    /// its inputs: what decides the output, not the output itself.
    fn compute_hash(&self, lock: &Lock) -> Result<String> {
        let mut text = String::from("lighter-recipe 1\n");
        let mut files = Vec::new();
        collect_files(&self.dir, &self.dir, &mut files)?;
        files.sort();
        for (rel, path) in files {
            let bytes = std::fs::read(&path)?;
            let normalized: Vec<u8> = normalize_newlines(&bytes);
            text.push_str(&format!("file {rel} {}\n", sha256_bytes(&normalized)));
        }
        for input in &self.inputs {
            let source = self.input(lock, input)?;
            text.push_str(&format!("input {} {} {} {}\n", source.name, source.version, source.url, source.sha256));
        }
        Ok(sha256_bytes(text.as_bytes())[..12].to_owned())
    }

    /// `toolsrc-<hash>`: the release the outputs are published to.
    pub fn tag(&self) -> String {
        format!("toolsrc-{}", self.hash)
    }

    pub fn url(&self, repository: &str, output: &Output) -> String {
        format!("{}/releases/download/{}/{}", repository.trim_end_matches('/'), self.tag(), output.file)
    }

    fn output_for(&self, triple: &str) -> Result<&Output> {
        self.output.iter().find(|o| o.target.as_deref() == Some(triple)).with_context(|| {
            let targets: Vec<&str> = self.output.iter().filter_map(|o| o.target.as_deref()).collect();
            format!("{} has no output for {triple} (it has {})", self.name, targets.join(", "))
        })
    }

    /// The lock entry an output becomes.
    fn entry(&self, output: &Output, repository: &str, sha256: &str) -> Result<Recorded> {
        let mut table = self.template.clone();
        table.insert("url".into(), self.url(repository, output).into());
        table.insert("sha256".into(), sha256.into());
        match self.records {
            Records::Tool => {
                let target = output.target.clone().context("a tool output names its target")?;
                table.insert("target".into(), target.into());
                table.insert("strip".into(), format!("{}/", archive_stem(&output.file)).into());
                let tool: Tool = table.try_into().context("the [template] does not make a [[tool]]")?;
                Ok(Recorded::Tool(tool))
            }
            Records::Source => {
                let source: Source = table.try_into().context("the [template] does not make a [[source]]")?;
                Ok(Recorded::Source(source))
            }
        }
    }

    /// The SHA-256 the lock records for this output, when the lock points at this recipe's
    /// release (`None`: not recorded, or recorded for another recipe version).
    fn recorded(&self, lock: &Lock, output: &Output, repository: &str) -> Result<Option<String>> {
        let url = self.url(repository, output);
        let template = self.entry(output, repository, &"0".repeat(64))?;
        Ok(match template {
            Recorded::Tool(t) => lock
                .deps
                .tool
                .iter()
                .find(|e| e.name == t.name && e.target == t.target && e.url == url)
                .map(|e| e.sha256.clone()),
            Recorded::Source(s) => lock
                .source
                .iter()
                .find(|e| e.name == s.name && e.dir == s.dir && e.url == url)
                .map(|e| e.sha256.clone()),
        })
    }
}

fn recipe_names(workspace: &Workspace) -> Vec<String> {
    let dir = workspace.root.join("packaging").join("deps");
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().join("recipe.toml").is_file())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn collect_files(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) -> Result<()> {
    for entry in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            collect_files(root, &path, out)?;
        } else {
            let rel = path
                .strip_prefix(root)?
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            out.push((rel, path));
        }
    }
    Ok(())
}

fn normalize_newlines(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if !(bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n')) {
            out.push(bytes[i]);
        }
        i += 1;
    }
    out
}

/// `qpdf-12.4.3-x86_64-unknown-linux-gnu.tar.xz` → `qpdf-12.4.3-x86_64-unknown-linux-gnu`, the
/// archive's top folder.
fn archive_stem(file: &str) -> String {
    file.trim_end_matches(".tar.xz").to_owned()
}

/// A recipe output as a lock entry.
enum Recorded {
    Tool(Tool),
    Source(Source),
}

impl Recorded {
    fn pinned(&self) -> Box<dyn Pinned> {
        match self {
            Recorded::Tool(t) => Box::new(t.clone()),
            Recorded::Source(s) => Box::new(s.clone()),
        }
    }

    fn render(&self) -> Result<String> {
        match self {
            Recorded::Tool(t) => lock::render_entry("tool", t),
            Recorded::Source(s) => lock::render_entry("source", s),
        }
    }

    fn describe(&self) -> String {
        match self {
            Recorded::Tool(t) => format!("[[tool]] {} for {}", t.name, t.target),
            Recorded::Source(s) => format!("[[source]] {} ({})", s.name, s.dir),
        }
    }

    /// The lock's entry for the same tool and target, or the same source.
    fn existing(&self, lock: &Lock) -> Option<Recorded> {
        match self {
            Recorded::Tool(t) => {
                lock.deps.tool.iter().find(|e| e.name == t.name && e.target == t.target).cloned().map(Recorded::Tool)
            }
            Recorded::Source(s) => {
                lock.source.iter().find(|e| e.name == s.name && e.dir == s.dir).cloned().map(Recorded::Source)
            }
        }
    }

    /// Which existing block this entry replaces: the same tool and target, or the same source.
    fn same_block(&self, table: &toml::Table) -> bool {
        let field = |key: &str| table.get(key).and_then(|v| v.as_str()).map(str::to_owned);
        match self {
            Recorded::Tool(t) => field("name") == Some(t.name.clone()) && field("target") == Some(t.target.clone()),
            Recorded::Source(s) => field("name") == Some(s.name.clone()) && field("dir") == Some(s.dir.clone()),
        }
    }

    fn section(&self) -> &'static str {
        match self {
            Recorded::Tool(_) => "tool",
            Recorded::Source(_) => "source",
        }
    }
}

/// One row of `cargo xtask deps plan`.
#[derive(Debug, serde::Serialize)]
pub struct Planned {
    pub recipe: String,
    pub target: Option<String>,
    pub runner: String,
    pub file: String,
    pub tag: String,
    /// The lock already points at this output of this recipe version.
    pub recorded: bool,
}

pub fn plan(workspace: &Workspace, lock: &Lock, repository: &str) -> Result<Vec<Planned>> {
    let mut out = Vec::new();
    for name in recipe_names(workspace) {
        let recipe = Recipe::load(workspace, lock, &name)?;
        for output in &recipe.output {
            out.push(Planned {
                recipe: recipe.name.clone(),
                target: output.target.clone(),
                runner: output.runner.clone(),
                file: output.file.clone(),
                tag: recipe.tag(),
                recorded: recipe.recorded(lock, output, repository)?.is_some(),
            });
        }
    }
    Ok(out)
}

struct Built {
    path: PathBuf,
    sha256: String,
}

/// Runs a recipe output's script on the inputs and packs what it leaves into the output archive
/// (sorted entries, `root` owner, the recipe's timestamp; reproducible from the same inputs).
fn build(
    workspace: &Workspace,
    lock: &Lock,
    cache: &Cache,
    recipe: &Recipe,
    output: &Output,
    sources: Option<&Path>,
) -> Result<Built> {
    let label = output.label(&recipe.name);
    let scratch = Scratch::create(workspace, &format!("deps-build-{}", safe_file_name(&label)))?;
    let inputs = scratch.join("inputs");
    std::fs::create_dir_all(&inputs)?;
    for input in &recipe.inputs {
        let source = recipe.input(lock, input)?;
        let name = source.archive_name();
        let from = match sources {
            Some(dir) => {
                let candidates = [dir.join(&source.dir).join(&name), dir.join(&name)];
                let found = candidates.iter().find(|p| p.is_file()).with_context(|| {
                    format!(
                        "{} has no {}/{name} (an extracted third-party source tarball does)",
                        dir.display(),
                        source.dir
                    )
                })?;
                let actual = sha256_file(found)?;
                ensure!(
                    actual == source.sha256,
                    "{} has SHA-256 {actual}, the lock pins {}",
                    found.display(),
                    source.sha256
                );
                found.clone()
            }
            None => cache.get(source, true)?,
        };
        std::fs::copy(&from, inputs.join(&name)).with_context(|| format!("copying {}", from.display()))?;
    }
    ui::status("Building", format!("{label} ({}, recipe {})", output.file, recipe.tag()));
    let files = scratch.join("files");
    let entries = match &output.image {
        Some(image) => run_in_container(recipe, output, image, &inputs, &files)?,
        None => run_on_host(workspace, recipe, output, &inputs, &files)?,
    };
    ensure!(!entries.is_empty(), "{label}: the script produced nothing");
    let stem = archive_stem(&output.file);
    let mut archive_entries = vec![tar_xz::Entry::dir(stem.clone())];
    for (rel, staged) in entries {
        let path = format!("{stem}/{rel}");
        archive_entries.push(match staged {
            Staged::Dir => tar_xz::Entry::dir(path),
            Staged::File { path: file, executable } => {
                tar_xz::Entry::file(path, file, if executable { MODE_EXECUTABLE } else { MODE_FILE })
            }
            Staged::Symlink(target) => tar_xz::Entry::symlink(path, target),
        });
    }
    let archive = scratch.join(&output.file);
    tar_xz::write_tar_xz(&archive, archive_entries, recipe.source_date_epoch)?;
    let size = std::fs::metadata(&archive)?.len();
    ensure!(
        size < MAX_ASSET_BYTES,
        "{} is {}; GitHub refuses release assets of 2 GiB or more",
        output.file,
        ui::bytes(size)
    );
    let sha256 = sha256_file(&archive)?;
    let kept = workspace.scratch_dir("deps-built").join(&output.file);
    std::fs::create_dir_all(kept.parent().context("no parent")?)?;
    std::fs::rename(&archive, &kept).or_else(|_| std::fs::copy(&archive, &kept).map(|_| ()))?;
    scratch.finish()?;
    ui::status("Built", format!("{} ({}, SHA-256 {sha256})", output.file, ui::bytes(size)));
    Ok(Built { path: kept, sha256 })
}

/// A file the script produced, as it goes into the archive.
enum Staged {
    Dir,
    File { path: PathBuf, executable: bool },
    Symlink(String),
}

/// `docker run` of the digest-pinned image with the inputs and the recipe mounted read-only.
/// The script writes to a folder inside the container, which comes back as a tar stream on
/// stdout, so file modes and links survive hosts whose file systems lack them.
fn run_in_container(
    recipe: &Recipe,
    output: &Output,
    image: &str,
    inputs: &Path,
    files: &Path,
) -> Result<Vec<(String, Staged)>> {
    let mut command = Command::new("docker");
    command.args(["run", "--rm", "-i"]);
    if !output.network {
        command.args(["--network", "none"]);
    }
    if let Some(platform) = &output.platform {
        command.args(["--platform", platform]);
    }
    let mount = |source: &Path, target: &str| -> Result<String> {
        let source = source.to_string_lossy();
        ensure!(!source.contains(','), "{source}: docker --mount paths cannot contain commas");
        Ok(format!("type=bind,source={source},target={target},readonly"))
    };
    command.arg("--mount").arg(mount(inputs, "/inputs")?);
    command.arg("--mount").arg(mount(&recipe.dir, "/recipe")?);
    command.args(["-e", &format!("SOURCE_DATE_EPOCH={}", recipe.source_date_epoch)]);
    command.args(["-e", &format!("JOBS={}", jobs())]);
    if let Some(target) = &output.target {
        command.args(["-e", &format!("TARGET={target}")]);
    }
    command.arg(image);
    command.args([
        "sh",
        "-c",
        &format!("set -e; mkdir -p /out; sh /recipe/{} /inputs /out 1>&2; tar -C /out -cf - .", output.script),
    ]);
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::inherit());
    let mut child = command.spawn().context("starting docker (Docker Desktop or the docker engine must be running)")?;
    let stdout = child.stdout.take().context("no stdout")?;
    let staged = unpack_stream(stdout, files);
    let status = child.wait()?;
    ensure!(status.success(), "{} failed in {image} ({status})", output.script);
    staged
}

fn jobs() -> usize {
    std::thread::available_parallelism().map_or(2, |n| n.get())
}

/// Reads the tar stream into `files`, keeping modes and links in memory (not on disk).
fn unpack_stream(stream: impl Read, files: &Path) -> Result<Vec<(String, Staged)>> {
    std::fs::create_dir_all(files)?;
    let mut entries: BTreeMap<String, Staged> = BTreeMap::new();
    let mut archive = tar::Archive::new(stream);
    for (index, entry) in archive.entries()?.enumerate() {
        let mut entry = entry?;
        let raw = entry.path()?.into_owned();
        let rel: Vec<String> = raw
            .components()
            .filter_map(|c| match c {
                std::path::Component::Normal(s) => Some(Ok(s.to_string_lossy().into_owned())),
                std::path::Component::CurDir => None,
                _ => Some(Err(anyhow::anyhow!("{} escapes the output folder", raw.display()))),
            })
            .collect::<Result<_>>()?;
        if rel.is_empty() {
            continue;
        }
        let rel = rel.join("/");
        let kind = entry.header().entry_type();
        let staged = if kind.is_dir() {
            Staged::Dir
        } else if kind.is_symlink() {
            let target = entry.link_name()?.context("link without target")?;
            Staged::Symlink(target.to_string_lossy().replace('\\', "/"))
        } else if kind.is_hard_link() {
            let target = entry
                .link_name()?
                .context("link without target")?
                .to_string_lossy()
                .trim_start_matches("./")
                .to_owned();
            match entries.get(&target) {
                Some(Staged::File { path, executable }) => Staged::File { path: path.clone(), executable: *executable },
                _ => bail!("{rel} links to {target}, which is not a file before it"),
            }
        } else if kind.is_file() {
            let path = files.join(format!("{index}"));
            let mut out = std::fs::File::create(&path)?;
            std::io::copy(&mut entry, &mut out)?;
            Staged::File { path, executable: entry.header().mode()? & 0o111 != 0 }
        } else {
            continue;
        };
        entries.insert(rel, staged);
    }
    Ok(entries.into_iter().collect())
}

/// Runs the script on the host (macOS outputs), from a scratch folder.
fn run_on_host(
    workspace: &Workspace,
    recipe: &Recipe,
    output: &Output,
    inputs: &Path,
    files: &Path,
) -> Result<Vec<(String, Staged)>> {
    let target = output.target.as_deref().map(Target::new).transpose()?;
    if let Some(target) = &target {
        ensure!(
            target.os()? == workspace.host.os()?,
            "{} builds on {} hosts only (this is {})",
            output.label(&recipe.name),
            match target.os()? {
                Os::MacOs => "macOS",
                Os::Linux => "Linux",
                Os::Windows => "Windows",
            },
            workspace.host
        );
    }
    std::fs::create_dir_all(files)?;
    let mut command = Command::new("sh");
    command.arg(recipe.dir.join(&output.script)).arg(inputs).arg(files);
    command.env("SOURCE_DATE_EPOCH", recipe.source_date_epoch.to_string()).env("JOBS", jobs().to_string());
    if let Some(target) = &output.target {
        command.env("TARGET", target);
    }
    crate::workspace::run(&mut command)?;
    let mut out = Vec::new();
    walk_output(files, files, &mut out)?;
    Ok(out)
}

fn walk_output(root: &Path, dir: &Path, out: &mut Vec<(String, Staged)>) -> Result<()> {
    let mut children: Vec<_> = std::fs::read_dir(dir)?.collect::<Result<_, _>>()?;
    children.sort_by_key(|e| e.file_name());
    for entry in children {
        let path = entry.path();
        let rel = path
            .strip_prefix(root)?
            .components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            out.push((rel, Staged::Symlink(std::fs::read_link(&path)?.to_string_lossy().into_owned())));
        } else if kind.is_dir() {
            out.push((rel, Staged::Dir));
            walk_output(root, &path, out)?;
        } else {
            out.push((rel, Staged::File { executable: is_executable(&path)?, path }));
        }
    }
    Ok(())
}

#[cfg(unix)]
fn is_executable(path: &Path) -> Result<bool> {
    use std::os::unix::fs::PermissionsExt;
    Ok(std::fs::metadata(path)?.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(_: &Path) -> Result<bool> {
    Ok(false)
}

/// Records every recipe output found below `dir` in the lock (`deps.yml` after a build).
/// Returns how many entries changed.
pub fn record(workspace: &Workspace, dir: &Path, repository: &str) -> Result<usize> {
    let path = workspace.lock_path();
    let mut text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let lock = Lock::parse(&text)?;
    let mut found: BTreeMap<String, PathBuf> = BTreeMap::new();
    find_files(dir, &mut found)?;
    let mut changed = 0;
    let mut seen = 0;
    for name in recipe_names(workspace) {
        let recipe = Recipe::load(workspace, &lock, &name)?;
        for output in &recipe.output {
            let Some(file) = found.get(&output.file) else { continue };
            seen += 1;
            let sha256 = sha256_file(file)?;
            let entry = recipe.entry(output, repository, &sha256)?;
            if entry.existing(&lock).map(|e| e.render()).transpose()? == Some(entry.render()?) {
                ui::status("Unchanged", format!("{} {sha256}", output.file));
                continue;
            }
            text = lock::upsert_block(&text, entry.section(), &|t| entry.same_block(t), &entry.render()?)?;
            ui::status("Recorded", format!("{} = {} {sha256}", entry.describe(), output.file));
            changed += 1;
        }
    }
    ensure!(seen > 0, "{} holds no recipe outputs", dir.display());
    if changed > 0 {
        let part = path.with_extension("toml.part");
        std::fs::write(&part, &text)?;
        std::fs::rename(&part, &path)?;
    }
    Ok(changed)
}

fn find_files(dir: &Path, out: &mut BTreeMap<String, PathBuf>) -> Result<()> {
    for entry in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            find_files(&entry.path(), out)?;
        } else {
            out.insert(entry.file_name().to_string_lossy().into_owned(), entry.path());
        }
    }
    Ok(())
}

/// `lighter-<ver>-third-party-src.tar.xz`: every `[[source]]` of
/// the lock in its folder, the lock, the recipes that built tools from source, and a README
/// that says what is what.
pub fn third_party_source(
    workspace: &Workspace,
    lock: &Lock,
    cache: &Cache,
    out: &Path,
    mtime: u64,
    online: bool,
) -> Result<PathBuf> {
    let unrecorded = unrecorded_sources(workspace, lock)?;
    ensure!(
        unrecorded.is_empty(),
        "the lock does not record {}, so the corresponding source would be incomplete: run the deps \
         workflow (.github/workflows/deps.yml) and merge the pull request that records them",
        unrecorded.join(", ")
    );
    let sources: Vec<Box<dyn Pinned + '_>> =
        lock.source.iter().map(|s| Box::new(s.clone()) as Box<dyn Pinned>).collect();
    check_and_fetch(cache, &sources, online)?;
    let root = format!("lighter-{}-third-party-src", workspace.version);
    let mut entries = vec![tar_xz::Entry::dir(root.clone())];
    let mut dirs = BTreeSet::new();
    for source in &lock.source {
        if dirs.insert(source.dir.clone()) {
            entries.push(tar_xz::Entry::dir(format!("{root}/{}", source.dir)));
        }
        entries.push(tar_xz::Entry::file(
            format!("{root}/{}/{}", source.dir, source.archive_name()),
            cache.path(source),
            MODE_FILE,
        ));
    }
    let packaging = workspace.root.join("packaging");
    entries.push(tar_xz::Entry::dir(format!("{root}/packaging")));
    entries.push(tar_xz::Entry::file(format!("{root}/packaging/deps.lock.toml"), workspace.lock_path(), MODE_FILE));
    entries.extend(tar_xz::tree(&packaging.join("deps"), &format!("{root}/packaging/deps"), &|rel, _| {
        rel.ends_with(".sh")
    })?);
    entries.push(tar_xz::Entry::dir(format!("{root}/packaging/deps")));
    entries.push(tar_xz::Entry::bytes(format!("{root}/README.txt"), third_party_readme(workspace, lock)?, MODE_FILE));

    std::fs::create_dir_all(out).with_context(|| format!("creating {}", out.display()))?;
    let file = out.join(format!("{root}.tar.xz"));
    let part = out.join(format!("{root}.tar.xz.part"));
    ui::status("Packing", format!("{} sources into {}", lock.source.len(), ui::path(&file)));
    tar_xz::write_tar_xz(&part, entries, mtime)?;
    let size = std::fs::metadata(&part)?.len();
    if size >= MAX_ASSET_BYTES {
        std::fs::remove_file(&part).ok();
        bail!("{} would be {}; GitHub refuses release assets of 2 GiB or more", file.display(), ui::bytes(size));
    }
    std::fs::rename(&part, &file)?;
    ui::status("Wrote", format!("{} ({})", ui::path(&file), ui::bytes(size)));
    Ok(file)
}

/// The source collections (recipes recording `[[source]]` entries) the lock lacks for their
/// current inputs, from any repository's toolsrc release.
fn unrecorded_sources(workspace: &Workspace, lock: &Lock) -> Result<Vec<String>> {
    let mut missing = Vec::new();
    for name in recipe_names(workspace) {
        let recipe = Recipe::load(workspace, lock, &name)?;
        if recipe.records != Records::Source {
            continue;
        }
        for output in &recipe.output {
            let Recorded::Source(wanted) = recipe.entry(output, REPOSITORY, &"0".repeat(64))? else {
                bail!("{}: a recipe with records = \"source\" makes [[source]] entries", recipe.name);
            };
            if !lock.source.iter().any(|s| s.name == wanted.name && s.dir == wanted.dir && s.version == wanted.version)
            {
                missing.push(format!("{} {} ({})", wanted.name, wanted.version, output.file));
            }
        }
    }
    Ok(missing)
}

fn third_party_readme(workspace: &Workspace, lock: &Lock) -> Result<String> {
    use std::fmt::Write as _;
    let mut out = String::new();
    writeln!(
        out,
        "Lighter {} - corresponding source of the third-party programs\n\n\
         Lighter's installers and archives bundle programs built by others (FFmpeg, qpdf), and the\n\
         Linux packages add the AppImage runtime and a container base image. This archive holds\n\
         their complete source as distributed with this release, under the GNU GPL version 3\n\
         section 6 and the GNU LGPL. Lighter's own source, with every Rust crate it is built\n\
         from, is lighter-{}-src.tar.xz.\n\n\
         Every file is pinned by its SHA-256 in packaging/deps.lock.toml ([[source]]), which also\n\
         says what each one is the source of. packaging/deps/ holds the recipes that built the\n\
         from-source programs (static qpdf) and collected the library sources of the FFmpeg\n\
         builds. To rebuild the static qpdf for Linux, run packaging/deps/qpdf/build-linux.sh in\n\
         the container image packaging/deps/qpdf/recipe.toml names, with the qpdf, zlib and\n\
         libjpeg-turbo archives of this folder as its inputs; from a Lighter source tree,\n\
         `cargo xtask deps build qpdf --target <triple> --sources <this folder>` does that.\n",
        workspace.version, workspace.version
    )?;
    let mut by_dir: BTreeMap<&str, Vec<&Source>> = BTreeMap::new();
    for source in &lock.source {
        by_dir.entry(source.dir.as_str()).or_default().push(source);
    }
    for (dir, sources) in by_dir {
        writeln!(out, "{dir}/")?;
        for source in sources {
            writeln!(
                out,
                "  {}\n    {} {} ({})\n    from {}\n    SHA-256 {}\n    source of {}",
                source.archive_name(),
                source.name,
                source.version,
                source.license,
                source.url,
                source.sha256,
                source.covers.join(", ")
            )?;
        }
        writeln!(out)?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recipe_hints_only_for_recipe_releases() {
        let hint = recipe_hint("https://github.com/o/r/releases/download/toolsrc-0123456789ab/qpdf.tar.xz").unwrap();
        assert!(hint.contains("cargo xtask deps build"), "{hint}");
        assert!(recipe_hint("https://github.com/qpdf/qpdf/releases/download/v12.4.3/qpdf.zip").is_none());
        assert!(recipe_hint("https://example.org/a.zip").is_none());
    }

    #[test]
    fn newlines_are_normalized_for_the_recipe_hash() {
        assert_eq!(normalize_newlines(b"a\r\nb\r\n"), b"a\nb\n");
        assert_eq!(normalize_newlines(b"a\rb"), b"a\rb");
    }

    #[test]
    fn container_output_streams_keep_modes_and_links() {
        let dir = crate::testutil::dir("fetch-stream");
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Directory);
        header.set_mode(0o755);
        header.set_size(0);
        builder.append_data(&mut header, "./bin/", std::io::empty()).unwrap();
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o755);
        header.set_size(3);
        builder.append_data(&mut header, "./bin/qpdf", &b"elf"[..]).unwrap();
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Link);
        header.set_size(0);
        builder.append_link(&mut header, "./bin/qpdf-copy", "./bin/qpdf").unwrap();
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        builder.append_link(&mut header, "./qpdf", "bin/qpdf").unwrap();
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o644);
        header.set_size(2);
        builder.append_data(&mut header, "./LICENSE.txt", &b"ok"[..]).unwrap();
        let data = builder.into_inner().unwrap();
        let staged = unpack_stream(&data[..], &dir.join("files")).unwrap();
        let names: Vec<&str> = staged.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["LICENSE.txt", "bin", "bin/qpdf", "bin/qpdf-copy", "qpdf"]);
        assert!(matches!(&staged[2].1, Staged::File { executable: true, .. }));
        assert!(matches!(&staged[3].1, Staged::File { executable: true, .. }), "hard links become copies");
        assert!(matches!(&staged[0].1, Staged::File { executable: false, .. }));
        assert!(matches!(&staged[4].1, Staged::Symlink(t) if t == "bin/qpdf"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn workspace() -> Workspace {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf();
        Workspace {
            target_dir: root.join("target"),
            root,
            host: Target::new("x86_64-unknown-linux-gnu").unwrap(),
            version: "1.0.0".into(),
            locked: false,
        }
    }

    #[test]
    fn the_repository_recipes_are_valid_and_recorded() {
        let workspace = workspace();
        let lock = Lock::load(&workspace.lock_path()).unwrap();
        let plan = plan(&workspace, &lock, REPOSITORY).unwrap();
        assert!(plan.iter().any(|p| p.recipe == "qpdf" && p.target.as_deref() == Some("x86_64-unknown-linux-gnu")));
        for row in &plan {
            assert!(row.tag.starts_with("toolsrc-") && row.tag.len() == "toolsrc-".len() + 12, "{row:?}");
        }
        // The static Linux builds reproduce bit for bit in their pinned containers, so the lock
        // records them (the deps workflow publishes them again if their release lacks them). The
        // source collections and the macOS builds are recorded by the deps workflow.
        for row in plan.iter().filter(|p| p.target.as_deref().is_some_and(|t| t.ends_with("-linux-gnu"))) {
            assert!(row.recorded, "{row:?} is not recorded in the lock");
        }
    }

    #[test]
    fn the_third_party_source_needs_every_source_collection() {
        let workspace = workspace();
        let mut lock = Lock::load(&workspace.lock_path()).unwrap();
        lock.source.retain(|s| !s.url.contains("/releases/download/toolsrc-"));
        let dir = crate::testutil::dir("fetch-third-party-guard");
        let cache = Cache::with_dir(dir.join("cache"));
        let err = third_party_source(&workspace, &lock, &cache, &dir.join("out"), 0, false).unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("FFmpeg-Builds library sources"), "{text}");
        assert!(text.contains("Martin Riedl FFmpeg library sources"), "{text}");
        assert!(!dir.join("out").exists(), "nothing is written");
    }

    #[test]
    fn recording_replaces_the_entry_of_the_same_output() {
        let workspace = workspace();
        let lock = Lock::load(&workspace.lock_path()).unwrap();
        let recipe = Recipe::load(&workspace, &lock, "qpdf").unwrap();
        let output = recipe.output_for("x86_64-unknown-linux-gnu").unwrap();
        let entry = recipe.entry(output, "https://github.com/someone/fork", &"e".repeat(64)).unwrap();
        let text = std::fs::read_to_string(workspace.lock_path()).unwrap();
        let updated =
            lock::upsert_block(&text, entry.section(), &|t| entry.same_block(t), &entry.render().unwrap()).unwrap();
        let after = Lock::parse(&updated).unwrap();
        let target = Target::new("x86_64-unknown-linux-gnu").unwrap();
        let qpdf: Vec<&Tool> = after.deps.tools_for(&target).into_iter().filter(|t| t.name == "qpdf").collect();
        assert_eq!(qpdf.len(), 1);
        assert!(qpdf[0].url.starts_with("https://github.com/someone/fork/releases/download/toolsrc-"));
        assert_eq!(qpdf[0].sha256, "e".repeat(64));
        assert_eq!(after.deps.tool.len(), lock.deps.tool.len(), "no entry added or lost");
        // The block keeps its place: the other entries are untouched.
        let before_other: Vec<_> =
            lock.deps.tool.iter().filter(|t| t.target != target.triple()).map(|t| &t.url).collect();
        let after_other: Vec<_> =
            after.deps.tool.iter().filter(|t| t.target != target.triple()).map(|t| &t.url).collect();
        assert_eq!(before_other, after_other);
    }

    #[test]
    fn the_recipe_hash_ignores_line_endings_but_not_content() {
        let workspace = workspace();
        let lock = Lock::load(&workspace.lock_path()).unwrap();
        let recipe = Recipe::load(&workspace, &lock, "qpdf").unwrap();
        let copy = crate::testutil::dir("fetch-recipe-hash");
        let mut files = Vec::new();
        collect_files(&recipe.dir, &recipe.dir, &mut files).unwrap();
        for (rel, path) in &files {
            let dest = copy.join(rel);
            std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
            let text = std::fs::read(path).unwrap();
            let crlf: Vec<u8> =
                text.iter().flat_map(|&b| if b == b'\n' { vec![b'\r', b'\n'] } else { vec![b] }).collect();
            std::fs::write(&dest, crlf).unwrap();
        }
        let crlf = Recipe { dir: copy.clone(), ..recipe.clone() };
        assert_eq!(crlf.compute_hash(&lock).unwrap(), recipe.hash);
        std::fs::write(copy.join("build-linux.sh"), b"# changed\n").unwrap();
        assert_ne!(crlf.compute_hash(&lock).unwrap(), recipe.hash);
        std::fs::remove_dir_all(&copy).unwrap();
    }
}
