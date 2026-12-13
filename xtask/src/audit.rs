//! `cargo xtask audit`: checks what a dist folder or a package
//! holds against the platform floors Lighter promises, and reports package sizes.
//!
//! - **ELF:** `GLIBC_` at most 2.28 and `GLIBCXX_` at most 3.4.25, DT_NEEDED from the allowlist,
//!   no RPATH or RUNPATH, a non-executable stack, and on aarch64 LOAD segments aligned to 64 KiB
//!   (16K and 64K page kernels).
//! - **Mach-O:** both slices in universal packages, `minos` at most 12.0 and at most the bundle's
//!   `LSMinimumSystemVersion`, dylibs only from `/usr/lib` and `/System`, after `sign` a signature
//!   whose page hashes match and the hardened runtime, entitlements only on `lighter` and
//!   `lighter-app`.
//! - **PE:** the target's machine type on every PE, VERSIONINFO in our executables and an
//!   application manifest in our `.exe` files, no `VCRUNTIME*`/`MSVCP*` imports in ours,
//!   `lighter.exe`'s package identity naming the MSIX's publisher and `CN=The Lighter Authors`,
//!   and no `AppxSignature.p7x` in an MSIX (each PC signs it with its own certificate).
//!
//! With no arguments it checks every dist folder and package built so far.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use object::read::elf::{Dyn as _, ProgramHeader as _};
use object::read::macho::FatArch as _;
use object::read::pe::ImageNtHeaders;
use object::{Endianness, LittleEndian as LE, elf, macho, pe};
use sha2::Digest as _;

use crate::executables::EXECUTABLES;
use crate::package::{self, Arch, Artifact, Layout, Scratch, Version, contents};
use crate::ui;
use crate::workspace::{Os, RELEASE_TARGETS, Target, Workspace};

/// The newest symbol versions a Linux binary may need: glibc 2.28 and GCC 8's libstdc++
/// (`manylinux_2_28`).
pub const MAX_GLIBC: [u32; 2] = [2, 28];
pub const MAX_GLIBCXX: [u32; 3] = [3, 4, 25];
/// Libraries every supported distribution has; anything else must be bundled or linked
/// statically.
pub const ALLOWED_NEEDED: [&str; 8] = [
    "libc.so.6",
    "libm.so.6",
    "libgcc_s.so.1",
    "libdl.so.2",
    "libpthread.so.0",
    "librt.so.1",
    // The bundled FFmpeg binaries also use glibc's vector math and DNS resolver.
    "libmvec.so.1",
    "libresolv.so.2",
];
/// arm64 Linux kernels run with 4K, 16K or 64K pages.
pub const AARCH64_LOAD_ALIGN: u64 = 0x10000;
/// The only Mach-O files that may carry entitlements.
const ENTITLED: [&str; 2] = ["lighter", "lighter-app"];
/// Code-signing flags (`<Kernel/kern/cs_blobs.h>`).
const CS_RUNTIME: u32 = 0x1_0000;

#[derive(Debug, clap::Args)]
pub struct Args {
    /// A dist folder (`<target-dir>/dist/<triple>`), an app bundle or an unpacked tree; repeatable
    #[arg(long = "dist", value_name = "DIR")]
    pub dists: Vec<PathBuf>,
    /// A package with its release file name; repeatable
    #[arg(long = "package", value_name = "FILE")]
    pub packages: Vec<PathBuf>,
}

/// What a tree must hold.
#[derive(Debug, Clone, Default)]
pub struct Expect {
    pub os: Option<Os>,
    /// The single architecture of every binary; `None` with `universal` for macOS packages, or
    /// when the tree says nothing about it.
    pub arch: Option<Arch>,
    /// Mach-O files must have an arm64 and an x86_64 slice.
    pub universal: bool,
    /// Mach-O files must be signed with the hardened runtime. `None`: required as soon as one
    /// of our executables is (the tree went through `sign`).
    pub signed: Option<bool>,
    /// Only this subfolder holds our files (the OCI image's `opt/lighter`).
    pub only: Option<&'static str>,
}

/// One violation, at a path relative to the audited tree.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Finding {
    pub path: String,
    pub message: String,
}

/// The result of one tree.
#[derive(Debug, Default)]
pub struct Audit {
    pub findings: Vec<Finding>,
    pub files: usize,
    pub binaries: usize,
    /// How many of the binaries are Lighter's own executables.
    pub own: usize,
    pub notes: Vec<String>,
}

impl Audit {
    /// A dist folder or package must hold Lighter: a tree without any of its executables is the
    /// wrong folder, not a clean one.
    fn require_own(mut self) -> Audit {
        if self.own == 0 {
            self.findings.insert(
                0,
                Finding {
                    path: ".".into(),
                    message:
                        "holds none of Lighter's executables: not a dist folder (<target-dir>/dist/<triple>) or a \
                              Lighter package"
                            .into(),
                },
            );
        }
        self
    }
}

pub fn run(workspace: &Workspace, args: &Args) -> Result<()> {
    let (dists, packages) = if args.dists.is_empty() && args.packages.is_empty() {
        everything_built(workspace)?
    } else {
        (args.dists.clone(), args.packages.clone())
    };
    let mut failures = 0usize;
    let mut sizes = ui::Table::new(&[("package", false), ("size", true)]);
    for dir in &dists {
        let expect = expect_for_dir(dir);
        let audit = audit_tree(dir, &expect).with_context(|| format!("auditing {}", dir.display()))?.require_own();
        failures += report(&ui::path(dir), &audit);
    }
    if !packages.is_empty() {
        let scratch = Scratch::create(workspace, "audit")?;
        for (index, file) in packages.iter().enumerate() {
            let into = scratch.join(index.to_string());
            failures += audit_package(file, None, &into, &mut sizes)?;
            let _ = std::fs::remove_dir_all(&into);
        }
        scratch.finish()?;
        println!();
        sizes.print();
    }
    if failures > 0 {
        bail!(
            "the audit found {failures} violation{} (docs/DISTRIBUTION.md §5.6)",
            if failures == 1 { "" } else { "s" }
        );
    }
    ui::status(
        "Finished",
        format!("audit of {} dist folder(s) and {} package(s): no violations", dists.len(), packages.len()),
    );
    Ok(())
}

/// Every dist folder of a release target and every package of this version that exists.
fn everything_built(workspace: &Workspace) -> Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    let dists: Vec<PathBuf> = RELEASE_TARGETS
        .iter()
        .filter_map(|t| Target::new(t).ok())
        .map(|t| workspace.dist_dir(&t))
        .filter(|d| d.is_dir())
        .collect();
    let layout = Layout::new(workspace)?;
    let mut packages = Vec::new();
    for dir in layout.package_dirs().into_iter().chain([layout.release()]) {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        let mut found: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.is_file())
            .filter(|p| p.file_name().and_then(|n| n.to_str()).and_then(Artifact::parse).is_some())
            .collect();
        found.sort();
        packages.extend(found);
    }
    if dists.is_empty() && packages.is_empty() {
        bail!(
            "nothing to audit: no dist folder under {} and no package under {}; run `cargo xtask dist` or a package \
             command first, or pass --dist/--package",
            ui::path(&workspace.target_dir.join("dist")),
            ui::path(&layout.root)
        );
    }
    Ok((dists, packages))
}

/// A dist folder named after its target triple, an app bundle, or anything else (checked
/// without a target).
pub fn expect_for_dir(dir: &Path) -> Expect {
    let name = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if name.ends_with(".app") {
        return Expect { os: Some(Os::MacOs), universal: true, signed: Some(true), ..Expect::default() };
    }
    match Target::new(&name).ok().filter(|t| RELEASE_TARGETS.contains(&t.triple())) {
        Some(target) => Expect { os: target.os().ok(), arch: Arch::of(&target).ok(), ..Expect::default() },
        None => Expect::default(),
    }
}

