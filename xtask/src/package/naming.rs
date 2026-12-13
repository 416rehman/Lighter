//! Release versions and artifact file names.
//! Unsigned is the normal release, so no name carries an `-unsigned` marker.

use std::cmp::Ordering;
use std::fmt;

use anyhow::{Result, bail};

use crate::workspace::{Os, Target};

/// A release version: `X.Y.Z`, or `X.Y.Z-rc.N` for a pre-release.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Version {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
    /// `N` of `-rc.N`.
    pub rc: Option<u32>,
}

impl Version {
    /// Parses `X.Y.Z` or `X.Y.Z-rc.N` (the `Cargo.toml` and tag form).
    pub fn parse(text: &str) -> Result<Version> {
        Version::parse_with(text, '-').ok_or_else(|| {
            anyhow::anyhow!(
                "{text:?} is not a release version: releases are X.Y.Z or X.Y.Z-rc.N (docs/DISTRIBUTION.md §3)"
            )
        })
    }

    /// Parses the Debian and RPM spelling, `X.Y.Z~rc.N`.
    pub fn parse_package(text: &str) -> Option<Version> {
        Version::parse_with(text, '~')
    }

    fn parse_with(text: &str, separator: char) -> Option<Version> {
        let (core, pre) = match text.split_once(separator) {
            Some((core, pre)) => (core, Some(pre)),
            None => (text, None),
        };
        let mut parts = core.split('.');
        let (major, minor, patch) = (number(parts.next()?)?, number(parts.next()?)?, number(parts.next()?)?);
        if parts.next().is_some() {
            return None;
        }
        let rc = match pre {
            Some(pre) => Some(number(pre.strip_prefix("rc.")?)?),
            None => None,
        };
        Some(Version { major, minor, patch, rc })
    }

    pub fn is_prerelease(&self) -> bool {
        self.rc.is_some()
    }

    /// `X.Y.Z` or `X.Y.Z~rc.N`: the upstream version of the .deb and the `Version` of the .rpm,
    /// which sort a `~` suffix before the final release.
    pub fn package(&self) -> String {
        self.spelled('~')
    }

    /// The MSI `ProductVersion`. Windows Installer versions are `major.minor.build` with at most
    /// 255.255.65535 and no pre-release part, so pre-releases ship no MSI.
    pub fn msi(&self) -> Result<String> {
        if self.is_prerelease() {
            bail!("{self} is a pre-release: MSI versions cannot express -rc.N, so pre-releases ship no MSI or .mst");
        }
        if self.major > 255 || self.minor > 255 || self.patch > 65535 {
            bail!("{self} does not fit an MSI ProductVersion (at most 255.255.65535)");
        }
        Ok(format!("{}.{}.{}", self.major, self.minor, self.patch))
    }

    /// The sparse package's `Version`, `<major>.<minor>.<patch>.0`, so every release
    /// registers again.
    pub fn msix(&self) -> Result<String> {
        if [self.major, self.minor, self.patch].iter().any(|&n| n > 65535) {
            bail!("{self} does not fit an MSIX version (each part at most 65535)");
        }
        Ok(format!("{}.{}.{}.0", self.major, self.minor, self.patch))
    }

    /// The git tag of this release, `v<ver>`.
    pub fn tag(&self) -> String {
        format!("v{self}")
    }

    fn spelled(&self, separator: char) -> String {
        let core = format!("{}.{}.{}", self.major, self.minor, self.patch);
        match self.rc {
            Some(n) => format!("{core}{separator}rc.{n}"),
            None => core,
        }
    }
}

/// A numeric identifier without a leading zero.
fn number(text: &str) -> Option<u32> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) || (text.len() > 1 && text.starts_with('0')) {
        return None;
    }
    text.parse().ok()
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.spelled('-'))
    }
}