/// What a package must hold.
pub fn expect_for_package(artifact: Artifact) -> Expect {
    Expect {
        os: artifact.os(),
        arch: artifact.arch(),
        universal: artifact.is_universal(),
        signed: (artifact.os() == Some(Os::MacOs)).then_some(true),
        only: matches!(artifact, Artifact::OciImage(_)).then_some("opt/lighter"),
    }
}

/// Audits one package; `bundle` names the offline bundle it was unpacked from.
fn audit_package(file: &Path, bundle: Option<&str>, into: &Path, sizes: &mut ui::Table) -> Result<usize> {
    let name = file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let label = match bundle {
        Some(bundle) => format!("{bundle}/{name}"),
        None => name.clone(),
    };
    let Some((artifact, version)) = Artifact::parse(&name) else {
        bail!("{} does not have a release file name (docs/DISTRIBUTION.md §2.3)", file.display());
    };
    let size = std::fs::metadata(file).with_context(|| format!("reading {}", file.display()))?.len();
    sizes.row(vec![label.clone(), ui::bytes(size)]);
    match artifact {
        Artifact::MachineTransform(_) | Artifact::Source | Artifact::ThirdPartySource => {
            contents::unpack(file, artifact, into)?;
            ui::status("Checked", format!("{label}: no binaries to audit"));
            Ok(0)
        }
        Artifact::OfflineBundle(_) => {
            let unpacked = contents::unpack(file, artifact, into)?;
            let mut failures = 0;
            for member in bundle_members(&unpacked.root, &version)? {
                let inner = into.join("members").join(member.file_name().unwrap_or_default());
                failures += audit_package(&member, Some(&name), &inner, sizes)?;
                let _ = std::fs::remove_dir_all(&inner);
            }
            Ok(failures)
        }
        _ => {
            let unpacked = contents::unpack(file, artifact, into)?;
            let mut audit = audit_tree(&unpacked.root, &expect_for_package(artifact))?.require_own();
            for (link, target) in &unpacked.links {
                if target.starts_with('/')
                    && !matches!(artifact, Artifact::Deb(_) | Artifact::Rpm(_) | Artifact::OciImage(_))
                {
                    audit.findings.push(Finding {
                        path: link.clone(),
                        message: format!("links to the absolute path {target}, which is not inside the package"),
                    });
                }
            }
            audit.notes.extend(unpacked.notes);
            Ok(report(&label, &audit))
        }
    }
}

/// The packages inside an unpacked offline bundle.
fn bundle_members(root: &Path, version: &Version) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for entry in walk(root)? {
        let name = entry.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        if let Some((artifact, v)) = Artifact::parse(name)
            && v == *version
            && artifact.is_package()
        {
            out.push(entry);
        }
    }
    out.sort();
    Ok(out)
}

fn report(label: &str, audit: &Audit) -> usize {
    for note in &audit.notes {
        ui::note(format!("{label}: {note}"));
    }
    if audit.findings.is_empty() {
        ui::status("Audited", format!("{label}: {} files, {} binaries, no violations", audit.files, audit.binaries));
    } else {
        ui::error(&anyhow::anyhow!("{label}: {} violation(s)", audit.findings.len()));
        for finding in &audit.findings {
            eprintln!("    {}: {}", finding.path, finding.message);
        }
    }
    audit.findings.len()
}

/// Every regular file below `root`, sorted.
fn walk(root: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                stack.push(entry.path());
            } else if kind.is_file() {
                out.push(entry.path());
            }
        }
    }
    out.sort();
    Ok(out)
}

fn relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root).unwrap_or(path).to_string_lossy().replace('\\', "/")
}

/// The file names our own executables ship as, on every platform.
pub fn own_file_names() -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for triple in RELEASE_TARGETS {
        let Ok(target) = Target::new(triple) else { continue };
        for exe in EXECUTABLES.iter().filter(|e| e.applies_to(&target)) {
            names.insert(exe.shipped_file(&target));
        }
    }
    names
}

/// The binaries a tree holds, read once.
enum Binary {
    Elf(ElfFacts),
    MachO(Vec<Slice>),
    Pe(PeFacts),
}

/// Audits every file below `root`.
pub fn audit_tree(root: &Path, expect: &Expect) -> Result<Audit> {
    let scope = match expect.only {
        Some(sub) => root.join(sub),
        None => root.to_path_buf(),
    };
    if !scope.is_dir() {
        bail!("{} is not a folder", scope.display());
    }
    let own = own_file_names();
    let mut audit = Audit::default();
    let mut binaries: Vec<(String, Binary)> = Vec::new();
    let mut msix_publishers: Vec<(String, String)> = Vec::new();
    for path in walk(&scope)? {
        audit.files += 1;
        let rel = relative(root, &path);
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if name.eq_ignore_ascii_case("AppxManifest.xml") {
            let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
            match xml_attribute(&text, "Identity", "Publisher") {
                Some(publisher) => msix_publishers.push((rel.clone(), publisher)),
                None => {
                    audit.findings.push(Finding { path: rel.clone(), message: "no <Identity Publisher=…>".into() })
                }
            }
            continue;
        }
        if name.to_ascii_lowercase().ends_with(".msix") {
            match read_msix(&path) {
                Ok(msix) => {
                    if msix.signed {
                        audit.findings.push(Finding {
                            path: rel.clone(),
                            message:
                                "the MSIX carries AppxSignature.p7x; it must ship unsigned, because every PC signs \
                                      it with its own certificate at install (§4.1.3)"
                                    .into(),
                        });
                    }
                    match msix.publisher {
                        Some(publisher) => msix_publishers.push((rel.clone(), publisher)),
                        None => audit.findings.push(Finding {
                            path: rel.clone(),
                            message: "AppxManifest.xml has no <Identity Publisher=…>".into(),
                        }),
                    }
                }
                Err(e) => {
                    audit.findings.push(Finding { path: rel.clone(), message: format!("unreadable MSIX: {e:#}") })
                }
            }
            continue;
        }
        let Some(kind) = sniff(&path)? else { continue };
        let data = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        let parsed = match kind {
            Kind::Elf => read_elf(&data).map(Binary::Elf),
            Kind::MachO => read_macho(&data).map(Binary::MachO),
            Kind::Pe => read_pe(&data).map(Binary::Pe),
        };
        match parsed {
            Ok(binary) => {
                audit.binaries += 1;
                binaries.push((rel, binary));
            }
            Err(e) => audit.findings.push(Finding { path: rel, message: format!("cannot read this binary: {e:#}") }),
        }
    }

    let is_own = |rel: &str| own.contains(rel.rsplit('/').next().unwrap_or(rel));
    audit.own = binaries.iter().filter(|(rel, _)| is_own(rel)).count();
    let signed = expect.signed.unwrap_or_else(|| {
        binaries.iter().any(|(rel, b)| {
            is_own(rel) && matches!(b, Binary::MachO(slices) if slices.iter().any(|s| s.signature.as_ref().is_some_and(|c| c.flags & CS_RUNTIME != 0)))
        })
    });
    if expect.signed.is_none() && signed {
        audit.notes.push("signed tree: every Mach-O must carry a valid signature with the hardened runtime".into());
    }
    let plists = bundle_minimums(root)?;
    let mut lighter_publishers = Vec::new();
    for (rel, binary) in &binaries {
        let mut problems = Vec::new();
        match binary {
            Binary::Elf(facts) => check_elf(facts, expect, &mut problems),
            Binary::MachO(slices) => {
                let bundle_min = plists.iter().find(|(app, _)| rel.starts_with(app.as_str())).map(|(_, min)| *min);
                check_macho(rel, slices, expect, signed, bundle_min, &mut problems);
            }
            Binary::Pe(facts) => {
                check_pe(facts, expect, is_own(rel), &mut problems);
                if rel.rsplit('/').next() == Some("lighter.exe") {
                    lighter_publishers.push((rel.clone(), facts.identity_publisher.clone()));
                }
            }
        }
        audit.findings.extend(problems.into_iter().map(|message| Finding { path: rel.clone(), message }));
    }

    for (rel, publisher) in &lighter_publishers {
        match publisher {
            None => audit.findings.push(Finding {
                path: rel.clone(),
                message:
                    "no package identity (<msix publisher=…>) in the embedded manifest; the Windows 11 context menu \
                          needs it"
                        .into(),
            }),
            Some(publisher) => {
                if publisher != crate::dist::DEFAULT_PUBLISHER {
                    audit.findings.push(Finding {
                        path: rel.clone(),
                        message: format!(
                            "the package identity names publisher {publisher:?}, not {:?}",
                            crate::dist::DEFAULT_PUBLISHER
                        ),
                    });
                }
                for (msix, theirs) in &msix_publishers {
                    if theirs != publisher {
                        audit.findings.push(Finding {
                            path: rel.clone(),
                            message: format!(
                                "the package identity names publisher {publisher:?}, but {msix} says {theirs:?}"
                            ),
                        });
                    }
                }
            }
        }
    }
    audit.findings.sort();
    audit.findings.dedup();
    Ok(audit)
}