/// A pre-release sorts before its final release: `1.0.0-rc.2 < 1.0.0 < 1.0.1-rc.1`.
impl Ord for Version {
    fn cmp(&self, other: &Version) -> Ordering {
        (self.major, self.minor, self.patch).cmp(&(other.major, other.minor, other.patch)).then(
            match (self.rc, other.rc) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(a), Some(b)) => a.cmp(&b),
            },
        )
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Version) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// The two CPU architectures Lighter ships for, with each platform's name for them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Arch {
    X86_64,
    Aarch64,
}

impl Arch {
    pub const ALL: [Arch; 2] = [Arch::X86_64, Arch::Aarch64];

    pub fn of(target: &Target) -> Result<Arch> {
        match target.triple().split('-').next() {
            Some("x86_64") => Ok(Arch::X86_64),
            Some("aarch64") => Ok(Arch::Aarch64),
            _ => bail!("{target} is not an x86_64 or aarch64 target"),
        }
    }

    /// `x64`, `arm64`: MSI, transform and portable zip names.
    pub fn windows(self) -> &'static str {
        match self {
            Arch::X86_64 => "x64",
            Arch::Aarch64 => "arm64",
        }
    }

    /// `x86_64`, `aarch64`: tarball, AppImage, rpm and offline-bundle names (the `uname -m`
    /// spelling).
    pub fn linux(self) -> &'static str {
        match self {
            Arch::X86_64 => "x86_64",
            Arch::Aarch64 => "aarch64",
        }
    }

    /// `amd64`, `arm64`: the Debian architecture, also the OCI platform architecture.
    pub fn debian(self) -> &'static str {
        match self {
            Arch::X86_64 => "amd64",
            Arch::Aarch64 => "arm64",
        }
    }

    /// The release target triple for `os`.
    pub fn target(self, os: Os) -> Target {
        let triple = match (self, os) {
            (Arch::X86_64, Os::Windows) => "x86_64-pc-windows-msvc",
            (Arch::Aarch64, Os::Windows) => "aarch64-pc-windows-msvc",
            (Arch::X86_64, Os::Linux) => "x86_64-unknown-linux-gnu",
            (Arch::Aarch64, Os::Linux) => "aarch64-unknown-linux-gnu",
            (Arch::X86_64, Os::MacOs) => "x86_64-apple-darwin",
            (Arch::Aarch64, Os::MacOs) => "aarch64-apple-darwin",
        };
        Target::new(triple).expect("release triples parse")
    }
}

impl fmt::Display for Arch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.linux())
    }
}

/// The offline bundles (X1): one per OS, and per architecture on Linux.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Bundle {
    Windows,
    MacOs,
    Linux(Arch),
}

impl Bundle {
    pub const ALL: [Bundle; 4] =
        [Bundle::Windows, Bundle::MacOs, Bundle::Linux(Arch::X86_64), Bundle::Linux(Arch::Aarch64)];

    pub fn os(self) -> Os {
        match self {
            Bundle::Windows => Os::Windows,
            Bundle::MacOs => Os::MacOs,
            Bundle::Linux(_) => Os::Linux,
        }
    }
}

/// How the installed copy was installed (`LIGHTER_CHANNEL`); `lighter update` reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Channel {
    Msi,
    Zip,
    Gpo,
    Intune,
    Sccm,
    Dmg,
    Tar,
    Deb,
    Rpm,
    AppImage,
    Oci,
}

impl Channel {
    pub fn as_str(self) -> &'static str {
        match self {
            Channel::Msi => "msi",
            Channel::Zip => "zip",
            Channel::Gpo => "gpo",
            Channel::Intune => "intune",
            Channel::Sccm => "sccm",
            Channel::Dmg => "dmg",
            Channel::Tar => "tar",
            Channel::Deb => "deb",
            Channel::Rpm => "rpm",
            Channel::AppImage => "appimage",
            Channel::Oci => "oci",
        }
    }
}