#[derive(Debug, Clone, Copy)]
enum Kind {
    Elf,
    MachO,
    Pe,
}

fn sniff(path: &Path) -> Result<Option<Kind>> {
    let mut head = [0u8; 8];
    let mut file = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut filled = 0;
    while filled < head.len() {
        let n = file.read(&mut head[filled..])?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    if filled < 4 {
        return Ok(None);
    }
    let magic_be = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
    Ok(match magic_be {
        0x7f45_4c46 => Some(Kind::Elf),
        0xfeed_facf | 0xcffa_edfe | 0xfeed_face | 0xcefa_edfe => Some(Kind::MachO),
        // Java class files share the fat magic; a fat header lists a handful of slices.
        0xcafe_babe | 0xcafe_babf if u32::from_be_bytes([head[4], head[5], head[6], head[7]]) < 16 => Some(Kind::MachO),
        _ if head[..2] == *b"MZ" => Some(Kind::Pe),
        _ => None,
    })
}

// ---------------------------------------------------------------------------------------------
// ELF

#[derive(Debug, Default)]
pub struct ElfFacts {
    pub machine: u16,
    pub needed: Vec<String>,
    pub search_paths: Vec<String>,
    /// `GLIBC_2.17`, `GLIBCXX_3.4.21`, … from `.gnu.version_r`.
    pub versions: BTreeSet<String>,
    /// `None`: no PT_GNU_STACK (the kernel then maps the stack executable).
    pub executable_stack: Option<bool>,
    pub load_aligns: Vec<u64>,
    pub dynamic: bool,
}

pub fn read_elf(data: &[u8]) -> Result<ElfFacts> {
    match data.get(4) {
        Some(&elf::ELFCLASS64) => read_elf_as::<elf::FileHeader64<Endianness>>(data),
        Some(&elf::ELFCLASS32) => read_elf_as::<elf::FileHeader32<Endianness>>(data),
        _ => bail!("unknown ELF class"),
    }
}

fn read_elf_as<H: object::read::elf::FileHeader<Endian = Endianness>>(data: &[u8]) -> Result<ElfFacts> {
    let header = H::parse(data).map_err(|e| anyhow::anyhow!("{e}"))?;
    let endian = header.endian().map_err(|e| anyhow::anyhow!("{e}"))?;
    let mut facts = ElfFacts { machine: header.e_machine(endian), ..ElfFacts::default() };
    for segment in header.program_headers(endian, data).map_err(|e| anyhow::anyhow!("{e}"))? {
        match segment.p_type(endian) {
            elf::PT_GNU_STACK => facts.executable_stack = Some(segment.p_flags(endian) & elf::PF_X != 0),
            elf::PT_LOAD => facts.load_aligns.push(segment.p_align(endian).into()),
            elf::PT_DYNAMIC => facts.dynamic = true,
            _ => {}
        }
    }
    let sections = header.sections(endian, data).map_err(|e| anyhow::anyhow!("{e}"))?;
    if let Some((entries, link)) = sections.dynamic(endian, data).map_err(|e| anyhow::anyhow!("{e}"))? {
        let strings = sections.strings(endian, data, link).map_err(|e| anyhow::anyhow!("{e}"))?;
        for entry in entries {
            let text = || entry.string(endian, strings).map(|s| String::from_utf8_lossy(s).into_owned());
            match entry.tag(endian) {
                elf::DT_NEEDED => facts.needed.push(text().map_err(|e| anyhow::anyhow!("{e}"))?),
                elf::DT_RPATH => facts.search_paths.push(format!("RPATH {}", text().unwrap_or_default())),
                elf::DT_RUNPATH => facts.search_paths.push(format!("RUNPATH {}", text().unwrap_or_default())),
                _ => {}
            }
        }
    } else if facts.dynamic {
        bail!("a dynamic executable without section headers; the audit reads DT_NEEDED from .dynamic");
    }
    if let Some((mut needs, link)) = sections.gnu_verneed(endian, data).map_err(|e| anyhow::anyhow!("{e}"))? {
        let strings = sections.strings(endian, data, link).map_err(|e| anyhow::anyhow!("{e}"))?;
        while let Some((_, mut auxes)) = needs.next().map_err(|e| anyhow::anyhow!("{e}"))? {
            while let Some(aux) = auxes.next().map_err(|e| anyhow::anyhow!("{e}"))? {
                let name = aux.name(endian, strings).map_err(|e| anyhow::anyhow!("{e}"))?;
                facts.versions.insert(String::from_utf8_lossy(name).into_owned());
            }
        }
    }
    Ok(facts)
}

/// `2.28` → `[2, 28]`; `None` for anything that is not dotted numbers (`GLIBC_PRIVATE`).
fn numbers(text: &str) -> Option<Vec<u32>> {
    text.split('.').map(|p| p.parse().ok()).collect()
}

fn too_new(have: &[u32], max: &[u32]) -> bool {
    let width = have.len().max(max.len());
    let pad = |v: &[u32]| (0..width).map(|i| v.get(i).copied().unwrap_or(0)).collect::<Vec<_>>();
    pad(have) > pad(max)
}

fn check_elf(facts: &ElfFacts, expect: &Expect, problems: &mut Vec<String>) {
    let arch = match facts.machine {
        elf::EM_X86_64 => Some(Arch::X86_64),
        elf::EM_AARCH64 => Some(Arch::Aarch64),
        _ => None,
    };
    if expect.os.is_some_and(|os| os != Os::Linux) {
        problems.push(format!("an ELF file in a {:?} tree", expect.os.unwrap_or(Os::Linux)));
    }
    match (arch, expect.arch) {
        (None, _) => problems.push(format!("ELF machine {} is neither x86_64 nor aarch64", facts.machine)),
        (Some(have), Some(want)) if have != want => {
            problems.push(format!("built for {}, but this tree is {}", have.linux(), want.linux()));
        }
        _ => {}
    }
    for version in &facts.versions {
        let (limit, rest): (&[u32], _) = if let Some(rest) = version.strip_prefix("GLIBCXX_") {
            (&MAX_GLIBCXX, rest)
        } else if let Some(rest) = version.strip_prefix("GLIBC_") {
            (&MAX_GLIBC, rest)
        } else {
            continue;
        };
        let max = limit.iter().map(u32::to_string).collect::<Vec<_>>().join(".");
        match numbers(rest) {
            Some(have) if too_new(&have, limit) => {
                problems.push(format!("needs {version}, newer than the {max} floor (manylinux_2_28)"));
            }
            Some(_) => {}
            None => problems.push(format!("needs {version}, which no other glibc build provides")),
        }
    }
    for needed in &facts.needed {
        let loader = needed.starts_with("ld-linux-") && needed.contains(".so.");
        if !loader && !ALLOWED_NEEDED.contains(&needed.as_str()) {
            problems.push(format!("needs {needed}, which is not on the allowlist (bundle it or link it statically)"));
        }
    }
    for path in &facts.search_paths {
        problems.push(format!("has {path}; libraries must come from the system or be linked statically"));
    }
    if !facts.load_aligns.is_empty() {
        match facts.executable_stack {
            Some(true) => problems.push("asks for an executable stack (PT_GNU_STACK has PF_X)".into()),
            None => problems.push("has no PT_GNU_STACK, so the kernel maps the stack executable".into()),
            Some(false) => {}
        }
    }
    if arch == Some(Arch::Aarch64)
        && let Some(align) = facts.load_aligns.iter().copied().filter(|a| *a < AARCH64_LOAD_ALIGN).min()
    {
        problems.push(format!(
            "a LOAD segment is aligned to {align:#x}; arm64 kernels with 64K pages need {AARCH64_LOAD_ALIGN:#x} \
             (-z max-page-size=0x10000)"
        ));
    }
}

// ---------------------------------------------------------------------------------------------
// Mach-O

#[derive(Debug)]
pub struct Slice {
    pub cputype: u32,
    /// `LC_BUILD_VERSION` minos or `LC_VERSION_MIN_MACOSX`, as `xxxx.yy.zz` nibbles.
    pub minos: Option<u32>,
    pub dylibs: Vec<String>,
    pub signature: Option<CodeSignature>,
}

#[derive(Debug, Default)]
pub struct CodeSignature {
    pub flags: u32,
    pub entitlements: bool,
    /// Page or blob hashes that do not match: the file changed after signing.
    pub problems: Vec<String>,
}

pub fn read_macho(data: &[u8]) -> Result<Vec<Slice>> {
    let magic = u32::from_be_bytes(data.get(..4).context("truncated")?.try_into()?);
    match magic {
        macho::FAT_MAGIC => {
            let fat = object::read::macho::MachOFatFile32::parse(data).map_err(|e| anyhow::anyhow!("{e}"))?;
            fat.arches().iter().map(|a| read_slice(a.data(data).map_err(|e| anyhow::anyhow!("{e}"))?)).collect()
        }
        macho::FAT_MAGIC_64 => {
            let fat = object::read::macho::MachOFatFile64::parse(data).map_err(|e| anyhow::anyhow!("{e}"))?;
            fat.arches().iter().map(|a| read_slice(a.data(data).map_err(|e| anyhow::anyhow!("{e}"))?)).collect()
        }
        _ => Ok(vec![read_slice(data)?]),
    }
}

fn read_slice(data: &[u8]) -> Result<Slice> {
    let magic = u32::from_le_bytes(data.get(..4).context("truncated")?.try_into()?);
    if magic == macho::MH_MAGIC_64 || magic == macho::MH_CIGAM_64 {
        read_slice_as::<macho::MachHeader64<Endianness>>(data)
    } else {
        read_slice_as::<macho::MachHeader32<Endianness>>(data)
    }
}

fn read_slice_as<M: object::read::macho::MachHeader<Endian = Endianness>>(data: &[u8]) -> Result<Slice> {
    let header = M::parse(data, 0).map_err(|e| anyhow::anyhow!("{e}"))?;
    let endian = header.endian().map_err(|e| anyhow::anyhow!("{e}"))?;
    let mut slice = Slice { cputype: header.cputype(endian), minos: None, dylibs: Vec::new(), signature: None };
    let mut commands = header.load_commands(endian, data, 0).map_err(|e| anyhow::anyhow!("{e}"))?;
    while let Some(command) = commands.next().map_err(|e| anyhow::anyhow!("{e}"))? {
        match command.cmd() {
            macho::LC_BUILD_VERSION => {
                let build: &macho::BuildVersionCommand<Endianness> =
                    command.data().map_err(|e| anyhow::anyhow!("{e}"))?;
                if build.platform.get(endian) == macho::PLATFORM_MACOS {
                    slice.minos = Some(build.minos.get(endian));
                }
            }
            macho::LC_VERSION_MIN_MACOSX => {
                let min: &macho::VersionMinCommand<Endianness> = command.data().map_err(|e| anyhow::anyhow!("{e}"))?;
                slice.minos.get_or_insert(min.version.get(endian));
            }
            macho::LC_LOAD_DYLIB
            | macho::LC_LOAD_WEAK_DYLIB
            | macho::LC_REEXPORT_DYLIB
            | macho::LC_LAZY_LOAD_DYLIB
            | macho::LC_LOAD_UPWARD_DYLIB => {
                let dylib: &macho::DylibCommand<Endianness> = command.data().map_err(|e| anyhow::anyhow!("{e}"))?;
                let name = command.string(endian, dylib.dylib.name).map_err(|e| anyhow::anyhow!("{e}"))?;
                slice.dylibs.push(String::from_utf8_lossy(name).into_owned());
            }
            macho::LC_CODE_SIGNATURE => {
                let link: &macho::LinkeditDataCommand<Endianness> =
                    command.data().map_err(|e| anyhow::anyhow!("{e}"))?;
                let offset = link.dataoff.get(endian) as usize;
                let size = link.datasize.get(endian) as usize;
                let blob = data.get(offset..offset + size).context("LC_CODE_SIGNATURE points outside the file")?;
                slice.signature = Some(read_signature(data, blob));
            }
            _ => {}
        }
    }
    Ok(slice)
}

fn be32(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

/// Reads the embedded signature (a SuperBlob) and checks the SHA-256 code directory against
/// the file: every page hash, and the requirements and entitlements blobs.
fn read_signature(file: &[u8], superblob: &[u8]) -> CodeSignature {
    let mut signature = CodeSignature::default();
    if be32(superblob, 0) != Some(0xfade_0cc0) {
        signature.problems.push("the code signature is not an embedded signature SuperBlob".into());
        return signature;
    }
    let count = be32(superblob, 8).unwrap_or(0) as usize;
    let mut blobs = Vec::new();
    for i in 0..count.min(64) {
        let (Some(kind), Some(offset)) = (be32(superblob, 12 + i * 8), be32(superblob, 16 + i * 8)) else { break };
        let offset = offset as usize;
        let Some(length) = be32(superblob, offset + 4) else { continue };
        if let Some(bytes) = superblob.get(offset..offset + length as usize) {
            blobs.push((kind, bytes));
        }
    }
    let find = |kind: u32| blobs.iter().find(|(k, _)| *k == kind).map(|(_, b)| *b);
    signature.entitlements = find(5).is_some() || find(7).is_some();
    let directories: Vec<&[u8]> =
        blobs.iter().filter(|(k, _)| *k == 0 || (0x1000..0x1005).contains(k)).map(|(_, b)| *b).collect();
    if directories.is_empty() {
        signature.problems.push("the signature has no code directory".into());
        return signature;
    }
    signature.flags = be32(directories[0], 12).unwrap_or(0);
    let Some(directory) = directories.iter().copied().find(|cd| cd.get(37) == Some(&2)) else {
        signature.problems.push("the signature has no SHA-256 code directory".into());
        return signature;
    };
    let field = |at: usize| be32(directory, at).unwrap_or(0) as usize;
    let (hash_offset, special_slots, code_slots, code_limit) = (field(16), field(24), field(28), field(32));
    let hash_size = directory.get(36).copied().unwrap_or(0) as usize;
    let page_shift = directory.get(39).copied().unwrap_or(12) as u32;
    if hash_size != 32 {
        signature.problems.push(format!("SHA-256 code directory with {hash_size}-byte hashes"));
        return signature;
    }
    let page = if page_shift == 0 { code_limit.max(1) } else { 1usize << page_shift };
    let mut mismatched = 0usize;
    for slot in 0..code_slots {
        let start = slot * page;
        let end = (start + page).min(code_limit);
        let (Some(bytes), Some(want)) =
            (file.get(start..end), directory.get(hash_offset + slot * 32..hash_offset + slot * 32 + 32))
        else {
            signature.problems.push("the code directory covers bytes past the end of the file".into());
            return signature;
        };
        if sha2::Sha256::digest(bytes).as_slice() != want {
            mismatched += 1;
        }
    }
    if mismatched > 0 {
        signature.problems.push(format!("{mismatched} of {code_slots} code pages changed after signing"));
    }
    for (slot, kind, what) in [(2usize, 2u32, "requirements"), (5, 5, "entitlements"), (7, 7, "DER entitlements")] {
        if slot > special_slots || hash_offset < slot * 32 {
            continue;
        }
        let Some(want) = directory.get(hash_offset - slot * 32..hash_offset - slot * 32 + 32) else { continue };
        let blank = want.iter().all(|b| *b == 0);
        match find(kind) {
            Some(blob) if sha2::Sha256::digest(blob).as_slice() != want => {
                signature.problems.push(format!("the {what} blob does not match its hash in the code directory"));
            }
            None if !blank => signature.problems.push(format!("the code directory names {what} that are missing")),
            _ => {}
        }
    }
    signature
}

fn macos_version(packed: u32) -> String {
    let patch = packed & 0xff;
    let base = format!("{}.{}", packed >> 16, (packed >> 8) & 0xff);
    if patch == 0 { base } else { format!("{base}.{patch}") }
}

fn pack_macos_version(text: &str) -> Option<u32> {
    let parts = numbers(text.trim())?;
    let get = |i: usize| parts.get(i).copied().unwrap_or(0);
    (get(0) <= 0xffff && get(1) <= 0xff && get(2) <= 0xff).then(|| (get(0) << 16) | (get(1) << 8) | get(2))
}

/// `LSMinimumSystemVersion` of every app bundle in the tree, by the bundle's relative path.
fn bundle_minimums(root: &Path) -> Result<Vec<(String, u32)>> {
    let mut out = Vec::new();
    let candidates: Vec<PathBuf> = if root.extension().is_some_and(|e| e == "app") {
        vec![root.join("Contents/Info.plist")]
    } else {
        walk(root)?.into_iter().filter(|p| p.ends_with("Contents/Info.plist")).collect()
    };
    for plist in candidates {
        let Ok(value) = plist::Value::from_file(&plist) else { continue };
        let Some(min) = value.as_dictionary().and_then(|d| d.get("LSMinimumSystemVersion")).and_then(|v| v.as_string())
        else {
            continue;
        };
        let app = plist.parent().and_then(Path::parent).map(|p| relative(root, p)).unwrap_or_default();
        if let Some(packed) = pack_macos_version(min) {
            out.push((if app.is_empty() { String::new() } else { format!("{app}/") }, packed));
        }
    }
    Ok(out)
}

fn check_macho(
    rel: &str,
    slices: &[Slice],
    expect: &Expect,
    signed: bool,
    bundle_min: Option<u32>,
    problems: &mut Vec<String>,
) {
    if expect.os.is_some_and(|os| os != Os::MacOs) {
        problems.push("a Mach-O file outside a macOS tree".into());
    }
    let arch_of = |cputype: u32| match cputype {
        macho::CPU_TYPE_X86_64 => Some(Arch::X86_64),
        macho::CPU_TYPE_ARM64 => Some(Arch::Aarch64),
        _ => None,
    };
    let arches: BTreeSet<Arch> = slices.iter().filter_map(|s| arch_of(s.cputype)).collect();
    if expect.universal {
        for missing in Arch::ALL.iter().filter(|a| !arches.contains(a)) {
            problems.push(format!(
                "no {} slice; macOS packages are universal",
                if *missing == Arch::X86_64 { "x86_64" } else { "arm64" }
            ));
        }
    } else if let Some(want) = expect.arch
        && arches.iter().any(|a| *a != want)
    {
        problems.push(format!(
            "holds a slice for another architecture than {}",
            if want == Arch::X86_64 { "x86_64" } else { "arm64" }
        ));
    }
    let name = rel.rsplit('/').next().unwrap_or(rel);
    let floor = pack_macos_version(package::MACOS_DEPLOYMENT_TARGET).unwrap_or(0);
    for slice in slices {
        let label = match arch_of(slice.cputype) {
            Some(Arch::X86_64) => "x86_64".to_owned(),
            Some(Arch::Aarch64) => "arm64".to_owned(),
            None => format!("cputype {:#x}", slice.cputype),
        };
        if arch_of(slice.cputype).is_none() {
            problems.push(format!("a {label} slice"));
        }
        match slice.minos {
            None => problems.push(format!("{label}: no LC_BUILD_VERSION, so no deployment target")),
            Some(minos) => {
                if minos > floor {
                    problems.push(format!(
                        "{label}: minos {} is above the {} deployment target",
                        macos_version(minos),
                        package::MACOS_DEPLOYMENT_TARGET
                    ));
                }
                if let Some(bundle) = bundle_min
                    && minos > bundle
                {
                    problems.push(format!(
                        "{label}: minos {} is above the bundle's LSMinimumSystemVersion {}",
                        macos_version(minos),
                        macos_version(bundle)
                    ));
                }
            }
        }
        for dylib in &slice.dylibs {
            if !(dylib.starts_with("/usr/lib/") || dylib.starts_with("/System/")) {
                problems.push(format!("{label}: loads {dylib}; only /usr/lib and /System are allowed"));
            }
        }
        match &slice.signature {
            Some(signature) => {
                if signature.entitlements && !ENTITLED.contains(&name) {
                    problems.push(format!("{label}: carries entitlements; only lighter and lighter-app may"));
                }
                if signed {
                    for problem in &signature.problems {
                        problems.push(format!("{label}: {problem}"));
                    }
                    if signature.flags & CS_RUNTIME == 0 {
                        problems
                            .push(format!("{label}: signed without the hardened runtime (codesign --options runtime)"));
                    }
                }
            }
            None if signed => problems.push(format!("{label}: not signed")),
            None => {}
        }
    }
}

// ---------------------------------------------------------------------------------------------
// PE

#[derive(Debug, Default)]
pub struct PeFacts {
    pub machine: u16,
    pub dll: bool,
    pub version_info: bool,
    pub manifests: Vec<String>,
    /// Import and delay-load import DLL names.
    pub imports: Vec<String>,
    /// `<msix publisher=…>` of the embedded manifest.
    pub identity_publisher: Option<String>,
}

pub fn read_pe(data: &[u8]) -> Result<PeFacts> {
    match pe_magic(data)? {
        pe::IMAGE_NT_OPTIONAL_HDR64_MAGIC => read_pe_as::<pe::ImageNtHeaders64>(data),
        pe::IMAGE_NT_OPTIONAL_HDR32_MAGIC => read_pe_as::<pe::ImageNtHeaders32>(data),
        other => bail!("unknown PE optional header magic {other:#x}"),
    }
}

fn pe_magic(data: &[u8]) -> Result<u16> {
    object::read::pe::optional_header_magic(data).map_err(|e| anyhow::anyhow!("{e}"))
}

fn read_pe_as<H: ImageNtHeaders>(data: &[u8]) -> Result<PeFacts> {
    let file = object::read::pe::PeFile::<H>::parse(data).map_err(|e| anyhow::anyhow!("{e}"))?;
    let header = file.nt_headers().file_header();
    let mut facts = PeFacts {
        machine: header.machine.get(LE),
        dll: header.characteristics.get(LE) & pe::IMAGE_FILE_DLL != 0,
        ..PeFacts::default()
    };
    let sections = file.section_table();
    let directories = file.data_directories();
    if let Some(imports) = directories.import_table(data, &sections).map_err(|e| anyhow::anyhow!("{e}"))? {
        let mut descriptors = imports.descriptors().map_err(|e| anyhow::anyhow!("{e}"))?;
        while let Some(descriptor) = descriptors.next().map_err(|e| anyhow::anyhow!("{e}"))? {
            let name = imports.name(descriptor.name.get(LE)).map_err(|e| anyhow::anyhow!("{e}"))?;
            facts.imports.push(String::from_utf8_lossy(name).into_owned());
        }
    }
    if let Some(delayed) = directories.delay_load_import_table(data, &sections).map_err(|e| anyhow::anyhow!("{e}"))? {
        let mut descriptors = delayed.descriptors().map_err(|e| anyhow::anyhow!("{e}"))?;
        while let Some(descriptor) = descriptors.next().map_err(|e| anyhow::anyhow!("{e}"))? {
            let name = delayed.name(descriptor.dll_name_rva.get(LE)).map_err(|e| anyhow::anyhow!("{e}"))?;
            facts.imports.push(String::from_utf8_lossy(name).into_owned());
        }
    }
    if let Some(resources) = directories.resource_directory(data, &sections).map_err(|e| anyhow::anyhow!("{e}"))? {
        let root = resources.root().map_err(|e| anyhow::anyhow!("{e}"))?;
        for kind in root.entries {
            match kind.name_or_id() {
                object::read::pe::ResourceNameOrId::Id(id) if id == pe::RT_VERSION => facts.version_info = true,
                object::read::pe::ResourceNameOrId::Id(id) if id == pe::RT_MANIFEST => {
                    let Some(names) = kind.data(resources).map_err(|e| anyhow::anyhow!("{e}"))?.table() else {
                        continue;
                    };
                    for name in names.entries {
                        let Some(languages) = name.data(resources).map_err(|e| anyhow::anyhow!("{e}"))?.table() else {
                            continue;
                        };
                        for language in languages.entries {
                            let Some(entry) = language.data(resources).map_err(|e| anyhow::anyhow!("{e}"))?.data()
                            else {
                                continue;
                            };
                            let rva = entry.offset_to_data.get(LE);
                            let size = entry.size.get(LE) as usize;
                            let bytes = sections
                                .pe_data_at(data, rva)
                                .and_then(|b| b.get(..size))
                                .context("a manifest resource points outside the file")?;
                            let text = String::from_utf8_lossy(bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes))
                                .into_owned();
                            if facts.identity_publisher.is_none() {
                                facts.identity_publisher = xml_attribute(&text, "msix", "publisher");
                            }
                            facts.manifests.push(text);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    Ok(facts)
}

fn check_pe(facts: &PeFacts, expect: &Expect, own: bool, problems: &mut Vec<String>) {
    if expect.os.is_some_and(|os| os != Os::Windows) {
        problems.push("a PE file outside a Windows tree".into());
    }
    let arch = match facts.machine {
        pe::IMAGE_FILE_MACHINE_AMD64 => Some(Arch::X86_64),
        pe::IMAGE_FILE_MACHINE_ARM64 => Some(Arch::Aarch64),
        _ => None,
    };
    match (arch, expect.arch) {
        (Some(have), Some(want)) if have != want => {
            problems.push(format!("machine type {}, but this tree is {}", have.windows(), want.windows()));
        }
        (None, Some(want)) => {
            problems.push(format!("machine type {:#06x}, but this tree is {}", facts.machine, want.windows()))
        }
        _ => {}
    }
    if !own {
        return;
    }
    if !facts.version_info {
        problems.push("no VERSIONINFO resource".into());
    }
    if !facts.dll && facts.manifests.is_empty() {
        problems.push("no application manifest (RT_MANIFEST)".into());
    }
    for import in &facts.imports {
        let lower = import.to_ascii_lowercase();
        if lower.starts_with("vcruntime") || lower.starts_with("msvcp") {
            problems.push(format!("imports {import}; our executables link the C runtime statically"));
        }
    }
}

// ---------------------------------------------------------------------------------------------
// MSIX and XML

struct Msix {
    signed: bool,
    publisher: Option<String>,
}

fn read_msix(path: &Path) -> Result<Msix> {
    let mut zip = zip::ZipArchive::new(std::io::BufReader::new(std::fs::File::open(path)?))?;
    let signed = zip.file_names_raw().any(|n| n.eq_ignore_ascii_case(b"AppxSignature.p7x"));
    let mut text = String::new();
    zip.by_name("AppxManifest.xml").context("no AppxManifest.xml")?.read_to_string(&mut text)?;
    Ok(Msix { signed, publisher: xml_attribute(&text, "Identity", "Publisher") })
}

/// The value of `attribute` on the first `<element …>` (namespace prefixes ignored), with the
/// five predefined entities decoded.
pub fn xml_attribute(xml: &str, element: &str, attribute: &str) -> Option<String> {
    let mut rest = xml;
    while let Some(start) = rest.find('<') {
        rest = &rest[start + 1..];
        let end = rest.find('>')?;
        let tag = &rest[..end];
        let name_end = tag.find(|c: char| c.is_whitespace() || c == '/').unwrap_or(tag.len());
        let name = &tag[..name_end];
        let local = name.rsplit(':').next().unwrap_or(name);
        if local == element {
            let mut attrs = &tag[name_end..];
            while let Some(eq) = attrs.find('=') {
                let key = attrs[..eq].trim();
                let after = attrs[eq + 1..].trim_start();
                let quote = after.chars().next()?;
                if quote != '"' && quote != '\'' {
                    return None;
                }
                let close = after[1..].find(quote)?;
                let value = &after[1..1 + close];
                if key.rsplit(':').next() == Some(attribute) {
                    return Some(
                        value
                            .replace("&quot;", "\"")
                            .replace("&apos;", "'")
                            .replace("&lt;", "<")
                            .replace("&gt;", ">")
                            .replace("&amp;", "&"),
                    );
                }
                attrs = &after[1 + close + 1..];
            }
            return None;
        }
        rest = &rest[end..];
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use object::write::elf as elfw;

    /// An x86-64 or aarch64 shared object that needs `needed` and the symbol `versions`.
    fn elf(arch: Arch, needed: &[&str], versions: &[(&str, &str)], stack: Option<u32>, align: u64) -> Vec<u8> {
        let mut out = Vec::new();
        let mut w = elfw::Writer::new(object::Endianness::Little, true, &mut out);
        let needed_ids: Vec<_> = needed.iter().map(|n| w.add_dynamic_string(n.as_bytes())).collect();
        let files: Vec<_> = versions.iter().map(|(file, _)| w.add_dynamic_string(file.as_bytes())).collect();
        let names: Vec<_> = versions.iter().map(|(_, v)| w.add_dynamic_string(v.as_bytes())).collect();
        w.reserve_file_header();
        let segments = 2 + u32::from(stack.is_some());
        w.reserve_program_headers(segments);
        w.reserve_null_section_index();
        w.reserve_dynstr_section_index();
        w.reserve_dynamic_section_index();
        if !versions.is_empty() {
            w.reserve_gnu_verneed_section_index();
        }
        w.reserve_shstrtab_section_index();
        let dynamic_offset = w.reserve_dynamic(needed.len() + 2);
        w.reserve_dynstr();
        w.reserve_gnu_verneed(versions.len(), versions.len());
        w.reserve_shstrtab();
        w.reserve_section_headers();

        w.write_file_header(&elfw::FileHeader {
            os_abi: 0,
            abi_version: 0,
            e_type: elf::ET_DYN,
            e_machine: if arch == Arch::X86_64 { elf::EM_X86_64 } else { elf::EM_AARCH64 },
            e_entry: 0,
            e_flags: 0,
        })
        .unwrap();
        w.write_align_program_headers();
        w.write_program_header(&elfw::ProgramHeader {
            p_type: elf::PT_LOAD,
            p_flags: elf::PF_R,
            p_offset: 0,
            p_vaddr: 0,
            p_paddr: 0,
            p_filesz: 0x100,
            p_memsz: 0x100,
            p_align: align,
        });
        w.write_program_header(&elfw::ProgramHeader {
            p_type: elf::PT_DYNAMIC,
            p_flags: elf::PF_R,
            p_offset: dynamic_offset as u64,
            p_vaddr: dynamic_offset as u64,
            p_paddr: dynamic_offset as u64,
            p_filesz: 0,
            p_memsz: 0,
            p_align: 8,
        });
        if let Some(flags) = stack {
            w.write_program_header(&elfw::ProgramHeader {
                p_type: elf::PT_GNU_STACK,
                p_flags: flags,
                p_offset: 0,
                p_vaddr: 0,
                p_paddr: 0,
                p_filesz: 0,
                p_memsz: 0,
                p_align: 16,
            });
        }
        w.write_align_dynamic();
        for id in &needed_ids {
            w.write_dynamic_string(elf::DT_NEEDED, *id).unwrap();
        }
        w.write_dynamic(elf::DT_VERNEEDNUM, versions.len() as u64).unwrap();
        w.write_dynamic(elf::DT_NULL, 0).unwrap();
        w.write_dynstr();
        w.write_align_gnu_verneed();
        for (i, (file, name)) in files.iter().zip(&names).enumerate() {
            w.write_gnu_verneed(&elfw::Verneed { version: 1, aux_count: 1, file: *file });
            w.write_gnu_vernaux(&elfw::Vernaux { flags: 0, index: 2 + i as u16, name: *name });
        }
        w.write_shstrtab();
        w.write_null_section_header();
        w.write_dynstr_section_header(0);
        w.write_dynamic_section_header(0);
        w.write_gnu_verneed_section_header(0);
        w.write_shstrtab_section_header();
        out
    }

    fn messages(root: &Path, expect: &Expect) -> Vec<String> {
        audit_tree(root, expect).unwrap().findings.into_iter().map(|f| format!("{}: {}", f.path, f.message)).collect()
    }

    fn linux(arch: Arch) -> Expect {
        Expect { os: Some(Os::Linux), arch: Some(arch), ..Expect::default() }
    }

    #[test]
    fn elf_floors_are_enforced() {
        let root = crate::testutil::dir("audit-elf");
        let ok = elf(
            Arch::X86_64,
            &["libc.so.6", "ld-linux-x86-64.so.2"],
            &[("libc.so.6", "GLIBC_2.28"), ("libstdc++.so.6", "GLIBCXX_3.4.25")],
            Some(elf::PF_R | elf::PF_W),
            0x1000,
        );
        std::fs::write(root.join("lighter"), &ok).unwrap();
        let facts = read_elf(&ok).unwrap();
        assert_eq!(facts.needed, ["libc.so.6", "ld-linux-x86-64.so.2"]);
        assert!(facts.versions.contains("GLIBC_2.28"));
        assert_eq!(messages(&root, &linux(Arch::X86_64)), Vec::<String>::new());

        let planted =
            elf(Arch::X86_64, &["libc.so.6"], &[("libc.so.6", "GLIBC_2.34")], Some(elf::PF_R | elf::PF_W), 0x1000);
        std::fs::create_dir_all(root.join("tools/qpdf")).unwrap();
        std::fs::write(root.join("tools/qpdf/qpdf"), planted).unwrap();
        assert_eq!(
            messages(&root, &linux(Arch::X86_64)),
            ["tools/qpdf/qpdf: needs GLIBC_2.34, newer than the 2.28 floor (manylinux_2_28)"]
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_tree_without_lighter_is_refused() {
        let root = crate::testutil::dir("audit-empty");
        std::fs::write(root.join("README.txt"), "not Lighter").unwrap();
        let audit = audit_tree(&root, &linux(Arch::X86_64)).unwrap().require_own();
        assert_eq!(audit.findings.len(), 1, "{:?}", audit.findings);
        assert!(audit.findings[0].message.starts_with("holds none of Lighter's executables"), "{:?}", audit.findings);

        let lighter =
            elf(Arch::X86_64, &["libc.so.6"], &[("libc.so.6", "GLIBC_2.17")], Some(elf::PF_R | elf::PF_W), 0x1000);
        std::fs::write(root.join("lighter"), lighter).unwrap();
        let audit = audit_tree(&root, &linux(Arch::X86_64)).unwrap().require_own();
        assert_eq!((audit.own, audit.findings), (1, Vec::new()));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn elf_libraries_stacks_and_alignment() {
        let root = crate::testutil::dir("audit-elf-more");
        let bad = elf(
            Arch::Aarch64,
            &["libc.so.6", "libgtk-4.so.1"],
            &[("libstdc++.so.6", "GLIBCXX_3.4.30"), ("libc.so.6", "GLIBC_PRIVATE")],
            None,
            0x1000,
        );
        std::fs::write(root.join("lighter-app"), bad).unwrap();
        let found = messages(&root, &linux(Arch::X86_64));
        let expected = [
            "lighter-app: a LOAD segment is aligned to 0x1000; arm64 kernels with 64K pages need 0x10000 (-z max-page-size=0x10000)",
            "lighter-app: built for aarch64, but this tree is x86_64",
            "lighter-app: has no PT_GNU_STACK, so the kernel maps the stack executable",
            "lighter-app: needs GLIBCXX_3.4.30, newer than the 3.4.25 floor (manylinux_2_28)",
            "lighter-app: needs GLIBC_PRIVATE, which no other glibc build provides",
            "lighter-app: needs libgtk-4.so.1, which is not on the allowlist (bundle it or link it statically)",
        ];
        assert_eq!(found, expected);
        let fine = elf(Arch::Aarch64, &[], &[], Some(elf::PF_R | elf::PF_W), 0x10000);
        std::fs::write(root.join("lighter-app"), fine).unwrap();
        assert!(messages(&root, &linux(Arch::Aarch64)).is_empty());
        let exec = elf(Arch::Aarch64, &[], &[], Some(elf::PF_R | elf::PF_W | elf::PF_X), 0x10000);
        std::fs::write(root.join("lighter-app"), exec).unwrap();
        assert_eq!(
            messages(&root, &linux(Arch::Aarch64)),
            ["lighter-app: asks for an executable stack (PT_GNU_STACK has PF_X)"]
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn msix(signed: bool, publisher: &str) -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default();
        zip.start_file("AppxManifest.xml", options).unwrap();
        let manifest = format!(
            r#"<?xml version="1.0"?><Package xmlns="http://schemas.microsoft.com/appx/manifest/foundation/windows10"><Identity Name="Lighter.ShellExtension" Publisher="{publisher}" Version="1.0.0.0" /></Package>"#
        );
        std::io::Write::write_all(&mut zip, manifest.as_bytes()).unwrap();
        if signed {
            zip.start_file("AppxSignature.p7x", options).unwrap();
            std::io::Write::write_all(&mut zip, b"PKCX").unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    #[test]
    fn a_signed_msix_fails() {
        let root = crate::testutil::dir("audit-msix");
        let windows = Expect { os: Some(Os::Windows), arch: Some(Arch::X86_64), ..Expect::default() };
        std::fs::write(root.join("Lighter.ShellExtension.msix"), msix(false, "CN=The Lighter Authors")).unwrap();
        assert!(messages(&root, &windows).is_empty());
        std::fs::write(root.join("Lighter.ShellExtension.msix"), msix(true, "CN=The Lighter Authors")).unwrap();
        let found = messages(&root, &windows);
        assert_eq!(found.len(), 1);
        assert!(found[0].starts_with("Lighter.ShellExtension.msix: the MSIX carries AppxSignature.p7x"), "{found:?}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn xml_attributes_are_read_exactly() {
        let manifest = r#"<assembly><msix xmlns="urn:schemas-microsoft-com:msix.v1" packageName="Lighter.ShellExtension" publisher="CN=The Lighter Authors, O=A &amp; B" applicationId="Lighter"/></assembly>"#;
        assert_eq!(xml_attribute(manifest, "msix", "publisher").as_deref(), Some("CN=The Lighter Authors, O=A & B"));
        assert_eq!(xml_attribute(manifest, "msix", "packageName").as_deref(), Some("Lighter.ShellExtension"));
        assert_eq!(xml_attribute("<x:Identity x:Publisher='CN=a'/>", "Identity", "Publisher").as_deref(), Some("CN=a"));
        assert_eq!(xml_attribute("<Identity Name='a'/>", "Identity", "Publisher"), None);
        assert_eq!(xml_attribute("<IdentityX Publisher='a'/>", "Identity", "Publisher"), None);
    }

    #[test]
    fn versions_compare_numerically() {
        assert!(too_new(&[2, 34], &MAX_GLIBC));
        assert!(!too_new(&[2, 3, 4], &MAX_GLIBC));
        assert!(!too_new(&[2, 28], &MAX_GLIBC));
        assert!(too_new(&[3, 4, 26], &MAX_GLIBCXX));
        assert!(!too_new(&[3, 4], &MAX_GLIBCXX));
        assert_eq!(pack_macos_version("12.0"), Some(0x000c_0000));
        assert_eq!(macos_version(0x000d_0301), "13.3.1");
        assert_eq!(macos_version(0x000c_0000), "12.0");
    }

    #[test]
    fn targets_are_inferred_from_names() {
        let e = expect_for_dir(Path::new("/t/dist/aarch64-pc-windows-msvc"));
        assert_eq!((e.os, e.arch, e.universal), (Some(Os::Windows), Some(Arch::Aarch64), false));
        let e = expect_for_dir(Path::new("/t/packages/1.0.0/macos/Lighter.app"));
        assert_eq!((e.os, e.universal, e.signed), (Some(Os::MacOs), true, Some(true)));
        let e = expect_for_package(Artifact::OciImage(Arch::X86_64));
        assert_eq!(e.only, Some("opt/lighter"));
        assert!(
            own_file_names().contains("lighter_shell_ext.dll") && own_file_names().contains("libnautilus-lighter.so")
        );
    }

    /// A thin arm64 Mach-O with one page and an ad-hoc signature over it.
    fn macho(flags: u32, entitlements: bool, minos: u32) -> Vec<u8> {
        let page = 4096usize;
        let mut file = vec![0u8; page];
        // mach_header_64
        let header = [macho::MH_MAGIC_64, macho::CPU_TYPE_ARM64, 0, macho::MH_EXECUTE, 2, 24 + 16, 0, 0];
        for (i, v) in header.iter().enumerate() {
            file[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        let mut at = 32;
        // LC_BUILD_VERSION (24 bytes: cmd, size, platform, minos, sdk, ntools)
        for v in [macho::LC_BUILD_VERSION, 24, macho::PLATFORM_MACOS, minos, minos, 0] {
            file[at..at + 4].copy_from_slice(&v.to_le_bytes());
            at += 4;
        }
        // LC_CODE_SIGNATURE: dataoff = page, datasize filled below
        let signature_command = at;
        for v in [macho::LC_CODE_SIGNATURE, 16, page as u32, 0] {
            file[at..at + 4].copy_from_slice(&v.to_le_bytes());
            at += 4;
        }
        let entitlement_blob: Vec<u8> = {
            let body = b"<plist/>";
            let mut b = 0xfade_7171u32.to_be_bytes().to_vec();
            b.extend(((8 + body.len()) as u32).to_be_bytes());
            b.extend(body);
            b
        };
        let special = if entitlements { 5u32 } else { 0 };
        let hash_offset = 88 + special as usize * 32;
        let mut cd = vec![0u8; hash_offset + 32];
        let put = |cd: &mut Vec<u8>, at: usize, v: u32| cd[at..at + 4].copy_from_slice(&v.to_be_bytes());
        put(&mut cd, 0, 0xfade_0c02);
        let cd_len = cd.len() as u32;
        put(&mut cd, 4, cd_len);
        put(&mut cd, 8, 0x20400);
        put(&mut cd, 12, flags);
        put(&mut cd, 16, hash_offset as u32);
        put(&mut cd, 20, 0);
        put(&mut cd, 24, special);
        put(&mut cd, 28, 1);
        put(&mut cd, 32, page as u32);
        cd[36] = 32;
        cd[37] = 2;
        cd[39] = 12;
        if entitlements {
            let hash = sha2::Sha256::digest(&entitlement_blob);
            cd[hash_offset - 5 * 32..hash_offset - 4 * 32].copy_from_slice(&hash);
        }
        // The code page includes the final load commands, so hash after writing them.
        let mut blobs: Vec<(u32, Vec<u8>)> = vec![(0, cd)];
        if entitlements {
            blobs.push((5, entitlement_blob));
        }
        let header_len = 12 + blobs.len() * 8;
        let total: usize = header_len + blobs.iter().map(|(_, b)| b.len()).sum::<usize>();
        file[signature_command + 12..signature_command + 16].copy_from_slice(&(total as u32).to_le_bytes());
        let page_hash = sha2::Sha256::digest(&file[..page]);
        blobs[0].1[hash_offset..hash_offset + 32].copy_from_slice(&page_hash);
        let mut superblob = 0xfade_0cc0u32.to_be_bytes().to_vec();
        superblob.extend((total as u32).to_be_bytes());
        superblob.extend((blobs.len() as u32).to_be_bytes());
        let mut offset = header_len;
        for (kind, blob) in &blobs {
            superblob.extend(kind.to_be_bytes());
            superblob.extend((offset as u32).to_be_bytes());
            offset += blob.len();
        }
        for (_, blob) in &blobs {
            superblob.extend(blob);
        }
        file.extend(superblob);
        file
    }

    #[test]
    fn mach_o_signatures_are_verified() {
        let root = crate::testutil::dir("audit-macho");
        let mac = |signed| Expect { os: Some(Os::MacOs), arch: Some(Arch::Aarch64), signed, ..Expect::default() };
        let good = macho(0x2 | CS_RUNTIME, true, 0x000c_0000);
        let slices = read_macho(&good).unwrap();
        let signature = slices[0].signature.as_ref().unwrap();
        assert!(signature.problems.is_empty(), "{:?}", signature.problems);
        assert!(signature.entitlements);
        std::fs::write(root.join("lighter"), &good).unwrap();
        assert!(messages(&root, &mac(Some(true))).is_empty());

        // Entitlements on a worker, and a byte changed after signing.
        std::fs::rename(root.join("lighter"), root.join("lighter-worker")).unwrap();
        let mut tampered = good.clone();
        tampered[200] ^= 1;
        std::fs::write(root.join("lighter-worker"), tampered).unwrap();
        assert_eq!(
            messages(&root, &mac(None)),
            [
                "lighter-worker: arm64: 1 of 1 code pages changed after signing",
                "lighter-worker: arm64: carries entitlements; only lighter and lighter-app may",
            ]
        );
        // A linker signature without the runtime is fine before `sign`, not after.
        std::fs::write(root.join("lighter-worker"), macho(0x2_0002, false, 0x000d_0000)).unwrap();
        assert_eq!(
            messages(&root, &mac(None)),
            ["lighter-worker: arm64: minos 13.0 is above the 12.0 deployment target"]
        );
        assert!(
            messages(&root, &mac(Some(true)))
                .iter()
                .any(|m| m.ends_with("signed without the hardened runtime (codesign --options runtime)"))
        );
        let universal = Expect { os: Some(Os::MacOs), universal: true, signed: Some(false), ..Expect::default() };
        assert!(
            messages(&root, &universal)
                .contains(&"lighter-worker: no x86_64 slice; macOS packages are universal".to_owned())
        );
        std::fs::remove_dir_all(&root).unwrap();
    }
}