impl fmt::Display for Channel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One row of the matrix, for one architecture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Artifact {
    /// WIN1 `Lighter-<ver>-<arch>.msi`
    Msi(Arch),
    /// WIN2 `Lighter-<ver>-<arch>-machine.mst`
    MachineTransform(Arch),
    /// WIN3 `Lighter-<ver>-<arch>-portable.zip`
    PortableZip(Arch),
    /// M1 `Lighter-<ver>-universal.dmg`
    Dmg,
    /// M2 `lighter-<ver>-macos-universal.tar.xz`
    MacOsTarball,
    /// L1 `lighter-<ver>-linux-<arch>.tar.xz`
    LinuxTarball(Arch),
    /// L2 `lighter-app_<ver>-1_<arch>.deb`
    Deb(Arch),
    /// L3 `lighter-app-<ver>-1.<arch>.rpm`
    Rpm(Arch),
    /// L4 `Lighter-<ver>-<arch>.AppImage`
    AppImage(Arch),
    /// L5 `lighter-<ver>-oci-<arch>.tar`
    OciImage(Arch),
    /// X1 `lighter-<ver>-offline-<os>[-<arch>].{zip,tar}`
    OfflineBundle(Bundle),
    /// X3 `lighter-<ver>-src.tar.xz`
    Source,
    /// X4 `lighter-<ver>-third-party-src.tar.xz`
    ThirdPartySource,
}

/// How a name spells the version.
#[derive(Clone, Copy)]
enum Spelling {
    Semver,
    Package,
}

impl Artifact {
    /// Every artifact kind, for every architecture.
    pub fn all() -> Vec<Artifact> {
        let mut out = Vec::new();
        for arch in Arch::ALL {
            out.extend([Artifact::Msi(arch), Artifact::MachineTransform(arch), Artifact::PortableZip(arch)]);
        }
        out.extend([Artifact::Dmg, Artifact::MacOsTarball]);
        for arch in Arch::ALL {
            out.extend([
                Artifact::LinuxTarball(arch),
                Artifact::Deb(arch),
                Artifact::Rpm(arch),
                Artifact::AppImage(arch),
                Artifact::OciImage(arch),
            ]);
        }
        out.extend(Bundle::ALL.map(Artifact::OfflineBundle));
        out.extend([Artifact::Source, Artifact::ThirdPartySource]);
        out
    }

    /// The installable packages a release of `version` ships (WIN1 to L5): everything the
    /// `package-*` commands build. Pre-releases have no MSI or transform.
    pub fn packages(version: &Version) -> Vec<Artifact> {
        Artifact::all()
            .into_iter()
            .filter(|a| a.is_package())
            .filter(|a| !(version.is_prerelease() && matches!(a, Artifact::Msi(_) | Artifact::MachineTransform(_))))
            .collect()
    }

    /// WIN1 to L5, the files users install.
    pub fn is_package(self) -> bool {
        !matches!(self, Artifact::OfflineBundle(_) | Artifact::Source | Artifact::ThirdPartySource)
    }

    /// the row.
    pub fn row(self) -> &'static str {
        match self {
            Artifact::Msi(_) => "WIN1",
            Artifact::MachineTransform(_) => "WIN2",
            Artifact::PortableZip(_) => "WIN3",
            Artifact::Dmg => "M1",
            Artifact::MacOsTarball => "M2",
            Artifact::LinuxTarball(_) => "L1",
            Artifact::Deb(_) => "L2",
            Artifact::Rpm(_) => "L3",
            Artifact::AppImage(_) => "L4",
            Artifact::OciImage(_) => "L5",
            Artifact::OfflineBundle(_) => "X1",
            Artifact::Source => "X3",
            Artifact::ThirdPartySource => "X4",
        }
    }

    /// The OS the artifact installs on (and is verified on); `None` for the source tarballs.
    pub fn os(self) -> Option<Os> {
        match self {
            Artifact::Msi(_) | Artifact::MachineTransform(_) | Artifact::PortableZip(_) => Some(Os::Windows),
            Artifact::Dmg | Artifact::MacOsTarball => Some(Os::MacOs),
            Artifact::LinuxTarball(_)
            | Artifact::Deb(_)
            | Artifact::Rpm(_)
            | Artifact::AppImage(_)
            | Artifact::OciImage(_) => Some(Os::Linux),
            Artifact::OfflineBundle(bundle) => Some(bundle.os()),
            Artifact::Source | Artifact::ThirdPartySource => None,
        }
    }

    /// The architecture; `None` for the universal macOS artifacts, the Windows and macOS bundles
    /// and the sources.
    pub fn arch(self) -> Option<Arch> {
        match self {
            Artifact::Msi(a)
            | Artifact::MachineTransform(a)
            | Artifact::PortableZip(a)
            | Artifact::LinuxTarball(a)
            | Artifact::Deb(a)
            | Artifact::Rpm(a)
            | Artifact::AppImage(a)
            | Artifact::OciImage(a)
            | Artifact::OfflineBundle(Bundle::Linux(a)) => Some(a),
            _ => None,
        }
    }

    /// Both macOS slices in one file.
    pub fn is_universal(self) -> bool {
        matches!(self, Artifact::Dmg | Artifact::MacOsTarball)
    }

    /// The `LIGHTER_CHANNEL` a package records (the transform switches an MSI install to `gpo`).
    pub fn channel(self) -> Option<Channel> {
        Some(match self {
            Artifact::Msi(_) => Channel::Msi,
            Artifact::MachineTransform(_) => Channel::Gpo,
            Artifact::PortableZip(_) => Channel::Zip,
            Artifact::Dmg => Channel::Dmg,
            Artifact::MacOsTarball | Artifact::LinuxTarball(_) => Channel::Tar,
            Artifact::Deb(_) => Channel::Deb,
            Artifact::Rpm(_) => Channel::Rpm,
            Artifact::AppImage(_) => Channel::AppImage,
            Artifact::OciImage(_) => Channel::Oci,
            Artifact::OfflineBundle(_) | Artifact::Source | Artifact::ThirdPartySource => return None,
        })
    }

    /// The offline bundle that carries this package.
    pub fn bundle(self) -> Option<Bundle> {
        match self {
            Artifact::Msi(_) | Artifact::MachineTransform(_) | Artifact::PortableZip(_) => Some(Bundle::Windows),
            Artifact::Dmg | Artifact::MacOsTarball => Some(Bundle::MacOs),
            Artifact::LinuxTarball(a)
            | Artifact::Deb(a)
            | Artifact::Rpm(a)
            | Artifact::AppImage(a)
            | Artifact::OciImage(a) => Some(Bundle::Linux(a)),
            Artifact::OfflineBundle(_) | Artifact::Source | Artifact::ThirdPartySource => None,
        }
    }

    /// The file name for `version`.
    pub fn file_name(self, version: &Version) -> String {
        let (prefix, suffix, spelling) = self.template();
        let version = match spelling {
            Spelling::Semver => version.to_string(),
            Spelling::Package => version.package(),
        };
        format!("{prefix}{version}{suffix}")
    }

    /// The SBOM that describes the artifact: `<file name>.cdx.json`.
    pub fn sbom_name(self, version: &Version) -> String {
        format!("{}.cdx.json", self.file_name(version))
    }

    /// Recognises a release file name: the artifact and its version. Only exact names match.
    pub fn parse(file_name: &str) -> Option<(Artifact, Version)> {
        Artifact::all().into_iter().find_map(|artifact| {
            let (prefix, suffix, spelling) = artifact.template();
            let middle = file_name.strip_prefix(prefix.as_str())?.strip_suffix(suffix.as_str())?;
            let version = match spelling {
                Spelling::Semver => Version::parse_with(middle, '-')?,
                Spelling::Package => Version::parse_package(middle)?,
            };
            (artifact.file_name(&version) == file_name).then_some((artifact, version))
        })
    }

    /// Name before the version, name after it, and how the version is spelled.
    fn template(self) -> (String, String, Spelling) {
        use Spelling::{Package, Semver};
        let (prefix, suffix, spelling) = match self {
            Artifact::Msi(a) => ("Lighter-", format!("-{}.msi", a.windows()), Semver),
            Artifact::MachineTransform(a) => ("Lighter-", format!("-{}-machine.mst", a.windows()), Semver),
            Artifact::PortableZip(a) => ("Lighter-", format!("-{}-portable.zip", a.windows()), Semver),
            Artifact::Dmg => ("Lighter-", "-universal.dmg".to_owned(), Semver),
            Artifact::MacOsTarball => ("lighter-", "-macos-universal.tar.xz".to_owned(), Semver),
            Artifact::LinuxTarball(a) => ("lighter-", format!("-linux-{}.tar.xz", a.linux()), Semver),
            Artifact::Deb(a) => ("lighter-app_", format!("-1_{}.deb", a.debian()), Package),
            Artifact::Rpm(a) => ("lighter-app-", format!("-1.{}.rpm", a.linux()), Package),
            Artifact::AppImage(a) => ("Lighter-", format!("-{}.AppImage", a.linux()), Semver),
            Artifact::OciImage(a) => ("lighter-", format!("-oci-{}.tar", a.debian()), Semver),
            Artifact::OfflineBundle(Bundle::Windows) => ("lighter-", "-offline-windows.zip".to_owned(), Semver),
            Artifact::OfflineBundle(Bundle::MacOs) => ("lighter-", "-offline-macos.zip".to_owned(), Semver),
            Artifact::OfflineBundle(Bundle::Linux(a)) => {
                ("lighter-", format!("-offline-linux-{}.tar", a.linux()), Semver)
            }
            Artifact::Source => ("lighter-", "-src.tar.xz".to_owned(), Semver),
            Artifact::ThirdPartySource => ("lighter-", "-third-party-src.tar.xz".to_owned(), Semver),
        };
        (prefix.to_owned(), suffix, spelling)
    }
}

/// The provenance bundle `actions/attest` writes for a release (X2, public repositories only).
pub fn attestation_name(version: &Version) -> String {
    format!("lighter-{version}.attestation.jsonl")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(text: &str) -> Version {
        Version::parse(text).unwrap()
    }

    #[test]
    fn versions_parse_strictly_and_sort_pre_releases_first() {
        assert_eq!(v("1.0.0"), Version { major: 1, minor: 0, patch: 0, rc: None });
        assert_eq!(v("1.2.3-rc.4").rc, Some(4));
        for bad in ["1.0", "1.0.0.0", "01.0.0", "1.0.0-beta.1", "1.0.0-rc", "1.0.0-rc.01", "1.0.0+build", "v1.0.0", ""]
        {
            assert!(Version::parse(bad).is_err(), "{bad}");
        }
        assert!(v("1.0.0-rc.1") < v("1.0.0-rc.2"));
        assert!(v("1.0.0-rc.2") < v("1.0.0"));
        assert!(v("1.0.0") < v("1.0.1-rc.1"));
        assert!(v("1.9.0") < v("1.10.0"));
        assert_eq!(v("1.2.3-rc.4").to_string(), "1.2.3-rc.4");
        assert_eq!(v("1.2.3-rc.4").tag(), "v1.2.3-rc.4");
    }

    #[test]
    fn each_platform_spells_the_version_its_way() {
        assert_eq!(v("1.2.3-rc.4").package(), "1.2.3~rc.4");
        assert_eq!(v("1.2.3").package(), "1.2.3");
        assert_eq!(v("1.2.3").msi().unwrap(), "1.2.3");
        assert!(v("1.2.3-rc.4").msi().unwrap_err().to_string().contains("no MSI"));
        assert!(v("256.0.0").msi().is_err());
        assert_eq!(v("1.2.3-rc.4").msix().unwrap(), "1.2.3.0");
    }

    #[test]
    fn names_match_the_matrix() {
        let ver = v("1.0.0");
        let names: Vec<String> = Artifact::all().into_iter().map(|a| a.file_name(&ver)).collect();
        assert_eq!(
            names,
            [
                "Lighter-1.0.0-x64.msi",
                "Lighter-1.0.0-x64-machine.mst",
                "Lighter-1.0.0-x64-portable.zip",
                "Lighter-1.0.0-arm64.msi",
                "Lighter-1.0.0-arm64-machine.mst",
                "Lighter-1.0.0-arm64-portable.zip",
                "Lighter-1.0.0-universal.dmg",
                "lighter-1.0.0-macos-universal.tar.xz",
                "lighter-1.0.0-linux-x86_64.tar.xz",
                "lighter-app_1.0.0-1_amd64.deb",
                "lighter-app-1.0.0-1.x86_64.rpm",
                "Lighter-1.0.0-x86_64.AppImage",
                "lighter-1.0.0-oci-amd64.tar",
                "lighter-1.0.0-linux-aarch64.tar.xz",
                "lighter-app_1.0.0-1_arm64.deb",
                "lighter-app-1.0.0-1.aarch64.rpm",
                "Lighter-1.0.0-aarch64.AppImage",
                "lighter-1.0.0-oci-arm64.tar",
                "lighter-1.0.0-offline-windows.zip",
                "lighter-1.0.0-offline-macos.zip",
                "lighter-1.0.0-offline-linux-x86_64.tar",
                "lighter-1.0.0-offline-linux-aarch64.tar",
                "lighter-1.0.0-src.tar.xz",
                "lighter-1.0.0-third-party-src.tar.xz",
            ]
        );
        assert!(names.iter().all(|n| !n.contains("unsigned")));
        assert_eq!(Artifact::Deb(Arch::X86_64).sbom_name(&ver), "lighter-app_1.0.0-1_amd64.deb.cdx.json");
        assert_eq!(attestation_name(&ver), "lighter-1.0.0.attestation.jsonl");
    }

    #[test]
    fn every_name_parses_back_for_finals_and_pre_releases() {
        for ver in [v("1.0.0"), v("2.10.3-rc.12")] {
            for artifact in Artifact::all() {
                let name = artifact.file_name(&ver);
                assert_eq!(Artifact::parse(&name), Some((artifact, ver)), "{name}");
            }
        }
        assert_eq!(v("1.0.0-rc.1").package(), "1.0.0~rc.1");
        assert_eq!(
            Artifact::parse("lighter-app_1.0.0~rc.1-1_arm64.deb"),
            Some((Artifact::Deb(Arch::Aarch64), v("1.0.0-rc.1")))
        );
        for stranger in [
            "Lighter-1.0.0-x64-unsigned.msi",
            "lighter-app_1.0.0-rc.1-1_amd64.deb",
            "lighter-1.0.0-linux-riscv64.tar.xz",
            "Lighter-1.0.0-x64.msi.part",
            "SHA256SUMS",
            "lighter-1.0.0-src.tar.gz",
        ] {
            assert_eq!(Artifact::parse(stranger), None, "{stranger}");
        }
    }

    #[test]
    fn pre_releases_ship_everything_but_the_msi() {
        let finals = Artifact::packages(&v("1.0.0"));
        assert_eq!(finals.len(), 18);
        let pre = Artifact::packages(&v("1.0.0-rc.1"));
        assert_eq!(pre.len(), 14);
        assert!(!pre.iter().any(|a| matches!(a, Artifact::Msi(_) | Artifact::MachineTransform(_))));
        for artifact in finals {
            assert!(
                artifact.bundle().is_some() && artifact.channel().is_some() && artifact.os().is_some(),
                "{artifact:?}"
            );
        }
    }
}
